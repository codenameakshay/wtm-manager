//! Direct filesystem reader for `<git_dir>/worktrees/<name>/{gitdir,HEAD,locked}`
//! with stat-validated in-process caching, single-syscall `getattrlistbulk`
//! directory probes on macOS, parent-directory canonicalization caching, and
//! parallel fan-out for large worktree counts.

use std::collections::HashMap;
#[cfg(unix)]
use std::ffi::{CString, OsStr};
use std::fs;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use super::cache::{
    get_admin_entry, get_loose_ref_with_stamp, put_admin_entry, put_loose_ref_with_stamp,
    BulkStamp, CachedAdminEntry, CachedLooseRef, FileStamp,
};
use super::{parse_hex_oid, Oid20};
use crate::repo::canonicalize_lossy;

/// Fan out per-worktree registry reads across rayon when at least this many
/// linked worktrees exist (below this threshold, sequential I/O avoids
/// thread-pool wakeups).
const PARALLEL_REGISTRY_THRESHOLD: usize = 8;

/// Raw metadata read directly from `<git_dir>/worktrees/<name>`.
#[derive(Debug, Clone)]
pub(crate) struct RawLinkedEntry {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) is_missing: bool,
    pub(crate) is_locked: bool,
    pub(crate) lock_reason: Option<String>,
    pub(crate) is_prunable: bool,
    pub(crate) head_content: Option<String>,
    pub(crate) branch: Option<String>,
    /// Pre-resolved OID when `HEAD` was detached or pointed to a direct loose
    /// ref (avoids serial loose-ref I/O in `RefTable`).
    pub(crate) pre_resolved_oid: Option<Oid20>,
    /// Pre-fetched stat stamp of `<git_dir>/worktrees/<name>/index` when
    /// observed during the bulk admin probe (`Some(None)` = index known absent,
    /// `Some(Some(stamp))` = index present with `stamp`, `None` = unknown).
    pub(crate) index_stamp: Option<Option<BulkStamp>>,
}

/// Caches canonicalized parent directories across worktree entries so 64
/// sibling worktrees under one directory pay 1 `realpath` syscall instead of 64.
#[derive(Default)]
pub(crate) struct CanonCache {
    parents: HashMap<PathBuf, PathBuf>,
}

impl CanonCache {
    fn resolve_non_symlink(&mut self, raw_path: &Path) -> PathBuf {
        if let (Some(parent), Some(leaf)) = (raw_path.parent(), raw_path.file_name()) {
            let canon_parent = self
                .parents
                .entry(parent.to_path_buf())
                .or_insert_with(|| canonicalize_lossy(parent));
            canon_parent.join(leaf)
        } else {
            canonicalize_lossy(raw_path)
        }
    }
}

struct PreCanonEntry {
    name: String,
    raw_path: PathBuf,
    needs_parent_canon: bool,
    is_missing: bool,
    is_locked: bool,
    lock_reason: Option<String>,
    is_prunable: bool,
    head_content: Option<String>,
    branch: Option<String>,
    pre_resolved_oid: Option<Oid20>,
    index_stamp: Option<Option<BulkStamp>>,
}

/// Enumerate all linked worktrees directly from `<git_dir>/worktrees/*`,
/// matching `git2::Repository::worktrees()` + `find_worktree()` +
/// `is_locked()` + `is_prunable(None)` semantics without opening libgit2
/// worktree handles.
pub(crate) fn read_linked_entries(git_dir: &Path) -> Vec<RawLinkedEntry> {
    let worktrees_dir = git_dir.join("worktrees");
    let dir_entries = list_worktree_subdirs(&worktrees_dir);
    if dir_entries.is_empty() {
        return Vec::new();
    }

    // On macOS, one `getattrlistbulk` on `<git_dir>/refs/heads` collects the
    // exact stat stamps of all top-level loose branch files in ~15 µs total.
    let loose_head_stamps = bulk_flat_ref_stamps(&git_dir.join("refs").join("heads"));
    let refs_heads_dir = git_dir.join("refs").join("heads");

    let pre: Vec<PreCanonEntry> = if dir_entries.len() >= PARALLEL_REGISTRY_THRESHOLD {
        dir_entries
            .into_par_iter()
            .filter_map(|(name, entry_path)| {
                read_one_entry(
                    git_dir,
                    &refs_heads_dir,
                    &loose_head_stamps,
                    name,
                    entry_path,
                )
            })
            .collect()
    } else {
        dir_entries
            .into_iter()
            .filter_map(|(name, entry_path)| {
                read_one_entry(
                    git_dir,
                    &refs_heads_dir,
                    &loose_head_stamps,
                    name,
                    entry_path,
                )
            })
            .collect()
    };

    let mut cache = CanonCache::default();
    pre.into_iter()
        .map(|item| {
            let path = if item.needs_parent_canon {
                cache.resolve_non_symlink(&item.raw_path)
            } else {
                item.raw_path
            };
            RawLinkedEntry {
                name: item.name,
                path,
                is_missing: item.is_missing,
                is_locked: item.is_locked,
                lock_reason: item.lock_reason,
                is_prunable: item.is_prunable,
                head_content: item.head_content,
                branch: item.branch,
                pre_resolved_oid: item.pre_resolved_oid,
                index_stamp: item.index_stamp,
            }
        })
        .collect()
}

fn list_worktree_subdirs(worktrees_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(worktrees_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let entry_path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() || (file_type.is_symlink() && entry_path.is_dir()) {
            out.push((name, entry_path));
        }
    }
    out
}

struct AdminDirProbe {
    has_commondir: bool,
    head_stamp: Option<BulkStamp>,
    gitdir_stamp: Option<BulkStamp>,
    locked_stamp: Option<BulkStamp>,
    index_stamp: Option<Option<BulkStamp>>,
}

fn read_one_entry(
    git_dir: &Path,
    refs_heads_dir: &Path,
    loose_head_stamps: &HashMap<String, BulkStamp>,
    name: String,
    entry_path: PathBuf,
) -> Option<PreCanonEntry> {
    let probe = probe_admin_dir(&entry_path)?;
    if !probe.has_commondir {
        return None;
    }
    let head_stamp = probe.head_stamp?;
    let gitdir_stamp = probe.gitdir_stamp?;

    let admin = if let Some(cached) =
        get_admin_entry(&entry_path, head_stamp, gitdir_stamp, probe.locked_stamp)
    {
        cached
    } else {
        let head_content = read_small_text(&entry_path.join("HEAD"))?;
        let gitdir_raw = read_small_text(&entry_path.join("gitdir"))?;
        let (branch, head_refname, detached_oid) = parse_head_fields(&head_content);
        let raw_wt_path = parse_gitdir_target(&entry_path, &gitdir_raw)
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let (is_locked, lock_reason) = if probe.locked_stamp.is_some() {
            read_lock_status(&entry_path.join("locked"))
        } else {
            (false, None)
        };
        let built = CachedAdminEntry {
            head_stamp,
            gitdir_stamp,
            locked_stamp: probe.locked_stamp,
            head_content,
            branch,
            detached_oid,
            head_refname,
            raw_wt_path,
            is_locked,
            lock_reason,
        };
        put_admin_entry(entry_path.clone(), built.clone());
        built
    };

    let pre_resolved_oid = if let Some(oid) = admin.detached_oid {
        Some(oid)
    } else if let Some(branch) = admin.branch.as_deref() {
        resolve_loose_branch_cached(git_dir, refs_heads_dir, loose_head_stamps, branch)
    } else if let Some(refname) = admin.head_refname.as_deref() {
        resolve_loose_ref_cached(git_dir, refname, None)
    } else {
        None
    };

    let Some(raw_wt_path) = admin.raw_wt_path else {
        return Some(PreCanonEntry {
            name,
            raw_path: entry_path,
            needs_parent_canon: false,
            is_missing: true,
            is_locked: admin.is_locked,
            lock_reason: admin.lock_reason,
            is_prunable: !admin.is_locked,
            head_content: Some(admin.head_content),
            branch: admin.branch,
            pre_resolved_oid,
            index_stamp: probe.index_stamp,
        });
    };

    // Locked, not missing: nothing may prune what this system cannot see.
    if crate::platform::is_foreign_path(&raw_wt_path) {
        return Some(PreCanonEntry {
            name,
            raw_path: raw_wt_path,
            needs_parent_canon: false,
            is_missing: false,
            is_locked: true,
            lock_reason: admin
                .lock_reason
                .or_else(|| Some(crate::platform::FOREIGN_LOCK_REASON.to_string())),
            is_prunable: false,
            head_content: Some(admin.head_content),
            branch: admin.branch,
            pre_resolved_oid,
            index_stamp: probe.index_stamp,
        });
    }

    let (raw_path, needs_parent_canon, is_missing, is_dir) =
        match fs::symlink_metadata(&raw_wt_path) {
            Err(_) => (raw_wt_path, false, true, false),
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    match crate::platform::canonicalize(&raw_wt_path) {
                        Ok(canon) => {
                            let is_dir = canon.is_dir();
                            (canon, false, false, is_dir)
                        }
                        Err(_) => (raw_wt_path, false, true, false),
                    }
                } else {
                    (raw_wt_path, true, false, meta.is_dir())
                }
            }
        };

    // Exact `wt.is_prunable(None)` parity with libgit2 (`git_worktree_validate`):
    // a locked worktree is never prunable without `GIT_WORKTREE_PRUNE_LOCKED`;
    // otherwise prunable whenever the working directory is absent or not a dir.
    let is_prunable = !admin.is_locked && !is_dir;

    Some(PreCanonEntry {
        name,
        raw_path,
        needs_parent_canon,
        is_missing,
        is_locked: admin.is_locked,
        lock_reason: admin.lock_reason,
        is_prunable,
        head_content: Some(admin.head_content),
        branch: admin.branch,
        pre_resolved_oid,
        index_stamp: probe.index_stamp,
    })
}

fn parse_head_fields(head_content: &str) -> (Option<String>, Option<String>, Option<Oid20>) {
    let line = head_content.lines().next().unwrap_or("").trim();
    if let Some(rest) = line.strip_prefix("ref:") {
        let refname = rest.trim();
        let branch = refname.strip_prefix("refs/heads/").map(str::to_owned);
        (branch, Some(refname.to_string()), None)
    } else {
        (None, None, parse_hex_oid(line))
    }
}

fn resolve_loose_branch_cached(
    git_dir: &Path,
    refs_heads_dir: &Path,
    loose_head_stamps: &HashMap<String, BulkStamp>,
    branch: &str,
) -> Option<Oid20> {
    if !branch.contains('/') {
        // Fast path: flat branch name already probed in bulk by
        // `bulk_flat_ref_stamps`. On macOS, absence from the map means the
        // loose file does not exist (caller falls back to `packed-refs` in
        // `RefTable` without a single ENOENT syscall!).
        if let Some(&stamp) = loose_head_stamps.get(branch) {
            let ref_path = refs_heads_dir.join(branch);
            if let Some(cached) = get_loose_ref_with_stamp(&ref_path, stamp) {
                return match cached {
                    CachedLooseRef::Oid(oid) => Some(oid),
                    CachedLooseRef::SymRef(_) | CachedLooseRef::Invalid => None,
                };
            }
            return read_and_cache_loose_oid(ref_path, stamp);
        }
        #[cfg(target_os = "macos")]
        if !loose_head_stamps.is_empty() {
            return None;
        }
    }

    let full_ref = format!("refs/heads/{branch}");
    resolve_loose_ref_cached(git_dir, &full_ref, None)
}

fn resolve_loose_ref_cached(
    git_dir: &Path,
    refname: &str,
    pre_stamp: Option<BulkStamp>,
) -> Option<Oid20> {
    if refname.is_empty()
        || refname.starts_with('/')
        || refname.contains('\0')
        || refname
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return None;
    }
    let path = git_dir.join(refname);
    let stamp = match pre_stamp {
        Some(s) => s,
        None => BulkStamp::from(FileStamp::of_path(&path)?),
    };
    if let Some(cached) = get_loose_ref_with_stamp(&path, stamp) {
        return match cached {
            CachedLooseRef::Oid(oid) => Some(oid),
            CachedLooseRef::SymRef(_) | CachedLooseRef::Invalid => None,
        };
    }
    read_and_cache_loose_oid(path, stamp)
}

fn read_and_cache_loose_oid(path: PathBuf, stamp: BulkStamp) -> Option<Oid20> {
    let mut buf = [0u8; 128];
    let n = read_stack_err(&path, &mut buf).ok()?;
    let s = std::str::from_utf8(&buf[..n]).ok()?;
    let line = s.lines().next().unwrap_or("").trim();
    if let Some(rest) = line.strip_prefix("ref:") {
        let target = rest.trim();
        if !target.is_empty() {
            put_loose_ref_with_stamp(path, stamp, CachedLooseRef::SymRef(target.to_string()));
        }
        return None;
    }
    if let Some(oid) = parse_hex_oid(line) {
        put_loose_ref_with_stamp(path, stamp, CachedLooseRef::Oid(oid));
        Some(oid)
    } else {
        put_loose_ref_with_stamp(path, stamp, CachedLooseRef::Invalid);
        None
    }
}

fn parse_gitdir_target(entry_dir: &Path, content: &str) -> Option<PathBuf> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = crate::platform::native_path(trimmed);
    if raw.is_absolute() || crate::platform::is_foreign_path(&raw) {
        Some(raw)
    } else {
        Some(crate::template::normalize(&entry_dir.join(raw)))
    }
}

#[cfg(unix)]
const NOT_FOUND: i32 = libc::ENOENT;
#[cfg(windows)]
const NOT_FOUND: i32 = windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND as i32;

fn read_lock_status(locked_file: &Path) -> (bool, Option<String>) {
    let mut buf = [0u8; 512];
    match read_stack_err(locked_file, &mut buf) {
        Err(err) if err == NOT_FOUND => (false, None),
        Ok(n) if n < buf.len() => match std::str::from_utf8(&buf[..n]) {
            Ok("") => (true, None),
            Ok(s) => (true, Some(s.trim_end().to_string())),
            Err(_) => (true, None),
        },
        _ => match fs::read_to_string(locked_file) {
            Ok(content) if content.is_empty() => (true, None),
            Ok(content) => (true, Some(content.trim_end().to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, None),
            Err(_) => (locked_file.exists(), None),
        },
    }
}

fn read_small_text(path: &Path) -> Option<String> {
    let mut buf = [0u8; 512];
    let n = read_stack_err(path, &mut buf).ok()?;
    if n < buf.len() {
        std::str::from_utf8(&buf[..n]).ok().map(str::to_owned)
    } else {
        fs::read_to_string(path).ok()
    }
}

#[cfg(windows)]
fn read_stack_err(path: &Path, buf: &mut [u8]) -> std::result::Result<usize, i32> {
    use std::io::Read;
    let read = |buf: &mut [u8]| {
        let mut file = fs::File::open(path)?;
        let mut total = 0;
        while total < buf.len() {
            match file.read(&mut buf[total..])? {
                0 => break,
                n => total += n,
            }
        }
        Ok(total)
    };
    read(buf).map_err(|e: std::io::Error| e.raw_os_error().unwrap_or(0))
}

#[cfg(unix)]
fn read_stack_err(path: &Path, buf: &mut [u8]) -> std::result::Result<usize, i32> {
    let Some(cstr) = os_str_to_cstring(path.as_os_str()) else {
        return Err(libc::EINVAL);
    };
    // SAFETY: `cstr` is a valid NUL-terminated path string.
    let fd = unsafe { libc::open(cstr.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    // SAFETY: `fd` is owned exclusively here; `OwnedFd` closes it on drop.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut total = 0usize;
    while total < buf.len() {
        // SAFETY: slice pointer and remaining length are valid.
        let n = unsafe {
            libc::read(
                owned.as_raw_fd(),
                buf[total..].as_mut_ptr().cast::<libc::c_void>(),
                buf.len() - total,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }
        total += n as usize;
        if total < buf.len() {
            break;
        }
    }
    Ok(total)
}

#[cfg(unix)]
fn os_str_to_cstring(s: &OsStr) -> Option<CString> {
    CString::new(s.as_bytes()).ok()
}

// ---------------------------------------------------------------------------
// Platform directory probes: macOS `getattrlistbulk` vs Linux `stat`
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn probe_admin_dir(entry_path: &Path) -> Option<AdminDirProbe> {
    let mut probe = AdminDirProbe {
        has_commondir: false,
        head_stamp: None,
        gitdir_stamp: None,
        locked_stamp: None,
        index_stamp: Some(None),
    };

    bulk_visit_regular_files(entry_path, |name, stamp, is_reg, is_symlink| match name {
        b"commondir" => {
            probe.has_commondir = is_reg || (is_symlink && entry_path.join("commondir").is_file());
        }
        b"HEAD" => {
            probe.head_stamp = if is_reg {
                Some(stamp)
            } else if is_symlink {
                FileStamp::of_path(&entry_path.join("HEAD")).map(BulkStamp::from)
            } else {
                None
            };
        }
        b"gitdir" => {
            probe.gitdir_stamp = if is_reg {
                Some(stamp)
            } else if is_symlink {
                FileStamp::of_path(&entry_path.join("gitdir")).map(BulkStamp::from)
            } else {
                None
            };
        }
        b"locked" => {
            probe.locked_stamp = if is_reg {
                Some(stamp)
            } else if is_symlink {
                FileStamp::of_path(&entry_path.join("locked")).map(BulkStamp::from)
            } else {
                None
            };
        }
        b"index" => {
            probe.index_stamp = if is_reg { Some(Some(stamp)) } else { None };
        }
        _ => {}
    })?;

    Some(probe)
}

#[cfg(not(target_os = "macos"))]
fn probe_admin_dir(entry_path: &Path) -> Option<AdminDirProbe> {
    let head_stamp = FileStamp::of_path(&entry_path.join("HEAD")).map(BulkStamp::from);
    let gitdir_stamp = FileStamp::of_path(&entry_path.join("gitdir")).map(BulkStamp::from);
    let has_commondir = entry_path.join("commondir").is_file();
    let locked_stamp = FileStamp::of_path(&entry_path.join("locked")).map(BulkStamp::from);
    Some(AdminDirProbe {
        has_commondir,
        head_stamp,
        gitdir_stamp,
        locked_stamp,
        index_stamp: None,
    })
}

#[cfg(target_os = "macos")]
fn bulk_flat_ref_stamps(refs_heads_dir: &Path) -> HashMap<String, BulkStamp> {
    let mut map = HashMap::new();
    let _ = bulk_visit_regular_files(refs_heads_dir, |name, stamp, is_reg, _is_symlink| {
        if is_reg {
            if let Ok(s) = std::str::from_utf8(name) {
                map.insert(s.to_string(), stamp);
            }
        }
    });
    map
}

#[cfg(not(target_os = "macos"))]
fn bulk_flat_ref_stamps(_refs_heads_dir: &Path) -> HashMap<String, BulkStamp> {
    HashMap::new()
}

#[cfg(target_os = "macos")]
fn bulk_visit_regular_files(
    dir_path: &Path,
    mut on_entry: impl FnMut(&[u8], BulkStamp, bool, bool),
) -> Option<()> {
    use std::cell::RefCell;

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
    const FSOPT_NOFOLLOW: u64 = 0x0000_0001;
    const VREG: u32 = 1;
    const VLNK: u32 = 5;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    thread_local! {
        static PROBE_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 16 * 1024]);
    }

    let cpath = os_str_to_cstring(dir_path.as_os_str())?;
    // SAFETY: `cpath` is NUL-terminated.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return None;
    }
    // SAFETY: `raw_fd` is owned exclusively here.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut alist = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_CHGTIME
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };

    PROBE_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        loop {
            // SAFETY: `dir_fd`, `alist`, and `buf` are valid.
            let count = unsafe {
                crate::gitfast::getattrlistbulk(
                    dir_fd.as_raw_fd(),
                    (&raw mut alist).cast::<libc::c_void>(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                    FSOPT_NOFOLLOW,
                )
            };
            if count < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EINTR {
                    continue;
                }
                return None;
            }
            if count == 0 {
                break;
            }

            let mut offset = 0usize;
            for _ in 0..count {
                if offset + 4 > buf.len() {
                    return None;
                }
                let rec_len =
                    u32::from_ne_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
                if rec_len < 24 || offset + rec_len > buf.len() {
                    return None;
                }
                let rec_end = offset + rec_len;
                let mut cur = offset + 4;

                let ret_common = u32::from_ne_bytes(buf[cur..cur + 4].try_into().unwrap());
                let ret_file = u32::from_ne_bytes(buf[cur + 12..cur + 16].try_into().unwrap());
                cur += 20;

                let mut name: &[u8] = &[];
                if (ret_common & ATTR_CMN_NAME) != 0 {
                    if cur + 8 > rec_end {
                        return None;
                    }
                    let data_off = i32::from_ne_bytes(buf[cur..cur + 4].try_into().unwrap());
                    let name_len =
                        u32::from_ne_bytes(buf[cur + 4..cur + 8].try_into().unwrap()) as usize;
                    let name_start = (cur as isize + data_off as isize) as usize;
                    let name_end = name_start.saturating_add(name_len);
                    if name_start < offset || name_end > rec_end {
                        return None;
                    }
                    let mut slice = &buf[name_start..name_end];
                    while slice.last() == Some(&0) {
                        slice = &slice[..slice.len() - 1];
                    }
                    name = slice;
                    cur += 8;
                }

                let mut objtype = 0u32;
                if (ret_common & ATTR_CMN_OBJTYPE) != 0 {
                    if cur + 4 > rec_end {
                        return None;
                    }
                    objtype = u32::from_ne_bytes(buf[cur..cur + 4].try_into().unwrap());
                    cur += 4;
                }

                let mut mtime_sec = 0i64;
                let mut mtime_nsec = 0i64;
                if (ret_common & ATTR_CMN_MODTIME) != 0 {
                    if cur + 16 > rec_end {
                        return None;
                    }
                    mtime_sec = i64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                    mtime_nsec = i64::from_ne_bytes(buf[cur + 8..cur + 16].try_into().unwrap());
                    cur += 16;
                }

                let mut ctime_sec = 0i64;
                let mut ctime_nsec = 0i64;
                if (ret_common & ATTR_CMN_CHGTIME) != 0 {
                    if cur + 16 > rec_end {
                        return None;
                    }
                    ctime_sec = i64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                    ctime_nsec = i64::from_ne_bytes(buf[cur + 8..cur + 16].try_into().unwrap());
                    cur += 16;
                }

                let mut ino = 0u64;
                if (ret_common & ATTR_CMN_FILEID) != 0 {
                    if cur + 8 > rec_end {
                        return None;
                    }
                    ino = u64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                    cur += 8;
                }

                let mut size = 0u64;
                if (ret_file & ATTR_FILE_DATALENGTH) != 0 {
                    if cur + 8 > rec_end {
                        return None;
                    }
                    let raw_size = i64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                    if raw_size >= 0 {
                        size = raw_size as u64;
                    }
                }

                if !name.is_empty() {
                    let stamp = BulkStamp {
                        ino,
                        size,
                        mtime_sec,
                        mtime_nsec,
                        ctime_sec,
                        ctime_nsec,
                    };
                    on_entry(name, stamp, objtype == VREG, objtype == VLNK);
                }

                offset = rec_end;
            }
        }
        Some(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};

    #[test]
    fn direct_registry_matches_libgit2_lock_and_prunable_semantics() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let normal = tmp.path().join("wts").join("normal");
        let locked_reason = tmp.path().join("wts").join("locked-reason");
        let locked_empty = tmp.path().join("wts").join("locked-empty");
        let missing = tmp.path().join("wts").join("missing");
        let missing_locked = tmp.path().join("wts").join("missing-locked");
        let no_dotgit = tmp.path().join("wts").join("no-dotgit");

        for (p, b) in [
            (&normal, "normal"),
            (&locked_reason, "locked-reason"),
            (&locked_empty, "locked-empty"),
            (&missing, "missing"),
            (&missing_locked, "missing-locked"),
            (&no_dotgit, "no-dotgit"),
        ] {
            git(&main, &["worktree", "add", "-b", b, p.to_str().unwrap()]);
        }

        git(
            &main,
            &[
                "worktree",
                "lock",
                locked_reason.to_str().unwrap(),
                "--reason",
                "agent-in-use",
            ],
        );
        git(&main, &["worktree", "lock", locked_empty.to_str().unwrap()]);
        git(
            &main,
            &["worktree", "lock", missing_locked.to_str().unwrap()],
        );
        fs::remove_dir_all(&missing).unwrap();
        fs::remove_dir_all(&missing_locked).unwrap();
        fs::remove_file(no_dotgit.join(".git")).unwrap();

        let repo = git2::Repository::open(&main).unwrap();
        let entries = read_linked_entries(&main.join(".git"));
        assert_eq!(entries.len(), 6);

        for entry in &entries {
            let wt = repo.find_worktree(&entry.name).unwrap();
            let (git2_locked, git2_reason) = match wt.is_locked() {
                Ok(git2::WorktreeLockStatus::Locked(r)) => {
                    (true, r.map(|s| s.trim_end().to_string()))
                }
                _ => (false, None),
            };
            let git2_prunable = wt.is_prunable(None).unwrap_or(false);
            assert_eq!(
                entry.is_locked, git2_locked,
                "is_locked mismatch for {}",
                entry.name
            );
            assert_eq!(
                entry.lock_reason, git2_reason,
                "lock_reason mismatch for {}",
                entry.name
            );
            assert_eq!(
                entry.is_prunable, git2_prunable,
                "is_prunable mismatch for {}",
                entry.name
            );
        }
    }

    #[test]
    fn malformed_gitdir_respects_locked_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let admin = main.join(".git").join("worktrees").join("malformed-locked");
        fs::create_dir_all(&admin).unwrap();
        fs::write(admin.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        // Empty gitdir has no parent path.
        fs::write(admin.join("gitdir"), "\n").unwrap();
        fs::write(admin.join("locked"), "keep\n").unwrap();

        let entries = read_linked_entries(&main.join(".git"));
        let entry = entries
            .iter()
            .find(|e| e.name == "malformed-locked")
            .unwrap();
        assert!(entry.is_locked);
        assert_eq!(entry.lock_reason.as_deref(), Some("keep"));
        assert!(!entry.is_prunable);
    }
}
