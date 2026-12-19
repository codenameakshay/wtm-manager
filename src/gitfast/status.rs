//! Native high-throughput worktree dirty-status engine:
//! - macOS `getattrlistbulk(2)` (1 kernel call per batch of entries with full
//!   name/type/size/mtime/ctime/ino/mode, zero per-file `stat` calls);
//! - Linux `openat` + `readdir` + `fstatat(AT_SYMLINK_NOFOLLOW)`;
//! - O(1) `HEAD == Index` proof via `.git/index` `TREE` cache-tree;
//! - 4-layer `.gitignore` matching with O(log N) tracked-prefix directory pruning;
//! - pure-Rust SHA-1 verification for racily-clean/stat-dirty files when no
//!   text conversion or filters apply;
//! - sound per-worktree `git2` fallback for every edge case.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::config::{RepoConfig, StatusConfig};
use super::gitignore::{BaseIgnores, IgnoreFile, IgnoreLoad, IgnoreStack};
use super::index::{load_index, IndexEntry, IndexLoad, ParsedIndex, EMPTY_TREE_OID};
use super::refs::RefTable;
use super::Oid20;
use crate::error::Result;
use crate::worktree::dirty_status_options;

/// Repo-wide status configuration and base ignore rules, computed ONCE per
/// `worktree::list` call and shared read-only across rayon workers.
pub(crate) struct SharedStatusContext {
    pub(crate) status_cfg: StatusConfig,
    pub(crate) base_ignores: BaseIgnores,
    pub(crate) repo_has_attributes: bool,
    pub(crate) force_git2: bool,
}

impl SharedStatusContext {
    pub(crate) fn load(git_dir: &Path, repo_cfg: &RepoConfig) -> Self {
        let status_cfg = repo_cfg.resolve_status_config(git_dir);
        let base_ignores = BaseIgnores::load(
            git_dir,
            status_cfg.excludes_file.as_deref(),
            status_cfg.ignorecase,
        );
        let mut repo_has_attributes =
            attributes_file_has_rules(&git_dir.join("info").join("attributes"));
        if !repo_has_attributes {
            if let Some(global_attrs) = status_cfg.attributes_file.as_deref() {
                repo_has_attributes = attributes_file_has_rules(global_attrs);
            }
        }
        if !repo_has_attributes && std::env::var_os("GIT_ATTR_NOSYSTEM").is_none() {
            repo_has_attributes = attributes_file_has_rules(Path::new("/etc/gitattributes"));
        }
        let force_git2 = !status_cfg.symlinks
            || status_cfg.sparse_checkout
            || base_ignores.needs_fallback
            || repo_cfg.worktree_config
            || repo_cfg.is_reftable
            || repo_cfg.is_sha256;
        Self {
            status_cfg,
            base_ignores,
            repo_has_attributes,
            force_git2,
        }
    }
}

/// Returns true if an attributes file exists and contains any non-comment rule
/// (or cannot be read for a reason other than `NotFound`).
fn attributes_file_has_rules(path: &Path) -> bool {
    match fs::read_to_string(path) {
        Ok(content) => content.lines().any(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Compute `(dirty, dirty_count)` for one worktree, matching
/// `git2::Repository::statuses(Some(&mut dirty_status_options()))` exactly.
/// Returns `None` if the worktree cannot be opened/read (never `Some((false, 0))`).
pub(crate) fn worktree_dirty_count(
    wt_path: &Path,
    index_path: &Path,
    head_tree_oid: Option<Oid20>,
    shared: &SharedStatusContext,
) -> Option<(bool, usize)> {
    if shared.force_git2 {
        return compute_dirty_git2(wt_path);
    }
    match scan_worktree_native(wt_path, index_path, head_tree_oid, shared, false) {
        NativeScan::Count(n) => Some((n > 0, n)),
        NativeScan::Fallback => compute_dirty_git2(wt_path),
        NativeScan::Unreadable => None,
    }
}

/// Short-circuiting dirty check for `wtm remove` / `wtm prune`, stopping on
/// the very first modified, deleted, or untracked file.
pub(crate) fn is_dirty_fast(wt_path: &Path) -> Result<bool> {
    let Some((wt_git_dir, common_git_dir)) = resolve_worktree_git_dirs(wt_path) else {
        return is_dirty_git2(wt_path);
    };

    let repo_cfg = RepoConfig::load(&common_git_dir);
    let shared = SharedStatusContext::load(&common_git_dir, &repo_cfg);
    if shared.force_git2 {
        return is_dirty_git2(wt_path);
    }

    let head_tree_oid = match resolve_head_tree_oid(&wt_git_dir, &common_git_dir) {
        HeadTree::CommitTree(oid) => Some(oid),
        HeadTree::Unborn => None,
        HeadTree::Unknown => return is_dirty_git2(wt_path),
    };

    let index_path = wt_git_dir.join("index");
    match scan_worktree_native(wt_path, &index_path, head_tree_oid, &shared, true) {
        NativeScan::Count(n) => Ok(n > 0),
        NativeScan::Fallback | NativeScan::Unreadable => is_dirty_git2(wt_path),
    }
}

pub(crate) fn compute_dirty_git2(path: &Path) -> Option<(bool, usize)> {
    let repo = git2::Repository::open(path).ok()?;
    let dirty_count = repo.statuses(Some(&mut dirty_status_options())).ok()?.len();
    Some((dirty_count > 0, dirty_count))
}

fn is_dirty_git2(path: &Path) -> Result<bool> {
    let repo = git2::Repository::open(path)?;
    let dirty = !repo.statuses(Some(&mut dirty_status_options()))?.is_empty();
    Ok(dirty)
}

enum HeadTree {
    CommitTree(Oid20),
    Unborn,
    Unknown,
}

fn resolve_worktree_git_dirs(wt_path: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = wt_path.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        if dot_git.join("HEAD").is_file() && !dot_git.join("commondir").is_file() {
            return Some((dot_git.clone(), dot_git));
        }
        return None;
    }
    if meta.is_file() {
        let gitdir = crate::repo::parse_gitdir_file(&dot_git, wt_path)?;
        let common = crate::repo::read_commondir(&gitdir)?;
        return Some((gitdir, crate::repo::canonicalize_lossy(&common)));
    }
    None
}

fn resolve_head_tree_oid(wt_git_dir: &Path, common_git_dir: &Path) -> HeadTree {
    let Ok(head_content) = fs::read_to_string(wt_git_dir.join("HEAD")) else {
        return HeadTree::Unknown;
    };
    let mut refs = RefTable::load(common_git_dir);
    let (_, head_oid) = refs.resolve_head_content(&head_content);
    let Some(oid) = head_oid else {
        // Check if unborn branch vs unreadable HEAD.
        let line = head_content.lines().next().unwrap_or("").trim();
        if line.starts_with("ref:") {
            return HeadTree::Unborn;
        }
        return HeadTree::Unknown;
    };

    if let Some(cg) = super::commit_graph::CommitGraph::load(common_git_dir) {
        if let Some(idx) = cg.lookup(&oid) {
            return HeadTree::CommitTree(cg.root_tree_oid(idx));
        }
    }

    let Ok(repo) = git2::Repository::open_bare(common_git_dir) else {
        return HeadTree::Unknown;
    };
    let Ok(commit) = repo.find_commit(super::to_git2_oid(oid)) else {
        return HeadTree::Unknown;
    };
    match super::from_git2_oid(commit.tree_id()) {
        Some(tree_oid) => HeadTree::CommitTree(tree_oid),
        None => HeadTree::Unknown,
    }
}

enum NativeScan {
    Count(usize),
    Fallback,
    Unreadable,
}

fn scan_worktree_native(
    wt_path: &Path,
    index_path: &Path,
    head_tree_oid: Option<Oid20>,
    shared: &SharedStatusContext,
    short_circuit: bool,
) -> NativeScan {
    // Worktree root and its `.git` marker must exist and be readable; never
    // report an unreadable or non-repository directory as clean.
    if !wt_path.join(".git").exists() {
        return NativeScan::Unreadable;
    }

    let index: Arc<ParsedIndex> = match load_index(index_path) {
        IndexLoad::Parsed(idx) => {
            match head_tree_oid {
                Some(ht) => {
                    if idx.root_tree_oid != Some(ht) {
                        // Staged changes or invalidated/missing TREE cache-tree:
                        // delegate to git2 for exact staged+unstaged deduplication.
                        return NativeScan::Fallback;
                    }
                }
                None => {
                    // Unborn HEAD: safe only when index is empty.
                    if !idx.entries.is_empty() {
                        return NativeScan::Fallback;
                    }
                }
            }
            idx
        }
        IndexLoad::Missing => match head_tree_oid {
            Some(ht) if ht == EMPTY_TREE_OID => Arc::new(ParsedIndex::empty()),
            None => Arc::new(ParsedIndex::empty()),
            Some(_) => return NativeScan::Fallback,
        },
        IndexLoad::Fallback => return NativeScan::Fallback,
    };

    let sensitive_non_ascii = shared.status_cfg.ignorecase || shared.status_cfg.precomposeunicode;
    if sensitive_non_ascii && index.has_non_ascii {
        return NativeScan::Fallback;
    }

    let mut state = WalkState {
        index: &index,
        cfg: &shared.status_cfg,
        seen: vec![false; index.entries.len()],
        ignores: IgnoreStack::new(&shared.base_ignores, shared.status_cfg.ignorecase),
        has_gitattributes: shared.repo_has_attributes || index.has_gitattributes,
        used_sha1_check: false,
        short_circuit,
        dirty_count: 0,
        dir_buf: DirReadBuf::new(),
    };

    match state.walk_dir(wt_path, &[], false) {
        WalkOutcome::Ok => {}
        WalkOutcome::ShortCircuit => return NativeScan::Count(state.dirty_count.max(1)),
        WalkOutcome::Fallback => return NativeScan::Fallback,
        WalkOutcome::Unreadable => return NativeScan::Unreadable,
    }

    // Any non-submodule, non-assume-valid tracked entry not visited on disk has
    // been deleted from the working tree.
    for (idx, entry) in index.entries.iter().enumerate() {
        if !state.seen[idx] && !entry.assume_valid && !entry.is_submodule() {
            state.dirty_count += 1;
            if short_circuit {
                return NativeScan::Count(1);
            }
        }
    }

    NativeScan::Count(state.dirty_count)
}

enum WalkOutcome {
    Ok,
    ShortCircuit,
    Fallback,
    Unreadable,
}

struct WalkState<'a> {
    index: &'a ParsedIndex,
    cfg: &'a StatusConfig,
    seen: Vec<bool>,
    ignores: IgnoreStack<'a>,
    has_gitattributes: bool,
    used_sha1_check: bool,
    short_circuit: bool,
    dirty_count: usize,
    dir_buf: DirReadBuf,
}

impl WalkState<'_> {
    fn walk_dir(&mut self, dir_abs: &Path, dir_rel: &[u8], parent_ignored: bool) -> WalkOutcome {
        let entries = match read_dir_entries(dir_abs, &mut self.dir_buf) {
            Ok(e) => e,
            Err(e) => {
                return if dir_rel.is_empty() || e == libc::EACCES || e == libc::EPERM {
                    WalkOutcome::Unreadable
                } else {
                    WalkOutcome::Fallback
                };
            }
        };

        let sensitive_non_ascii = self.cfg.ignorecase || self.cfg.precomposeunicode;
        let saved_ignore_len = self.ignores.len();

        // Pass 1: detect `.gitignore`, `.gitattributes`, non-ASCII, and nested `.git`.
        let mut gitignore_present = false;
        for entry in &entries {
            if sensitive_non_ascii && entry.name.iter().any(|&b| b >= 0x80) {
                return WalkOutcome::Fallback;
            }
            if entry.name.as_slice() == b".git" && !dir_rel.is_empty() {
                return WalkOutcome::Fallback;
            }
            if entry.name.as_slice() == b".gitignore" {
                gitignore_present = true;
            } else if entry.name.as_slice() == b".gitattributes" {
                self.has_gitattributes = true;
                if self.used_sha1_check {
                    return WalkOutcome::Fallback;
                }
            }
        }

        if gitignore_present {
            match IgnoreFile::load(dir_rel.to_vec(), &dir_abs.join(".gitignore")) {
                IgnoreLoad::Loaded(ig) => {
                    if self.cfg.ignorecase && ig.has_non_ascii() {
                        self.ignores.truncate(saved_ignore_len);
                        return WalkOutcome::Fallback;
                    }
                    self.ignores.push(ig);
                }
                IgnoreLoad::Empty => {}
                IgnoreLoad::Fallback => {
                    self.ignores.truncate(saved_ignore_len);
                    return WalkOutcome::Fallback;
                }
            }
        }

        let mut rel_buf = Vec::with_capacity(dir_rel.len() + 64);

        // Pass 2: evaluate every directory entry against the index and ignore stack.
        for entry in entries {
            if dir_rel.is_empty() && entry.name.as_slice() == b".git" {
                continue;
            }

            rel_buf.clear();
            if !dir_rel.is_empty() {
                rel_buf.extend_from_slice(dir_rel);
                rel_buf.push(b'/');
            }
            rel_buf.extend_from_slice(&entry.name);

            if entry.kind == EntryKind::Dir {
                // Check if this directory corresponds to a tracked submodule
                // (`0o160000`) or a typechanged file in the index.
                if let Some(idx) = self.index.find_exact(&rel_buf) {
                    self.seen[idx] = true;
                    let idx_entry = &self.index.entries[idx];
                    if idx_entry.is_submodule() || idx_entry.assume_valid {
                        continue;
                    }
                    // Tracked regular file/symlink replaced by a directory -> dirty!
                    self.dirty_count += 1;
                    if self.short_circuit {
                        self.ignores.truncate(saved_ignore_len);
                        return WalkOutcome::ShortCircuit;
                    }
                    continue;
                }

                let has_tracked = self.index.has_tracked_under_dir(&rel_buf);
                if !has_tracked {
                    if self.cfg.ignorecase
                        && self
                            .index
                            .has_case_insensitive_collision(dir_rel, &entry.name)
                    {
                        self.ignores.truncate(saved_ignore_len);
                        return WalkOutcome::Fallback;
                    }
                    if parent_ignored || self.ignores.is_ignored(&rel_buf, true) {
                        // Pruned: ignored directory with zero tracked entries!
                        continue;
                    }
                    // Untracked non-ignored directory: contributes +1 iff it
                    // contains at least 1 non-ignored file (recurse_untracked_dirs = false).
                    let sub_abs = join_bytes(dir_abs, &entry.name);
                    match self.untracked_dir_has_visible_file(&sub_abs, &rel_buf) {
                        UntrackedDirResult::HasVisibleFile => {
                            self.dirty_count += 1;
                            if self.short_circuit {
                                self.ignores.truncate(saved_ignore_len);
                                return WalkOutcome::ShortCircuit;
                            }
                        }
                        UntrackedDirResult::EmptyOrAllIgnored => {}
                        UntrackedDirResult::Fallback => {
                            self.ignores.truncate(saved_ignore_len);
                            return WalkOutcome::Fallback;
                        }
                    }
                    continue;
                }

                // Directory has tracked entries: recurse even if ignored (so
                // force-added tracked files inside ignored dirs are still checked).
                let child_ignored = parent_ignored || self.ignores.is_ignored(&rel_buf, true);
                let sub_abs = join_bytes(dir_abs, &entry.name);
                match self.walk_dir(&sub_abs, &rel_buf, child_ignored) {
                    WalkOutcome::Ok => {}
                    other => {
                        self.ignores.truncate(saved_ignore_len);
                        return other;
                    }
                }
                continue;
            }

            // Regular file, symlink, or special entry.
            if let Some(idx) = self.index.find_exact(&rel_buf) {
                self.seen[idx] = true;
                let idx_entry = &self.index.entries[idx];
                if idx_entry.assume_valid || idx_entry.is_submodule() {
                    continue;
                }
                match self.check_tracked_entry(idx_entry, &entry, dir_abs) {
                    EntryCheck::Clean => {}
                    EntryCheck::Dirty => {
                        self.dirty_count += 1;
                        if self.short_circuit {
                            self.ignores.truncate(saved_ignore_len);
                            return WalkOutcome::ShortCircuit;
                        }
                    }
                    EntryCheck::Fallback => {
                        self.ignores.truncate(saved_ignore_len);
                        return WalkOutcome::Fallback;
                    }
                }
            } else {
                if self.cfg.ignorecase
                    && self
                        .index
                        .has_case_insensitive_collision(dir_rel, &entry.name)
                {
                    self.ignores.truncate(saved_ignore_len);
                    return WalkOutcome::Fallback;
                }
                // Match libgit2: skip sockets, FIFOs, and device nodes when
                // enumerating untracked entries.
                if entry.kind == EntryKind::Other {
                    continue;
                }
                if !parent_ignored && !self.ignores.is_ignored(&rel_buf, false) {
                    self.dirty_count += 1;
                    if self.short_circuit {
                        self.ignores.truncate(saved_ignore_len);
                        return WalkOutcome::ShortCircuit;
                    }
                }
            }
        }

        self.ignores.truncate(saved_ignore_len);
        WalkOutcome::Ok
    }

    fn untracked_dir_has_visible_file(
        &mut self,
        dir_abs: &Path,
        dir_rel: &[u8],
    ) -> UntrackedDirResult {
        let Ok(entries) = read_dir_entries(dir_abs, &mut self.dir_buf) else {
            return UntrackedDirResult::Fallback;
        };

        let sensitive_non_ascii = self.cfg.ignorecase || self.cfg.precomposeunicode;
        let saved_len = self.ignores.len();

        let mut gitignore_present = false;
        for entry in &entries {
            if sensitive_non_ascii && entry.name.iter().any(|&b| b >= 0x80) {
                return UntrackedDirResult::Fallback;
            }
            if entry.name.as_slice() == b".git" {
                return UntrackedDirResult::Fallback;
            }
            if entry.name.as_slice() == b".gitignore" {
                gitignore_present = true;
            }
        }

        if gitignore_present {
            match IgnoreFile::load(dir_rel.to_vec(), &dir_abs.join(".gitignore")) {
                IgnoreLoad::Loaded(ig) => {
                    if self.cfg.ignorecase && ig.has_non_ascii() {
                        self.ignores.truncate(saved_len);
                        return UntrackedDirResult::Fallback;
                    }
                    self.ignores.push(ig);
                }
                IgnoreLoad::Empty => {}
                IgnoreLoad::Fallback => {
                    self.ignores.truncate(saved_len);
                    return UntrackedDirResult::Fallback;
                }
            }
        }

        let mut rel_buf = Vec::with_capacity(dir_rel.len() + 64);
        let mut subdirs: Vec<(PathBuf, Vec<u8>)> = Vec::new();

        for entry in entries {
            rel_buf.clear();
            rel_buf.extend_from_slice(dir_rel);
            rel_buf.push(b'/');
            rel_buf.extend_from_slice(&entry.name);

            if entry.kind == EntryKind::Dir {
                if !self.ignores.is_ignored(&rel_buf, true) {
                    subdirs.push((join_bytes(dir_abs, &entry.name), rel_buf.clone()));
                }
            } else if entry.kind != EntryKind::Other && !self.ignores.is_ignored(&rel_buf, false) {
                self.ignores.truncate(saved_len);
                return UntrackedDirResult::HasVisibleFile;
            }
        }

        for (sub_abs, sub_rel) in subdirs {
            match self.untracked_dir_has_visible_file(&sub_abs, &sub_rel) {
                UntrackedDirResult::HasVisibleFile => {
                    self.ignores.truncate(saved_len);
                    return UntrackedDirResult::HasVisibleFile;
                }
                UntrackedDirResult::Fallback => {
                    self.ignores.truncate(saved_len);
                    return UntrackedDirResult::Fallback;
                }
                UntrackedDirResult::EmptyOrAllIgnored => {}
            }
        }

        self.ignores.truncate(saved_len);
        UntrackedDirResult::EmptyOrAllIgnored
    }

    fn check_tracked_entry(
        &mut self,
        idx: &IndexEntry,
        disk: &DirEntryMeta,
        dir_abs: &Path,
    ) -> EntryCheck {
        // File type check.
        if idx.is_symlink() {
            if disk.kind != EntryKind::Symlink {
                return EntryCheck::Dirty;
            }
        } else if disk.kind != EntryKind::Regular {
            return EntryCheck::Dirty;
        }

        // Executable bit check for regular files when `core.filemode = true`.
        if !idx.is_symlink() && self.cfg.filemode {
            let want_exec = (idx.mode & 0o111) != 0;
            let have_exec = (disk.mode & 0o100) != 0;
            if want_exec != have_exec {
                return EntryCheck::Dirty;
            }
        }

        // Racily-clean check against `.git/index`'s own mtime.
        let is_racy = disk.mtime_sec == 0
            || disk.mtime_sec > self.index.index_mtime_sec
            || (disk.mtime_sec == self.index.index_mtime_sec
                && disk.mtime_nsec >= self.index.index_mtime_nsec);

        let stat_clean = disk.has_size
            && (disk.size as u32) == idx.file_size
            && (disk.mtime_sec as u32) == idx.mtime_sec
            && (idx.mtime_nsec == 0 && disk.mtime_nsec == 0
                || (idx.mtime_nsec != 0 && (disk.mtime_nsec as u32) == idx.mtime_nsec))
            && (idx.ctime_sec == 0 || (disk.ctime_sec as u32) == idx.ctime_sec)
            && (idx.ctime_nsec == 0 || (disk.ctime_nsec as u32) == idx.ctime_nsec)
            && (idx.ino == 0 || (disk.ino as u32) == idx.ino);

        if stat_clean && !is_racy {
            return EntryCheck::Clean;
        }

        // Stat-dirty or racily-clean: if text conversion or gitattributes
        // (which govern filters/LFS/eol/ident) are active, fall back to git2
        // for exact semantics.
        if self.cfg.has_text_conv || self.has_gitattributes {
            return EntryCheck::Fallback;
        }

        let full_path = join_bytes(dir_abs, &disk.name);
        if idx.is_symlink() {
            let Ok(target) = fs::read_link(&full_path) else {
                return EntryCheck::Fallback;
            };
            let oid = sha1_git_blob(target.as_os_str().as_bytes());
            self.used_sha1_check = true;
            return if oid == idx.oid {
                EntryCheck::Clean
            } else {
                EntryCheck::Dirty
            };
        }

        // Without text conversion or filters, a regular file with a different
        // byte length cannot match the Git blob SHA-1 (`blob <len>\0...`).
        // Guard `idx.file_size != 0` so smudged/size-0 index entries (racy-git,
        // `read-tree`, `update-index --cacheinfo`) are hashed instead of falsely
        // marked dirty.
        if disk.has_size
            && idx.file_size != 0
            && idx.file_size < u32::MAX
            && disk.size != u64::from(idx.file_size)
        {
            return EntryCheck::Dirty;
        }

        let Ok(bytes) = fs::read(&full_path) else {
            return EntryCheck::Fallback;
        };
        self.used_sha1_check = true;
        if sha1_git_blob(&bytes) == idx.oid {
            EntryCheck::Clean
        } else {
            EntryCheck::Dirty
        }
    }
}

enum UntrackedDirResult {
    HasVisibleFile,
    EmptyOrAllIgnored,
    Fallback,
}

enum EntryCheck {
    Clean,
    Dirty,
    Fallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Regular,
    Dir,
    Symlink,
    Other,
}

struct DirEntryMeta {
    name: Vec<u8>,
    kind: EntryKind,
    size: u64,
    has_size: bool,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    ino: u64,
    mode: u32,
}

fn join_bytes(dir: &Path, name: &[u8]) -> PathBuf {
    use std::ffi::OsStr;
    dir.join(OsStr::from_bytes(name))
}

// ---------------------------------------------------------------------------
// Platform directory reader: macOS `getattrlistbulk(2)` vs Linux `readdir`+`fstatat`
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
struct DirReadBuf {
    buf: Vec<u8>,
}

#[cfg(target_os = "macos")]
impl DirReadBuf {
    fn new() -> Self {
        Self {
            buf: vec![0u8; 64 * 1024],
        }
    }
}

#[cfg(not(target_os = "macos"))]
struct DirReadBuf;

#[cfg(not(target_os = "macos"))]
impl DirReadBuf {
    fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
fn read_dir_entries(
    dir_path: &Path,
    read_buf: &mut DirReadBuf,
) -> std::result::Result<Vec<DirEntryMeta>, i32> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
    const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
    const FSOPT_NOFOLLOW: u64 = 0x0000_0001;

    const VREG: u32 = 1;
    const VDIR: u32 = 2;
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

    extern "C" {
        fn getattrlistbulk(
            dirfd: libc::c_int,
            alist: *mut AttrList,
            attribute_buffer: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }

    let cpath = CString::new(dir_path.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)?;
    // SAFETY: `cpath` is NUL-terminated.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    // SAFETY: `raw_fd` is newly opened and owned exclusively here.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut alist = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_CHGTIME
            | ATTR_CMN_ACCESSMASK
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };

    let mut out = Vec::new();
    let buf = &mut read_buf.buf;

    loop {
        // SAFETY: `dir_fd` is valid, `alist` is properly initialized, `buf` is writable.
        let count = unsafe {
            getattrlistbulk(
                dir_fd.as_raw_fd(),
                &mut alist,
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
            return Err(err);
        }
        if count == 0 {
            break;
        }

        let mut offset = 0usize;
        for _ in 0..count {
            if offset + 4 > buf.len() {
                return Err(libc::EIO);
            }
            let rec_len = u32::from_ne_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
            if rec_len < 24 || offset + rec_len > buf.len() {
                return Err(libc::EIO);
            }
            let rec_end = offset + rec_len;
            let mut cur = offset + 4;

            let ret_common = u32::from_ne_bytes(buf[cur..cur + 4].try_into().unwrap());
            let ret_file = u32::from_ne_bytes(buf[cur + 12..cur + 16].try_into().unwrap());
            cur += 20;

            let mut name = Vec::new();
            if (ret_common & ATTR_CMN_NAME) != 0 {
                if cur + 8 > rec_end {
                    return Err(libc::EIO);
                }
                let data_off = i32::from_ne_bytes(buf[cur..cur + 4].try_into().unwrap());
                let name_len =
                    u32::from_ne_bytes(buf[cur + 4..cur + 8].try_into().unwrap()) as usize;
                let name_start = (cur as isize + data_off as isize) as usize;
                let name_end = name_start.saturating_add(name_len);
                if name_start < offset || name_end > rec_end {
                    return Err(libc::EIO);
                }
                let mut slice = &buf[name_start..name_end];
                while slice.last() == Some(&0) {
                    slice = &slice[..slice.len() - 1];
                }
                name = slice.to_vec();
                cur += 8;
            }

            let mut kind = EntryKind::Other;
            if (ret_common & ATTR_CMN_OBJTYPE) != 0 {
                if cur + 4 > rec_end {
                    return Err(libc::EIO);
                }
                let objtype = u32::from_ne_bytes(buf[cur..cur + 4].try_into().unwrap());
                kind = match objtype {
                    VREG => EntryKind::Regular,
                    VDIR => EntryKind::Dir,
                    VLNK => EntryKind::Symlink,
                    _ => EntryKind::Other,
                };
                cur += 4;
            }

            let mut mtime_sec = 0i64;
            let mut mtime_nsec = 0i64;
            if (ret_common & ATTR_CMN_MODTIME) != 0 {
                if cur + 16 > rec_end {
                    return Err(libc::EIO);
                }
                mtime_sec = i64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                mtime_nsec = i64::from_ne_bytes(buf[cur + 8..cur + 16].try_into().unwrap());
                cur += 16;
            }

            let mut ctime_sec = 0i64;
            let mut ctime_nsec = 0i64;
            if (ret_common & ATTR_CMN_CHGTIME) != 0 {
                if cur + 16 > rec_end {
                    return Err(libc::EIO);
                }
                ctime_sec = i64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                ctime_nsec = i64::from_ne_bytes(buf[cur + 8..cur + 16].try_into().unwrap());
                cur += 16;
            }

            let mut mode = 0u32;
            if (ret_common & ATTR_CMN_ACCESSMASK) != 0 {
                if cur + 4 > rec_end {
                    return Err(libc::EIO);
                }
                mode = u32::from_ne_bytes(buf[cur..cur + 4].try_into().unwrap());
                cur += 4;
            }

            let mut ino = 0u64;
            if (ret_common & ATTR_CMN_FILEID) != 0 {
                if cur + 8 > rec_end {
                    return Err(libc::EIO);
                }
                ino = u64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                cur += 8;
            }

            let mut size = 0u64;
            let mut has_size = false;
            if (ret_file & ATTR_FILE_DATALENGTH) != 0 {
                if cur + 8 > rec_end {
                    return Err(libc::EIO);
                }
                let raw_size = i64::from_ne_bytes(buf[cur..cur + 8].try_into().unwrap());
                if raw_size >= 0 {
                    size = raw_size as u64;
                    has_size = true;
                }
            }

            if !name.is_empty() && name.as_slice() != b"." && name.as_slice() != b".." {
                out.push(DirEntryMeta {
                    name,
                    kind,
                    size,
                    has_size,
                    mtime_sec,
                    mtime_nsec,
                    ctime_sec,
                    ctime_nsec,
                    ino,
                    mode,
                });
            }

            offset = rec_end;
        }
    }

    Ok(out)
}

#[cfg(not(target_os = "macos"))]
fn read_dir_entries(
    dir_path: &Path,
    _read_buf: &mut DirReadBuf,
) -> std::result::Result<Vec<DirEntryMeta>, i32> {
    let cpath = CString::new(dir_path.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)?;
    // SAFETY: `cpath` is NUL-terminated.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    // SAFETY: `fdopendir` takes ownership of `raw_fd` on success.
    let dirp = unsafe { libc::fdopendir(raw_fd) };
    if dirp.is_null() {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        unsafe { libc::close(raw_fd) };
        return Err(err);
    }

    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            unsafe { libc::closedir(self.0) };
        }
    }
    let guard = DirGuard(dirp);
    let dir_fd = unsafe { libc::dirfd(guard.0) };

    let mut out = Vec::new();
    loop {
        // SAFETY: reset thread-local errno to 0 before `readdir` to distinguish
        // EOF from an actual read error.
        #[cfg(target_os = "linux")]
        unsafe {
            *libc::__errno_location() = 0;
        }
        // SAFETY: `guard.0` is a valid open DIR stream.
        let dent = unsafe { libc::readdir(guard.0) };
        if dent.is_null() {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err != 0 {
                return Err(err);
            }
            break;
        }
        // SAFETY: `d_name` is a NUL-terminated string inside `dent`.
        let name_cstr = unsafe { std::ffi::CStr::from_ptr((*dent).d_name.as_ptr()) };
        let name_bytes = name_cstr.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` is valid, `name_cstr` is NUL-terminated.
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                name_cstr.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::ENOENT {
                continue;
            }
            return Err(err);
        }

        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => EntryKind::Regular,
            libc::S_IFDIR => EntryKind::Dir,
            libc::S_IFLNK => EntryKind::Symlink,
            _ => EntryKind::Other,
        };

        #[allow(clippy::unnecessary_cast)]
        out.push(DirEntryMeta {
            name: name_bytes.to_vec(),
            kind,
            size: u64::try_from(st.st_size).unwrap_or(0),
            has_size: true,
            mtime_sec: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec as i64,
            ctime_sec: st.st_ctime as i64,
            ctime_nsec: st.st_ctime_nsec as i64,
            ino: st.st_ino as u64,
            mode: st.st_mode as u32,
        });
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-1 for Git blob verification (zero new crates)
// ---------------------------------------------------------------------------

pub(crate) fn sha1_git_blob(content: &[u8]) -> Oid20 {
    let header = format!("blob {}\0", content.len());
    let mut hasher = Sha1::new();
    hasher.update(header.as_bytes());
    hasher.update(content);
    hasher.finalize()
}

struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().expect("64 bytes");
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> Oid20 {
        let bit_len = self.total_len * 8;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitfast::parse_hex_oid;
    use crate::testgit::{commit_file, git, init_repo};

    fn assert_matches_git2(wt_path: &Path, label: &str) {
        let git2_res = compute_dirty_git2(wt_path);
        let (wt_git, common_git) = resolve_worktree_git_dirs(wt_path).unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        let head_tree = match resolve_head_tree_oid(&wt_git, &common_git) {
            HeadTree::CommitTree(oid) => Some(oid),
            HeadTree::Unborn => None,
            HeadTree::Unknown => panic!("{label}: unknown head tree"),
        };
        let native_res = worktree_dirty_count(wt_path, &wt_git.join("index"), head_tree, &shared);
        if native_res != git2_res {
            let repo = git2::Repository::open(wt_path).unwrap();
            let sts = repo.statuses(Some(&mut dirty_status_options())).unwrap();
            let paths: Vec<_> = sts
                .iter()
                .map(|e| (e.path().unwrap_or("?").to_string(), e.status()))
                .collect();
            panic!(
                "{label}: worktree_dirty_count mismatch (native={native_res:?}, git2={git2_res:?}, git2_entries={paths:?})"
            );
        }

        let fast_dirty = is_dirty_fast(wt_path).ok();
        assert_eq!(
            fast_dirty,
            git2_res.map(|r| r.0),
            "{label}: is_dirty_fast mismatch"
        );
    }

    #[test]
    fn sha1_git_blob_matches_git_hash_object() {
        // Known git blob SHA-1 for "hello\n" = ce013625030ba8dba906f756967f9e9ca394464a
        let expected = parse_hex_oid("ce013625030ba8dba906f756967f9e9ca394464a").unwrap();
        assert_eq!(sha1_git_blob(b"hello\n"), expected);
        // Empty blob = e69de29bb2d1d6434b8b29ae775ad8c2e48c5391
        let empty = parse_hex_oid("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391").unwrap();
        assert_eq!(sha1_git_blob(b""), empty);
    }

    #[test]
    fn differential_parity_with_git2_across_edge_cases() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        // 1. Clean repo
        assert_matches_git2(&main, "clean");

        // 2. Racily-clean same-size edit immediately after commit
        fs::write(main.join("racy.txt"), "aaaa\n").unwrap();
        git(&main, &["add", "racy.txt"]);
        git(&main, &["commit", "-m", "add racy"]);
        assert_matches_git2(&main, "racy-clean-before-edit");
        fs::write(main.join("racy.txt"), "bbbb\n").unwrap();
        assert_matches_git2(&main, "racy-same-size-edit");
        fs::write(main.join("racy.txt"), "aaaa\n").unwrap();
        assert_matches_git2(&main, "racy-reverted-to-identical-bytes");

        // 3. Nested .gitignore with !negation and dir pruning
        fs::write(main.join(".gitignore"), "*.log\n!keep.log\nignored_dir/\n").unwrap();
        fs::create_dir_all(main.join("sub")).unwrap();
        fs::write(
            main.join("sub/.gitignore"),
            "keep.log\n*.tmp\n!nested-ok.tmp\n",
        )
        .unwrap();
        git(&main, &["add", ".gitignore", "sub/.gitignore"]);
        git(&main, &["commit", "-m", "gitignores"]);
        fs::create_dir_all(main.join("ignored_dir/deep")).unwrap();
        fs::write(main.join("ignored_dir/deep/x.txt"), "ignored").unwrap();
        fs::write(main.join("root.log"), "ignored").unwrap();
        fs::write(main.join("sub/keep.log"), "ignored by nested").unwrap();
        fs::write(main.join("sub/skip.tmp"), "ignored by nested").unwrap();
        assert_matches_git2(&main, "ignored-files-and-pruned-dir");

        fs::write(main.join("keep.log"), "unignored").unwrap();
        fs::write(main.join("sub/nested-ok.tmp"), "unignored by nested").unwrap();
        assert_matches_git2(&main, "negated-gitignore-files");
        fs::remove_file(main.join("keep.log")).unwrap();
        fs::remove_file(main.join("sub/nested-ok.tmp")).unwrap();

        // 4. Repo info/exclude
        fs::write(main.join(".git/info/exclude"), "local-secret.txt\n").unwrap();
        fs::write(main.join("local-secret.txt"), "shh").unwrap();
        assert_matches_git2(&main, "repo-info-exclude");

        // 5. Empty untracked dir vs untracked dir collapsing (multiple files = +1)
        fs::create_dir_all(main.join("empty_dir/inner")).unwrap();
        assert_matches_git2(&main, "empty-untracked-dir");
        fs::write(main.join("empty_dir/a.log"), "ignored inside untracked").unwrap();
        assert_matches_git2(&main, "all-ignored-untracked-dir");
        fs::write(main.join("empty_dir/one.txt"), "1").unwrap();
        fs::write(main.join("empty_dir/two.txt"), "2").unwrap();
        fs::write(main.join("empty_dir/inner/three.txt"), "3").unwrap();
        assert_matches_git2(&main, "untracked-dir-collapsed-to-1");
        fs::remove_dir_all(main.join("empty_dir")).unwrap();

        // 6. Staged + unstaged same file (must count as 1!)
        fs::write(main.join("racy.txt"), "staged\n").unwrap();
        git(&main, &["add", "racy.txt"]);
        fs::write(main.join("racy.txt"), "staged-and-unstaged\n").unwrap();
        assert_matches_git2(&main, "staged-plus-unstaged-same-file");
        git(&main, &["checkout", "--", "racy.txt"]);
        git(&main, &["reset", "HEAD", "racy.txt"]);
        git(&main, &["checkout", "--", "racy.txt"]);

        // 7. Filemode executable bit flip
        fs::set_permissions(main.join("racy.txt"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_matches_git2(&main, "filemode-flip");
        fs::set_permissions(main.join("racy.txt"), fs::Permissions::from_mode(0o644)).unwrap();

        // 8. Symlinks (clean & modified)
        std::os::unix::fs::symlink("racy.txt", main.join("link.txt")).unwrap();
        git(&main, &["add", "link.txt"]);
        git(&main, &["commit", "-m", "add symlink"]);
        assert_matches_git2(&main, "clean-symlink");
        fs::remove_file(main.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("README.md", main.join("link.txt")).unwrap();
        assert_matches_git2(&main, "modified-symlink");
        git(&main, &["checkout", "--", "link.txt"]);

        // 9. Deleted tracked file
        fs::remove_file(main.join("racy.txt")).unwrap();
        assert_matches_git2(&main, "deleted-tracked-file");
        git(&main, &["checkout", "--", "racy.txt"]);

        // 10. Force-added tracked file inside ignored directory + ignored sibling
        fs::write(main.join("ignored_dir/tracked.txt"), "v1\n").unwrap();
        git(&main, &["add", "-f", "ignored_dir/tracked.txt"]);
        git(&main, &["commit", "-m", "force tracked in ignored dir"]);
        assert_matches_git2(&main, "tracked-in-ignored-dir-clean");
        fs::write(main.join("ignored_dir/tracked.txt"), "v2-modified\n").unwrap();
        assert_matches_git2(&main, "tracked-in-ignored-dir-dirty");
        git(&main, &["checkout", "--", "ignored_dir/tracked.txt"]);

        // 11. Index v3 & v4 & split index
        for ver in ["3", "4"] {
            git(&main, &["update-index", "--index-version", ver]);
            assert_matches_git2(&main, &format!("index-v{ver}-clean"));
            fs::write(main.join("racy.txt"), "v-dirty\n").unwrap();
            assert_matches_git2(&main, &format!("index-v{ver}-dirty"));
            git(&main, &["checkout", "--", "racy.txt"]);
        }
        git(&main, &["update-index", "--split-index"]);
        assert_matches_git2(&main, "split-index-clean");
        fs::write(main.join("racy.txt"), "split-dirty\n").unwrap();
        assert_matches_git2(&main, "split-index-dirty");
        git(&main, &["checkout", "--", "racy.txt"]);
        git(&main, &["update-index", "--no-split-index"]);

        // 12. skip-worktree
        git(&main, &["update-index", "--skip-worktree", "racy.txt"]);
        fs::remove_file(main.join("racy.txt")).unwrap();
        assert_matches_git2(&main, "skip-worktree-deleted");
        git(&main, &["update-index", "--no-skip-worktree", "racy.txt"]);
        git(&main, &["checkout", "--", "racy.txt"]);

        // 13. CRLF / core.autocrlf = true
        git(&main, &["config", "core.autocrlf", "true"]);
        fs::write(main.join("racy.txt"), "aaaa\r\n").unwrap();
        assert_matches_git2(&main, "autocrlf-crlf-clean");
        git(&main, &["config", "--unset", "core.autocrlf"]);
        git(&main, &["checkout", "--", "racy.txt"]);

        // 14. Submodule excluded
        let sub_src = tmp.path().join("sub-repo");
        init_repo(&sub_src);
        git(
            &main,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                sub_src.to_str().unwrap(),
                "deps/submod",
            ],
        );
        git(&main, &["commit", "-m", "add submodule"]);
        // Dirty the submodule worktree — must still be excluded!
        fs::write(main.join("deps/submod/dirty-sub.txt"), "x").unwrap();
        assert_matches_git2(&main, "dirty-submodule-excluded");

        // 15. Merge conflict (unmerged stages)
        git(&main, &["checkout", "-b", "branch-a"]);
        fs::write(main.join("conflict.txt"), "from a\n").unwrap();
        git(&main, &["add", "conflict.txt"]);
        git(&main, &["commit", "-m", "a"]);
        git(&main, &["checkout", "main"]);
        fs::write(main.join("conflict.txt"), "from main\n").unwrap();
        git(&main, &["add", "conflict.txt"]);
        git(&main, &["commit", "-m", "main"]);
        let merge_out = std::process::Command::new("git")
            .args(["-c", "commit.gpgsign=false", "merge", "--no-ff", "branch-a"])
            .current_dir(&main)
            .env("GIT_AUTHOR_NAME", "wtm test")
            .env("GIT_AUTHOR_EMAIL", "wtm@example.invalid")
            .env("GIT_COMMITTER_NAME", "wtm test")
            .env("GIT_COMMITTER_EMAIL", "wtm@example.invalid")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("failed to run git merge");
        assert!(
            !merge_out.status.success() && main.join(".git/MERGE_HEAD").exists(),
            "expected deterministic merge conflict, got status={:?} stdout={} stderr={}",
            merge_out.status,
            String::from_utf8_lossy(&merge_out.stdout),
            String::from_utf8_lossy(&merge_out.stderr),
        );
        assert_matches_git2(&main, "merge-conflict");
        git(&main, &["merge", "--abort"]);

        // 16. Global excludes via core.excludesFile
        let global_ig = tmp.path().join("global-ignore");
        fs::write(&global_ig, "*.globally_ignored\n").unwrap();
        git(
            &main,
            &["config", "core.excludesFile", global_ig.to_str().unwrap()],
        );
        fs::write(main.join("foo.globally_ignored"), "x").unwrap();
        assert_matches_git2(&main, "global-excludes-file");

        // 17. Unreadable / non-repository directory returns None (never clean!)
        let non_repo = tmp.path().join("not-a-repo");
        fs::create_dir(&non_repo).unwrap();
        let repo_cfg = RepoConfig::load(&main.join(".git"));
        let shared = SharedStatusContext::load(&main.join(".git"), &repo_cfg);
        assert!(
            worktree_dirty_count(&non_repo, &non_repo.join(".git/index"), None, &shared).is_none()
        );
        assert!(is_dirty_fast(&non_repo).is_err());

        // 18. Linked worktree with empty commit + untracked file
        let linked = tmp.path().join("linked-wt");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "linked-br",
                linked.to_str().unwrap(),
            ],
        );
        assert_matches_git2(&linked, "linked-worktree-clean");
        commit_file(&linked, "linked-c.txt");
        assert_matches_git2(&linked, "linked-worktree-after-commit");
        fs::write(linked.join("new.txt"), "dirty").unwrap();
        assert_matches_git2(&linked, "linked-worktree-dirty");
    }

    #[test]
    fn native_fast_path_fires_without_git2_fallback_on_normal_and_empty_repos() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-b", "main"]);
        git(&main, &["commit", "--allow-empty", "-m", "empty"]);

        // Empty-tree repo (no .git/index) must hit native fast path, NOT fallback.
        let (wt_git, common_git) = resolve_worktree_git_dirs(&main).unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        let HeadTree::CommitTree(empty_tree) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected empty tree");
        };
        assert!(matches!(
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                Some(empty_tree),
                &shared,
                false
            ),
            NativeScan::Count(0)
        ));

        // Normal repo with tracked files + untracked dir must hit native fast path.
        fs::create_dir_all(main.join("src")).unwrap();
        commit_file(&main, "src/lib.rs");
        let HeadTree::CommitTree(tree2) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected tree");
        };
        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree2), &shared, false),
            NativeScan::Count(0)
        ));

        fs::write(main.join("src/lib.rs"), "edited\n").unwrap();
        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree2), &shared, false),
            NativeScan::Count(1)
        ));

        // Staged changes (HEAD != TREE) must cleanly fall back to git2.
        git(&main, &["add", "src/lib.rs"]);
        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree2), &shared, false),
            NativeScan::Fallback
        ));
    }

    #[test]
    fn global_lfs_filter_without_attributes_uses_native_fast_path() {
        struct EnvGuard {
            key: &'static str,
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let global_cfg = tmp.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            r#"[filter "lfs"]
    clean = git-lfs clean -- %f
    smudge = git-lfs smudge -- %f
    process = git-lfs filter-process
    required = true
[safe]
    directory = *
[init]
    defaultBranch = main
[core]
    autocrlf = false
    eol = lf
"#,
        )
        .unwrap();

        let _guard = EnvGuard {
            key: "GIT_CONFIG_GLOBAL",
            prev: std::env::var_os("GIT_CONFIG_GLOBAL"),
        };
        std::env::set_var("GIT_CONFIG_GLOBAL", &global_cfg);

        let main = tmp.path().join("main");
        init_repo(&main);
        commit_file(&main, "app.rs");

        let (wt_git, common_git) = resolve_worktree_git_dirs(&main).unwrap();
        let HeadTree::CommitTree(tree) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected commit tree");
        };

        // Modify tracked file so check_tracked_entry takes the stat-dirty / SHA-1 path.
        fs::write(main.join("app.rs"), "modified\n").unwrap();

        // Global `[filter "lfs"]` with NO attributes files must stay on the native fast path.
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        assert!(
            matches!(
                scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
                NativeScan::Count(1)
            ),
            "inert global [filter \"lfs\"] without attributes must not force fallback"
        );

        // Adding a `.gitattributes` rule must force fallback to git2.
        fs::write(main.join(".gitattributes"), "* filter=lfs\n").unwrap();
        assert!(
            matches!(
                scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
                NativeScan::Fallback
            ),
            "worktree .gitattributes with filter=lfs must fall back to git2"
        );
        fs::remove_file(main.join(".gitattributes")).unwrap();

        // A comment-only `core.attributesFile` stays on the native fast path;
        // an active rule in `core.attributesFile` falls back to git2.
        let custom_attrs = tmp.path().join("custom.gitattributes");
        fs::write(&custom_attrs, "# comment only\n\n").unwrap();
        git(
            &main,
            &[
                "config",
                "core.attributesFile",
                custom_attrs.to_str().unwrap(),
            ],
        );
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
            NativeScan::Count(1)
        ));

        fs::write(&custom_attrs, "*.rs filter=lfs\n").unwrap();
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
            NativeScan::Fallback
        ));

        // Removing `core.attributesFile` and adding `.git/info/attributes` falls back.
        git(&main, &["config", "--unset", "core.attributesFile"]);
        fs::write(common_git.join("info/attributes"), "*.rs filter=lfs\n").unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
            NativeScan::Fallback
        ));
    }

    #[test]
    fn ignorecase_gitignore_negation_matches_git2() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        git(&main, &["config", "core.ignorecase", "true"]);
        fs::write(main.join(".gitignore"), "*.log\n!Keep.log\n").unwrap();
        git(&main, &["add", ".gitignore"]);
        git(&main, &["commit", "-m", "add gitignore"]);

        fs::write(main.join("keep.log"), "must not be ignored\n").unwrap();
        fs::write(main.join("drop.LOG"), "ignored\n").unwrap();

        let (wt_git, common_git) = resolve_worktree_git_dirs(&main).unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        let HeadTree::CommitTree(tree) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected tree");
        };

        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
            NativeScan::Count(1)
        ));
        assert_eq!(compute_dirty_git2(&main), Some((true, 1)));
        assert_matches_git2(&main, "ignorecase-negation");
    }

    #[test]
    fn invalid_utf8_gitignore_triggers_fallback_with_git2_parity() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        // Invalid UTF-8 bytes in `.gitignore` followed by a real rule.
        fs::write(main.join(".gitignore"), b"\xff\xfe\n*.ignored\n").unwrap();
        git(&main, &["add", ".gitignore"]);
        git(&main, &["commit", "-m", "non-utf8 gitignore"]);

        fs::write(main.join("a.ignored"), "ignored\n").unwrap();

        let (wt_git, common_git) = resolve_worktree_git_dirs(&main).unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        let HeadTree::CommitTree(tree) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected tree");
        };

        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
            NativeScan::Fallback
        ));
        assert_matches_git2(&main, "non-utf8-gitignore");
    }

    #[test]
    fn fifos_are_skipped_matching_git2_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let root_fifo = main.join("pipe.fifo");
        let sub_dir = main.join("only-fifo-dir");
        fs::create_dir(&sub_dir).unwrap();
        let sub_fifo = sub_dir.join("nested.fifo");

        for p in [&root_fifo, &sub_fifo] {
            let cpath = CString::new(p.as_os_str().as_bytes()).unwrap();
            // SAFETY: valid NUL-terminated path in temp directory.
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        }

        let (wt_git, common_git) = resolve_worktree_git_dirs(&main).unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        let HeadTree::CommitTree(tree) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected tree");
        };

        assert!(matches!(
            scan_worktree_native(&main, &wt_git.join("index"), Some(tree), &shared, false),
            NativeScan::Count(0)
        ));
        assert_eq!(compute_dirty_git2(&main), Some((false, 0)));
        assert_matches_git2(&main, "fifo-skipped");
    }
}
