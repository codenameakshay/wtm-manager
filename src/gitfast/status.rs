//! Native high-throughput worktree dirty-status engine:
//! - macOS `getattrlistbulk(2)` (1 kernel call per batch of entries with full
//!   name/type/size/mtime/ctime/ino/mode, zero per-file `stat` calls);
//! - Linux `openat` + `readdir` + `fstatat(AT_SYMLINK_NOFOLLOW)`;
//! - zero-allocation thread-local scratch arena (`bulk_buf`, flat `names_arena`,
//!   `entries_arena`, `rel_buf`, `seen`, `cstr_buf`) with `openat` fd recursion;
//! - O(1) `HEAD == Index` proof via `.git/index` `TREE` cache-tree;
//! - narrowed `[dir_lo..dir_hi]` binary search per directory;
//! - stat-validated 4-layer `.gitignore` matching with tracked-prefix pruning;
//! - pure-Rust SHA-1 verification for racily-clean/stat-dirty files when no
//!   text conversion or filters apply;
//! - sound per-worktree `git2` fallback for every edge case.

use std::cell::RefCell;
use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::cache::{get_or_load_ignore_with_stamp, BulkStamp, CachedIgnore};
use super::config::{RepoConfig, StatusConfig};
use super::gitignore::{BaseIgnores, IgnoreFile, IgnoreLoad, IgnoreStack};
use super::index::{load_index_with_hint, IndexEntry, IndexLoad, ParsedIndex, EMPTY_TREE_OID};
use super::refs::RefTable;
use super::Oid20;
use crate::error::Result;
use crate::worktree::dirty_status_options;

/// Repo-wide status configuration and base ignore rules, computed ONCE per
/// `worktree::list` call and shared read-only across rayon workers.
pub(crate) struct SharedStatusContext {
    pub(crate) status_cfg: Arc<StatusConfig>,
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
    index_stamp_hint: Option<Option<BulkStamp>>,
    head_tree_oid: Option<Oid20>,
    shared: &SharedStatusContext,
) -> Option<(bool, usize)> {
    if shared.force_git2 {
        return compute_dirty_git2(wt_path);
    }
    match scan_worktree_native(
        wt_path,
        index_path,
        index_stamp_hint,
        head_tree_oid,
        shared,
        false,
    ) {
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
    match scan_worktree_native(wt_path, &index_path, None, head_tree_oid, &shared, true) {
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
        let line = head_content.lines().next().unwrap_or("").trim();
        if line.starts_with("ref:") {
            return HeadTree::Unborn;
        }
        return HeadTree::Unknown;
    };

    if let Some((_, tree)) = super::cache::get_commit_meta(&oid) {
        return HeadTree::CommitTree(tree);
    }

    if let Some(cg) = super::commit_graph::CommitGraph::load(common_git_dir) {
        if let Some(idx) = cg.lookup(&oid) {
            let tree = cg.root_tree_oid(idx);
            super::cache::put_commit_meta(oid, (cg.commit_time(idx), tree));
            return HeadTree::CommitTree(tree);
        }
    }

    let Ok(repo) = git2::Repository::open_bare(common_git_dir) else {
        return HeadTree::Unknown;
    };
    let Ok(commit) = repo.find_commit(super::to_git2_oid(oid)) else {
        return HeadTree::Unknown;
    };
    match super::from_git2_oid(commit.tree_id()) {
        Some(tree_oid) => {
            super::cache::put_commit_meta(oid, (commit.time().seconds(), tree_oid));
            HeadTree::CommitTree(tree_oid)
        }
        None => HeadTree::Unknown,
    }
}

enum NativeScan {
    Count(usize),
    Fallback,
    Unreadable,
}

// ---------------------------------------------------------------------------
// Thread-local reusable scratch buffers (zero heap allocs per worktree/file!)
// ---------------------------------------------------------------------------

struct WalkScratch {
    #[cfg(target_os = "macos")]
    bulk_buf: Vec<u8>,
    names_arena: Vec<u8>,
    entries_arena: Vec<FlatDirEntry>,
    rel_buf: Vec<u8>,
    seen: Vec<bool>,
    cstr_buf: Vec<u8>,
}

impl WalkScratch {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            bulk_buf: vec![0u8; 64 * 1024],
            names_arena: Vec::with_capacity(8 * 1024),
            entries_arena: Vec::with_capacity(256),
            rel_buf: Vec::with_capacity(256),
            seen: Vec::new(),
            cstr_buf: Vec::with_capacity(128),
        }
    }

    fn reset(&mut self, entry_count: usize) {
        self.names_arena.clear();
        self.entries_arena.clear();
        self.rel_buf.clear();
        self.seen.clear();
        self.seen.resize(entry_count, false);
    }
}

thread_local! {
    static WALK_SCRATCH: RefCell<WalkScratch> = RefCell::new(WalkScratch::new());
}

#[derive(Clone, Copy)]
struct FlatDirEntry {
    name_start: usize,
    name_len: usize,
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

impl FlatDirEntry {
    #[inline]
    fn bulk_stamp(&self) -> BulkStamp {
        BulkStamp {
            ino: self.ino,
            size: self.size,
            mtime_sec: self.mtime_sec,
            mtime_nsec: self.mtime_nsec,
            ctime_sec: self.ctime_sec,
            ctime_nsec: self.ctime_nsec,
        }
    }
}

fn scan_worktree_native(
    wt_path: &Path,
    index_path: &Path,
    index_stamp_hint: Option<Option<BulkStamp>>,
    head_tree_oid: Option<Oid20>,
    shared: &SharedStatusContext,
    short_circuit: bool,
) -> NativeScan {
    let index: Arc<ParsedIndex> = match load_index_with_hint(index_path, index_stamp_hint) {
        IndexLoad::Parsed(idx) => {
            match head_tree_oid {
                Some(ht) => {
                    if idx.root_tree_oid != Some(ht) {
                        return NativeScan::Fallback;
                    }
                }
                None => {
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

    let Some(root_fd) = open_dir_path(wt_path) else {
        return NativeScan::Unreadable;
    };

    WALK_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.reset(index.entries.len());

        let mut state = WalkState {
            wt_root: wt_path,
            index: &index,
            cfg: &shared.status_cfg,
            ignores: IgnoreStack::new(&shared.base_ignores, shared.status_cfg.ignorecase),
            has_gitattributes: shared.repo_has_attributes || index.has_gitattributes,
            used_sha1_check: false,
            short_circuit,
            dirty_count: 0,
            scratch: &mut scratch,
        };

        let total = index.entries.len();
        match state.walk_dir(root_fd.as_raw_fd(), 0, total, false) {
            WalkOutcome::Ok => {}
            WalkOutcome::ShortCircuit => return NativeScan::Count(state.dirty_count.max(1)),
            WalkOutcome::Fallback => return NativeScan::Fallback,
            WalkOutcome::Unreadable => return NativeScan::Unreadable,
        }

        // Any non-submodule, non-assume-valid tracked entry not visited on disk
        // has been deleted from the working tree.
        for (idx, entry) in index.entries.iter().enumerate() {
            if !state.scratch.seen[idx] && !entry.assume_valid && !entry.is_submodule() {
                state.dirty_count += 1;
                if short_circuit {
                    return NativeScan::Count(1);
                }
            }
        }

        NativeScan::Count(state.dirty_count)
    })
}

enum WalkOutcome {
    Ok,
    ShortCircuit,
    Fallback,
    Unreadable,
}

struct WalkState<'a> {
    wt_root: &'a Path,
    index: &'a ParsedIndex,
    cfg: &'a StatusConfig,
    ignores: IgnoreStack<'a>,
    has_gitattributes: bool,
    used_sha1_check: bool,
    short_circuit: bool,
    dirty_count: usize,
    scratch: &'a mut WalkScratch,
}

impl WalkState<'_> {
    fn walk_dir(
        &mut self,
        dir_fd: RawFd,
        dir_lo: usize,
        dir_hi: usize,
        parent_ignored: bool,
    ) -> WalkOutcome {
        let base_entries = self.scratch.entries_arena.len();
        let base_names = self.scratch.names_arena.len();
        let dir_rel_len = self.scratch.rel_buf.len();
        let is_root = dir_rel_len == 0;

        if let Err(e) = read_dir_entries_fd(dir_fd, self.scratch) {
            self.scratch.entries_arena.truncate(base_entries);
            self.scratch.names_arena.truncate(base_names);
            return if is_root || e == libc::EACCES || e == libc::EPERM {
                WalkOutcome::Unreadable
            } else {
                WalkOutcome::Fallback
            };
        }

        let end_entries = self.scratch.entries_arena.len();
        let sensitive_non_ascii = self.cfg.ignorecase || self.cfg.precomposeunicode;
        let saved_ignore_len = self.ignores.len();

        // Pass 1: detect `.git` (required at root, fallback in subdirs),
        // `.gitignore`, `.gitattributes`, and non-ASCII names.
        let mut saw_root_dot_git = !is_root;
        let mut gitignore_entry: Option<FlatDirEntry> = None;

        for i in base_entries..end_entries {
            let entry = self.scratch.entries_arena[i];
            let name =
                &self.scratch.names_arena[entry.name_start..entry.name_start + entry.name_len];
            if sensitive_non_ascii && name.iter().any(|&b| b >= 0x80) {
                self.scratch.entries_arena.truncate(base_entries);
                self.scratch.names_arena.truncate(base_names);
                return WalkOutcome::Fallback;
            }
            if name == b".git" {
                if is_root {
                    saw_root_dot_git = true;
                } else {
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return WalkOutcome::Fallback;
                }
            } else if name == b".gitignore" {
                gitignore_entry = Some(entry);
            } else if name == b".gitattributes" {
                self.has_gitattributes = true;
                if self.used_sha1_check {
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return WalkOutcome::Fallback;
                }
            }
        }

        if !saw_root_dot_git {
            self.scratch.entries_arena.truncate(base_entries);
            self.scratch.names_arena.truncate(base_names);
            return WalkOutcome::Unreadable;
        }

        if let Some(gi) = gitignore_entry {
            match self.load_gitignore_at(dir_fd, gi) {
                CachedIgnore::Loaded(ig) => {
                    if self.cfg.ignorecase && ig.has_non_ascii() {
                        self.ignores.truncate(saved_ignore_len);
                        self.scratch.entries_arena.truncate(base_entries);
                        self.scratch.names_arena.truncate(base_names);
                        return WalkOutcome::Fallback;
                    }
                    self.ignores.push(ig);
                }
                CachedIgnore::Empty => {}
                CachedIgnore::Fallback => {
                    self.ignores.truncate(saved_ignore_len);
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return WalkOutcome::Fallback;
                }
            }
        }

        let prefix_len = if is_root { 0 } else { dir_rel_len + 1 };

        // Pass 2: evaluate every directory entry against the narrowed index
        // slice `[dir_lo..dir_hi]` and ignore stack.
        for i in base_entries..end_entries {
            let entry = self.scratch.entries_arena[i];
            let name_start = entry.name_start;
            let name_end = name_start + entry.name_len;

            if is_root && &self.scratch.names_arena[name_start..name_end] == b".git" {
                continue;
            }

            // Push `entry.name` onto reusable `rel_buf`.
            if !is_root {
                self.scratch.rel_buf.push(b'/');
            }
            self.scratch
                .rel_buf
                .extend_from_slice(&self.scratch.names_arena[name_start..name_end]);

            if entry.kind == EntryKind::Dir {
                let name_slice = &self.scratch.names_arena[name_start..name_end];
                if let Some(idx) = self
                    .index
                    .find_exact_in_range(dir_lo, dir_hi, prefix_len, name_slice)
                {
                    self.scratch.seen[idx] = true;
                    let idx_entry = &self.index.entries[idx];
                    if idx_entry.is_submodule() || idx_entry.assume_valid {
                        self.scratch.rel_buf.truncate(dir_rel_len);
                        continue;
                    }
                    // Tracked regular file/symlink replaced by a directory -> dirty!
                    self.dirty_count += 1;
                    self.scratch.rel_buf.truncate(dir_rel_len);
                    if self.short_circuit {
                        self.ignores.truncate(saved_ignore_len);
                        self.scratch.entries_arena.truncate(base_entries);
                        self.scratch.names_arena.truncate(base_names);
                        return WalkOutcome::ShortCircuit;
                    }
                    continue;
                }

                let (sub_lo, sub_hi) =
                    self.index
                        .subdir_range(dir_lo, dir_hi, &self.scratch.rel_buf);
                if sub_lo == sub_hi {
                    // Untracked directory (zero tracked entries under prefix).
                    let name_slice = &self.scratch.names_arena[name_start..name_end];
                    if self.cfg.ignorecase
                        && self.index.has_case_insensitive_collision_in_range(
                            dir_lo, dir_hi, prefix_len, name_slice,
                        )
                    {
                        self.scratch.rel_buf.truncate(dir_rel_len);
                        self.ignores.truncate(saved_ignore_len);
                        self.scratch.entries_arena.truncate(base_entries);
                        self.scratch.names_arena.truncate(base_names);
                        return WalkOutcome::Fallback;
                    }
                    if parent_ignored || self.ignores.is_ignored(&self.scratch.rel_buf, true) {
                        self.scratch.rel_buf.truncate(dir_rel_len);
                        continue;
                    }
                    let Some(sub_fd) =
                        open_child_dir_at(dir_fd, self.scratch, name_start, name_end)
                    else {
                        self.scratch.rel_buf.truncate(dir_rel_len);
                        self.ignores.truncate(saved_ignore_len);
                        self.scratch.entries_arena.truncate(base_entries);
                        self.scratch.names_arena.truncate(base_names);
                        return WalkOutcome::Fallback;
                    };
                    match self.untracked_dir_has_visible_file(sub_fd.as_raw_fd()) {
                        UntrackedDirResult::HasVisibleFile => {
                            self.dirty_count += 1;
                            if self.short_circuit {
                                self.scratch.rel_buf.truncate(dir_rel_len);
                                self.ignores.truncate(saved_ignore_len);
                                self.scratch.entries_arena.truncate(base_entries);
                                self.scratch.names_arena.truncate(base_names);
                                return WalkOutcome::ShortCircuit;
                            }
                        }
                        UntrackedDirResult::EmptyOrAllIgnored => {}
                        UntrackedDirResult::Fallback => {
                            self.scratch.rel_buf.truncate(dir_rel_len);
                            self.ignores.truncate(saved_ignore_len);
                            self.scratch.entries_arena.truncate(base_entries);
                            self.scratch.names_arena.truncate(base_names);
                            return WalkOutcome::Fallback;
                        }
                    }
                    self.scratch.rel_buf.truncate(dir_rel_len);
                    continue;
                }

                // Tracked directory: recurse with narrowed `[sub_lo..sub_hi]`
                // via `openat(dir_fd, name)`.
                let child_ignored =
                    parent_ignored || self.ignores.is_ignored(&self.scratch.rel_buf, true);
                let Some(sub_fd) = open_child_dir_at(dir_fd, self.scratch, name_start, name_end)
                else {
                    self.scratch.rel_buf.truncate(dir_rel_len);
                    self.ignores.truncate(saved_ignore_len);
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return WalkOutcome::Fallback;
                };
                let outcome = self.walk_dir(sub_fd.as_raw_fd(), sub_lo, sub_hi, child_ignored);
                self.scratch.rel_buf.truncate(dir_rel_len);
                match outcome {
                    WalkOutcome::Ok => {}
                    other => {
                        self.ignores.truncate(saved_ignore_len);
                        self.scratch.entries_arena.truncate(base_entries);
                        self.scratch.names_arena.truncate(base_names);
                        return other;
                    }
                }
                continue;
            }

            // Regular file, symlink, or special entry.
            let name_slice = &self.scratch.names_arena[name_start..name_end];
            if let Some(idx) = self
                .index
                .find_exact_in_range(dir_lo, dir_hi, prefix_len, name_slice)
            {
                self.scratch.seen[idx] = true;
                let idx_entry = &self.index.entries[idx];
                if !idx_entry.assume_valid && !idx_entry.is_submodule() {
                    match self.check_tracked_entry(idx_entry, &entry, dir_fd) {
                        EntryCheck::Clean => {}
                        EntryCheck::Dirty => {
                            self.dirty_count += 1;
                            if self.short_circuit {
                                self.scratch.rel_buf.truncate(dir_rel_len);
                                self.ignores.truncate(saved_ignore_len);
                                self.scratch.entries_arena.truncate(base_entries);
                                self.scratch.names_arena.truncate(base_names);
                                return WalkOutcome::ShortCircuit;
                            }
                        }
                        EntryCheck::Fallback => {
                            self.scratch.rel_buf.truncate(dir_rel_len);
                            self.ignores.truncate(saved_ignore_len);
                            self.scratch.entries_arena.truncate(base_entries);
                            self.scratch.names_arena.truncate(base_names);
                            return WalkOutcome::Fallback;
                        }
                    }
                }
            } else {
                if self.cfg.ignorecase
                    && self.index.has_case_insensitive_collision_in_range(
                        dir_lo, dir_hi, prefix_len, name_slice,
                    )
                {
                    self.scratch.rel_buf.truncate(dir_rel_len);
                    self.ignores.truncate(saved_ignore_len);
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return WalkOutcome::Fallback;
                }
                // Match libgit2: skip sockets, FIFOs, and device nodes when
                // enumerating untracked entries.
                if entry.kind == EntryKind::Other {
                    self.scratch.rel_buf.truncate(dir_rel_len);
                    continue;
                }
                if !parent_ignored && !self.ignores.is_ignored(&self.scratch.rel_buf, false) {
                    self.dirty_count += 1;
                    if self.short_circuit {
                        self.scratch.rel_buf.truncate(dir_rel_len);
                        self.ignores.truncate(saved_ignore_len);
                        self.scratch.entries_arena.truncate(base_entries);
                        self.scratch.names_arena.truncate(base_names);
                        return WalkOutcome::ShortCircuit;
                    }
                }
            }

            self.scratch.rel_buf.truncate(dir_rel_len);
        }

        self.ignores.truncate(saved_ignore_len);
        self.scratch.entries_arena.truncate(base_entries);
        self.scratch.names_arena.truncate(base_names);
        WalkOutcome::Ok
    }

    fn load_gitignore_at(&mut self, dir_fd: RawFd, entry: FlatDirEntry) -> CachedIgnore {
        // Compute cache path `<wt_root>/<rel_buf>/.gitignore` (only runs when a
        // `.gitignore` file actually exists in this directory).
        let gi_path = if self.scratch.rel_buf.is_empty() {
            self.wt_root.join(".gitignore")
        } else {
            use std::ffi::OsStr;
            self.wt_root
                .join(OsStr::from_bytes(&self.scratch.rel_buf))
                .join(".gitignore")
        };
        let stamp = entry.bulk_stamp();
        let base_dir = self.scratch.rel_buf.as_slice();
        get_or_load_ignore_with_stamp(&gi_path, base_dir, stamp, || {
            let content = match read_file_at_to_string(dir_fd, c".gitignore") {
                Ok(c) => c,
                Err(ReadFileAtError::NotFound) => return IgnoreLoad::Empty,
                Err(ReadFileAtError::Fallback) => return IgnoreLoad::Fallback,
            };
            let Some(parsed) = IgnoreFile::parse(base_dir.to_vec(), &content) else {
                return IgnoreLoad::Fallback;
            };
            if parsed.is_empty() {
                IgnoreLoad::Empty
            } else {
                IgnoreLoad::Loaded(parsed)
            }
        })
    }

    fn untracked_dir_has_visible_file(&mut self, dir_fd: RawFd) -> UntrackedDirResult {
        let base_entries = self.scratch.entries_arena.len();
        let base_names = self.scratch.names_arena.len();
        let dir_rel_len = self.scratch.rel_buf.len();

        if read_dir_entries_fd(dir_fd, self.scratch).is_err() {
            self.scratch.entries_arena.truncate(base_entries);
            self.scratch.names_arena.truncate(base_names);
            return UntrackedDirResult::Fallback;
        }

        let end_entries = self.scratch.entries_arena.len();
        let sensitive_non_ascii = self.cfg.ignorecase || self.cfg.precomposeunicode;
        let saved_len = self.ignores.len();

        let mut gitignore_entry: Option<FlatDirEntry> = None;
        for i in base_entries..end_entries {
            let entry = self.scratch.entries_arena[i];
            let name =
                &self.scratch.names_arena[entry.name_start..entry.name_start + entry.name_len];
            if sensitive_non_ascii && name.iter().any(|&b| b >= 0x80) {
                self.scratch.entries_arena.truncate(base_entries);
                self.scratch.names_arena.truncate(base_names);
                return UntrackedDirResult::Fallback;
            }
            if name == b".git" {
                self.scratch.entries_arena.truncate(base_entries);
                self.scratch.names_arena.truncate(base_names);
                return UntrackedDirResult::Fallback;
            }
            if name == b".gitignore" {
                gitignore_entry = Some(entry);
            }
        }

        if let Some(gi) = gitignore_entry {
            match self.load_gitignore_at(dir_fd, gi) {
                CachedIgnore::Loaded(ig) => {
                    if self.cfg.ignorecase && ig.has_non_ascii() {
                        self.ignores.truncate(saved_len);
                        self.scratch.entries_arena.truncate(base_entries);
                        self.scratch.names_arena.truncate(base_names);
                        return UntrackedDirResult::Fallback;
                    }
                    self.ignores.push(ig);
                }
                CachedIgnore::Empty => {}
                CachedIgnore::Fallback => {
                    self.ignores.truncate(saved_len);
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return UntrackedDirResult::Fallback;
                }
            }
        }

        // First scan files so we can return immediately without opening subdirs.
        for i in base_entries..end_entries {
            let entry = self.scratch.entries_arena[i];
            if entry.kind == EntryKind::Dir || entry.kind == EntryKind::Other {
                continue;
            }
            self.scratch.rel_buf.push(b'/');
            self.scratch.rel_buf.extend_from_slice(
                &self.scratch.names_arena[entry.name_start..entry.name_start + entry.name_len],
            );
            let visible = !self.ignores.is_ignored(&self.scratch.rel_buf, false);
            self.scratch.rel_buf.truncate(dir_rel_len);
            if visible {
                self.ignores.truncate(saved_len);
                self.scratch.entries_arena.truncate(base_entries);
                self.scratch.names_arena.truncate(base_names);
                return UntrackedDirResult::HasVisibleFile;
            }
        }

        // Recurse into non-ignored subdirectories.
        for i in base_entries..end_entries {
            let entry = self.scratch.entries_arena[i];
            if entry.kind != EntryKind::Dir {
                continue;
            }
            let name_start = entry.name_start;
            let name_end = name_start + entry.name_len;
            self.scratch.rel_buf.push(b'/');
            self.scratch
                .rel_buf
                .extend_from_slice(&self.scratch.names_arena[name_start..name_end]);
            let ignored = self.ignores.is_ignored(&self.scratch.rel_buf, true);
            if ignored {
                self.scratch.rel_buf.truncate(dir_rel_len);
                continue;
            }
            let Some(sub_fd) = open_child_dir_at(dir_fd, self.scratch, name_start, name_end) else {
                self.scratch.rel_buf.truncate(dir_rel_len);
                self.ignores.truncate(saved_len);
                self.scratch.entries_arena.truncate(base_entries);
                self.scratch.names_arena.truncate(base_names);
                return UntrackedDirResult::Fallback;
            };
            let res = self.untracked_dir_has_visible_file(sub_fd.as_raw_fd());
            self.scratch.rel_buf.truncate(dir_rel_len);
            match res {
                UntrackedDirResult::HasVisibleFile => {
                    self.ignores.truncate(saved_len);
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return UntrackedDirResult::HasVisibleFile;
                }
                UntrackedDirResult::Fallback => {
                    self.ignores.truncate(saved_len);
                    self.scratch.entries_arena.truncate(base_entries);
                    self.scratch.names_arena.truncate(base_names);
                    return UntrackedDirResult::Fallback;
                }
                UntrackedDirResult::EmptyOrAllIgnored => {}
            }
        }

        self.ignores.truncate(saved_len);
        self.scratch.entries_arena.truncate(base_entries);
        self.scratch.names_arena.truncate(base_names);
        UntrackedDirResult::EmptyOrAllIgnored
    }

    fn check_tracked_entry(
        &mut self,
        idx: &IndexEntry,
        disk: &FlatDirEntry,
        dir_fd: RawFd,
    ) -> EntryCheck {
        if idx.is_symlink() {
            if disk.kind != EntryKind::Symlink {
                return EntryCheck::Dirty;
            }
        } else if disk.kind != EntryKind::Regular {
            return EntryCheck::Dirty;
        }

        if !idx.is_symlink() && self.cfg.filemode {
            let want_exec = (idx.mode & 0o111) != 0;
            let have_exec = (disk.mode & 0o100) != 0;
            if want_exec != have_exec {
                return EntryCheck::Dirty;
            }
        }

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

        let name_start = disk.name_start;
        let name_end = name_start + disk.name_len;

        if idx.is_symlink() {
            let Some(oid) = sha1_symlink_at(dir_fd, self.scratch, name_start, name_end) else {
                return EntryCheck::Fallback;
            };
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

        let expected_size = disk.has_size.then_some(disk.size);
        let Some(oid) = sha1_file_at(dir_fd, self.scratch, name_start, name_end, expected_size)
        else {
            return EntryCheck::Fallback;
        };
        self.used_sha1_check = true;
        if oid == idx.oid {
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

// ---------------------------------------------------------------------------
// Directory-fd open/read/readlink helpers
// ---------------------------------------------------------------------------

fn open_dir_path(path: &Path) -> Option<OwnedFd> {
    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `cpath` is NUL-terminated.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        None
    } else {
        // SAFETY: `fd` is owned exclusively here.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn open_child_dir_at(
    dir_fd: RawFd,
    scratch: &mut WalkScratch,
    name_start: usize,
    name_end: usize,
) -> Option<OwnedFd> {
    // Copy name into cstr_buf without overlapping borrow.
    scratch.cstr_buf.clear();
    scratch
        .cstr_buf
        .extend_from_slice(&scratch.names_arena[name_start..name_end]);
    if scratch.cstr_buf.contains(&0) {
        return None;
    }
    scratch.cstr_buf.push(0);
    // SAFETY: `dir_fd` is valid and `cstr_buf` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            scratch.cstr_buf.as_ptr().cast::<libc::c_char>(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        None
    } else {
        // SAFETY: `fd` is owned exclusively here.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

enum ReadFileAtError {
    NotFound,
    Fallback,
}

fn read_file_at_to_string(
    dir_fd: RawFd,
    name: &std::ffi::CStr,
) -> std::result::Result<String, ReadFileAtError> {
    // SAFETY: `dir_fd` is valid and `name` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return if err == libc::ENOENT {
            Err(ReadFileAtError::NotFound)
        } else {
            Err(ReadFileAtError::Fallback)
        };
    }
    // SAFETY: `fd` is owned exclusively here.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return Err(ReadFileAtError::Fallback);
    }

    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = unsafe {
            libc::read(
                owned.as_raw_fd(),
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                chunk.len(),
            )
        };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(ReadFileAtError::Fallback);
        }
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n as usize]);
    }
    String::from_utf8(bytes).map_err(|_| ReadFileAtError::Fallback)
}

fn sha1_symlink_at(
    dir_fd: RawFd,
    scratch: &mut WalkScratch,
    name_start: usize,
    name_end: usize,
) -> Option<Oid20> {
    scratch.cstr_buf.clear();
    scratch
        .cstr_buf
        .extend_from_slice(&scratch.names_arena[name_start..name_end]);
    if scratch.cstr_buf.contains(&0) {
        return None;
    }
    scratch.cstr_buf.push(0);

    let mut link_buf = [0u8; 4096];
    // SAFETY: `dir_fd` is valid, `cstr_buf` is NUL-terminated, `link_buf` is writable.
    let n = unsafe {
        libc::readlinkat(
            dir_fd,
            scratch.cstr_buf.as_ptr().cast::<libc::c_char>(),
            link_buf.as_mut_ptr().cast::<libc::c_char>(),
            link_buf.len(),
        )
    };
    if n < 0 || (n as usize) >= link_buf.len() {
        return None;
    }
    Some(sha1_git_blob(&link_buf[..n as usize]))
}

fn sha1_file_at(
    dir_fd: RawFd,
    scratch: &mut WalkScratch,
    name_start: usize,
    name_end: usize,
    expected_size: Option<u64>,
) -> Option<Oid20> {
    scratch.cstr_buf.clear();
    scratch
        .cstr_buf
        .extend_from_slice(&scratch.names_arena[name_start..name_end]);
    if scratch.cstr_buf.contains(&0) {
        return None;
    }
    scratch.cstr_buf.push(0);

    // SAFETY: `dir_fd` is valid and `cstr_buf` is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            scratch.cstr_buf.as_ptr().cast::<libc::c_char>(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is owned exclusively here.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return None;
    }
    let stat_size = u64::try_from(st.st_size).ok()?;
    let blob_len = match expected_size {
        Some(sz) if sz == stat_size => sz,
        Some(_) => return None,
        None => stat_size,
    };

    let header = format!("blob {blob_len}\0");
    let mut hasher = Sha1::new();
    hasher.update(header.as_bytes());

    let mut total_read = 0u64;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = unsafe {
            libc::read(
                owned.as_raw_fd(),
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                chunk.len(),
            )
        };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return None;
        }
        if n == 0 {
            break;
        }
        total_read = total_read.checked_add(n as u64)?;
        if total_read > blob_len {
            return None;
        }
        hasher.update(&chunk[..n as usize]);
    }
    if total_read != blob_len {
        return None;
    }
    Some(hasher.finalize())
}

// ---------------------------------------------------------------------------
// Platform directory reader: macOS `getattrlistbulk(2)` vs Linux `readdir`+`fstatat`
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn read_dir_entries_fd(dir_fd: RawFd, scratch: &mut WalkScratch) -> std::result::Result<(), i32> {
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

    let buf = &mut scratch.bulk_buf;
    let names_arena = &mut scratch.names_arena;
    let entries_arena = &mut scratch.entries_arena;

    loop {
        // SAFETY: `dir_fd` is valid, `alist` is properly initialized, `buf` is writable.
        let count = unsafe {
            getattrlistbulk(
                dir_fd,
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

            let mut name_slice: &[u8] = &[];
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
                name_slice = slice;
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

            if !name_slice.is_empty() && name_slice != b"." && name_slice != b".." {
                let ns = names_arena.len();
                names_arena.extend_from_slice(name_slice);
                entries_arena.push(FlatDirEntry {
                    name_start: ns,
                    name_len: name_slice.len(),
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

    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn read_dir_entries_fd(dir_fd: RawFd, scratch: &mut WalkScratch) -> std::result::Result<(), i32> {
    // Duplicate `dir_fd` so `fdopendir`/`closedir` does not close the caller's
    // descriptor (which remains open for `openat` child directory recursion).
    // SAFETY: `dir_fd` is a valid open directory descriptor.
    let dup_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    // SAFETY: `fdopendir` takes ownership of `dup_fd` on success.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }

    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            unsafe { libc::closedir(self.0) };
        }
    }
    let guard = DirGuard(dirp);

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

        let ns = scratch.names_arena.len();
        scratch.names_arena.extend_from_slice(name_bytes);
        #[allow(clippy::unnecessary_cast)]
        scratch.entries_arena.push(FlatDirEntry {
            name_start: ns,
            name_len: name_bytes.len(),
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

    Ok(())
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
        let native_res =
            worktree_dirty_count(wt_path, &wt_git.join("index"), None, head_tree, &shared);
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
        let expected = parse_hex_oid("ce013625030ba8dba906f756967f9e9ca394464a").unwrap();
        assert_eq!(sha1_git_blob(b"hello\n"), expected);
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
            worktree_dirty_count(&non_repo, &non_repo.join(".git/index"), None, None, &shared)
                .is_none()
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
                None,
                Some(empty_tree),
                &shared,
                false
            ),
            NativeScan::Count(0)
        ));

        fs::create_dir_all(main.join("src")).unwrap();
        commit_file(&main, "src/lib.rs");
        let HeadTree::CommitTree(tree2) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected tree");
        };
        assert!(matches!(
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree2),
                &shared,
                false
            ),
            NativeScan::Count(0)
        ));

        fs::write(main.join("src/lib.rs"), "edited\n").unwrap();
        assert!(matches!(
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree2),
                &shared,
                false
            ),
            NativeScan::Count(1)
        ));

        git(&main, &["add", "src/lib.rs"]);
        assert!(matches!(
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree2),
                &shared,
                false
            ),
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
                scan_worktree_native(
                    &main,
                    &wt_git.join("index"),
                    None,
                    Some(tree),
                    &shared,
                    false
                ),
                NativeScan::Count(1)
            ),
            "inert global [filter \"lfs\"] without attributes must not force fallback"
        );

        // Adding a `.gitattributes` rule must force fallback to git2.
        fs::write(main.join(".gitattributes"), "* filter=lfs\n").unwrap();
        assert!(
            matches!(
                scan_worktree_native(
                    &main,
                    &wt_git.join("index"),
                    None,
                    Some(tree),
                    &shared,
                    false
                ),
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
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree),
                &shared,
                false
            ),
            NativeScan::Count(1)
        ));

        fs::write(&custom_attrs, "*.rs filter=lfs\n").unwrap();
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        assert!(matches!(
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree),
                &shared,
                false
            ),
            NativeScan::Fallback
        ));

        // Removing `core.attributesFile` and adding `.git/info/attributes` falls back.
        git(&main, &["config", "--unset", "core.attributesFile"]);
        fs::write(common_git.join("info/attributes"), "*.rs filter=lfs\n").unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        assert!(matches!(
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree),
                &shared,
                false
            ),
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
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree),
                &shared,
                false
            ),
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
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree),
                &shared,
                false
            ),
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
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree),
                &shared,
                false
            ),
            NativeScan::Count(0)
        ));
        assert_eq!(compute_dirty_git2(&main), Some((false, 0)));
        assert_matches_git2(&main, "fifo-skipped");
    }

    #[test]
    fn fifo_gitignore_does_not_block_and_streaming_sha1_hashes_large_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        // Multi-chunk (> 32 KiB) file tested via streaming SHA-1 (racily clean + edited).
        let big = vec![b'A'; 40 * 1024];
        fs::write(main.join("big.bin"), &big).unwrap();
        git(&main, &["add", "big.bin"]);
        git(&main, &["commit", "-m", "add big"]);
        assert_matches_git2(&main, "streaming-sha1-clean");
        let mut big2 = big.clone();
        big2[35 * 1024] = b'B';
        fs::write(main.join("big.bin"), &big2).unwrap();
        assert_matches_git2(&main, "streaming-sha1-same-size-dirty");
        fs::write(main.join("big.bin"), &big).unwrap();
        assert_matches_git2(&main, "streaming-sha1-reverted-clean");

        // A FIFO named `.gitignore` must never block `scan_worktree_native`.
        let gi_fifo = main.join(".gitignore");
        let cpath = CString::new(gi_fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path in temp directory.
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);

        let (wt_git, common_git) = resolve_worktree_git_dirs(&main).unwrap();
        let repo_cfg = RepoConfig::load(&common_git);
        let shared = SharedStatusContext::load(&common_git, &repo_cfg);
        let HeadTree::CommitTree(tree) = resolve_head_tree_oid(&wt_git, &common_git) else {
            panic!("expected tree");
        };
        assert!(matches!(
            scan_worktree_native(
                &main,
                &wt_git.join("index"),
                None,
                Some(tree),
                &shared,
                false
            ),
            NativeScan::Fallback
        ));
    }
}
