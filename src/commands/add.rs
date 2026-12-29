//! `wtm add` — create a worktree for an existing or new branch.
//!
//! The creation flow itself lives in the `create` core so that every
//! frontend — the CLI command, the TUI create form, and the GUI — shares one
//! implementation (checks, destination resolution, git invocation, setup
//! automation).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cli::{AddArgs, GlobalArgs};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::gitfast::config::RepoConfig;
use crate::gitfast::create::{try_create_worktree, CreateMode, NativeCreateOutcome};
use crate::gitfast::refs::RefTable;
use crate::gitfast::to_git2_oid;
use crate::repo::{canonicalize_lossy, parse_gitdir_file, RepoContext};
use crate::setup::SetupEvent;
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
    /// Base ref override for a newly created branch (`--from` / TUI form);
    /// `None` falls back to the configured `default_base`, then HEAD.
    pub base_override: Option<&'a str>,
    /// Destination override (`--path`); `None` renders the path template.
    pub path_override: Option<&'a Path>,
    /// Write the cd file (`--cd`) so the shell wrapper changes directory.
    pub cd: bool,
    /// Run the configured post-create setup (copy entries and commands).
    pub run_setup: bool,
    /// Print the "Created worktree ..." success line on stdout.
    pub announce: bool,
    pub quiet: bool,
    pub verbose: bool,
}

/// Result of creating a worktree, carrying all fields needed by `add --json`
/// without a post-add registry lookup.
struct CreateOutcome {
    /// Display name matching `LightWorktree::display_name()` (the branch name,
    /// or the allocated registry entry name when detached).
    name: String,
    branch: Option<String>,
    /// Uncanonicalized destination path returned to callers (`create` /
    /// `create_streaming` / human announcement).
    path: PathBuf,
    /// Canonicalized destination path matching `worktree::containing_light`.
    canon_path: PathBuf,
    detached: bool,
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
        if let Some(spec) = base_override.or(config.default_base.as_deref()) {
            let repo = self.bare_repo()?;
            let (oid, reference) = worktree::resolve_base_commit(repo, spec)?;
            let upstream = remote_upstream_shorthand(reference.as_ref());
            return Ok(ResolvedBaseRef {
                spec: spec.to_string(),
                target_oid: Some(oid),
                upstream_shorthand: upstream,
            });
        }

        if !self.repo_cfg.needs_git2_ref_fallback() {
            if let Some((spec, _oid)) = self.refs.probe_default_base() {
                let repo = self.bare_repo()?;
                if let Ok((oid, reference)) = worktree::resolve_base_commit(repo, spec) {
                    let upstream = remote_upstream_shorthand(reference.as_ref());
                    return Ok(ResolvedBaseRef {
                        spec: spec.to_string(),
                        target_oid: Some(oid),
                        upstream_shorthand: upstream,
                    });
                }
                if let Some(fallback_spec) = worktree::effective_default_base(repo, None) {
                    let (oid, reference) = worktree::resolve_base_commit(repo, &fallback_spec)?;
                    let upstream = remote_upstream_shorthand(reference.as_ref());
                    return Ok(ResolvedBaseRef {
                        spec: fallback_spec,
                        target_oid: Some(oid),
                        upstream_shorthand: upstream,
                    });
                }
            }
            let head_oid = self.refs.resolve("HEAD").map(to_git2_oid);
            return Ok(ResolvedBaseRef {
                spec: "HEAD".to_string(),
                target_oid: head_oid,
                upstream_shorthand: None,
            });
        }

        let repo = self.bare_repo()?;
        match worktree::effective_default_base(repo, None) {
            None => {
                let head_oid = repo
                    .head()
                    .ok()
                    .and_then(|h| h.peel_to_commit().ok())
                    .map(|c| c.id());
                Ok(ResolvedBaseRef {
                    spec: "HEAD".to_string(),
                    target_oid: head_oid,
                    upstream_shorthand: None,
                })
            }
            Some(spec) => {
                let (oid, reference) = worktree::resolve_base_commit(repo, &spec)?;
                let upstream = remote_upstream_shorthand(reference.as_ref());
                Ok(ResolvedBaseRef {
                    spec,
                    target_oid: Some(oid),
                    upstream_shorthand: upstream,
                })
            }
        }
    }
}

struct ResolvedBaseRef {
    spec: String,
    target_oid: Option<git2::Oid>,
    upstream_shorthand: Option<String>,
}

/// If `reference` (after peeling symbolic refs like `refs/remotes/origin/HEAD`)
/// points to a remote-tracking branch `refs/remotes/<remote>/<branch>`, return
/// `"<remote>/<branch>"` for `Branch::set_upstream`.
fn remote_upstream_shorthand(reference: Option<&git2::Reference<'_>>) -> Option<String> {
    let resolved = reference?.resolve().ok()?;
    let full = resolved.name().ok()?;
    full.strip_prefix("refs/remotes/").map(str::to_owned)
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
        announce: !global.quiet && !json,
        quiet: global.quiet || json,
        verbose: global.verbose,
    };
    let outcome = create_with_outcome(&ctx, &config, &request)?;

    if json {
        crate::output::print_json(&serde_json::json!({
            "ok": true,
            "action": "add",
            "name": outcome.name,
            "branch": outcome.branch,
            "path": outcome.canon_path,
            "detached": outcome.detached,
        }));
    }

    if args.open {
        super::open::spawn_editor(&config, &outcome.path)?;
        if !global.quiet {
            eprintln!("opened {} in your editor", outcome.path.display());
        }
    }

    Ok(())
}

/// Create a worktree for `req.branch`, running post-create setup with
/// inherited stdio (setup command output goes straight to the CLI/TUI's own
/// stdout/stderr). See [`create_streaming`] for the GUI variant that
/// captures setup output instead of inheriting it; both share
/// `create_core` for everything before setup runs.
pub fn create(ctx: &RepoContext, config: &Config, req: &CreateRequest) -> Result<PathBuf> {
    create_with_outcome(ctx, config, req).map(|o| o.path)
}

fn create_with_outcome(
    ctx: &RepoContext,
    config: &Config,
    req: &CreateRequest,
) -> Result<CreateOutcome> {
    let outcome = create_core(ctx, config, req)?;
    if req.run_setup {
        setup::run(config, &ctx.main_root, &outcome.path, req.quiet)?;
    }
    finish_cd(&outcome.path, req)?;
    Ok(outcome)
}

/// Create a worktree for `req.branch` exactly like [`create`], but run
/// post-create setup through [`setup::run_streaming`] so its steps and
/// command output are reported through `sink` instead of inherited — for
/// callers with no stdio to inherit into (the GUI).
pub fn create_streaming(
    ctx: &RepoContext,
    config: &Config,
    req: &CreateRequest,
    sink: &mut dyn FnMut(SetupEvent),
) -> Result<PathBuf> {
    let outcome = create_core(ctx, config, req)?;
    if req.run_setup {
        setup::run_streaming(config, &ctx.main_root, &outcome.path, sink)?;
    }
    finish_cd(&outcome.path, req)?;
    Ok(outcome.path)
}

/// Shared creation core: branch-in-use pre-check, destination resolution,
/// branch-exists check, native fast-path worktree creation (with `git worktree
/// add` fallback), and the success announcement. Returns [`CreateOutcome`]
/// (the destination exists after success even if subsequent setup fails).
fn create_core(ctx: &RepoContext, config: &Config, req: &CreateRequest) -> Result<CreateOutcome> {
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
    checkout_or_create(&mut session, config, req, req.branch)
}

fn create_unique(
    session: &mut AddSession<'_>,
    config: &Config,
    req: &CreateRequest,
) -> Result<CreateOutcome> {
    let stem = if req.branch.is_empty() {
        "wtm"
    } else {
        req.branch
    };
    for _ in 0..UNIQUE_ATTEMPTS {
        let branch = format!("{stem}/{}", unique_hex());
        match checkout_or_create(session, config, req, &branch) {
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
) -> Result<CreateOutcome> {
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
    }
    Ok(CreateOutcome {
        name: wt_name,
        branch: None,
        path: dest,
        canon_path,
        detached: true,
    })
}

fn checkout_or_create(
    session: &mut AddSession<'_>,
    config: &Config,
    req: &CreateRequest,
    branch: &str,
) -> Result<CreateOutcome> {
    let branch_exists = session.local_branch_exists(branch)?;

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
        let base = session.resolve_base(config, req.base_override)?;
        if req.verbose {
            eprintln!("creating branch '{branch}' from '{}'", base.spec);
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
                CreateMode::NewBranch { branch },
                target_oid,
                base.upstream_shorthand.as_deref(),
            )?
        } else {
            NativeCreateOutcome::Fallback
        };

        match native {
            NativeCreateOutcome::Created { canon_dest, .. } => canon_dest,
            NativeCreateOutcome::Fallback => {
                gitcmd::worktree_add_new_branch(
                    &session.ctx.main_root,
                    &dest,
                    branch,
                    &base.spec,
                    req.quiet,
                )?;
                canonicalize_lossy(&dest)
            }
        }
    };

    // Success line first: the worktree exists now, even if setup fails.
    if req.announce {
        println!("Created worktree '{branch}' at {}", dest.display());
    }

    Ok(CreateOutcome {
        name: branch.to_string(),
        branch: Some(branch.to_string()),
        path: dest,
        canon_path,
        detached: false,
    })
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
            eprintln!(
                "hint: `--cd` needs the shell wrapper; add \
                 `eval \"$(command wtm init zsh)\"` (or bash) to your shell rc"
            );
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
