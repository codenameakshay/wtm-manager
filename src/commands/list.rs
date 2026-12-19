//! `wtm list` — enumerate worktrees as a table or JSON.

use crate::cli::{GlobalArgs, ListArgs};
use crate::error::Result;
use crate::output;
use crate::worktree::{self, ListOptions};

/// List all worktrees; status computation is skipped with `--no-status`.
pub fn run(args: &ListArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare(global)?;
    let base = worktree::listing_base(&ctx, config.default_base.as_deref())?;
    if global.verbose {
        eprintln!("merged base: {}", base.as_deref().unwrap_or("HEAD"));
    }
    let with_status = !args.no_status;
    let items = worktree::list(&ctx, &ListOptions { with_status, base })?;

    if args.json {
        output::print_json(&items);
    } else {
        let color = output::use_color(global.color);
        output::print_table(&items, color, with_status);
    }
    Ok(())
}
