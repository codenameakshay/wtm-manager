//! The GUI's blocking data layer: git/worktree queries via the `wtm` library
//! and `git2`, plus the platform glue (clipboard, terminal, reveal, open URL,
//! fetch) the app needs off the UI thread.
//!
//! Every function here is blocking, so views call them through
//! [`gpui::AppContext::background_spawn`] and apply the result back on the
//! foreground.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use wtm::commands::add::{self, Created, DefaultBase};
use wtm::commands::{prune, remove};
use wtm::config::{self, Config};
use wtm::model::{WorktreeInfo, WorktreeStatus};
use wtm::repo::{self, RepoContext};
use wtm::setup::{self, EnvCopy, SetupEvent};
use wtm::worktree::{self, CommitLine, ListOptions, WorktreeDetails};

/// Cached remote URL templates resolved once when opening a repository so
/// right-click context menus and "Open on Remote" never open `git2::Repository`
/// on the UI thread.
#[derive(Clone, Default)]
pub struct RemoteUrlCache {
    /// `remote_name -> https://host/owner/repo` base URL.
    remote_bases: HashMap<String, String>,
    /// `local_branch_name -> remote_name` from `branch.<name>.remote`.
    branch_remotes: HashMap<String, String>,
}

impl RemoteUrlCache {
    fn from_repo(git_repo: &git2::Repository) -> Self {
        let mut remote_bases = HashMap::new();
        if let Ok(remotes) = git_repo.remotes() {
            for name in remotes.iter().filter_map(|r| r.ok().flatten()) {
                if let Ok(remote) = git_repo.find_remote(name) {
                    if let Ok(url) = remote.url() {
                        if let Some(base) = remote_url_to_https_base(url) {
                            remote_bases.insert(name.to_string(), base);
                        }
                    }
                }
            }
        }

        let mut branch_remotes = HashMap::new();
        if let Ok(cfg) = git_repo.config() {
            if let Ok(mut entries) = cfg.entries(Some(r"^branch\..*\.remote$")) {
                while let Some(entry) = entries.next() {
                    let Ok(entry) = entry else { continue };
                    let (Ok(key), Ok(val)) = (entry.name(), entry.value()) else {
                        continue;
                    };
                    if let Some(branch) = key
                        .strip_prefix("branch.")
                        .and_then(|s| s.strip_suffix(".remote"))
                    {
                        branch_remotes.insert(branch.to_string(), val.to_string());
                    }
                }
            }
        }

        Self {
            remote_bases,
            branch_remotes,
        }
    }

    /// Resolve a browsable URL for `branch` purely in memory.
    pub fn branch_url(&self, branch: &str) -> Option<String> {
        let base = self
            .branch_remotes
            .get(branch)
            .and_then(|remote| self.remote_bases.get(remote))
            .or_else(|| self.remote_bases.get("origin"))?;
        Some(branch_url_for_host(base, branch))
    }
}

/// A repository the app has open: its resolved context, merged configuration,
/// and cheap metadata cached once on open (`default_base`, `remote_urls`) so
/// listings and right-click context menus avoid redundant `open_main()` calls.
#[derive(Clone)]
pub struct OpenRepo {
    pub ctx: RepoContext,
    pub config: Config,
    /// Resolved default base for merged detection (configured `default_base`,
    /// or `origin/HEAD` / `origin/main` / `origin/master` if present).
    pub default_base: Option<String>,
    /// The base new branches start from, as Settings shows it.
    pub default_base_label: String,
    /// Cached remote base URLs and branch->remote mappings.
    pub remote_urls: RemoteUrlCache,
}

impl OpenRepo {
    /// Construct an `OpenRepo` by opening the main repository once to populate
    /// cached metadata (`default_base` and `remote_urls`).
    pub(crate) fn from_ctx_and_config(ctx: RepoContext, config: Config) -> Self {
        let (default_base, remote_urls) = match ctx.open_main() {
            Ok(main_repo) => (
                worktree::effective_default_base(&main_repo, config.default_base.as_deref()),
                RemoteUrlCache::from_repo(&main_repo),
            ),
            Err(_) => (config.default_base.clone(), RemoteUrlCache::default()),
        };
        let default_base_label = default_base_label(&ctx, &config);
        Self {
            ctx,
            config,
            default_base,
            default_base_label,
            remote_urls,
        }
    }

    /// Display name of the repository (its main working tree's directory).
    pub fn name(&self) -> &str {
        &self.ctx.repo_name
    }

    /// Absolute path of the main working tree.
    pub fn path(&self) -> &Path {
        &self.ctx.main_root
    }

    /// Every removal asks this first: `Err` when a config entry that wtm had
    /// to skip may have held the protected branches.
    pub fn require_protected_branches(&self) -> Result<(), String> {
        match self.config.hides_protected_branches() {
            None => Ok(()),
            Some(problem) => Err(format!(
                "nothing deleted: can't tell which branches are protected. Fix {} (details in Settings)",
                problem.place()
            )),
        }
    }

    /// The same repository with its config as it is on disk now. A dialog can
    /// stay open while the file changes.
    pub fn reread_config(&self) -> Self {
        Self {
            config: config::load(&self.ctx),
            ..self.clone()
        }
    }

    /// Pure in-memory browsable remote URL for `branch`.
    pub fn remote_branch_url(&self, branch: &str) -> Option<String> {
        self.remote_urls.branch_url(branch)
    }
}

/// Resolve `path` to a repository and load its configuration.
///
/// `path` may point anywhere inside the repo — including a linked worktree or
/// a subdirectory — and still resolves to the main working tree, which is what
/// the registry keys on.
pub fn open_repo(path: &Path) -> Result<OpenRepo, String> {
    let ctx = repo::discover(Some(path)).map_err(|e| e.to_string())?;
    let config = config::load(&ctx);
    Ok(OpenRepo::from_ctx_and_config(ctx, config))
}

/// Label for the repo's default base, as Settings and the create form show it.
pub(crate) fn default_base_label(ctx: &RepoContext, config: &Config) -> String {
    match &config.default_base {
        Some(configured) => configured.clone(),
        None => format!("{} (default)", add::default_base(ctx, config).name),
    }
}

/// Re-read cached repository metadata (`default_base` and `remote_urls`) after
/// an operation like `git fetch` that may have created or updated remotes.
pub fn refresh_repo_metadata(repo: &OpenRepo) -> (Option<String>, RemoteUrlCache) {
    match repo.ctx.open_main() {
        Ok(main_repo) => (
            worktree::effective_default_base(&main_repo, repo.config.default_base.as_deref()),
            RemoteUrlCache::from_repo(&main_repo),
        ),
        Err(_) => (repo.default_base.clone(), repo.remote_urls.clone()),
    }
}

/// List worktrees for a repository.
///
/// `with_status` drives the expensive part (dirty/ahead/behind/merged). Uses
/// `repo.default_base` cached on open so this opens the main repository only
/// once instead of twice.
pub fn list_worktrees(repo: &OpenRepo, with_status: bool) -> Result<Vec<WorktreeInfo>, String> {
    let base = if with_status {
        repo.default_base.clone()
    } else {
        None
    };
    worktree::list(&repo.ctx, &ListOptions { with_status, base }).map_err(|e| e.to_string())
}

/// Refresh cached repository metadata (`default_base`, `remote_urls`) and run
/// a full with-status listing using the freshly resolved `default_base`.
/// Executed on the background listing thread during full reloads so CLI
/// `git fetch`, `git remote set-url`, or `git push -u` changes take effect
/// without opening git on the UI thread.
pub fn list_worktrees_refreshing_metadata(
    repo: &OpenRepo,
) -> (
    Result<Vec<WorktreeInfo>, String>,
    (Option<String>, RemoteUrlCache),
) {
    let (default_base, remote_urls) = refresh_repo_metadata(repo);
    let rows = worktree::list(
        &repo.ctx,
        &ListOptions {
            with_status: true,
            base: default_base.clone(),
        },
    )
    .map_err(|e| e.to_string());
    (rows, (default_base, remote_urls))
}

/// Recompute status for a single worktree in O(1) without scanning the rest
/// of the repository. Used by the watcher's targeted `WorktreeDirty` refresh.
pub fn refresh_worktree_status(repo: &OpenRepo, row: &WorktreeInfo) -> Option<WorktreeStatus> {
    if row.is_missing || wtm::platform::ensure_local(&row.path).is_err() {
        return None;
    }
    let wt_repo = git2::Repository::open(&row.path).ok()?;
    let dirty_count = wt_repo
        .statuses(Some(&mut worktree::dirty_status_options()))
        .ok()?
        .len();
    let dirty = dirty_count > 0;

    let mut ahead = None;
    let mut behind = None;
    let mut upstream_gone = false;
    let mut tip: Option<git2::Oid> = None;

    if let Some(name) = row.branch.as_deref() {
        if let Ok(local) = wt_repo.find_branch(name, git2::BranchType::Local) {
            tip = local.get().target();
            if let Ok(upstream) = local.upstream() {
                if let (Some(local_oid), Some(upstream_oid)) = (tip, upstream.get().target()) {
                    if let Ok((a, b)) = wt_repo.graph_ahead_behind(local_oid, upstream_oid) {
                        ahead = Some(a);
                        behind = Some(b);
                    }
                }
            }
            upstream_gone = worktree::upstream_gone(&wt_repo, &local);
        }
    }

    if tip.is_none() {
        tip = wt_repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| c.id());
    }

    // Editing files does not change what is merged. Judge again only when the
    // tip or its upstream did.
    let same_commit = row
        .head
        .as_deref()
        .zip(tip)
        .is_some_and(|(head, oid)| oid.to_string().starts_with(head));
    let previous = row
        .status
        .as_ref()
        .filter(|prev| same_commit && prev.upstream_gone == upstream_gone);
    let (merged, new, unique_commits) = match (previous, tip) {
        (Some(prev), _) => (prev.merged, prev.new, prev.unique_commits),
        (None, Some(tip)) => {
            let base = repo.default_base.as_deref();
            let verdict = worktree::judge_one(&repo.ctx, row, tip, upstream_gone, base);
            (verdict.merged, verdict.new, verdict.unique_commits)
        }
        (None, None) => (false, false, None),
    };

    Some(WorktreeStatus {
        dirty,
        dirty_count,
        ahead,
        behind,
        upstream_gone,
        merged,
        new,
        unique_commits,
    })
}

/// Detail-pane data (recent commits, upstream, dirty files/count) for one
/// worktree. When `known_dirty_count` is `Some(n)` (already computed by the
/// worktree status pass), skips the `repo.statuses()` walk completely.
/// Aborts early and returns `None` when `cancel`'s atomic counter no longer
/// matches the expected generation.
pub fn worktree_details_with_known_dirty_cancellable(
    path: &Path,
    known_dirty_count: Option<usize>,
    cancel: Option<(&AtomicU64, u64)>,
) -> Option<WorktreeDetails> {
    const DETAIL_DIRTY_CAP: usize = 15;
    const DETAIL_COMMIT_CAP: usize = 10;

    if is_cancelled(cancel) || wtm::platform::ensure_local(path).is_err() {
        return None;
    }
    let repo = git2::Repository::open(path).ok()?;
    if is_cancelled(cancel) {
        return None;
    }

    let (upstream, head_oid) = match repo.head() {
        Ok(head) => {
            let head_oid = head.peel_to_commit().ok().map(|c| c.id());
            let upstream = if head.is_branch() {
                git2::Branch::wrap(head)
                    .upstream()
                    .ok()
                    .and_then(|u| u.name().ok().flatten().map(str::to_owned))
            } else {
                None
            };
            (upstream, head_oid)
        }
        Err(_) => (None, None),
    };

    if is_cancelled(cancel) {
        return None;
    }

    let (dirty_files, dirty_total) = match known_dirty_count {
        Some(dirty_count) => (Vec::new(), Some(dirty_count)),
        None => {
            let mut status_opts = worktree::dirty_status_options();
            match repo.statuses(Some(&mut status_opts)) {
                Ok(statuses) => {
                    if is_cancelled(cancel) {
                        return None;
                    }
                    let total = statuses.len();
                    let mut files = Vec::with_capacity(total.min(DETAIL_DIRTY_CAP));
                    for entry in statuses.iter().take(DETAIL_DIRTY_CAP) {
                        if is_cancelled(cancel) {
                            return None;
                        }
                        if let Ok(path) = entry.path() {
                            files.push(path.to_owned());
                        }
                    }
                    (files, Some(total))
                }
                Err(_) => (Vec::new(), None),
            }
        }
    };

    if is_cancelled(cancel) {
        return None;
    }

    let mut commits = Vec::new();
    if let Some(head_oid) = head_oid {
        if let Ok(mut walk) = repo.revwalk() {
            if walk.push(head_oid).is_ok() {
                commits.reserve(DETAIL_COMMIT_CAP);
                for oid in walk.take(DETAIL_COMMIT_CAP).flatten() {
                    if is_cancelled(cancel) {
                        return None;
                    }
                    if let Ok(c) = repo.find_commit(oid) {
                        commits.push(CommitLine {
                            id: fast_short_id(c.id()),
                            summary: c.summary().ok().flatten().unwrap_or("").to_string(),
                        });
                    }
                }
            }
        }
    }

    Some(WorktreeDetails {
        upstream,
        dirty_files,
        dirty_total,
        commits,
    })
}

/// Detail-pane data (recent commits, upstream, dirty count) for one worktree.
/// When `known_dirty_count` is `Some(n)` (already computed by the worktree
/// status pass), skips the expensive `repo.statuses()` walk completely.
#[cfg_attr(not(test), allow(dead_code))]
pub fn worktree_details_with_known_dirty(
    path: &Path,
    known_dirty_count: Option<usize>,
) -> Option<WorktreeDetails> {
    worktree_details_with_known_dirty_cancellable(path, known_dirty_count, None)
}

/// Detail-pane data (recent commits, upstream, remote) for one worktree.
#[allow(dead_code)]
pub fn worktree_details(path: &Path) -> Option<WorktreeDetails> {
    worktree_details_with_known_dirty(path, None)
}

/// Create a worktree for `branch`, reporting post-create setup progress
/// through `sink` as it happens instead of running it silently — for a
/// create-dialog progress view that has to show something during a slow
/// `npm install` rather than freezing until it finishes. `Err` means no
/// worktree was created; a failed setup step is in [`Created::failed_step`].
///
/// `copy_env` is the person's answer to the form's env-file question: files
/// to copy now and into every later worktree. Empty when they did not agree.
pub fn create_worktree_streaming(
    repo: &OpenRepo,
    branch: &str,
    base: Option<&str>,
    run_setup: bool,
    copy_env: &[String],
    sink: &mut dyn FnMut(SetupEvent),
) -> Result<Created, String> {
    let request = add::CreateRequest {
        branch,
        unique: false,
        detach: false,
        base_override: base,
        path_override: None,
        cd: false,
        run_setup,
        hydrate: false,
        ask_env_copy: false,
        announce: false,
        quiet: true,
        verbose: false,
    };
    add::create_streaming(&repo.ctx, &repo.config, &request, copy_env, sink)
        .map_err(|e| e.to_string())
}

/// Remove a worktree, and its branch when `with_branch`, through the
/// safety-checked core: the main worktree, protected branches, uncommitted
/// changes and commits that exist nowhere else are all refused there or here.
/// The config is read again first: it may have changed while the dialog was
/// open. The GUI does not apply the CLI/TUI cwd guard: this process's working
/// directory is not the user's shell.
pub fn remove_worktree(
    repo: &OpenRepo,
    info: &WorktreeInfo,
    force: bool,
    with_branch: bool,
) -> Result<remove::Removed, wtm::error::Error> {
    let config = config::load(&repo.ctx);
    config.require_protected_branches()?;
    let protected = &config.prune.protected_branches;
    if let Some(branch) = info.branch.as_ref().filter(|_| with_branch) {
        if protected.contains(branch) {
            return Err(wtm::error::Error::ProtectedBranch(branch.clone()));
        }
    }
    let options = remove::RemoveOptions {
        force,
        with_branch,
        quiet: true,
    };
    remove::remove(&repo.ctx, &info.clone().into(), &options)
}

/// Which worktrees `prune` would sweep, given the repo's protected branches.
/// None while those can't be read. Locked worktrees are excluded because
/// `remove` refuses them even with `--force`, so both the `finished_count`
/// badge and the Prune dialog only report worktrees Prune can actually remove.
pub fn prune_candidates(
    repo: &OpenRepo,
    rows: &[WorktreeInfo],
    merged: bool,
    gone: bool,
    detached: bool,
) -> Vec<prune::PruneCandidate> {
    if repo.require_protected_branches().is_err() {
        return Vec::new();
    }
    prune::candidates(
        rows,
        &repo.config.prune.protected_branches,
        merged,
        gone,
        detached,
        false,
    )
    .into_iter()
    .filter(|c| !c.info.is_locked)
    .collect()
}

/// Prune candidates the user has explicitly selected in the table. None while
/// the protected branches can't be read.
pub fn selection_candidates(
    repo: &OpenRepo,
    rows: Vec<WorktreeInfo>,
) -> Vec<prune::PruneCandidate> {
    if repo.require_protected_branches().is_err() {
        return Vec::new();
    }
    prune::selection_candidates(rows, &repo.config.prune.protected_branches)
}

/// Execute a prune over already-confirmed candidates. The config is read
/// again first: it may have changed while the confirmation was open.
pub fn run_prune(
    repo: &OpenRepo,
    candidates: &[prune::PruneCandidate],
    force: bool,
    progress: &(dyn Fn(usize) + Sync),
) -> prune::PruneReport {
    match prune::still_allowed(&config::load(&repo.ctx), candidates.to_vec()) {
        Ok(candidates) => prune::execute(&repo.ctx, &candidates, force, false, progress),
        Err(e) => prune::PruneReport {
            failures: vec![e.to_string()],
            ..Default::default()
        },
    }
}

/// Reveal a path in the platform's file manager: Finder on macOS via
/// `open -R`, or the freedesktop D-Bus "FileManager1" interface on Linux
/// (falling back to `xdg-open` on its containing directory). The Settings
/// sheet's config files are often not created yet, so a missing `path` walks
/// up to the nearest existing ancestor directory instead of failing outright.
pub fn reveal_in_finder(path: &Path) -> Result<(), String> {
    wtm::platform::ensure_local(path).map_err(|e| e.to_string())?;
    let Some(target) = existing_ancestor(path) else {
        // Only possible for a relative path with no existing prefix at all
        // (an absolute path always bottoms out at a filesystem root).
        return Err(format!(
            "cannot reveal '{}': neither it nor any parent directory exists",
            path.display()
        ));
    };
    let redirected = target.as_path() != path;

    reveal_target(&target).map_err(|e| {
        if redirected {
            format!(
                "'{}' does not exist yet; revealing '{}' instead also failed: {e}",
                path.display(),
                target.display()
            )
        } else {
            e
        }
    })
}

#[cfg(target_os = "macos")]
fn reveal_target(target: &Path) -> Result<(), String> {
    wtm::platform::command("open")
        .arg("-R")
        .arg(target)
        .status()
        .map_err(|e| format!("could not launch Finder: {e}"))
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(format!("Finder exited with {status}"))
            }
        })
}

/// Windows: `explorer.exe /select,"<path>"` opens the containing folder with
/// the item selected. Explorer exits with status 1 even when it succeeds, so
/// only a failure to start it is an error. The argument goes in raw because
/// Explorer parses its own quoting, and a path with spaces needs the quotes.
#[cfg(windows)]
fn reveal_target(target: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    let mut command = wtm::platform::command("explorer.exe");
    command.raw_arg(format!("/select,\"{}\"", target.display()));
    command
        .spawn()
        .map(drop)
        .map_err(|e| format!("could not launch Explorer: {e}"))
}

/// Linux: try the D-Bus `FileManager1.ShowItems` call first -- it can select
/// `target` itself, not just open its directory -- and only fall back to
/// `xdg-open` when that fails outright, so a working file manager still gets
/// the more precise result.
#[cfg(all(unix, not(target_os = "macos")))]
fn reveal_target(target: &Path) -> Result<(), String> {
    let Err(dbus_err) = reveal_via_dbus(target) else {
        return Ok(());
    };
    let dir = xdg_open_fallback_target(target);
    wtm::platform::command("xdg-open")
        .arg(dir)
        .status()
        .map_err(|e| {
            format!("D-Bus FileManager1 failed ({dbus_err}); xdg-open could not be launched either: {e}")
        })
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(format!(
                    "D-Bus FileManager1 failed ({dbus_err}); xdg-open exited with {status}"
                ))
            }
        })
}

/// Ask whichever file manager registered `org.freedesktop.FileManager1` on
/// the session bus to open its window on `target`'s containing folder with
/// `target` itself selected. Implemented via the `dbus-send` CLI rather than
/// pulling in a D-Bus client library -- this is the one D-Bus call in the
/// whole app, not worth a new dependency for.
#[cfg(all(unix, not(target_os = "macos")))]
fn reveal_via_dbus(target: &Path) -> Result<(), String> {
    let uri = format!("file://{}", target.display());
    wtm::platform::command("dbus-send")
        .args([
            "--session",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("array:string:{uri}"),
            "string:",
        ])
        .status()
        .map_err(|e| format!("could not launch dbus-send: {e}"))
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(format!("dbus-send exited with {status}"))
            }
        })
}

/// The directory `xdg-open` should be pointed at as the reveal fallback:
/// `target` itself if it's a directory, otherwise its parent -- `xdg-open`
/// has no notion of "open this folder with this file selected". Split out of
/// `reveal_target` so the directory-vs-parent choice is unit tested without
/// spawning `xdg-open`.
#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_open_fallback_target(target: &Path) -> &Path {
    if target.is_dir() {
        target
    } else {
        target.parent().unwrap_or(target)
    }
}

/// The nearest existing ancestor of `path`: `path` itself if it already
/// exists, otherwise the first parent directory that does. `None` only when
/// no ancestor exists either. Pure path logic split out of
/// `reveal_in_finder` so it can be unit tested without spawning Finder.
fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }
    path.ancestors()
        .skip(1)
        .find(|p| p.exists())
        .map(Path::to_path_buf)
}

/// Windows only: terminals to try, in order, when nothing explicit is
/// configured. `wt` is Windows Terminal; the last two are always installed.
#[cfg(windows)]
const WINDOWS_TERMINAL_CANDIDATES: &[&str] = &["wt", "pwsh", "powershell", "cmd"];

/// Linux only: emulators to try, in order, when nothing explicit is
/// configured -- `x-terminal-emulator`, `gnome-terminal`, `konsole`,
/// `alacritty`, `kitty`, `wezterm`, `foot`, `xterm`.
#[cfg(all(unix, not(target_os = "macos")))]
const LINUX_TERMINAL_CANDIDATES: &[&str] = &[
    "x-terminal-emulator",
    "gnome-terminal",
    "konsole",
    "alacritty",
    "kitty",
    "wezterm",
    "foot",
    "xterm",
];

/// `$WTM_TERMINAL`, also when only the user's shell startup files set it.
fn env_terminal() -> Option<String> {
    let value = wtm::shell_env::var("WTM_TERMINAL")?.into_string().ok()?;
    Some(value).filter(|t| !t.is_empty())
}

/// `app` (`Prefs::terminal`) resolved against `$WTM_TERMINAL` and the
/// platform default, same precedence [`open_in_terminal`] launches with:
/// `app` if non-empty, else `$WTM_TERMINAL` if non-empty, else the platform
/// default (`"Terminal"` on macOS; on Linux, the first of
/// [`LINUX_TERMINAL_CANDIDATES`] found on `$PATH`, or the last candidate if
/// none are installed).
pub fn effective_terminal(app: Option<&str>) -> String {
    let explicit = app
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(env_terminal);
    if let Some(explicit) = explicit {
        return explicit;
    }
    #[cfg(target_os = "macos")]
    {
        "Terminal".to_string()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        LINUX_TERMINAL_CANDIDATES
            .iter()
            .find(|name| on_path(name))
            .unwrap_or(&LINUX_TERMINAL_CANDIDATES[LINUX_TERMINAL_CANDIDATES.len() - 1])
            .to_string()
    }
    #[cfg(windows)]
    {
        let last = WINDOWS_TERMINAL_CANDIDATES.len() - 1;
        WINDOWS_TERMINAL_CANDIDATES
            .iter()
            .find(|name| wtm::platform::find_program(name).is_some())
            .unwrap_or(&WINDOWS_TERMINAL_CANDIDATES[last])
            .to_string()
    }
}

/// Whether an executable named `name` exists on `$PATH`. Used only to pick
/// the most honest `effective_terminal` fallback name; `open_in_terminal`
/// itself doesn't need this since it just tries each candidate in turn.
#[cfg(all(unix, not(target_os = "macos")))]
fn on_path(name: &str) -> bool {
    wtm::shell_env::var("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
}

/// Open a worktree in a terminal app. `app` (`Prefs::terminal`) takes
/// precedence over `$WTM_TERMINAL`, which takes precedence over the
/// platform default -- see [`effective_terminal`] for that resolution.
///
/// macOS: the resolved name is used for `open -a <app> <path>`.
///
/// Linux: if `app` or `$WTM_TERMINAL` is set, its resolved name is the only
/// emulator tried (a bare name resolved on `$PATH`, or a full path);
/// otherwise every one of [`LINUX_TERMINAL_CANDIDATES`] is tried in order
/// until one launches. Each is spawned detached (`Command::spawn`, never
/// waited on) rather than launched the way macOS's `open -a` is: `open`
/// itself exits the moment the app is launched, but several of these
/// terminals (xterm, alacritty, kitty, foot, wezterm) run in the foreground
/// and don't return control until their window closes, so waiting on them
/// here would block for as long as the user keeps the terminal open.
pub fn open_in_terminal(path: &Path, app: Option<&str>) -> Result<(), String> {
    wtm::platform::ensure_local(path).map_err(|e| e.to_string())?;
    let _ = wtm::shell_env::wait();
    #[cfg(target_os = "macos")]
    {
        let terminal = effective_terminal(app);
        wtm::platform::command("open")
            .arg("-a")
            .arg(&terminal)
            .arg(path)
            .status()
            .map_err(|e| format!("could not launch {terminal}: {e}"))
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("{terminal} exited with {status}"))
                }
            })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let explicit = app
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .or_else(env_terminal);
        if let Some(explicit) = explicit {
            return spawn_terminal(&explicit, path);
        }
        for name in LINUX_TERMINAL_CANDIDATES {
            if spawn_terminal(name, path).is_ok() {
                return Ok(());
            }
        }
        Err(format!(
            "no terminal emulator found (tried: {})",
            LINUX_TERMINAL_CANDIDATES.join(", ")
        ))
    }
    #[cfg(windows)]
    {
        let explicit = app
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .or_else(env_terminal);
        if let Some(explicit) = explicit {
            return spawn_terminal(&explicit, path);
        }
        for name in WINDOWS_TERMINAL_CANDIDATES {
            if spawn_terminal(name, path).is_ok() {
                return Ok(());
            }
        }
        Err(format!(
            "no terminal found (tried: {})",
            WINDOWS_TERMINAL_CANDIDATES.join(", ")
        ))
    }
}

/// Launch one Windows terminal, detached. `program` is a name (`wt`, `git-bash`)
/// or a path. A name is looked up on `PATH`; if that finds nothing it is handed
/// to `CreateProcess` as is, which also resolves Windows Terminal's app
/// execution alias. A missing program is an `Err`, so the caller moves on to
/// the next candidate.
///
/// The console shells get their own visible console and the working directory
/// they should open in. Standard streams are left alone: redirecting them would
/// make the new shell read end-of-file and exit at once.
#[cfg(windows)]
fn spawn_terminal(program: &str, path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

    let name = Path::new(program)
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    let resolved =
        windows_terminal_program(program, &name).unwrap_or_else(|| PathBuf::from(program));

    let mut command = wtm::platform::command(&resolved);
    command.args(terminal_args(&name, path)).current_dir(path);
    // Shells need a console window of their own; these open their own windows.
    if !matches!(name.as_str(), "wt" | "wezterm" | "alacritty" | "git-bash") {
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    command
        .spawn()
        .map(drop)
        .map_err(|e| format!("could not launch {program}: {e}"))
}

/// Where `program` lives. `git-bash` ships in Git for Windows' install root
/// rather than on `PATH`, so it is found from `git` instead.
#[cfg(windows)]
fn windows_terminal_program(program: &str, name: &str) -> Option<PathBuf> {
    if name == "git-bash" {
        let from_path = wtm::platform::find_program(program);
        return from_path.or_else(|| {
            let git = wtm::platform::find_program("git")?;
            let root = git.parent()?.parent()?;
            Some(root.join("git-bash.exe")).filter(|p| p.is_file())
        });
    }
    wtm::platform::find_program(program)
}

/// Extra arguments that make a Windows terminal open in `path`, keyed on the
/// executable's name without its extension. The console shells take none: the
/// working directory set by `spawn_terminal` is what they open in. Pure, so it
/// is unit tested without starting anything.
#[cfg(windows)]
fn terminal_args(name: &str, path: &Path) -> Vec<std::ffi::OsString> {
    let path = path.as_os_str();
    match name {
        "wt" => vec!["-d".into(), path.to_os_string()],
        "wezterm" => vec!["start".into(), "--cwd".into(), path.to_os_string()],
        "alacritty" => vec!["--working-directory".into(), path.to_os_string()],
        "git-bash" => {
            let mut arg = std::ffi::OsString::from("--cd=");
            arg.push(path);
            vec![arg]
        }
        _ => Vec::new(),
    }
}

/// Launch one Linux terminal candidate, detached. `program` may be a bare
/// name (`"gnome-terminal"`, looked up on `$PATH`) or a full path (from
/// `$WTM_TERMINAL`); either way its file name is what [`terminal_args`]
/// matches against to decide which working-directory flag it needs. `Err`
/// covers both "not installed" (spawn failed) and any other spawn failure --
/// both mean the caller should try the next candidate rather than stop.
#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_terminal(program: &str, path: &Path) -> Result<(), String> {
    let match_name = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    wtm::platform::command(program)
        // Set unconditionally: load-bearing for the terminals that inherit
        // cwd from the spawning process (see `terminal_args`), harmless for
        // the ones that need an explicit flag instead.
        .current_dir(path)
        .args(terminal_args(match_name, path))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not launch {program}: {e}"))
}

/// Extra CLI args that make `program` open with `path` as its working
/// directory, keyed on the emulator's executable name. Terminals differ here
/// in a way that can't be papered over with one flag: some read the
/// *spawning process's* cwd directly (xterm, and `x-terminal-emulator` --
/// itself a Debian alternatives symlink to an unknown underlying terminal,
/// so relying on inherited cwd is the only thing that works for every
/// possible target); others (gnome-terminal) talk to a persistent daemon
/// over D-Bus whose own cwd is what a new window inherits by default,
/// regardless of the client process's cwd, so those need an explicit flag.
/// Pure and unit tested directly -- no process is spawned to test this.
#[cfg(all(unix, not(target_os = "macos")))]
fn terminal_args(program: &str, path: &Path) -> Vec<std::ffi::OsString> {
    let path = path.as_os_str();
    match program {
        "gnome-terminal" | "foot" => {
            let mut arg = std::ffi::OsString::from("--working-directory=");
            arg.push(path);
            vec![arg]
        }
        "konsole" => vec!["--workdir".into(), path.to_os_string()],
        "alacritty" => vec!["--working-directory".into(), path.to_os_string()],
        "kitty" => vec!["--directory".into(), path.to_os_string()],
        "wezterm" => vec!["start".into(), "--cwd".into(), path.to_os_string()],
        // xterm and x-terminal-emulator: no flag, rely on the inherited cwd
        // set by `Command::current_dir` in `spawn_terminal`.
        _ => Vec::new(),
    }
}

/// Copy `text` to the system clipboard.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    wtm::clipboard::copy(text)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// One branch as shown in the create-worktree dialog's branch picker.
#[derive(Debug, Clone)]
pub struct BranchInfo {
    pub name: String,
    /// When this row came from a remote-tracking ref with no local
    /// counterpart, the full remote-tracking name (`origin/foo`). Selecting
    /// the row must create local `name` from this ref, not from `default_base`.
    pub from_remote: Option<String>,
    /// Already checked out in some worktree of this repository (a `wtm add`
    /// for it would fail with `BranchInUse`).
    pub is_checked_out: bool,
    /// Local branches only: has upstream configuration but the upstream ref
    /// is missing (same semantics as `WorktreeStatus::upstream_gone`).
    pub upstream_gone: bool,
}

/// Combined result of the unified create-dialog branch and base-ref walk.
#[derive(Debug, Clone)]
pub struct CreateDialogRefs {
    pub branches: Vec<BranchInfo>,
    pub base_refs: Vec<RefInfo>,
    /// Where a new branch starts when Base is left empty.
    pub default_base: DefaultBase,
    pub env_copy: EnvCopy,
}

/// Fast 7-char hex prefix of a commit OID without running an ODB uniqueness
/// scan per branch.
fn fast_short_id(oid: git2::Oid) -> String {
    let full = oid.to_string();
    full.get(..7).unwrap_or(&full).to_string()
}

/// Walk local and remote-tracking branches ONCE to produce both the branch
/// picker (`BranchInfo`) and the base-ref picker (`RefInfo`) for `⌘N`.
///
/// Reuses `checked_out_branches` and `current_branch` already held in
/// `WtmApp::rows`, avoiding a redundant `worktree::list` and reading commit
/// summary/short-id directly from `branch.get().peel_to_commit()` instead of
/// running N `revparse_single` + `short_id` ODB prefix scans.
pub fn list_create_dialog_refs(
    repo: &OpenRepo,
    checked_out_branches: &HashSet<String>,
    current_branch: Option<&str>,
) -> Result<CreateDialogRefs, String> {
    let git_repo = repo.ctx.open_main().map_err(|e| e.to_string())?;

    let checked_out_elsewhere: HashSet<String> = checked_out_branches
        .iter()
        .filter(|name| current_branch != Some(name.as_str()))
        .cloned()
        .collect();

    let mut local_names: HashSet<String> = HashSet::new();
    let mut locals: Vec<BranchInfo> = Vec::new();
    let mut raw_refs: Vec<RawRef> = Vec::new();

    for entry in git_repo
        .branches(Some(git2::BranchType::Local))
        .map_err(|e| e.to_string())?
    {
        let (branch, _) = entry.map_err(|e| e.to_string())?;
        let Some(name) = branch.name().map_err(|e| e.to_string())?.map(str::to_owned) else {
            continue; // Not a valid UTF-8 ref name; nothing sane to show.
        };
        let upstream_gone = worktree::upstream_gone(&git_repo, &branch);
        let (subject, short_id) = branch_commit_info(&branch);
        local_names.insert(name.clone());
        locals.push(BranchInfo {
            is_checked_out: checked_out_branches.contains(&name),
            name: name.clone(),
            from_remote: None,
            upstream_gone,
        });
        raw_refs.push(RawRef {
            name,
            remote: None,
            subject,
            short_id,
        });
    }
    locals.sort_by(|a, b| a.name.cmp(&b.name));

    let mut remote_names: Vec<String> = git_repo
        .remotes()
        .ok()
        .into_iter()
        .flat_map(|r| {
            r.iter()
                .filter_map(|name| name.ok().flatten().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect();
    remote_names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut remotes: Vec<BranchInfo> = Vec::new();
    for entry in git_repo
        .branches(Some(git2::BranchType::Remote))
        .map_err(|e| e.to_string())?
    {
        let (branch, _) = entry.map_err(|e| e.to_string())?;
        let Some(full_name) = branch.name().map_err(|e| e.to_string())?.map(str::to_owned) else {
            continue;
        };
        let Some((remote, short)) = remote_names
            .iter()
            .find_map(|r| {
                Some((
                    r.as_str(),
                    full_name.strip_prefix(r.as_str())?.strip_prefix('/')?,
                ))
            })
            .or_else(|| full_name.split_once('/'))
        else {
            continue; // Not `<remote>/<name>` shaped; skip rather than guess.
        };
        if short == "HEAD" {
            continue; // The remote's symbolic HEAD pointer, not a real branch.
        }
        let (subject, short_id) = branch_commit_info(&branch);
        raw_refs.push(RawRef {
            name: full_name.clone(),
            remote: Some(remote.to_string()),
            subject,
            short_id,
        });
        if !local_names.contains(short) {
            remotes.push(BranchInfo {
                name: short.to_string(),
                from_remote: Some(full_name),
                // Branches actually checked out are local and were skipped
                // above, so every row that reaches here is not checked out.
                is_checked_out: false,
                upstream_gone: false,
            });
        }
    }
    remotes.sort_by(|a, b| a.name.cmp(&b.name).then(a.from_remote.cmp(&b.from_remote)));
    locals.extend(remotes);

    let default_base = add::default_base(&repo.ctx, &repo.config);
    let mut base_refs = assemble_ref_order(
        raw_refs,
        current_branch,
        &checked_out_elsewhere,
        Some(&default_base.name),
    );

    // Fill commit info only for any synthesized entry (at most one, e.g.
    // literal "HEAD" when `default_base` is unset).
    for r in &mut base_refs {
        if r.short_id.is_none() && r.subject.is_none() {
            let (subject, short_id) = commit_info(&git_repo, &r.name);
            r.subject = subject;
            r.short_id = short_id;
        }
    }

    Ok(CreateDialogRefs {
        branches: locals,
        base_refs,
        env_copy: if repo.config.setup.copy.is_empty() {
            setup::env_copy(&repo.ctx)
        } else {
            EnvCopy::None
        },
        default_base,
    })
}

/// Extract commit summary + fast 7-char short id directly from a `git2::Branch`
/// without calling `revparse_single` or scanning the ODB.
fn branch_commit_info(branch: &git2::Branch<'_>) -> (Option<String>, Option<String>) {
    let Ok(commit) = branch.get().peel_to_commit() else {
        return (None, None);
    };
    let subject = commit.summary().ok().flatten().map(str::to_owned);
    let short_id = Some(fast_short_id(commit.id()));
    (subject, short_id)
}

/// Branches available to create a worktree from: local branches first
/// (alphabetical), then remote-tracking branches (alphabetical, remote
/// prefix stripped from the display name, `<remote>/HEAD` excluded, and any
/// short name already covered by a local branch removed). Remote-only rows
/// keep the full tracking ref in [`BranchInfo::from_remote`] so a picker
/// click can create the local branch from that tip, not from `default_base`.
#[allow(dead_code)]
pub fn list_branches(repo: &OpenRepo) -> Result<Vec<BranchInfo>, String> {
    let checked_out: HashSet<String> = worktree::list(
        &repo.ctx,
        &ListOptions {
            with_status: false,
            base: None,
        },
    )
    .map_err(|e| e.to_string())?
    .into_iter()
    .filter_map(|info| info.branch)
    .collect();
    list_create_dialog_refs(repo, &checked_out, None).map(|r| r.branches)
}

// ---------------------------------------------------------------------
// Base-ref picker (new-worktree dialog)
// ---------------------------------------------------------------------

/// What a [`RefInfo`] represents, so a base-ref picker can label it instead
/// of showing a flat list of names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefKind {
    /// Checked out in the worktree the user is currently looking at.
    Current,
    /// The repo's configured default base (`config.default_base`), or HEAD
    /// when unset — what `wtm add` uses when the caller doesn't override the
    /// base (see `commands::add::resolve_base`).
    Default,
    /// Checked out in some other worktree — `wtm add` would refuse it.
    Worktree,
    /// An ordinary local branch.
    Local,
    /// A remote-tracking branch; `remote` names which remote.
    Remote { remote: String },
}

/// One ref as shown in the create-worktree dialog's base-ref picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefInfo {
    /// What to pass to git as the base (e.g. `main`, `origin/feature/x`) —
    /// also what the picker shows.
    pub name: String,
    pub kind: RefKind,
    /// Commit subject + short sha for a secondary line, if cheap to get.
    pub subject: Option<String>,
    pub short_id: Option<String>,
}

/// Refs available to branch a new worktree from, for the create-worktree
/// dialog's base-ref picker: local branches, remote-tracking branches, and
/// two synthetic markers (`Current`, `Default`) called out on whichever
/// entries carry that meaning. Unlike [`list_branches`], a local branch and
/// its remote-tracking counterpart are kept as separate entries — branching
/// from `origin/main` vs local `main` is a real distinction here.
///
/// `current_worktree` is the worktree the dialog was opened from, if known;
/// its checked-out branch (if any) becomes the `Current` entry.
#[allow(dead_code)]
pub fn list_refs(repo: &OpenRepo, current_worktree: Option<&Path>) -> Result<Vec<RefInfo>, String> {
    let worktrees = worktree::list(
        &repo.ctx,
        &ListOptions {
            with_status: false,
            base: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let current_canon = current_worktree.map(repo::canonicalize_lossy);
    let mut current_branch: Option<String> = None;
    let mut checked_out: HashSet<String> = HashSet::new();
    for w in &worktrees {
        if current_canon.as_deref() == Some(w.path.as_path()) {
            current_branch = w.branch.clone();
        }
        if let Some(name) = &w.branch {
            checked_out.insert(name.clone());
        }
    }

    list_create_dialog_refs(repo, &checked_out, current_branch.as_deref()).map(|r| r.base_refs)
}

/// One candidate ref gathered from git, before kind-assignment and ordering.
/// Deliberately doesn't touch git2 so [`assemble_ref_order`] can be unit
/// tested without a real repository.
struct RawRef {
    /// Local: the branch name. Remote: `<remote>/<short>`.
    name: String,
    /// `None` for a local branch, `Some(remote)` for a remote-tracking one.
    remote: Option<String>,
    subject: Option<String>,
    short_id: Option<String>,
}

/// A `RefInfo` with only `name`/`kind` filled in — what
/// [`assemble_ref_order`] can produce for synthetic entries.
fn bare_ref(name: String, kind: RefKind) -> RefInfo {
    RefInfo {
        name,
        kind,
        subject: None,
        short_id: None,
    }
}

fn ref_with_meta(r: RawRef, kind: RefKind) -> RefInfo {
    RefInfo {
        name: r.name,
        kind,
        subject: r.subject,
        short_id: r.short_id,
    }
}

/// Order and kind-assign a flat set of refs into picker order: Current
/// first, then Default, then other local branches (alphabetical), then
/// remote-tracking branches (alphabetical).
///
/// A ref is Current when it matches `current_branch`; that check runs
/// before the Default check, so a branch that is both the current one AND
/// the configured default becomes a single `Current` entry rather than
/// showing up twice. Only once nothing local/remote matches `default_base`
/// (or `current_branch` already claimed it) does a synthetic Default entry
/// get created — this is the common case, since an unset `default_base`
/// resolves to the literal name `"HEAD"`, which is never itself a branch.
///
/// Pure: no git access, so this is unit tested directly.
fn assemble_ref_order(
    refs: Vec<RawRef>,
    current_branch: Option<&str>,
    checked_out_elsewhere: &HashSet<String>,
    default_base: Option<&str>,
) -> Vec<RefInfo> {
    let default_name = default_base.unwrap_or("HEAD");

    let mut current_entry: Option<RefInfo> = None;
    let mut default_entry: Option<RefInfo> = None;
    let mut other_locals: Vec<RefInfo> = Vec::new();
    let mut other_remotes: Vec<RefInfo> = Vec::new();

    for r in refs {
        match &r.remote {
            None if current_branch == Some(r.name.as_str()) => {
                current_entry = Some(ref_with_meta(r, RefKind::Current));
            }
            None if default_entry.is_none() && r.name == default_name => {
                default_entry = Some(ref_with_meta(r, RefKind::Default));
            }
            None => {
                let kind = if checked_out_elsewhere.contains(&r.name) {
                    RefKind::Worktree
                } else {
                    RefKind::Local
                };
                other_locals.push(ref_with_meta(r, kind));
            }
            Some(_) if default_entry.is_none() && r.name == default_name => {
                default_entry = Some(ref_with_meta(r, RefKind::Default));
            }
            Some(remote) => {
                let remote = remote.clone();
                other_remotes.push(ref_with_meta(r, RefKind::Remote { remote }));
            }
        }
    }

    // Nothing matched an existing ref — synthesize the Default entry,
    // unless it would just duplicate the Current row (see doc comment).
    let current_is_default = current_entry
        .as_ref()
        .is_some_and(|c| c.name == default_name);
    if default_entry.is_none() && !current_is_default {
        default_entry = Some(bare_ref(default_name.to_string(), RefKind::Default));
    }

    other_locals.sort_by(|a, b| a.name.cmp(&b.name));
    other_remotes.sort_by(|a, b| a.name.cmp(&b.name));

    let mut result = Vec::with_capacity(other_locals.len() + other_remotes.len() + 2);
    result.extend(current_entry);
    result.extend(default_entry);
    result.extend(other_locals);
    result.extend(other_remotes);
    result
}

/// Best-effort commit subject + short id for `refname`, resolved via
/// `revparse_single` with fast 7-char hex. Used only for synthesized refs
/// (like `"HEAD"` when `default_base` is unset).
fn commit_info(repo: &git2::Repository, refname: &str) -> (Option<String>, Option<String>) {
    let Ok(obj) = repo.revparse_single(refname) else {
        return (None, None);
    };
    let Ok(commit) = obj.peel_to_commit() else {
        return (None, None);
    };
    let subject = commit.summary().ok().flatten().map(str::to_owned);
    let short_id = Some(fast_short_id(commit.id()));
    (subject, short_id)
}

// ---------------------------------------------------------------------
// File browser
// ---------------------------------------------------------------------

/// Git status for one path in [`list_files`]/[`worktree_diff`], collapsing
/// git2's much larger `Status`/`Delta` bitflags down to what a file browser
/// or diff viewer needs to badge an entry with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
}

/// One entry in a [`list_files`] directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    /// Path relative to the worktree root.
    pub rel_path: PathBuf,
    pub is_dir: bool,
    /// Git status for this path, if any: modified / added / deleted /
    /// untracked / conflicted.
    pub status: Option<FileStatus>,
}

/// Scan `worktree`'s git status once and index it by relative path so
/// expanding N directories in [`crate::file_browser::FileBrowserState`] runs
/// 1 status scan instead of N.
pub fn worktree_file_statuses(worktree: &Path) -> Result<HashMap<String, FileStatus>, String> {
    wtm::platform::ensure_local(worktree).map_err(|e| e.to_string())?;
    let repo = git2::Repository::open(worktree).map_err(|e| e.to_string())?;
    let mut status_opts = git2::StatusOptions::new();
    status_opts
        .include_untracked(true)
        // A wholly-new directory then shows up as ONE status entry (path
        // ending in `/`) instead of one per file inside it, which is
        // exactly the granularity a one-level-at-a-time browser wants and
        // is cheaper besides.
        .recurse_untracked_dirs(false)
        .include_ignored(false)
        .exclude_submodules(true);
    let statuses = repo
        .statuses(Some(&mut status_opts))
        .map_err(|e| e.to_string())?;
    Ok(statuses
        .iter()
        .filter_map(|e| {
            // Untracked directories are keyed with a trailing slash
            // (`src/`); the directory listing looks up `src`. Strip so both
            // sides match.
            let path = e.path().ok()?.trim_end_matches('/').to_string();
            let status = file_status_from_git(e.status())?;
            Some((path, status))
        })
        .collect())
}

/// List one directory level inside `worktree` reusing a precomputed
/// `status_by_path` map from [`worktree_file_statuses`]. Avoids re-running
/// `repo.statuses()` on every directory expansion.
pub fn list_files_with_statuses(
    worktree: &Path,
    rel_dir: &Path,
    status_by_path: &HashMap<String, FileStatus>,
) -> Result<Vec<FileEntry>, String> {
    wtm::platform::ensure_local(worktree).map_err(|e| e.to_string())?;
    if escapes_worktree(rel_dir) {
        return Err(format!("'{}' escapes the worktree", rel_dir.display()));
    }

    let repo = git2::Repository::open(worktree).map_err(|e| e.to_string())?;
    list_files_in_open_repo(&repo, worktree, rel_dir, status_by_path)
}

fn list_files_in_open_repo(
    repo: &git2::Repository,
    worktree: &Path,
    rel_dir: &Path,
    status_by_path: &HashMap<String, FileStatus>,
) -> Result<Vec<FileEntry>, String> {
    let dir = worktree.join(rel_dir);
    let read_dir =
        std::fs::read_dir(&dir).map_err(|e| format!("could not list '{}': {e}", dir.display()))?;

    let mut entries = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        let is_dir = file_type.is_dir();
        let rel_path = rel_dir.join(&name);

        // Respect .gitignore: an ignored `node_modules`/`target` full of
        // noise would otherwise make the browser useless. libgit2 matches
        // directory-only ignore patterns (e.g. `target/`) against a path
        // that ends in a slash, so directories are probed with one added.
        let mut ignore_probe = rel_path.as_os_str().to_os_string();
        if is_dir {
            ignore_probe.push("/");
        }
        if repo
            .status_should_ignore(Path::new(&ignore_probe))
            .unwrap_or(false)
        {
            continue;
        }

        let status = status_by_path
            .get(rel_path.to_string_lossy().as_ref())
            .copied();

        entries.push(FileEntry {
            name,
            rel_path,
            is_dir,
            status,
        });
    }

    sort_file_entries(&mut entries);
    Ok(entries)
}

/// Result of listing one or more worktree directories together with their
/// shared per-worktree status map.
pub struct DirBatchResult {
    pub statuses: Arc<HashMap<String, FileStatus>>,
    pub listings: Vec<(PathBuf, Result<Vec<FileEntry>, String>)>,
}

/// Load `status_by_path` once (if not provided) and list multiple directories
/// inside `worktree` using a single `git2::Repository` open.
pub fn list_dirs_batch(
    worktree: &Path,
    rel_dirs: &[PathBuf],
    cached_statuses: Option<Arc<HashMap<String, FileStatus>>>,
) -> Result<DirBatchResult, String> {
    wtm::platform::ensure_local(worktree).map_err(|e| e.to_string())?;
    let repo = git2::Repository::open(worktree).map_err(|e| e.to_string())?;
    let statuses = match cached_statuses {
        Some(map) => map,
        None => {
            let mut status_opts = git2::StatusOptions::new();
            status_opts
                .include_untracked(true)
                .recurse_untracked_dirs(false)
                .include_ignored(false)
                .exclude_submodules(true);
            let raw = repo
                .statuses(Some(&mut status_opts))
                .map_err(|e| e.to_string())?;
            let map: HashMap<String, FileStatus> = raw
                .iter()
                .filter_map(|e| {
                    let path = e.path().ok()?.trim_end_matches('/').to_string();
                    let status = file_status_from_git(e.status())?;
                    Some((path, status))
                })
                .collect();
            Arc::new(map)
        }
    };

    let listings = rel_dirs
        .iter()
        .map(|rel_dir| {
            let res = if escapes_worktree(rel_dir) {
                Err(format!("'{}' escapes the worktree", rel_dir.display()))
            } else {
                list_files_in_open_repo(&repo, worktree, rel_dir, &statuses)
            };
            (rel_dir.clone(), res)
        })
        .collect();
    Ok(DirBatchResult { statuses, listings })
}

/// List one directory level inside `worktree` (not recursive — a file
/// browser expands lazily; walking the whole tree up front is exactly what
/// makes that slow on a big repo).
#[allow(dead_code)]
pub fn list_files(worktree: &Path, rel_dir: &Path) -> Result<Vec<FileEntry>, String> {
    if escapes_worktree(rel_dir) {
        return Err(format!("'{}' escapes the worktree", rel_dir.display()));
    }
    let status_by_path = worktree_file_statuses(worktree)?;
    list_files_with_statuses(worktree, rel_dir, &status_by_path)
}

/// Rejects a relative path that could climb out of the worktree via a `..`
/// component. `list_files`/`file_diff` join this straight onto the worktree
/// root, so letting `..` through would let a caller read/diff anything on
/// disk, not just inside the worktree — rejected regardless of whether a
/// `..` would net out back inside, since that's simpler to reason about
/// (and get right) than resolving the path first.
fn escapes_worktree(rel: &Path) -> bool {
    rel.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// Directories first, then files, each alphabetical case-insensitively.
/// Pure sort logic pulled out of `list_files` so it can be unit tested
/// without touching git or the filesystem.
fn sort_file_entries(entries: &mut [FileEntry]) {
    entries.sort_by(|a, b| {
        (!a.is_dir, a.name.to_lowercase()).cmp(&(!b.is_dir, b.name.to_lowercase()))
    });
}

/// Collapse git2's per-side (index vs. working tree) status bits into one
/// [`FileStatus`]. Priority: a conflict always wins (it blocks everything
/// else); an untracked working-tree file is next (it has no index side to
/// also be "modified"); then renamed/deleted/added; anything left still
/// carrying a modified/typechange bit falls back to `Modified`. `None` when
/// none of the bits above are set (e.g. the entry is only ignored, which
/// `list_files`/`worktree_diff` already exclude upstream of this).
fn file_status_from_git(status: git2::Status) -> Option<FileStatus> {
    if status.is_conflicted() {
        return Some(FileStatus::Conflicted);
    }
    if status.is_wt_new() {
        return Some(FileStatus::Untracked);
    }
    if status.is_index_renamed() || status.is_wt_renamed() {
        return Some(FileStatus::Renamed);
    }
    if status.is_index_deleted() || status.is_wt_deleted() {
        return Some(FileStatus::Deleted);
    }
    if status.is_index_new() {
        return Some(FileStatus::Added);
    }
    if status.is_index_modified()
        || status.is_wt_modified()
        || status.is_index_typechange()
        || status.is_wt_typechange()
    {
        return Some(FileStatus::Modified);
    }
    None
}

// ---------------------------------------------------------------------
// Diff viewer
// ---------------------------------------------------------------------

/// What kind of line one [`DiffLine`] is, mirroring `git diff`'s ` `/`+`/`-`
/// origin markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

/// One line of a [`DiffHunk`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
    pub old_lineno: Option<u32>,
    pub new_lineno: Option<u32>,
}

/// One `@@ ... @@` hunk of a [`FileDiff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

/// All hunks for one file's uncommitted changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub status: FileStatus,
    pub hunks: Vec<DiffHunk>,
    pub binary: bool,
    /// `true` when [`MAX_DIFF_LINES_PER_FILE`] cut this file's hunks short
    /// — the UI should say so rather than silently rendering a partial diff
    /// as if it were the whole thing.
    pub truncated: bool,
}

/// Cap on diff lines collected per file (summed across all its hunks). A
/// diff of a huge generated/vendored file could otherwise be enormous; past
/// this, [`FileDiff::truncated`] is set instead of either dropping content
/// silently or materializing an unbounded string for the UI to render.
const MAX_DIFF_LINES_PER_FILE: usize = 2000;

/// Cap on the total number of files diffed in a whole-worktree Changes scan.
const MAX_DIFF_FILES: usize = 200;

/// Maximum size of an untracked file to pass through libgit2's full-blob
/// diffing. Larger untracked files are either flagged binary (if NUL bytes
/// appear in the first [`BINARY_SNIFF_BYTES`]) or bounded-line-previewed with
/// `truncated = true` so a huge untracked blob is never read whole into RAM.
const MAX_UNTRACKED_DIFF_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const MAX_UNTRACKED_PREVIEW_BYTES: usize = 512 * 1024;

/// Result of a whole-worktree diff scan, along with whether [`MAX_DIFF_FILES`]
/// truncated the file list.
pub struct WorktreeDiffResult {
    pub diffs: Vec<FileDiff>,
    pub truncated_files: bool,
}

/// Uncommitted changes in `worktree`: working tree + index vs. HEAD (an
/// unborn HEAD — no commits yet — diffs against an empty tree, so
/// everything shows as added, matching `git diff`'s own behavior there).
#[allow(dead_code)]
pub fn worktree_diff(worktree: &Path) -> Result<Vec<FileDiff>, String> {
    worktree_diff_cancellable(worktree, None).map(|r| r.diffs)
}

/// Cancellable variant of [`worktree_diff`]: aborts promptly when `cancel`'s
/// atomic counter no longer matches the expected generation.
pub fn worktree_diff_cancellable(
    worktree: &Path,
    cancel: Option<(&AtomicU64, u64)>,
) -> Result<WorktreeDiffResult, String> {
    wtm::platform::ensure_local(worktree).map_err(|e| e.to_string())?;
    let repo = git2::Repository::open(worktree).map_err(|e| e.to_string())?;
    build_diffs(&repo, None, cancel)
}

/// The same as [`worktree_diff`], restricted to one file. `None` when
/// `rel_path` has no uncommitted changes.
#[allow(dead_code)]
pub fn file_diff(worktree: &Path, rel_path: &Path) -> Result<Option<FileDiff>, String> {
    file_diff_cancellable(worktree, rel_path, None)
}

/// Cancellable variant of [`file_diff`].
pub fn file_diff_cancellable(
    worktree: &Path,
    rel_path: &Path,
    cancel: Option<(&AtomicU64, u64)>,
) -> Result<Option<FileDiff>, String> {
    wtm::platform::ensure_local(worktree).map_err(|e| e.to_string())?;
    if escapes_worktree(rel_path) {
        return Err(format!("'{}' escapes the worktree", rel_path.display()));
    }
    let repo = git2::Repository::open(worktree).map_err(|e| e.to_string())?;
    let pathspec = rel_path.to_string_lossy().into_owned();
    let res = build_diffs(&repo, Some(&pathspec), cancel)?;
    Ok(res.diffs.into_iter().next())
}

fn is_cancelled(cancel: Option<(&AtomicU64, u64)>) -> bool {
    cancel.is_some_and(|(token, expected)| token.load(Ordering::Relaxed) != expected)
}

/// Inspect an untracked file on disk before letting libgit2 read the whole
/// blob into memory. Returns `Some(FileDiff)` when handled early (binary
/// header sniff or huge untracked file), or `None` to fall through to libgit2.
fn try_guard_untracked_file(
    workdir: &Path,
    rel_path: &Path,
    path_str: &str,
    status: FileStatus,
) -> Option<FileDiff> {
    let full_path = workdir.join(rel_path);
    let meta = std::fs::metadata(&full_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(&full_path).ok()?;
    let mut sniff = [0u8; BINARY_SNIFF_BYTES];
    let n = file.read(&mut sniff).ok()?;
    if sniff[..n].contains(&0u8) {
        return Some(FileDiff {
            path: path_str.to_string(),
            status,
            hunks: Vec::new(),
            binary: true,
            truncated: false,
        });
    }
    if meta.len() <= MAX_UNTRACKED_DIFF_BYTES {
        return None;
    }

    // Large non-binary untracked file: stream only a bounded prefix of lines
    // rather than loading the entire file into memory.
    let file = std::fs::File::open(&full_path).ok()?;
    let mut reader = BufReader::new(file);
    let mut lines = Vec::new();
    let mut buf = Vec::new();
    let mut bytes_read = 0usize;
    let mut lineno = 1u32;
    while lines.len() < MAX_DIFF_LINES_PER_FILE && bytes_read < MAX_UNTRACKED_PREVIEW_BYTES {
        buf.clear();
        let Ok(read) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if read == 0 {
            break;
        }
        bytes_read += read;
        let text = String::from_utf8_lossy(&buf)
            .trim_end_matches('\n')
            .to_string();
        lines.push(DiffLine {
            kind: DiffLineKind::Added,
            text,
            old_lineno: None,
            new_lineno: Some(lineno),
        });
        lineno = lineno.saturating_add(1);
    }
    let hunks = if lines.is_empty() {
        Vec::new()
    } else {
        vec![DiffHunk {
            header: format!("@@ -0,0 +1,{} @@", lines.len()),
            lines,
        }]
    };
    Some(FileDiff {
        path: path_str.to_string(),
        status,
        hunks,
        binary: false,
        truncated: true,
    })
}

/// Build [`FileDiff`]s for `repo`'s working tree + index vs. HEAD, via
/// git2's diff API (`diff_tree_to_workdir_with_index`) rather than shelling
/// out to `git diff` and parsing text — this gets structured hunks and line
/// origins directly, which is both faster and less fragile. `only_path`,
/// when set, restricts the diff to an exact path (used by [`file_diff`]).
fn build_diffs(
    repo: &git2::Repository,
    only_path: Option<&str>,
    cancel: Option<(&AtomicU64, u64)>,
) -> Result<WorktreeDiffResult, String> {
    if is_cancelled(cancel) {
        return Ok(WorktreeDiffResult {
            diffs: Vec::new(),
            truncated_files: false,
        });
    }

    let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());

    let mut opts = git2::DiffOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        // Without this, untracked files get only their path recorded, not
        // their content -- no patch, no hunks, and binary detection can't
        // run. We want them to show up as all-added diffs, so the content
        // has to actually be read (guarded below for huge/binary files).
        .show_untracked_content(true)
        .context_lines(3);
    if let Some(p) = only_path {
        opts.pathspec(p).disable_pathspec_match(true);
    }

    let mut diff = repo
        .diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut opts))
        .map_err(|e| e.to_string())?;

    if is_cancelled(cancel) {
        return Ok(WorktreeDiffResult {
            diffs: Vec::new(),
            truncated_files: false,
        });
    }

    // Detect renames only when diffing the whole worktree — when `only_path`
    // is set, the diff contains at most one path so rename matching across
    // delete+add pairs can never match anything.
    if only_path.is_none() {
        let mut find_opts = git2::DiffFindOptions::new();
        find_opts.renames(true);
        diff.find_similar(Some(&mut find_opts))
            .map_err(|e| e.to_string())?;
    }

    let total_deltas = diff.deltas().len();
    let max_deltas = if only_path.is_none() {
        total_deltas.min(MAX_DIFF_FILES)
    } else {
        total_deltas
    };
    let truncated_files = only_path.is_none() && total_deltas > MAX_DIFF_FILES;
    let workdir = repo.workdir();

    let mut out = Vec::with_capacity(max_deltas);
    for idx in 0..max_deltas {
        if is_cancelled(cancel) {
            return Ok(WorktreeDiffResult {
                diffs: Vec::new(),
                truncated_files: false,
            });
        }
        let Some(delta) = diff.get_delta(idx) else {
            continue;
        };
        let raw_rel_path = delta.new_file().path().or_else(|| delta.old_file().path());
        let path = raw_rel_path
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let status = delta_status(delta.status());

        // Guard untracked files against reading huge or binary blobs whole
        // into memory inside `Patch::from_diff`.
        if delta.status() == git2::Delta::Untracked {
            if let (Some(wd), Some(rel)) = (workdir, raw_rel_path) {
                if let Some(early) = try_guard_untracked_file(wd, rel, &path, status) {
                    out.push(early);
                    continue;
                }
            }
        }

        // libgit2 only determines binary-ness once it actually reads the
        // file content, which happens lazily *inside* `git_patch_from_diff`
        // -- `delta.flags()` reads as plain text beforehand even for a
        // binary file. Build the patch first, then re-fetch the delta: the
        // diff's internal copy is updated in place by the patch call, so a
        // fresh `get_delta` (not the snapshot from before) is what actually
        // carries the `BINARY` flag. Never dump binary bytes into a UI
        // string.
        let patch = git2::Patch::from_diff(&diff, idx).map_err(|e| e.to_string())?;
        let is_binary = diff
            .get_delta(idx)
            .is_some_and(|d| d.flags().contains(git2::DiffFlags::BINARY));
        if is_binary {
            out.push(FileDiff {
                path,
                status,
                hunks: Vec::new(),
                binary: true,
                truncated: false,
            });
            continue;
        }
        let Some(patch) = patch else {
            // Not binary and no patch: nothing textual changed (e.g. a bare
            // mode change) -- an empty hunk list is the honest answer.
            out.push(FileDiff {
                path,
                status,
                hunks: Vec::new(),
                binary: false,
                truncated: false,
            });
            continue;
        };

        let mut hunks = Vec::new();
        let mut total_lines = 0usize;
        let mut truncated = false;
        for hunk_idx in 0..patch.num_hunks() {
            if is_cancelled(cancel) {
                return Ok(WorktreeDiffResult {
                    diffs: Vec::new(),
                    truncated_files: false,
                });
            }
            if truncated {
                break;
            }
            let (raw_hunk, _) = patch.hunk(hunk_idx).map_err(|e| e.to_string())?;
            let header = String::from_utf8_lossy(raw_hunk.header())
                .trim_end()
                .to_string();
            let line_count = patch
                .num_lines_in_hunk(hunk_idx)
                .map_err(|e| e.to_string())?;
            let mut lines = Vec::new();
            for line_idx in 0..line_count {
                if total_lines >= MAX_DIFF_LINES_PER_FILE {
                    truncated = true;
                    break;
                }
                let raw_line = patch
                    .line_in_hunk(hunk_idx, line_idx)
                    .map_err(|e| e.to_string())?;
                let kind = match raw_line.origin_value() {
                    git2::DiffLineType::Addition | git2::DiffLineType::AddEOFNL => {
                        DiffLineKind::Added
                    }
                    git2::DiffLineType::Deletion | git2::DiffLineType::DeleteEOFNL => {
                        DiffLineKind::Removed
                    }
                    _ => DiffLineKind::Context,
                };
                let text = String::from_utf8_lossy(raw_line.content())
                    .trim_end_matches('\n')
                    .to_string();
                lines.push(DiffLine {
                    kind,
                    text,
                    old_lineno: raw_line.old_lineno(),
                    new_lineno: raw_line.new_lineno(),
                });
                total_lines += 1;
            }
            if !lines.is_empty() {
                hunks.push(DiffHunk { header, lines });
            }
        }

        out.push(FileDiff {
            path,
            status,
            hunks,
            binary: false,
            truncated,
        });
    }

    Ok(WorktreeDiffResult {
        diffs: out,
        truncated_files,
    })
}

/// Map git2's delta status to our [`FileStatus`]. `Copied` folds into
/// `Added` (no dedicated variant); anything else unexpected in a diff of
/// changes (`Unmodified`/`Ignored`/`Unreadable`) degrades to `Modified`
/// rather than dropping the file from the result.
fn delta_status(status: git2::Delta) -> FileStatus {
    match status {
        git2::Delta::Added | git2::Delta::Copied => FileStatus::Added,
        git2::Delta::Untracked => FileStatus::Untracked,
        git2::Delta::Deleted => FileStatus::Deleted,
        git2::Delta::Renamed => FileStatus::Renamed,
        git2::Delta::Conflicted => FileStatus::Conflicted,
        _ => FileStatus::Modified,
    }
}

// ---------------------------------------------------------------------
// Fetch
// ---------------------------------------------------------------------

pub use wtm::commands::fetch::FetchOutcome;

/// Run `git fetch --prune` against `remote` (or the default remote when
/// `None`). Shared with the CLI and TUI via `wtm::commands::fetch`.
pub fn fetch(repo: &OpenRepo, remote: Option<&str>) -> Result<FetchOutcome, String> {
    wtm::commands::fetch::fetch(&repo.ctx, remote).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------
// Worktree activity age formatting
// ---------------------------------------------------------------------

/// Format `unix_secs` relative to `now`: "just now", "5m", "3h", "2d", "3w",
/// "5mo", "2y". Same thresholds and rounding as `detail_panel`'s (private)
/// `relative_time` — duplicated here rather than shared because that
/// formatter is private to its module and this crate has no shared
/// "formatting" module yet to hoist it into.
///
/// `now < unix_secs` (a future timestamp — clock skew, or a commit made on a
/// machine with a fast clock) is not special-cased: the elapsed time comes
/// out negative, which is less than every threshold below, so it falls into
/// the same "just now" bucket as a genuinely recent commit rather than
/// printing a negative duration or panicking.
pub fn relative_age(unix_secs: i64, now: i64) -> String {
    let delta = now.saturating_sub(unix_secs);
    if delta < 60 {
        return "just now".to_string();
    }

    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const WEEK: i64 = 7 * DAY;
    const MONTH: i64 = 30 * DAY;
    const YEAR: i64 = 365 * DAY;

    if delta < HOUR {
        format!("{}m", delta / MINUTE)
    } else if delta < DAY {
        format!("{}h", delta / HOUR)
    } else if delta < WEEK {
        format!("{}d", delta / DAY)
    } else if delta < MONTH {
        format!("{}w", delta / WEEK)
    } else if delta < YEAR {
        format!("{}mo", delta / MONTH)
    } else {
        format!("{}y", delta / YEAR)
    }
}

// ---------------------------------------------------------------------
// Run a command in a worktree
// ---------------------------------------------------------------------

/// One step of a [`run_command_streaming`] run, reported as it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEvent {
    Started {
        command: String,
    },
    /// One line of combined stdout/stderr, in arrival order. Interleaving
    /// between the two streams is best-effort (they're read on separate
    /// threads); ordering within a single stream is exact.
    Output {
        line: String,
    },
    Finished {
        success: bool,
        code: Option<i32>,
    },
}

/// Run `command` via `sh -c` with cwd = `worktree`, reporting each line of
/// output as it arrives instead of buffering until exit — the TUI does the
/// same thing for its `RunCommand` effect, just without streaming (it has a
/// terminal to inherit stdio into; the app doesn't). The shape here mirrors
/// `wtm::setup::run_streaming`'s own command runner: stdout and stderr are
/// each read on their own thread into one channel, and `stdin` is null so a
/// command that tries to prompt for input hits a closed pipe instead of
/// hanging forever waiting on a terminal that isn't there.
///
/// A non-zero exit is reported as `Finished { success: false, code }`, NOT
/// as `Err` — `Err` is reserved for "the command could not be started at
/// all" (e.g. `sh` itself is missing). Folding "ran and failed" into `Err`
/// would make a perfectly ordinary outcome — a failing test suite, a lint
/// error, a `grep` that found nothing — look identical to the app itself
/// being broken, to both callers matching on `Result` and to any
/// error-toast UI built on top of this.
pub fn run_command_streaming(
    worktree: &Path,
    command: &str,
    sink: &mut dyn FnMut(CommandEvent),
) -> Result<(), String> {
    wtm::platform::ensure_local(worktree).map_err(|e| e.to_string())?;
    sink(CommandEvent::Started {
        command: command.to_string(),
    });

    let mut child = wtm::platform::shell()
        .arg("-c")
        .arg(command)
        .current_dir(worktree)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("`{command}` could not be started: {e}"))?;

    let stdout = child.stdout.take().expect("stdout was piped at spawn");
    let stderr = child.stderr.take().expect("stderr was piped at spawn");
    let (tx, rx) = mpsc::channel::<String>();
    let tx_stderr = tx.clone();
    let stdout_reader = thread::spawn(move || wtm::setup::forward_lines(stdout, tx));
    let stderr_reader = thread::spawn(move || wtm::setup::forward_lines(stderr, tx_stderr));

    for line in rx {
        sink(CommandEvent::Output { line });
    }
    // Both reader threads have already dropped their `Sender` (the channel
    // just closed on its own), so they are done or finishing — this join is
    // not a stall.
    let _ = stdout_reader.join();
    let _ = stderr_reader.join();

    let status = child
        .wait()
        .map_err(|e| format!("`{command}` could not be waited on: {e}"))?;
    sink(CommandEvent::Finished {
        success: status.success(),
        code: status.code(),
    });
    Ok(())
}

// ---------------------------------------------------------------------
// Open the branch on its remote host
// ---------------------------------------------------------------------

/// A browsable URL for `branch` on the worktree's remote, served purely from
/// the cached remote URLs on [`OpenRepo`] (zero `git2::Repository::open` calls
/// on right-click or menu actions).
pub fn remote_branch_url(repo: &OpenRepo, branch: &str) -> Option<String> {
    repo.remote_branch_url(branch)
}

/// Pure core of [`remote_branch_url`]: given the raw remote URL (`None` when
/// there is no remote) and the branch name, produce a browsable URL.
/// Unit tested directly over a table of inputs since it needs no repository
/// at all.
#[cfg(test)]
fn build_remote_branch_url(raw_url: Option<&str>, branch: &str) -> Option<String> {
    let base = remote_url_to_https_base(raw_url?)?;
    Some(branch_url_for_host(&base, branch))
}

/// Convert an SSH or HTTPS git remote URL into an `https://host/owner/repo`
/// base (no trailing slash, no `.git` suffix). Handles the scp-like SSH form
/// (`git@github.com:owner/repo.git`), the explicit `ssh://` form
/// (`ssh://git@host/owner/repo.git`), and `https://`/`http://` forms.
/// `None` for anything else (e.g. a local filesystem path) — there is no
/// sane host to build a browsable URL from.
fn remote_url_to_https_base(url: &str) -> Option<String> {
    let url = url.trim();

    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let (host, path) = rest.split_once('/')?;
        return build_https_base(host, path);
    }
    if let Some(rest) = url.strip_prefix("ssh://") {
        let rest = rest
            .split_once('@')
            .map_or(rest, |(_, host_and_path)| host_and_path);
        let (host_and_port, path) = rest.split_once('/')?;
        let host = host_and_port
            .split_once(':')
            .map_or(host_and_port, |(h, _)| h);
        return build_https_base(host, path);
    }
    // scp-like syntax: `[user@]host:path`. Only treated as such when there's
    // no `/` before the `:` — otherwise an already-handled `scheme://` URL,
    // or some unrelated string with a colon in it, could be misread as this
    // form.
    let (user_host, path) = url.split_once(':')?;
    if user_host.contains('/') || path.is_empty() {
        return None;
    }
    let host = user_host.split_once('@').map_or(user_host, |(_, h)| h);
    build_https_base(host, path)
}

/// Join a host and a `owner/repo[.git]` path into an `https://` base,
/// stripping a trailing `.git` and any stray leading/trailing slashes.
/// `None` if either half is empty once trimmed.
fn build_https_base(host: &str, path: &str) -> Option<String> {
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("https://{host}/{path}"))
}

/// Append the host-appropriate branch path onto `base` (an
/// `https://host/owner/repo` URL from [`remote_url_to_https_base`]).
/// GitHub and GitLab both browse a branch at `/tree/<branch>`; Bitbucket at
/// `/src/<branch>`. Matching is by exact host, not a suffix/substring check,
/// so a self-hosted look-alike (e.g. `git.mycompany.com`) doesn't get
/// guessed into a GitLab-shaped link that might not exist there — it falls
/// back to `base` unchanged, which at least works.
fn branch_url_for_host(base: &str, branch: &str) -> String {
    let host = base
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next());
    let encoded_branch = encode_branch_path(branch);
    match host {
        Some("github.com") | Some("gitlab.com") => format!("{base}/tree/{encoded_branch}"),
        Some("bitbucket.org") => format!("{base}/src/{encoded_branch}"),
        _ => base.to_string(),
    }
}

/// Percent-encode `branch` for use as a URL path, one `/`-separated segment
/// at a time: the `/` itself is preserved as a path separator (a branch
/// like `feature/x` should still browse as two path segments, not one
/// encoded blob — GitHub/GitLab both resolve it that way), while everything
/// else outside the URL-safe unreserved set (letters, digits, `-`, `.`, `_`,
/// `~`) is percent-encoded — notably `+`, which some URL consumers would
/// otherwise decode as a space.
fn encode_branch_path(branch: &str) -> String {
    branch
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_path_segment(segment: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => write!(out, "%{byte:02X}").unwrap(),
        }
    }
    out
}

/// Open `url` in the system's default browser: `open <url>` on macOS,
/// `xdg-open <url>` on Linux, the default URL handler on Windows. Does not decide
/// *when* to open anything — launching a browser is a UI decision made on user
/// action, not something the data layer initiates on its own.
pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Not `explorer.exe <url>`: Explorer opens a folder instead of the
        // browser for some addresses with a query string.
        wtm::platform::command("rundll32.exe")
            .arg("url.dll,FileProtocolHandler")
            .arg(url)
            .spawn()
            .map(drop)
            .map_err(|e| format!("could not open the browser: {e}"))
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        let tool = "open";
        #[cfg(all(unix, not(target_os = "macos")))]
        let tool = "xdg-open";

        wtm::platform::command(tool)
            .arg(url)
            .status()
            .map_err(|e| format!("could not launch {tool}: {e}"))
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("{tool} exited with {status}"))
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- shared git fixture helper (same pattern as worktree.rs's tests) ----

    fn git(dir: &Path, args: &[&str]) {
        let out = wtm::platform::command("git")
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "wtm test")
            .env("GIT_AUTHOR_EMAIL", "wtm@example.invalid")
            .env("GIT_COMMITTER_NAME", "wtm test")
            .env("GIT_COMMITTER_EMAIL", "wtm@example.invalid")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("failed to run git");
        assert!(
            out.status.success(),
            "git {:?} failed:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git(dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "initial"]);
    }

    /// `main/` inside a fresh tmp dir, initialized as a repo with one commit.
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        init_repo(&main);
        (tmp, main)
    }

    /// An [`OpenRepo`] for `main`, with a default (not the host machine's
    /// real global) config — determinism matters more here than exercising
    /// `config::load`, which has its own tests.
    fn test_repo(main: &Path) -> OpenRepo {
        let ctx = repo::discover(Some(main)).unwrap();
        OpenRepo::from_ctx_and_config(ctx, Config::default())
    }

    // ---------------- reveal_in_finder ----------------

    #[test]
    fn existing_ancestor_of_a_dir_is_itself() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert_eq!(
            existing_ancestor(tmp.path()),
            Some(tmp.path().to_path_buf())
        );
    }

    #[test]
    fn existing_ancestor_of_a_file_is_itself() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(existing_ancestor(&file), Some(file));
    }

    #[test]
    fn existing_ancestor_of_missing_file_is_its_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist.toml");
        assert_eq!(existing_ancestor(&missing), Some(tmp.path().to_path_buf()));
    }

    #[test]
    fn existing_ancestor_none_when_all_ancestors_missing() {
        let path = Path::new("definitely/does/not/exist/anywhere/at/all");
        assert_eq!(existing_ancestor(path), None);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn xdg_open_fallback_target_is_the_dir_itself_for_a_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert_eq!(xdg_open_fallback_target(tmp.path()), tmp.path());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn xdg_open_fallback_target_is_the_parent_for_a_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(xdg_open_fallback_target(&file), tmp.path());
    }

    // ---------------- open_in_terminal (Linux) ----------------

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn terminal_args_uses_equals_form_for_gnome_terminal_and_foot() {
        let path = Path::new("/repo/wt");
        assert_eq!(
            terminal_args("gnome-terminal", path),
            vec![std::ffi::OsString::from("--working-directory=/repo/wt")]
        );
        assert_eq!(
            terminal_args("foot", path),
            vec![std::ffi::OsString::from("--working-directory=/repo/wt")]
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn terminal_args_uses_separate_flag_and_value_for_konsole_alacritty_kitty() {
        let path = Path::new("/repo/wt");
        assert_eq!(
            terminal_args("konsole", path),
            vec![
                std::ffi::OsString::from("--workdir"),
                std::ffi::OsString::from("/repo/wt")
            ]
        );
        assert_eq!(
            terminal_args("alacritty", path),
            vec![
                std::ffi::OsString::from("--working-directory"),
                std::ffi::OsString::from("/repo/wt")
            ]
        );
        assert_eq!(
            terminal_args("kitty", path),
            vec![
                std::ffi::OsString::from("--directory"),
                std::ffi::OsString::from("/repo/wt")
            ]
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn terminal_args_wezterm_uses_start_cwd_subcommand() {
        let path = Path::new("/repo/wt");
        assert_eq!(
            terminal_args("wezterm", path),
            vec![
                std::ffi::OsString::from("start"),
                std::ffi::OsString::from("--cwd"),
                std::ffi::OsString::from("/repo/wt")
            ]
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn terminal_args_xterm_and_x_terminal_emulator_rely_on_inherited_cwd() {
        let path = Path::new("/repo/wt");
        assert!(terminal_args("xterm", path).is_empty());
        assert!(terminal_args("x-terminal-emulator", path).is_empty());
        // An unrecognized name (e.g. a custom $WTM_TERMINAL) degrades the
        // same way rather than guessing at flags it might not support.
        assert!(terminal_args("some-custom-term", path).is_empty());
    }

    /// Worktrees registered on another OS must never be opened, browsed, or
    /// diffed (Windows would resolve `/home/me/wt` to an unrelated `C:\home\me\wt`).
    #[test]
    fn worktrees_from_another_system_are_never_opened_or_inspected() {
        let (_tmp, foreign_str, reason) = if cfg!(windows) {
            let (tmp, main) = fixture();
            let canon = wtm::platform::canonicalize(&main).unwrap();
            let s = canon.to_string_lossy();
            let foreign = s.get(2..).unwrap().replace('\\', "/");
            (Some(tmp), foreign, "created on Linux or WSL")
        } else {
            (None, "C:/Users/me/wt".to_string(), "created on Windows")
        };
        let path = Path::new(&foreign_str);
        let mut events = 0;
        let empty = HashMap::new();
        for result in [
            reveal_in_finder(path),
            open_in_terminal(path, None),
            run_command_streaming(path, "exit 0", &mut |_| events += 1),
            worktree_file_statuses(path).map(drop),
            list_files_with_statuses(path, Path::new(""), &empty).map(drop),
            list_dirs_batch(path, &[PathBuf::new()], None).map(drop),
            worktree_diff_cancellable(path, None).map(drop),
            file_diff_cancellable(path, Path::new("README.md"), None).map(drop),
        ] {
            let error = result.unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        assert!(worktree_details_with_known_dirty(path, Some(0)).is_none());
        assert!(worktree_details_with_known_dirty(path, None).is_none());
        assert_eq!(events, 0, "the command must not start");
    }

    #[cfg(windows)]
    #[test]
    fn windows_terminal_args_point_each_terminal_at_the_worktree() {
        let path = Path::new(r"C:\repo with space\wt");
        let os = std::ffi::OsString::from;
        assert_eq!(
            terminal_args("wt", path),
            vec![os("-d"), os(r"C:\repo with space\wt")]
        );
        assert_eq!(
            terminal_args("wezterm", path),
            vec![os("start"), os("--cwd"), os(r"C:\repo with space\wt")]
        );
        assert_eq!(
            terminal_args("alacritty", path),
            vec![os("--working-directory"), os(r"C:\repo with space\wt")]
        );
        assert_eq!(
            terminal_args("git-bash", path),
            vec![os(r"--cd=C:\repo with space\wt")]
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_console_shells_take_no_arguments() {
        // They open in the working directory `spawn_terminal` sets instead.
        let path = Path::new(r"C:\repo");
        for shell in ["pwsh", "powershell", "cmd"] {
            assert!(terminal_args(shell, path).is_empty(), "{shell}");
        }
    }

    #[test]
    fn effective_terminal_prefers_explicit_pref() {
        assert_eq!(effective_terminal(Some("iTerm")), "iTerm");
    }

    #[test]
    fn effective_terminal_falls_back_to_a_default_when_pref_is_empty() {
        // Exact value depends on $WTM_TERMINAL and, on Linux, on what's
        // installed -- just assert it never comes back empty.
        assert!(!effective_terminal(None).is_empty());
        assert!(!effective_terminal(Some("")).is_empty());
    }

    // ---------------- list_refs ordering ----------------

    fn raw_local(name: &str) -> RawRef {
        RawRef {
            name: name.to_string(),
            remote: None,
            subject: None,
            short_id: None,
        }
    }

    fn raw_remote(remote: &str, short: &str) -> RawRef {
        RawRef {
            name: format!("{remote}/{short}"),
            remote: Some(remote.to_string()),
            subject: None,
            short_id: None,
        }
    }

    #[test]
    fn orders_current_default_locals_then_remotes() {
        let refs = vec![
            raw_local("zeta"),
            raw_local("alpha"),
            raw_local("beta"),
            raw_remote("origin", "main"),
            raw_remote("origin", "zeta"),
        ];
        let elsewhere = HashSet::new();
        let out = assemble_ref_order(refs, Some("beta"), &elsewhere, None);

        let names: Vec<&str> = out.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "beta",
                "HEAD",
                "alpha",
                "zeta",
                "origin/main",
                "origin/zeta"
            ]
        );
        assert_eq!(out[0].kind, RefKind::Current);
        assert_eq!(out[1].kind, RefKind::Default);
        assert_eq!(out[2].kind, RefKind::Local);
        assert_eq!(out[3].kind, RefKind::Local);
        assert_eq!(
            out[4].kind,
            RefKind::Remote {
                remote: "origin".to_string()
            }
        );
    }

    #[test]
    fn default_promotes_existing_local_branch_instead_of_duplicating() {
        let refs = vec![raw_local("main"), raw_local("feature")];
        let elsewhere = HashSet::new();
        let out = assemble_ref_order(refs, None, &elsewhere, Some("main"));

        assert_eq!(out.len(), 2, "no separate synthetic HEAD entry: {out:?}");
        assert_eq!(out[0].name, "main");
        assert_eq!(out[0].kind, RefKind::Default);
        assert_eq!(out[1].name, "feature");
        assert_eq!(out[1].kind, RefKind::Local);
    }

    #[test]
    fn default_promotes_existing_remote_branch_instead_of_duplicating() {
        let refs = vec![raw_local("feature"), raw_remote("origin", "main")];
        let elsewhere = HashSet::new();
        let out = assemble_ref_order(refs, None, &elsewhere, Some("origin/main"));

        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "origin/main");
        assert_eq!(out[0].kind, RefKind::Default);
        assert_eq!(out[1].name, "feature");
        assert_eq!(out[1].kind, RefKind::Local);
    }

    #[test]
    fn current_equal_to_default_yields_one_entry_not_two() {
        let refs = vec![raw_local("main")];
        let elsewhere = HashSet::new();
        let out = assemble_ref_order(refs, Some("main"), &elsewhere, Some("main"));

        assert_eq!(out.len(), 1, "expected one row, not a duplicate: {out:?}");
        assert_eq!(out[0].kind, RefKind::Current);
    }

    #[test]
    fn worktree_kind_for_branch_checked_out_elsewhere() {
        let refs = vec![raw_local("main"), raw_local("feature")];
        let mut elsewhere = HashSet::new();
        elsewhere.insert("feature".to_string());
        let out = assemble_ref_order(refs, Some("main"), &elsewhere, None);

        assert_eq!(out[0].name, "main");
        assert_eq!(out[0].kind, RefKind::Current);
        assert_eq!(out[1].name, "HEAD");
        assert_eq!(out[1].kind, RefKind::Default);
        assert_eq!(out[2].name, "feature");
        assert_eq!(out[2].kind, RefKind::Worktree);
    }

    #[test]
    fn list_refs_end_to_end_against_a_real_repo() {
        let (_tmp, main) = fixture();
        git(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&main, &["branch", "feature"]);

        let repo = test_repo(&main);
        let refs = list_refs(&repo, Some(&main)).unwrap();

        let current = refs.iter().find(|r| r.name == "main").unwrap();
        assert_eq!(current.kind, RefKind::Current);
        assert!(current.subject.is_some());

        let feature = refs.iter().find(|r| r.name == "feature").unwrap();
        assert_eq!(feature.kind, RefKind::Local);

        let remote = refs.iter().find(|r| r.name == "origin/main").unwrap();
        assert_eq!(
            remote.kind,
            RefKind::Default,
            "with no default_base configured, new branches start here"
        );
        assert!(!refs.iter().any(|r| r.name == "HEAD"));
    }

    #[test]
    fn list_branches_remote_only_keeps_the_tracking_ref_as_from_remote() {
        let (_tmp, main) = fixture();
        git(
            &main,
            &["update-ref", "refs/remotes/origin/only-remote", "HEAD"],
        );
        let repo = test_repo(&main);
        let branches = list_branches(&repo).unwrap();
        let remote = branches
            .iter()
            .find(|b| b.name == "only-remote")
            .expect("remote-only branch must appear under its short name");
        assert_eq!(
            remote.from_remote.as_deref(),
            Some("origin/only-remote"),
            "picking this row must create from the remote-tracking ref, not default_base"
        );
        assert!(!remote.is_checked_out);
        let main_row = branches
            .iter()
            .find(|b| b.name == "main")
            .expect("local main must still be listed");
        assert_eq!(main_row.from_remote, None);
    }

    // ---------------- list_files ----------------

    #[test]
    fn escapes_worktree_rejects_any_parent_dir_component() {
        assert!(escapes_worktree(Path::new("../etc")));
        assert!(escapes_worktree(Path::new("a/../../b")));
        assert!(!escapes_worktree(Path::new("a/b")));
        assert!(!escapes_worktree(Path::new("")));
    }

    fn file_entry(name: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            rel_path: PathBuf::from(name),
            is_dir,
            status: None,
        }
    }

    #[test]
    fn sort_file_entries_puts_dirs_first_case_insensitively() {
        let mut entries = vec![
            file_entry("zeta.txt", false),
            file_entry("Banana", true),
            file_entry("apple.txt", false),
            file_entry("alpha", true),
        ];
        sort_file_entries(&mut entries);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "Banana", "apple.txt", "zeta.txt"]);
    }

    #[test]
    fn list_files_rejects_escaping_rel_dir() {
        let (_tmp, main) = fixture();
        let err = list_files(&main, Path::new("../escape")).unwrap_err();
        assert!(err.contains("escapes"), "{err}");
    }

    #[test]
    fn list_files_respects_gitignore_and_attaches_status() {
        let (_tmp, main) = fixture();

        std::fs::write(main.join(".gitignore"), "target/\nignored.txt\n").unwrap();
        git(&main, &["add", ".gitignore"]);
        git(&main, &["commit", "-m", "gitignore"]);

        std::fs::create_dir(main.join("target")).unwrap();
        std::fs::write(main.join("target").join("build.o"), "x").unwrap();
        std::fs::write(main.join("ignored.txt"), "x").unwrap();
        std::fs::write(main.join("new.txt"), "x").unwrap();
        std::fs::create_dir(main.join("src")).unwrap();
        std::fs::write(main.join("src").join("lib.rs"), "fn a() {}\n").unwrap();
        std::fs::write(main.join("README.md"), "changed\n").unwrap();

        let entries = list_files(&main, Path::new("")).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(
            !names.contains(&"target"),
            "gitignored dir must not be listed: {names:?}"
        );
        assert!(
            !names.contains(&"ignored.txt"),
            "gitignored file must not be listed: {names:?}"
        );
        assert!(names.contains(&"src"));
        assert!(names.contains(&"new.txt"));

        let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
        assert_eq!(readme.status, Some(FileStatus::Modified));
        let new_file = entries.iter().find(|e| e.name == "new.txt").unwrap();
        assert_eq!(new_file.status, Some(FileStatus::Untracked));
        let src = entries.iter().find(|e| e.name == "src").unwrap();
        assert_eq!(
            src.status,
            Some(FileStatus::Untracked),
            "an untracked directory is one git2 status entry ending in '/', \
             and must still badge as Untracked"
        );

        // Directories sort before files.
        let src_pos = entries.iter().position(|e| e.name == "src").unwrap();
        let new_pos = entries.iter().position(|e| e.name == "new.txt").unwrap();
        assert!(src_pos < new_pos);
    }

    // ---------------- worktree_diff / file_diff ----------------

    #[test]
    fn worktree_diff_reports_hunks_with_line_numbers() {
        let (_tmp, main) = fixture();
        std::fs::write(main.join("README.md"), "hello\nworld\n").unwrap();

        let diffs = worktree_diff(&main).unwrap();
        let readme = diffs.iter().find(|d| d.path == "README.md").unwrap();
        assert_eq!(readme.status, FileStatus::Modified);
        assert!(!readme.binary);
        assert_eq!(readme.hunks.len(), 1);

        let added: Vec<&DiffLine> = readme.hunks[0]
            .lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Added)
            .collect();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].text, "world");
        assert_eq!(added[0].new_lineno, Some(2));
        assert_eq!(added[0].old_lineno, None);
    }

    #[test]
    fn worktree_diff_shows_untracked_file_as_all_added() {
        let (_tmp, main) = fixture();
        std::fs::write(main.join("new.txt"), "one\ntwo\n").unwrap();

        let diffs = worktree_diff(&main).unwrap();
        let new_file = diffs.iter().find(|d| d.path == "new.txt").unwrap();
        assert_eq!(new_file.status, FileStatus::Untracked);
        assert!(!new_file.hunks.is_empty());
        assert!(new_file
            .hunks
            .iter()
            .all(|h| h.lines.iter().all(|l| l.kind == DiffLineKind::Added)));
    }

    #[test]
    fn worktree_diff_marks_binary_files_without_hunks() {
        let (_tmp, main) = fixture();
        std::fs::write(main.join("bin.dat"), [0u8, 159, 146, 150, 0, 1, 2, 3]).unwrap();

        let diffs = worktree_diff(&main).unwrap();
        let bin = diffs.iter().find(|d| d.path == "bin.dat").unwrap();
        assert!(bin.binary);
        assert!(bin.hunks.is_empty());
    }

    #[test]
    fn file_diff_restricts_to_one_file() {
        let (_tmp, main) = fixture();
        std::fs::write(main.join("README.md"), "hello\nworld\n").unwrap();
        std::fs::write(main.join("other.txt"), "x").unwrap();

        let diff = file_diff(&main, Path::new("README.md")).unwrap().unwrap();
        assert_eq!(diff.path, "README.md");

        assert!(file_diff(&main, Path::new("does-not-exist.txt"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn file_diff_rejects_escaping_rel_path() {
        let (_tmp, main) = fixture();
        let err = file_diff(&main, Path::new("../escape.txt")).unwrap_err();
        assert!(err.contains("escapes"), "{err}");
    }

    #[test]
    fn worktree_diff_truncates_huge_files() {
        let (_tmp, main) = fixture();
        let big: String = (0..3000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(main.join("big.txt"), big).unwrap();

        let diffs = worktree_diff(&main).unwrap();
        let big_file = diffs.iter().find(|d| d.path == "big.txt").unwrap();
        assert!(big_file.truncated);
        let total_lines: usize = big_file.hunks.iter().map(|h| h.lines.len()).sum();
        assert_eq!(total_lines, MAX_DIFF_LINES_PER_FILE);
    }

    // ---------------- head_time / relative_age ----------------

    #[test]
    fn list_worktrees_populates_head_time_without_separate_activity_scan() {
        let (_tmp, main) = fixture();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let repo = test_repo(&main);
        let rows = list_worktrees(&repo, false).unwrap();
        assert_eq!(rows.len(), 1);
        let commit_time = rows[0]
            .head_time
            .expect("list_worktrees must populate head_time directly");
        assert!(
            (now - commit_time).abs() < 300,
            "commit_time={commit_time} now={now}"
        );
    }

    #[test]
    fn unified_create_dialog_refs_matches_list_branches_and_list_refs() {
        let (tmp, main) = fixture();
        git(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(
            &main,
            &["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
        );
        git(&main, &["branch", "local-unused"]);
        let linked = tmp.path().join("linked-wt");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "linked-branch",
                linked.to_str().unwrap(),
            ],
        );

        let repo = test_repo(&main);
        let checked_out = HashSet::from(["main".to_string(), "linked-branch".to_string()]);
        let unified = list_create_dialog_refs(&repo, &checked_out, Some("main")).unwrap();
        let legacy_branches = list_branches(&repo).unwrap();
        let legacy_refs = list_refs(&repo, Some(&main)).unwrap();

        let unified_branch_tuples: Vec<_> = unified
            .branches
            .iter()
            .map(|b| (&b.name, &b.from_remote, b.is_checked_out, b.upstream_gone))
            .collect();
        let legacy_branch_tuples: Vec<_> = legacy_branches
            .iter()
            .map(|b| (&b.name, &b.from_remote, b.is_checked_out, b.upstream_gone))
            .collect();
        assert_eq!(unified_branch_tuples, legacy_branch_tuples);
        assert_eq!(unified.base_refs, legacy_refs);
    }

    #[test]
    fn worktree_diff_cancellable_aborts_immediately_when_token_bumped() {
        let (_tmp, main) = fixture();
        std::fs::write(main.join("README.md"), "hello\nworld\n").unwrap();
        let token = AtomicU64::new(1);
        token.store(2, Ordering::Relaxed);
        let res = worktree_diff_cancellable(&main, Some((&token, 1))).unwrap();
        assert!(res.diffs.is_empty());
    }

    #[test]
    fn worktree_diff_guards_huge_untracked_text_and_binary_files() {
        let (_tmp, main) = fixture();
        // > 2 MiB untracked text file -> bounded preview, truncated = true
        let line = "a".repeat(200) + "\n";
        let huge_text = line.repeat(12_000); // ~2.4 MiB
        std::fs::write(main.join("huge.txt"), huge_text).unwrap();
        // > 2 MiB untracked binary file -> binary = true, empty hunks
        let mut huge_bin = vec![0u8; 2_500_000];
        huge_bin[0] = b'P';
        huge_bin[1] = 0;
        std::fs::write(main.join("huge.bin"), huge_bin).unwrap();

        let diffs = worktree_diff(&main).unwrap();
        let txt = diffs.iter().find(|d| d.path == "huge.txt").unwrap();
        assert!(!txt.binary);
        assert!(txt.truncated);
        assert!(!txt.hunks.is_empty());

        let bin = diffs.iter().find(|d| d.path == "huge.bin").unwrap();
        assert!(bin.binary);
        assert!(bin.hunks.is_empty());
    }

    #[test]
    fn worktree_details_with_known_dirty_skips_status_and_uses_given_count() {
        let (_tmp, main) = fixture();
        // Even with no dirty files on disk, known_dirty_count is trusted directly.
        let details = worktree_details_with_known_dirty(&main, Some(42)).unwrap();
        assert_eq!(details.dirty_total, Some(42));
        assert!(details.dirty_files.is_empty());
        assert!(!details.commits.is_empty());
    }

    #[test]
    fn worktree_details_with_known_dirty_cancellable_aborts_when_token_bumped() {
        let (_tmp, main) = fixture();
        std::fs::write(main.join("dirty.txt"), "changed\n").unwrap();
        let token = AtomicU64::new(1);
        let uncancelled =
            worktree_details_with_known_dirty_cancellable(&main, None, Some((&token, 1))).unwrap();
        assert_eq!(uncancelled.dirty_total, Some(1));
        assert_eq!(uncancelled.dirty_files, vec!["dirty.txt".to_string()]);

        token.store(2, Ordering::Relaxed);
        assert!(
            worktree_details_with_known_dirty_cancellable(&main, None, Some((&token, 1))).is_none(),
            "a bumped cancellation token must abort worktree_details before running git2"
        );
    }

    #[test]
    fn prune_candidates_excludes_locked_worktrees() {
        let (_tmp, main) = fixture();
        let repo = test_repo(&main);
        let locked = |name: &str, missing: bool, merged: bool, gone: bool| WorktreeInfo {
            name: name.to_string(),
            path: main.join(name),
            branch: Some(name.to_string()),
            head: None,
            is_main: false,
            is_missing: missing,
            is_locked: true,
            lock_reason: Some("keep".to_string()),
            head_time: None,
            is_prunable: false,
            status: Some(wtm::model::WorktreeStatus {
                merged,
                upstream_gone: gone,
                unique_commits: Some(0),
                ..Default::default()
            }),
        };
        let rows = vec![
            locked("locked-missing", true, false, false),
            locked("locked-merged", false, true, false),
            locked("locked-gone", false, false, true),
        ];
        assert!(
            prune_candidates(&repo, &rows, true, true, true).is_empty(),
            "locked worktrees cannot be removed even with --force"
        );
    }

    #[test]
    fn list_dirs_batch_reuses_single_status_map_across_multiple_dirs() {
        let (_tmp, main) = fixture();
        std::fs::create_dir_all(main.join("a")).unwrap();
        std::fs::create_dir_all(main.join("b")).unwrap();
        std::fs::write(main.join("a/one.txt"), "1\n").unwrap();
        std::fs::write(main.join("b/two.txt"), "2\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-m", "dirs"]);
        std::fs::write(main.join("a/one.txt"), "changed\n").unwrap();

        let DirBatchResult { statuses, listings } =
            list_dirs_batch(&main, &[PathBuf::new(), PathBuf::from("a")], None).unwrap();
        assert_eq!(statuses.get("a/one.txt"), Some(&FileStatus::Modified));
        assert_eq!(listings.len(), 2);

        // Reuse the cached status map for dir "b" without re-scanning status.
        let b_entries = list_files_with_statuses(&main, Path::new("b"), &statuses).unwrap();
        assert_eq!(b_entries.len(), 1);
        assert_eq!(b_entries[0].name, "two.txt");
        assert_eq!(b_entries[0].status, None);
    }

    const NOW: i64 = 1_700_000_000;

    #[test]
    fn relative_age_zero_delta_is_just_now() {
        assert_eq!(relative_age(NOW, NOW), "just now");
    }

    #[test]
    fn relative_age_future_timestamp_clamps_to_just_now() {
        // Clock skew: the commit's timestamp is ahead of `now`. Must not
        // panic or print a negative duration.
        assert_eq!(relative_age(NOW + 3600, NOW), "just now");
        assert_eq!(relative_age(i64::MAX, NOW), "just now");
    }

    #[test]
    fn relative_age_seconds_are_just_now() {
        assert_eq!(relative_age(NOW - 1, NOW), "just now");
        assert_eq!(relative_age(NOW - 59, NOW), "just now");
    }

    #[test]
    fn relative_age_minute_boundary() {
        assert_eq!(relative_age(NOW - 60, NOW), "1m");
        assert_eq!(relative_age(NOW - 3599, NOW), "59m");
    }

    #[test]
    fn relative_age_hour_boundary() {
        assert_eq!(relative_age(NOW - 3600, NOW), "1h");
        assert_eq!(relative_age(NOW - 86399, NOW), "23h");
    }

    #[test]
    fn relative_age_day_boundary() {
        assert_eq!(relative_age(NOW - 86400, NOW), "1d");
        assert_eq!(relative_age(NOW - (7 * 86400 - 1), NOW), "6d");
    }

    #[test]
    fn relative_age_week_boundary() {
        assert_eq!(relative_age(NOW - 7 * 86400, NOW), "1w");
        assert_eq!(relative_age(NOW - (30 * 86400 - 1), NOW), "4w");
    }

    #[test]
    fn relative_age_month_boundary() {
        assert_eq!(relative_age(NOW - 30 * 86400, NOW), "1mo");
        assert_eq!(relative_age(NOW - (365 * 86400 - 1), NOW), "12mo");
    }

    #[test]
    fn relative_age_year_boundary() {
        assert_eq!(relative_age(NOW - 365 * 86400, NOW), "1y");
        assert_eq!(relative_age(NOW - 2 * 365 * 86400, NOW), "2y");
    }

    // ---------------- run_command_streaming ----------------

    #[test]
    fn run_command_streaming_reports_output_and_success() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut events = Vec::new();
        run_command_streaming(tmp.path(), "printf 'hello\\n'", &mut |e| events.push(e)).unwrap();

        assert_eq!(
            events,
            vec![
                CommandEvent::Started {
                    command: "printf 'hello\\n'".to_string()
                },
                CommandEvent::Output {
                    line: "hello".to_string()
                },
                CommandEvent::Finished {
                    success: true,
                    code: Some(0),
                },
            ]
        );
    }

    #[test]
    fn run_command_streaming_reports_nonzero_exit_as_finished_not_err() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut events = Vec::new();
        run_command_streaming(tmp.path(), "echo hello && exit 3", &mut |e| events.push(e))
            .expect("a failing command is not an Err — only a failed spawn is");

        assert_eq!(
            events,
            vec![
                CommandEvent::Started {
                    command: "echo hello && exit 3".to_string()
                },
                CommandEvent::Output {
                    line: "hello".to_string()
                },
                CommandEvent::Finished {
                    success: false,
                    code: Some(3),
                },
            ]
        );
    }

    #[test]
    fn run_command_streaming_runs_in_the_given_cwd() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("marker.txt"), "x").unwrap();
        let mut events = Vec::new();
        run_command_streaming(tmp.path(), "ls marker.txt", &mut |e| events.push(e)).unwrap();

        assert!(events
            .iter()
            .any(|e| matches!(e, CommandEvent::Output { line } if line == "marker.txt")));
    }

    // ---------------- remote_branch_url ----------------

    #[test]
    fn build_remote_branch_url_over_a_table_of_inputs() {
        let cases: &[(Option<&str>, &str, Option<&str>)] = &[
            // scp-like SSH form.
            (
                Some("git@github.com:owner/repo.git"),
                "main",
                Some("https://github.com/owner/repo/tree/main"),
            ),
            // explicit ssh:// form.
            (
                Some("ssh://git@github.com/owner/repo.git"),
                "main",
                Some("https://github.com/owner/repo/tree/main"),
            ),
            // https with .git suffix.
            (
                Some("https://github.com/owner/repo.git"),
                "main",
                Some("https://github.com/owner/repo/tree/main"),
            ),
            // https without .git suffix.
            (
                Some("https://github.com/owner/repo"),
                "main",
                Some("https://github.com/owner/repo/tree/main"),
            ),
            // gitlab.com uses /tree/ too.
            (
                Some("git@gitlab.com:owner/repo.git"),
                "main",
                Some("https://gitlab.com/owner/repo/tree/main"),
            ),
            // bitbucket uses /src/.
            (
                Some("git@bitbucket.org:owner/repo.git"),
                "main",
                Some("https://bitbucket.org/owner/repo/src/main"),
            ),
            // self-hosted / unrecognized host -> base URL, no guessed path.
            (
                Some("git@git.mycompany.internal:team/proj.git"),
                "main",
                Some("https://git.mycompany.internal/team/proj"),
            ),
            // branch containing a slash and a `+` -> percent-encoded per
            // segment, slash preserved as a path separator.
            (
                Some("https://github.com/owner/repo.git"),
                "feature/a+b",
                Some("https://github.com/owner/repo/tree/feature/a%2Bb"),
            ),
            // no remote at all.
            (None, "main", None),
            // not a recognized SSH/HTTPS shape.
            (Some("/local/path/to/repo"), "main", None),
        ];

        for (raw_url, branch, expected) in cases {
            let actual = build_remote_branch_url(*raw_url, branch);
            assert_eq!(
                actual.as_deref(),
                *expected,
                "raw_url={raw_url:?} branch={branch}"
            );
        }
    }

    #[test]
    fn remote_branch_url_against_a_real_repo() {
        let (_tmp, main) = fixture();
        git(
            &main,
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:codenameakshay/wtm-manager.git",
            ],
        );

        let repo = test_repo(&main);
        let url = remote_branch_url(&repo, "main").unwrap();
        assert_eq!(
            url,
            "https://github.com/codenameakshay/wtm-manager/tree/main"
        );
    }

    #[test]
    fn list_create_dialog_refs_splits_remote_names_with_slashes() {
        let (tmp, main) = fixture();
        let bare = tmp.path().join("corp.git");
        std::fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]);
        git(
            &main,
            &["remote", "add", "corp/origin", bare.to_str().unwrap()],
        );
        git(&main, &["checkout", "-b", "fix/pay"]);
        std::fs::write(main.join("pay.txt"), "pay\n").unwrap();
        git(&main, &["add", "pay.txt"]);
        git(&main, &["commit", "-m", "pay"]);
        git(&main, &["push", "corp/origin", "main", "fix/pay"]);
        git(&main, &["remote", "set-head", "corp/origin", "main"]);
        git(&main, &["checkout", "main"]);
        git(&main, &["branch", "-D", "fix/pay"]);

        let repo = test_repo(&main);
        let checked_out = HashSet::from(["main".to_string()]);
        let refs = list_create_dialog_refs(&repo, &checked_out, Some("main")).unwrap();

        let pay = refs
            .branches
            .iter()
            .find(|b| b.from_remote.as_deref() == Some("corp/origin/fix/pay"))
            .expect("slashed remote branch must be listed");
        assert_eq!(pay.name, "fix/pay");
        assert!(
            !refs.branches.iter().any(|b| b.name.ends_with("HEAD")),
            "symbolic remote HEAD must be skipped even for slashed remotes: {:?}",
            refs.branches
        );
        let base_pay = refs
            .base_refs
            .iter()
            .find(|r| r.name == "corp/origin/fix/pay")
            .expect("base_refs must include corp/origin/fix/pay");
        assert_eq!(
            base_pay.kind,
            RefKind::Remote {
                remote: "corp/origin".to_string()
            }
        );
    }
}
