//! `wtm remove` — remove a worktree, with dirty/main/cwd safety checks.
//!
//! The safety-checked removal itself lives in `remove_worktree`, shared by
//! the CLI command, the TUI `d` action, and the GUI. The "contains cwd"
//! guard is applied by the CLI and TUI only — the GUI process cwd is not
//! the user's shell, so refusing there would block a legitimate Remove.

use std::path::Path;
#[cfg(test)]
use std::sync::Mutex;

use crate::cli::{GlobalArgs, RemoveArgs};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::gitfast::remove::{self as fast_remove, RemoveTarget};
use crate::model::WorktreeInfo;
use crate::repo::RepoContext;

/// Remove a worktree (picked interactively when no name is given).
pub fn run(args: &RemoveArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare_checked(global, Config::require_protected_branches)?;
    let target = super::resolve_target(&ctx, args.name.as_deref(), "remove")?;

    // Validate branch deletion before removing the worktree. A protected
    // branch must leave the entire worktree operation untouched.
    let branch_to_delete = if args.with_branch {
        match target.branch.as_deref() {
            Some(branch) if config.prune.protected_branches.iter().any(|p| p == branch) => {
                return Err(Error::ProtectedBranch(branch.to_string()));
            }
            Some(branch) => Some(branch.to_string()),
            None => None,
        }
    } else {
        None
    };

    if contains_cwd(&target.path) {
        return Err(Error::Other(format!(
            "refusing to remove '{}': it contains the current directory (cd elsewhere first)",
            target.display_name()
        )));
    }

    let name = target.display_name().to_string();
    let path = target.path.clone();
    remove_worktree_inner(
        &ctx,
        &target.name,
        &name,
        &path,
        target.is_main,
        target.is_missing,
        args.force,
        global.quiet || args.json,
        false,
    )?;

    let mut branch_deleted = false;
    match branch_to_delete {
        Some(branch) => {
            fast_remove::delete_branch_native(&ctx.git_dir, &ctx.main_root, &branch)?;
            branch_deleted = true;
            if !global.quiet && !args.json {
                println!("Deleted branch '{branch}'");
            }
        }
        None if args.with_branch && !global.quiet && !args.json => {
            eprintln!("note: no branch was checked out; nothing to delete");
        }
        None => {}
    }

    if args.json {
        crate::output::print_json(&serde_json::json!({
            "ok": true,
            "action": "remove",
            "name": name,
            "path": path,
            "branch_deleted": branch_deleted,
        }));
    } else if !global.quiet {
        println!("Removed worktree '{name}' ({})", path.display());
    }

    Ok(())
}

/// Shared removal core with every safety rule except the shell cwd guard:
/// - the main worktree is never removed;
/// - a dirty worktree is refused unless `force`;
/// - a registry entry whose directory is already gone is removed with
///   `--force` (the only way git drops the stale entry; nothing on disk is
///   touched).
///
/// Callers that represent a user's shell (CLI `run`, TUI `d`) must apply
/// the cwd guard themselves. The GUI must not: its process cwd is not
/// the directory the user is standing in.
pub fn remove_worktree(
    ctx: &RepoContext,
    target: &WorktreeInfo,
    force: bool,
    quiet: bool,
) -> Result<()> {
    remove_worktree_inner(
        ctx,
        &target.name,
        target.display_name(),
        &target.path,
        target.is_main,
        target.is_missing,
        force,
        quiet,
        false,
    )
}

/// Opt-in fast removal helper for long-lived callers (such as `wtm-gui`).
///
/// Applies the exact same safety rules as [`remove_worktree`] (main-worktree
/// refusal, lock refusal even with `force`, single dirty check when `!force`,
/// submodule fallback, and verified admin ownership), then atomically renames
/// the working tree into a same-device hidden staging directory, drops the
/// Git admin entry synchronously, and unlinks the staged tree on a detached
/// background thread.
pub fn remove_worktree_async_reap(
    ctx: &RepoContext,
    target: &WorktreeInfo,
    force: bool,
    quiet: bool,
) -> Result<()> {
    remove_worktree_inner(
        ctx,
        &target.name,
        target.display_name(),
        &target.path,
        target.is_main,
        target.is_missing,
        force,
        quiet,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn remove_worktree_inner(
    ctx: &RepoContext,
    registry_name: &str,
    display_name: &str,
    path: &Path,
    is_main: bool,
    is_missing: bool,
    force: bool,
    quiet: bool,
    async_reap: bool,
) -> Result<()> {
    if is_main {
        return Err(Error::MainWorktree {
            action: "remove".to_string(),
        });
    }

    if is_missing && !quiet {
        eprintln!(
            "note: directory {} is missing; removing the stale registry entry",
            path.display()
        );
    }

    let target = RemoveTarget {
        registry_name,
        display_name,
        path,
        is_missing,
    };

    if async_reap {
        fast_remove::remove_worktree_async_reap(ctx, &target, force)
    } else {
        fast_remove::remove_worktree_native(ctx, &target, force)
    }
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
pub fn is_dirty(path: &Path) -> Result<bool> {
    crate::platform::ensure_local(path)?;
    crate::gitfast::status::is_dirty_fast(path)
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
