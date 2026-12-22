//! Windows worktree creation always goes through `git worktree add`: checkout
//! there depends on `core.autocrlf`, `core.symlinks`, and `core.longpaths`,
//! which git already handles.

use std::path::{Path, PathBuf};

use super::config::RepoConfig;
use crate::error::Result;
use crate::repo::RepoContext;

/// Creation mode requested by `commands::add`.
pub(crate) enum CreateMode<'a> {
    NewBranch { branch: &'a str },
    ExistingBranch { branch: &'a str },
    Detached,
}

/// Outcome of attempting native worktree creation.
pub(crate) enum NativeCreateOutcome {
    /// Never returned on Windows; kept so callers match both platforms.
    Created {
        wt_name: String,
        canon_dest: PathBuf,
    },
    /// The caller should invoke `gitcmd::worktree_add*`.
    Fallback,
}

pub(crate) fn try_create_worktree(
    _ctx: &RepoContext,
    _repo: &git2::Repository,
    _repo_cfg: &RepoConfig,
    _dest: &Path,
    _mode: CreateMode<'_>,
    _target_oid: git2::Oid,
    _upstream_shorthand: Option<&str>,
) -> Result<NativeCreateOutcome> {
    Ok(NativeCreateOutcome::Fallback)
}
