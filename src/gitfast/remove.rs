//! Native in-process worktree removal, parallel recursive unlink, batch branch
//! deletion, and worktree registry pruning with automatic `gitcmd` fallback.
//!
//! Safety invariants:
//! - Never removes the main worktree or any directory whose `<git_dir>/worktrees/<name>`
//!   ownership cannot be bijectively verified.
//! - Refuses locked worktrees even when `force` is `true` (matching single-flag
//!   `git worktree remove --force`).
//! - Never follows symlinks during recursive unlink (`O_NOFOLLOW` + `unlinkat`).
//! - Deletes `<git_dir>/worktrees/<name>` ONLY after `<target.path>` is gone (or
//!   atomically moved into a same-device staging directory in `async_reap`).
//! - Falls back cleanly to `gitcmd` when encountering submodules (`!force`),
//!   unverified ownership, `reference-transaction` hooks, `reftable`/`sha256`
//!   extensions, or custom `gc.worktreePruneExpire`.

use std::collections::HashSet;
use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

#[cfg(unix)]
use rayon::prelude::*;

use super::config::{ends_with_unescaped_backslash, parse_section_header, RepoConfig};
use crate::error::{Error, Result};
use crate::gitcmd;
use crate::repo::{canonicalize_lossy, RepoContext};

/// Target worktree descriptor for native removal.
pub(crate) struct RemoveTarget<'a> {
    /// Registry entry name (`WorktreeInfo::name` / `LightWorktree::name`).
    pub(crate) registry_name: &'a str,
    /// Human-facing label for error messages (`display_name()`).
    pub(crate) display_name: &'a str,
    /// Working tree directory path.
    pub(crate) path: &'a Path,
    /// Whether the directory was observed missing during discovery/listing.
    pub(crate) is_missing: bool,
}

/// Per-branch failure reported by [`delete_branches_native`].
pub(crate) struct BranchDeleteFailure {
    pub(crate) branch: String,
    pub(crate) error: Error,
}

/// Remove a linked worktree natively (with a single dirty check when
/// `!force && !target.is_missing`), falling back to `gitcmd::worktree_remove`
/// whenever ownership cannot be verified or submodules are present (`!force`).
pub(crate) fn remove_worktree_native(
    ctx: &RepoContext,
    target: &RemoveTarget<'_>,
    force: bool,
) -> Result<()> {
    remove_worktree_core(ctx, target, force, false, false, true, true)?;
    Ok(())
}

/// Like [`remove_worktree_native`], used by bulk `commands::prune` which has
/// already run `is_dirty()` (mapping dirty worktrees to `Outcome::Skipped` and
/// unreadable ones to `could not verify clean state`), already parallelizes
/// across worktrees via rayon, and calls [`worktree_prune_native`] once at the
/// end to remove the empty `.git/worktrees` directory.
pub(crate) fn remove_worktree_native_checked(
    ctx: &RepoContext,
    target: &RemoveTarget<'_>,
    force: bool,
    dirty_already_checked: bool,
) -> Result<()> {
    remove_worktree_core(
        ctx,
        target,
        force,
        dirty_already_checked,
        false,
        false,
        false,
    )?;
    Ok(())
}

/// Opt-in fast removal for long-lived callers (e.g. `wtm-gui`): atomically
/// moves the worktree directory into a same-device hidden staging directory,
/// removes `<git_dir>/worktrees/<name>` synchronously, and unlinks the staged
/// tree on a detached background thread.
pub(crate) fn remove_worktree_async_reap(
    ctx: &RepoContext,
    target: &RemoveTarget<'_>,
    force: bool,
) -> Result<()> {
    let _handle = remove_worktree_async_reap_with_handle(ctx, target, force)?;
    Ok(())
}

/// Internal variant returning the background reaper thread handle so tests can
/// join deterministically without sleeps or `TempDir::drop` races.
pub(crate) fn remove_worktree_async_reap_with_handle(
    ctx: &RepoContext,
    target: &RemoveTarget<'_>,
    force: bool,
) -> Result<Option<JoinHandle<()>>> {
    remove_worktree_core(ctx, target, force, false, true, true, true)
}

#[allow(clippy::too_many_arguments)]
fn remove_worktree_core(
    ctx: &RepoContext,
    target: &RemoveTarget<'_>,
    force: bool,
    dirty_already_checked: bool,
    async_reap: bool,
    parallel_subdirs: bool,
    cleanup_empty_worktrees_dir: bool,
) -> Result<Option<JoinHandle<()>>> {
    let reaper = remove_worktree_tree(
        ctx,
        target,
        force,
        dirty_already_checked,
        async_reap,
        parallel_subdirs,
        cleanup_empty_worktrees_dir,
    )?;
    remove_empty_branch_dirs(target);
    Ok(reaper)
}

/// The worktree of `feature/login` usually sits in a `feature` directory made
/// just for it. Remove those directories once they are empty, and never the
/// one that holds all worktrees.
fn remove_empty_branch_dirs(target: &RemoveTarget<'_>) {
    let name = Path::new(target.display_name);
    if !target.path.ends_with(name) || target.path.exists() {
        return;
    }
    if let Some(root) = target.path.ancestors().nth(name.components().count()) {
        prune_empty_parents(target.path, root);
    }
}

#[allow(clippy::too_many_arguments)]
fn remove_worktree_tree(
    ctx: &RepoContext,
    target: &RemoveTarget<'_>,
    force: bool,
    dirty_already_checked: bool,
    async_reap: bool,
    parallel_subdirs: bool,
    cleanup_empty_worktrees_dir: bool,
) -> Result<Option<JoinHandle<()>>> {
    if crate::platform::is_foreign_path(target.path) {
        return Err(Error::Other(format!(
            "cannot remove worktree '{}': it was {} ({}); remove it there",
            target.display_name,
            crate::platform::FOREIGN_LOCK_REASON,
            target.path.display()
        )));
    }

    if paths_match_fast(target.path, &ctx.main_root) {
        return Err(Error::MainWorktree {
            action: "remove".to_string(),
        });
    }

    // Single dirty check before admin lookup so unmanaged/unreadable paths
    // report dirty/unreadable consistently with the existing contract.
    if !force
        && !target.is_missing
        && !dirty_already_checked
        && crate::commands::remove::is_dirty(target.path)?
    {
        return Err(Error::Dirty {
            name: target.display_name.to_string(),
            path: target.path.to_path_buf(),
        });
    }

    let path_state = match fs::symlink_metadata(target.path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                // Never delete non-directories or symlinks natively; let git decide.
                gitcmd::worktree_remove(&ctx.main_root, target.path, force || target.is_missing)?;
                return Ok(None);
            }
            PathState::ExistsDir
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => PathState::Missing,
        Err(_) => {
            gitcmd::worktree_remove(&ctx.main_root, target.path, force || target.is_missing)?;
            return Ok(None);
        }
    };

    // If the caller believed the directory was missing (skipping dirty checks),
    // but it now exists on disk, fall back to git so we never silently delete
    // newly-appeared dirty content without `--force`.
    if target.is_missing && matches!(path_state, PathState::ExistsDir) {
        gitcmd::worktree_remove(&ctx.main_root, target.path, force)?;
        return Ok(None);
    }

    let Some(admin_dir) = locate_verified_admin_dir(
        ctx,
        target.registry_name,
        target.path,
        matches!(path_state, PathState::ExistsDir),
    ) else {
        gitcmd::worktree_remove(&ctx.main_root, target.path, force || target.is_missing)?;
        return Ok(None);
    };

    // Lock check: refuse even when `force` is true (single `--force` in git
    // refuses locked worktrees; `-f -f` is required to override).
    if let Some(reason) = read_locked_file(&admin_dir.join("locked")) {
        let msg = if reason.is_empty() {
            format!(
                "cannot remove locked worktree '{}'; unlock it first",
                target.display_name
            )
        } else {
            format!(
                "cannot remove locked worktree '{}' (reason: {reason}); unlock it first",
                target.display_name
            )
        };
        return Err(Error::Other(msg));
    }

    if matches!(path_state, PathState::Missing) {
        // Re-verify the path is still absent before dropping the admin entry.
        if !matches!(
            fs::symlink_metadata(target.path),
            Err(ref e) if e.kind() == io::ErrorKind::NotFound
        ) {
            gitcmd::worktree_remove(&ctx.main_root, target.path, force)?;
            return Ok(None);
        }
        remove_admin_dir_fast(&admin_dir)?;
        if cleanup_empty_worktrees_dir {
            try_remove_empty_worktrees_dir(&ctx.git_dir);
        }
        return Ok(None);
    }

    // Existing linked worktree: check submodules when `!force`.
    if !force {
        let repo_cfg = RepoConfig::load(&ctx.git_dir);
        if repo_cfg.is_sha256
            || !matches!(
                scan_index_for_gitlinks(&admin_dir.join("index")),
                IndexSubmoduleCheck::Clean
            )
        {
            gitcmd::worktree_remove(&ctx.main_root, target.path, false)?;
            return Ok(None);
        }
    }

    // Windows locks a process's working directory, so the app started from
    // inside this worktree (`wtm app`) would block its own removal. Nothing
    // refuses the removal past this point, so step out to the main worktree.
    #[cfg(windows)]
    if crate::commands::remove::contains_cwd(target.path) {
        let _ = std::env::set_current_dir(&ctx.main_root);
    }

    if async_reap {
        if let Some(staged_dir) = stage_for_async_reap(target.path) {
            // Ensure a failed admin removal can never leak the staged directory.
            struct StagedReapGuard(Option<PathBuf>);
            impl Drop for StagedReapGuard {
                fn drop(&mut self) {
                    if let Some(staged) = self.0.take() {
                        let staged_for_thread = staged.clone();
                        let spawned = std::thread::Builder::new()
                            .name("wtm-reap".to_string())
                            .spawn(move || {
                                let _ = remove_tree_fast_opts(
                                    &staged_for_thread,
                                    true,
                                    UnlinkGate::Background,
                                );
                            });
                        if spawned.is_err() {
                            let _ = remove_tree_fast_opts(&staged, true, UnlinkGate::Foreground);
                        }
                    }
                }
            }
            let mut reap_guard = StagedReapGuard(Some(staged_dir.clone()));

            // Target path is already atomically moved away; drop admin dir now
            // without acquiring an UnlinkSlot so foreground/admin cleanup never
            // waits behind background reapers.
            remove_admin_dir_fast(&admin_dir)?;
            if cleanup_empty_worktrees_dir {
                try_remove_empty_worktrees_dir(&ctx.git_dir);
            }

            let staged_for_thread = staged_dir.clone();
            let spawn_res = std::thread::Builder::new()
                .name("wtm-reap".to_string())
                .spawn(move || {
                    let _ = remove_tree_fast_opts(&staged_for_thread, true, UnlinkGate::Background);
                });
            reap_guard.0 = None;
            return match spawn_res {
                Ok(handle) => Ok(Some(handle)),
                Err(_) => {
                    // Couldn't spawn background thread; clean up synchronously
                    // so we never leak the staging directory.
                    let _ = remove_tree_fast_opts(&staged_dir, true, UnlinkGate::Foreground);
                    Ok(None)
                }
            };
        }
    }

    // Windows cannot delete files that another process holds open, so deleting
    // in place could stop halfway through a worktree. It also refuses to move
    // a directory with open files inside, so moving it aside first proves the
    // whole tree can go before anything is deleted.
    #[cfg(windows)]
    match stage_with_retry(target.path) {
        Some(staged_dir) => {
            // Same order as Unix: the tree goes first, so a failure keeps the
            // admin entry and is reported instead of leaving a silent leftover.
            remove_tree_fast_opts(&staged_dir, parallel_subdirs, UnlinkGate::Foreground).map_err(
                |e| {
                    Error::Other(format!(
                        "could not finish deleting worktree '{}': {e}. What is left of it was moved to {}",
                        target.display_name,
                        staged_dir.display()
                    ))
                },
            )?;
            remove_admin_dir_fast(&admin_dir)?;
            if cleanup_empty_worktrees_dir {
                try_remove_empty_worktrees_dir(&ctx.git_dir);
            }
            return Ok(None);
        }
        None if !force => {
            return Err(Error::Other(format!(
                "cannot remove worktree '{}': {} is in use by another program (an editor, terminal, or build may be open in it); close it and try again. Nothing was deleted",
                target.display_name,
                target.path.display()
            )));
        }
        None => {}
    }

    // Synchronous parallel unlink: remove working tree FIRST, then admin dir.
    remove_tree_fast_opts(target.path, parallel_subdirs, UnlinkGate::Foreground)?;
    remove_admin_dir_fast(&admin_dir)?;
    if cleanup_empty_worktrees_dir {
        try_remove_empty_worktrees_dir(&ctx.git_dir);
    }
    Ok(None)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum PathState {
    ExistsDir,
    Missing,
}

/// Delete a batch of local branches through a single bare `git2::Repository`
/// handle, attributing failures per branch and removing matching
/// `[branch "<name>"]` sections from `<git_dir>/config`.
///
/// Falls back to `gitcmd::branch_delete` when `extensions.refStorage = reftable`,
/// `extensions.objectFormat = sha256`, or an executable `reference-transaction`
/// hook is configured.
pub(crate) fn delete_branches_native(
    git_dir: &Path,
    main_root: &Path,
    branches: &[&str],
) -> Vec<BranchDeleteFailure> {
    if branches.is_empty() {
        return Vec::new();
    }

    let repo_cfg = RepoConfig::load(git_dir);
    if repo_cfg.needs_git2_ref_fallback() {
        return delete_branches_via_gitcmd(main_root, branches);
    }

    let repo = match git2::Repository::open_bare(git_dir) {
        Ok(r) => r,
        Err(_) => return delete_branches_via_gitcmd(main_root, branches),
    };

    if has_reference_transaction_hook(git_dir, main_root, &repo, &repo_cfg) {
        return delete_branches_via_gitcmd(main_root, branches);
    }

    // Collect branches currently checked out by main or any linked worktree so
    // we match `git branch -D`'s refusal to delete checked-out branches.
    let checked_out = collect_checked_out_branches(git_dir);

    // Load packed-refs branch names once so loose-only branches can be unlinked
    // directly without per-branch libgit2 config/packed-refs lock churn.
    let packed_branches = load_packed_branch_names(git_dir);

    let mut failures = Vec::new();
    let mut deleted: HashSet<&str> = HashSet::with_capacity(branches.len());

    for &name in branches {
        if let Some(wt_path) = checked_out.get(name) {
            failures.push(BranchDeleteFailure {
                branch: name.to_string(),
                error: Error::Other(format!(
                    "cannot delete branch '{name}' checked out at '{}'",
                    wt_path.display()
                )),
            });
            continue;
        }

        // Fast path: branch is not in packed-refs and has a regular loose ref
        // file under `refs/heads/<name>`.
        if !packed_branches.contains(name) && try_delete_loose_branch_fast(git_dir, name) {
            deleted.insert(name);
            continue;
        }

        match repo.find_branch(name, git2::BranchType::Local) {
            Ok(mut branch) => match branch.delete() {
                Ok(()) => {
                    deleted.insert(name);
                }
                Err(err) => {
                    failures.push(BranchDeleteFailure {
                        branch: name.to_string(),
                        error: Error::Git2(err),
                    });
                }
            },
            Err(err) => {
                failures.push(BranchDeleteFailure {
                    branch: name.to_string(),
                    error: Error::Git2(err),
                });
            }
        }
    }

    if !deleted.is_empty() {
        cleanup_branch_config_sections(git_dir, &repo, &deleted);
    }

    failures
}

/// Clean stale/broken entries from `<git_dir>/worktrees/*` natively and remove
/// `<git_dir>/worktrees` if empty.
///
/// Respects locked entries and valid linked worktrees. Falls back to
/// `gitcmd::worktree_prune` whenever `gc.worktreePruneExpire` is configured.
///
/// `keep` names entries that must stay although their directory is gone,
/// because they hold the only copy of some commits.
pub(crate) fn worktree_prune_native(
    git_dir: &Path,
    main_root: &Path,
    keep: &HashSet<String>,
) -> Result<()> {
    let worktrees_dir = git_dir.join("worktrees");
    let entries = match fs::read_dir(&worktrees_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return gitcmd::worktree_prune(main_root),
    };

    let must_stay = |entry: &fs::DirEntry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| keep.contains(name))
    };
    let entry_is_foreign = |entry: &fs::DirEntry| {
        if must_stay(entry) {
            return true;
        }
        let entry_path = entry.path();
        fs::read_to_string(entry_path.join("gitdir")).is_ok_and(|raw| {
            crate::repo::parse_worktree_gitdir(&entry_path, &raw)
                .is_some_and(|p| crate::platform::is_foreign_path(&p))
        })
    };

    let mut raw_entries = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => raw_entries.push(e),
            Err(_) => {
                if raw_entries.iter().any(entry_is_foreign) {
                    return Ok(());
                }
                return gitcmd::worktree_prune(main_root);
            }
        }
    }

    if raw_entries.is_empty() {
        let _ = fs::remove_dir(&worktrees_dir);
        return Ok(());
    }

    // `git worktree prune` would drop unlocked entries that only another system
    // can see, and the ones in `keep`, so track whether any exist during the single pass below instead
    // of re-reading every `gitdir` up front.
    let mut has_foreign = false;

    let mut to_prune: Vec<(PathBuf, bool)> = Vec::new();
    for (idx, entry) in raw_entries.iter().enumerate() {
        let entry_path = entry.path();
        let Ok(ft) = entry.file_type() else {
            if has_foreign || raw_entries[idx + 1..].iter().any(entry_is_foreign) {
                has_foreign = true;
                continue;
            }
            return gitcmd::worktree_prune(main_root);
        };
        if !ft.is_dir() {
            // Non-directory files directly inside `.git/worktrees/` are pruned by git.
            to_prune.push((entry_path, false));
            continue;
        }

        if must_stay(entry) {
            has_foreign = true;
            continue;
        }

        // Locked entries are never pruned (nor by `git worktree prune`).
        if fs::symlink_metadata(entry_path.join("locked")).is_ok() {
            continue;
        }

        let gitdir_file = entry_path.join("gitdir");
        let Ok(content) = fs::read_to_string(&gitdir_file) else {
            to_prune.push((entry_path, true));
            continue;
        };
        let Some(dotgit_path) = crate::repo::parse_worktree_gitdir(&entry_path, &content) else {
            to_prune.push((entry_path, true));
            continue;
        };
        if crate::platform::is_foreign_path(&dotgit_path) {
            has_foreign = true;
            continue;
        }
        if matches!(
            fs::symlink_metadata(&dotgit_path),
            Err(ref e) if e.kind() == io::ErrorKind::NotFound
        ) {
            to_prune.push((entry_path, true));
        }
    }

    if !to_prune.is_empty() && has_worktree_prune_expire_config(git_dir) {
        if has_foreign {
            return Ok(());
        }
        return gitcmd::worktree_prune(main_root);
    }

    for (path, is_dir) in to_prune {
        if is_dir {
            remove_admin_dir_fast(&path)?;
        } else {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
    }

    let _ = fs::remove_dir(&worktrees_dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// Admin ownership verification & lock / submodule inspection
// ---------------------------------------------------------------------------

fn is_safe_entry_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

fn locate_verified_admin_dir(
    ctx: &RepoContext,
    registry_name: &str,
    target_path: &Path,
    target_exists: bool,
) -> Option<PathBuf> {
    let worktrees_dir = ctx.git_dir.join("worktrees");

    if is_safe_entry_name(registry_name) {
        let direct = worktrees_dir.join(registry_name);
        if admin_dir_owns_target(&direct, target_path, target_exists) {
            return Some(direct);
        }
    }

    let entries = fs::read_dir(&worktrees_dir).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path();
        if admin_dir_owns_target(&candidate, target_path, target_exists) {
            return Some(candidate);
        }
    }
    None
}

fn admin_dir_owns_target(admin_dir: &Path, target_path: &Path, target_exists: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(admin_dir) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }

    let Ok(gitdir_raw) = fs::read_to_string(admin_dir.join("gitdir")) else {
        return false;
    };
    let Some(dotgit_path) = crate::repo::parse_worktree_gitdir(admin_dir, &gitdir_raw) else {
        return false;
    };
    if crate::platform::is_foreign_path(&dotgit_path) {
        return false;
    }
    if dotgit_path.file_name() != Some(OsStr::new(".git")) {
        return false;
    }
    let Some(registered_wt) = dotgit_path.parent() else {
        return false;
    };
    if !paths_match_fast(registered_wt, target_path) {
        return false;
    }

    if target_exists {
        // Require the reverse link `<target>/.git` to be a regular file
        // pointing back to this exact `<admin_dir>`.
        let dotgit = target_path.join(".git");
        let Ok(dotgit_meta) = fs::symlink_metadata(&dotgit) else {
            return false;
        };
        if !dotgit_meta.is_file() || dotgit_meta.file_type().is_symlink() {
            return false;
        }
        let Ok(dotgit_content) = fs::read_to_string(&dotgit) else {
            return false;
        };
        let Some(first_line) = dotgit_content.lines().next() else {
            return false;
        };
        let Some(pointed) = first_line.trim().strip_prefix("gitdir:") else {
            return false;
        };
        let pointed = pointed.trim();
        if pointed.is_empty() || crate::platform::is_foreign_path(Path::new(pointed)) {
            return false;
        }
        let resolved_admin = if Path::new(pointed).is_absolute() {
            PathBuf::from(pointed)
        } else {
            crate::template::normalize(&target_path.join(pointed))
        };
        if !paths_match_fast(&resolved_admin, admin_dir) {
            return false;
        }
    }

    true
}

/// Fast path equality check: identical byte paths match in O(1) with zero
/// `realpath` syscalls; otherwise falls back to canonicalized comparison.
#[inline]
fn paths_match_fast(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if crate::platform::is_foreign_path(a) || crate::platform::is_foreign_path(b) {
        return false;
    }
    normalize_for_compare(a) == normalize_for_compare(b)
}

/// Canonicalize `path` if it exists; otherwise canonicalize its deepest
/// existing ancestor and re-append the remaining normalized components.
/// Ensures `/tmp/...` and `/private/tmp/...` compare equal even for missing
/// worktree directories on macOS.
fn normalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canon) = crate::platform::canonicalize(path) {
        return canon;
    }
    let mut cur = path;
    let mut suffix: Vec<&OsStr> = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name);
        }
        if let Ok(canon_parent) = crate::platform::canonicalize(parent) {
            let mut out = canon_parent;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return clean_lexical(&out);
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    clean_lexical(&canonicalize_lossy(path))
}

fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Returns `Some(trimmed_reason)` if `<admin_dir>/locked` exists (empty string
/// when locked without a reason), or `None` when unlocked.
fn read_locked_file(locked_path: &Path) -> Option<String> {
    if fs::symlink_metadata(locked_path).is_err() {
        return None;
    }
    let text = fs::read_to_string(locked_path).unwrap_or_default();
    Some(text.trim().to_string())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum IndexSubmoduleCheck {
    Clean,
    HasGitlink,
    Fallback,
}

/// Inspect `<admin_dir>/index` (v2/v3/v4) for gitlink entries (`0o160000`) or
/// split-index (`link`) extensions. Any unrecognized/corrupt format returns
/// `Fallback` so removal degrades safely to `git worktree remove`.
fn scan_index_for_gitlinks(index_path: &Path) -> IndexSubmoduleCheck {
    let data = match fs::read(index_path) {
        Ok(d) => d,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return IndexSubmoduleCheck::Clean,
        Err(_) => return IndexSubmoduleCheck::Fallback,
    };

    // 12-byte header + 20-byte trailing SHA-1 checksum.
    if data.len() < 32 || &data[0..4] != b"DIRC" {
        return IndexSubmoduleCheck::Fallback;
    }

    let version = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if !matches!(version, 2..=4) {
        return IndexSubmoduleCheck::Fallback;
    }
    let num_entries = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let body_end = data.len() - 20;
    let mut pos = 12usize;

    for _ in 0..num_entries {
        if pos + 62 > body_end {
            return IndexSubmoduleCheck::Fallback;
        }
        let mode = u32::from_be_bytes([
            data[pos + 24],
            data[pos + 25],
            data[pos + 26],
            data[pos + 27],
        ]);
        if (mode & 0o170000) == 0o160000 {
            return IndexSubmoduleCheck::HasGitlink;
        }
        let flags = u16::from_be_bytes([data[pos + 60], data[pos + 61]]);
        let extended = version >= 3 && (flags & 0x4000) != 0;
        let header_len = if extended { 64usize } else { 62usize };
        if pos + header_len > body_end {
            return IndexSubmoduleCheck::Fallback;
        }

        if version < 4 {
            let name_len = (flags & 0x0fff) as usize;
            let path_start = pos + header_len;
            let actual_name_len = if name_len < 0x0fff {
                if path_start + name_len >= body_end || data[path_start + name_len] != 0 {
                    return IndexSubmoduleCheck::Fallback;
                }
                name_len
            } else {
                let Some(rel_nul) = data[path_start..body_end].iter().position(|&b| b == 0) else {
                    return IndexSubmoduleCheck::Fallback;
                };
                rel_nul
            };
            let entry_len = (header_len + actual_name_len + 8) & !7;
            pos = match pos.checked_add(entry_len) {
                Some(next) if next <= body_end => next,
                _ => return IndexSubmoduleCheck::Fallback,
            };
        } else {
            // Version 4: offset-encoded varint + NUL-terminated suffix, no 8-byte padding.
            let mut p = pos + header_len;
            if p >= body_end {
                return IndexSubmoduleCheck::Fallback;
            }
            let mut b = data[p];
            p += 1;
            while (b & 0x80) != 0 {
                if p >= body_end {
                    return IndexSubmoduleCheck::Fallback;
                }
                b = data[p];
                p += 1;
            }
            let Some(rel_nul) = data[p..body_end].iter().position(|&x| x == 0) else {
                return IndexSubmoduleCheck::Fallback;
            };
            pos = p + rel_nul + 1;
        }
    }

    // Scan optional trailing extensions for split-index (`link`), whose base
    // index could hold gitlinks not present in this delta index.
    while pos < body_end {
        if pos + 8 > body_end {
            return IndexSubmoduleCheck::Fallback;
        }
        let sig = &data[pos..pos + 4];
        if sig == b"link" {
            return IndexSubmoduleCheck::Fallback;
        }
        let ext_len =
            u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                as usize;
        pos = match pos.checked_add(8).and_then(|v| v.checked_add(ext_len)) {
            Some(next) if next <= body_end => next,
            _ => return IndexSubmoduleCheck::Fallback,
        };
    }

    IndexSubmoduleCheck::Clean
}

fn try_remove_empty_worktrees_dir(git_dir: &Path) {
    let _ = fs::remove_dir(git_dir.join("worktrees"));
}

// ---------------------------------------------------------------------------
// Atomic same-device staging for async reap (GUI opt-in)
// ---------------------------------------------------------------------------

static REAP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Remove any leftover `.wtm-reap.<pid>.*` staging directories in `parent`
/// belonging to dead processes (`kill(pid, 0) == -1 && errno == ESRCH`).
fn cleanup_stale_reap_dirs(parent: &Path, current_pid: u32) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(".wtm-reap.") else {
            continue;
        };
        let Some((pid_str, _)) = rest.split_once('.') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == current_pid {
            continue;
        }
        if process_is_gone(pid) {
            if let Ok(ft) = entry.file_type() {
                if ft.is_dir() && !ft.is_symlink() {
                    let _ = remove_tree_fast_opts(&entry.path(), false, UnlinkGate::Background);
                }
            }
        }
    }
}

#[cfg(unix)]
fn process_is_gone(pid: u32) -> bool {
    let Ok(pid_t) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
    let rc = unsafe { libc::kill(pid_t, 0) };
    rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(windows)]
fn process_is_gone(pid: u32) -> bool {
    !crate::platform::process_is_running(pid)
}

/// [`stage_for_async_reap`], waiting out the brief locks that virus scanners
/// and search indexers take on recently written files.
#[cfg(windows)]
fn stage_with_retry(target: &Path) -> Option<PathBuf> {
    for delay_ms in [0, 50, 150, 300] {
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        if let Some(staged) = stage_for_async_reap(target) {
            return Some(staged);
        }
    }
    None
}

/// Create a private (`0o700`) hidden sibling staging directory on the same
/// filesystem as `target` and atomically `rename(2)` `target` into it.
/// Returns the staging directory path on success, or `None` if staging fails
/// (caller falls back to synchronous unlink).
fn stage_for_async_reap(target: &Path) -> Option<PathBuf> {
    let parent = target.parent()?;
    let pid = std::process::id();
    cleanup_stale_reap_dirs(parent, pid);

    for _ in 0..16 {
        let seq = REAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = parent.join(format!(".wtm-reap.{pid}.{seq}"));
        #[cfg(windows)]
        match fs::create_dir(&stage_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
        #[cfg(unix)]
        let c_stage = path_to_cstring(&stage_dir)?;
        // SAFETY: `c_stage` is a valid NUL-terminated path; `mkdir` creates
        // exclusively with mode 0o700 and fails with EEXIST on collision.
        #[cfg(unix)]
        let rc = unsafe { libc::mkdir(c_stage.as_ptr(), 0o700) };
        #[cfg(unix)]
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return None;
        }

        let staged_wt = stage_dir.join("wt");
        if fs::rename(target, &staged_wt).is_ok() {
            return Some(stage_dir);
        }
        let _ = fs::remove_dir(&stage_dir);
        return None;
    }

    None
}

// ---------------------------------------------------------------------------
// Fast parallel recursive unlink (`openat` / `unlinkat`, symlink-safe)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(windows, allow(dead_code))]
enum UnlinkGate {
    /// No concurrency slot (tiny admin directories).
    None,
    /// Foreground synchronous worktree removals.
    Foreground,
    /// Detached background `wtm-reap` threads (isolated from foreground so
    /// foreground removals and admin cleanup never experience head-of-line blocking).
    Background,
}

/// On macOS APFS, blasting 10–16 concurrent threads of `unlinkat` against the
/// same volume triggers severe kernel metadata-lock contention (measured: 16
/// workers is ~1.8x slower than 4 workers on 32,000 files). Bounding active
/// foreground unlink streams to 4 and background `wtm-reap` streams to a
/// separate gate of 2 keeps APFS at peak throughput while ensuring foreground
/// removals and tiny admin-dir cleanups NEVER wait behind background reapers.
/// On Linux this guard is a zero-cost no-op so ext4/xfs/tmpfs scale across all cores.
#[cfg(target_os = "macos")]
struct UnlinkSlot {
    gate: &'static (std::sync::Mutex<usize>, std::sync::Condvar),
}

#[cfg(target_os = "macos")]
impl UnlinkSlot {
    const MAX_FOREGROUND: usize = 4;
    const MAX_BACKGROUND: usize = 2;

    fn foreground_gate() -> &'static (std::sync::Mutex<usize>, std::sync::Condvar) {
        static GATE: std::sync::OnceLock<(std::sync::Mutex<usize>, std::sync::Condvar)> =
            std::sync::OnceLock::new();
        GATE.get_or_init(|| (std::sync::Mutex::new(0), std::sync::Condvar::new()))
    }

    fn background_gate() -> &'static (std::sync::Mutex<usize>, std::sync::Condvar) {
        static GATE: std::sync::OnceLock<(std::sync::Mutex<usize>, std::sync::Condvar)> =
            std::sync::OnceLock::new();
        GATE.get_or_init(|| (std::sync::Mutex::new(0), std::sync::Condvar::new()))
    }

    fn acquire(kind: UnlinkGate) -> Option<Self> {
        let (gate, max) = match kind {
            UnlinkGate::None => return None,
            UnlinkGate::Foreground => (Self::foreground_gate(), Self::MAX_FOREGROUND),
            UnlinkGate::Background => (Self::background_gate(), Self::MAX_BACKGROUND),
        };
        let (lock, cvar) = gate;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= max {
            active = cvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        Some(Self { gate })
    }
}

#[cfg(target_os = "macos")]
impl Drop for UnlinkSlot {
    fn drop(&mut self) {
        let (lock, cvar) = self.gate;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cvar.notify_one();
    }
}

#[cfg(not(target_os = "macos"))]
struct UnlinkSlot;

#[cfg(not(target_os = "macos"))]
impl UnlinkSlot {
    #[inline]
    fn acquire(_kind: UnlinkGate) -> Option<Self> {
        None
    }
}

/// Remove a tiny `.git/worktrees/<name>` admin directory without acquiring any
/// `UnlinkSlot` so admin cleanup can never block behind bulk/background unlinks.
fn remove_admin_dir_fast(admin_dir: &Path) -> io::Result<()> {
    remove_tree_fast_opts(admin_dir, false, UnlinkGate::None)
}

/// Remove a directory tree (or single file/symlink) rapidly without following
/// symlinks, parallelizing across subdirectories via rayon and recovering from
/// read-only files/directories with symlink-safe `fchmod`/`fchmodat`.
#[allow(dead_code)]
pub(crate) fn remove_tree_fast(root: &Path) -> io::Result<()> {
    remove_tree_fast_opts(root, true, UnlinkGate::Foreground)
}

/// `std` never follows symlinks or junctions here, and deletes read-only files.
#[cfg(windows)]
fn remove_tree_fast_opts(
    root: &Path,
    _parallel_subdirs: bool,
    _gate: UnlinkGate,
) -> io::Result<()> {
    match fs::remove_dir_all(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(unix)]
fn remove_tree_fast_opts(root: &Path, parallel_subdirs: bool, gate: UnlinkGate) -> io::Result<()> {
    let c_root = path_to_cstring(root)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;

    let _slot = (!parallel_subdirs).then(|| UnlinkSlot::acquire(gate));

    let fd = open_dir_root_nofollow(&c_root)?;
    match fd {
        OpenRootResult::AlreadyGone => Ok(()),
        OpenRootResult::NotDir => {
            // SAFETY: `c_root` is valid NUL-terminated path.
            let rc = unsafe { libc::unlink(c_root.as_ptr()) };
            if rc == 0 {
                Ok(())
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOENT) {
                    Ok(())
                } else {
                    Err(err)
                }
            }
        }
        OpenRootResult::Dir(owned) => {
            clear_dir_fd(owned, parallel_subdirs, gate)?;
            // SAFETY: `c_root` is valid NUL-terminated path.
            let rc = unsafe { libc::rmdir(c_root.as_ptr()) };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(()),
                Some(libc::EACCES | libc::EPERM) => {
                    // Best-effort symlink-safe chmod on root dir itself, then retry rmdir.
                    chmod_at_nofollow(libc::AT_FDCWD, &c_root, 0o700, true);
                    if unsafe { libc::rmdir(c_root.as_ptr()) } == 0 {
                        Ok(())
                    } else {
                        let err2 = io::Error::last_os_error();
                        if err2.raw_os_error() == Some(libc::ENOENT) {
                            Ok(())
                        } else {
                            Err(err2)
                        }
                    }
                }
                _ => Err(err),
            }
        }
    }
}

#[cfg(unix)]
enum OpenRootResult {
    AlreadyGone,
    NotDir,
    Dir(OwnedFd),
}

#[cfg(unix)]
fn open_dir_root_nofollow(c_root: &CStr) -> io::Result<OpenRootResult> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `c_root` is a valid NUL-terminated path.
    let fd = unsafe { libc::open(c_root.as_ptr(), flags) };
    if fd >= 0 {
        // SAFETY: `fd` is exclusively owned here.
        return Ok(OpenRootResult::Dir(unsafe { OwnedFd::from_raw_fd(fd) }));
    }

    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOENT) => Ok(OpenRootResult::AlreadyGone),
        Some(libc::ENOTDIR | libc::ELOOP) => Ok(OpenRootResult::NotDir),
        Some(libc::EACCES | libc::EPERM) => {
            // Confirm it is a real directory (not a symlink) before chmodding.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `c_root` and `st` are valid pointers.
            if unsafe { libc::lstat(c_root.as_ptr(), &mut st) } != 0 {
                let st_err = io::Error::last_os_error();
                if st_err.raw_os_error() == Some(libc::ENOENT) {
                    return Ok(OpenRootResult::AlreadyGone);
                }
                return Err(st_err);
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                return Ok(OpenRootResult::NotDir);
            }
            chmod_at_nofollow(libc::AT_FDCWD, c_root, 0o700, true);
            let fd2 = unsafe { libc::open(c_root.as_ptr(), flags) };
            if fd2 >= 0 {
                Ok(OpenRootResult::Dir(unsafe { OwnedFd::from_raw_fd(fd2) }))
            } else {
                let err2 = io::Error::last_os_error();
                if err2.raw_os_error() == Some(libc::ENOENT) {
                    Ok(OpenRootResult::AlreadyGone)
                } else {
                    Err(err2)
                }
            }
        }
        _ => Err(err),
    }
}

#[cfg(unix)]
struct DirGuard(*mut libc::DIR);

#[cfg(unix)]
impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was opened via `fdopendir` and is owned solely
            // by this guard; `closedir` also closes the underlying fd.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

#[cfg(unix)]
fn clear_dir_fd(owned_fd: OwnedFd, parallel_subdirs: bool, gate: UnlinkGate) -> io::Result<()> {
    let raw_fd = owned_fd.into_raw_fd();
    // SAFETY: `raw_fd` is an open directory fd; on success `fdopendir` takes
    // ownership of it, on failure we close it explicitly.
    let dir_ptr = unsafe { libc::fdopendir(raw_fd) };
    if dir_ptr.is_null() {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(raw_fd);
        }
        return Err(err);
    }
    let dir = DirGuard(dir_ptr);
    // SAFETY: `dir.0` is valid for the lifetime of `dir`.
    let dirfd = unsafe { libc::dirfd(dir.0) };

    // Collect entries BEFORE mutating the directory so APFS/ext4 directory
    // B-tree rebalancing during unlink can never cause `readdir` to skip entries.
    let mut file_buf: Vec<u8> = Vec::new();
    let mut file_offsets: Vec<usize> = Vec::new();
    let mut subdirs: Vec<CString> = Vec::new();

    loop {
        clear_errno();
        // SAFETY: `dir.0` is an open `DIR*` accessed only on this thread.
        let entry = unsafe { libc::readdir(dir.0) };
        if entry.is_null() {
            let err_code = read_errno();
            if err_code != 0 {
                return Err(io::Error::from_raw_os_error(err_code));
            }
            break;
        }

        // SAFETY: `entry` is non-null and `d_name` is NUL-terminated.
        let name_cstr = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let name_bytes = name_cstr.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }

        // SAFETY: `entry` is non-null.
        let d_type = unsafe { (*entry).d_type };
        match d_type {
            libc::DT_DIR => {
                subdirs.push(name_cstr.to_owned());
            }
            libc::DT_UNKNOWN if is_dir_at_nofollow(dirfd, name_cstr) => {
                subdirs.push(name_cstr.to_owned());
            }
            _ => {
                file_offsets.push(file_buf.len());
                file_buf.extend_from_slice(name_bytes);
                file_buf.push(0);
            }
        }
    }

    let mut dir_chmodded = false;

    for off in file_offsets {
        // SAFETY: every offset in `file_offsets` starts a NUL-terminated name
        // inside `file_buf`.
        let name_ptr = unsafe { file_buf.as_ptr().add(off).cast::<libc::c_char>() };
        unlink_file_entry(dirfd, name_ptr, &mut dir_chmodded, &mut subdirs)?;
    }

    // `readdir` is completely finished; concurrent `openat`/`unlinkat` on
    // `dirfd` across rayon workers is thread-safe, and `dir` stays open until
    // `par_iter()` returns. Each parallel subdir worker acquires an
    // `UnlinkSlot` and recurses sequentially so permits can never deadlock.
    if parallel_subdirs && subdirs.len() >= 2 {
        subdirs.par_iter().try_for_each(|sub| {
            let _slot = UnlinkSlot::acquire(gate);
            remove_subdir_at(dirfd, sub, false, gate)
        })?;
    } else {
        for sub in &subdirs {
            remove_subdir_at(dirfd, sub, parallel_subdirs, gate)?;
        }
    }

    drop(dir);
    Ok(())
}

#[cfg(unix)]
fn unlink_file_entry(
    dirfd: RawFd,
    name_ptr: *const libc::c_char,
    dir_chmodded: &mut bool,
    subdirs: &mut Vec<CString>,
) -> io::Result<()> {
    // SAFETY: `dirfd` is an open directory fd and `name_ptr` is NUL-terminated.
    if unsafe { libc::unlinkat(dirfd, name_ptr, 0) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOENT) => Ok(()),
        Some(libc::EISDIR) => {
            // SAFETY: `name_ptr` is NUL-terminated.
            let cstr = unsafe { CStr::from_ptr(name_ptr) };
            subdirs.push(cstr.to_owned());
            Ok(())
        }
        Some(libc::EACCES | libc::EPERM) => {
            // On macOS, `unlinkat(..., 0)` on a directory returns EPERM.
            // SAFETY: `name_ptr` is NUL-terminated.
            let cstr = unsafe { CStr::from_ptr(name_ptr) };
            if is_dir_at_nofollow(dirfd, cstr) {
                subdirs.push(cstr.to_owned());
                return Ok(());
            }
            if !*dir_chmodded {
                // Make the parent directory writable + searchable.
                unsafe {
                    libc::fchmod(dirfd, 0o700);
                }
                *dir_chmodded = true;
                if unsafe { libc::unlinkat(dirfd, name_ptr, 0) } == 0 {
                    return Ok(());
                }
                let err2 = io::Error::last_os_error();
                if err2.raw_os_error() == Some(libc::ENOENT) {
                    return Ok(());
                }
            }
            // Fallback: make regular file writable (never follow symlinks) and retry.
            if is_reg_at_nofollow(dirfd, cstr) {
                chmod_at_nofollow(dirfd, cstr, 0o600, false);
                if unsafe { libc::unlinkat(dirfd, name_ptr, 0) } == 0 {
                    return Ok(());
                }
                let err3 = io::Error::last_os_error();
                if err3.raw_os_error() == Some(libc::ENOENT) {
                    return Ok(());
                }
                return Err(err3);
            }
            Err(io::Error::last_os_error())
        }
        _ => Err(err),
    }
}

#[cfg(unix)]
fn remove_subdir_at(
    parent_fd: RawFd,
    name: &CStr,
    parallel_subdirs: bool,
    gate: UnlinkGate,
) -> io::Result<()> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is an open directory fd and `name` is NUL-terminated.
    let mut child_fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
    if child_fd < 0 {
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOENT) => return Ok(()),
            Some(libc::ENOTDIR | libc::ELOOP) => {
                // Entry changed to non-dir/symlink; unlink it without recursing.
                let rc = unsafe { libc::unlinkat(parent_fd, name.as_ptr(), 0) };
                if rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
                    return Ok(());
                }
                return Err(io::Error::last_os_error());
            }
            Some(libc::EACCES | libc::EPERM) => {
                if !is_dir_at_nofollow(parent_fd, name) {
                    return Err(err);
                }
                // Ensure both parent (searchable/writable) and child dir are accessible
                // without ever following a swapped-in symlink.
                unsafe {
                    libc::fchmod(parent_fd, 0o700);
                }
                chmod_at_nofollow(parent_fd, name, 0o700, true);
                child_fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
                if child_fd < 0 {
                    let err2 = io::Error::last_os_error();
                    if err2.raw_os_error() == Some(libc::ENOENT) {
                        return Ok(());
                    }
                    return Err(err2);
                }
            }
            _ => return Err(err),
        }
    }

    // SAFETY: `child_fd` is exclusively owned here.
    let owned = unsafe { OwnedFd::from_raw_fd(child_fd) };
    clear_dir_fd(owned, parallel_subdirs, gate)?;

    // SAFETY: `parent_fd` is valid and `name` is NUL-terminated.
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOENT) => Ok(()),
        Some(libc::EACCES | libc::EPERM) => {
            unsafe {
                libc::fchmod(parent_fd, 0o700);
            }
            if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
                Ok(())
            } else {
                let err2 = io::Error::last_os_error();
                if err2.raw_os_error() == Some(libc::ENOENT) {
                    Ok(())
                } else {
                    Err(err2)
                }
            }
        }
        _ => Err(err),
    }
}

/// Best-effort symlink-safe `chmod` on a directory or regular file during
/// read-only unlink recovery. Never follows a symlink even under a TOCTOU swap.
#[cfg(unix)]
fn chmod_at_nofollow(dirfd: RawFd, name: &CStr, mode: libc::mode_t, expect_dir: bool) {
    // SAFETY: `dirfd` is valid (or `AT_FDCWD`), `name` is NUL-terminated.
    let rc = unsafe { libc::fchmodat(dirfd, name.as_ptr(), mode, libc::AT_SYMLINK_NOFOLLOW) };
    if rc == 0 {
        return;
    }
    let err = io::Error::last_os_error().raw_os_error();
    if !matches!(err, Some(e) if e == libc::ENOTSUP || e == libc::EOPNOTSUPP) {
        return;
    }

    // Linux kernels/glibc without `AT_SYMLINK_NOFOLLOW` support in `fchmodat`:
    // open with `O_NOFOLLOW` + `fstat` type check + `fchmod`.
    let mut open_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    if expect_dir {
        open_flags |= libc::O_DIRECTORY;
    }
    let fd = unsafe { libc::openat(dirfd, name.as_ptr(), open_flags) };
    if fd >= 0 {
        // SAFETY: `fd` is newly opened and exclusively owned here.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } == 0 {
            let expected_fmt = if expect_dir {
                libc::S_IFDIR
            } else {
                libc::S_IFREG
            };
            if (st.st_mode & libc::S_IFMT) == expected_fmt {
                unsafe {
                    libc::fchmod(owned.as_raw_fd(), mode);
                }
            }
        }
    } else {
        // For mode-000 directories on older Linux, `O_PATH | O_DIRECTORY | O_NOFOLLOW`
        // pins the exact non-symlink directory dentry without requiring read bits.
        #[cfg(target_os = "linux")]
        if expect_dir {
            let path_fd = unsafe {
                libc::openat(
                    dirfd,
                    name.as_ptr(),
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if path_fd >= 0 {
                let owned = unsafe { OwnedFd::from_raw_fd(path_fd) };
                let proc_path = format!("/proc/self/fd/{}", owned.as_raw_fd());
                if let Ok(c_proc) = CString::new(proc_path) {
                    unsafe {
                        libc::chmod(c_proc.as_ptr(), mode);
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
fn is_dir_at_nofollow(dirfd: RawFd, name: &CStr) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dirfd` is valid, `name` is NUL-terminated, `st` is valid.
    let ok =
        unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0 };
    ok && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
}

#[cfg(unix)]
fn is_reg_at_nofollow(dirfd: RawFd, name: &CStr) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dirfd` is valid, `name` is NUL-terminated, `st` is valid.
    let ok =
        unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0 };
    ok && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
}

#[cfg(unix)]
fn path_to_cstring(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
#[inline]
fn clear_errno() {
    // SAFETY: `__error()` returns the thread-local errno pointer on Darwin/BSD.
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
#[inline]
fn read_errno() -> i32 {
    // SAFETY: `__error()` returns the thread-local errno pointer on Darwin/BSD.
    unsafe { *libc::__error() }
}

#[cfg(target_os = "linux")]
#[inline]
fn clear_errno() {
    // SAFETY: `__errno_location()` returns the thread-local errno pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

#[cfg(target_os = "linux")]
#[inline]
fn read_errno() -> i32 {
    // SAFETY: `__errno_location()` returns the thread-local errno pointer on Linux.
    unsafe { *libc::__errno_location() }
}

// ---------------------------------------------------------------------------
// Branch deletion helpers: hooks, checked-out guard, config section cleanup
// ---------------------------------------------------------------------------

/// Collect `refs/heads/<name>` branch names present in `<git_dir>/packed-refs`
/// in a single read (empty set when `packed-refs` does not exist).
fn load_packed_branch_names(git_dir: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(content) = fs::read_to_string(git_dir.join("packed-refs")) else {
        return set;
    };
    for line in content.lines() {
        if line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        if let Some((_, refname)) = line.split_once(' ') {
            if let Some(branch) = refname.trim().strip_prefix("refs/heads/") {
                set.insert(branch.to_string());
            }
        }
    }
    set
}

/// Fast-path deletion for a local branch stored solely as a loose ref file
/// under `<git_dir>/refs/heads/<name>`. Returns `true` if deleted; `false`
/// falls through to `git2::Branch::delete()`.
fn try_delete_loose_branch_fast(git_dir: &Path, branch: &str) -> bool {
    if branch.is_empty()
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains('\0')
        || branch
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return false;
    }
    if git2::Branch::name_is_valid(branch) != Ok(true) {
        return false;
    }

    let heads_root = git_dir.join("refs").join("heads");
    let ref_path = heads_root.join(branch);
    let Ok(meta) = fs::symlink_metadata(&ref_path) else {
        return false;
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    if fs::remove_file(&ref_path).is_err() {
        return false;
    }
    prune_empty_parents(&ref_path, &heads_root);

    let logs_root = git_dir.join("logs").join("refs").join("heads");
    let log_path = logs_root.join(branch);
    if fs::remove_file(&log_path).is_ok() {
        prune_empty_parents(&log_path, &logs_root);
    }

    true
}

fn prune_empty_parents(leaf: &Path, stop_at: &Path) {
    let mut cur = leaf.parent();
    while let Some(dir) = cur {
        if dir == stop_at {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn delete_branches_via_gitcmd(main_root: &Path, branches: &[&str]) -> Vec<BranchDeleteFailure> {
    if gitcmd::branch_delete(main_root, branches).is_ok() {
        return Vec::new();
    }
    let mut failures = Vec::new();
    for &branch in branches {
        if let Err(error) = gitcmd::branch_delete(main_root, &[branch]) {
            failures.push(BranchDeleteFailure {
                branch: branch.to_string(),
                error,
            });
        }
    }
    failures
}

fn has_reference_transaction_hook(
    git_dir: &Path,
    main_root: &Path,
    repo: &git2::Repository,
    repo_cfg: &RepoConfig,
) -> bool {
    let hooks_dir = if let Some(ref raw) = repo_cfg.hooks_path {
        resolve_hooks_path(main_root, raw)
    } else if let Ok(cfg) = repo.config() {
        match cfg.get_path("core.hooksPath") {
            Ok(p) => {
                if p.is_absolute() {
                    p
                } else {
                    main_root.join(p)
                }
            }
            Err(_) => git_dir.join("hooks"),
        }
    } else {
        git_dir.join("hooks")
    };

    let hook = hooks_dir.join("reference-transaction");
    #[cfg(windows)]
    return hook.is_file();
    #[cfg(unix)]
    fs::metadata(&hook)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn resolve_hooks_path(main_root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        main_root.join(p)
    }
}

fn has_worktree_prune_expire_config(git_dir: &Path) -> bool {
    let repo_cfg = RepoConfig::load(git_dir);
    if repo_cfg.worktree_prune_expire.is_some() || repo_cfg.has_includes || repo_cfg.worktree_config
    {
        return true;
    }
    git2::Config::open_default()
        .ok()
        .and_then(|c| c.get_string("gc.worktreePruneExpire").ok())
        .is_some()
}

/// Map branches currently checked out or in an active rebase/bisect session
/// (`HEAD`, `rebase-merge/head-name`, `rebase-apply/head-name`, `BISECT_START`)
/// to the worktree path using them (main + all linked worktrees).
fn collect_checked_out_branches(git_dir: &Path) -> std::collections::HashMap<String, PathBuf> {
    let mut map = std::collections::HashMap::new();

    let main_path = git_dir.parent().unwrap_or(git_dir).to_path_buf();
    collect_worktree_in_use_branches(git_dir, &main_path, &mut map);

    let Ok(entries) = fs::read_dir(git_dir.join("worktrees")) else {
        return map;
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        let wt_path = fs::read_to_string(admin.join("gitdir"))
            .ok()
            .and_then(|c| crate::repo::parse_worktree_path(&admin, &c))
            .unwrap_or_else(|| admin.clone());
        collect_worktree_in_use_branches(&admin, &wt_path, &mut map);
    }

    map
}

fn collect_worktree_in_use_branches(
    meta_dir: &Path,
    wt_path: &Path,
    map: &mut std::collections::HashMap<String, PathBuf>,
) {
    if let Some(branch) = read_head_branch(&meta_dir.join("HEAD")) {
        map.entry(branch).or_insert_with(|| wt_path.to_path_buf());
    }
    for rel in [
        "rebase-merge/head-name",
        "rebase-apply/head-name",
        "BISECT_START",
    ] {
        let Ok(content) = fs::read_to_string(meta_dir.join(rel)) else {
            continue;
        };
        let line = content.lines().next().unwrap_or("").trim();
        if line.is_empty() || line == "detached HEAD" {
            continue;
        }
        let branch = line.strip_prefix("refs/heads/").unwrap_or(line);
        if !branch.is_empty() {
            map.entry(branch.to_string())
                .or_insert_with(|| wt_path.to_path_buf());
        }
    }
}

fn read_head_branch(head_file: &Path) -> Option<String> {
    let content = fs::read_to_string(head_file).ok()?;
    let line = content.lines().next()?.trim();
    let refname = line.strip_prefix("ref:")?.trim();
    refname.strip_prefix("refs/heads/").map(str::to_owned)
}

/// Remove `[branch "<name>"]` sections (and all their keys, including custom
/// keys like `description`) from `<git_dir>/config` for every deleted branch,
/// matching `git branch -D`.
///
/// Acquires `<git_dir>/config.lock` BEFORE reading `<git_dir>/config` (with
/// brief retries on `AlreadyExists`), preserves the original file mode via
/// `fchmod`, and atomically renames into place.
fn cleanup_branch_config_sections(
    git_dir: &Path,
    repo: &git2::Repository,
    deleted: &HashSet<&str>,
) {
    let config_path = git_dir.join("config");
    let lock_path = git_dir.join("config.lock");

    // Lock BEFORE reading `.git/config` so concurrent config writers can never
    // be clobbered by a stale read-modify-write.
    let mut lock_file = None;
    for attempt in 0..10 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(f) => {
                lock_file = Some(f);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 9 => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }

    if let Some(mut file) = lock_file {
        struct LockFileGuard<'a> {
            path: &'a Path,
            armed: bool,
        }
        impl Drop for LockFileGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let _ = fs::remove_file(self.path);
                }
            }
        }
        let mut lock_guard = LockFileGuard {
            path: &lock_path,
            armed: true,
        };

        #[cfg(unix)]
        let Ok(meta) = fs::metadata(&config_path) else {
            return;
        };
        #[cfg(unix)]
        let orig_mode = (meta.permissions().mode() & 0o7777) as libc::mode_t;
        let Ok(content) = fs::read_to_string(&config_path) else {
            return;
        };
        let Some(rewritten) = strip_branch_sections(&content, deleted) else {
            return;
        };

        #[cfg(windows)]
        let chmod_ok = true;
        // SAFETY: `file` holds a valid open descriptor for `config.lock`.
        #[cfg(unix)]
        let chmod_ok = unsafe { libc::fchmod(file.as_raw_fd(), orig_mode) } == 0;
        if chmod_ok && file.write_all(rewritten.as_bytes()).is_ok() && file.flush().is_ok() && {
            drop(file);
            fs::rename(&lock_path, &config_path).is_ok()
        } {
            lock_guard.armed = false;
            return;
        }
        return;
    }

    // Lock contention fallback: remove keys via git2's local config.
    if let Ok(cfg) = repo.config() {
        if let Ok(mut local) = cfg.open_level(git2::ConfigLevel::Local) {
            let mut keys = Vec::new();
            if let Ok(mut entries) = local.entries(None) {
                while let Some(Ok(entry)) = entries.next() {
                    if let Ok(name) = entry.name() {
                        if deleted
                            .iter()
                            .any(|b| name.starts_with(&format!("branch.{b}.")))
                        {
                            keys.push(name.to_string());
                        }
                    }
                }
            }
            for key in keys {
                let _ = local.remove_multivar(&key, ".*");
            }
        }
    }
}

/// Strip every `[branch "<name>"]` (or legacy `[branch.<name>]`) section whose
/// subsection is in `deleted`. Returns `None` if nothing matched (so the caller
/// skips rewriting `.git/config` altogether).
fn strip_branch_sections(content: &str, deleted: &HashSet<&str>) -> Option<String> {
    let mut out = String::with_capacity(content.len());
    let mut changed = false;
    let mut skipping = false;
    let mut in_continuation = false;

    for raw_line in content.split_inclusive('\n') {
        let line_no_nl = raw_line.trim_end_matches(['\r', '\n']);

        if in_continuation {
            in_continuation = ends_with_unescaped_backslash(line_no_nl);
            if !skipping {
                out.push_str(raw_line);
            }
            continue;
        }

        let trimmed = line_no_nl.trim_start();
        if trimmed.starts_with('[') {
            if let Some((sec, sub, rest)) = parse_section_header(trimmed) {
                if sec == "branch" && sub.as_deref().is_some_and(|s| deleted.contains(s)) {
                    skipping = true;
                    changed = true;
                    let rest_trim = rest.trim_start();
                    if !rest_trim.is_empty()
                        && !rest_trim.starts_with('#')
                        && !rest_trim.starts_with(';')
                    {
                        in_continuation = ends_with_unescaped_backslash(rest_trim);
                    }
                    continue;
                } else {
                    skipping = false;
                    let rest_trim = rest.trim_start();
                    if !rest_trim.is_empty()
                        && !rest_trim.starts_with('#')
                        && !rest_trim.starts_with(';')
                    {
                        in_continuation = ends_with_unescaped_backslash(rest_trim);
                    }
                    out.push_str(raw_line);
                    continue;
                }
            }
        }

        if !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with(';') {
            in_continuation = ends_with_unescaped_backslash(line_no_nl);
        }

        if !skipping {
            out.push_str(raw_line);
        }
    }

    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};

    fn repo_ctx(main: &Path) -> RepoContext {
        RepoContext {
            main_root: canonicalize_lossy(main),
            git_dir: canonicalize_lossy(&main.join(".git")),
            repo_name: "main".to_string(),
        }
    }

    #[test]
    fn strip_branch_sections_removes_target_and_preserves_others() {
        let raw = "\
[core]
\tbare = false
[branch \"main\"]
\tremote = origin
\tmerge = refs/heads/main
[branch \"feat/gone\"]
\tremote = origin
\tmerge = refs/heads/feat/gone
\tdescription = multi \\
\t\t[looks-like-section] line
[branch \"keep\"]
\tdescription = still here
";
        let deleted: HashSet<&str> = ["feat/gone"].into_iter().collect();
        let stripped = strip_branch_sections(raw, &deleted).expect("should match");
        assert!(!stripped.contains("feat/gone"), "{stripped}");
        assert!(!stripped.contains("looks-like-section"), "{stripped}");
        assert!(stripped.contains("[branch \"main\"]"), "{stripped}");
        assert!(stripped.contains("[branch \"keep\"]"), "{stripped}");
        assert!(stripped.contains("still here"), "{stripped}");

        // Fast path: returns None when no branch section matches.
        let none_deleted: HashSet<&str> = ["nonexistent"].into_iter().collect();
        assert!(strip_branch_sections(raw, &none_deleted).is_none());
    }

    #[test]
    fn native_remove_refuses_locked_even_with_force() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let wt = tmp.path().join("wt-locked");
        git(
            &main,
            &["worktree", "add", "-b", "locked-b", wt.to_str().unwrap()],
        );
        git(
            &main,
            &[
                "worktree",
                "lock",
                wt.to_str().unwrap(),
                "--reason",
                "agent-busy",
            ],
        );

        let ctx = repo_ctx(&main);
        let target = RemoveTarget {
            registry_name: "wt-locked",
            display_name: "locked-b",
            path: &wt,
            is_missing: false,
        };

        let err = remove_worktree_native(&ctx, &target, true).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("locked") && msg.contains("agent-busy"),
            "expected lock error with reason, got: {msg}"
        );
        assert!(wt.is_dir(), "locked worktree must not be deleted");
        assert!(main.join(".git/worktrees/wt-locked").is_dir());
    }

    #[test]
    fn native_remove_handles_readonly_files_and_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let wt = tmp.path().join("wt-ro");
        git(
            &main,
            &["worktree", "add", "-b", "ro", wt.to_str().unwrap()],
        );

        // Create nested read-only directories and read-only files (untracked -> force=true).
        let ro_dir = wt.join("locked_dir").join("inner");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_file = ro_dir.join("secret.txt");
        fs::write(&ro_file, "readonly\n").unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            fs::set_permissions(wt.join("locked_dir"), fs::Permissions::from_mode(0o555)).unwrap();
        }
        #[cfg(windows)]
        for path in [&ro_file, &ro_dir, &wt.join("locked_dir")] {
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_readonly(true);
            fs::set_permissions(path, perms).unwrap();
        }

        let ctx = repo_ctx(&main);
        let target = RemoveTarget {
            registry_name: "wt-ro",
            display_name: "ro",
            path: &wt,
            is_missing: false,
        };

        remove_worktree_native(&ctx, &target, true).expect("should remove read-only tree");
        assert!(!wt.exists(), "read-only worktree must be removed");
        assert!(!main.join(".git/worktrees/wt-ro").exists());
    }

    #[test]
    fn native_remove_never_deletes_unmanaged_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let unmanaged = tmp.path().join("not-a-worktree");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("precious.txt"), "keep\n").unwrap();

        let ctx = repo_ctx(&main);
        let target = RemoveTarget {
            registry_name: "not-a-worktree",
            display_name: "not-a-worktree",
            path: &unmanaged,
            is_missing: false,
        };

        assert!(remove_worktree_native(&ctx, &target, true).is_err());
        assert!(
            unmanaged.join("precious.txt").is_file(),
            "unmanaged directory must NEVER be deleted"
        );
    }

    #[test]
    fn native_remove_falls_back_on_submodule_without_force_and_succeeds_with_force() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sub = tmp.path().join("sub");
        init_repo(&sub);
        let main = tmp.path().join("main");
        init_repo(&main);

        git(
            &main,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                sub.to_str().unwrap(),
                "vendor/sub",
            ],
        );
        git(&main, &["commit", "-m", "add submodule"]);

        let wt = tmp.path().join("wt-sub");
        git(
            &main,
            &["worktree", "add", "-b", "sub-b", wt.to_str().unwrap()],
        );
        git(
            &wt,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
            ],
        );

        let admin = main.join(".git/worktrees/wt-sub");
        assert_eq!(
            scan_index_for_gitlinks(&admin.join("index")),
            IndexSubmoduleCheck::HasGitlink
        );

        let ctx = repo_ctx(&main);
        let target = RemoveTarget {
            registry_name: "wt-sub",
            display_name: "sub-b",
            path: &wt,
            is_missing: false,
        };

        // Without --force: falls back to git worktree remove, which refuses submodules.
        let err = remove_worktree_native(&ctx, &target, false).unwrap_err();
        assert!(
            err.to_string().contains("submodule"),
            "expected git's submodule refusal, got: {err}"
        );
        assert!(wt.is_dir(), "worktree with submodule must survive !force");

        // With --force: removes cleanly.
        remove_worktree_native(&ctx, &target, true).unwrap();
        assert!(!wt.exists());
        assert!(!admin.exists());
    }

    #[test]
    fn delete_branches_native_cleans_branch_config_and_attributes_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        git(&main, &["branch", "b1"]);
        git(&main, &["branch", "b2"]);
        git(&main, &["branch", "nested/leaf"]);
        git(&main, &["branch", "packed-b"]);
        git(&main, &["pack-refs", "--all"]);
        git(&main, &["branch", "loose-after-pack"]);
        git(&main, &["config", "branch.b1.remote", "origin"]);
        git(&main, &["config", "branch.b1.merge", "refs/heads/b1"]);
        git(&main, &["config", "branch.b1.description", "feature one"]);
        git(&main, &["config", "branch.main.description", "keep main"]);

        let ctx = repo_ctx(&main);
        let failures = delete_branches_native(
            &ctx.git_dir,
            &ctx.main_root,
            &[
                "b1",
                "nope",
                "b2",
                "nested/leaf",
                "packed-b",
                "loose-after-pack",
            ],
        );
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].branch, "nope");

        for gone in ["b1", "b2", "nested/leaf", "packed-b", "loose-after-pack"] {
            assert!(
                git(&main, &["branch", "--list", gone]).is_empty(),
                "branch {gone} should be deleted"
            );
        }
        assert!(
            !main.join(".git/refs/heads/nested").exists(),
            "empty parent dir refs/heads/nested should be cleaned"
        );

        let config_after = fs::read_to_string(main.join(".git/config")).unwrap();
        assert!(
            !config_after.contains("[branch \"b1\"]"),
            "branch.b1 section must be removed:\n{config_after}"
        );
        assert!(
            !config_after.contains("feature one"),
            "branch.b1 custom keys must be removed:\n{config_after}"
        );
        assert!(
            config_after.contains("keep main"),
            "unrelated branch config must stay intact:\n{config_after}"
        );
    }

    #[test]
    fn delete_branches_native_respects_reference_transaction_hook() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        git(&main, &["branch", "hooked"]);

        let marker = tmp.path().join("hook-ran");
        let hook = main.join(".git/hooks/reference-transaction");
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        let ctx = repo_ctx(&main);
        let failures = delete_branches_native(&ctx.git_dir, &ctx.main_root, &["hooked"]);
        assert!(failures.is_empty(), "{:?}", failures.len());
        assert!(
            marker.exists(),
            "reference-transaction hook must have fired via gitcmd fallback"
        );
    }

    #[test]
    fn worktree_prune_native_cleans_stale_respects_locked_and_removes_empty_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let wt_valid = tmp.path().join("wt-valid");
        let wt_stale = tmp.path().join("wt-stale");
        let wt_locked_missing = tmp.path().join("wt-locked-missing");

        for (p, b) in [
            (&wt_valid, "valid"),
            (&wt_stale, "stale"),
            (&wt_locked_missing, "locked-missing"),
        ] {
            git(&main, &["worktree", "add", "-b", b, p.to_str().unwrap()]);
        }
        git(
            &main,
            &["worktree", "lock", wt_locked_missing.to_str().unwrap()],
        );
        fs::remove_dir_all(&wt_stale).unwrap();
        fs::remove_dir_all(&wt_locked_missing).unwrap();

        let ctx = repo_ctx(&main);
        worktree_prune_native(&ctx.git_dir, &ctx.main_root, &HashSet::new()).unwrap();

        assert!(main.join(".git/worktrees/wt-valid").is_dir());
        assert!(!main.join(".git/worktrees/wt-stale").exists());
        assert!(
            main.join(".git/worktrees/wt-locked-missing").is_dir(),
            "locked missing entry must not be pruned"
        );

        // Unlock and remove remaining entries -> `.git/worktrees` dir itself should be removed.
        git(
            &main,
            &["worktree", "unlock", wt_locked_missing.to_str().unwrap()],
        );
        fs::remove_dir_all(&wt_valid).unwrap();
        worktree_prune_native(&ctx.git_dir, &ctx.main_root, &HashSet::new()).unwrap();
        assert!(
            !main.join(".git/worktrees").exists(),
            "empty .git/worktrees directory should be removed"
        );
    }

    #[test]
    fn remove_worktree_async_reap_moves_immediately_and_cleans_staging() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let wt = tmp.path().join("wt-async");
        git(
            &main,
            &["worktree", "add", "-b", "async-b", wt.to_str().unwrap()],
        );
        // Populate nested subdirectories with files to exercise background unlink.
        for d in 0..8 {
            let sub = wt.join(format!("dir-{d}"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..20 {
                fs::write(sub.join(format!("file-{f}.txt")), "payload\n").unwrap();
            }
        }

        let ctx = repo_ctx(&main);
        let target = RemoveTarget {
            registry_name: "wt-async",
            display_name: "async-b",
            path: &wt,
            is_missing: false,
        };

        let handle = remove_worktree_async_reap_with_handle(&ctx, &target, true)
            .unwrap()
            .expect("async reap should spawn a background reaper thread");

        // Immediately on return: worktree path and git admin entry are already gone.
        assert!(!wt.exists(), "worktree path must be gone immediately");
        assert!(
            !main.join(".git/worktrees/wt-async").exists(),
            "admin dir must be gone immediately"
        );
        assert_eq!(git(&main, &["worktree", "list"]).lines().count(), 1);

        // Wait for background thread to finish and confirm zero staging leftovers.
        handle.join().unwrap();
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".wtm-reap."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "background reaper must leave zero staging dirs: {leftovers:?}"
        );
    }

    #[test]
    fn scan_index_supports_v2_v3_and_v4_formats() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        for i in 0..10 {
            fs::write(main.join(format!("file_{i}.txt")), format!("v{i}\n")).unwrap();
        }
        git(&main, &["add", "."]);
        git(&main, &["commit", "-m", "files"]);

        for version in ["2", "3", "4"] {
            git(&main, &["update-index", "--index-version", version]);
            assert_eq!(
                scan_index_for_gitlinks(&main.join(".git/index")),
                IndexSubmoduleCheck::Clean,
                "index v{version} should scan clean"
            );
        }
    }

    #[test]
    fn delete_branches_refuses_active_rebase_and_bisect_and_preserves_config_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        git(&main, &["branch", "rebasing-br"]);
        git(&main, &["branch", "bisecting-br"]);
        git(&main, &["branch", "deletable-br"]);
        git(
            &main,
            &["config", "branch.deletable-br.description", "temp"],
        );

        let wt = tmp.path().join("wt-ops");
        git(
            &main,
            &["worktree", "add", "--detach", wt.to_str().unwrap()],
        );

        // Simulate active rebase on `rebasing-br` in main and active bisect on `bisecting-br` in linked wt.
        let git_dir = main.join(".git");
        fs::create_dir_all(git_dir.join("rebase-merge")).unwrap();
        fs::write(
            git_dir.join("rebase-merge").join("head-name"),
            "refs/heads/rebasing-br\n",
        )
        .unwrap();
        let admin = git_dir.join("worktrees").join("wt-ops");
        fs::write(admin.join("BISECT_START"), "bisecting-br\n").unwrap();

        // Set a distinctive permission mode on `.git/config` and verify preservation.
        let cfg_path = git_dir.join("config");
        #[cfg(unix)]
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o640)).unwrap();

        let failures = delete_branches_native(
            &git_dir,
            &main,
            &["rebasing-br", "bisecting-br", "deletable-br"],
        );
        let failed_names: HashSet<_> = failures.iter().map(|f| f.branch.as_str()).collect();
        assert!(failed_names.contains("rebasing-br"));
        assert!(failed_names.contains("bisecting-br"));
        assert!(!failed_names.contains("deletable-br"));

        // Preserved config mode after rewriting out `branch.deletable-br`.
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o7777,
            0o640
        );
        let cfg_text = fs::read_to_string(&cfg_path).unwrap();
        assert!(!cfg_text.contains("deletable-br"));
    }

    #[test]
    fn async_reap_cleans_stale_dead_pid_dirs_and_handles_many_worktrees_without_blocking() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        // Plant a stale `.wtm-reap.<dead_pid>.0` directory (PID 99999999 is non-existent).
        let stale = tmp.path().join(".wtm-reap.99999999.0");
        fs::create_dir_all(stale.join("wt")).unwrap();
        fs::write(stale.join("wt").join("junk.txt"), "x").unwrap();

        // Create 20 worktrees and async-reap them all rapidly.
        let ctx = repo_ctx(&main);
        let mut handles = Vec::new();
        for i in 0..20 {
            let wt = tmp.path().join(format!("wt-many-{i}"));
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-b",
                    &format!("many-{i}"),
                    wt.to_str().unwrap(),
                ],
            );
            for d in 0..4 {
                let sub = wt.join(format!("d{d}"));
                fs::create_dir_all(&sub).unwrap();
                for f in 0..10 {
                    fs::write(sub.join(format!("f{f}.txt")), "data\n").unwrap();
                }
            }
            let target = RemoveTarget {
                registry_name: &format!("wt-many-{i}"),
                display_name: &format!("many-{i}"),
                path: &wt,
                is_missing: false,
            };
            if let Some(h) = remove_worktree_async_reap_with_handle(&ctx, &target, true).unwrap() {
                handles.push(h);
            }
            assert!(!wt.exists());
        }

        assert!(
            !stale.exists(),
            "stale dead-PID .wtm-reap dir must be cleaned up"
        );
        for h in handles {
            h.join().unwrap();
        }
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".wtm-reap."))
            .collect();
        assert!(leftovers.is_empty(), "leftover staging dirs: {leftovers:?}");
    }

    /// A linked worktree whose files are committed, so a non-forced removal
    /// gets past the dirty check and reaches the directory itself.
    #[cfg(windows)]
    fn committed_worktree(tmp: &Path, name: &str) -> (PathBuf, PathBuf, RepoContext) {
        let main = tmp.join("main");
        init_repo(&main);
        let wt = tmp.join(name);
        git(
            &main,
            &["worktree", "add", "-b", name, wt.to_str().unwrap()],
        );
        fs::write(wt.join("held.txt"), "held\n").unwrap();
        fs::write(wt.join("other.txt"), "other\n").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-m", "files"]);
        let ctx = repo_ctx(&main);
        (main, wt, ctx)
    }

    #[cfg(windows)]
    fn no_staging_leftovers(parent: &Path) -> bool {
        fs::read_dir(parent)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().starts_with(".wtm-reap."))
    }

    #[cfg(windows)]
    #[test]
    fn windows_remove_refuses_while_a_file_inside_is_open_and_deletes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (main, wt, ctx) = committed_worktree(tmp.path(), "wt-open");
        let held = fs::File::open(wt.join("held.txt")).unwrap();

        let target = RemoveTarget {
            registry_name: "wt-open",
            display_name: "wt-open",
            path: &wt,
            is_missing: false,
        };
        let err = remove_worktree_native(&ctx, &target, false).unwrap_err();
        assert!(
            err.to_string().contains("Nothing was deleted"),
            "expected an in-use refusal, got: {err}"
        );
        assert!(wt.join("held.txt").is_file());
        assert!(wt.join("other.txt").is_file(), "no file may be deleted");
        assert!(
            main.join(".git/worktrees/wt-open").is_dir(),
            "admin entry must survive a refused removal"
        );
        assert!(no_staging_leftovers(tmp.path()));

        // (b) The same removal succeeds once the handle is closed.
        drop(held);
        remove_worktree_native(&ctx, &target, false).unwrap();
        assert!(!wt.exists());
        assert!(!main.join(".git/worktrees/wt-open").exists());
        assert!(no_staging_leftovers(tmp.path()));
    }

    #[cfg(windows)]
    #[test]
    fn windows_remove_unlinks_junctions_and_symlinks_without_touching_targets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (main, wt, ctx) = committed_worktree(tmp.path(), "wt-links");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("inner")).unwrap();
        fs::write(outside.join("inner").join("precious.txt"), "keep\n").unwrap();
        fs::write(outside.join("top.txt"), "keep\n").unwrap();

        let junction = wt.join("junction");
        let made = crate::platform::command("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(made.success(), "mklink /J failed");
        std::os::windows::fs::symlink_dir(&outside, wt.join("dirlink")).unwrap();
        fs::create_dir(wt.join("nested")).unwrap();
        std::os::windows::fs::symlink_dir(&outside, wt.join("nested").join("dirlink")).unwrap();

        let target = RemoveTarget {
            registry_name: "wt-links",
            display_name: "wt-links",
            path: &wt,
            is_missing: false,
        };
        // Links are untracked, so this needs `force` to get past the dirty check.
        remove_worktree_native(&ctx, &target, true).unwrap();

        assert!(!wt.exists());
        assert!(!main.join(".git/worktrees/wt-links").exists());
        assert_eq!(
            fs::read_to_string(outside.join("inner").join("precious.txt")).unwrap(),
            "keep\n",
            "a junction or symlink target must never be deleted"
        );
        assert!(outside.join("top.txt").is_file());
        assert!(no_staging_leftovers(tmp.path()));
    }

    #[cfg(windows)]
    #[test]
    fn foreign_path_matching_main_or_missing_local_target_is_refused_safely() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let ctx = repo_ctx(&main);

        // (a) A foreign path whose drive-less spelling matches `ctx.main_root`
        // must report the foreign-path refusal, not `Error::MainWorktree`.
        let main_s = ctx.main_root.to_string_lossy();
        let foreign_main = main_s.get(2..).unwrap().replace('\\', "/");
        let target = RemoveTarget {
            registry_name: "wt-main",
            display_name: "wt-main",
            path: Path::new(&foreign_main),
            is_missing: false,
        };
        let err = remove_worktree_native(&ctx, &target, true).unwrap_err();
        assert!(
            err.to_string()
                .contains(crate::platform::FOREIGN_LOCK_REASON),
            "expected foreign refusal, got: {err}"
        );

        // (b) A foreign admin entry must never match a missing local Windows path
        // sharing the same drive-less suffix.
        let wt = tmp.path().join("wt-collide");
        git(
            &main,
            &["worktree", "add", "-b", "wt-collide", wt.to_str().unwrap()],
        );
        let wt_canon = crate::platform::canonicalize(&wt).unwrap();
        fs::remove_dir_all(&wt).unwrap();
        let wt_s = wt_canon.to_string_lossy();
        let foreign_wt = wt_s.get(2..).unwrap().replace('\\', "/");
        let admin = ctx.git_dir.join("worktrees").join("wt-collide");
        fs::write(admin.join("gitdir"), format!("{foreign_wt}/.git\n")).unwrap();

        assert!(
            !admin_dir_owns_target(&admin, &wt_canon, false),
            "foreign admin entry must not match a Windows path"
        );
    }

    #[test]
    fn worktree_prune_native_keeps_foreign_when_expire_and_stale_entries_exist() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        git(&main, &["config", "gc.worktreePruneExpire", "now"]);

        let wt_foreign = tmp.path().join("wt-foreign");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "wt-foreign",
                wt_foreign.to_str().unwrap(),
            ],
        );
        fs::remove_dir_all(&wt_foreign).unwrap();

        let admin = main.join(".git/worktrees/wt-foreign");
        let foreign_gitdir = if cfg!(windows) {
            "/home/me/wt-foreign/.git\n"
        } else {
            "C:/Users/me/wt-foreign/.git\n"
        };
        fs::write(admin.join("gitdir"), foreign_gitdir).unwrap();
        // A non-empty `to_prune` forces the `gc.worktreePruneExpire` branch.
        fs::write(main.join(".git/worktrees/stray-file"), "junk\n").unwrap();

        let ctx = repo_ctx(&main);
        worktree_prune_native(&ctx.git_dir, &ctx.main_root, &HashSet::new()).unwrap();
        assert!(
            admin.join("HEAD").is_file(),
            "foreign entry must survive even when to_prune is non-empty and pruneExpire is set"
        );
    }
}
