//! `wtm add` — create a worktree for an existing or new branch.
//!
//! The creation flow itself lives in the `create` core so that every
//! frontend — the CLI command, the TUI create form, and the GUI — shares one
//! implementation (checks, destination resolution, git invocation, setup
//! automation).

use std::borrow::Cow;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cli::{AddArgs, GlobalArgs};
use crate::config::{Config, CopyEntry, CopyMode};
use crate::error::{Error, Result};
use crate::gitfast::config::{RepoConfig, UpstreamConfig};
use crate::gitfast::create::{try_create_worktree, CreateMode, NativeCreateOutcome};
use crate::gitfast::refs::RefTable;
use crate::gitfast::to_git2_oid;
use crate::repo::{canonicalize_lossy, parse_gitdir_file, RepoContext};
use crate::setup::{SetupEvent, StepFailed};
use crate::template::{self, TemplateContext};
use crate::worktree;
use crate::{gitcmd, setup};

/// Mix time, pid, and a process-local counter into 8 lowercase hex digits.
fn unique_hex() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(n)
        .wrapping_add(u64::from(std::process::id()) << 32);
    format!("{:08x}", (mixed ^ (mixed >> 32)) as u32)
}

const UNIQUE_ATTEMPTS: usize = 32;

/// Everything [`create`] needs beyond repo/config. The CLI fills this from
/// `AddArgs`; the TUI and GUI fill it from their create forms (with
/// `announce`/`cd` off, since they own the terminal/window and never want
/// stdout output).
pub struct CreateRequest<'a> {
    /// Branch to check out (created from the base ref when it does not
    /// exist yet). With [`Self::unique`], this is the stem (`wtm` when
    /// empty). With [`Self::detach`], this is only the path-template name
    /// (`wtm/<hex>` when empty).
    pub branch: &'a str,
    /// Generate `stem/<8 hex>` and retry on name or destination collision.
    /// Mutually exclusive with [`Self::detach`]. Never implied by
    /// [`Error::BranchInUse`] — callers must set this flag.
    pub unique: bool,
    /// Detached HEAD, no branch. Mutually exclusive with [`Self::unique`].
    pub detach: bool,
    /// Base ref override for a newly created branch (`--from` / the forms'
    /// Base field). `None` starts from the remote branch of the same name
    /// when exactly one remote has it, otherwise from the default base (see
    /// [`default_base`]).
    pub base_override: Option<&'a str>,
    /// Destination override (`--path`); `None` renders the path template.
    pub path_override: Option<&'a Path>,
    /// Write the cd file (`--cd`) so the shell wrapper changes directory.
    pub cd: bool,
    /// Run the configured post-create setup (copy entries and commands).
    pub run_setup: bool,
    /// Hydrate the worktree even when `auto_hydrate` is off.
    pub hydrate: bool,
    /// Ask on the terminal whether to copy env files when nothing is
    /// configured. Callers pass [`can_prompt`]; [`create_streaming`] never asks.
    pub ask_env_copy: bool,
    /// Print the "Created worktree ..." success line on stdout.
    pub announce: bool,
    pub quiet: bool,
    pub verbose: bool,
}

/// A created worktree. It exists on disk even when [`Self::failed_step`] is
/// set, which is why that failure is not an `Err`.
#[derive(Debug)]
pub struct Created {
    /// Display name matching `LightWorktree::display_name()` (the branch name,
    /// or the allocated registry entry name when detached).
    pub name: String,
    /// The branch checked out. Differs from the requested name when that
    /// named a remote branch (`origin/fix` checks out `fix`).
    pub branch: Option<String>,
    /// Uncanonicalized destination path.
    pub path: PathBuf,
    /// Canonicalized destination path matching `worktree::containing_light`.
    pub canon_path: PathBuf,
    pub detached: bool,
    /// Ref the new branch or detached HEAD started from. `None` when an
    /// existing local branch was checked out.
    pub base: Option<String>,
    /// The branch's upstream, such as `origin/fix`.
    pub upstream: Option<String>,
    /// What hydrating did, when it ran. Its failures never fail the creation:
    /// the tools make everything again that is missing.
    pub hydrated: Option<super::hydrate::Report>,
    /// The step after creation that failed, if any.
    pub failed_step: Option<StepFailed>,
}

/// A branch as one remote has it.
struct RemoteBranch {
    remote: String,
    /// Full tracking ref, such as `refs/remotes/origin/fix`.
    full_ref: String,
}

impl RemoteBranch {
    fn label(&self) -> &str {
        short_ref(&self.full_ref)
    }
}

/// What a requested branch name means in this repository.
struct Target {
    branch: String,
    /// The local branch already exists.
    exists: bool,
    /// Remote branch the request names, by typing it or by sharing its name.
    remote: Option<RemoteBranch>,
}

/// Shared per-command state eliminating redundant `git2::Repository::open`
/// calls and `packed-refs` parses across base resolution, branch checks, and
/// `--unique` retry loops.
struct AddSession<'a> {
    ctx: &'a RepoContext,
    repo_cfg: std::sync::Arc<RepoConfig>,
    refs: RefTable,
    bare_repo: Option<git2::Repository>,
}

impl<'a> AddSession<'a> {
    fn new(ctx: &'a RepoContext) -> Self {
        let repo_cfg = RepoConfig::load(&ctx.git_dir);
        let refs = RefTable::load(&ctx.git_dir);
        Self {
            ctx,
            repo_cfg,
            refs,
            bare_repo: None,
        }
    }

    fn bare_repo(&mut self) -> Result<&git2::Repository> {
        if self.bare_repo.is_none() {
            self.bare_repo = Some(git2::Repository::open_bare(&self.ctx.git_dir)?);
        }
        Ok(self.bare_repo.as_ref().expect("just initialized"))
    }

    /// Does a local branch with this exact name exist?
    fn local_branch_exists(&mut self, branch: &str) -> Result<bool> {
        if !self.repo_cfg.needs_git2_ref_fallback() {
            return Ok(self.refs.resolve(&format!("refs/heads/{branch}")).is_some());
        }
        let repo = self.bare_repo()?;
        match repo.find_branch(branch, git2::BranchType::Local).map(drop) {
            Ok(()) => Ok(true),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Resolve an existing local branch to its target commit OID.
    fn local_branch_oid(&mut self, branch: &str) -> Option<git2::Oid> {
        if !self.repo_cfg.needs_git2_ref_fallback() {
            return self
                .refs
                .resolve(&format!("refs/heads/{branch}"))
                .map(to_git2_oid);
        }
        let repo = self.bare_repo().ok()?;
        repo.find_branch(branch, git2::BranchType::Local)
            .ok()?
            .get()
            .peel_to_commit()
            .ok()
            .map(|c| c.id())
    }

    /// Base ref for a new branch or detached worktree: override > configured
    /// `default_base` > `origin/HEAD` / `origin/main` / `origin/master` when
    /// those peel > HEAD. An explicit base that does not resolve is an error.
    fn resolve_base(
        &mut self,
        config: &Config,
        base_override: Option<&str>,
    ) -> Result<ResolvedBaseRef> {
        resolve_base_in(self.bare_repo()?, config, base_override)
    }

    fn remote_names(&mut self) -> Result<Vec<String>> {
        Ok(self
            .bare_repo()?
            .remotes()?
            .iter()
            .filter_map(|name| name.ok().flatten())
            .map(str::to_owned)
            .collect())
    }

    /// Every remote that has `branch`, mapped through its fetch refspecs the
    /// way git resolves `git worktree add <path> <branch>`.
    fn remote_branches(&mut self, branch: &str) -> Result<Vec<RemoteBranch>> {
        let head = format!("refs/heads/{branch}");
        let names = self.remote_names()?;
        let repo = self.bare_repo()?;
        let mut found = Vec::new();
        for name in names {
            let Ok(remote) = repo.find_remote(&name) else {
                continue;
            };
            let full_ref = remote.refspecs().find_map(|spec| {
                if spec.direction() != git2::Direction::Fetch || !spec.src_matches(&head) {
                    return None;
                }
                let full_ref = spec.transform(&head).ok()?.as_str().ok()?.to_owned();
                repo.find_reference(&full_ref).ok()?.peel_to_commit().ok()?;
                Some(full_ref)
            });
            if let Some(full_ref) = full_ref {
                found.push(RemoteBranch {
                    remote: name,
                    full_ref,
                });
            }
        }
        Ok(found)
    }

    /// Decide which branch `typed` names. A local branch wins, then a branch
    /// that remotes have under that name, then `<remote>/<branch>`. Anything
    /// else is a new branch called `typed`.
    fn resolve_target(&mut self, typed: &str, has_base: bool) -> Result<Target> {
        if !is_valid_branch_name(typed) {
            let hint = suggest_branch_name(typed)
                .map(|name| format!("; try '{name}'"))
                .unwrap_or_default();
            return Err(Error::Other(format!(
                "'{typed}' is not a valid branch name{hint}"
            )));
        }
        if self.local_branch_exists(typed)? {
            return Ok(Target {
                branch: typed.to_string(),
                exists: true,
                remote: None,
            });
        }

        let mut matches = self.remote_branches(typed)?;
        if matches.is_empty() {
            let mut remotes = self.remote_names()?;
            remotes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            let mut unmatched: Option<(String, &str)> = None;
            for remote in remotes {
                let Some(branch) = typed.strip_prefix(&format!("{remote}/")) else {
                    continue;
                };
                let found = self
                    .remote_branches(branch)?
                    .into_iter()
                    .find(|found| found.remote == remote);
                if let Some(found) = found.filter(|_| is_valid_branch_name(branch)) {
                    return Ok(Target {
                        exists: self.local_branch_exists(branch)?,
                        branch: branch.to_string(),
                        remote: Some(found),
                    });
                }
                if unmatched.is_none() {
                    unmatched = Some((remote, branch));
                }
            }
            if !has_base {
                if let Some((remote, branch)) = unmatched {
                    return Err(Error::Other(format!(
                        "'{remote}' is a remote, and no branch '{branch}' was fetched from it. \
                         Fetch and try again, or set a base to create a branch named '{typed}'"
                    )));
                }
            }
        }

        // With an explicit base the choice between remotes is already made.
        if matches.len() > 1 && !has_base {
            let preferred = self
                .bare_repo()?
                .config()?
                .get_string("checkout.defaultRemote")
                .ok();
            match matches
                .iter()
                .position(|m| Some(&m.remote) == preferred.as_ref())
            {
                Some(ix) => matches.swap(0, ix),
                None => {
                    let remotes: Vec<&str> = matches.iter().map(|m| m.remote.as_str()).collect();
                    return Err(Error::Other(format!(
                        "branch '{typed}' exists on several remotes ({}); choose one as the \
                         base, for example `--from {}`",
                        remotes.join(", "),
                        matches[0].label()
                    )));
                }
            }
        }
        Ok(Target {
            branch: typed.to_string(),
            exists: false,
            remote: matches.into_iter().next(),
        })
    }

    /// Whether a new branch tracks its base. Only the remote branch of the
    /// same name is a useful upstream: with any other, a plain `git push` is
    /// refused or goes to the wrong branch. An explicit
    /// `branch.autoSetupMerge` still wins; `None` leaves it to git.
    fn tracks(&mut self, branch: &str, base: &ResolvedBaseRef) -> Result<Option<bool>> {
        let config = self.bare_repo()?.config()?.snapshot()?;
        const KEY: &str = "branch.autoSetupMerge";
        // `true` is git's default written out, so it means the same as unset.
        if config.get_bool(KEY).is_ok_and(|on| !on) {
            return Ok(Some(false));
        }
        if let Ok(value) = config.get_str(KEY) {
            if value.eq_ignore_ascii_case("always") || value.eq_ignore_ascii_case("inherit") {
                return Ok(None);
            }
        }
        let same_name = match base.full_ref.as_deref() {
            Some(full_ref) if base.is_remote() => self
                .remote_branches(branch)?
                .iter()
                .any(|remote| remote.full_ref == full_ref),
            _ => false,
        };
        Ok(Some(same_name))
    }
}

struct ResolvedBaseRef {
    /// What to pass to git.
    spec: String,
    target_oid: Option<git2::Oid>,
    /// Full name of the ref behind `spec`, with symbolic refs followed.
    full_ref: Option<String>,
}

impl ResolvedBaseRef {
    /// Name to show: `origin/main` rather than `refs/remotes/origin/HEAD`.
    fn label(&self) -> &str {
        short_ref(self.full_ref.as_deref().unwrap_or(&self.spec))
    }

    fn is_remote(&self) -> bool {
        self.full_ref
            .as_deref()
            .is_some_and(|name| name.starts_with("refs/remotes/"))
    }
}

fn resolve_base_in(
    repo: &git2::Repository,
    config: &Config,
    base_override: Option<&str>,
) -> Result<ResolvedBaseRef> {
    let spec = match base_override.or(config.default_base.as_deref()) {
        Some(spec) => spec.to_string(),
        // Full remote ref names keep a local branch called `origin/HEAD` or
        // `origin/main` from shadowing the remote default base.
        None => match [
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
            "refs/remotes/origin/master",
        ]
        .into_iter()
        .find(|spec| worktree::resolve_base_commit(repo, spec).is_ok())
        {
            Some(spec) => spec.to_string(),
            None => {
                let head = repo.head().ok();
                return Ok(ResolvedBaseRef {
                    spec: "HEAD".to_string(),
                    target_oid: head
                        .as_ref()
                        .and_then(|h| h.peel_to_commit().ok())
                        .map(|c| c.id()),
                    full_ref: head.as_ref().and_then(full_ref_name),
                });
            }
        },
    };
    let (oid, reference) = worktree::resolve_base_commit(repo, &spec)?;
    Ok(ResolvedBaseRef {
        target_oid: Some(oid),
        full_ref: reference.as_ref().and_then(full_ref_name),
        spec,
    })
}

fn full_ref_name(reference: &git2::Reference<'_>) -> Option<String> {
    reference.resolve().ok()?.name().ok().map(str::to_owned)
}

fn short_ref(name: &str) -> &str {
    name.strip_prefix("refs/remotes/")
        .or_else(|| name.strip_prefix("refs/heads/"))
        .unwrap_or(name)
}

/// Where a new branch starts when no base is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultBase {
    /// The real ref, such as `origin/main`.
    pub name: String,
    /// When this repository last fetched. `None` when unknown, or when the
    /// base is not a remote branch.
    pub last_fetch: Option<SystemTime>,
}

/// The default base for new branches, for the create forms to show.
pub fn default_base(ctx: &RepoContext, config: &Config) -> DefaultBase {
    let base = git2::Repository::open_bare(&ctx.git_dir)
        .map_err(Error::from)
        .and_then(|repo| resolve_base_in(&repo, config, None));
    match base {
        Ok(base) => DefaultBase {
            name: base.label().to_string(),
            last_fetch: base.is_remote().then(|| last_fetch(ctx)).flatten(),
        },
        Err(_) => DefaultBase {
            name: config.default_base.clone().unwrap_or_else(|| "HEAD".into()),
            last_fetch: None,
        },
    }
}

/// When this repository last fetched from any remote, or was cloned.
fn last_fetch(ctx: &RepoContext) -> Option<SystemTime> {
    // Each worktree has its own FETCH_HEAD. A fetch that failed leaves an
    // empty one behind, so only a file with content counts.
    let linked = std::fs::read_dir(ctx.git_dir.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    let fetched = std::iter::once(ctx.git_dir.clone())
        .chain(linked)
        .filter_map(|dir| std::fs::metadata(dir.join("FETCH_HEAD")).ok())
        .filter(|meta| meta.len() > 0)
        .filter_map(|meta| meta.modified().ok())
        .max();
    fetched.or_else(|| {
        // `git clone` writes no FETCH_HEAD but is the first reflog entry.
        let log = std::fs::read_to_string(ctx.git_dir.join("logs").join("HEAD")).ok()?;
        let (who, what) = log.lines().next()?.split_once('\t')?;
        if !what.starts_with("clone: from") {
            return None;
        }
        let seconds: u64 = who.rsplit(' ').nth(1)?.parse().ok()?;
        Some(UNIX_EPOCH + Duration::from_secs(seconds))
    })
}

const DAY: u64 = 24 * 60 * 60;

/// `3 days ago`, for a sentence.
pub fn ago(time: SystemTime) -> String {
    let seconds = time.elapsed().unwrap_or_default().as_secs();
    let (count, unit) = match seconds {
        0..60 => return "just now".to_string(),
        60..3600 => (seconds / 60, "minute"),
        3600..DAY => (seconds / 3600, "hour"),
        _ => (seconds / DAY, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

/// Whether git accepts `name` as a branch name.
pub fn is_valid_branch_name(name: &str) -> bool {
    !name.starts_with('-') && git2::Branch::name_is_valid(name).unwrap_or(false)
}

/// A valid name close to `name`, with dashes for the characters git refuses.
/// `None` when `name` is already valid or nothing usable is left.
pub fn suggest_branch_name(name: &str) -> Option<String> {
    let mut out = String::new();
    for c in name.trim().chars() {
        let refused = c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c);
        let c = if refused { '-' } else { c };
        if !(matches!(c, '-' | '.' | '/') && out.ends_with(c)) {
            out.push(c);
        }
    }
    let out = out.trim_matches(['-', '.', '/']);
    (out != name && is_valid_branch_name(out)).then(|| out.to_string())
}

/// Whether a person is there to answer a question: a terminal on both ends,
/// and no sign of CI or a coding agent.
pub fn can_prompt() -> bool {
    const NOT_A_PERSON: [&str; 9] = [
        "CI",
        "AI_AGENT",
        "AGENT",
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CODEX_THREAD_ID",
        "CURSOR_AGENT",
        "GEMINI_CLI",
        "OPENCODE",
    ];
    std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
        && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
        && NOT_A_PERSON
            .iter()
            .all(|var| std::env::var_os(var).is_none_or(|value| value.is_empty()))
}

/// Create a worktree for `args.branch`, creating the branch when needed.
pub fn run(args: &AddArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare_checked(global, Config::require_creation_settings)?;

    let branch = args.branch.as_deref().unwrap_or("");
    let json = args.json;
    let request = CreateRequest {
        branch,
        unique: args.unique,
        detach: args.detach,
        base_override: args.from.as_deref(),
        path_override: args.path.as_deref(),
        cd: args.cd,
        run_setup: !args.no_setup,
        hydrate: args.hydrate,
        ask_env_copy: !global.quiet && !json && can_prompt(),
        announce: !global.quiet && !json,
        quiet: global.quiet || json,
        verbose: global.verbose,
    };
    let mut created = create(&ctx, &config, &request)?;

    if args.open && created.failed_step.is_none() {
        match super::open::spawn_editor(&config, &created.path) {
            Ok(()) => {
                if !request.quiet {
                    eprintln!("opened {} in your editor", created.path.display());
                }
            }
            Err(error) => {
                created.failed_step = Some(StepFailed {
                    step: "--open".to_string(),
                    error,
                });
            }
        }
    }

    if json {
        let mut object = serde_json::json!({
            "ok": created.failed_step.is_none(),
            "action": "add",
            "name": created.name,
            "branch": created.branch,
            "path": created.canon_path,
            "detached": created.detached,
            "base": created.base,
            "upstream": created.upstream,
            "last_fetch": last_fetch(&ctx)
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_secs()),
        });
        if let Some(report) = &created.hydrated {
            object["hydrate"] = report.to_json();
        }
        if let Some(failed) = &created.failed_step {
            object["failed_step"] = failed.step.clone().into();
            object["error"] = failed.error.to_string().into();
        }
        crate::output::print_json(&object);
    }
    if let Some(failed) = created.failed_step.take() {
        return Err(failed.error);
    }

    let wrapper = crate::cdfile::cd_file().is_some();
    if request.announce && !args.open && !(args.cd && wrapper) {
        // Without the shell wrapper `wtm switch` cannot change directory, and
        // from outside the repository it would not find this worktree.
        if wrapper && global.repo.is_none() {
            eprintln!("Next: wtm switch {}", shell_word(&created.name));
        } else {
            eprintln!(
                "Next: cd {}",
                shell_word(&created.path.display().to_string())
            );
        }
    }

    Ok(())
}

/// `word` as one shell argument, quoted only when it needs it.
fn shell_word(word: &str) -> String {
    let plain = |c: char| {
        c.is_alphanumeric() || "/._-+@:,=%".contains(c) || (cfg!(windows) && "\\~".contains(c))
    };
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else if cfg!(windows) {
        format!("\"{word}\"")
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Create a worktree for `req.branch`, running post-create setup with
/// inherited stdio (setup command output goes straight to the CLI/TUI's own
/// stdout/stderr). See [`create_streaming`] for the GUI variant that
/// captures setup output instead of inheriting it; both share
/// `create_core` for everything before setup runs.
///
/// `Err` means no worktree was created. A step that fails afterwards is
/// reported in [`Created::failed_step`].
pub fn create(ctx: &RepoContext, config: &Config, req: &CreateRequest) -> Result<Created> {
    let created = create_core(ctx, config, req)?;
    if req.run_setup && config.setup.copy.is_empty() {
        if let setup::EnvCopy::Unanswered(files) = setup::env_copy(ctx) {
            if req.ask_env_copy {
                if let Err(e) = ask_env_copy(ctx, &files) {
                    eprintln!("warning: could not remember the answer about env files: {e}");
                }
            } else if !req.quiet {
                eprintln!(
                    "note: {} not copied. To have wtm copy env files, run `wtm add` in a \
                     terminal and answer its question",
                    files.join(", ")
                );
            }
        }
    }
    Ok(finish(ctx, config, req, created, |config, dest| {
        setup::run(config, &ctx.main_root, dest, req.quiet)
    }))
}

/// Create a worktree for `req.branch` exactly like [`create`], but run
/// post-create setup through [`setup::run_streaming`] so its steps and
/// command output are reported through `sink` instead of inherited — for
/// callers with no stdio to inherit into (the GUI).
///
/// `copy_env` is saved to `.git/config` only after the worktree itself has
/// been created, so a failed create never mutates repository config.
pub fn create_streaming(
    ctx: &RepoContext,
    config: &Config,
    req: &CreateRequest,
    copy_env: &[String],
    sink: &mut dyn FnMut(SetupEvent),
) -> Result<Created> {
    let mut created = create_core(ctx, config, req)?;
    if !copy_env.is_empty() {
        if let Err(error) = setup::remember_env_copy(ctx, copy_env) {
            created.failed_step = Some(StepFailed {
                step: "wtm.copyEnv".to_string(),
                error,
            });
            return Ok(created);
        }
    }
    Ok(finish(ctx, config, req, created, |config, dest| {
        setup::run_streaming(config, &ctx.main_root, dest, sink)
    }))
}

/// Run the steps after creation, recording the first one that fails.
fn finish(
    ctx: &RepoContext,
    config: &Config,
    req: &CreateRequest,
    mut created: Created,
    run_setup: impl FnOnce(&Config, &Path) -> std::result::Result<(), StepFailed>,
) -> Created {
    // Before the setup commands, so that a `flutter pub get` among them has
    // nothing left to do. The setup itself copies the local files.
    if req.hydrate || (req.run_setup && config.auto_hydrate) {
        let report = super::hydrate::caches(&ctx.main_root, &created.path);
        if !req.quiet {
            report.print_summary();
        }
        created.hydrated = Some(report);
    }
    let steps = || {
        if req.run_setup {
            run_setup(&with_env_copy(ctx, config), &created.path)?;
        }
        finish_cd(&created.path, req).map_err(|error| StepFailed {
            step: "--cd".to_string(),
            error,
        })
    };
    created.failed_step = steps().err();
    created
}

/// `config`, plus the env files a person agreed to have copied when it
/// configures no copies of its own.
pub(super) fn with_env_copy<'a>(ctx: &RepoContext, config: &'a Config) -> Cow<'a, Config> {
    if config.setup.copy.is_empty() {
        if let setup::EnvCopy::Files(files) = setup::env_copy(ctx) {
            let mut config = config.clone();
            config.setup.copy = files
                .into_iter()
                .map(|path| CopyEntry {
                    path,
                    mode: CopyMode::Copy,
                })
                .collect();
            return Cow::Owned(config);
        }
    }
    Cow::Borrowed(config)
}

/// Ask once per repository whether new worktrees get a copy of its env
/// files. Escape and Ctrl-C mean "not this time" and are not remembered.
fn ask_env_copy(ctx: &RepoContext, files: &[String]) -> Result<()> {
    let question = format!("Copy {} into new worktrees?", files.join(", "));
    let answer = {
        let _guard = super::StdoutToStderrGuard::new()?;
        inquire::Confirm::new(&question)
            .with_default(true)
            .with_help_message("wtm remembers the answer for this repository, in .git/config")
            .prompt()
    };
    match answer {
        Ok(copy) => setup::remember_env_copy(ctx, if copy { files } else { &[] }),
        Err(_) => {
            // Ctrl-C leaves the cursor on the question's line.
            eprintln!();
            Ok(())
        }
    }
}

/// Shared creation core: branch-in-use pre-check, destination resolution,
/// branch-exists check, native fast-path worktree creation (with `git worktree
/// add` fallback), and the success announcement.
fn create_core(ctx: &RepoContext, config: &Config, req: &CreateRequest) -> Result<Created> {
    config.require_creation_settings()?;
    if req.unique && req.detach {
        return Err(Error::Other(
            "--unique and --detach cannot be combined".into(),
        ));
    }
    let mut session = AddSession::new(ctx);
    if req.detach {
        return create_detached(&mut session, config, req);
    }
    if req.unique {
        return create_unique(&mut session, config, req);
    }
    if req.branch.is_empty() {
        return Err(Error::Other("a branch name is required".into()));
    }
    let target = session.resolve_target(req.branch, req.base_override.is_some())?;
    checkout_or_create(&mut session, config, req, target)
}

fn create_unique(
    session: &mut AddSession<'_>,
    config: &Config,
    req: &CreateRequest,
) -> Result<Created> {
    let stem = if req.branch.is_empty() {
        "wtm"
    } else {
        req.branch
    };
    for _ in 0..UNIQUE_ATTEMPTS {
        let branch = format!("{stem}/{}", unique_hex());
        let target = Target {
            exists: session.local_branch_exists(&branch)?,
            branch,
            remote: None,
        };
        match checkout_or_create(session, config, req, target) {
            Err(Error::BranchInUse { .. } | Error::DestinationExists(_)) => continue,
            other => return other,
        }
    }
    Err(Error::Other(format!(
        "could not allocate a unique branch under '{stem}/'"
    )))
}

fn create_detached(
    session: &mut AddSession<'_>,
    config: &Config,
    req: &CreateRequest,
) -> Result<Created> {
    let label = if req.branch.is_empty() {
        format!("wtm/{}", unique_hex())
    } else {
        req.branch.to_string()
    };
    let dest = destination(session.ctx, config, req.path_override, &label)?;
    if dest.exists() {
        return Err(Error::DestinationExists(dest));
    }
    if req.verbose {
        eprintln!("destination: {}", dest.display());
    }
    let base = session.resolve_base(config, req.base_override)?;
    if req.verbose {
        eprintln!("creating detached worktree from '{}'", base.spec);
    }

    let native = if let Some(target_oid) = base.target_oid {
        let ctx = session.ctx;
        let repo_cfg = &session.repo_cfg;
        if session.bare_repo.is_none() {
            session.bare_repo = Some(git2::Repository::open_bare(&ctx.git_dir)?);
        }
        let repo = session.bare_repo.as_ref().expect("just initialized");
        try_create_worktree(
            ctx,
            repo,
            repo_cfg,
            &dest,
            CreateMode::Detached,
            target_oid,
            None,
        )?
    } else {
        NativeCreateOutcome::Fallback
    };

    let (wt_name, canon_path) = match native {
        NativeCreateOutcome::Created {
            wt_name,
            canon_dest,
        } => (wt_name, canon_dest),
        NativeCreateOutcome::Fallback => {
            gitcmd::worktree_add_detach(&session.ctx.main_root, &dest, &base.spec, req.quiet)?;
            let canon = canonicalize_lossy(&dest);
            let name = read_registry_name(&canon);
            (name, canon)
        }
    };

    if req.announce {
        println!("Created detached worktree at {}", dest.display());
        eprintln!("Starts from {}.", describe_base(session.ctx, &base));
    }
    Ok(Created {
        name: wt_name,
        branch: None,
        path: dest,
        canon_path,
        detached: true,
        base: Some(base.label().to_string()),
        upstream: None,
        hydrated: None,
        failed_step: None,
    })
}

fn checkout_or_create(
    session: &mut AddSession<'_>,
    config: &Config,
    req: &CreateRequest,
    target: Target,
) -> Result<Created> {
    let branch = target.branch.as_str();
    let branch_exists = target.exists;

    // Pre-check: refuse when some worktree already has this branch checked
    // out (git would refuse too, but with a rougher message and after we
    // may already have created directories).
    if branch_exists {
        if let Some(existing_path) = worktree::find_branch_checked_out(session.ctx, branch)? {
            return Err(Error::BranchInUse {
                branch: branch.to_string(),
                path: existing_path,
            });
        }
    }

    let dest = destination(session.ctx, config, req.path_override, branch)?;
    if dest.exists() {
        return Err(Error::DestinationExists(dest));
    }
    if req.verbose {
        eprintln!("destination: {}", dest.display());
    }

    let mut base = None;
    let canon_path = if branch_exists {
        let native = if let Some(target_oid) = session.local_branch_oid(branch) {
            let ctx = session.ctx;
            let repo_cfg = &session.repo_cfg;
            if session.bare_repo.is_none() {
                session.bare_repo = Some(git2::Repository::open_bare(&ctx.git_dir)?);
            }
            let repo = session.bare_repo.as_ref().expect("just initialized");
            try_create_worktree(
                ctx,
                repo,
                repo_cfg,
                &dest,
                CreateMode::ExistingBranch { branch },
                target_oid,
                None,
            )?
        } else {
            NativeCreateOutcome::Fallback
        };

        match native {
            NativeCreateOutcome::Created { canon_dest, .. } => canon_dest,
            NativeCreateOutcome::Fallback => {
                gitcmd::worktree_add(&session.ctx.main_root, &dest, branch, req.quiet)?;
                canonicalize_lossy(&dest)
            }
        }
    } else {
        // An explicit base wins. Otherwise a branch some remote already has
        // starts from there.
        let start = req
            .base_override
            .or(target.remote.as_ref().map(|r| r.full_ref.as_str()));
        let base = base.insert(session.resolve_base(config, start)?);
        if req.verbose {
            eprintln!("creating branch '{branch}' from '{}'", base.spec);
        }
        let track = session.tracks(branch, base)?;
        let tracks = track == Some(true);

        // libgit2 looks an upstream up by its short name and prefers a local
        // branch called `origin/x`; git gets the full ref instead.
        let shadowed = tracks && session.local_branch_exists(base.label())?;
        let native = if let Some(target_oid) = base.target_oid.filter(|_| !shadowed) {
            let ctx = session.ctx;
            let repo_cfg = &session.repo_cfg;
            if session.bare_repo.is_none() {
                session.bare_repo = Some(git2::Repository::open_bare(&ctx.git_dir)?);
            }
            let repo = session.bare_repo.as_ref().expect("just initialized");
            try_create_worktree(
                ctx,
                repo,
                repo_cfg,
                &dest,
                CreateMode::NewBranch { branch },
                target_oid,
                tracks.then(|| base.label()),
            )?
        } else {
            NativeCreateOutcome::Fallback
        };

        match native {
            NativeCreateOutcome::Created { canon_dest, .. } => canon_dest,
            NativeCreateOutcome::Fallback => {
                // Tracking needs the branch itself, not `origin/HEAD`.
                let spec = base.full_ref.as_ref().filter(|_| tracks);
                gitcmd::worktree_add_new_branch(
                    &session.ctx.main_root,
                    &dest,
                    branch,
                    spec.unwrap_or(&base.spec),
                    track,
                    req.quiet,
                )?;
                canonicalize_lossy(&dest)
            }
        }
    };

    let upstream = resolve_created_upstream(&session.ctx.git_dir, branch);

    // Success line first: the worktree exists now, even if setup fails.
    if req.announce {
        println!("Created worktree '{branch}' at {}", dest.display());
        announce_start(session, req, &target, base.as_ref(), upstream.as_deref());
    }

    Ok(Created {
        name: branch.to_string(),
        branch: Some(branch.to_string()),
        path: dest,
        canon_path,
        detached: false,
        base: base.map(|base| base.label().to_string()),
        upstream,
        hydrated: None,
        failed_step: None,
    })
}

/// Say which code the new worktree holds, on stderr.
fn announce_start(
    session: &mut AddSession<'_>,
    req: &CreateRequest,
    target: &Target,
    base: Option<&ResolvedBaseRef>,
    upstream: Option<&str>,
) {
    let Some(base) = base else {
        if req.base_override.is_some() {
            eprintln!(
                "note: branch '{}' already exists, so the base was not used",
                target.branch
            );
        }
        if let Some(remote) = &target.remote {
            eprintln!(
                "note: this is your local branch '{}', which may differ from {}",
                target.branch,
                remote.label()
            );
        }
        return;
    };
    if upstream.is_some_and(|upstream| upstream == base.label()) {
        eprintln!("Starts from {}, and tracks it.", base.label());
        return;
    }
    eprintln!("New branch from {}.", describe_base(session.ctx, base));
    let stale = base.is_remote()
        && last_fetch(session.ctx)
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age.as_secs() >= DAY);
    let mut remotes = session.remote_names().unwrap_or_default();
    remotes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let source = remotes
        .iter()
        .find_map(|r| Some((r, base.label().strip_prefix(r.as_str())?.strip_prefix('/')?)));
    if let Some((remote, name)) = source.filter(|_| stale) {
        eprintln!("hint: for newer code, run `git pull {remote} {name}` in the new worktree");
    }
}

/// Read the branch's upstream after creation, falling back to `git2` when
/// `<git_dir>/config` uses `[include]`/`[includeIf]`/`worktreeConfig` or a
/// refspec defined outside the repo-local config file.
fn resolve_created_upstream(git_dir: &Path, branch: &str) -> Option<String> {
    let cfg = RepoConfig::load(git_dir);
    if !cfg.needs_git2_config_fallback() {
        match cfg.resolve_upstream_ref(branch) {
            UpstreamConfig::Ref(name) => return Some(short_ref(&name).to_string()),
            UpstreamConfig::None => return None,
            UpstreamConfig::Unmapped => {}
        }
    }
    let repo = git2::Repository::open_bare(git_dir).ok()?;
    let buf = repo
        .branch_upstream_name(&format!("refs/heads/{branch}"))
        .ok()?;
    let name = buf.as_str().ok()?;
    Some(short_ref(name).to_string())
}

/// `origin/main (last fetch: 3 days ago)`.
fn describe_base(ctx: &RepoContext, base: &ResolvedBaseRef) -> String {
    match last_fetch(ctx).filter(|_| base.is_remote()) {
        Some(time) => format!("{} (last fetch: {})", base.label(), ago(time)),
        None => base.label().to_string(),
    }
}

/// Extract the registry entry name from `<worktree>/.git` (`gitdir:
/// .../worktrees/<name>`), falling back to the directory basename.
fn read_registry_name(worktree: &Path) -> String {
    if let Some(gitdir) = parse_gitdir_file(&worktree.join(".git"), worktree) {
        if let Some(name) = gitdir.file_name().and_then(|n| n.to_str()) {
            return name.to_string();
        }
    }
    worktree
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Request the parent-shell directory change (`--cd`), after every setup
/// step has already succeeded — shared by [`create`] and [`create_streaming`].
fn finish_cd(dest: &Path, req: &CreateRequest) -> Result<()> {
    if req.cd {
        let wrote = crate::cdfile::request(dest)?;
        if !wrote && !req.quiet {
            eprintln!("{}", super::init::NO_WRAPPER_HINT);
        }
    }
    Ok(())
}

/// Destination directory: an explicit override (made absolute against the
/// cwd) wins, otherwise the configured path template rendered for this
/// branch.
fn destination(
    ctx: &RepoContext,
    config: &Config,
    path_override: Option<&Path>,
    branch: &str,
) -> Result<PathBuf> {
    match path_override {
        Some(p) => {
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                std::env::current_dir()?.join(p)
            };
            Ok(template::normalize(&abs))
        }
        None => template::render(
            &config.path_template,
            &TemplateContext {
                repo_name: &ctx.repo_name,
                branch,
                main_root: &ctx.main_root,
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_names_are_valid_and_close_to_what_was_typed() {
        for (typed, expected) in [
            ("fix login page", Some("fix-login-page")),
            ("  fix  login ", Some("fix-login")),
            ("feat/what?", Some("feat/what")),
            ("-foo", Some("foo")),
            ("a..b", Some("a.b")),
            ("/lead//ing/", Some("lead/ing")),
            ("fine", None),
            ("???", None),
            ("", None),
        ] {
            assert_eq!(suggest_branch_name(typed).as_deref(), expected, "{typed:?}");
        }
        assert!(!is_valid_branch_name("bad name"));
        assert!(!is_valid_branch_name("-foo"));
        assert!(!is_valid_branch_name("HEAD"));
        assert!(!is_valid_branch_name("nul\0"));
        assert!(is_valid_branch_name("feature/login"));
    }

    #[test]
    fn ago_reads_as_a_sentence() {
        let at = |seconds| ago(SystemTime::now() - Duration::from_secs(seconds));
        assert_eq!(at(5), "just now");
        assert_eq!(at(60), "1 minute ago");
        assert_eq!(at(2 * 3600 + 5), "2 hours ago");
        assert_eq!(at(3 * DAY + 5), "3 days ago");
        assert_eq!(ago(SystemTime::now() + Duration::from_secs(90)), "just now");
    }

    #[test]
    fn next_step_is_quoted_only_when_the_shell_needs_it() {
        assert_eq!(shell_word("feature/login"), "feature/login");
        assert_eq!(shell_word("").len(), 2);
        let quoted = shell_word("/tmp/my repo/$x");
        assert_eq!(quoted.len(), "/tmp/my repo/$x".len() + 2, "{quoted}");
    }
}
