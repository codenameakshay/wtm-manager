//! Remote hosts: repositories and worktrees on another machine, reached
//! with the system `ssh` binary.
//!
//! Nothing is installed on the host. Each operation is ONE `ssh <host> sh -s`
//! round trip that pipes a POSIX shell script on stdin; the script runs
//! plain `git` (and `du`) on the host and prints tab-separated records that
//! `parse_scan` / `parse_remove` turn back into typed values. Using the
//! real `ssh` keeps `~/.ssh/config` aliases, agents, ProxyJump, and
//! known_hosts working for free.
//!
//! Connections run with `BatchMode=yes`: there is no password prompt, so a
//! host must accept key-based login and already be in known_hosts. Set
//! `$WTM_SSH` to use a different ssh program.
//!
//! Hosts are persisted in `hosts.json` next to the GUI's `repos.json`, so the
//! CLI and the app share one list.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::process::Stdio;

use serde::{Deserialize, Serialize};

use crate::commands::prune::{self, PruneCandidate};
use crate::config;
use crate::error::{Error, Result};
use crate::model::{WorktreeInfo, WorktreeStatus};
use crate::registry;

const HOSTS_FILENAME: &str = "hosts.json";
const SCHEMA_VERSION: u32 = 1;

/// A machine whose repositories wtm can list and clean up over ssh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    /// Unique label, used by `wtm host <name>` and shown in the app.
    pub name: String,
    /// What `ssh` connects to: a `~/.ssh/config` alias, `user@host`, or
    /// `ssh://user@host:port`.
    pub destination: String,
    /// Directories searched for repositories. Empty means the remote home
    /// directory. A leading `~/` is the remote home.
    #[serde(default)]
    pub roots: Vec<String>,
}

impl Host {
    /// Validate user input into a host.
    pub fn new(name: &str, destination: &str, roots: Vec<String>) -> Result<Host> {
        let name = name.trim();
        let destination = destination.trim();
        if name.is_empty() || name.contains(char::is_whitespace) {
            return Err(Error::Other(
                "host name must be non-empty and contain no spaces".to_string(),
            ));
        }
        if destination.is_empty()
            || destination.starts_with('-')
            || destination.contains(char::is_whitespace)
        {
            return Err(Error::Other(format!(
                "invalid ssh destination '{destination}' (use an ssh alias, user@host, or ssh://user@host:port)"
            )));
        }
        let roots: Vec<String> = roots
            .iter()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect();
        if let Some(root) = roots
            .iter()
            .find(|r| r.contains('\n') || r.starts_with('-'))
        {
            return Err(Error::Other(format!(
                "invalid root '{root}' (a root cannot start with '-' or contain a newline)"
            )));
        }
        Ok(Host {
            name: name.to_string(),
            destination: destination.to_string(),
            roots,
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HostsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    hosts: Vec<Host>,
}

fn hosts_path() -> Option<PathBuf> {
    Some(config::global_config_dir()?.join(HOSTS_FILENAME))
}

/// Saved hosts in the order they were added. A missing, corrupt, or
/// newer-schema file reads as empty.
pub fn load_hosts() -> Vec<Host> {
    load_hosts_for_update().unwrap_or_default()
}

/// Saved hosts, or an error when the file exists but cannot be trusted, so a
/// write never replaces a hand-edited or newer file with a partial list.
fn load_hosts_for_update() -> Result<Vec<Host>> {
    let Some(path) = hosts_path() else {
        return Ok(Vec::new());
    };
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    match serde_json::from_str::<HostsFile>(&raw) {
        Ok(file) if file.version <= SCHEMA_VERSION => Ok(file.hosts),
        Ok(file) => Err(Error::Config(format!(
            "{} was written by a newer wtm (schema {})",
            path.display(),
            file.version
        ))),
        Err(e) => Err(Error::Config(format!("{}: {e}", path.display()))),
    }
}

fn save_hosts(hosts: Vec<Host>) -> Result<()> {
    let Some(path) = hosts_path() else {
        return Err(Error::Other(
            "cannot resolve the wtm config directory".to_string(),
        ));
    };
    registry::write_json_atomic(
        &path,
        &HostsFile {
            version: SCHEMA_VERSION,
            hosts,
        },
    )
}

/// Add `host`, or replace the saved host with the same name.
pub fn upsert_host(host: Host) -> Result<()> {
    let mut hosts = load_hosts_for_update()?;
    match hosts.iter_mut().find(|h| h.name == host.name) {
        Some(existing) => *existing = host,
        None => hosts.push(host),
    }
    save_hosts(hosts)
}

/// Forget a saved host. Nothing on the host is touched.
pub fn forget_host(name: &str) -> Result<bool> {
    let mut hosts = load_hosts_for_update()?;
    let before = hosts.len();
    hosts.retain(|h| h.name != name);
    if hosts.len() == before {
        return Ok(false);
    }
    save_hosts(hosts)?;
    Ok(true)
}

/// The saved host called `name`.
pub fn find_host(name: &str) -> Result<Host> {
    load_hosts()
        .into_iter()
        .find(|h| h.name == name)
        .ok_or_else(|| {
            Error::Other(format!(
                "no host named '{name}' (add one with `wtm host add {name} <destination>`)"
            ))
        })
}

/// One non-bare repository found on a host.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteRepo {
    /// Directory name of the main working tree.
    pub name: String,
    /// Main working tree path on the host.
    pub path: PathBuf,
    /// Main worktree first, then linked worktrees in git's order.
    pub worktrees: Vec<RemoteWorktree>,
    /// `prune.protected_branches` from the local global config merged with
    /// this repository's `.worktree.toml` and `.worktree.local.toml` on the
    /// host, as `wtm prune` would resolve it there. `Err` says which config
    /// entry hides the list; nothing may be deleted by branch then.
    #[serde(skip)]
    pub protected_branches: std::result::Result<Vec<String>, String>,
}

impl RemoteRepo {
    /// Disk usage of every worktree whose size is known.
    pub fn size_bytes(&self) -> u64 {
        self.worktrees.iter().filter_map(|w| w.size_bytes).sum()
    }
}

/// A worktree on a host, with its disk usage.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteWorktree {
    #[serde(flatten)]
    pub info: WorktreeInfo,
    /// `du` of the worktree directory. For the main worktree this includes
    /// `.git` but excludes linked worktrees nested inside it. `None` when the
    /// directory is missing or sizes were skipped.
    pub size_bytes: Option<u64>,
}

/// List every repository under the host's roots with worktree status and,
/// when `with_sizes`, disk usage. One ssh round trip.
/// A repository whose config hides its protected branches is still listed;
/// see [`RemoteRepo::protected_branches`].
pub fn scan(host: &Host, with_sizes: bool) -> Result<Vec<RemoteRepo>> {
    let output = run_script(host, &scan_script(&host.roots, with_sizes))?;
    Ok(resolve_scanned_repos(parse_scan(&output)))
}

/// Scan a single repository at `repo_path` on `host` directly, without
/// searching `host.roots`. Returns `Ok(None)` when `repo_path` is not a
/// non-bare main repository on the host. One ssh round trip.
pub fn scan_repo(host: &Host, repo_path: &Path, with_sizes: bool) -> Result<Option<RemoteRepo>> {
    let output = run_script(host, &scan_repo_script(repo_path, with_sizes))?;
    let repos = resolve_scanned_repos(parse_scan(&output));
    Ok(repos.into_iter().next())
}

/// Lightweight status-less, size-less scan of all repositories under
/// `host.roots`. Used as the missing-directory fallback for `host rm` so it
/// does not compute `git status`, `for-each-ref`, or `du` across the host.
pub(crate) fn scan_light(host: &Host) -> Result<Vec<RemoteRepo>> {
    let output = run_script(host, &scan_light_script(&host.roots))?;
    Ok(resolve_scanned_repos(parse_scan(&output)))
}

/// Compute disk usage (`du -sk`) in bytes for each existing directory in
/// `paths` on `host`, in one ssh round trip using a bounded parallel job pool.
/// Paths that do not exist on the host are omitted from the returned list.
pub fn scan_sizes_only(host: &Host, paths: &[PathBuf]) -> Result<Vec<(PathBuf, u64)>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let output = run_script(host, &sizes_only_script(paths))?;
    Ok(parse_sizes_only(&output))
}

fn resolve_scanned_repos(parsed: Vec<(RemoteRepo, RepoConfigText)>) -> Vec<RemoteRepo> {
    parsed
        .into_iter()
        .map(|(mut repo, files)| {
            let config = config::load_with_repo_files(
                &repo.path,
                files.repo.as_deref(),
                files.local.as_deref(),
            );
            repo.protected_branches = match files.unreadable {
                Some(name) => Err(format!(
                    "can't tell which branches are protected, so nothing was deleted. Fix this first:\n  {}: can't be read on the host",
                    repo.path.join(name).display()
                )),
                None => config
                    .require_protected_branches()
                    .map(|()| config.prune.protected_branches)
                    .map_err(|e| e.to_string()),
            };
            repo
        })
        .collect()
}

/// Biggest first: repositories by total size, and within each, the main
/// worktree then linked worktrees by size (unknown sizes last). Ties sort by
/// path so the order is stable across rescans.
pub fn sort_by_size(repos: &mut [RemoteRepo]) {
    for repo in repos.iter_mut() {
        repo.worktrees.sort_by(|a, b| {
            b.info
                .is_main
                .cmp(&a.info.is_main)
                .then_with(|| b.size_bytes.cmp(&a.size_bytes))
                .then_with(|| a.info.path.cmp(&b.info.path))
        });
    }
    repos.sort_by(|a, b| {
        b.size_bytes()
            .cmp(&a.size_bytes())
            .then_with(|| a.path.cmp(&b.path))
    });
}

/// Prune candidates for a scanned repository, with the same rules as
/// `wtm prune` (the main worktree and protected branches are never
/// selected). Fails when the repository's protected branches are unknown.
pub fn prune_candidates(
    repo: &RemoteRepo,
    merged: bool,
    gone: bool,
    detached: bool,
) -> Result<Vec<PruneCandidate>> {
    let infos: Vec<WorktreeInfo> = repo.worktrees.iter().map(|w| w.info.clone()).collect();
    Ok(prune::candidates(
        &infos,
        known_protected(&repo.protected_branches)?,
        merged,
        gone,
        detached,
        false,
    ))
}

fn known_protected(branches: &std::result::Result<Vec<String>, String>) -> Result<&[String]> {
    match branches {
        Ok(branches) => Ok(branches),
        Err(message) => Err(Error::Other(message.clone())),
    }
}

/// What happened to one removal target.
#[derive(Debug, Clone, Serialize)]
pub struct RemoveOutcome {
    pub path: PathBuf,
    pub removed: bool,
    /// git's error when not removed, or a note (such as a kept branch) when
    /// removed.
    pub message: Option<String>,
}

/// Remove worktrees of the repository at `repo_path` on the host, deleting
/// each candidate's branch when `delete_branch` is set and the branch still
/// points at the scanned `head`, then run `git worktree prune`. Removal goes through `git worktree remove`, so git
/// refuses dirty worktrees unless `force`, and never deletes a directory it
/// does not manage. One ssh round trip; per-target failures are reported in
/// the outcomes, not as an `Err`.
pub fn remove_worktrees(
    host: &Host,
    repo_path: &Path,
    targets: &[PruneCandidate],
    force: bool,
) -> Result<Vec<RemoveOutcome>> {
    Ok(
        remove_worktrees_batch(host, &[(repo_path, targets)], force)?
            .into_iter()
            .next()
            .unwrap_or_default(),
    )
}

/// Remove worktrees across multiple repositories on `host` in ONE ssh round
/// trip. Each entry in `batches` is `(repo_path, targets)`; returns one
/// `Vec<RemoveOutcome>` per batch in the same order.
///
/// Within each repository, branches eligible for deletion are removed with a
/// single batched `git branch -D` call (falling back to per-branch deletion
/// only if the batch fails so each failure is attributed accurately), followed
/// by one `git worktree prune`.
pub fn remove_worktrees_batch(
    host: &Host,
    batches: &[(&Path, &[PruneCandidate])],
    force: bool,
) -> Result<Vec<Vec<RemoveOutcome>>> {
    let mut partitioned: Vec<(&Path, Vec<&PruneCandidate>, Vec<&PruneCandidate>)> =
        Vec::with_capacity(batches.len());
    for (repo_path, targets) in batches {
        let (main, linked): (Vec<&PruneCandidate>, Vec<&PruneCandidate>) =
            targets.iter().partition(|t| t.info.is_main);
        partitioned.push((*repo_path, main, linked));
    }

    let ssh_batches: Vec<(&Path, &[&PruneCandidate])> = partitioned
        .iter()
        .filter(|(_, _, linked)| !linked.is_empty())
        .map(|(repo_path, _, linked)| (*repo_path, linked.as_slice()))
        .collect();

    let reported = if ssh_batches.is_empty() {
        Vec::new()
    } else {
        let output = run_script(host, &remove_batch_script(&ssh_batches, force))?;
        parse_remove(&output)
    };

    let mut all_outcomes = Vec::with_capacity(partitioned.len());
    for (_, main, linked) in partitioned {
        let mut outcomes: Vec<RemoveOutcome> = linked
            .iter()
            .map(|t| {
                reported
                    .iter()
                    .find(|o| o.path == t.info.path)
                    .cloned()
                    .unwrap_or_else(|| RemoveOutcome {
                        path: t.info.path.clone(),
                        removed: false,
                        message: Some("the host did not report a result".to_string()),
                    })
            })
            .collect();
        outcomes.extend(main.iter().map(|t| {
            RemoveOutcome {
                path: t.info.path.clone(),
                removed: false,
                message: Some(
                    Error::MainWorktree {
                        action: "remove".to_string(),
                    }
                    .to_string(),
                ),
            }
        }));
        all_outcomes.push(outcomes);
    }
    Ok(all_outcomes)
}

/// Result of a targeted single-path `wtm host rm`.
#[derive(Debug, Clone)]
pub(crate) struct TargetedRemove {
    pub path: PathBuf,
    pub display_name: String,
    pub branch: Option<String>,
    pub branch_deleted: bool,
    pub message: Option<String>,
}

/// Re-read the protected branches for `repo_paths` on `host` (merging the
/// local global config with each repository's `.worktree.toml` and
/// `.worktree.local.toml` on the host) in one lightweight ssh round trip.
/// Used before executing a confirmed removal so config changes made while
/// the confirmation was open take effect.
pub fn read_protected_branches(
    host: &Host,
    repo_paths: &[&Path],
) -> Result<HashMap<PathBuf, std::result::Result<Vec<String>, String>>> {
    if repo_paths.is_empty() {
        return Ok(HashMap::new());
    }
    config::load_global().require_protected_branches()?;
    let args: Vec<String> = repo_paths
        .iter()
        .map(|p| sh_quote(&p.to_string_lossy()))
        .collect();
    let script = format!(
        "{SCRIPT_PRELUDE}set -- {}\nfor repo in \"$@\"; do\n  printf 'R\\t%s\\n' \"$repo\"\n  config_files \"$repo\"\ndone\n",
        args.join(" ")
    );
    let output = run_script(host, &script)?;
    Ok(resolve_scanned_repos(parse_scan(&output))
        .into_iter()
        .map(|repo| (repo.path, repo.protected_branches))
        .collect())
}

/// Remove a single worktree at `path` on `host` without running a full-VPS
/// scan. Probes `path` directly via `git rev-parse --git-common-dir
/// --show-toplevel`, enforces main-worktree and `protected_branches` rules
/// identically to `scan` + `remove_worktrees`, and falls back to a status-less
/// root scan ONLY when `path` does not exist on the host (missing directory).
pub(crate) fn remove_worktree_targeted(
    host: &Host,
    path: &Path,
    force: bool,
    with_branch: bool,
) -> Result<TargetedRemove> {
    if !path.to_string_lossy().starts_with('/') {
        return Err(Error::Other(format!(
            "remote worktree path '{}' must be an absolute path (starting with '/')",
            path.display()
        )));
    }
    let config = config::load_global();
    config.require_protected_branches()?;
    let global_protected = if with_branch {
        config.prune.protected_branches
    } else {
        Vec::new()
    };

    let output = run_script(
        host,
        &targeted_rm_script(path, force, with_branch, &global_protected),
    )?;
    match parse_targeted_rm(&output) {
        TargetedRmReply::Missing => remove_missing_via_light_scan(host, path, force, with_branch),
        TargetedRmReply::NotFound => Err(Error::Other(format!(
            "no worktree at {} on {}",
            path.display(),
            host.name
        ))),
        TargetedRmReply::Main => Err(Error::MainWorktree {
            action: "remove".to_string(),
        }),
        TargetedRmReply::Protected(branch) => Err(Error::ProtectedBranch(branch)),
        TargetedRmReply::NeedConfig => {
            let repos = resolve_scanned_repos(parse_scan(&output));
            let Some(repo) = repos.into_iter().next() else {
                return Err(Error::Other(format!(
                    "no worktree at {} on {}",
                    path.display(),
                    host.name
                )));
            };
            let Some(worktree) = repo.worktrees.into_iter().next() else {
                return Err(Error::Other(format!(
                    "no worktree at {} on {}",
                    path.display(),
                    host.name
                )));
            };
            remove_resolved_worktree(
                host,
                &repo.path,
                &repo.protected_branches,
                worktree,
                force,
                with_branch,
            )
        }
        TargetedRmReply::Ok {
            path: wt_path,
            branch,
            note,
        } => {
            let display_name = branch.clone().unwrap_or_else(|| {
                wt_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| wt_path.display().to_string())
            });
            let delete_branch = with_branch && branch.is_some();
            let branch_deleted = delete_branch && note.is_none();
            Ok(TargetedRemove {
                path: wt_path,
                display_name,
                branch,
                branch_deleted,
                message: note,
            })
        }
        TargetedRmReply::Err { message } => Err(Error::Other(message)),
    }
}

fn remove_missing_via_light_scan(
    host: &Host,
    path: &Path,
    force: bool,
    with_branch: bool,
) -> Result<TargetedRemove> {
    let repos = scan_light(host)?;
    for repo in repos {
        for w in repo.worktrees {
            if w.info.path == path {
                return remove_resolved_worktree(
                    host,
                    &repo.path,
                    &repo.protected_branches,
                    w,
                    force,
                    with_branch,
                );
            }
        }
    }
    Err(Error::Other(format!(
        "no worktree at {} on {}",
        path.display(),
        host.name
    )))
}

fn remove_resolved_worktree(
    host: &Host,
    repo_path: &Path,
    protected_branches: &std::result::Result<Vec<String>, String>,
    worktree: RemoteWorktree,
    force: bool,
    with_branch: bool,
) -> Result<TargetedRemove> {
    if worktree.info.is_main {
        return Err(Error::MainWorktree {
            action: "remove".to_string(),
        });
    }
    let protected = known_protected(protected_branches)?;
    let branch = worktree.info.branch.clone();
    if let Some(b) = branch.as_deref().filter(|_| with_branch) {
        if protected.iter().any(|p| p == b) {
            return Err(Error::ProtectedBranch(b.to_string()));
        }
    }
    let display_name = worktree.info.display_name().to_string();
    let delete_branch = with_branch && branch.is_some();
    let wt_path = worktree.info.path.clone();
    let candidate = PruneCandidate {
        info: worktree.info,
        reasons: Vec::new(),
        delete_branch,
    };
    let outcome = remove_worktrees(host, repo_path, &[candidate], force)?
        .into_iter()
        .next()
        .expect("one target produces one outcome");
    if !outcome.removed {
        return Err(Error::Other(
            outcome
                .message
                .unwrap_or_else(|| "remove failed".to_string()),
        ));
    }
    let branch_deleted = delete_branch && outcome.message.is_none();
    Ok(TargetedRemove {
        path: wt_path,
        display_name,
        branch,
        branch_deleted,
        message: outcome.message,
    })
}

/// Round `bytes` to a short human size such as `812 KB` or `4.2 GB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Options that override the user's ssh config for these one-shot scripts:
/// - `RemoteCommand=none`: a configured `RemoteCommand` makes ssh refuse the
///   `sh -s` command.
/// - `ClearAllForwardings=yes`: a configured `RemoteForward` fails when
///   another session already holds the port (ssh exits under
///   `ExitOnForwardFailure`), and would otherwise tie the port to wtm's
///   shared connection for `ControlPersist`.
/// - `-a -x`: the scripts need neither the agent nor X11 on the host.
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

/// Reuse one connection for the app's scan, remove, rescan sequence. The
/// socket lives in `~/.ssh` (private to the user) when `~/.ssh` exists and
/// fits inside a Unix socket path (104 bytes on macOS), otherwise falls back
/// to a private `0o700` directory `/tmp/wtm-ssh-<euid>/%C` verified to be
/// owned by the current effective UID and not a symlink.
/// ssh first binds `<ControlPath>.<16 random chars>`: `%C` is 40 hex chars
/// plus 17 bytes for the `.` and 16 random chars.
#[cfg(unix)]
const MUX_PATH_OVERHEAD: usize = "/.ssh/wtm-".len() + 40 + 17;
#[cfg(unix)]
const MUX_FALLBACK_SUFFIX_OVERHEAD: usize = "/".len() + 40 + 17;
#[cfg(unix)]
const SOCKET_PATH_MAX: usize = 104;

#[cfg(unix)]
fn ensure_private_mux_dir(dir: &Path, euid: u32) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return false,
    }

    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    let ft = meta.file_type();
    if ft.is_symlink() || !ft.is_dir() || meta.uid() != euid {
        return false;
    }
    if (meta.permissions().mode() & 0o077) != 0 {
        if std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_err() {
            return false;
        }
        let Ok(rechecked) = std::fs::symlink_metadata(dir) else {
            return false;
        };
        if rechecked.file_type().is_symlink()
            || !rechecked.file_type().is_dir()
            || rechecked.uid() != euid
            || (rechecked.permissions().mode() & 0o077) != 0
        {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn resolve_mux_control_path(
    home_dir: Option<&Path>,
    fallback_base: &Path,
    euid: u32,
) -> Option<String> {
    if let Some(home) = home_dir {
        if home.as_os_str().len() + MUX_PATH_OVERHEAD <= SOCKET_PATH_MAX
            && home.join(".ssh").is_dir()
        {
            return Some("~/.ssh/wtm-%C".to_string());
        }
    }
    let fallback_dir = fallback_base.join(format!("wtm-ssh-{euid}"));
    let dir_str = fallback_dir.to_str()?;
    if dir_str.len() + MUX_FALLBACK_SUFFIX_OVERHEAD > SOCKET_PATH_MAX {
        return None;
    }
    if ensure_private_mux_dir(&fallback_dir, euid) {
        Some(format!("{dir_str}/%C"))
    } else {
        None
    }
}

/// The ssh program to run: `$WTM_SSH`, else `ssh`.
pub fn ssh_program() -> OsString {
    let program = std::env::var_os("WTM_SSH").filter(|p| !p.is_empty());
    // Lets `WTM_SSH=C:\tools\my-ssh` find `my-ssh.cmd`, as a shell would.
    #[cfg(windows)]
    let program = program.map(|p| {
        crate::platform::with_executable_extension(Path::new(&p)).map_or(p, PathBuf::into_os_string)
    });
    program.unwrap_or_else(|| OsString::from("ssh"))
}

#[cfg(unix)]
fn share_connection(cmd: &mut Command) {
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    // SAFETY: `geteuid()` is always safe to call and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if let Some(control_path) = resolve_mux_control_path(home.as_deref(), Path::new("/tmp"), euid) {
        cmd.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={control_path}"),
            "-o",
            "ControlPersist=60",
        ]);
    }
}

/// Connect to `host` and check that it has what wtm's scripts need.
pub fn check(host: &Host) -> Result<()> {
    run_script(host, SCRIPT_PRELUDE).map(|_| ())
}

/// Run a POSIX shell script on `host` and return what it printed.
pub fn run_script(host: &Host, script: &str) -> Result<String> {
    let program = ssh_program();
    let mut cmd = crate::platform::command(&program);
    cmd.args(SSH_OPTIONS);
    // Connection sharing needs Unix sockets, which Windows OpenSSH lacks; each
    // script opens its own connection there.
    #[cfg(unix)]
    share_connection(&mut cmd);
    cmd.arg("--")
        .arg(&host.destination)
        .arg("sh -s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| Error::Remote {
        host: host.name.clone(),
        message: if cfg!(windows) && e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "could not run {}: {e} (install the OpenSSH client, or set WTM_SSH to its ssh.exe)",
                program.to_string_lossy()
            )
        } else {
            format!("could not run {}: {e}", program.to_string_lossy())
        },
    })?;

    let mut stdin = child.stdin.take().expect("stdin is piped");
    let script = script.to_owned();
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let output = child.wait_with_output()?;
    let _ = writer.join();

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let message = if output.status.code() == Some(255) {
        let next = next_step(&stderr, &host.destination);
        if stderr.is_empty() {
            format!("ssh failed\nNext step: {next}")
        } else {
            format!("{stderr}\nNext step: {next}")
        }
    } else if stderr.is_empty() {
        format!("remote script failed with {}", output.status)
    } else {
        stderr
    };
    Err(Error::Remote {
        host: host.name.clone(),
        message,
    })
}

/// What to do about a connection that `ssh` itself could not make (it exits
/// 255 for all of those), judged from what it said.
fn next_step(stderr: &str, destination: &str) -> String {
    let stderr = stderr.to_lowercase();
    let said = |phrases: &[&str]| phrases.iter().any(|p| stderr.contains(p));
    if said(&["remote host identification has changed"]) {
        "the machine's host key is not the one you accepted before. Ask whoever runs it if that is expected, then remove the old key as described above.".to_string()
    } else if said(&["host key verification failed"]) {
        format!("run `ssh {destination}` in a terminal once and accept the host key.")
    } else if said(&[
        "permission denied",
        "no more authentication methods",
        "too many authentication failures",
        "authentication failed",
    ]) {
        format!("wtm can't type a password, so this host needs a key login. `ssh-copy-id {destination}` copies your key there; `ssh {destination}` must then connect without asking for anything.")
    } else if said(&["could not resolve hostname"]) {
        "check the address. Use a name from ~/.ssh/config, user@host, or an IP address.".to_string()
    } else if said(&[
        "timed out",
        "connection refused",
        "no route to host",
        "unreachable",
        "host is down",
    ]) {
        "check that the machine is on, that you can reach its network, and that it accepts ssh on this port.".to_string()
    } else {
        format!("run `ssh {destination}` in a terminal to see what is wrong.")
    }
}

/// Single-quote `s` for POSIX `sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `~` and `~/…` are the remote home; anything else is quoted verbatim.
fn sh_root(root: &str) -> String {
    if root == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = root.strip_prefix("~/") {
        format!("\"$HOME\"/{}", sh_quote(rest))
    } else {
        sh_quote(root)
    }
}

/// Starts with a newline so login-script output that lacks one cannot glue
/// itself to the first record.
const SCRIPT_PRELUDE: &str = r#"echo
LC_ALL=C
GIT_OPTIONAL_LOCKS=0
export LC_ALL GIT_OPTIONAL_LOCKS
command -v git >/dev/null 2>&1 || { echo "git is not installed on this host" >&2; exit 1; }
tab=$(printf '\t')
nl='
'
oneline() { printf '%s' "$1" | tr '\t\n' '  '; }
config_files() {
  for f in .worktree.toml .worktree.local.toml; do
    [ -e "$1/$f" ] || continue
    printf 'F\t%s\n' "$f"
    if [ -f "$1/$f" ] && [ -r "$1/$f" ]; then
      while IFS= read -r cline || [ -n "$cline" ]; do printf 'T\t%s\n' "$cline"; done < "$1/$f"
    else
      printf 'X\n'
    fi
  done
}
"#;

/// The rules of [`crate::landing`] for a host, where only `git` and `awk` are
/// there to apply them. A squash merge is only recognized when one commit of the
/// base took every file the branch touched from the fork's version to the
/// branch's version; anything else is kept.
const JUDGE_HELPERS: &str = r#"
# unreachable REPO TIP BRANCH LIST: commits that would be lost without BRANCH
# and the branches in LIST (index<TAB>branch<TAB>path lines).
unreachable() {
  {
    printf '%s\n' "$2"
    git -C "$1" for-each-ref --format='%(refname)%09^%(objectname)' refs/heads refs/remotes refs/tags |
      awk -F'\t' -v own="refs/heads/$3" -v list="$4" '
        BEGIN {
          skip[own] = 1
          while (list != "" && (getline line < list) > 0) { split(line, f, "\t"); skip["refs/heads/" f[2]] = 1 }
        }
        !($1 in skip) { print $2 }'
  } | git -C "$1" rev-list --count --stdin 2>/dev/null
}
# landed REPO BASE TIP: did TIP land in BASE as one commit?
landed() {
  _fork=$(git -C "$1" merge-base "$2" "$3" 2>/dev/null) || return 1
  # A file that was changed and changed back leaves no trace in the total.
  _files=$(git -C "$1" diff-tree -r --name-only "$_fork" "$3" 2>/dev/null)
  _touched=$(git -C "$1" log --no-renames --name-only --format= "$_fork..$3" --not "$2" 2>/dev/null | sed '/^$/d' | sort -u)
  [ "$_touched" = "$(printf '%s\n' "$_files" | sort -u)" ] || return 1
  _want=$(git -C "$1" diff-tree -r "$_fork" "$3" 2>/dev/null)
  [ -n "$_want" ] || return 1
  {
    printf '%s\n=\n' "$_want"
    git -C "$1" -c log.showSignature=false log --first-parent -m --raw --no-abbrev --no-renames \
      --format=tformat:@ -n 2000 "$_fork..$2" 2>/dev/null
  } | awk '
    !base { if ($0 == "=") base = 1; else want = want $0 "\n"; next }
    $0 == "@" { if (got == want) hit = 1; got = ""; next }
    $0 != "" { got = got $0 "\n" }
    END { if (got == want) hit = 1; exit !hit }'
}
find_base() {
  for _b in refs/remotes/origin/HEAD refs/remotes/origin/main refs/remotes/origin/master HEAD; do
    git -C "$1" rev-parse -q --verify "$_b^{commit}" 2>/dev/null && return 0
  done
  return 1
}
# loss REPO TIP BRANCH LIST: prints why TIP must stay, or nothing.
loss() {
  _n=$(unreachable "$1" "$2" "$3" "$4")
  [ "$_n" = 0 ] && return 0
  _base=$(find_base "$1") && landed "$1" "$_base" "$2" && return 0
  printf '%s commit(s) exist nowhere else (latest: %s); push them, or use --force to delete them' \
    "${_n:-its}" "$(git -C "$1" log -1 --format='%h %s' "$2" 2>/dev/null)"
}
# tidy REPO: `git worktree prune`, unless that drops the only pointer to commits.
tidy() {
  for _d in "$1"/.git/worktrees/*/; do
    [ -f "$_d/HEAD" ] && [ -f "$_d/gitdir" ] || continue
    [ -e "$(cat "$_d/gitdir")" ] && continue
    _h=$(cat "$_d/HEAD")
    case $_h in ref:*) continue ;; esac
    [ -z "$(loss "$1" "$_h" '' '')" ] || return 0
  done
  git -C "$1" worktree prune >/dev/null 2>&1
}
# judge: for the worktree of scan_wt_job, sets _new and _uniq, and _merged
# after a squash merge.
judge() {
  _new=0; _uniq=
  [ "$_main" = 0 ] && [ -n "$_head" ] && [ -n "$base" ] || return 0
  _in=0; git -C "$repo" merge-base --is-ancestor "$_head" "$base" 2>/dev/null && _in=1
  _own=0; _gone=0
  if [ -n "$_branch" ]; then
    _log=$repo/.git/logs/refs/heads/$_branch
    if [ "$(git -C "$repo" config --get "branch.$_branch.merge")" = "refs/heads/$_branch" ] &&
      [ "$(git -C "$repo" config --get "branch.$_branch.remote")" != . ]; then _own=1; fi
    if [ "$(git -C "$repo" for-each-ref --format='%(upstream:track,nobracket)' "refs/heads/$_branch")" = gone ]; then _gone=1; fi
  else
    _log=$(git -C "$_wt" rev-parse --git-dir 2>/dev/null)/logs/HEAD
  fi
  _how=unknown
  if [ -f "$_log" ]; then
    _how=$(awk -F'\t' -v tip="$_head" '
      function made(msg, id,   verb, detail) {
        verb = msg; sub(/[ :].*/, "", verb)
        if (verb == "commit") return 1
        if (verb !~ /^(cherry-pick|revert|am|merge|pull|rebase)$/) return 0
        if (msg ~ / onto [0-9a-f]+$/) { sub(/.* onto /, "", msg); return msg != id }
        detail = msg; sub(/^[^:]*: */, "", detail)
        return tolower(detail) !~ /^(fast-forward|checkout |returning to )/
      }
      { split($1, ids, " ") }
      ids[1] != ids[2] { before = before || last; last = made($2, ids[2]); id = ids[2]; moved = 1 }
      END {
        if (!moved) print "expired"
        else if (id != tip) print "unknown"
        else if (last) print "made"
        else if (before) print "after"
        else print "moved"
      }' "$_log" 2>/dev/null)
  fi
  _side=1
  if [ "$_in" = 1 ] && git -C "$repo" rev-list --first-parent "$base" 2>/dev/null | grep -qx "$_head"; then _side=0; fi
  _done=0
  case $_own$_gone$_how in
    ??made|11expired) _done=1 ;;
    ??after|??expired|1?moved|1?unknown) _done=$_side ;;
  esac
  if [ "$_done" = 0 ] && ! { [ "$_how" = unknown ] && [ "$_in" = 0 ]; }; then _new=1; fi
  _here=$_in
  if [ "$_in" = 0 ] && landed "$repo" "$base" "$_head"; then _here=1; _merged=$_done; fi
  if [ -z "$_branch" ] || [ "$_gone" = 1 ]; then
    if [ "$_here" = 1 ]; then _uniq=0; else _uniq=$(unreachable "$repo" "$_head" "$_branch" ''); fi
  fi
}
"#;

/// Shared POSIX `sh` helpers for full-host and single-repo scans:
/// - `R<TAB>path` starts a repository.
/// - `F<TAB>name` / `T<TAB>line` capture `.worktree.toml` and `.worktree.local.toml`;
///   `X` after an `F` says the file is there but can't be read.
/// - `B<TAB>branch<TAB>short<TAB>ctime<TAB>upstream<TAB>track` comes from ONE
///   `git for-each-ref` per repo (eliminating per-worktree `log`/`for-each-ref`/`rev-list`).
/// - `K<TAB>base_name` records the resolved base ref name for merged exclusion.
/// - `M<TAB>refname` comes from ONE `git for-each-ref --merged=$base` per repo.
/// - `V<TAB>new<TAB>unique_commits<TAB>merged` follows the `W` it belongs to.
/// - `W<TAB>…` is one worktree in [`parse_worktree`] order, computed via a
///   bounded parallel job pool (up to 8 concurrent jobs writing per-job files
///   so lines never interleave and git's worktree order is preserved).
const SCAN_HELPERS: &str = r#"tmp=$(mktemp -d "${TMPDIR:-/tmp}/wtm-scan.XXXXXX") || { echo "wtm: cannot create a temp directory on the host" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT; trap 'exit 130' INT TERM HUP
reset() { wt=; head=; branch=; locked=0; lockr=; prunable=0; }
scan_wt_job() {
  _out=$1; _main=$2; _wt=$3; _head=$4; _branch=$5; _locked=$6; _lockr=$7; _prunable=$8
  _short=; _ctime=; _dirty=; _merged=0; _size=
  if [ -z "$_branch" ] && [ -n "$_head" ]; then
    _info=$(git -C "$repo" log -1 --format='%h %ct' "$_head" 2>/dev/null)
    _short=${_info% *}; _ctime=${_info#* }
  fi
  if _st=$(git -C "$_wt" status --porcelain --ignore-submodules 2>/dev/null); then
    if [ -z "$_st" ]; then
      _dirty=0
    else
      _dirty=$(printf '%s\n' "$_st" | wc -l)
      _dirty=$((_dirty))
    fi
  fi
  if [ -z "$_branch" ] && [ "$_main" = 0 ] && [ -n "$base" ] && [ -n "$_head" ]; then
    git -C "$repo" merge-base --is-ancestor "$_head" "$base" 2>/dev/null && _merged=1
  fi
  judge
  if [ "$sizes" = 1 ]; then
    if _sz=$(du -sk "$_wt" 2>/dev/null); then
      _sz=${_sz%%"$tab"*}
      while case $_sz in ' '*) _sz=${_sz# } ;; *) false ;; esac; do :; done
      _size=${_sz%% *}
    fi
  fi
  if [ -n "$_lockr" ]; then _lockr=$(oneline "$_lockr"); fi
  printf 'W\t%s\t0\t%s\t%s\t%s\t%s\t%s\t%s\t\t\t0\t%s\t%s\t%s\t%s\n' \
    "$_main" "$_locked" "$_prunable" "$_branch" "$_short" "$_ctime" \
    "$_dirty" "$_merged" "$_size" "$_lockr" "$_wt" > "$_out"
  printf 'V\t%s\t%s\t%s\n' "$_new" "$_uniq" "$_merged" >> "$_out"
}
emit_wt() {
  [ -n "$wt" ] || return 0
  idx=$((idx + 1))
  if [ -d "$wt" ]; then
    scan_wt_job "$tmp/w.$idx" "$main" "$wt" "$head" "$branch" "$locked" "$lockr" "$prunable" &
    pids="$pids $!"
    njobs=$((njobs + 1))
    if [ "$njobs" -ge 8 ]; then
      pids=${pids# }
      oldest=${pids%% *}
      case $pids in
        *' '*) pids=${pids#* } ;;
        *) pids= ;;
      esac
      wait "$oldest" 2>/dev/null
      njobs=$((njobs - 1))
    fi
  else
    _short=; _ctime=
    if [ -z "$branch" ] && [ -n "$head" ]; then
      _info=$(git -C "$repo" log -1 --format='%h %ct' "$head" 2>/dev/null)
      _short=${_info% *}; _ctime=${_info#* }
    fi
    if [ -n "$lockr" ]; then lockr=$(oneline "$lockr"); fi
    printf 'W\t%s\t1\t%s\t%s\t%s\t%s\t%s\t\t\t\t0\t0\t\t%s\t%s\n' \
      "$main" "$locked" "$prunable" "$branch" "$_short" "$_ctime" "$lockr" "$wt" > "$tmp/w.$idx"
  fi
  main=0
}
scan_one_repo() {
  repo=$1
  [ -d "$repo/.git" ] || return 0
  rp=$(git -C "$repo" rev-parse --is-inside-work-tree --git-dir 2>/dev/null) || return 0
  [ "$rp" = "true${nl}.git" ] || return 0
  printf 'R\t%s\n' "$repo"
  config_files "$repo"
  ohead=; omain=; omaster=
  git -C "$repo" for-each-ref \
    --format='%(refname)%09%(objecttype)%09%(objectname)%09%(objectname:short)%09%(committerdate:unix)%09%(upstream)%09%(upstream:track,nobracket)' \
    refs/heads/ refs/remotes/origin/HEAD refs/remotes/origin/main refs/remotes/origin/master 2>/dev/null > "$tmp/refs"
  while IFS= read -r rline; do
    ref=${rline%%"$tab"*}; rrest=${rline#*"$tab"}
    otype=${rrest%%"$tab"*}; rrest=${rrest#*"$tab"}
    oid=${rrest%%"$tab"*}; rrest=${rrest#*"$tab"}
    case $ref in
      refs/heads/*)
        printf 'B\t%s\t%s\n' "${ref#refs/heads/}" "$rrest"
        ;;
      refs/remotes/origin/HEAD)
        [ "$otype" = commit ] && ohead=$oid
        ;;
      refs/remotes/origin/main)
        [ "$otype" = commit ] && omain=$oid
        ;;
      refs/remotes/origin/master)
        [ "$otype" = commit ] && omaster=$oid
        ;;
    esac
  done < "$tmp/refs"
  { git -C "$repo" worktree list --porcelain 2>/dev/null; echo; } > "$tmp/wt"
  base=; basename=
  if [ -n "$ohead" ]; then base=$ohead; basename=origin/HEAD
  elif [ -n "$omain" ]; then base=$omain; basename=origin/main
  elif [ -n "$omaster" ]; then base=$omaster; basename=origin/master
  else
    mhead=; mbranch=
    while IFS= read -r wline; do
      case $wline in
        'HEAD '*) mhead=${wline#HEAD } ;;
        'branch refs/heads/'*) mbranch=${wline#branch refs/heads/} ;;
        '') break ;;
      esac
    done < "$tmp/wt"
    case $mhead in
      ''|0000000000000000000000000000000000000000*) ;;
      *) base=$mhead; basename=$mbranch ;;
    esac
  fi
  if [ -n "$basename" ]; then printf 'K\t%s\n' "$basename"; fi
  if [ -n "$base" ]; then
    git -C "$repo" for-each-ref --merged="$base" --format='M%09%(refname)' refs/heads/ 2>/dev/null
  fi
  main=1; idx=100000; pids=; njobs=0; reset
  while IFS= read -r line; do
    case $line in
      'worktree '*) wt=${line#worktree } ;;
      'HEAD '*) head=${line#HEAD } ;;
      'branch refs/heads/'*) branch=${line#branch refs/heads/} ;;
      locked) locked=1 ;;
      'locked '*) locked=1; lockr=${line#locked } ;;
      prunable|'prunable '*) prunable=1 ;;
      '') emit_wt; reset ;;
    esac
  done < "$tmp/wt"
  wait
  if [ "$idx" -gt 100000 ]; then
    cat "$tmp"/w.* 2>/dev/null
    rm -f "$tmp"/w.*
  fi
}
"#;

const SCAN_ROOTS_LOOP: &str = r#"for root in "$@"; do
  [ -d "$root" ] || continue
  find -H "$root" -maxdepth 5 \( -name node_modules -o -name .cache -o -name .npm \
    -o -name .cargo -o -name .rustup -o -name .local -o -name .venv -o -name .pub-cache \) -prune \
    -o -name .git -type d -print -prune 2>/dev/null
done | sort -u > "$tmp/repos"
while IFS= read -r gitdir; do
  [ -n "$gitdir" ] || continue
  scan_one_repo "${gitdir%/.git}"
done < "$tmp/repos"
"#;

/// Lightweight status-less, size-less scan across host roots: reads only
/// repo configs and `git worktree list --porcelain` (for missing-dir `host rm`).
const SCAN_LIGHT_BODY: &str = r#"tmp=$(mktemp -d "${TMPDIR:-/tmp}/wtm-lscan.XXXXXX") || { echo "wtm: cannot create a temp directory on the host" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT; trap 'exit 130' INT TERM HUP
reset() { wt=; head=; branch=; locked=0; lockr=; prunable=0; }
emit_light() {
  [ -n "$wt" ] || return 0
  missing=0; [ -d "$wt" ] || missing=1
  if [ -n "$lockr" ]; then lockr=$(oneline "$lockr"); fi
  printf 'W\t%s\t%s\t%s\t%s\t%s\t%s\t\t\t\t\t0\t0\t\t%s\t%s\n' \
    "$main" "$missing" "$locked" "$prunable" "$branch" "$head" "$lockr" "$wt"
  main=0
}
for root in "$@"; do
  [ -d "$root" ] || continue
  find -H "$root" -maxdepth 5 \( -name node_modules -o -name .cache -o -name .npm \
    -o -name .cargo -o -name .rustup -o -name .local -o -name .venv -o -name .pub-cache \) -prune \
    -o -name .git -type d -print -prune 2>/dev/null
done | sort -u > "$tmp/repos"
while IFS= read -r gitdir; do
  [ -n "$gitdir" ] || continue
  repo=${gitdir%/.git}
  rp=$(git -C "$repo" rev-parse --is-inside-work-tree --git-dir 2>/dev/null) || continue
  [ "$rp" = "true${nl}.git" ] || continue
  printf 'R\t%s\n' "$repo"
  config_files "$repo"
  { git -C "$repo" worktree list --porcelain 2>/dev/null; echo; } > "$tmp/wt"
  main=1; reset
  while IFS= read -r line; do
    case $line in
      'worktree '*) wt=${line#worktree } ;;
      'HEAD '*) head=${line#HEAD } ;;
      'branch refs/heads/'*) branch=${line#branch refs/heads/} ;;
      locked) locked=1 ;;
      'locked '*) locked=1; lockr=${line#locked } ;;
      prunable|'prunable '*) prunable=1 ;;
      '') emit_light; reset ;;
    esac
  done < "$tmp/wt"
done < "$tmp/repos"
"#;

/// Bounded parallel `du -sk` over explicit directory paths. Emits
/// `S<TAB>kb<TAB>path` in input order.
const SIZES_ONLY_BODY: &str = r#"tmp=$(mktemp -d "${TMPDIR:-/tmp}/wtm-du.XXXXXX") || { echo "wtm: cannot create a temp directory on the host" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT; trap 'exit 130' INT TERM HUP
du_job() {
  _out=$1; _p=$2
  [ -d "$_p" ] || return 0
  if _sz=$(du -sk "$_p" 2>/dev/null); then
    _sz=${_sz%%"$tab"*}
    while case $_sz in ' '*) _sz=${_sz# } ;; *) false ;; esac; do :; done
    _size=${_sz%% *}
    [ -n "$_size" ] && printf 'S\t%s\t%s\n' "$_size" "$_p" > "$_out"
  fi
}
idx=100000; pids=; njobs=0
for p in "$@"; do
  idx=$((idx + 1))
  du_job "$tmp/s.$idx" "$p" &
  pids="$pids $!"
  njobs=$((njobs + 1))
  if [ "$njobs" -ge 8 ]; then
    pids=${pids# }
    oldest=${pids%% *}
    case $pids in
      *' '*) pids=${pids#* } ;;
      *) pids= ;;
    esac
    wait "$oldest" 2>/dev/null
    njobs=$((njobs - 1))
  fi
done
wait
if [ "$idx" -gt 100000 ]; then
  cat "$tmp"/s.* 2>/dev/null
fi
"#;

fn scan_script(roots: &[String], with_sizes: bool) -> String {
    let args: Vec<String> = if roots.is_empty() {
        vec![sh_root("~")]
    } else {
        roots.iter().map(|r| sh_root(r)).collect()
    };
    format!(
        "{SCRIPT_PRELUDE}{JUDGE_HELPERS}sizes={}\nset -- {}\n{SCAN_HELPERS}{SCAN_ROOTS_LOOP}",
        u8::from(with_sizes),
        args.join(" ")
    )
}

fn scan_repo_script(repo_path: &Path, with_sizes: bool) -> String {
    format!(
        "{SCRIPT_PRELUDE}{JUDGE_HELPERS}sizes={}\n{SCAN_HELPERS}scan_one_repo {}\n",
        u8::from(with_sizes),
        sh_quote(&repo_path.to_string_lossy())
    )
}

fn scan_light_script(roots: &[String]) -> String {
    let args: Vec<String> = if roots.is_empty() {
        vec![sh_root("~")]
    } else {
        roots.iter().map(|r| sh_root(r)).collect()
    };
    format!(
        "{SCRIPT_PRELUDE}set -- {}\n{SCAN_LIGHT_BODY}",
        args.join(" ")
    )
}

fn sizes_only_script(paths: &[PathBuf]) -> String {
    let args: Vec<String> = paths
        .iter()
        .map(|p| sh_quote(&p.to_string_lossy()))
        .collect();
    format!(
        "{SCRIPT_PRELUDE}set -- {}\n{SIZES_ONLY_BODY}",
        args.join(" ")
    )
}

fn parse_sizes_only(output: &str) -> Vec<(PathBuf, u64)> {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("S\t")?;
            let (kb, path) = rest.split_once('\t')?;
            let bytes = kb.parse::<u64>().ok()?.checked_mul(1024)?;
            Some((PathBuf::from(path), bytes))
        })
        .collect()
}

/// A repository's config files as read on the host.
#[derive(Debug, Default)]
struct RepoConfigText {
    repo: Option<String>,
    local: Option<String>,
    /// A file that is there but can't be read, so its settings are unknown.
    unreadable: Option<String>,
}

/// Per-branch metadata parsed from `B<TAB>` records emitted by the batched
/// `git for-each-ref` call.
#[derive(Debug, Default)]
struct BranchMeta {
    short: Option<String>,
    head_time: Option<i64>,
    ahead: Option<usize>,
    behind: Option<usize>,
    upstream_gone: bool,
}

#[derive(Debug, Default)]
struct RepoScanMeta {
    branches: HashMap<String, BranchMeta>,
    merged: HashSet<String>,
    base_name: Option<String>,
}

/// Parse `%(upstream)` and `%(upstream:track,nobracket)` into
/// `(ahead, behind, upstream_gone)`.
fn parse_upstream_track(upstream: &str, track: &str) -> (Option<usize>, Option<usize>, bool) {
    let track = track.trim();
    if track == "gone" {
        return (None, None, true);
    }
    if upstream.is_empty() {
        return (None, None, false);
    }
    if track.is_empty() {
        return (Some(0), Some(0), false);
    }
    let mut ahead: Option<usize> = None;
    let mut behind: Option<usize> = None;
    for part in track.split(',') {
        let part = part.trim();
        if let Some(n) = part.strip_prefix("ahead ") {
            ahead = n.trim().parse().ok();
        } else if let Some(n) = part.strip_prefix("behind ") {
            behind = n.trim().parse().ok();
        }
    }
    if ahead.is_some() || behind.is_some() {
        (Some(ahead.unwrap_or(0)), Some(behind.unwrap_or(0)), false)
    } else {
        (None, None, false)
    }
}

fn apply_repo_scan_meta(repo: &mut RemoteRepo, meta: &RepoScanMeta) {
    for wt in &mut repo.worktrees {
        let Some(branch) = wt.info.branch.as_deref() else {
            continue;
        };
        if let Some(bmeta) = meta.branches.get(branch) {
            if wt.info.head.is_none() {
                wt.info.head = bmeta.short.clone();
            }
            if wt.info.head_time.is_none() {
                wt.info.head_time = bmeta.head_time;
            }
            if let Some(status) = wt.info.status.as_mut() {
                status.ahead = bmeta.ahead;
                status.behind = bmeta.behind;
                status.upstream_gone = bmeta.upstream_gone;
            }
        }
        if !wt.info.is_main {
            if let Some(status) = wt.info.status.as_mut() {
                let base = meta.base_name.as_deref();
                if base == Some(branch)
                    || base.and_then(|b| b.strip_prefix("origin/")) == Some(branch)
                {
                    (status.merged, status.new) = (false, false);
                } else if meta.merged.contains(branch) && !status.new {
                    status.merged = true;
                }
            }
        }
    }
}

/// Parse scan script output. Lines that are not records (for example
/// banner text from a login script) are ignored.
fn parse_scan(output: &str) -> Vec<(RemoteRepo, RepoConfigText)> {
    let mut repos: Vec<(RemoteRepo, RepoConfigText, RepoScanMeta)> = Vec::new();
    let mut open_file: Option<&str> = None;
    for line in output.lines() {
        if let Some(path) = line.strip_prefix("R\t") {
            let path = PathBuf::from(path);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            repos.push((
                RemoteRepo {
                    name,
                    path,
                    worktrees: Vec::new(),
                    protected_branches: Ok(Vec::new()),
                },
                RepoConfigText::default(),
                RepoScanMeta::default(),
            ));
            open_file = None;
        } else if let Some(name) = line.strip_prefix("F\t") {
            open_file = Some(name);
        } else if let Some(text) = line.strip_prefix("T\t") {
            let Some((_, files, _)) = repos.last_mut() else {
                continue;
            };
            let target = match open_file {
                Some(".worktree.toml") => &mut files.repo,
                Some(".worktree.local.toml") => &mut files.local,
                _ => continue,
            };
            let contents = target.get_or_insert_with(String::new);
            contents.push_str(text);
            contents.push('\n');
        } else if line == "X" {
            if let (Some((_, files, _)), Some(name)) = (repos.last_mut(), open_file) {
                files.unreadable = Some(name.to_string());
            }
        } else if let Some(record) = line.strip_prefix("B\t") {
            open_file = None;
            let Some((_, _, meta)) = repos.last_mut() else {
                continue;
            };
            let f: Vec<&str> = record.splitn(5, '\t').collect();
            if let [branch, short, ctime, upstream, track] = f[..] {
                let (ahead, behind, upstream_gone) = parse_upstream_track(upstream, track);
                meta.branches.insert(
                    branch.to_string(),
                    BranchMeta {
                        short: (!short.is_empty()).then(|| short.to_string()),
                        head_time: ctime.parse().ok(),
                        ahead,
                        behind,
                        upstream_gone,
                    },
                );
            }
        } else if let Some(base_name) = line.strip_prefix("K\t") {
            open_file = None;
            if let Some((_, _, meta)) = repos.last_mut() {
                meta.base_name = (!base_name.is_empty()).then(|| base_name.to_string());
            }
        } else if let Some(merged_ref) = line.strip_prefix("M\t") {
            open_file = None;
            if let Some((_, _, meta)) = repos.last_mut() {
                let branch = merged_ref.strip_prefix("refs/heads/").unwrap_or(merged_ref);
                if !branch.is_empty() {
                    meta.merged.insert(branch.to_string());
                }
            }
        } else if let Some(record) = line.strip_prefix("W\t") {
            open_file = None;
            if let (Some((repo, _, _)), Some(worktree)) = (repos.last_mut(), parse_worktree(record))
            {
                repo.worktrees.push(worktree);
            }
        } else if let Some(record) = line.strip_prefix("V\t") {
            let status = repos
                .last_mut()
                .and_then(|(repo, _, _)| repo.worktrees.last_mut())
                .and_then(|w| w.info.status.as_mut());
            let f: Vec<&str> = record.splitn(3, '\t').collect();
            if let (Some(status), [new, unique, merged]) = (status, &f[..]) {
                status.new = *new == "1";
                status.unique_commits = unique.parse().ok();
                status.merged = *merged == "1" && !status.new;
            }
        }
    }
    repos
        .into_iter()
        .map(|(mut repo, files, meta)| {
            apply_repo_scan_meta(&mut repo, &meta);
            // git reports symlink-resolved paths; use them so the repository
            // and its worktrees agree (macOS `/tmp` is `/private/tmp`).
            if let Some(main) = repo.worktrees.iter().find(|w| w.info.is_main) {
                repo.path = main.info.path.clone();
            }
            subtract_nested_sizes(&mut repo);
            (repo, files)
        })
        .collect()
}

fn parse_worktree(record: &str) -> Option<RemoteWorktree> {
    let f: Vec<&str> = record.splitn(15, '\t').collect();
    let [main, missing, locked, prunable, branch, short, time, dirty, ahead, behind, gone, merged, size_kb, lock_reason, path] =
        f[..]
    else {
        return None;
    };
    let flag = |s: &str| s == "1";
    let text = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let path = PathBuf::from(path);
    let is_main = flag(main);
    let name = if is_main {
        "main".to_string()
    } else {
        path.file_name()?.to_string_lossy().into_owned()
    };
    let status = dirty
        .parse::<usize>()
        .ok()
        .map(|dirty_count| WorktreeStatus {
            dirty: dirty_count > 0,
            dirty_count,
            ahead: ahead.parse().ok(),
            behind: behind.parse().ok(),
            upstream_gone: flag(gone),
            merged: flag(merged),
            new: false,
            unique_commits: None,
        });
    Some(RemoteWorktree {
        info: WorktreeInfo {
            name,
            path,
            branch: text(branch),
            head: text(short),
            is_main,
            is_missing: flag(missing),
            is_locked: flag(locked),
            lock_reason: flag(locked).then(|| lock_reason.to_string()),
            head_time: time.parse().ok(),
            is_prunable: flag(prunable),
            status,
        },
        size_bytes: size_kb.parse::<u64>().ok().map(|kb| kb * 1024),
    })
}

/// Linked worktrees inside the main working tree (such as
/// `.claude/worktrees/*`) are counted by `du` twice; keep them on their own
/// rows only.
fn subtract_nested_sizes(repo: &mut RemoteRepo) {
    let Some(main_index) = repo.worktrees.iter().position(|w| w.info.is_main) else {
        return;
    };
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

/// Batched multi-repo removal script. Arguments:
/// `<force_flag> (<repo> <count> (<path> <branch> <missing> <head> <detached>)*count)*`
///
/// Without the force flag, a branch to delete or a detached HEAD that holds the
/// only copy of some commits is refused before anything is removed.
///
/// Output per target (in exact input order): `OK<TAB>note<TAB>path` or
/// `ERR<TAB>message<TAB>path`. A worktree the scan saw as missing is only
/// forced when it is still gone, and a branch is only deleted while it still
/// points at the scanned commit. Eligible branches in each repo are deleted in
/// one batched `git branch -D` call, falling back to per-branch deletion if
/// the batch fails.
const REMOVE_BATCH_BODY: &str = r#"flag=$1; shift
tmp=$(mktemp -d "${TMPDIR:-/tmp}/wtm-rmb.XXXXXX") || { echo "wtm: cannot create a temp directory on the host" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT; trap 'exit 130' INT TERM HUP
delete_branches() {
  _repo=$1; _del=$2; _td=$3
  set --
  while IFS= read -r _dl; do
    _dr=${_dl#*"$tab"}
    _db=${_dr%%"$tab"*}
    set -- "$@" "$_db"
  done < "$_del"
  [ $# -gt 0 ] || return 0
  if git -C "$_repo" branch -D -- "$@" >/dev/null 2>&1; then
    while IFS= read -r _dl; do
      _di=${_dl%%"$tab"*}; _dr=${_dl#*"$tab"}
      _dp=${_dr#*"$tab"}
      printf 'OK\t\t%s\n' "$_dp" > "$_td/r.$_di"
    done < "$_del"
  else
    while IFS= read -r _dl; do
      _di=${_dl%%"$tab"*}; _dr=${_dl#*"$tab"}
      _db=${_dr%%"$tab"*}; _dp=${_dr#*"$tab"}
      if ! git -C "$_repo" show-ref --verify --quiet "refs/heads/$_db" 2>/dev/null; then
        printf 'OK\t\t%s\n' "$_dp" > "$_td/r.$_di"
      elif _bout=$(git -C "$_repo" branch -D -- "$_db" 2>&1); then
        printf 'OK\t\t%s\n' "$_dp" > "$_td/r.$_di"
      else
        _note="worktree removed, but branch $_db was kept: $_bout"
        printf 'OK\t%s\t%s\n' "$(oneline "$_note")" "$_dp" > "$_td/r.$_di"
      fi
    done < "$_del"
  fi
}
cd / || exit 1
while [ $# -ge 2 ]; do
  repo=$1; count=$2; shift 2
  idx=100000
  : > "$tmp/del"
  i=0
  while [ "$i" -lt "$count" ] && [ $# -ge 5 ]; do
    path=$1; branch=$2; missing=$3; head=$4; detached=$5; shift 5
    i=$((i + 1))
    idx=$((idx + 1))
    f=$flag
    if [ "$missing" = 1 ] && [ ! -e "$path" ]; then f=--force; fi
    # The scan can be old: the worktree may have left its branch since.
    loose=
    if [ "$detached" = 1 ]; then loose=$(git -C "$path" rev-parse HEAD 2>/dev/null) || loose=$head
    elif [ -e "$path" ] && ! git -C "$path" symbolic-ref -q HEAD >/dev/null 2>&1; then
      loose=$(git -C "$path" rev-parse HEAD 2>/dev/null)
    fi
    if [ -z "$flag" ]; then
      why=
      if [ -n "$branch" ]; then
        now=$(git -C "$repo" rev-parse -q --verify "refs/heads/$branch^{commit}" 2>/dev/null)
        why=$(loss "$repo" "$now" "$branch" "$tmp/del")
      fi
      if [ -z "$why" ] && [ -n "$loose" ]; then
        why=$(loss "$repo" "$loose" '' "$tmp/del")
      fi
      if [ -n "$why" ]; then
        printf 'ERR\t%s\t%s\n' "$(oneline "kept: $why")" "$path" > "$tmp/r.$idx"
        continue
      fi
    fi
    if out=$(git -C "$repo" worktree remove $f -- "$path" 2>&1); then
      if [ -n "$branch" ]; then
        tip=$(git -C "$repo" rev-parse -q --verify "refs/heads/$branch" 2>/dev/null)
        same=
        if [ -n "$head" ]; then
          case $tip in
            "$head"*) same=$head ;;
          esac
        fi
        if [ -z "$same" ]; then
          note="worktree removed, but branch $branch was kept: it changed since the scan"
          printf 'OK\t%s\t%s\n' "$(oneline "$note")" "$path" > "$tmp/r.$idx"
        else
          printf '%s\t%s\t%s\n' "$idx" "$branch" "$path" >> "$tmp/del"
        fi
      else
        printf 'OK\t\t%s\n' "$path" > "$tmp/r.$idx"
      fi
    else
      printf 'ERR\t%s\t%s\n' "$(oneline "$out")" "$path" > "$tmp/r.$idx"
    fi
  done
  if [ -s "$tmp/del" ]; then
    delete_branches "$repo" "$tmp/del" "$tmp"
  fi
  if [ "$idx" -gt 100000 ]; then
    cat "$tmp"/r.* 2>/dev/null
    rm -f "$tmp"/r.*
  fi
  tidy "$repo"
done
exit 0
"#;

fn remove_batch_script(batches: &[(&Path, &[&PruneCandidate])], force: bool) -> String {
    let mut args = vec![sh_quote(if force { "--force" } else { "" })];
    for (repo_path, targets) in batches {
        args.push(sh_quote(&repo_path.to_string_lossy()));
        args.push(sh_quote(&targets.len().to_string()));
        for t in *targets {
            let branch = if t.delete_branch {
                t.info.branch.as_deref().unwrap_or("")
            } else {
                ""
            };
            args.push(sh_quote(&t.info.path.to_string_lossy()));
            args.push(sh_quote(branch));
            args.push(sh_quote(if t.info.is_missing { "1" } else { "0" }));
            args.push(sh_quote(t.info.head.as_deref().unwrap_or("")));
            args.push(sh_quote(if t.info.branch.is_none() { "1" } else { "0" }));
        }
    }
    format!(
        "{SCRIPT_PRELUDE}{JUDGE_HELPERS}set -- {}\n{REMOVE_BATCH_BODY}",
        args.join(" ")
    )
}

#[cfg(test)]
fn remove_script(repo_path: &Path, targets: &[&PruneCandidate], force: bool) -> String {
    remove_batch_script(&[(repo_path, targets)], force)
}

/// Targeted single-path probe & remove script for `wtm host rm`.
/// Arguments: `<target> <force_flag> <with_branch:0|1> [<global_protected>...]`
///
/// Outputs one of:
/// - `MISSING` — directory does not exist on the host (caller falls back to
///   lightweight root scan to find a missing/prunable worktree entry).
/// - `NOTFOUND` — directory exists but is not a linked/main worktree root.
/// - `MAIN` — target is the main worktree.
/// - `PROTECTED<TAB>branch` — `--with-branch` requested on a globally protected
///   branch in a repo without `.worktree*.toml`.
/// - `NEED_CONFIG` followed by `R`/`F`/`T`/`W` records — the repo has
///   `.worktree.toml` or `.worktree.local.toml`, so Rust must validate them
///   before deleting anything.
/// - `OK<TAB>note<TAB>branch<TAB>path` — removed in one round trip.
/// - `ERR<TAB>message<TAB>branch<TAB>path` — `git worktree remove` failed.
const TARGETED_RM_BODY: &str = r#"target=$1; flag=$2; with_branch=$3; shift 3
case $target in
  /*) ;;
  *) printf 'NOTFOUND\n'; exit 0 ;;
esac
if [ ! -d "$target" ]; then
  printf 'MISSING\n'
  exit 0
fi
real_target=$(cd "$target" 2>/dev/null && pwd -P) || { printf 'NOTFOUND\n'; exit 0; }
rp=$(git -C "$target" rev-parse --git-common-dir --show-toplevel 2>/dev/null) || { printf 'NOTFOUND\n'; exit 0; }
common=${rp%%"$nl"*}
toplevel=${rp#*"$nl"}
case $common in
  /*) ;;
  *) common=$(cd "$target/$common" 2>/dev/null && pwd -P) || { printf 'NOTFOUND\n'; exit 0; } ;;
esac
[ "$real_target" = "$toplevel" ] || { printf 'NOTFOUND\n'; exit 0; }
tmp=$(mktemp -d "${TMPDIR:-/tmp}/wtm-trm.XXXXXX") || { echo "wtm: cannot create a temp directory on the host" >&2; exit 1; }
trap 'rm -rf "$tmp"' EXIT; trap 'exit 130' INT TERM HUP
{ git -C "$common" worktree list --porcelain 2>/dev/null; echo; } > "$tmp/wt"
repo=; wt=; head=; branch=; locked=0; lockr=; prunable=0
found=0; f_main=0; f_wt=; f_head=; f_branch=; f_locked=0; f_lockr=; f_prunable=0
idx=0
while IFS= read -r line; do
  case $line in
    'worktree '*) wt=${line#worktree } ;;
    'HEAD '*) head=${line#HEAD } ;;
    'branch refs/heads/'*) branch=${line#branch refs/heads/} ;;
    locked) locked=1 ;;
    'locked '*) locked=1; lockr=${line#locked } ;;
    prunable|'prunable '*) prunable=1 ;;
    '')
      if [ -n "$wt" ]; then
        if [ "$idx" = 0 ]; then repo=$wt; fi
        if [ "$wt" = "$toplevel" ]; then
          found=1
          if [ "$idx" = 0 ]; then f_main=1; fi
          f_wt=$wt; f_head=$head; f_branch=$branch
          f_locked=$locked; f_lockr=$lockr; f_prunable=$prunable
        fi
        idx=$((idx + 1))
      fi
      wt=; head=; branch=; locked=0; lockr=; prunable=0
      ;;
  esac
done < "$tmp/wt"
if [ "$found" = 0 ] || [ -z "$repo" ] || [ ! -d "$repo/.git" ]; then
  printf 'NOTFOUND\n'
  exit 0
fi
if [ "$f_main" = 1 ]; then
  printf 'MAIN\n'
  exit 0
fi
if [ -e "$repo/.worktree.toml" ] || [ -e "$repo/.worktree.local.toml" ]; then
  printf 'NEED_CONFIG\n'
  printf 'R\t%s\n' "$repo"
  config_files "$repo"
  if [ -n "$f_lockr" ]; then f_lockr=$(oneline "$f_lockr"); fi
  printf 'W\t0\t0\t%s\t%s\t%s\t%s\t\t\t\t\t0\t0\t\t%s\t%s\n' \
    "$f_locked" "$f_prunable" "$f_branch" "$f_head" "$f_lockr" "$f_wt"
  exit 0
fi
if [ "$with_branch" = 1 ] && [ -n "$f_branch" ]; then
  for p in "$@"; do
    if [ "$f_branch" = "$p" ]; then
      printf 'PROTECTED\t%s\n' "$f_branch"
      exit 0
    fi
  done
fi
cd / || exit 1
if [ -z "$flag" ] && { [ "$with_branch" = 1 ] || [ -z "$f_branch" ]; }; then
  why=$(loss "$repo" "$f_head" "$f_branch" '')
  if [ -n "$why" ]; then
    printf 'ERR\t%s\t%s\t%s\n' "$(oneline "nothing was removed: $why")" "$f_branch" "$f_wt"
    exit 0
  fi
fi
if out=$(git -C "$repo" worktree remove $flag -- "$f_wt" 2>&1); then
  note=
  if [ "$with_branch" = 1 ] && [ -n "$f_branch" ]; then
    tip=$(git -C "$repo" rev-parse -q --verify "refs/heads/$f_branch" 2>/dev/null)
    same=
    if [ -n "$f_head" ]; then
      case $tip in
        "$f_head"*) same=$f_head ;;
      esac
    fi
    if [ -z "$same" ]; then
      note="worktree removed, but branch $f_branch was kept: it changed since the scan"
    elif ! out=$(git -C "$repo" branch -D -- "$f_branch" 2>&1); then
      note="worktree removed, but branch $f_branch was kept: $out"
    fi
  fi
  tidy "$repo"
  printf 'OK\t%s\t%s\t%s\n' "$(oneline "$note")" "$f_branch" "$f_wt"
else
  printf 'ERR\t%s\t%s\t%s\n' "$(oneline "$out")" "$f_branch" "$f_wt"
fi
exit 0
"#;

fn targeted_rm_script(
    path: &Path,
    force: bool,
    with_branch: bool,
    global_protected: &[String],
) -> String {
    let mut args = vec![
        sh_quote(&path.to_string_lossy()),
        sh_quote(if force { "--force" } else { "" }),
        sh_quote(if with_branch { "1" } else { "0" }),
    ];
    for p in global_protected {
        args.push(sh_quote(p));
    }
    format!(
        "{SCRIPT_PRELUDE}{JUDGE_HELPERS}set -- {}\n{TARGETED_RM_BODY}",
        args.join(" ")
    )
}

enum TargetedRmReply {
    Missing,
    NotFound,
    Main,
    Protected(String),
    NeedConfig,
    Ok {
        path: PathBuf,
        branch: Option<String>,
        note: Option<String>,
    },
    Err {
        message: String,
    },
}

fn parse_targeted_rm(output: &str) -> TargetedRmReply {
    for line in output.lines() {
        if line == "MISSING" {
            return TargetedRmReply::Missing;
        }
        if line == "NOTFOUND" {
            return TargetedRmReply::NotFound;
        }
        if line == "MAIN" {
            return TargetedRmReply::Main;
        }
        if line == "NEED_CONFIG" {
            return TargetedRmReply::NeedConfig;
        }
        if let Some(branch) = line.strip_prefix("PROTECTED\t") {
            return TargetedRmReply::Protected(branch.to_string());
        }
        if let Some(rest) = line.strip_prefix("OK\t") {
            let f: Vec<&str> = rest.splitn(3, '\t').collect();
            if let [note, branch, path] = f[..] {
                let note = note.trim();
                return TargetedRmReply::Ok {
                    path: PathBuf::from(path),
                    branch: (!branch.is_empty()).then(|| branch.to_string()),
                    note: (!note.is_empty()).then(|| note.to_string()),
                };
            }
        }
        if let Some(rest) = line.strip_prefix("ERR\t") {
            let f: Vec<&str> = rest.splitn(3, '\t').collect();
            if let [msg, _, _] = f[..] {
                let msg = msg.trim();
                return TargetedRmReply::Err {
                    message: if msg.is_empty() {
                        "remove failed".to_string()
                    } else {
                        msg.to_string()
                    },
                };
            }
        }
    }
    TargetedRmReply::Err {
        message: "the host did not report a result".to_string(),
    }
}

fn parse_remove(output: &str) -> Vec<RemoveOutcome> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{commit_and_merge, commit_file, git, init_repo};
    use std::fs;

    /// `path` in the form the POSIX shell on this machine uses (`/c/…` on
    /// Windows). The scripts take remote paths in that form, as a POSIX host
    /// would.
    fn posix(path: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            let text = path.to_string_lossy().replace('\\', "/");
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(drive), Some(':')) if drive.is_ascii_alphabetic() => {
                    PathBuf::from(format!("/{}{}", drive.to_ascii_lowercase(), &text[2..]))
                }
                _ => PathBuf::from(text),
            }
        }
        #[cfg(not(windows))]
        path.to_path_buf()
    }

    /// The environment that gives the local `sh` a POSIX-style `git`, or
    /// nothing on Unix. On Windows git prints drive paths as `C:/…`, where a
    /// POSIX host prints `/…`, and the scripts compare the two (`pwd -P` gives
    /// `/c/…`). An exported `git` function reaches every `sh` the scripts
    /// start, including one run through the fake-ssh launcher. A `PATH` entry
    /// loses to MSYS's own `bin` directories, and `BASH_ENV` is ignored by
    /// `sh`.
    fn posix_git_env() -> Option<(String, String)> {
        #[cfg(windows)]
        {
            static FUNCTION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            let function = FUNCTION.get_or_init(|| {
                let real = crate::platform::shell()
                    .args(["-c", "command -v git"])
                    .output()
                    .unwrap();
                let real = String::from_utf8(real.stdout).unwrap();
                r#"() { _wtm_out=$("REAL" "$@"); _wtm_rc=$?; if [ -n "$_wtm_out" ]; then printf '%s\n' "$_wtm_out" | sed 's#\(^\|[[:space:]]\)\([A-Za-z]\):/#\1/\L\2/#g'; fi; return $_wtm_rc; }"#
                    .replace("REAL", real.trim())
            });
            Some(("BASH_FUNC_git%%".to_string(), function.clone()))
        }
        #[cfg(not(windows))]
        None
    }

    /// Run a generated script with the local `sh`, as `ssh host sh -s` would
    /// on the host.
    fn run_local(script: &str) -> String {
        let out = run_local_with_env(script, None, &[]);
        assert!(
            out.status.success(),
            "script failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn scan_local(root: &Path) -> Vec<RemoteRepo> {
        parse_scan(&run_local(&scan_script(
            &[posix(root).to_string_lossy().into_owned()],
            true,
        )))
        .into_iter()
        .map(|(mut repo, _)| {
            repo.protected_branches = Ok(vec!["main".to_string()]);
            repo
        })
        .collect()
    }

    fn worktree<'a>(repo: &'a RemoteRepo, name: &str) -> &'a RemoteWorktree {
        repo.worktrees
            .iter()
            .find(|w| w.info.display_name() == name)
            .unwrap_or_else(|| panic!("no worktree {name} in {repo:#?}"))
    }

    fn candidate(w: &RemoteWorktree, delete_branch: bool) -> PruneCandidate {
        PruneCandidate {
            info: w.info.clone(),
            reasons: Vec::new(),
            delete_branch,
        }
    }

    #[test]
    fn scan_reports_repos_worktrees_status_and_sizes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("code").join("app");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "done", "../app-done"]);
        commit_and_merge(&main, &base.join("code/app-done"), "done.txt");
        git(&main, &["worktree", "add", "-b", "wip", "../app-wip"]);
        commit_file(&base.join("code/app-wip"), "wip.txt");
        fs::write(base.join("code/app-wip/scratch"), "x").unwrap();
        git(
            &main,
            &["worktree", "add", "--detach", ".claude/worktrees/agent"],
        );
        fs::write(
            base.join("code/app/.claude/worktrees/agent/big"),
            vec![7u8; 2_000_000],
        )
        .unwrap();
        git(&main, &["worktree", "add", "-b", "gone-dir", "../app-gone"]);
        fs::remove_dir_all(base.join("code/app-gone")).unwrap();
        git(
            &main,
            &["worktree", "lock", "--reason", "keep me", "../app-done"],
        );
        fs::create_dir_all(base.join("node_modules/pkg")).unwrap();
        init_repo(&base.join("node_modules/pkg"));

        let repos = scan_local(&base);

        assert_eq!(repos.len(), 1, "node_modules is skipped: {repos:#?}");
        let repo = &repos[0];
        assert_eq!(repo.name, "app");
        assert_eq!(repo.path, posix(&main));
        assert_eq!(repo.path, repo.worktrees[0].info.path);
        assert_eq!(repo.worktrees.len(), 5);

        let main_wt = &repo.worktrees[0];
        assert!(main_wt.info.is_main);
        assert_eq!(main_wt.info.name, "main");
        assert_eq!(main_wt.info.branch.as_deref(), Some("main"));
        assert!(main_wt.info.head.is_some() && main_wt.info.head_time.is_some());

        let done = worktree(repo, "done");
        let done_status = done.info.status.as_ref().unwrap();
        assert!(done_status.merged && !done_status.dirty);
        assert!(done.info.is_locked);
        assert_eq!(done.info.lock_reason.as_deref(), Some("keep me"));
        assert_eq!(done_status.ahead, None);

        let wip = worktree(repo, "wip").info.status.as_ref().unwrap();
        assert!(!wip.merged);
        assert_eq!(wip.dirty_count, 1);

        let agent = worktree(repo, "agent");
        assert_eq!(agent.info.branch, None);
        let agent_status = agent.info.status.as_ref().unwrap();
        assert!(agent_status.new && !agent_status.merged);
        assert_eq!(agent_status.unique_commits, Some(0));
        let agent_size = agent.size_bytes.unwrap();
        assert!(agent_size >= 2_000_000, "{agent_size}");
        assert!(
            main_wt.size_bytes.unwrap() < agent_size,
            "nested worktree is not counted twice: {:?} vs {agent_size}",
            main_wt.size_bytes
        );

        let gone = worktree(repo, "gone-dir");
        assert!(gone.info.is_missing && gone.info.is_prunable);
        assert!(gone.info.status.is_none() && gone.size_bytes.is_none());

        let mut names: Vec<String> = prune_candidates(repo, true, false, false)
            .unwrap()
            .iter()
            .map(|c| c.info.display_name().to_string())
            .collect();
        names.sort();
        assert_eq!(names, ["done", "gone-dir"]);
    }

    #[test]
    fn scan_reports_upstream_ahead_behind_and_gone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let upstream = base.join("upstream");
        init_repo(&upstream);
        git(&upstream, &["branch", "tracked"]);
        git(&upstream, &["branch", "doomed"]);
        let clone = base.join("work").join("clone");
        git(
            &base,
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["worktree", "add", "../tracked", "tracked"]);
        commit_file(&clone.parent().unwrap().join("tracked"), "ahead.txt");
        git(&clone, &["worktree", "add", "../doomed", "doomed"]);
        git(&upstream, &["branch", "-D", "doomed"]);
        git(&clone, &["fetch", "-q", "--prune"]);

        let repos = scan_local(&base.join("work"));
        let repo = &repos[0];
        let tracked = worktree(repo, "tracked").info.status.clone().unwrap();
        assert_eq!((tracked.ahead, tracked.behind), (Some(1), Some(0)));
        assert!(!tracked.upstream_gone);
        let doomed = worktree(repo, "doomed").info.status.clone().unwrap();
        assert!(doomed.upstream_gone);
        assert_eq!(doomed.ahead, None);
    }

    #[test]
    fn remove_script_removes_refuses_dirty_and_clears_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("repo");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "clean", "../clean"]);
        git(&main, &["worktree", "add", "-b", "dirty", "../dir ty"]);
        fs::write(base.join("dir ty/new"), "x").unwrap();
        git(&main, &["worktree", "add", "-b", "lost", "../lost"]);
        fs::remove_dir_all(base.join("lost")).unwrap();

        let repo = &scan_local(&base)[0];
        let targets = [
            candidate(worktree(repo, "clean"), true),
            candidate(worktree(repo, "dirty"), false),
            candidate(worktree(repo, "lost"), false),
            candidate(&repo.worktrees[0], false),
        ];
        let refs: Vec<&PruneCandidate> = targets.iter().filter(|t| !t.info.is_main).collect();
        let outcomes = parse_remove(&run_local(&remove_script(&posix(&main), &refs, false)));

        assert_eq!(outcomes.len(), 3);
        assert!(outcomes[0].removed && outcomes[0].message.is_none());
        assert!(!base.join("clean").exists());
        assert!(git(&main, &["branch", "--list", "clean"]).is_empty());
        assert!(!outcomes[1].removed);
        assert_eq!(outcomes[1].path, posix(&base.join("dir ty")));
        assert!(
            outcomes[1].message.as_deref().unwrap().contains("--force"),
            "{:?}",
            outcomes[1].message
        );
        assert!(base.join("dir ty").exists());
        assert!(outcomes[2].removed);

        let repo = &scan_local(&base)[0];
        let names: Vec<&str> = repo
            .worktrees
            .iter()
            .map(|w| w.info.display_name())
            .collect();
        assert_eq!(names, ["main", "dirty"]);

        let forced = [candidate(worktree(repo, "dirty"), true)];
        let outcomes = parse_remove(&run_local(&remove_script(
            &posix(&main),
            &[&forced[0]],
            true,
        )));
        assert!(outcomes[0].removed);
        assert!(!base.join("dir ty").exists());
    }

    /// The host's rules must agree with the local ones; see
    /// `tests/cli_cleanup_safety.rs` for the cases.
    #[test]
    fn scan_judges_like_a_local_listing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let server = base.join("server");
        init_repo(&server);
        let main = base.join("work").join("app");
        let (from, to) = (server.to_str().unwrap(), main.to_str().unwrap());
        git(&base, &["clone", "-q", from, to]);
        git(&server, &["checkout", "-q", "--detach"]);
        let wt = |name: &str| base.join("work").join(name);
        for name in [
            "fresh", "empty", "squashed", "late", "unpushed", "active", "merged",
        ] {
            let path = wt(name);
            git(
                &main,
                &["worktree", "add", "-b", name, path.to_str().unwrap()],
            );
            if name != "fresh" && name != "empty" {
                commit_file(&path, &format!("{name}-1.txt"));
                commit_file(&path, &format!("{name}-2.txt"));
            }
            if ["empty", "squashed", "late", "unpushed"].contains(&name) {
                git(&path, &["push", "-q", "-u", "origin", name]);
            }
        }
        for name in ["squashed", "late"] {
            git(&main, &["merge", "--squash", name]);
            git(&main, &["commit", "-m", name]);
        }
        git(&main, &["merge", "--no-ff", "-m", "merge", "merged"]);
        git(&main, &["push", "-q", "origin", "main"]);
        // "empty" was pushed without a commit: new, although its upstream is gone.
        for name in ["empty", "squashed", "late", "unpushed"] {
            git(&main, &["push", "-q", "origin", "--delete", name]);
        }
        git(&wt("late"), &["rm", "-q", "late-2.txt"]);
        git(&wt("late"), &["commit", "-m", "only copy"]);
        git(
            &main,
            &["worktree", "add", "--detach", wt("loose").to_str().unwrap()],
        );
        commit_file(&wt("loose"), "loose.txt");

        let repo = &scan_local(&base.join("work"))[0];
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let options = crate::worktree::ListOptions {
            with_status: true,
            base: Some("origin/main".to_string()),
        };
        for local in crate::worktree::list(&ctx, &options).unwrap() {
            let name = local.display_name();
            let host = worktree(repo, name).info.status.as_ref().unwrap();
            let local = local.status.as_ref().unwrap();
            let facts = |s: &WorktreeStatus| (s.merged, s.new, s.unique_commits, s.upstream_gone);
            assert_eq!(facts(host), facts(local), "{name}");
        }

        let going = prune_candidates(repo, true, true, true).unwrap();
        let (kept, going): (Vec<_>, Vec<_>) =
            going.into_iter().partition(|c| c.kept_because().is_some());
        let names = |list: &[PruneCandidate]| {
            let mut names: Vec<String> = list
                .iter()
                .map(|c| c.info.display_name().to_string())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&going), ["merged", "squashed"]);
        assert_eq!(names(&kept), ["late", "loose", "unpushed"]);

        // The host checks again itself, whatever the scan said.
        let all: Vec<&PruneCandidate> = going.iter().chain(&kept).collect();
        let outcomes = parse_remove(&run_local(&remove_script(&posix(&main), &all, false)));
        for outcome in outcomes {
            let kept = kept.iter().any(|c| c.info.path == outcome.path);
            assert_eq!(outcome.removed, !kept, "{outcome:?}");
        }
        assert!(wt("late").is_dir() && wt("loose").is_dir() && wt("unpushed").is_dir());
    }

    #[test]
    fn remove_script_keeps_the_commits_of_a_worktree_that_left_its_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("repo");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "topic", "../topic"]);
        let repo = &scan_local(&base)[0];
        // Selected in the app: the branch is to stay.
        let stale = candidate(worktree(repo, "topic"), false);

        git(&base.join("topic"), &["checkout", "-q", "--detach"]);
        commit_file(&base.join("topic"), "later.txt");

        let outcomes = parse_remove(&run_local(&remove_script(&posix(&main), &[&stale], false)));
        assert!(!outcomes[0].removed, "{:?}", outcomes[0]);
        let message = outcomes[0].message.as_deref().unwrap();
        assert!(message.contains("nowhere else"), "{message}");
        assert!(base.join("topic/later.txt").exists());
    }

    #[test]
    fn remove_script_rechecks_missing_and_keeps_a_moved_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("repo");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "back", "../back"]);
        git(&main, &["worktree", "add", "-b", "moved", "../moved"]);
        let parked = base.join("parked");
        fs::rename(base.join("back"), &parked).unwrap();
        let repo = &scan_local(&base)[0];
        let stale_missing = candidate(worktree(repo, "back"), false);
        let stale_tip = candidate(worktree(repo, "moved"), true);
        assert!(stale_missing.info.is_missing);

        fs::rename(&parked, base.join("back")).unwrap();
        fs::write(base.join("back/work.txt"), "unsaved").unwrap();
        commit_file(&base.join("moved"), "later.txt");
        // The commit is safe elsewhere, so only the branch itself must stay.
        git(&main, &["tag", "backup", "moved"]);

        let outcomes = parse_remove(&run_local(&remove_script(
            &posix(&main),
            &[&stale_missing, &stale_tip],
            false,
        )));
        assert!(!outcomes[0].removed, "{:?}", outcomes[0]);
        assert!(base.join("back/work.txt").exists());
        assert!(outcomes[1].removed);
        assert!(
            outcomes[1]
                .message
                .as_deref()
                .unwrap()
                .contains("changed since the scan"),
            "{:?}",
            outcomes[1]
        );
        assert_eq!(git(&main, &["branch", "--list", "moved"]), "moved");
    }

    #[test]
    fn scan_follows_a_symlinked_root_and_skips_broken_nested_git_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("real").join("app");
        init_repo(&main);
        fs::create_dir_all(main.join("vendor/broken/.git")).unwrap();
        // Windows needs Developer Mode or an elevated shell to make symlinks.
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(base.join("real"), base.join("link")).unwrap();

        let repos = scan_local(&base.join("link"));

        let paths: Vec<&Path> = repos.iter().map(|r| r.path.as_path()).collect();
        assert_eq!(paths, [posix(&main).as_path()]);
    }

    #[test]
    fn scan_captures_repo_config_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("app");
        init_repo(&main);
        fs::write(
            main.join(".worktree.toml"),
            "[prune]\nprotected_branches = [\"main\", \"keep\"]",
        )
        .unwrap();

        let output = run_local(&scan_script(
            &[posix(&base).to_string_lossy().into_owned()],
            false,
        ));
        let parsed = parse_scan(&format!("banner without newline{output}"));

        assert_eq!(parsed.len(), 1);
        let files = &parsed[0].1;
        assert_eq!(
            files.repo.as_deref(),
            Some("[prune]\nprotected_branches = [\"main\", \"keep\"]\n")
        );
        assert_eq!(files.local, None);
        assert_eq!(parsed[0].0.worktrees.len(), 1);
    }

    #[test]
    fn a_config_file_that_cannot_be_read_leaves_the_protected_branches_unknown() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("app");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "feat", "../feat"]);
        // A directory can't be read as a file, whoever runs the test.
        fs::create_dir(main.join(".worktree.local.toml")).unwrap();

        let root = posix(&base).to_string_lossy().into_owned();
        for script in [
            scan_script(std::slice::from_ref(&root), false),
            scan_light_script(std::slice::from_ref(&root)),
            targeted_rm_script(&posix(&base.join("feat")), false, true, &[]),
        ] {
            let repos = resolve_scanned_repos(parse_scan(&run_local(&script)));
            assert_eq!(repos.len(), 1, "{script}");
            let error = repos[0].protected_branches.as_ref().unwrap_err();
            assert!(error.contains(".worktree.local.toml"), "{error}");
            assert!(prune_candidates(&repos[0], true, true, true).is_err());
        }
        assert!(base.join("feat").exists());
    }

    #[test]
    fn parse_scan_ignores_noise_and_bad_records() {
        let output = "Welcome!\nR\t/srv/a\nW\t1\t0\t0\t0\tmain\tabc\t10\t0\t\t\t0\t0\t2048\t\t/srv/a\nW\ttoo\tfew\nR\t/srv/b\n";
        let repos: Vec<RemoteRepo> = parse_scan(output).into_iter().map(|(r, _)| r).collect();
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].worktrees.len(), 1);
        assert_eq!(repos[0].size_bytes(), 2_097_152);
        assert_eq!(repos[0].worktrees[0].info.head_time, Some(10));
        assert!(repos[1].worktrees.is_empty());
    }

    #[test]
    fn sort_by_size_puts_biggest_first_and_main_on_top() {
        let mut repos: Vec<RemoteRepo> = parse_scan(concat!(
            "R\t/srv/small\n",
            "W\t1\t0\t0\t0\tmain\t\t\t0\t\t\t0\t0\t1\t\t/srv/small\n",
            "R\t/srv/big\n",
            "W\t1\t0\t0\t0\tmain\t\t\t0\t\t\t0\t0\t1\t\t/srv/big\n",
            "W\t0\t1\t0\t1\tgone\t\t\t\t\t\t0\t0\t\t\t/srv/big-gone\n",
            "W\t0\t0\t0\t0\tb\t\t\t0\t\t\t0\t0\t9\t\t/srv/big-b\n",
            "W\t0\t0\t0\t0\ta\t\t\t0\t\t\t0\t0\t9\t\t/srv/big-a\n",
        ))
        .into_iter()
        .map(|(r, _)| r)
        .collect();
        sort_by_size(&mut repos);
        let order: Vec<Vec<&str>> = repos
            .iter()
            .map(|r| r.worktrees.iter().map(|w| w.info.display_name()).collect())
            .collect();
        assert_eq!(order, [vec!["main", "a", "b", "gone"], vec!["main"]]);
    }

    #[test]
    fn host_new_validates_input() {
        let host = Host::new(
            " vps ",
            "ubuntu@example.com",
            vec![" ~/code ".into(), "".into()],
        )
        .unwrap();
        assert_eq!(host.name, "vps");
        assert_eq!(host.roots, ["~/code"]);
        assert!(Host::new("", "vps", vec![]).is_err());
        assert!(Host::new("my vps", "vps", vec![]).is_err());
        assert!(Host::new("vps", "-oProxyCommand=x", vec![]).is_err());
        assert!(Host::new("vps", "a b", vec![]).is_err());
        assert!(Host::new("vps", "vps", vec!["-delete".into()]).is_err());
    }

    #[test]
    fn roots_are_quoted_and_tilde_is_the_remote_home() {
        assert_eq!(sh_root("~"), "\"$HOME\"");
        assert_eq!(sh_root("~/it's"), "\"$HOME\"/'it'\\''s'");
        assert_eq!(sh_root("/srv/$x"), "'/srv/$x'");
    }

    #[test]
    fn next_step_names_the_action_for_each_kind_of_failure() {
        for (stderr, expected) in [
            (
                "ubuntu@vps: Permission denied (publickey,password).",
                "ssh-copy-id ubuntu@vps",
            ),
            (
                "Host key verification failed.",
                "run `ssh ubuntu@vps` in a terminal once and accept the host key",
            ),
            (
                "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\nHost key verification failed.",
                "not the one you accepted before",
            ),
            (
                "ssh: Could not resolve hostname vps: nodename nor servname provided",
                "check the address",
            ),
            (
                "ssh: connect to host vps port 22: Connection refused",
                "check that the machine is on",
            ),
            (
                "ssh: connect to host vps port 22: Operation timed out",
                "check that the machine is on",
            ),
            (
                "",
                "run `ssh ubuntu@vps` in a terminal to see what is wrong",
            ),
        ] {
            let next = next_step(stderr, "ubuntu@vps");
            assert!(next.contains(expected), "{stderr}: {next}");
        }
    }

    #[test]
    fn format_size_is_short() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(300 * 1024 * 1024), "300 MB");
        assert_eq!(format_size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    #[test]
    fn parse_upstream_track_covers_all_states() {
        assert_eq!(parse_upstream_track("", ""), (None, None, false));
        assert_eq!(
            parse_upstream_track("refs/remotes/origin/main", ""),
            (Some(0), Some(0), false)
        );
        assert_eq!(
            parse_upstream_track("refs/remotes/origin/feat", "ahead 3"),
            (Some(3), Some(0), false)
        );
        assert_eq!(
            parse_upstream_track("refs/remotes/origin/feat", "behind 2"),
            (Some(0), Some(2), false)
        );
        assert_eq!(
            parse_upstream_track("refs/remotes/origin/feat", "ahead 1, behind 4"),
            (Some(1), Some(4), false)
        );
        assert_eq!(
            parse_upstream_track("refs/remotes/origin/old", "gone"),
            (None, None, true)
        );
    }

    #[test]
    fn scan_reports_diverged_behind_detached_unmerged_and_preserves_order_in_parallel() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let upstream = base.join("upstream");
        init_repo(&upstream);
        git(&upstream, &["branch", "behind-br"]);
        git(&upstream, &["branch", "diverged-br"]);
        git(&upstream, &["branch", "even-br"]);

        let clone = base.join("work").join("clone");
        git(
            &base,
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["worktree", "add", "../behind-br", "behind-br"]);
        git(
            &clone,
            &["worktree", "add", "../diverged-br", "diverged-br"],
        );
        git(&clone, &["worktree", "add", "../even-br", "even-br"]);
        commit_file(&base.join("work/diverged-br"), "local.txt");

        // Advance upstream on behind-br and diverged-br
        git(&upstream, &["checkout", "-q", "behind-br"]);
        commit_file(&upstream, "up1.txt");
        git(&upstream, &["checkout", "-q", "diverged-br"]);
        commit_file(&upstream, "up2.txt");
        commit_file(&upstream, "up3.txt");
        git(&upstream, &["checkout", "-q", "main"]);
        git(&clone, &["fetch", "-q", "--prune"]);

        // Detached unmerged worktree + 10 extra worktrees (>8 pool size) to
        // exercise bounded parallelism and verify deterministic ordering.
        git(&clone, &["worktree", "add", "--detach", "../det-unmerged"]);
        commit_file(&base.join("work/det-unmerged"), "det.txt");
        for i in 0..10 {
            let b = format!("extra-{i:02}");
            let p = format!("../{b}");
            git(&clone, &["worktree", "add", "-b", &b, &p]);
        }

        let repos = scan_local(&base.join("work"));
        assert_eq!(repos.len(), 1);
        let repo = &repos[0];
        // main + 3 tracked + 1 detached + 10 extra = 15
        assert_eq!(repo.worktrees.len(), 15);
        assert!(repo.worktrees[0].info.is_main);

        let behind = worktree(repo, "behind-br").info.status.clone().unwrap();
        assert_eq!((behind.ahead, behind.behind), (Some(0), Some(1)));
        assert!(!behind.upstream_gone);

        let diverged = worktree(repo, "diverged-br").info.status.clone().unwrap();
        assert_eq!((diverged.ahead, diverged.behind), (Some(1), Some(2)));
        assert!(!diverged.merged);

        let even = worktree(repo, "even-br").info.status.clone().unwrap();
        assert_eq!((even.ahead, even.behind), (Some(0), Some(0)));
        assert!(even.new && !even.merged);

        let det = worktree(repo, "det-unmerged");
        assert_eq!(det.info.branch, None);
        assert!(det.info.head.is_some() && det.info.head_time.is_some());
        assert!(!det.info.status.as_ref().unwrap().merged);

        // Verify all 10 extra worktrees parsed cleanly with no interleaving.
        for i in 0..10 {
            let b = format!("extra-{i:02}");
            let w = worktree(repo, &b);
            assert!(w.info.status.as_ref().unwrap().new, "{b}");
            assert!(w.size_bytes.is_some(), "{b}");
        }
    }

    #[test]
    fn scan_repo_targets_single_repo_and_skips_linked_worktrees() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let app = base.join("app");
        let linked = base.join("app-feat");
        init_repo(&app);
        git(&app, &["worktree", "add", "-b", "feat", "../app-feat"]);

        let parsed = parse_scan(&run_local(&scan_repo_script(&posix(&app), false)));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0.path, posix(&app));
        assert_eq!(parsed[0].0.worktrees.len(), 2);

        // Linked worktree has a `.git` file, not a main repo `.git` dir.
        let linked_parsed = parse_scan(&run_local(&scan_repo_script(&posix(&linked), false)));
        assert!(linked_parsed.is_empty());

        let non_repo = parse_scan(&run_local(&scan_repo_script(
            &posix(&base.join("missing")),
            false,
        )));
        assert!(non_repo.is_empty());
    }

    #[test]
    fn scan_sizes_only_returns_sizes_in_order_and_skips_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let mut paths = Vec::new();
        for i in 0..10 {
            let d = base.join(format!("dir-{i:02}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("data"), vec![1u8; 4096 * (i + 1)]).unwrap();
            paths.push(d);
        }
        let missing = base.join("does-not-exist");
        paths.push(missing.clone());

        let remote: Vec<PathBuf> = paths.iter().map(|p| posix(p)).collect();
        let sizes = parse_sizes_only(&run_local(&sizes_only_script(&remote)));
        assert_eq!(sizes.len(), 10);
        for (i, (p, bytes)) in sizes.iter().enumerate() {
            assert_eq!(*p, posix(&base.join(format!("dir-{i:02}"))));
            assert!(*bytes > 0);
        }
        assert!(!sizes.iter().any(|(p, _)| *p == posix(&missing)));
    }

    #[test]
    fn remove_batch_script_removes_across_multiple_repos_and_batches_branches() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        init_repo(&repo_a);
        init_repo(&repo_b);
        git(&repo_a, &["worktree", "add", "-b", "a1", "../a1"]);
        git(&repo_a, &["worktree", "add", "-b", "a2", "../a2"]);
        git(&repo_a, &["worktree", "add", "-b", "a-dirty", "../a-dirty"]);
        fs::write(base.join("a-dirty/untracked"), "x").unwrap();
        git(&repo_b, &["worktree", "add", "-b", "b1", "../b1"]);
        git(&repo_b, &["worktree", "add", "-b", "b2", "../b2"]);

        let scanned = scan_local(&base);
        let sa = scanned.iter().find(|r| r.path == posix(&repo_a)).unwrap();
        let sb = scanned.iter().find(|r| r.path == posix(&repo_b)).unwrap();

        let ta = [
            candidate(worktree(sa, "a1"), true),
            candidate(worktree(sa, "a-dirty"), true),
            candidate(worktree(sa, "a2"), true),
        ];
        let tb = [
            candidate(worktree(sb, "b1"), true),
            candidate(worktree(sb, "b2"), true),
        ];
        let ta_refs: Vec<&PruneCandidate> = ta.iter().collect();
        let tb_refs: Vec<&PruneCandidate> = tb.iter().collect();

        let script = remove_batch_script(
            &[(&posix(&repo_a), &ta_refs), (&posix(&repo_b), &tb_refs)],
            false,
        );
        let outcomes = parse_remove(&run_local(&script));

        assert_eq!(outcomes.len(), 5);
        assert!(outcomes[0].removed && outcomes[0].path == posix(&base.join("a1")));
        assert!(!outcomes[1].removed && outcomes[1].path == posix(&base.join("a-dirty")));
        assert!(outcomes[2].removed && outcomes[2].path == posix(&base.join("a2")));
        assert!(outcomes[3].removed && outcomes[3].path == posix(&base.join("b1")));
        assert!(outcomes[4].removed && outcomes[4].path == posix(&base.join("b2")));

        assert!(git(&repo_a, &["branch", "--list", "a1"]).is_empty());
        assert!(git(&repo_a, &["branch", "--list", "a2"]).is_empty());
        assert!(git(&repo_a, &["branch", "--list", "a-dirty"]).contains("a-dirty"));
        assert!(git(&repo_b, &["branch", "--list", "b1"]).is_empty());
        assert!(git(&repo_b, &["branch", "--list", "b2"]).is_empty());
    }

    #[test]
    fn targeted_rm_script_handles_ok_main_notfound_missing_protected_and_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("repo");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "feat", "../feat"]);
        git(&main, &["worktree", "add", "-b", "develop", "../dev"]);
        git(&main, &["worktree", "add", "-b", "keep", "../keep"]);
        let subdir = base.join("feat/nested");
        fs::create_dir_all(&subdir).unwrap();

        // Missing directory -> MISSING
        let out = run_local(&targeted_rm_script(
            &posix(&base.join("no-such-dir")),
            false,
            false,
            &[],
        ));
        assert!(matches!(parse_targeted_rm(&out), TargetedRmReply::Missing));

        // Subdirectory inside a worktree -> NOTFOUND
        let out = run_local(&targeted_rm_script(&posix(&subdir), false, false, &[]));
        assert!(matches!(parse_targeted_rm(&out), TargetedRmReply::NotFound));

        // Main worktree -> MAIN
        let out = run_local(&targeted_rm_script(&posix(&main), false, false, &[]));
        assert!(matches!(parse_targeted_rm(&out), TargetedRmReply::Main));

        // Globally protected branch without repo config -> PROTECTED
        let out = run_local(&targeted_rm_script(
            &posix(&base.join("dev")),
            false,
            true,
            &["main".to_string(), "develop".to_string()],
        ));
        assert!(matches!(
            parse_targeted_rm(&out),
            TargetedRmReply::Protected(ref b) if b == "develop"
        ));
        assert!(base.join("dev").exists());

        // Repo with .worktree.toml + with_branch -> NEED_CONFIG
        fs::write(
            main.join(".worktree.toml"),
            "[prune]\nprotected_branches = [\"main\", \"keep\"]\n",
        )
        .unwrap();
        let out = run_local(&targeted_rm_script(
            &posix(&base.join("keep")),
            false,
            true,
            &["main".to_string()],
        ));
        assert!(matches!(
            parse_targeted_rm(&out),
            TargetedRmReply::NeedConfig
        ));
        let parsed = parse_scan(&out);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].1.repo.is_some());
        assert_eq!(parsed[0].0.worktrees.len(), 1);

        // Even without --with-branch, an existing .worktree.toml triggers
        // NEED_CONFIG so Rust can verify protected branches are readable.
        fs::remove_dir_all(&subdir).unwrap();
        let out = run_local(&targeted_rm_script(
            &posix(&base.join("feat")),
            false,
            false,
            &[],
        ));
        assert!(matches!(
            parse_targeted_rm(&out),
            TargetedRmReply::NeedConfig
        ));
        assert!(base.join("feat").exists());

        // Without repo config files, removes in 1 RTT.
        fs::remove_file(main.join(".worktree.toml")).unwrap();
        let out = run_local(&targeted_rm_script(
            &posix(&base.join("feat")),
            false,
            false,
            &[],
        ));
        assert!(matches!(
            parse_targeted_rm(&out),
            TargetedRmReply::Ok {
                branch: Some(ref b),
                note: None,
                ..
            } if b == "feat"
        ));
        assert!(!base.join("feat").exists());
    }

    // Windows OpenSSH has no connection sharing, so there is no ControlPath.
    #[test]
    #[cfg(unix)]
    fn mux_control_path_falls_back_to_private_dir_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        // SAFETY: `geteuid()` is always safe to call.
        let euid = unsafe { libc::geteuid() };

        // Short fake home WITH `.ssh` -> uses `~/.ssh/wtm-%C`
        let short_home = PathBuf::from("/tmp");
        if short_home.join(".ssh").is_dir() {
            assert_eq!(
                resolve_mux_control_path(Some(&short_home), &base, euid).as_deref(),
                Some("~/.ssh/wtm-%C")
            );
        }

        // Long home (> 104 bytes with overhead) -> falls back to `<fallback>/wtm-ssh-<euid>/%C`
        let long_home = base.join("very-long-home-directory-name-exceeding-socket-path-limit");
        fs::create_dir_all(long_home.join(".ssh")).unwrap();
        // Use a short fallback base under /tmp so fallback path itself fits <= 104
        let short_fallback = PathBuf::from(format!("/tmp/wtm-test-mux-{}", std::process::id()));
        let _ = fs::remove_dir_all(&short_fallback);
        fs::create_dir_all(&short_fallback).unwrap();

        let path = resolve_mux_control_path(Some(&long_home), &short_fallback, euid)
            .expect("should fall back to private dir");
        let expected_dir = short_fallback.join(format!("wtm-ssh-{euid}"));
        assert_eq!(path, format!("{}/%C", expected_dir.display()));
        let mode = fs::symlink_metadata(&expected_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "fallback dir must be 0o700");

        // Loose permissions on existing dir get tightened to 0o700
        fs::set_permissions(&expected_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(resolve_mux_control_path(None, &short_fallback, euid).is_some());
        let tightened = fs::symlink_metadata(&expected_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(tightened, 0o700);

        // Symlink at fallback dir is rejected
        fs::remove_dir_all(&expected_dir).unwrap();
        let decoy = short_fallback.join("decoy");
        fs::create_dir_all(&decoy).unwrap();
        std::os::unix::fs::symlink(&decoy, &expected_dir).unwrap();
        assert_eq!(resolve_mux_control_path(None, &short_fallback, euid), None);

        let _ = fs::remove_dir_all(&short_fallback);
    }

    fn run_local_with_env(
        script: &str,
        cwd: Option<&Path>,
        envs: &[(&str, &str)],
    ) -> std::process::Output {
        let mut cmd = crate::platform::shell();
        cmd.arg("-s")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some((name, value)) = posix_git_env() {
            cmd.env(name, value);
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    #[test]
    fn scripts_are_sent_with_lf_line_endings_only() {
        let scripts = [
            scan_script(&["/srv".to_string()], true),
            scan_repo_script(Path::new("/srv/app"), false),
            scan_light_script(&["/srv".to_string()]),
            sizes_only_script(&[PathBuf::from("/srv/a")]),
            remove_batch_script(&[], false),
            targeted_rm_script(Path::new("/srv/a"), false, true, &["main".to_string()]),
        ];
        for script in scripts {
            assert!(!script.contains('\r'), "{script}");
        }
    }

    #[test]
    fn mktemp_failure_aborts_scripts_without_deleting_worktrees() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("repo");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "keepme", "../keepme"]);
        let wt_path = base.join("keepme");

        let repo = &scan_local(&base)[0];
        let cand = candidate(worktree(repo, "keepme"), true);

        let scripts = [
            (
                "scan",
                scan_script(&[posix(&base).to_string_lossy().into_owned()], false),
            ),
            ("scan_repo", scan_repo_script(&posix(&main), false)),
            (
                "scan_light",
                scan_light_script(&[posix(&base).to_string_lossy().into_owned()]),
            ),
            ("sizes_only", sizes_only_script(&[posix(&wt_path)])),
            (
                "remove_batch",
                remove_batch_script(&[(&posix(&main), &[&cand])], false),
            ),
            (
                "targeted_rm",
                targeted_rm_script(&posix(&wt_path), false, true, &[]),
            ),
        ];

        for (label, script) in scripts {
            let out = run_local_with_env(&script, None, &[("TMPDIR", "/nonexistent")]);
            assert!(
                !out.status.success(),
                "{label}: expected non-zero exit when TMPDIR=/nonexistent"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("cannot create a temp directory on the host"),
                "{label}: unexpected stderr: {stderr}"
            );
        }

        // Neither remove_batch nor targeted_rm deleted the worktree or branch.
        assert!(wt_path.exists());
        assert!(git(&main, &["branch", "--list", "keepme"]).contains("keepme"));
    }

    #[test]
    fn targeted_rm_rejects_relative_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = crate::platform::canonicalize(tmp.path()).unwrap();
        let main = base.join("repo");
        init_repo(&main);
        git(&main, &["worktree", "add", "-b", "wt", "../wt"]);
        let wt_path = base.join("wt");

        // Even when the remote shell's cwd contains `wt`, TARGETED_RM_BODY
        // must reject relative paths rather than resolving against `$HOME`.
        let out = run_local_with_env(
            &targeted_rm_script(Path::new("wt"), false, true, &[]),
            Some(&base),
            &[],
        );
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(matches!(
            parse_targeted_rm(&stdout),
            TargetedRmReply::NotFound
        ));
        assert!(wt_path.exists());

        // Rust pre-check rejects relative paths before invoking ssh at all.
        let host = Host {
            name: "vps".to_string(),
            destination: "invalid.invalid".to_string(),
            roots: Vec::new(),
        };
        let err = remove_worktree_targeted(&host, Path::new("wt"), false, false).unwrap_err();
        assert!(
            err.to_string().contains("absolute path"),
            "unexpected error: {err}"
        );
        assert!(wt_path.exists());
    }
}
