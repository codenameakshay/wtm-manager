//! Windows worktree status goes through libgit2, which applies
//! `core.autocrlf` and the other checkout conversions that the native Unix
//! scanner treats as a fallback case anyway.

use std::path::Path;

use super::cache::BulkStamp;
use super::config::RepoConfig;
use super::Oid20;
use crate::error::Result;
use crate::worktree::dirty_status_options;

/// Nothing to precompute: libgit2 loads its own configuration per worktree.
pub(crate) struct SharedStatusContext;

impl SharedStatusContext {
    pub(crate) fn load(_git_dir: &Path, _repo_cfg: &RepoConfig) -> Self {
        Self
    }
}

/// `(dirty, dirty_count)` for one worktree, or `None` if it cannot be read.
pub(crate) fn worktree_dirty_count(
    wt_path: &Path,
    _index_path: &Path,
    _index_stamp_hint: Option<Option<BulkStamp>>,
    _head_tree_oid: Option<Oid20>,
    _shared: &SharedStatusContext,
) -> Option<(bool, usize)> {
    let repo = git2::Repository::open(wt_path).ok()?;
    let dirty_count = repo.statuses(Some(&mut dirty_status_options())).ok()?.len();
    Some((dirty_count > 0, dirty_count))
}

/// Dirty check for `wtm remove` / `wtm prune`.
pub(crate) fn is_dirty_fast(wt_path: &Path) -> Result<bool> {
    let repo = git2::Repository::open(wt_path)?;
    let dirty = !repo.statuses(Some(&mut dirty_status_options()))?.is_empty();
    Ok(dirty)
}
