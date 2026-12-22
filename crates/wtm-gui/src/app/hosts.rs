//! Remote hosts: the sidebar's Hosts section, the pane that lists a host's
//! repositories and worktrees with their disk usage (shown in place of the
//! worktree list), and the Add Host and removal confirmation modals.
//!
//! Every host operation is one blocking ssh round trip in `wtm::remote`, so
//! all of them run on the background executor. A shown host and an open
//! repository are mutually exclusive: `select_host` closes the repository,
//! and `begin_activate_repo` closes the host. Scans share `generation` with
//! repository listings, so switching either way drops the other's
//! in-flight results.

use std::ffi::OsString;
use std::io::Write;
use std::process::Stdio;

use wtm::commands::prune;
use wtm::remote::{RemoteRepo, RemoveOutcome};

use super::chrome::{LIST_MAX_WIDTH, ROW_CHECKBOX_SIZE, SIDEBAR_PATH_MAX_CHARS};
use super::dialog_forms::{destructive_count_line, labeled_field, uncommitted_changes_warning};
use super::*;
use crate::detail_panel::{truncate_path_tail, truncate_tail};

/// One flattened, fixed-height row (`theme::LIST_ROW_PITCH`) in the
/// virtualized Remote Host pane's `uniform_list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostDisplayRow {
    RepoHeader {
        repo_ix: usize,
    },
    Worktree {
        repo_ix: usize,
        wt_ix: usize,
        row_ix: usize,
    },
}

/// Pre-flatten `repos` into one contiguous `Vec<HostDisplayRow>` so scrolling
/// or toggling selection never rebuilds an unvirtualized DOM tree over all
/// remote repositories and worktrees.
fn flatten_host_repos(repos: &[RemoteRepo]) -> Vec<HostDisplayRow> {
    let total: usize = repos.iter().map(|r| 1 + r.worktrees.len()).sum();
    let mut out = Vec::with_capacity(total);
    let mut row_ix = 0usize;
    for (repo_ix, repo) in repos.iter().enumerate() {
        out.push(HostDisplayRow::RepoHeader { repo_ix });
        for wt_ix in 0..repo.worktrees.len() {
            out.push(HostDisplayRow::Worktree {
                repo_ix,
                wt_ix,
                row_ix,
            });
            row_ix += 1;
        }
    }
    out
}

/// Cached last scan for one remote host so switching away and back is instant
/// (0ms) without re-running a 20–40s SSH scan.
#[derive(Clone)]
pub(super) struct CachedHostScan {
    pub(super) host: Host,
    pub(super) repos: Vec<RemoteRepo>,
    pub(super) sized: bool,
}

/// A host shown in place of the worktree list.
pub(super) struct HostView {
    pub(super) host: Host,
    /// `None` until the first scan lands.
    pub(super) repos: Option<Vec<RemoteRepo>>,
    /// Cached flattened display rows for `repos`, rebuilt only when `repos`
    /// changes in `apply_scan`.
    pub(super) display_rows: Vec<HostDisplayRow>,
    /// The latest listing came from the sized pass.
    pub(super) sized: bool,
    pub(super) scanning: bool,
    pub(super) error: Option<String>,
    /// Selected worktrees by path, so a rescan's new order keeps them.
    pub(super) selected: BTreeSet<PathBuf>,
    scroll: UniformListScrollHandle,
}

impl HostView {
    fn new(host: Host) -> Self {
        Self {
            host,
            repos: None,
            display_rows: Vec::new(),
            sized: false,
            scanning: false,
            error: None,
            selected: BTreeSet::new(),
            scroll: UniformListScrollHandle::new(),
        }
    }

    fn from_cached(cached: &CachedHostScan) -> Self {
        Self {
            host: cached.host.clone(),
            display_rows: flatten_host_repos(&cached.repos),
            repos: Some(cached.repos.clone()),
            sized: cached.sized,
            scanning: false,
            error: None,
            selected: BTreeSet::new(),
            scroll: UniformListScrollHandle::new(),
        }
    }
}

/// The host modals. Its own field beside `dialog`, like `run_command`.
pub(super) enum HostDialog {
    Add(AddHostState),
    Confirm(HostConfirmState),
}

pub(super) struct AddHostState {
    pub(super) name: Entity<TextInput>,
    pub(super) destination: Entity<TextInput>,
    pub(super) roots: Entity<TextInput>,
    pub(super) error: Option<String>,
    _subs: Vec<Subscription>,
}

impl AddHostState {
    fn new(window: &mut Window, cx: &mut Context<WtmApp>) -> Self {
        let (name, name_sub) = host_field("vps", window, cx);
        let (destination, destination_sub) = host_field("vps or ubuntu@1.2.3.4", window, cx);
        let (roots, roots_sub) = host_field("~ (default)", window, cx);
        Self {
            name,
            destination,
            roots,
            error: None,
            _subs: vec![name_sub, destination_sub, roots_sub],
        }
    }
}

fn host_field(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<WtmApp>,
) -> (Entity<TextInput>, Subscription) {
    let input = cx.new(|cx| TextInput::new(placeholder, window, cx));
    let sub = cx.subscribe_in(&input, window, {
        move |app: &mut WtmApp, _input, event, window, cx| match event {
            InputEvent::Submit => app.submit_add_host(window, cx),
            InputEvent::Cancel => app.close_dialog(window, cx),
            // The helper line under the fields repeats the destination.
            InputEvent::Changed => cx.notify(),
        }
    });
    (input, sub)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ConfirmKind {
    Remove,
    CleanUp,
}

/// A repository path and its removal candidates with their known sizes.
pub(super) type RemovalGroup = (PathBuf, Vec<(PruneCandidate, Option<u64>)>);

/// The confirmation shared by Remove Selected and a repository's Clean Up.
pub(super) struct HostConfirmState {
    pub(super) kind: ConfirmKind,
    pub(super) groups: Vec<RemovalGroup>,
    pub(super) force: bool,
}

/// What a background removal did, across every repository it touched.
#[derive(Default)]
struct HostRemoveReport {
    removed: usize,
    freed: u64,
    /// Worktree paths successfully removed, applied optimistically before
    /// the follow-up refresh lands.
    removed_paths: HashSet<PathBuf>,
    /// One line per worktree that was not removed, or was removed with a
    /// note (such as a kept branch), naming it.
    failures: Vec<String>,
}

const SSH_OPTIONS: &[&str] = &[
    "-T",
    "-a",
    "-x",
    "-o",
    "RemoteCommand=none",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

const MUX_PATH_OVERHEAD: usize = "/.ssh/wtm-".len() + 40 + 17;
const SOCKET_PATH_MAX: usize = 104;
const SSH_MUX_OPTIONS: &[&str] = &[
    "-o",
    "ControlMaster=auto",
    "-o",
    "ControlPath=~/.ssh/wtm-%C",
    "-o",
    "ControlPersist=60",
];

fn ssh_program() -> OsString {
    #[cfg(windows)]
    return wtm::remote::ssh_program();
    #[cfg(not(windows))]
    std::env::var_os("WTM_SSH")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| OsString::from("ssh"))
}

fn ssh_mux_available() -> bool {
    // Connection sharing needs Unix-domain control sockets, which Windows'
    // OpenSSH does not provide reliably. Each call runs its own connection there.
    if cfg!(windows) {
        return false;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    home.len() + MUX_PATH_OVERHEAD <= SOCKET_PATH_MAX && Path::new(&home).join(".ssh").is_dir()
}

fn needs_login_hint(stderr: &str) -> bool {
    const LOGIN_FAILURES: &[&str] = &[
        "permission denied",
        "host key verification failed",
        "no more authentication methods",
        "too many authentication failures",
        "remote host identification has changed",
        "authentication failed",
    ];
    let stderr = stderr.to_lowercase();
    stderr.is_empty() || LOGIN_FAILURES.iter().any(|f| stderr.contains(f))
}

/// Run a POSIX shell script on `host` via `ssh <destination> sh -s`, honoring
/// `$WTM_SSH` and ControlMaster multiplexing just like `wtm::remote`.
fn run_ssh_script(host: &Host, script: &str) -> Result<String, String> {
    let program = ssh_program();
    let mut cmd = wtm::platform::command(&program);
    cmd.args(SSH_OPTIONS);
    if ssh_mux_available() {
        cmd.args(SSH_MUX_OPTIONS);
    }
    cmd.arg("--")
        .arg(&host.destination)
        .arg("sh -s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "{}: could not run {}: {e}",
            host.name,
            program.to_string_lossy()
        )
    })?;

    let mut stdin = child.stdin.take().expect("stdin is piped");
    let script = script.to_owned();
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let output = child
        .wait_with_output()
        .map_err(|e| format!("{}: {e}", host.name))?;
    let _ = writer.join();

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let message = if output.status.code() == Some(255) && needs_login_hint(&stderr) {
        format!(
            "{} (wtm connects with BatchMode=yes: run `ssh {}` in a terminal once to accept the host key and check that key-based login works)",
            if stderr.is_empty() {
                "ssh failed"
            } else {
                &stderr
            },
            host.destination
        )
    } else if stderr.is_empty() {
        format!("remote script failed with {}", output.status)
    } else {
        stderr
    };
    Err(format!("{}: {message}", host.name))
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Build a sizes-only POSIX shell script that runs `du -sk` over already-known
/// worktree paths with bounded parallelism (4 jobs) WITHOUT re-running `find`
/// or any git commands.
fn sizes_only_script(paths: &[PathBuf]) -> String {
    let args: Vec<String> = paths
        .iter()
        .map(|p| sh_quote(&p.to_string_lossy()))
        .collect();
    format!(
        "echo\n\
LC_ALL=C\n\
export LC_ALL\n\
tmp=$(mktemp -d \"${{TMPDIR:-/tmp}}/wtm-du.XXXXXX\") || exit 1\n\
trap 'rm -rf \"$tmp\"' EXIT INT TERM\n\
set -- {args}\n\
i=0\n\
running=0\n\
for p in \"$@\"; do\n\
  i=$((i + 1))\n\
  (\n\
    if [ -d \"$p\" ]; then\n\
      kb=$(du -sk -- \"$p\" 2>/dev/null | cut -f1)\n\
      if [ -n \"$kb\" ]; then\n\
        printf 'S\\t%s\\t%s\\n' \"$kb\" \"$p\" > \"$tmp/$i\"\n\
      fi\n\
    fi\n\
  ) &\n\
  running=$((running + 1))\n\
  if [ \"$running\" -ge 4 ]; then\n\
    wait\n\
    running=0\n\
  fi\n\
done\n\
wait\n\
for f in \"$tmp\"/*; do\n\
  [ -f \"$f\" ] && cat \"$f\"\n\
done\n",
        args = args.join(" ")
    )
}

fn parse_sizes_only(output: &str) -> HashMap<PathBuf, u64> {
    let mut map = HashMap::new();
    for line in output.lines() {
        let Some(rest) = line.strip_prefix("S\t") else {
            continue;
        };
        let Some((kb_str, path)) = rest.split_once('\t') else {
            continue;
        };
        if let Ok(kb) = kb_str.trim().parse::<u64>() {
            map.insert(PathBuf::from(path), kb.saturating_mul(1024));
        }
    }
    map
}

/// Probe `du -sk` sizes over known worktree paths on `host` in one SSH round trip.
fn scan_sizes_only(host: &Host, paths: &[PathBuf]) -> Result<HashMap<PathBuf, u64>, String> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    let output = run_ssh_script(host, &sizes_only_script(paths))?;
    Ok(parse_sizes_only(&output))
}

/// Merge probed sizes into `repos`, subtracting nested linked worktrees from
/// their main worktree so they are not counted twice, then sort biggest first.
fn apply_probed_sizes(repos: &mut [RemoteRepo], sizes_bytes: &HashMap<PathBuf, u64>) {
    for repo in repos.iter_mut() {
        for wt in &mut repo.worktrees {
            if let Some(&bytes) = sizes_bytes.get(&wt.info.path) {
                wt.size_bytes = Some(bytes);
            }
        }
        if let Some(main_index) = repo.worktrees.iter().position(|w| w.info.is_main) {
            let main_path = repo.worktrees[main_index].info.path.clone();
            let nested: u64 = repo
                .worktrees
                .iter()
                .filter(|w| !w.info.is_main && w.info.path.starts_with(&main_path))
                .filter_map(|w| w.size_bytes)
                .sum();
            if let Some(size) = repo.worktrees[main_index].size_bytes.as_mut() {
                *size = size.saturating_sub(nested);
            }
        }
    }
    remote::sort_by_size(repos);
}

/// Optimistically drop removed worktree paths from `repos` and re-sort.
fn remove_paths_optimistically(repos: &mut [RemoteRepo], removed: &HashSet<PathBuf>) {
    if removed.is_empty() {
        return;
    }
    for repo in repos.iter_mut() {
        repo.worktrees.retain(|w| !removed.contains(&w.info.path));
    }
    remote::sort_by_size(repos);
}

/// Build a single batched POSIX shell script removing worktrees across one or
/// more repositories in ONE SSH round trip, preserving every safety check
/// (HEAD-verified branch delete, conditional `--force` for missing dirs, and
/// `git worktree prune` per touched repo).
fn batch_remove_script(items: &[(&Path, &PruneCandidate)], force: bool) -> String {
    let mut args = vec![sh_quote(if force { "--force" } else { "" })];
    let mut unique_repos: Vec<&Path> = Vec::new();
    for (repo_path, cand) in items {
        if !unique_repos.contains(repo_path) {
            unique_repos.push(*repo_path);
        }
        let branch = if cand.delete_branch {
            cand.info.branch.as_deref().unwrap_or("")
        } else {
            ""
        };
        args.push(sh_quote(&repo_path.to_string_lossy()));
        args.push(sh_quote(&cand.info.path.to_string_lossy()));
        args.push(sh_quote(branch));
        args.push(sh_quote(if cand.info.is_missing { "1" } else { "0" }));
        args.push(sh_quote(cand.info.head.as_deref().unwrap_or("")));
    }

    let prune_cmds: String = unique_repos
        .iter()
        .map(|repo| {
            format!(
                "git -C {} worktree prune >/dev/null 2>&1\n",
                sh_quote(&repo.to_string_lossy())
            )
        })
        .collect();

    format!(
        "echo\n\
LC_ALL=C\n\
GIT_OPTIONAL_LOCKS=0\n\
export LC_ALL GIT_OPTIONAL_LOCKS\n\
command -v git >/dev/null 2>&1 || {{ echo \"git is not installed on this host\" >&2; exit 1; }}\n\
oneline() {{ printf '%s' \"$1\" | tr '\\t\\n' '  '; }}\n\
set -- {args}\n\
flag=$1; shift 1\n\
cd / || exit 1\n\
while [ $# -ge 5 ]; do\n\
  repo=$1; path=$2; branch=$3; missing=$4; head=$5; shift 5\n\
  f=$flag\n\
  if [ \"$missing\" = 1 ] && [ ! -e \"$path\" ]; then f=--force; fi\n\
  if out=$(git -C \"$repo\" worktree remove $f -- \"$path\" 2>&1); then\n\
    note=\n\
    if [ -n \"$branch\" ]; then\n\
      tip=$(git -C \"$repo\" rev-parse -q --verify \"refs/heads/$branch\" 2>/dev/null)\n\
      case $tip in\n\
        \"$head\"?*) same=$head ;;\n\
        *) same= ;;\n\
      esac\n\
      if [ -z \"$same\" ]; then\n\
        note=\"worktree removed, but branch $branch was kept: it changed since the scan\"\n\
      elif ! out=$(git -C \"$repo\" branch -D -- \"$branch\" 2>&1); then\n\
        note=\"worktree removed, but branch $branch was kept: $out\"\n\
      fi\n\
    fi\n\
    printf 'OK\\t%s\\t%s\\n' \"$(oneline \"$note\")\" \"$path\"\n\
  else\n\
    printf 'ERR\\t%s\\t%s\\n' \"$(oneline \"$out\")\" \"$path\"\n\
  fi\n\
done\n\
{prune_cmds}\
exit 0\n",
        args = args.join(" ")
    )
}

fn parse_batch_remove(output: &str) -> Vec<RemoveOutcome> {
    output
        .lines()
        .filter_map(|line| {
            let mut f = line.splitn(3, '\t');
            let removed = match f.next()? {
                "OK" => true,
                "ERR" => false,
                _ => return None,
            };
            let message = f.next()?.trim();
            Some(RemoveOutcome {
                path: PathBuf::from(f.next()?),
                removed,
                message: (!message.is_empty()).then(|| message.to_string()),
            })
        })
        .collect()
}

/// A rescan's unsized pass would otherwise re-sort every repository by path
/// while sizes are being probed; keep the previous sizes until fresh ones land.
fn carry_sizes(repos: &mut [RemoteRepo], previous: &[RemoteRepo]) {
    let known: HashMap<&Path, u64> = previous
        .iter()
        .flat_map(|r| &r.worktrees)
        .filter_map(|w| Some((w.info.path.as_path(), w.size_bytes?)))
        .collect();
    for w in repos.iter_mut().flat_map(|r| r.worktrees.iter_mut()) {
        if w.size_bytes.is_none() {
            w.size_bytes = known.get(w.info.path.as_path()).copied();
        }
    }
}

fn with_sizes(
    repo: &RemoteRepo,
    candidates: Vec<PruneCandidate>,
) -> Vec<(PruneCandidate, Option<u64>)> {
    candidates
        .into_iter()
        .map(|c| {
            let size = repo
                .worktrees
                .iter()
                .find(|w| w.info.path == c.info.path)
                .and_then(|w| w.size_bytes);
            (c, size)
        })
        .collect()
}

/// Remove every group's worktrees in ONE batched SSH call instead of 1 SSH
/// call per repository.
fn remove_groups(host: &Host, groups: &[RemovalGroup], force: bool) -> HostRemoveReport {
    let mut report = HostRemoveReport::default();

    let mut linked_items: Vec<(&Path, &PruneCandidate, Option<u64>)> = Vec::new();
    for (repo_path, entries) in groups {
        for (cand, size) in entries {
            if cand.info.is_main {
                report.failures.push(format!(
                    "{}: cannot remove the main worktree",
                    cand.info.display_name()
                ));
            } else {
                linked_items.push((repo_path.as_path(), cand, *size));
            }
        }
    }

    if linked_items.is_empty() {
        return report;
    }

    let script_items: Vec<(&Path, &PruneCandidate)> =
        linked_items.iter().map(|(r, c, _)| (*r, *c)).collect();
    let output = match run_ssh_script(host, &batch_remove_script(&script_items, force)) {
        Ok(out) => out,
        Err(e) => {
            report.failures.push(e);
            return report;
        }
    };
    let reported = parse_batch_remove(&output);

    for (_, cand, size) in linked_items {
        let outcome = reported
            .iter()
            .find(|o| o.path == cand.info.path)
            .cloned()
            .unwrap_or_else(|| RemoveOutcome {
                path: cand.info.path.clone(),
                removed: false,
                message: Some("the host did not report a result".to_string()),
            });
        let name = cand.info.display_name().to_string();
        if outcome.removed {
            report.removed += 1;
            report.freed += size.unwrap_or(0);
            report.removed_paths.insert(outcome.path);
        }
        match (outcome.removed, outcome.message) {
            (_, Some(message)) => report.failures.push(format!("{name}: {message}")),
            (false, None) => report.failures.push(format!("{name}: not removed")),
            (true, None) => {}
        }
    }

    report
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Text already truncated in Rust (gpui 0.2.2's `.truncate()` is broken, see
/// `detail_panel::LABEL_WIDTH`). It never shrinks, so its natural width is
/// the right one; a width from `ui::CHAR_WIDTH_APPROX`, a small-monospace
/// estimate, would clip larger or bold text.
fn text_box(text: String) -> Div {
    div().flex_none().whitespace_nowrap().child(text)
}

/// "Clean Up" at `TEXT_BASE` plus `ui::button`'s `SPACE_12` padding.
const CLEANUP_BUTTON_WIDTH: f32 = 8.0 * ui::CHAR_WIDTH_APPROX + theme::SPACE_12 * 2.0;

impl WtmApp {
    // -------------------------------------------------------------
    // Selection and scanning
    // -------------------------------------------------------------

    /// Show `host` in place of the worktree list. When a cached scan is
    /// available for the same host config, displays the cached rows and sizes
    /// immediately (0ms) and triggers a background stale-while-revalidate
    /// refresh so external CLI changes and unfinished sizing passes always
    /// catch up.
    pub(super) fn select_host(&mut self, host: Host, cx: &mut Context<Self>) {
        if self.host.as_ref().is_some_and(|view| view.host == host) {
            self.open_generation += 1;
            return;
        }
        // Discard any in-flight async `open_repo` before switching to a host.
        self.open_generation += 1;
        self.clear_active_repo(cx);
        self.dialog = None;
        self.host_dialog = None;
        self.context_menu.close();
        self.context_menu_target = None;
        self.loading = false;

        let cached_view = self
            .host_cache
            .get(&host.name)
            .filter(|cached| cached.host == host)
            .map(HostView::from_cached);

        self.host = Some(cached_view.unwrap_or_else(|| HostView::new(host)));
        self.scan_host(cx);
    }

    /// Scan the shown host: Pass 1 discovers repos/worktrees/status without
    /// `du`; Pass 2 runs a sizes-only SSH probe (`du -sk` over the known paths
    /// in parallel) without re-running `find` or any git commands.
    pub(super) fn scan_host(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.host.as_mut() else {
            return;
        };
        view.scanning = true;
        view.error = None;
        let host = view.host.clone();
        self.generation += 1;
        let generation = self.generation;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let quick_host = host.clone();
            let quick = cx
                .background_spawn(async move {
                    remote::scan(&quick_host, false).map_err(|e| e.to_string())
                })
                .await;
            let paths_to_size = this
                .update(cx, |this, cx| this.apply_scan(generation, quick, false, cx))
                .unwrap_or(None);
            let Some(paths) = paths_to_size else {
                return;
            };
            let sizes = cx
                .background_spawn(async move { scan_sizes_only(&host, &paths) })
                .await;
            this.update(cx, |this, cx| this.apply_host_sizes(generation, sizes, cx))
                .ok();
        })
        .detach();
    }

    /// Apply a finished Pass-1 scan. Returns the non-missing worktree paths
    /// that need Pass-2 sizing, or `None` when no Pass-2 probe is needed (stale
    /// generation, error, or already sized / no worktrees to measure).
    pub(super) fn apply_scan(
        &mut self,
        generation: u64,
        result: Result<Vec<RemoteRepo>, String>,
        sized: bool,
        cx: &mut Context<Self>,
    ) -> Option<Vec<PathBuf>> {
        if generation != self.generation {
            return None;
        }
        let view = self.host.as_mut()?;
        cx.notify();
        let mut repos = match result {
            Ok(repos) => repos,
            Err(e) => {
                view.error = Some(e);
                view.scanning = false;
                return None;
            }
        };
        if !sized {
            if let Some(previous) = &view.repos {
                carry_sizes(&mut repos, previous);
            }
        }
        remote::sort_by_size(&mut repos);
        view.selected.retain(|path| {
            repos
                .iter()
                .flat_map(|r| &r.worktrees)
                .any(|w| &w.info.path == path)
        });
        let paths_to_size: Vec<PathBuf> = if sized {
            Vec::new()
        } else {
            repos
                .iter()
                .flat_map(|r| &r.worktrees)
                .filter(|w| !w.info.is_missing)
                .map(|w| w.info.path.clone())
                .collect()
        };
        let done_sizing = sized || paths_to_size.is_empty();
        view.display_rows = flatten_host_repos(&repos);
        view.repos = Some(repos.clone());
        view.sized = done_sizing;
        view.scanning = !done_sizing;
        self.host_cache.insert(
            view.host.name.clone(),
            CachedHostScan {
                host: view.host.clone(),
                repos,
                sized: done_sizing,
            },
        );
        (!done_sizing).then_some(paths_to_size)
    }

    /// Apply a finished Pass-2 sizes-only probe into the shown host and cache.
    fn apply_host_sizes(
        &mut self,
        generation: u64,
        result: Result<HashMap<PathBuf, u64>, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(view) = self.host.as_mut() else {
            return;
        };
        cx.notify();
        match result {
            Ok(sizes) => {
                if let Some(repos) = view.repos.as_mut() {
                    apply_probed_sizes(repos, &sizes);
                    view.display_rows = flatten_host_repos(repos);
                    self.host_cache.insert(
                        view.host.name.clone(),
                        CachedHostScan {
                            host: view.host.clone(),
                            repos: repos.clone(),
                            sized: true,
                        },
                    );
                }
                view.sized = true;
                view.scanning = false;
            }
            Err(e) => {
                view.error = Some(e);
                view.scanning = false;
            }
        }
    }

    pub(super) fn toggle_host_selection(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(view) = &mut self.host else {
            return;
        };
        if !view.selected.remove(&path) {
            view.selected.insert(path);
        }
        cx.notify();
    }

    // -------------------------------------------------------------
    // Sidebar menu
    // -------------------------------------------------------------

    fn open_host_context_menu(
        &mut self,
        name: String,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let items = vec![
            MenuItem::action("rescan", "Rescan").icon(icons::REFRESH),
            MenuItem::action("copy-destination", "Copy Destination").icon(icons::COPY),
            MenuItem::separator(),
            // Only the saved entry goes; nothing on the host is touched.
            MenuItem::action("forget", "Forget Host")
                .icon(icons::TRASH)
                .danger(),
        ];
        self.context_menu_target = Some(MenuTarget::Host(name));
        self.context_menu.open(position, items);
        cx.notify();
    }

    pub(super) fn handle_host_menu_action(&mut self, name: &str, id: &str, cx: &mut Context<Self>) {
        let Some(host) = self.hosts.iter().find(|h| h.name == name).cloned() else {
            return;
        };
        match id {
            "rescan" => {
                if self.host.as_ref().is_some_and(|view| view.host == host) {
                    self.scan_host(cx);
                } else {
                    self.select_host(host, cx);
                    if self.host.as_ref().is_some_and(|v| !v.scanning) {
                        self.scan_host(cx);
                    }
                }
            }
            "copy-destination" => {
                let destination = host.destination;
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { data::copy_to_clipboard(&destination) })
                        .await;
                    this.update(cx, |this, cx| match result {
                        Ok(()) => this.set_info("destination copied", cx),
                        Err(e) => this.set_error(format!("copy failed: {e}"), cx),
                    })
                    .ok();
                })
                .detach();
            }
            "forget" => self.forget_host(name, cx),
            _ => {}
        }
    }

    fn forget_host(&mut self, name: &str, cx: &mut Context<Self>) {
        match remote::forget_host(name) {
            Ok(_) => {
                self.hosts = remote::load_hosts();
                self.host_cache.remove(name);
                if self
                    .host
                    .as_ref()
                    .is_some_and(|view| view.host.name == name)
                {
                    self.host = None;
                }
                self.set_info(format!("forgot host {name}"), cx);
            }
            Err(e) => self.set_error(format!("could not save the host list: {e}"), cx),
        }
    }

    // -------------------------------------------------------------
    // Add Host
    // -------------------------------------------------------------

    pub(super) fn open_add_host_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        let state = AddHostState::new(window, cx);
        let name_focus = state.name.focus_handle(cx);
        self.host_dialog = Some(HostDialog::Add(state));
        window.focus(&name_focus);
        cx.notify();
    }

    pub(super) fn submit_add_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(HostDialog::Add(state)) = &mut self.host_dialog else {
            return;
        };
        let name = state.name.read(cx).value().to_string();
        let destination = state.destination.read(cx).value().to_string();
        let roots = state
            .roots
            .read(cx)
            .value()
            .split(',')
            .map(str::to_string)
            .collect();
        let host = match Host::new(&name, &destination, roots) {
            Ok(host) => host,
            Err(e) => {
                state.error = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        if let Err(e) = remote::upsert_host(host.clone()) {
            state.error = Some(format!("could not save the host list: {e}"));
            cx.notify();
            return;
        }
        self.hosts = remote::load_hosts();
        self.host_cache.remove(&host.name);
        self.close_dialog(window, cx);
        self.select_host(host, cx);
    }

    // -------------------------------------------------------------
    // Remove and Clean Up
    // -------------------------------------------------------------

    /// Remove Selected (⌘⌫) while a host is shown. Never deletes branches.
    pub(super) fn open_host_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        let Some(view) = &self.host else {
            return;
        };
        if self.removing_hosts.contains(&view.host.name) || view.selected.is_empty() {
            return;
        }
        let groups: Vec<RemovalGroup> = view
            .repos
            .iter()
            .flatten()
            .filter_map(|repo| {
                let picked: Vec<WorktreeInfo> = repo
                    .worktrees
                    .iter()
                    .filter(|w| view.selected.contains(&w.info.path))
                    .map(|w| w.info.clone())
                    .collect();
                let candidates = with_sizes(
                    repo,
                    prune::selection_candidates(picked, &repo.protected_branches),
                );
                (!candidates.is_empty()).then(|| (repo.path.clone(), candidates))
            })
            .collect();
        if groups.is_empty() {
            self.set_error(
                "nothing to remove — the selection is only protected branches",
                cx,
            );
            return;
        }
        self.open_host_confirm(ConfirmKind::Remove, groups, window, cx);
    }

    /// A repository's Clean Up button: the same selection as `wtm prune
    /// --merged --gone`, deleting merged and gone branches. A detached
    /// worktree is only included when its HEAD is merged (`merged` covers
    /// it too); an unmerged one never is, since removing it would leave its
    /// commits unreachable.
    pub(super) fn open_host_cleanup(
        &mut self,
        repo_path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let Some(view) = &self.host else {
            return;
        };
        if self.removing_hosts.contains(&view.host.name) {
            return;
        }
        let Some(repo) = view.repos.iter().flatten().find(|r| r.path == repo_path) else {
            return;
        };
        let candidates = with_sizes(repo, remote::prune_candidates(repo, true, true, false));
        if candidates.is_empty() {
            let message = format!("nothing to clean up in {}", repo.name);
            self.set_info(message, cx);
            return;
        }
        let groups = vec![(repo.path.clone(), candidates)];
        self.open_host_confirm(ConfirmKind::CleanUp, groups, window, cx);
    }

    fn open_host_confirm(
        &mut self,
        kind: ConfirmKind,
        groups: Vec<RemovalGroup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.host_dialog = Some(HostDialog::Confirm(HostConfirmState {
            kind,
            groups,
            force: false,
        }));
        window.focus(&self.dialog_safe_focus);
        cx.notify();
    }

    fn toggle_host_force(&mut self, cx: &mut Context<Self>) {
        if let Some(HostDialog::Confirm(state)) = &mut self.host_dialog {
            state.force = !state.force;
        }
        cx.notify();
    }

    pub(super) fn confirm_host_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(HostDialog::Confirm(state)) = &self.host_dialog else {
            return;
        };
        let Some(view) = &self.host else {
            return;
        };
        if self.removing_hosts.contains(&view.host.name) {
            return;
        }
        let host = view.host.clone();
        let groups = state.groups.clone();
        let force = state.force;
        self.removing_hosts.insert(host.name.clone());
        cx.notify();

        cx.spawn(async move |this, cx| {
            let host_name = host.name.clone();
            let report = cx
                .background_spawn(async move { remove_groups(&host, &groups, force) })
                .await;
            this.update(cx, |this, cx| {
                this.finish_host_remove(&host_name, report, cx)
            })
            .ok();
        })
        .detach();
    }

    /// Always report and clear `removing_hosts`; only touch the pane and its
    /// confirmation if the host that ran the removal is still the one shown
    /// (the user may have left it and come back to a fresh `HostView` while
    /// this was running).
    fn finish_host_remove(
        &mut self,
        host_name: &str,
        report: HostRemoveReport,
        cx: &mut Context<Self>,
    ) {
        self.removing_hosts.remove(host_name);
        let still_shown = self
            .host
            .as_ref()
            .is_some_and(|view| view.host.name == host_name);
        if still_shown && matches!(self.host_dialog, Some(HostDialog::Confirm(_))) {
            self.host_dialog = None;
        }

        if !report.removed_paths.is_empty() {
            if let Some(cached) = self.host_cache.get_mut(host_name) {
                remove_paths_optimistically(&mut cached.repos, &report.removed_paths);
            }
            if still_shown {
                if let Some(view) = self.host.as_mut() {
                    if let Some(repos) = view.repos.as_mut() {
                        remove_paths_optimistically(repos, &report.removed_paths);
                        view.display_rows = flatten_host_repos(repos);
                    }
                    view.selected
                        .retain(|path| !report.removed_paths.contains(path));
                }
            }
        }

        let mut parts = vec![format!(
            "removed {} worktree{} on {host_name}",
            report.removed,
            plural(report.removed)
        )];
        if report.freed > 0 {
            parts.push(format!("freed ~{}", remote::format_size(report.freed)));
        }
        if report.failures.is_empty() {
            self.set_info(parts.join(" · "), cx);
        } else {
            parts.push(format!("failed: {}", report.failures.join("; ")));
            self.set_error(parts.join(" · "), cx);
        }
        if still_shown {
            self.scan_host(cx);
        }
    }

    // -------------------------------------------------------------
    // Rendering: sidebar
    // -------------------------------------------------------------

    pub(super) fn render_host_section(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let shown = self.host.as_ref().map(|view| view.host.name.as_str());
        div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_2))
            .pt(px(theme::SPACE_12))
            .child(
                div()
                    .px(px(theme::SPACE_8))
                    .pb(px(theme::SPACE_2))
                    .text_size(px(ui::TEXT_XS))
                    .text_color(theme.text_ghost)
                    .child("Hosts"),
            )
            .children(self.hosts.iter().map(|host| {
                self.render_host_row(host, shown == Some(host.name.as_str()), theme, cx)
            }))
            .child(
                ui::action_row("add-host", icons::PLUS, "Add Host…", None, theme).on_click(
                    cx.listener(|this, _, window, cx| this.open_add_host_dialog(window, cx)),
                ),
            )
    }

    fn render_host_row(
        &self,
        host: &Host,
        is_shown: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        ui::row(
            SharedString::from(format!("host-{}", host.name)),
            is_shown,
            theme,
        )
        .flex()
        .flex_col()
        .gap(px(theme::SPACE_4))
        .child(
            text_box(truncate_tail(&host.name, SIDEBAR_PATH_MAX_CHARS))
                .line_height(px(18.0))
                .text_size(px(ui::TEXT_BASE))
                .text_color(theme.text),
        )
        .child(
            text_box(truncate_tail(&host.destination, SIDEBAR_PATH_MAX_CHARS))
                .font_family(theme.font_mono)
                .text_size(px(ui::TEXT_SM))
                .text_color(theme.text_muted),
        )
        .on_click(cx.listener({
            let host = host.clone();
            move |this, _, _window, cx| this.select_host(host.clone(), cx)
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener({
                let name = host.name.clone();
                move |this, event: &MouseDownEvent, _window, cx| {
                    this.open_host_context_menu(name.clone(), event.position, cx);
                }
            }),
        )
    }

    // -------------------------------------------------------------
    // Rendering: host pane
    // -------------------------------------------------------------

    pub(super) fn render_host_pane(&self, _window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(view) = &self.host else {
            return div().into_any_element();
        };
        let theme = self.chrome_theme(cx);

        let summary = match &view.repos {
            None if view.scanning => "scanning…".to_string(),
            None if view.error.is_some() => "scan failed".to_string(),
            None => "not scanned".to_string(),
            Some(repos) => {
                let worktrees: usize = repos.iter().map(|r| r.worktrees.len()).sum();
                let mut text = format!(
                    "{} repositor{} · {worktrees} worktree{}",
                    repos.len(),
                    if repos.len() == 1 { "y" } else { "ies" },
                    plural(worktrees)
                );
                if view.sized {
                    let total: u64 = repos.iter().map(RemoteRepo::size_bytes).sum();
                    text.push_str(&format!(" · {}", remote::format_size(total)));
                } else if view.scanning {
                    text.push_str(" · sizing…");
                }
                text
            }
        };

        let header = div()
            .flex()
            .flex_wrap()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(px(theme::SPACE_16))
            .px(px(theme::SPACE_16))
            .pb(px(theme::SPACE_8))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .min_w_0()
                    .items_center()
                    .gap(px(theme::SPACE_8))
                    .text_size(px(ui::TEXT_SM))
                    .child(
                        text_box(truncate_tail(&view.host.destination, 40))
                            .font_family(theme.font_mono)
                            .text_color(theme.text_muted),
                    )
                    .child(text_box(summary).text_color(theme.text_faint)),
            )
            .child(
                ui::toolbar_button(
                    "host-rescan",
                    icons::REFRESH,
                    if view.scanning {
                        "Scanning…"
                    } else {
                        "Rescan"
                    },
                    ButtonVariant::Secondary,
                    &theme,
                )
                .on_click(cx.listener(|this, _, _window, cx| this.scan_host(cx))),
            );

        let body: AnyElement = match &view.repos {
            None if view.scanning => ui::empty_hint(
                format!("Scanning {}…", truncate_tail(&view.host.destination, 40)),
                &theme,
            )
            .into_any_element(),
            None => {
                ui::empty_hint("Nothing to show until a scan succeeds.", &theme).into_any_element()
            }
            Some(repos) if repos.is_empty() => {
                let roots = if view.host.roots.is_empty() {
                    "~".to_string()
                } else {
                    view.host.roots.join(", ")
                };
                ui::empty_state(
                    icons::FOLDER_OPEN,
                    "No repositories found",
                    truncate_tail(
                        &format!(
                            "Nothing under {roots}. To look elsewhere, add the host again \
                             with the same name and other roots."
                        ),
                        160,
                    ),
                    None,
                    &theme,
                )
                .into_any_element()
            }
            Some(_) => self.render_host_repos(view, &theme, cx),
        };

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(LIST_MAX_WIDTH))
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(header)
                    .when_some(view.error.clone(), |this, error| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(theme::SPACE_12))
                                .px(px(theme::SPACE_16))
                                .pb(px(theme::SPACE_8))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(ui::inline_error(error, &theme)),
                                )
                                .child(
                                    ui::button(
                                        "host-retry",
                                        "Retry",
                                        ButtonVariant::Secondary,
                                        &theme,
                                    )
                                    .on_click(
                                        cx.listener(|this, _, _window, cx| this.scan_host(cx)),
                                    ),
                                ),
                        )
                    })
                    .when(!view.selected.is_empty(), |this| {
                        this.child(self.render_selection_bar(
                            view.selected.len(),
                            if cfg!(windows) {
                                "click toggles · Esc clears"
                            } else {
                                "click toggles · ⎋ clears"
                            },
                            &theme,
                            cx,
                        ))
                    })
                    .child(body),
            )
            .into_any_element()
    }

    fn render_host_repos(
        &self,
        view: &HostView,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row_count = view.display_rows.len();
        let list_handle = view.scroll.0.borrow().base_handle.clone();
        let edges = ui::scroll_edges(
            f32::from(list_handle.offset().y),
            f32::from(list_handle.max_offset().height),
        );
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                uniform_list(
                    "host-scroll",
                    row_count,
                    cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                        let Some(view) = this.host.as_ref() else {
                            return Vec::new();
                        };
                        let Some(repos) = view.repos.as_deref() else {
                            return Vec::new();
                        };
                        let theme = this.chrome_theme(cx);
                        let card_width = this.worktree_row_card_width(window);
                        range
                            .filter_map(|display_ix| match *view.display_rows.get(display_ix)? {
                                HostDisplayRow::RepoHeader { repo_ix } => {
                                    Some(Self::render_host_repo_header(
                                        repo_ix,
                                        &repos[repo_ix],
                                        card_width,
                                        &theme,
                                        cx,
                                    ))
                                }
                                HostDisplayRow::Worktree {
                                    repo_ix,
                                    wt_ix,
                                    row_ix,
                                } => {
                                    let worktree = &repos[repo_ix].worktrees[wt_ix];
                                    let selected = view.selected.contains(&worktree.info.path);
                                    Some(Self::render_host_worktree_row(
                                        worktree, row_ix, selected, card_width, &theme, cx,
                                    ))
                                }
                            })
                            .collect()
                    }),
                )
                .track_scroll(view.scroll.clone())
                .flex_1()
                .px(px(theme::SPACE_8))
                .pb(px(theme::SPACE_8)),
            )
            .when(edges.leading, |this| {
                this.child(ui::scroll_fade_top(theme.bg, theme::SPACE_24))
            })
            .when(edges.trailing, |this| {
                this.child(ui::scroll_fade_bottom(theme.bg, theme::SPACE_24))
            })
            .child(ui::scrollbar("host-scrollbar", &list_handle))
            .into_any_element()
    }

    fn render_host_worktree_row(
        worktree: &wtm::remote::RemoteWorktree,
        row_ix: usize,
        selected: bool,
        card_width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let gutter = div()
            .flex_none()
            .w(px(ROW_CHECKBOX_SIZE))
            .h(px(ROW_CHECKBOX_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .when(selected, |this| {
                this.child(ui::icon(icons::CHECK, 10.0, theme.accent))
            });
        let row = worktree_list::render_row(
            &worktree.info,
            row_ix,
            selected,
            false,
            worktree.size_bytes.map(remote::format_size),
            card_width,
            theme,
            cx,
        )
        .flex_1()
        .min_w_0();
        let row = if worktree.info.is_main {
            row
        } else {
            let path = worktree.info.path.clone();
            row.on_click(cx.listener(move |this, _, _window, cx| {
                this.toggle_host_selection(path.clone(), cx);
            }))
        };
        div()
            .h(px(theme::LIST_ROW_PITCH))
            .px(px(theme::SPACE_8))
            .pb(px(theme::LIST_ROW_PITCH - theme::LIST_ROW_HEIGHT))
            .flex()
            .items_center()
            .gap(px(theme::SPACE_6))
            .child(gutter)
            .child(row)
            .into_any_element()
    }

    /// A repository's heading, aligned with the worktree cards under it:
    /// the same checkbox gutter, then the card's own inner padding. Sized to
    /// `theme::LIST_ROW_PITCH` so repo headers and worktree cards share one
    /// exact height in `uniform_list` without clipping.
    fn render_host_repo_header(
        repo_ix: usize,
        repo: &RemoteRepo,
        card_width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count = repo.worktrees.len();
        let mut stats = format!("{count} worktree{}", plural(count));
        if repo.worktrees.iter().any(|w| w.size_bytes.is_some()) {
            stats.push_str(&format!(" · {}", remote::format_size(repo.size_bytes())));
        }
        let inner = card_width - theme::SPACE_8 * 2.0;
        let reserved = stats.chars().count() as f32 * ui::CHAR_WIDTH_APPROX
            + CLEANUP_BUTTON_WIDTH
            + theme::SPACE_8 * 4.0;
        let budget = ((inner - reserved) / ui::CHAR_WIDTH_APPROX).max(0.0) as usize;
        let name = truncate_tail(&repo.name, budget.clamp(6, 32));
        let path = truncate_path_tail(
            &ui::display_path(&repo.path),
            budget.saturating_sub(name.chars().count()).max(8),
        );
        let repo_path = repo.path.clone();

        div()
            .h(px(theme::LIST_ROW_PITCH))
            .px(px(theme::SPACE_8))
            .pt(px(22.0))
            .pb(px(theme::SPACE_8))
            .flex()
            .items_center()
            .gap(px(theme::SPACE_6))
            .child(div().flex_none().w(px(ROW_CHECKBOX_SIZE)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(theme::SPACE_8))
                    .flex()
                    .items_center()
                    .gap(px(theme::SPACE_8))
                    .overflow_hidden()
                    .child(
                        text_box(name)
                            .text_size(px(ui::TEXT_BASE))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text),
                    )
                    .child(
                        text_box(path)
                            .font_family(theme.font_mono)
                            .text_size(px(ui::TEXT_SM))
                            .text_color(theme.text_muted),
                    )
                    .child(div().flex_1())
                    .child(
                        text_box(stats)
                            .text_size(px(ui::TEXT_SM))
                            .text_color(theme.text_faint),
                    )
                    // A main worktree alone has nothing Clean Up could remove.
                    .when(count > 1, |this| {
                        this.child(
                            ui::button(
                                ("host-cleanup", repo_ix),
                                "Clean Up",
                                ButtonVariant::Secondary,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.open_host_cleanup(&repo_path, window, cx);
                                },
                            )),
                        )
                    }),
            )
            .into_any_element()
    }

    // -------------------------------------------------------------
    // Rendering: modals
    // -------------------------------------------------------------

    pub(super) fn render_host_dialog(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        match &self.host_dialog {
            Some(HostDialog::Add(state)) => self.render_add_host_dialog(state, theme, cx),
            Some(HostDialog::Confirm(state)) => self.render_host_confirm_dialog(state, theme, cx),
            None => div().into_any_element(),
        }
    }

    fn render_add_host_dialog(
        &self,
        state: &AddHostState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let destination = state.destination.read(cx).value().trim();
        let destination = if destination.is_empty() {
            "<destination>".to_string()
        } else {
            truncate_tail(destination, 40)
        };

        let body = div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_12))
            .px(px(theme::SPACE_16))
            .py(px(theme::SPACE_12))
            .child(labeled_field("Name", state.name.clone(), theme))
            .child(labeled_field(
                "SSH destination",
                state.destination.clone(),
                theme,
            ))
            .child(labeled_field(
                "Roots (comma-separated, optional)",
                state.roots.clone(),
                theme,
            ))
            .child(
                div()
                    .text_size(px(ui::TEXT_XS))
                    .text_color(theme.text_ghost)
                    .child(format!(
                        "Key-based login only: wtm never asks for a password. \
                         Run “ssh {destination}” in a terminal once first."
                    )),
            )
            .when_some(state.error.clone(), |this, error| {
                this.child(ui::inline_error(error, theme))
            })
            .child(
                ui::modal_footer(theme)
                    .child(
                        ui::button("add-host-cancel", "Cancel", ButtonVariant::Secondary, theme)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                    )
                    .child(
                        ui::button(
                            "add-host-confirm",
                            "Add Host",
                            ButtonVariant::Primary,
                            theme,
                        )
                        .on_click(
                            cx.listener(|this, _, window, cx| this.submit_add_host(window, cx)),
                        ),
                    ),
            );

        let card = ui::modal_card(440.0, theme)
            .id("add-host-dialog-card")
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(ui::modal_header(
                "Add Host",
                Some("List and clean up repositories on another machine over SSH"),
                theme,
            ))
            .child(body);
        present_modal("add-host-dialog", card, cx)
    }

    fn render_host_confirm_dialog(
        &self,
        state: &HostConfirmState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self
            .host
            .as_ref()
            .is_some_and(|view| self.removing_hosts.contains(&view.host.name));
        let host_name = self
            .host
            .as_ref()
            .map(|view| view.host.name.as_str())
            .unwrap_or_default();
        let candidates = || state.groups.iter().flat_map(|(_, entries)| entries);
        let count = candidates().count();
        let has_dirty = candidates()
            .any(|(c, _)| !c.info.is_missing && c.info.status.as_ref().is_some_and(|s| s.dirty));
        let freed: u64 = candidates().filter_map(|(_, size)| *size).sum();

        let (title, subtitle, confirm_label) = match state.kind {
            ConfirmKind::Remove => ("Remove Worktrees", format!("on {host_name}"), "Remove"),
            ConfirmKind::CleanUp => {
                let repo = state
                    .groups
                    .first()
                    .and_then(|(path, _)| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (
                    "Clean Up",
                    format!("Merged and upstream-gone worktrees in {repo} on {host_name}"),
                    "Clean Up",
                )
            }
        };

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_12))
            .px(px(theme::SPACE_16))
            .py(px(theme::SPACE_12))
            .child(
                div()
                    .text_size(px(ui::TEXT_BASE))
                    .text_color(theme.text_muted)
                    .child(format!(
                        "{count} worktree{} will be removed:",
                        plural(count)
                    )),
            );

        if has_dirty {
            body = body
                .child(uncommitted_changes_warning(
                    "Some have uncommitted changes. Without Force, git keeps those.",
                    theme,
                ))
                .child(
                    dialogs::render_toggle(
                        "host-confirm-force",
                        "Force (discard uncommitted changes)",
                        state.force,
                        false,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _window, cx| this.toggle_host_force(cx))),
                );
        }

        body = body.child(
            div()
                .id("host-confirm-list")
                .flex()
                .flex_col()
                .gap(px(theme::SPACE_4))
                .max_h(px(260.0))
                .overflow_y_scroll()
                .children(state.groups.iter().flat_map(move |(repo_path, entries)| {
                    std::iter::once(
                        div()
                            .pt(px(theme::SPACE_4))
                            .font_family(theme.font_mono)
                            .text_size(px(ui::TEXT_XS))
                            .text_color(theme.text_ghost)
                            .child(truncate_path_tail(&ui::display_path(repo_path), 56))
                            .into_any_element(),
                    )
                    .chain(entries.iter().map(move |(c, _)| {
                        dialogs::render_candidate_row(c, theme).into_any_element()
                    }))
                })),
        );

        if freed > 0 {
            body = body.child(
                div()
                    .text_size(px(ui::TEXT_SM))
                    .text_color(theme.text_muted)
                    .child(format!("Frees about {}.", remote::format_size(freed))),
            );
        }
        body = body.child(destructive_count_line(count, "remove", theme));
        if busy {
            body = body.child(
                div()
                    .text_size(px(ui::TEXT_SM))
                    .text_color(theme.text_muted)
                    .child(format!("Removing on {host_name}…")),
            );
        }

        let confirm = ui::button(
            "host-confirm-confirm",
            confirm_label,
            ButtonVariant::Danger,
            theme,
        );
        let confirm = if busy {
            ui::disabled(confirm.opacity(0.4)).into_any_element()
        } else {
            confirm
                .on_click(cx.listener(|this, _, _window, cx| this.confirm_host_dialog(cx)))
                .into_any_element()
        };
        body = body.child(
            ui::modal_footer(theme)
                .child(
                    // Focus lands here on open: the safe action.
                    ui::button(
                        "host-confirm-cancel",
                        "Cancel",
                        ButtonVariant::Secondary,
                        theme,
                    )
                    .track_focus(&self.dialog_safe_focus)
                    .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
                )
                .child(confirm),
        );

        let card = ui::modal_card(440.0, theme)
            .id("host-confirm-dialog-card")
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(ui::modal_header(title, Some(&subtitle), theme))
            .child(body);
        present_modal("host-confirm-dialog", card, cx)
    }
}

#[cfg(test)]
mod tests {
    use wtm::model::WorktreeStatus;
    use wtm::remote::RemoteWorktree;

    use super::*;

    fn worktree(path: &str, is_main: bool, size_bytes: Option<u64>) -> RemoteWorktree {
        RemoteWorktree {
            info: WorktreeInfo {
                name: path.to_string(),
                path: PathBuf::from(path),
                branch: None,
                head: None,
                is_main,
                is_missing: false,
                is_locked: false,
                lock_reason: None,
                head_time: None,
                is_prunable: false,
                status: Some(WorktreeStatus {
                    dirty: false,
                    dirty_count: 0,
                    ahead: None,
                    behind: None,
                    upstream_gone: false,
                    merged: false,
                }),
            },
            size_bytes,
        }
    }

    fn repo(path: &str, worktrees: Vec<RemoteWorktree>) -> RemoteRepo {
        RemoteRepo {
            name: path.to_string(),
            path: PathBuf::from(path),
            worktrees,
            protected_branches: vec![],
        }
    }

    #[test]
    fn carry_sizes_fills_only_unknown_sizes_of_known_paths() {
        let previous = vec![repo(
            "/a",
            vec![
                worktree("/a", true, Some(7)),
                worktree("/a-x", false, Some(3)),
            ],
        )];
        let mut repos = vec![repo(
            "/a",
            vec![
                worktree("/a", true, None),
                worktree("/a-x", false, Some(9)),
                worktree("/a-new", false, None),
            ],
        )];

        carry_sizes(&mut repos, &previous);

        let sizes: Vec<Option<u64>> = repos[0].worktrees.iter().map(|w| w.size_bytes).collect();
        assert_eq!(sizes, [Some(7), Some(9), None]);
    }

    #[test]
    fn flatten_host_repos_interleaves_headers_and_worktrees_with_continuous_row_ix() {
        let repos = vec![
            repo(
                "/a",
                vec![
                    worktree("/a", true, Some(10)),
                    worktree("/a-1", false, None),
                ],
            ),
            repo(
                "/b",
                vec![
                    worktree("/b", true, Some(20)),
                    worktree("/b-1", false, Some(5)),
                    worktree("/b-2", false, None),
                ],
            ),
        ];

        let flat = flatten_host_repos(&repos);
        assert_eq!(
            flat,
            vec![
                HostDisplayRow::RepoHeader { repo_ix: 0 },
                HostDisplayRow::Worktree {
                    repo_ix: 0,
                    wt_ix: 0,
                    row_ix: 0,
                },
                HostDisplayRow::Worktree {
                    repo_ix: 0,
                    wt_ix: 1,
                    row_ix: 1,
                },
                HostDisplayRow::RepoHeader { repo_ix: 1 },
                HostDisplayRow::Worktree {
                    repo_ix: 1,
                    wt_ix: 0,
                    row_ix: 2,
                },
                HostDisplayRow::Worktree {
                    repo_ix: 1,
                    wt_ix: 1,
                    row_ix: 3,
                },
                HostDisplayRow::Worktree {
                    repo_ix: 1,
                    wt_ix: 2,
                    row_ix: 4,
                },
            ]
        );
    }

    #[test]
    fn parse_sizes_only_ignores_banner_and_converts_kb_to_bytes() {
        let out = "\nWelcome banner\nS\t42\t/srv/repo\nS\t10\t/srv/repo with spaces\n";
        let map = parse_sizes_only(out);
        assert_eq!(map.get(Path::new("/srv/repo")), Some(&(42 * 1024)));
        assert_eq!(
            map.get(Path::new("/srv/repo with spaces")),
            Some(&(10 * 1024))
        );
    }

    #[test]
    fn apply_probed_sizes_subtracts_nested_worktrees_from_main() {
        let mut repos = vec![repo(
            "/srv/app",
            vec![
                worktree("/srv/app", true, None),
                worktree("/srv/app/.claude/worktrees/agent", false, None),
                worktree("/srv/app-sibling", false, None),
            ],
        )];
        let probed = HashMap::from([
            (PathBuf::from("/srv/app"), 1_000_000),
            (PathBuf::from("/srv/app/.claude/worktrees/agent"), 400_000),
            (PathBuf::from("/srv/app-sibling"), 200_000),
        ]);
        apply_probed_sizes(&mut repos, &probed);

        let main = repos[0].worktrees.iter().find(|w| w.info.is_main).unwrap();
        let nested = repos[0]
            .worktrees
            .iter()
            .find(|w| w.info.path == Path::new("/srv/app/.claude/worktrees/agent"))
            .unwrap();
        assert_eq!(nested.size_bytes, Some(400_000));
        assert_eq!(
            main.size_bytes,
            Some(600_000),
            "nested worktree size must be subtracted from main so it is not double-counted"
        );
    }

    #[test]
    fn remove_paths_optimistically_drops_deleted_worktrees_immediately() {
        let mut repos = vec![repo(
            "/srv/app",
            vec![
                worktree("/srv/app", true, Some(500)),
                worktree("/srv/app-a", false, Some(200)),
                worktree("/srv/app-b", false, Some(100)),
            ],
        )];
        remove_paths_optimistically(&mut repos, &HashSet::from([PathBuf::from("/srv/app-a")]));
        let paths: Vec<&Path> = repos[0]
            .worktrees
            .iter()
            .map(|w| w.info.path.as_path())
            .collect();
        assert_eq!(paths, [Path::new("/srv/app"), Path::new("/srv/app-b")]);
    }
}
