# wtm — internal design contract

This file is the authoritative interface contract between modules while the
project is being built. Public interfaces and behavioral invariants documented
here must stay aligned with the implementation; update this contract whenever
they change.

Conventions:
- Library code returns `crate::error::Result<T>` (`crate::error::Error`).
  `main.rs` formats an error as `error: {err}` (via `owo_colors`, not `anyhow`
  — the crate has no `anyhow` dependency).
- No panics on user error. `unwrap()` only where infallibility is locally provable.
- All reads and safe worktree creation/removal/prune/branch-delete paths run
  natively in-process (`src/gitfast/`) with automatic `git2`/`gitcmd` fallback;
  process spawn of `git` ONLY in `src/gitcmd.rs`.
- Edition 2021, MSRV 1.88, `cargo fmt` default style, `clippy -D warnings`,
  rustdoc warnings, the performance gate, and dependency audit must pass.

## src/repo.rs — repository discovery

```rust
use std::path::{Path, PathBuf};
use crate::error::Result;

/// Resolved repository context. Holds paths only (git2::Repository is not
/// Sync; callers open repositories on demand, per thread).
#[derive(Debug, Clone)]
pub struct RepoContext {
    /// Absolute path to the MAIN working tree root (not a linked worktree).
    pub main_root: PathBuf,
    /// Absolute path to the main repository's .git directory (common dir).
    pub git_dir: PathBuf,
    /// Directory name of the main working tree (used as {repo} in templates).
    pub repo_name: String,
}

impl RepoContext {
    /// Open a git2 Repository for the main working tree.
    pub fn open_main(&self) -> Result<git2::Repository>;
}

/// Discover the repository from `start` (or the current directory), resolving
/// to the MAIN working tree even when invoked from inside a linked worktree or
/// any subdirectory. Errors: RepoNotFound, BareRepo.
pub fn discover(start: Option<&Path>) -> Result<RepoContext>;
```

Implementation notes: `git2::Repository::discover`; if `repo.is_worktree()`,
the main `.git` dir is `repo.commondir()` and `main_root` is its parent.
Otherwise `main_root = repo.workdir()` (error `BareRepo` if `None`).
Canonicalize paths (macOS `/private/tmp` vs `/tmp` must compare equal) via
`pub fn canonicalize_lossy(path: &Path) -> PathBuf`, which falls back to the
original path when canonicalization fails; every "canonicalize or fall back"
site in the crate shares it.

## src/worktree.rs — registry enumeration + status (perf-critical)

```rust
use crate::error::Result;
use crate::model::{WorktreeInfo, WorktreeStatus};
use crate::repo::RepoContext;

/// Options for listing.
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// Compute per-worktree status (dirty/ahead/behind/gone/merged) in
    /// parallel with rayon. When false, `WorktreeInfo.status` is None.
    pub with_status: bool,
    /// Base ref for merged detection, e.g. "origin/main" (config
    /// default_base). Resolved and peeled to a commit in the main repo. None
    /// uses the main worktree HEAD; an invalid explicit value is an error.
    pub base: Option<String>,
}

/// Enumerate ALL worktrees from git's own registry: the main worktree first,
/// then every linked worktree (wherever it lives on disk), including entries
/// created by raw `git worktree add`. Registry entries whose directory has
/// been moved/deleted are returned with `is_missing = true` (never an error).
/// Status computation uses rayon par_iter, opening a git2 Repository per
/// worktree; missing worktrees get `status: None`.
pub fn list(ctx: &RepoContext, opts: &ListOptions) -> Result<Vec<WorktreeInfo>>;

/// Resolve `<name>` to a worktree: exact match on registry name, then branch
/// name, then unique substring of the display name (branch, or registry
/// name when detached). Hidden registry ids are not substring-matched.
/// Unknown names are WorktreeNotFound; ambiguous substring matches are
/// WorktreeAmbiguous. Never computes status.
pub fn find(ctx: &RepoContext, name: &str) -> Result<WorktreeInfo>;

/// Worktree containing `path` (used to detect "you are removing the worktree
/// you are standing in"). None if path is in no known worktree.
pub fn containing(ctx: &RepoContext, path: &std::path::Path) -> Result<Option<WorktreeInfo>>;
```

`pub fn dirty_status_options() -> git2::StatusOptions` builds the shared
`include_untracked(true)`/`include_ignored(false)`/`exclude_submodules(true)`
triple; every dirty check in the crate (and `commands::remove::is_dirty`)
uses it so "dirty" means the same thing everywhere. `pub fn upstream_gone(repo,
branch) -> bool` holds the upstream-gone rule below, shared with the GUI's
branch listing.

Status semantics (document + unit-test these in-module):
- dirty: `repo.statuses` with `include_untracked(true)`, ignored excluded,
  `exclude_submodules(true)` → any entry ⇒ dirty.
- ahead/behind: local branch upstream via `branch.upstream()`; when present,
  `repo.graph_ahead_behind`. No upstream ⇒ both None.
- upstream_gone: branch HAS upstream config (`branch.<name>.merge` set, check
  via config or `upstream()` returning NotFound while config exists) but the
  remote-tracking ref is gone ⇒ true.
- merged: branch tip is ancestor of (or equal to) resolved base tip, computed
  in the MAIN repo via `graph_descendant_of(base, tip)` or `merge_base == tip`.
  The main worktree and the base's own linked worktree are NOT flagged merged.
- A status scan/open failure makes the entire status unavailable (`None`); it
  must never be rendered or acted on as a known-clean result.
- Main worktree info: `name: "main"` (literal), `is_main: true`.
- HEAD sha: short (7+) via `object.short_id()`.
- For missing dirs: read `git_dir/worktrees/<name>/HEAD` textually to recover
  the branch name ("ref: refs/heads/x") so `list` can still label it.

## src/gitcmd.rs — mutations (the ONLY place `git` is spawned)

```rust
use std::path::Path;
use crate::error::Result;

/// Run `git <args>` with cwd = `cwd`, capturing output. Non-zero exit ⇒
/// Error::GitCommand with captured stderr.
pub fn run(cwd: &Path, args: &[&str]) -> Result<()>;

/// Run `git <args>`, returning the captured output regardless of exit
/// status. Errors only if the process cannot be spawned. Used by
/// `commands::fetch::fetch`, which serves the CLI, TUI, and GUI, so none of
/// them spawn `git fetch` directly.
pub fn run_capture(cwd: &Path, args: &[&str]) -> Result<std::process::Output>;

/// Add an existing branch. Quiet captures Git output; otherwise it streams.
pub fn worktree_add(main_root: &Path, path: &Path, branch: &str, quiet: bool) -> Result<()>;
/// Create and add a branch. Quiet captures Git output; otherwise it streams.
pub fn worktree_add_new_branch(main_root: &Path, path: &Path, branch: &str, base: &str, quiet: bool) -> Result<()>;
/// Detached HEAD, no branch. Quiet captures Git output; otherwise it streams.
pub fn worktree_add_detach(main_root: &Path, path: &Path, base: &str, quiet: bool) -> Result<()>;
/// `git worktree remove [--force] <path>`.
pub fn worktree_remove(main_root: &Path, path: &Path, force: bool) -> Result<()>;
/// `git worktree prune`.
pub fn worktree_prune(main_root: &Path) -> Result<()>;
/// `git branch -D <names...>` (only ever called after explicit user opt-in).
/// One spawn for any number of branches. git reports each failure and keeps
/// going, so a non-zero exit means at least one was not deleted. Prune
/// attributes failures by falling back to one call per name.
pub fn branch_delete(main_root: &Path, names: &[&str]) -> Result<()>;
```

## src/registry.rs — known-repository registry (GUI sidebar)

`pub struct Registry { .. }` holds `Vec<RepoEntry>` (path/name/last_opened),
loaded from and saved to `$WTM_CONFIG_DIR/repos.json` (atomic temp-file +
rename). `pub fn load() -> Registry` degrades to an empty registry on any
read/parse failure — a broken cache must never stop the app starting.
`pub fn remember(path: &Path, name: &str) -> Result<()>` records a repo and
persists immediately; `Registry::forget` drops an entry in memory only.
`Registry::forget_missing` drops every entry whose path is no longer a
directory (also in memory only) and returns how many were removed. The CLI
never touches this file; it always discovers a repo from the cwd.

## src/cdfile.rs — `--cd` / shell wrapper handoff

`pub fn request(path: &Path) -> Result<bool>` writes `path` to the file named
by `$WTM_CD_FILE` (set by the `wtm init` shell wrapper) so the parent shell
can `cd` into it; returns `false` when the env var is unset, so callers fall
back to printing the path. Refuses to write to anything but a private,
regular, non-symlink file inside the system temp directory with a `wtm-cd.`
prefix.

## src/model.rs — `WorktreeInfo` / `WorktreeStatus`

Plain, serde-`Serialize` data: `WorktreeInfo` is everything `wtm list --json`
emits for one worktree (name/path/branch/head/flags plus an optional
`status`); `lock_reason` is `null` when unlocked and a string (possibly
empty) when `is_locked` is true; `head_time` is unix seconds of the HEAD
commit (or `null` when the oid does not peel) and is filled during the cheap
listing pass, so `--fast` still emits it. `WorktreeStatus` is the expensive per-worktree fields
(dirty/dirty_count/ahead/behind/upstream_gone/merged) computed by
`worktree::list` when status is requested. Field names are the stable JSON
contract — do not rename without a version bump plan.

## src/clipboard.rs — system clipboard

`pub fn copy(text: &str) -> Result<&'static str>` copies to the system
clipboard via the first available platform tool (`pbcopy` on macOS;
`wl-copy`/`xclip -selection clipboard`/`xsel -ib` elsewhere), returning that
tool's name, or `Error::Other` naming every tool tried. Shared by the TUI
(which falls back to an OSC 52 terminal escape sequence on failure) and the
GUI (which has no terminal to fall back into).

## src/config.rs — layered configuration

```rust
use std::path::{Path, PathBuf};
use crate::error::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]  // on the *file* struct; merged Config is plain
pub struct ConfigFile { /* every field Option<...>, including nested */ }

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub path_template: String,        // default "../{repo}-worktrees/{branch}"
    pub default_base: Option<String>, // default None. CLI/TUI/GUI listing and add/prune then try origin/HEAD, origin/main, origin/master before HEAD. Library `list(..., base: None)` still means HEAD.
    pub editor: Option<String>,       // resolution order at use site: config > $VISUAL > $EDITOR
    pub setup: SetupConfig,
    pub prune: PruneConfig,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetupConfig {
    pub commands: Vec<String>,
    pub copy: Vec<CopyEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct CopyEntry {
    pub path: String,
    #[serde(default)]
    pub mode: CopyMode, // Copy | Symlink; serde rename_all lowercase; default Copy
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CopyMode { #[default] Copy, Symlink }

#[derive(Debug, Clone, PartialEq)]
pub struct PruneConfig {
    pub protected_branches: Vec<String>, // default ["main","master","develop"]
}

impl Default for Config { /* built-in defaults above */ }

/// Layered load; later overrides earlier, field-by-field (a file that sets
/// only `editor` must not clobber an earlier file's `path_template`):
/// defaults < global (~/.config/wtm/config.toml via `directories`
/// ProjectDirs "wtm" — but PREFER the plain `~/.config/wtm/config.toml` path
/// on macOS too, matching the README; use env override WTM_CONFIG_DIR for
/// tests) < `<repo>/.worktree.toml` < `<repo>/.worktree.local.toml`.
/// `setup.copy` and `prune.protected_branches` replace earlier values.
/// Executable `editor` and `setup.commands` are rejected in shared
/// `.worktree.toml`; they are accepted only from global or local trusted
/// config. Unparseable or untrusted executable config ⇒ Error::Config with
/// the file path.
pub fn load(repo_root: &Path) -> Result<Config>;

/// Path of the global config file (honoring $WTM_CONFIG_DIR override).
pub fn global_config_path() -> Option<PathBuf>;

/// Write a fully commented sample `.worktree.toml` at repo root. Errors if it
/// already exists. Returns the path written.
pub fn scaffold_repo_config(repo_root: &Path) -> Result<PathBuf>;
```

On macOS use `~/.config/wtm/config.toml` (XDG-style), NOT Library/Application
Support — dev CLIs conventionally use ~/.config. Implement as:
`$WTM_CONFIG_DIR` > `$XDG_CONFIG_HOME/wtm` > `~/.config/wtm` (via
`directories::BaseDirs::home_dir()`).

## src/template.rs — path template rendering (NEW worktrees only)

```rust
use std::path::{Path, PathBuf};
use crate::error::Result;

pub struct TemplateContext<'a> {
    pub repo_name: &'a str,   // {repo}
    pub branch: &'a str,      // {branch} raw, may contain '/'
    pub main_root: &'a Path,  // {repo_dir}; also the base for relative results
}

/// Render placeholders {repo} {branch} {slug} {home} {repo_dir}. Unknown
/// {placeholder} ⇒ Error::Template. Relative results are joined to
/// `main_root` and lexically normalized (no filesystem access, handles ".."
/// and "."). Absolute results are normalized too.
pub fn render(template: &str, ctx: &TemplateContext) -> Result<PathBuf>;

// `{slug}` (private `slugify`): '/' and any char outside [A-Za-z0-9._-]
// become '-', runs collapse, leading/trailing '-' trimmed, never empty
// (fallback "branch"). Case preserved.

/// Lexical normalization helper (pub for reuse/tests).
pub fn normalize(path: &Path) -> PathBuf;
```

## src/setup.rs — post-create automation

```rust
use std::path::Path;
use crate::config::Config;
use crate::error::Result;

/// Run post-create automation in this order:
/// 1. Validate each setup.copy path as non-empty, relative, and free of `..`,
///    root, or prefix components. Canonical sources must remain inside the
///    main worktree. Reject source symlinks, recursive symlinks, and symlinked
///    destination parents. Never overwrite an existing destination. Copy
///    regular files/directories or create an absolute symlink to a contained
///    regular source file.
/// 2. Run each setup.commands entry via `sh -c`, cwd = worktree, streaming
///    stdout/stderr to the user (inherit). First failing command ⇒
///    Error::Setup naming the command (the worktree stays).
pub fn run(config: &Config, main_root: &Path, worktree: &Path, quiet: bool) -> Result<()>;
```

`run_streaming(config, main_root, worktree, sink: &mut dyn FnMut(SetupEvent)) ->
Result<()>` runs the same steps in the same order with the same error
semantics as `run`, but for callers with no stdio to inherit into (the GUI):
copy entries and each command's combined stdout/stderr are captured and
reported through `sink` as `SetupEvent::{CopyStarted, CopyFinished,
CommandStarted, CommandOutput, CommandFinished}` instead of being printed or
inherited.

Regular-file copies in `setup.copy` attempt zero-copy filesystem cloning first
(`fclonefileat` on macOS APFS, `ioctl(FICLONE)` on Linux reflink filesystems)
after `O_NOFOLLOW` + regular-file verification, falling back cleanly to
`io::copy` and `fchmod` on unsupported or cross-device filesystems.

## src/output.rs — rendering

```rust
use crate::model::WorktreeInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorMode { Auto, Always, Never }

/// True when color should be used on stdout: mode Always ⇒ true; Never ⇒
/// false; Auto ⇒ stdout is a TTY AND env NO_COLOR is unset/empty.
pub fn use_color(mode: ColorMode) -> bool;

/// Shared Always/Never/Auto + NO_COLOR decision for any stream, given
/// whether that stream is a TTY. `use_color` and `main.rs`'s stderr color
/// check both call this.
pub fn color_enabled(mode: ColorMode, is_tty: bool) -> bool;

/// Replace a leading `$HOME` prefix with `~` (used by `render_table` and the
/// GUI's path display).
pub fn abbreviate_path(path: &std::path::Path, home: Option<&std::path::Path>) -> String;

/// Human table for `wtm list`. Columns: NAME (branch or registry name),
/// PATH (with ~ abbreviation), HEAD, AHEAD/BEHIND ("↑2 ↓1", "-" when no
/// upstream, "gone" when upstream_gone), STATUS badges
/// (dirty/merged/missing/locked/prunable, colored when enabled). When status
/// was skipped, omit the status-derived columns. For pipes and files, where
/// the layout must stay stable: `*` marks main.
pub fn render_table(items: &[WorktreeInfo], color: bool, with_status: bool) -> String;

/// The same table for a terminal `width` columns wide: `*` marks `current`,
/// `[main]` labels main, and each worktree stays on one line (the path is cut
/// at the front, then the name at the end). `wtm list` sorts these rows with
/// `worktree::sort_by_recent`.
pub fn render_terminal_table(items: &[WorktreeInfo], current: Option<&Path>, width: usize, color: bool, with_status: bool) -> String;

/// `--json`: serde_json pretty array of WorktreeInfo, stable field names as
/// declared in model.rs.
pub fn render_json(items: &[WorktreeInfo]) -> String;
```

## src/cli.rs — clap derive definitions

```rust
#[derive(clap::Parser)]
#[command(name = "wtm", version, about, propagate_version = true)]
pub struct Cli {
    // `None` ⇒ bare `wtm`: open the desktop app on a terminal (falling back
    // to the TUI when the app is not installed), print help otherwise.
    #[command(subcommand)] pub command: Option<Command>,
    #[command(flatten)] pub global: GlobalArgs,
}

#[derive(clap::Args, Debug, Clone)]
pub struct GlobalArgs {
    /// Operate on the repository at this path instead of the cwd.
    #[arg(short = 'C', long = "repo", global = true, value_name = "PATH")]
    pub repo: Option<std::path::PathBuf>,
    #[arg(long, global = true, value_enum, default_value_t = ColorMode::Auto)]
    pub color: ColorMode,
    #[arg(short, long, global = true)] pub verbose: bool,
    #[arg(short, long, global = true, conflicts_with = "verbose")] pub quiet: bool,
}

pub enum Command {
    Add(AddArgs),        // aliases: new, create
    List(ListArgs),      // alias: ls; --json; --no-status alias --fast
    Remove(RemoveArgs),  // alias: rm; --force, --with-branch
    Switch(SwitchArgs),  // aliases: cd, sw; hidden --print-path
    Prune(PruneArgs),    // alias: clean; --merged --gone --detached --dry-run --force --json
    Fetch(FetchArgs),    // --remote
    Open(OpenArgs),      // --with <cmd>
    Path(PathArgs),
    App,                 // alias: gui; open the desktop app
    Tui,                 // alias: ui; the full-screen interactive TUI
    Init(InitArgs),      // --install [shell]; shell: zsh|bash|fish|nushell (nu); powershell on Windows
    Completions(CompletionsArgs),  // zsh|bash|fish (powershell on Windows)
    Config(ConfigArgs),  // subcommands: path, init
}
```
AddArgs: `branch: Option<String>` (required unless `--unique` or `--detach`),
`--unique` (stem defaults to `wtm`; creates `stem/<8 hex>` and retries on
collision), `--detach` (no branch; `git worktree add --detach`), `--from
<base>`, `--path <path>`, `--cd`, `--open`, `--no-setup`. `--unique` and
`--detach` conflict. `--json` on `list`, `add`, `remove`, and `prune`
(pretty object/array on stdout; failures still print `error:` on stderr
with no JSON envelope). path/switch emit plain text. Every command and
flag gets real help text (doc comments).

## src/commands/ — one module per command

`pub mod add; pub mod completions; pub mod config_cmd; pub mod fetch;
pub mod init; pub mod list; pub mod open; pub mod path; pub mod prune;
pub mod remove; pub mod switch;` — each exposes
`pub fn run(args: &XArgs, global: &GlobalArgs) -> crate::error::Result<()>`
(signature may take resolved `RepoContext`/`Config` instead — keep it
consistent across all commands: resolve ctx+config in a shared
`commands::prepare(global)` helper).

Key behaviors:
- add: `--unique` generates `stem/<8 hex>` (stem defaults to `wtm`) and
  retries on `BranchInUse` / destination collision — never auto-suffix
  without the flag. Checks `local_branch_exists` via `gitfast::refs::RefTable`,
  branch-in-use via `.git/HEAD` + `.git/worktrees/*/HEAD`, and resolves the
  base once (`--from` > `config.default_base` > `origin/HEAD` / `origin/main` /
  `origin/master` > `HEAD`; any explicitly selected base must resolve and peel
  to a commit). Destination = `--path` > `template::render`; refuse if
  destination exists (`DestinationExists`). Creation first attempts the native
  in-process fast path (`src/gitfast/create.rs`), which checks a strict safety
  gate (no executable `post-checkout`/`reference-transaction` hooks, no
  sparse-checkout, `worktreeConfig`, `reftable`, `sha256`,
  `worktree.useRelativePaths`, `core.symlinks = false`, `core.autocrlf`/
  `core.eol`, checkout-transforming `.gitattributes` — including `filter=...`
  so inert global `[filter "lfs"]` configs never disable the fast path — or
  `.gitmodules`/gitlinks), creates the branch/admin files, materializes `pure_tracked`
  subtrees via macOS APFS directory `clonefile(2)` (strictly excluding
  untracked/ignored/dirty files) and remaining blobs directly from the ODB,
  writes a stat-clean binary v2 index with `TREE` cache-tree + SHA-1 checksum,
  and rolls back atomically on error. Any safety-gate miss falls back cleanly
  to `gitcmd::worktree_add` / `worktree_add_new_branch` /
  `worktree_add_detach`. Then setup (unless `--no-setup`); on `Error::Setup`
  print it but exit non-zero. `--open`: preflight and launch the editor on the
  new path. Print success only outside quiet mode. `--cd` writes the target
  only after setup and all other requested post-create actions succeed.
  `--json` prints `{ok,action,name,branch,path,detached}` directly from the
  creation outcome (skipping post-add registry lookups) and silences git/setup
  chatter so stdout stays parseable.
- list: with_status = !no_status; merged base = `listing_base` (configured
  `default_base`, else origin/HEAD, origin/main, origin/master, else HEAD).
  `--json` ⇒ render_json to stdout. `-v` prints the resolved merged base.
- remove: name optional ⇒ interactive picker (TTY-gated, see picker rules).
  Refuse main worktree (MainWorktree). CLI `run` and the TUI refuse when
  the target contains cwd; `remove_worktree` itself does not (the GUI
  process cwd is meaningless). Safety: if dirty and !force ⇒ Error::Dirty.
  Missing dir ⇒ remove registry
  entry via `git worktree remove --force` (it's the only way) but only ever
  after informing the user via stderr note; still safe. --with-branch ⇒
  branch_delete after successful removal, but refuse for protected branches.
  `--json` prints `{ok,action,name,path,branch_deleted}`.
- switch: resolve worktree; if the name matches an existing local branch
  without a worktree, fail with Error::BranchWithoutWorktree, which names the
  `wtm add` command.
  With --print-path (hidden flag) print ONLY the
  path to stdout (ALL other UI, including the picker, must go to stderr);
  without it print the path plus a hint (stderr) about `wtm init`.
- prune: candidates = missing/prunable entries (always) + merged (only with
  --merged) + upstream_gone (only with --gone) + detached HEAD (only with
  --detached; no branch delete; locked detached trees are skipped). Skip main worktree and any
  candidate whose branch ∈ protected_branches. `prune::exclude_cwd` then
  drops any candidate whose path contains the process cwd, applied by each
  caller (CLI `run`, TUI) right after selecting candidates — a worktree
  containing cwd never appears in a `--dry-run` list or a confirm overlay,
  and a stderr warning names it. `execute`/`remove_one` no longer do this
  check (the GUI's process cwd is meaningless, so it must not silently skip
  a legitimate prune there); `execute`'s `skipped` means dirty only.
  --dry-run prints the plan and exits 0. Respect dirty-safety like remove
  unless --force. Always finish with `git worktree prune`. Process
  candidates independently, continue after removal or branch-deletion
  failures, and report failures together after the registry refresh. Branch
  deletion: merged/gone candidates get their branch deleted (that is the
  point of pruning); protected branches never; missing-dir entries never (we
  only clean the registry). `--json` prints
  `{ok,action,removed,skipped,failures,candidates}`; dry-run sets
  `removed: 0` and fills `candidates`.
- fetch: remote = `--remote` > configured `origin` > first remote name
  alphabetically. No remotes configured ⇒ `Error::Other` ("no configured
  remotes"). Runs `git fetch --prune` (stale remote-tracking refs would keep
  upstream-gone status false). Prints one stdout summary line — "fetched
  `<remote>` (`<N>` refs)" or "(no refs updated)" — suppressed by
  `--quiet`.
- open: resolve worktree (picker if omitted); `--with <cmd>` ⇒ run via
  `sh -c` with cwd = worktree, wait, propagate failure; else editor =
  config.editor > $VISUAL > $EDITOR (error Config if none set). Preflight the
  executable before reporting success, then spawn detached with the path as
  an argument.
- path: resolve worktree, print path. Never a picker (scripting-friendly):
  if name is omitted, discover the nearest Git worktree directly without
  paying for a full registry listing. An explicit `-C` instead scopes
  containment to that repository's registry.
- init: print the shell wrapper to stdout for zsh, bash, fish, or nushell
  (alias `nu`), and powershell on Windows. Includes completions for zsh, bash,
  and fish; nushell provides folder switching only. With `--install [SHELL]`
  (defaulting to `$SHELL`), append the startup line for zsh
  (`$ZDOTDIR/.zshrc` or `~/.zshrc`), bash (`~/.bashrc`, or on macOS the first
  existing `~/.bash_profile`, `~/.bash_login`, or `~/.profile`, or a new
  `~/.bash_profile`, unless it already loads `.bashrc`), or fish
  (`$XDG_CONFIG_HOME/fish/config.fish` or `~/.config/fish/config.fish`). Skip
  if the file already has a `wtm init` line, never edit existing lines, and
  print the file and exact lines added. For nushell and powershell, print the
  manual steps instead.
- completions: clap_complete::generate to stdout (zsh, bash, fish, and
  powershell on Windows).
- config path: print global path and (if in a repo) repo-level paths with
  existence markers. config init: scaffold_repo_config.

### Interactive picker rules (single helper, e.g. commands::pick)
- Allowed ONLY when stdin AND stderr are TTYs (`IsTerminal`); otherwise
  Error::NotATty. stdout deliberately NOT required to be a TTY (the shell
  wrapper captures stdout).
- inquire renders on stdout by default. To keep captured stdout clean, wrap
  the prompt in an fd-swap guard: `libc::dup(1)` to save stdout, `dup2(2, 1)`
  before prompting, restore + close after (RAII guard so errors restore too).
  Verify empirically in an integration test that `--print-path` stdout
  contains only the path.
- Use inquire::Select with the worktree display names, fuzzy filter enabled.

### Shell wrapper (`wtm init <shell>` output)

The zsh and bash version. The fish and Nushell versions do the same. Every
wrapper variable starts with `_wtm_`: a plain name such as `status` is read-only
in zsh and special in fish.

```sh
wtm() {
  local _wtm_cd_file; _wtm_cd_file="$(mktemp -t wtm-cd.XXXXXX)" || return
  WTM_CD_FILE="$_wtm_cd_file" command wtm "$@"; local _wtm_rc=$?
  if [ "$_wtm_rc" -eq 0 ] && [ -s "$_wtm_cd_file" ]; then
    local _wtm_target; _wtm_target="$(cat "$_wtm_cd_file")"; _wtm_target="${_wtm_target%.}"
    builtin cd -- "$_wtm_target" || _wtm_rc=$?
  fi
  command rm -f "$_wtm_cd_file"; return "$_wtm_rc"
}
```
The binary only accepts a private, regular, non-symlink file inside the
system temp directory with the `wtm-cd.` prefix. The trailing sentinel keeps
paths with newlines and non-UTF-8 bytes intact on Unix.
zsh completions: `eval "$(command wtm completions zsh)"` needs compdef; emit
the standard pattern (autoload -Uz compinit guard comment + source the
completion script via a temp file or `eval`). bash: `eval "$(command wtm
completions bash)"`. fish loads its wrapper and completions with
`command wtm init fish | source`. nushell provides folder switching only;
users save `wtm init nushell` to `wtm.nu` in the first
`$nu.user-autoload-dirs` entry.

## src/main.rs — thin entrypoint

Parse Cli, dispatch to `commands::dispatch(&cli)`, map Err to a stderr message
(`error: {err}`, styled red via `owo_colors` when `output::color_enabled`
allows it) and exit code 1 (clap handles usage errors with exit 2 itself).
Interactive picker cancellation is a silent success. No other logic.

## Performance rules
- Never spawn `git` on a read path; standard worktree creation also runs
  in-process via `src/gitfast/create.rs` (with APFS subtree CoW on macOS) and
  falls back to `src/gitcmd.rs` only when hooks, filters, attributes,
  submodules, or uncommon extensions require the `git` CLI.
- `list --no-status` reads registry metadata, refs, and commit metadata directly
  with OID memoization and no per-worktree repository opens.
- Graph/upstream/merged status is computed once from shared config, ref table,
  and commit-graph; per-worktree dirty checks run in parallel via rayon using
  the native binary-index + `getattrlistbulk`/`fstatat` engine (with sound
  `git2` fallback).
- Worktree removal (`commands/remove.rs`, `commands/prune.rs`) uses native
  in-process removal (`src/gitfast/remove.rs`): verified bijective admin
  ownership, lock refusal even with `--force`, single dirty check, parallel
  `unlinkat`/`rmdir` across subdirectories and across worktrees on rayon's
  full pool, single-handle batch branch deletion with `branch.<name>.*` config
  cleanup, and native worktree registry pruning — falling back to `gitcmd`
  for unverified ownership, submodules (`!force`), `reference-transaction`
  hooks, `reftable`/`sha256` repos, or custom `gc.worktreePruneExpire`.
  Long-lived callers (`wtm-gui`) may opt into
  `commands::remove::remove_worktree_async_reap` for atomic same-device
  staging rename + detached background unlink.
- Keep startup lazy: config/template loading only for commands that need it.
- The ignored release-mode gate builds 64 linked worktrees (65 including
  main), measures first-load latency against 1 second, and measures the median
  of 11 warm loads against 500ms.

## crates/wtm-gui/src/{theme,motion,ui}.rs — visual system

A separate crate from everything above (`crates/wtm-gui/`, the desktop app;
depends on `gpui = "0.3.0"` from crates.io, not a Zed git fork, except on
Apple silicon Macs, where `crates/wtm-coffee` stands in for it under the same
name and draws with Coffee). The `src/`
convention at the top of this file (`crate::error::Result`) does not apply
here — `wtm-gui` is a `gpui::App` with its own error handling. This section
is the contract for its token/motion system, the thing most likely to be
"simplified" back into a defect by a future edit.

### Token layers

```
oklch(l, c, h) / neutral(l) / grey(u8)      color primitives (theme.rs)
        -> Theme::dark() / Theme::light()   the token set: bg, surface,
           surface_raised, ..., accent, warning, danger, success, ...
        -> ink(a) / hairline(a) / wash(a) / scrim(a)   paint helpers
```

`oklch`/`neutral`/`grey` convert OKLCH/8-bit input to gpui `Hsla` (OKLab
matrices ported from Zeron/comet). `Theme::dark()`/`Theme::light()` build
the two concrete token sets; every render call site reads `Theme::of(cx)`
(an installed gpui `Global`) and paints from its fields — never from the
primitives directly. `ink`/`hairline`/`wash` are **free functions**, not
`Theme` methods: they read a process-wide `AtomicU8` appearance mirror
instead of `cx`, for element builders with no `&Theme` in scope.
`scrim(alpha_dark)` is the modal backdrop, same pattern.

**Alphas passed to `ink`/`hairline`/`wash`/`scrim` are always quoted in
dark-mode terms.** The dark palette is the tuned one; light derives from it
— `INK_FILL_SCALE` (1.0, fills: only the tone flips, not the number) and
`INK_HAIRLINE_SCALE` (1.35, hairlines: a 1px edge needs *more* ink on a
bright field). Never author a light-specific alpha at a call site.

### Numbers drive layout, colors are paint

`RADIUS_*`/`SPACE_*`/`TEXT_*`/`ROW_HEIGHT`/`SIDEBAR_WIDTH`/etc. are plain
`f32` `const`s in `theme.rs` — never fields on `Theme`, never conditioned on
appearance. There is deliberately no `if dark { px(8) } else { px(10) }`
anywhere in this crate; `theme::tests::layout_constants_are_appearance_independent`
pins the concrete values down so a regression is a failing assertion, not a
silent drift.

### Light is designed, not inverted

1. **Surface order flips.** Dark: the content plane (`bg`) is deepest,
   chrome (`surface`) sits one step up. Light: content is pure white,
   chrome is grey — chrome recedes in *both* appearances, the direction a
   naive invert gets backwards.
2. **The elevation ladder cannot climb past white.** Dark separates
   `surface_card`/`surface_dialog`/`surface_overlay` by small lightness
   steps; light has nothing lighter than white to climb to, so all three
   land on white and `border` + the shadow ladder carry the separation.
3. **Accents move down the scale.** wtm's orange stays orange in both
   appearances, but light uses a darker, more saturated step
   (`oklch(0.553, 0.195, 45)` vs dark's `oklch(0.750, 0.150, 52)`) to clear
   WCAG AA on a white field.

### Accent, status, and the hue-separation floor

The accent (`Theme::accent`/`accent_strong`) is wtm's brand orange — the app
icon's `#F97316 -> #EF4444` gradient — reserved for **identity and focus
only**: the focus ring, the primary button, the selected-repo indicator. It
is never a status color and never structural.

Four status hues carry the app's actual meaning (`warning` dirty, `info`
ahead/behind, `danger` gone, `success` merged/clean) and each means nothing
else anywhere in the UI. `warning`/`danger` sit close enough to accent's
orange to collapse into "two oranges" on a dense row if untuned —
`theme::tests::status_hues_are_separable` enforces a floor of accent/warning
≥ 30° and accent/danger ≥ 20°, in both appearances, measured in **OKLab
hue** (`oklch_hue` — the hue of the color actually *painted* after the sRGB
gamut clamp; `Hsla::h`/HSL hue is not perceptually uniform and was the
metric an earlier version of this test used by mistake). If tuning ever
pushes them together, move the *status* hue, never the accent.

### Motion catalog and its restraint rule

`motion.rs`'s catalog (`FADE_IN`/`FADE_QUICK`/`MENU_IN`/`DIALOG_IN`/
`RESIZE`/`COLLAPSE`/`SPINNER`, each a duration + `CubicBezier`) is the
complete set named by the redesign spec
(`motion::tests::catalog_timings_match_spec`); not every entry has a call
site yet (`motion.rs`'s "Catalog completeness" doc explains which and why).

**The rule that matters:** the worktree list and sidebar rows — touched on
every scroll and refresh — run **no entrance animations**; selection and
hover are instant `.hover()`/`.active()` states. Overlays — dialogs, the
command palette, context menus, the settings sheet — are touched rarely and
animate properly through the catalog (`motion::dialog_in`/`menu_in`/
`fade_quick`). Every animated call site routes through a helper
(`motion::animate` and friends) that honors `motion::reduced` internally by
collapsing the animation's duration to zero; call sites never branch on it
themselves. `reduce_motion` is a real, persisted `Prefs` field, applied at
startup and on toggle exactly like `appearance`.

### Text is shortened by hand

gpui 0.2.2 had two text bugs, described below, so this crate shortens text
itself. 0.3.0 measures text again when the width changes and draws a real
"…". The hand-made shortening stays: it keeps the end of a path, and it
decides what to drop from a row first. Don't replace it with a plain
`.truncate()` without looking at the real window at several widths.

Because `.truncate()` now adds "…" too, never put it on a box with an
*estimated* width: text a pixel wider than the estimate gets shortened.
`worktree_list.rs` gives the branch name and path a maximum instead. The
old bugs, for reference (`detail_panel.rs`'s `LABEL_WIDTH` doc has the full
trace):

1. **Measurement caching.** The text element caches its measured size keyed
   on `wrap_width`, but `wrap_width` is *unconditionally* `None` for
   `nowrap` text (which `.truncate()` sets via `whitespace_nowrap()`), so
   the cache guard is trivially true on every call. Taffy measures a flex
   child's intrinsic size at least twice — once with indefinite available
   space (full content width, no truncation — cached), then again with the
   real resolved width, which just replays the cached, untruncated size.
   `.truncate()` silently never ellipsizes inside a flex chain measured
   more than once — nearly every real chain a couple of panels deep. The
   fix: give the text element a width gpui can resolve on its *first*
   measurement (an explicit `.w(px(..))`), so the ambiguous multi-pass
   measurement — and the bug it triggers — never happens.
2. **The ellipsis glyph itself is unreliable**, even once a definite width
   sidesteps bug 1 — `.truncate()`'s `text_ellipsis()` does not reliably
   paint a "…" glyph.

The mitigation used everywhere in this crate: where a value's container is
a genuinely fixed pixel width (`detail_panel.rs`'s fact/commit columns),
give the text element that exact width so bug 1 never triggers, and keep
`.truncate()` only as a clip backstop. Where the width is fluid (a worktree
row's path, a sidebar repo path, the footer hint line), truncation is
computed **by hand in Rust** — count characters against a budget, slice,
append `…` explicitly (`truncate_path_tail`/`truncate_tail`, shared by
`detail_panel.rs`/`worktree_list.rs`/`app::chrome`) — sidestepping both
bugs at once, since the result never asks gpui's own ellipsis mechanism to
do anything. This stacks on top of, and is unrelated to, the ordinary
flexbox rule that every ancestor in a shrinking chain needs `min_w_0()` or
its child refuses to shrink at all — that part is normal flexbox, not a
gpui defect, and still applies everywhere underneath the two bugs above.

### The palette tests (`theme.rs::tests`)

What each protects against a redesign-by-accident:

- `neutral_950_is_0a0a0a`, `oklch_accents_match_reference` — the OKLCH→sRGB
  math against independently-computed anchors.
- `hsl_roundtrips_through_rgb` — HSL↔RGB round-trip drift < 1e-3.
- `contrast_ratio_hits_known_anchors` — WCAG contrast math (white/black =
  21:1, symmetric).
- `text_contrast_is_paired_across_appearances` — dark and light `text`/
  `text_muted`/`text_faint` land within 1.0 contrast ratio of each other
  against their own `bg` — a matched pair, not a mirror.
- `text_tones_clear_wcag_aa` — every text tone clears its WCAG floor (4.5:1
  body, 4.1:1 placeholder/disabled, 3.0:1 the quietest tier) against
  **both** `bg` and `surface`, both appearances.
- `accents_clear_contrast_on_their_background` — light `accent` ≥ 4.5:1 on
  `bg`; every status color ≥ 3:1 (the non-text UI floor) on `bg`/`surface`,
  both appearances.
- `status_hues_are_separable` — the accent/warning/danger hue-separation
  floor above.
- `elevation_ladder_is_ordered` — dark's plane order is strictly increasing
  in lightness; light's top three planes are all exactly white.
- `layout_constants_are_appearance_independent` — pins the `RADIUS_*`/
  density constants so a regression is a failing assertion.
- `selection_keeps_text_readable_on_every_surface`,
  `caret_clears_non_text_contrast_on_every_surface` — the text-selection
  band and caret clear their contrast floor composited over every real
  surface a text field can rest on, not just one picked by hand.

Run with `cargo test -p wtm-gui`.
