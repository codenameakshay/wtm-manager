//! `wtm remove` — remove a worktree, with dirty/main/cwd safety checks.
//!
//! The safety-checked removal itself lives in `remove_worktree`, shared by
//! the CLI command, the TUI `d` action, and the GUI. The "contains cwd"
//! guard is applied by the CLI and TUI only — the GUI process cwd is not
//! the user's shell, so refusing there would block a legitimate Remove.

use std::path::Path;
#[cfg(test)]
use std::sync::Mutex;

use serde::Serialize;

use crate::cli::{GlobalArgs, RemoveArgs};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::gitfast::remove::{self as fast_remove, RemoveTarget};
use crate::landing::Guard;
use crate::model::WorktreeInfo;
use crate::repo::RepoContext;
use crate::worktree::LightWorktree;

/// A branch that was deleted, and the commit it was on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeletedBranch {
    pub branch: String,
    /// Full commit id. The commit stays in the repository for a while, so
    /// `git branch <branch> <commit>` brings the branch back.
    pub commit: String,
}

impl std::fmt::Display for DeletedBranch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { branch, commit } = self;
        let short = commit.get(..12).unwrap_or(commit);
        write!(
            f,
            "'{branch}' (was {short}; to restore: git branch {branch} {short})"
        )
    }
}

/// Enforce that the repo's protected branches can be read and, when deleting
/// the branch too, that the target branch is not protected.
fn check_protected(config: &Config, target: &LightWorktree, with_branch: bool) -> Result<()> {
    config.require_protected_branches()?;
    if let Some(branch) = target.branch.as_deref().filter(|_| with_branch) {
        if config.prune.protected_branches.iter().any(|p| p == branch) {
            return Err(Error::ProtectedBranch(branch.to_string()));
        }
    }
    Ok(())
}

/// Remove a worktree (picked interactively when no name is given).
pub fn run(args: &RemoveArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare_checked(global, Config::require_protected_branches)?;
    let mut prompted = args.name.is_none();
    let target = super::resolve_target(&ctx, args.name.as_deref(), "remove")?;

    // Validate branch deletion before removing the worktree. A protected
    // branch must leave the entire worktree operation untouched.
    check_protected(&config, &target, args.with_branch)?;

    let standing_inside = contains_cwd(&target.path) && !target.is_main;
    if standing_inside && crate::cdfile::cd_file().is_none() {
        let go_to_main = if cfg!(windows) {
            "Set-Location (wtm path main)"
        } else {
            "cd \"$(wtm path main)\""
        };
        return Err(Error::Other(format!(
            "refusing to remove '{}': it contains the current directory. Run `{go_to_main}` first. \
             With the shell setup from `wtm init`, wtm moves you there by itself",
            target.display_name()
        )));
    }

    let name = target.display_name().to_string();
    if let Some(typed) = args.name.as_deref().filter(|typed| *typed != name) {
        if !args.yes && !args.json && !target.is_main && super::can_ask() {
            super::confirm(&format!(
                "'{typed}' matches the worktree '{name}' ({}). Remove it?",
                target.path.display()
            ))?;
            prompted = true;
        }
    }

    // A picker or confirmation prompt can stay open while the config changes,
    // so read the config again just before deleting.
    if prompted {
        check_protected(&crate::config::load(&ctx), &target, args.with_branch)?;
    }

    let quiet = global.quiet || args.json;
    let removed = remove(
        &ctx,
        &target,
        &RemoveOptions {
            force: args.force,
            with_branch: args.with_branch,
            quiet,
        },
    )?;
    if standing_inside {
        crate::cdfile::request(&ctx.main_root)?;
    }
    let deleted = removed.branch.transpose()?;

    if args.json {
        crate::output::print_json(&serde_json::json!({
            "ok": true,
            "action": "remove",
            "name": name,
            "path": target.path,
            "branch_deleted": deleted.is_some(),
            "deleted_commit": deleted.map(|d| d.commit),
        }));
    } else if !quiet {
        match &deleted {
            Some(deleted) => println!("Deleted branch {deleted}"),
            None if args.with_branch => {
                eprintln!("note: no branch was checked out; nothing to delete");
            }
            None => {}
        }
        println!("Removed worktree '{name}' ({})", target.path.display());
        if let Some(branch) = target.branch.filter(|_| deleted.is_none()) {
            eprintln!("The branch is still there; to check it out again: wtm add {branch}");
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveOptions {
    /// Lose uncommitted changes and commits that exist nowhere else.
    pub force: bool,
    /// Also delete the checked-out branch. The caller checks
    /// `prune.protected_branches` first.
    pub with_branch: bool,
    pub quiet: bool,
}

/// What [`remove`] did. The worktree itself is gone.
#[derive(Debug)]
pub struct Removed {
    /// The branch, or why it could not be deleted. `None` when that was not
    /// asked for or no branch was checked out.
    pub branch: Option<Result<DeletedBranch>>,
}

/// Remove a worktree with every safety rule except the shell cwd guard:
/// - the main worktree is never removed;
/// - a dirty worktree is refused unless `force`;
/// - commits that exist nowhere else are refused unless `force`: those of a
///   branch that would be deleted, or of a detached worktree;
/// - a registry entry whose directory is already gone is removed with
///   `--force` (the only way git drops the stale entry; nothing on disk is
///   touched).
///
/// Callers that represent a user's shell (CLI `run`, TUI `d`) must apply
/// the cwd guard themselves. The GUI must not: its process cwd is not
/// the directory the user is standing in.
pub fn remove(
    ctx: &RepoContext,
    target: &LightWorktree,
    options: &RemoveOptions,
) -> Result<Removed> {
    remove_inner(ctx, target, options, false)
}

/// [`remove`] without deleting the branch.
pub fn remove_worktree(
    ctx: &RepoContext,
    target: &WorktreeInfo,
    force: bool,
    quiet: bool,
) -> Result<()> {
    let options = RemoveOptions {
        force,
        quiet,
        ..Default::default()
    };
    remove(ctx, &target.clone().into(), &options).map(|_| ())
}

/// Opt-in fast removal helper for long-lived callers (such as `wtm-gui`).
///
/// Applies the exact same safety rules as [`remove_worktree`], then atomically
/// renames the working tree into a same-device hidden staging directory, drops
/// the Git admin entry synchronously, and unlinks the staged tree on a detached
/// background thread.
pub fn remove_worktree_async_reap(
    ctx: &RepoContext,
    target: &WorktreeInfo,
    force: bool,
    quiet: bool,
) -> Result<()> {
    let options = RemoveOptions {
        force,
        quiet,
        ..Default::default()
    };
    remove_inner(ctx, &target.clone().into(), &options, true).map(|_| ())
}

fn remove_inner(
    ctx: &RepoContext,
    target: &LightWorktree,
    options: &RemoveOptions,
    async_reap: bool,
) -> Result<Removed> {
    if target.is_main {
        return Err(Error::MainWorktree {
            action: "remove".to_string(),
        });
    }

    let branch = target.branch.as_deref().filter(|_| options.with_branch);
    // `target` can come from an old listing: the worktree may have left its
    // branch since, and then its commits are on no branch at all.
    let detached = target.branch.is_none()
        || crate::landing::detached_head(&ctx.git_dir, &target.name).is_some();
    let mut branch_tip = None;
    if branch.is_some() || (detached && !options.force) {
        let mut guard = Guard::open(ctx)?;
        let mut tips = Vec::new();
        match branch.map(|branch| guard.branch_tip(branch)) {
            // A branch without a commit yet has nothing to lose, and no ref
            // to delete.
            Some(Err(Error::Git2(e))) if e.code() == git2::ErrorCode::NotFound => {}
            Some(tip) => {
                branch_tip = Some(tip?);
                tips.extend(branch_tip.map(|tip| (tip, branch)));
            }
            None => {}
        }
        if detached && !options.force {
            tips.push((guard.detached_tip(&target.name)?, None));
        }
        for (tip, branch) in tips.into_iter().filter(|_| !options.force) {
            let commits = guard.commits_lost(tip, branch)?;
            if commits > 0 {
                return Err(Error::OnlyCopy {
                    name: target.display_name().to_string(),
                    commits,
                    tip: guard.describe(tip),
                });
            }
        }
    }

    if target.is_missing && !options.quiet {
        eprintln!(
            "note: directory {} is missing; removing the stale registry entry",
            target.path.display()
        );
    }

    let remove_target = RemoveTarget {
        registry_name: &target.name,
        display_name: target.display_name(),
        path: &target.path,
        is_missing: target.is_missing,
    };
    if async_reap {
        fast_remove::remove_worktree_async_reap(ctx, &remove_target, options.force)?;
    } else {
        fast_remove::remove_worktree_native(ctx, &remove_target, options.force)?;
    }

    Ok(Removed {
        branch: branch.zip(branch_tip).map(|branch| {
            let (mut deleted, mut failed) = delete_branches_at(ctx, &[branch]);
            match failed.pop() {
                Some((name, error)) => Err(Error::Other(format!(
                    "the worktree is gone, but branch '{name}' was not deleted: {error}"
                ))),
                None => Ok(deleted.remove(0)),
            }
        }),
    })
}

/// Delete branches, each only while it is still on the commit that was checked.
/// Returns what was deleted, and why the others were not.
pub(crate) fn delete_branches_at(
    ctx: &RepoContext,
    branches: &[(&str, git2::Oid)],
) -> (Vec<DeletedBranch>, Vec<(String, Error)>) {
    if branches.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let repo = git2::Repository::open_bare(&ctx.git_dir);
    let unchanged = |branch: &str, tip: git2::Oid| -> Result<()> {
        let repo = repo
            .as_ref()
            .map_err(|e| Error::Other(e.message().to_string()))?;
        let found = repo.find_branch(branch, git2::BranchType::Local)?;
        if found.get().peel_to_commit()?.id() == tip {
            return Ok(());
        }
        Err(Error::Other(
            "kept, because it got new commits in the meantime".to_string(),
        ))
    };
    let mut failed = Vec::new();
    let mut going = Vec::new();
    for &(branch, tip) in branches {
        // Two worktrees can be on the same branch.
        if going.iter().any(|&(name, _)| name == branch) {
            continue;
        }
        match unchanged(branch, tip) {
            Ok(()) => going.push((branch, tip)),
            Err(error) => failed.push((branch.to_string(), error)),
        }
    }
    let names: Vec<&str> = going.iter().map(|(branch, _)| *branch).collect();
    for failure in fast_remove::delete_branches_native(&ctx.git_dir, &ctx.main_root, &names) {
        failed.push((failure.branch, failure.error));
    }
    let deleted = going
        .into_iter()
        .filter(|(branch, _)| !failed.iter().any(|(name, _)| name == branch))
        .map(|(branch, tip)| DeletedBranch {
            branch: branch.to_string(),
            commit: tip.to_string(),
        })
        .collect();
    (deleted, failed)
}

/// Is `path` (or a subdirectory of it) the current working directory?
pub(crate) fn contains_cwd(path: &Path) -> bool {
    if crate::platform::is_foreign_path(path) {
        return false;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return false;
    };
    let cwd = crate::repo::canonicalize_lossy(&cwd);
    let target = crate::repo::canonicalize_lossy(path);
    cwd.starts_with(&target)
}

/// Serializes tests that change process cwd so they cannot race
/// `prune::exclude_cwd` (which reads `current_dir`).
#[cfg(test)]
pub(crate) static CWD_LOCK: Mutex<()> = Mutex::new(());

/// Uncommitted changes (including untracked, excluding ignored/submodules)?
/// A rebase, merge or bisect that has not finished counts as well: the files
/// can look clean in between, while git still holds unfinished work.
pub fn is_dirty(path: &Path) -> Result<bool> {
    crate::platform::ensure_local(path)?;
    Ok(is_mid_operation(path) || crate::gitfast::status::is_dirty_fast(path)?)
}

fn is_mid_operation(path: &Path) -> bool {
    const STATE: &[&str] = &[
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
    ];
    crate::repo::parse_gitdir_file(&path.join(".git"), path)
        .is_some_and(|git_dir| STATE.iter().any(|name| git_dir.join(name).exists()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};
    use crate::worktree;

    struct RestoreCwd(std::path::PathBuf);
    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    #[test]
    fn remove_worktree_does_not_refuse_process_cwd() {
        let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let dest = tmp.path().join("wt-feat");
        git(
            &main,
            &["worktree", "add", "-b", "feat", dest.to_str().unwrap()],
        );
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let target = worktree::find(&ctx, "feat").unwrap();

        let _restore = RestoreCwd(std::env::current_dir().unwrap());
        std::env::set_current_dir(&dest).unwrap();
        remove_worktree(&ctx, &target, false, true).expect(
            "GUI callers must be able to remove a worktree that happens to contain the process cwd",
        );
        assert!(!dest.exists());
    }

    /// Windows locks a process's working directory. A removal that is refused
    /// for another reason must leave this process where it was.
    #[cfg(windows)]
    #[test]
    fn refused_removal_keeps_the_process_cwd_on_windows() {
        let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let dest = tmp.path().join("wt-feat");
        git(
            &main,
            &["worktree", "add", "-b", "feat", dest.to_str().unwrap()],
        );
        std::fs::write(dest.join("new.txt"), "uncommitted\n").unwrap();
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let target = worktree::find(&ctx, "feat").unwrap();

        let _restore = RestoreCwd(std::env::current_dir().unwrap());
        std::env::set_current_dir(&dest).unwrap();
        let err = remove_worktree(&ctx, &target, false, true).unwrap_err();
        assert!(matches!(err, Error::Dirty { .. }), "{err}");
        assert!(
            contains_cwd(&dest),
            "a refused removal must not move the cwd"
        );
        assert!(dest.join("new.txt").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn contains_cwd_is_false_for_foreign_paths() {
        let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cwd = crate::platform::canonicalize(&std::env::current_dir().unwrap()).unwrap();
        let cwd_s = cwd.to_string_lossy();
        let foreign_cwd = cwd_s.get(2..).unwrap().replace('\\', "/");
        assert!(!contains_cwd(Path::new("/")));
        assert!(!contains_cwd(Path::new(&foreign_cwd)));
    }

    #[test]
    fn is_dirty_refuses_foreign_paths() {
        let foreign = if cfg!(windows) {
            let tmp = tempfile::TempDir::new().unwrap();
            let repo = tmp.path().join("other");
            init_repo(&repo);
            let canon = crate::platform::canonicalize(&repo).unwrap();
            let s = canon.to_string_lossy();
            s.get(2..).unwrap().replace('\\', "/")
        } else {
            "C:/Users/me/wt-foreign".to_string()
        };
        let err = is_dirty(Path::new(&foreign)).unwrap_err();
        assert!(
            err.to_string()
                .contains(crate::platform::FOREIGN_LOCK_REASON),
            "expected foreign refusal, got: {err}"
        );
    }
}
