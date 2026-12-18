//! `wtm path` — print a worktree's absolute path (scripting-friendly:
//! never interactive).

use crate::cli::{GlobalArgs, PathArgs};
use crate::error::Result;
use crate::repo;
use crate::worktree;

/// Print the path of the named worktree, or the nearest Git worktree root
/// containing the current directory when no name is given (falling back to
/// the explicit repository's main worktree when the cwd is outside it).
/// Deliberately never a picker.
pub fn run(args: &PathArgs, global: &GlobalArgs) -> Result<()> {
    // No config needed here; keep startup lazy.
    let path = match (args.name.as_deref(), global.repo.as_deref()) {
        (None, None) => {
            let (ctx, current_root) = repo::discover_with_current_root(None)?;
            match current_root {
                Some(root) => root,
                None => {
                    let cwd = std::env::current_dir()?;
                    match worktree::containing_light(&ctx, &cwd)? {
                        Some(wt) => wt.path,
                        None => ctx.main_root,
                    }
                }
            }
        }
        (Some(name), repo_override) => {
            let ctx = repo::discover(repo_override)?;
            worktree::find_light(&ctx, name)?.path
        }
        (None, Some(repo_override)) => {
            let ctx = repo::discover(Some(repo_override))?;
            let cwd = std::env::current_dir()?;
            match worktree::containing_light(&ctx, &cwd)? {
                Some(wt) => wt.path,
                None => ctx.main_root,
            }
        }
    };
    println!("{}", path.display());
    Ok(())
}
