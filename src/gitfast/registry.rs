//! Direct filesystem reader for `<git_dir>/worktrees/<name>/{gitdir,HEAD,locked}`
//! with stack-buffered single-`read` I/O, parent-directory canonicalization
//! caching, and parallel fan-out for large worktree counts.

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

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
}

/// Enumerate all linked worktrees directly from `<git_dir>/worktrees/*`,
/// matching `git2::Repository::worktrees()` + `find_worktree()` +
/// `is_locked()` + `is_prunable(None)` semantics without opening libgit2
/// worktree handles.
pub(crate) fn read_linked_entries(git_dir: &Path) -> Vec<RawLinkedEntry> {
    let worktrees_dir = git_dir.join("worktrees");
    let Ok(entries) = fs::read_dir(&worktrees_dir) else {
        return Vec::new();
    };

    let mut dir_entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let entry_path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() || (file_type.is_symlink() && entry_path.is_dir()) {
            dir_entries.push((name, entry_path));
        }
    }

    let pre: Vec<PreCanonEntry> = if dir_entries.len() >= PARALLEL_REGISTRY_THRESHOLD {
        dir_entries
            .into_par_iter()
            .filter_map(|(name, entry_path)| read_one_entry(git_dir, name, entry_path))
            .collect()
    } else {
        dir_entries
            .into_iter()
            .filter_map(|(name, entry_path)| read_one_entry(git_dir, name, entry_path))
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
            }
        })
        .collect()
}

fn read_one_entry(git_dir: &Path, name: String, entry_path: PathBuf) -> Option<PreCanonEntry> {
    // Match libgit2's `is_worktree_dir`: directory must contain `gitdir`,
    // `commondir`, and `HEAD`. Stack-buffered reads avoid `fstat` and a second
    // EOF `read` syscall on these tiny files.
    let head_content = read_small_text(&entry_path.join("HEAD"))?;
    let gitdir_raw = read_small_text(&entry_path.join("gitdir"))?;
    if !entry_path.join("commondir").is_file() {
        return None;
    }

    let (branch, pre_resolved_oid) = pre_resolve_head(git_dir, &head_content);
    let (is_locked, lock_reason) = read_lock_status(&entry_path.join("locked"));
    let dotgit_path = parse_gitdir_target(&entry_path, &gitdir_raw);

    let Some(raw_wt_path) = dotgit_path
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
    else {
        return Some(PreCanonEntry {
            name,
            raw_path: entry_path,
            needs_parent_canon: false,
            is_missing: true,
            is_locked,
            lock_reason,
            is_prunable: !is_locked,
            head_content: Some(head_content),
            branch,
            pre_resolved_oid,
        });
    };

    let (raw_path, needs_parent_canon, is_missing, is_dir) =
        match fs::symlink_metadata(&raw_wt_path) {
            Err(_) => (raw_wt_path, false, true, false),
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    match fs::canonicalize(&raw_wt_path) {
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
    let is_prunable = !is_locked && !is_dir;

    Some(PreCanonEntry {
        name,
        raw_path,
        needs_parent_canon,
        is_missing,
        is_locked,
        lock_reason,
        is_prunable,
        head_content: Some(head_content),
        branch,
        pre_resolved_oid,
    })
}

fn pre_resolve_head(git_dir: &Path, head_content: &str) -> (Option<String>, Option<Oid20>) {
    let line = head_content.lines().next().unwrap_or("").trim();
    if let Some(rest) = line.strip_prefix("ref:") {
        let refname = rest.trim();
        let branch = refname.strip_prefix("refs/heads/").map(str::to_owned);
        let oid = read_loose_oid_stack(git_dir, refname);
        (branch, oid)
    } else {
        (None, parse_hex_oid(line))
    }
}

fn read_loose_oid_stack(git_dir: &Path, refname: &str) -> Option<Oid20> {
    if refname.is_empty()
        || refname.starts_with('/')
        || refname.contains('\0')
        || refname
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return None;
    }
    let mut buf = [0u8; 64];
    let n = read_stack_err(&git_dir.join(refname), &mut buf).ok()?;
    let s = std::str::from_utf8(&buf[..n]).ok()?;
    let line = s.lines().next().unwrap_or("").trim();
    if line.starts_with("ref:") {
        return None;
    }
    parse_hex_oid(line)
}

fn parse_gitdir_target(entry_dir: &Path, content: &str) -> Option<PathBuf> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = Path::new(trimmed);
    if raw.is_absolute() {
        Some(raw.to_path_buf())
    } else {
        Some(crate::template::normalize(&entry_dir.join(raw)))
    }
}

fn read_lock_status(locked_file: &Path) -> (bool, Option<String>) {
    let mut buf = [0u8; 512];
    match read_stack_err(locked_file, &mut buf) {
        Err(err) if err == libc::ENOENT => (false, None),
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

fn os_str_to_cstring(s: &OsStr) -> Option<CString> {
    CString::new(s.as_bytes()).ok()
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
