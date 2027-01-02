//! Command-line interface definitions (clap v4 derive).
//!
//! This module only *declares* the CLI surface; all behavior lives in
//! [`crate::commands`].

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::output::ColorMode;

/// A fast, ergonomic Git worktree manager.
///
/// With no subcommand: opens the desktop app on a terminal (falling back to
/// the interactive TUI when the app is not installed), and prints help
/// otherwise — agents/pipes/CI must never end up in a full-screen UI or a
/// window.
#[derive(Debug, Parser)]
#[command(name = "wtm", version, about, propagate_version = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub global: GlobalArgs,
}

/// Options accepted by every subcommand.
#[derive(Debug, Clone, Args)]
pub struct GlobalArgs {
    /// Operate on the repository at this path instead of the current directory.
    #[arg(short = 'C', long = "repo", global = true, value_name = "PATH")]
    pub repo: Option<PathBuf>,

    /// When to use colored output.
    #[arg(long, global = true, value_enum, default_value_t = ColorMode::Auto)]
    pub color: ColorMode,

    /// Print extra detail about what is happening.
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Suppress non-essential informational messages.
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,
}

/// All `wtm` subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a new worktree for a branch (creating the branch if needed).
    #[command(visible_aliases = ["new", "create"])]
    Add(AddArgs),

    /// List all worktrees with their status.
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// Remove a worktree (and optionally its branch).
    #[command(visible_alias = "rm")]
    Remove(RemoveArgs),

    /// Print a worktree's path so the shell wrapper can cd into it.
    #[command(visible_aliases = ["cd", "sw"])]
    Switch(SwitchArgs),

    /// Remove stale worktrees: missing directories, and optionally
    /// merged or upstream-gone branches.
    #[command(visible_alias = "clean")]
    Prune(PruneArgs),

    /// Free disk space: delete build caches that Flutter, Dart, Xcode and
    /// JavaScript tools can make again. Never touches files git tracks.
    Sweep(SweepArgs),

    /// Get a Flutter or Dart worktree ready without `pub get`: reuse another
    /// worktree's package config, compiled caches and local files.
    Hydrate(HydrateArgs),

    /// Fetch from the default remote (or `--remote`) so ahead/behind and
    /// upstream-gone status are current. Runs `git fetch --prune`, which
    /// deletes local remote-tracking refs for branches gone on the remote.
    Fetch(FetchArgs),

    /// Open a worktree in your editor (or run an arbitrary command in it).
    Open(OpenArgs),

    /// Print the absolute path of a worktree (scripting-friendly).
    Path(PathArgs),

    /// Open the wtm desktop app (what bare `wtm` does on a terminal).
    #[command(visible_alias = "gui")]
    App,

    /// Launch the full-screen interactive TUI.
    #[command(visible_alias = "ui")]
    Tui,

    /// Set up your shell so `wtm switch` can change folders: `--install` does
    /// it for you, a shell name prints the setup code.
    Init(InitArgs),

    /// Generate shell completions for wtm.
    Completions(CompletionsArgs),

    /// Show how to upgrade wtm for the way it was installed.
    #[command(visible_alias = "update")]
    Upgrade,

    /// Print a short install note for a teammate (and copy it on a terminal).
    Share,

    /// Inspect or scaffold wtm configuration files.
    Config(ConfigArgs),

    /// Manage remote hosts over SSH: list their repositories and worktrees
    /// with disk usage, and remove or prune worktrees.
    Host(HostArgs),
}

/// Arguments for `wtm add`.
#[derive(Debug, Clone, Args)]
pub struct AddArgs {
    /// Branch to check out, unique-create stem, or detach path name.
    /// Required unless `--unique` or `--detach` is set.
    #[arg(
        value_name = "BRANCH",
        required_unless_present_any = ["unique", "detach"]
    )]
    pub branch: Option<String>,

    /// Create a unique branch `STEM/<8 hex>` (default stem: `wtm`) and
    /// retry if that name or destination already exists.
    #[arg(long, conflicts_with = "detach")]
    pub unique: bool,

    /// Create a detached-HEAD worktree (no branch). BRANCH is used only
    /// as the path-template name when given.
    #[arg(long, conflicts_with = "unique")]
    pub detach: bool,

    /// Base ref for a newly created branch (overrides the configured
    /// `default_base`; explicit refs must resolve to commits).
    #[arg(long, value_name = "BASE")]
    pub from: Option<String>,

    /// Destination directory for the worktree (overrides the configured
    /// path template).
    #[arg(long, value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Change into the new worktree after creation (handled by the shell
    /// wrapper installed via `wtm init`).
    #[arg(long)]
    pub cd: bool,

    /// Open the new worktree in your editor after creation.
    #[arg(long)]
    pub open: bool,

    /// Skip the configured post-create setup (copy entries and commands).
    #[arg(long)]
    pub no_setup: bool,

    /// Reuse the main worktree's Dart package config and compiled caches, as
    /// `wtm hydrate` does. `auto_hydrate = true` in the config always does.
    #[arg(long)]
    pub hydrate: bool,

    /// Print one JSON object on stdout (git/setup chatter is silenced).
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `wtm list`.
#[derive(Debug, Clone, Args)]
pub struct ListArgs {
    /// Emit the worktree list as pretty-printed JSON.
    #[arg(long)]
    pub json: bool,

    /// Skip per-worktree status computation (dirty/ahead/behind/merged);
    /// much faster on large repositories.
    #[arg(long, visible_alias = "fast")]
    pub no_status: bool,
}

/// Arguments for `wtm remove`.
#[derive(Debug, Clone, Args)]
pub struct RemoveArgs {
    /// Worktree to remove (branch name, registry name, or unique substring).
    /// Omit to pick interactively.
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

    /// Remove even if that loses uncommitted changes or commits that exist
    /// nowhere else.
    #[arg(long)]
    pub force: bool,

    /// Also delete the worktree's branch after removal (protected branches
    /// are never deleted).
    #[arg(long)]
    pub with_branch: bool,

    /// Don't ask when NAME is not the worktree's full name. Without a
    /// terminal wtm never asks.
    #[arg(short, long)]
    pub yes: bool,

    /// Print one JSON object on stdout.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `wtm switch`.
#[derive(Debug, Clone, Args)]
pub struct SwitchArgs {
    /// Worktree to switch to (branch name, registry name, or unique
    /// substring). Omit to pick interactively.
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

    /// Print only the worktree path on stdout (used by the shell wrapper;
    /// every other message goes to stderr).
    #[arg(long, hide = true)]
    pub print_path: bool,
}

/// Arguments for `wtm prune`.
#[derive(Debug, Clone, Args)]
pub struct PruneArgs {
    /// Also prune worktrees whose branch is merged into the base ref,
    /// including squash and rebase merges. A branch without commits of its
    /// own is new, not merged, and is kept.
    #[arg(long)]
    pub merged: bool,

    /// Also prune worktrees whose branch's upstream no longer exists
    /// (e.g. deleted on the remote after a merged PR).
    #[arg(long)]
    pub gone: bool,

    /// Show what would be pruned without touching anything.
    #[arg(long)]
    pub dry_run: bool,

    /// Prune even if that loses uncommitted changes or commits that exist
    /// nowhere else.
    #[arg(long)]
    pub force: bool,

    /// Don't ask before removing. Without a terminal wtm never asks.
    #[arg(short, long)]
    pub yes: bool,

    /// Also prune linked worktrees whose HEAD is detached.
    #[arg(long)]
    pub detached: bool,

    /// Print one JSON object on stdout.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `wtm sweep`.
#[derive(Debug, Clone, Args)]
pub struct SweepArgs {
    /// Show what would be deleted, and its size, without touching anything.
    #[arg(long)]
    pub dry_run: bool,

    /// Leave worktrees alone that were used more recently than this, such as
    /// `90m`, `24h` or `7d`. `0s` sweeps everything.
    #[arg(long, value_name = "DURATION", default_value = "24h", value_parser = crate::commands::sweep::parse_duration)]
    pub min_age: std::time::Duration,

    /// Sweep the main worktree too.
    #[arg(long)]
    pub include_main: bool,

    /// Sweep worktrees with uncommitted changes. On by default, because sweep
    /// never touches those changes; `--include-dirty=false` leaves them alone.
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_value_t = true,
        default_missing_value = "true",
        action = clap::ArgAction::Set
    )]
    pub include_dirty: bool,

    /// Sweep every repository the wtm app knows, not only this one.
    #[arg(long)]
    pub all: bool,

    /// Also delete `node_modules`, `.turbo` and `.next` next to a tracked
    /// `package.json`. `js = true` under `[sweep]` in the config does the same.
    #[arg(long)]
    pub js: bool,

    /// Also delete Xcode DerivedData of these worktrees when it is older than
    /// `--min-age`, or when its worktree is gone. macOS only.
    #[arg(long)]
    pub derived_data: bool,

    /// Print one JSON object on stdout.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `wtm hydrate`.
#[derive(Debug, Clone, Args)]
pub struct HydrateArgs {
    /// Worktree to get ready, as a path or a name. Default: the one you are in.
    #[arg(value_name = "WORKTREE")]
    pub worktree: Option<String>,

    /// Worktree to copy from, as a path or a name. Default: the main worktree.
    #[arg(long, value_name = "WORKTREE")]
    pub from: Option<String>,

    /// Replace a package config and local files that are already there. Files
    /// git tracks are never replaced.
    #[arg(long)]
    pub force: bool,

    /// Show what would be copied without touching anything.
    #[arg(long)]
    pub dry_run: bool,

    /// Print one JSON object on stdout.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `wtm fetch`.
#[derive(Debug, Clone, Args)]
pub struct FetchArgs {
    /// Remote to fetch. Omit to use `origin`, or the first remote name
    /// alphabetically when `origin` is not configured.
    #[arg(long)]
    pub remote: Option<String>,
}

/// Arguments for `wtm open`.
#[derive(Debug, Clone, Args)]
pub struct OpenArgs {
    /// Worktree to open (branch name, registry name, or unique substring).
    /// Omit to pick interactively.
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

    /// Run this command (via `sh -c`) inside the worktree instead of
    /// launching the editor.
    #[arg(long, value_name = "CMD")]
    pub with: Option<String>,
}

/// Arguments for `wtm path`.
#[derive(Debug, Clone, Args)]
pub struct PathArgs {
    /// Worktree to resolve (branch name, registry name, or unique
    /// substring). Omit to print the current worktree's path.
    #[arg(value_name = "NAME")]
    pub name: Option<String>,
}

/// Arguments for `wtm init`.
#[derive(Debug, Clone, Args)]
pub struct InitArgs {
    /// Shell to set up. With `--install`, the default is your login shell.
    #[arg(value_enum, value_name = "SHELL", required_unless_present = "install")]
    pub shell: Option<InitShell>,

    /// Add the setup line to your shell's startup file (zsh, bash, or fish)
    /// and show the change. Does nothing when it is already there.
    #[arg(long)]
    pub install: bool,
}

/// Shells supported by `wtm init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InitShell {
    /// Z shell.
    Zsh,
    /// GNU Bourne-Again Shell.
    Bash,
    /// Fish shell.
    Fish,
    /// Nushell.
    #[value(alias = "nu")]
    Nushell,
    /// PowerShell 5.1 and later.
    #[cfg(windows)]
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
}

/// Arguments for `wtm completions`.
#[derive(Debug, Clone, Args)]
pub struct CompletionsArgs {
    /// Shell to generate a completion script for.
    #[arg(value_enum, value_name = "SHELL")]
    pub shell: ShellKind,
}

/// Shells supported by `wtm completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShellKind {
    /// Z shell.
    Zsh,
    /// GNU Bourne-Again Shell.
    Bash,
    /// Fish shell.
    Fish,
    /// PowerShell 5.1 and later.
    #[cfg(windows)]
    #[value(name = "powershell", alias = "pwsh")]
    PowerShell,
}

impl ShellKind {
    /// The matching `clap_complete` shell for completion generation.
    pub fn to_clap_shell(self) -> clap_complete::Shell {
        match self {
            ShellKind::Zsh => clap_complete::Shell::Zsh,
            ShellKind::Bash => clap_complete::Shell::Bash,
            ShellKind::Fish => clap_complete::Shell::Fish,
            #[cfg(windows)]
            ShellKind::PowerShell => clap_complete::Shell::PowerShell,
        }
    }
}

/// Arguments for `wtm config`.
#[derive(Debug, Clone, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

/// Subcommands of `wtm config`.
#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCommand {
    /// Print the configuration file paths wtm reads, with existence markers.
    Path,
    /// Write a commented sample `.worktree.toml` at the repository root.
    Init,
}

/// Arguments for `wtm host`.
#[derive(Debug, Clone, Args)]
pub struct HostArgs {
    #[command(subcommand)]
    pub command: HostCommand,
}

/// Subcommands of `wtm host`.
#[derive(Debug, Clone, Subcommand)]
pub enum HostCommand {
    /// Save a remote host to manage over ssh.
    Add {
        /// Unique label, used by `wtm host <name>` and shown in the app.
        name: String,
        /// What ssh connects to: an ssh alias, user@host, or
        /// ssh://user@host:port.
        destination: String,
        /// Directory to search for repositories (repeatable; default: the
        /// remote home directory).
        #[arg(long = "root", value_name = "PATH")]
        roots: Vec<String>,
    },

    /// List saved hosts.
    #[command(visible_alias = "ls")]
    List {
        /// Emit the host list as pretty-printed JSON.
        #[arg(long)]
        json: bool,
    },

    /// Forget a saved host. Nothing on the host itself is touched.
    Forget {
        /// Host to forget.
        name: String,
    },

    /// Scan a host for repositories and worktrees, with disk usage.
    Scan {
        /// Host to scan.
        name: String,
        /// Emit the scan as pretty-printed JSON.
        #[arg(long)]
        json: bool,
        /// Skip disk-usage computation (faster).
        #[arg(long)]
        no_size: bool,
    },

    /// Remove a worktree on a host (and optionally its branch).
    #[command(visible_alias = "remove")]
    Rm {
        /// Host to remove from.
        name: String,
        /// Worktree path on the host.
        #[arg(value_name = "WORKTREE_PATH")]
        path: PathBuf,
        /// Remove even if the worktree has uncommitted changes.
        #[arg(long)]
        force: bool,
        /// Also delete the worktree's branch after removal.
        #[arg(long)]
        with_branch: bool,
        /// Print one JSON object on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Remove stale worktrees on a host: missing directories, and
    /// optionally merged or upstream-gone branches.
    Prune {
        /// Host to prune.
        name: String,
        /// Also prune worktrees whose branch is merged into the base ref.
        #[arg(long)]
        merged: bool,
        /// Also prune worktrees whose branch's upstream no longer exists.
        #[arg(long)]
        gone: bool,
        /// Also prune linked worktrees whose HEAD is detached.
        #[arg(long)]
        detached: bool,
        /// Only prune this repository (its main worktree path on the host).
        #[arg(long = "in", value_name = "REMOTE_PATH")]
        in_repo: Option<PathBuf>,
        /// Show what would be pruned without touching anything.
        #[arg(long)]
        dry_run: bool,
        /// Prune even worktrees with uncommitted changes.
        #[arg(long)]
        force: bool,
        /// Print one JSON object on stdout.
        #[arg(long)]
        json: bool,
    },
}
