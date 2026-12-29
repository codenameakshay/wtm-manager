//! `wtm list` — enumerate worktrees as a table or JSON.

use std::io::IsTerminal;

use crate::cli::{GlobalArgs, ListArgs};
use crate::error::Result;
use crate::output;
use crate::worktree::{self, ListOptions};

/// List all worktrees; status computation is skipped with `--no-status`.
pub fn run(args: &ListArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare(global)?;
    let with_status = !args.no_status;
    let base = if with_status || global.verbose {
        let base = worktree::listing_base(&ctx, config.default_base.as_deref())?;
        if global.verbose {
            eprintln!("merged base: {}", base.as_deref().unwrap_or("HEAD"));
        }
        base
    } else {
        None
    };
    let mut items = worktree::list(&ctx, &ListOptions { with_status, base })?;

    if args.json {
        output::print_json(&items);
        return Ok(());
    }
    let color = output::use_color(global.color);
    if std::io::stdout().is_terminal() {
        worktree::sort_by_recent(&mut items);
        let current = std::env::current_dir()
            .ok()
            .and_then(|cwd| worktree::containing_light(&ctx, &cwd).ok().flatten());
        let current = current.as_ref().map(|worktree| worktree.path.as_path());
        output::print_terminal_table(&items, current, color, with_status);
    } else {
        output::print_table(&items, color, with_status);
    }
    Ok(())
}
