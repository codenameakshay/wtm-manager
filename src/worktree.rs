//! Worktree registry enumeration and parallel status computation.
//!
//! All reads go through `git2`; this module NEVER spawns a `git` process.
//! Cheap fields (name/path/branch/HEAD) are resolved from the registry and
//! the shared ref store with a single open of the main repository. Expensive
//! status is computed in parallel with rayon, opening a fresh
//! `git2::Repository` per worktree inside each task (`Repository` is not
//! `Sync`).
//!
//! Status semantics:
//! - **dirty**: any entry in `repo.statuses` with `include_untracked(true)`,
//!   ignored files excluded, `exclude_submodules(true)`.
//! - **ahead/behind**: `branch.upstream()` + `graph_ahead_behind`; both are
//!   `None` when the branch has no upstream.
//! - **upstream_gone**: the branch has upstream configuration
//!   (`branch.<name>.merge` in config) but the upstream ref no longer
//!   exists.
//! - **merged**, **new**, **unique commits**: see `src/landing.rs`. The base
//!   is resolved once in the MAIN repository from [`ListOptions::base`] via
//!   revparse. An explicit base must resolve; only an unset base uses the main
//!   worktree's HEAD. The main worktree and a worktree whose branch IS the
//!   base (or its local counterpart) are never flagged.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::error::{Error, Result};
use crate::gitfast::cache::{
    get_commit_meta, get_short_id, put_commit_meta, put_short_id, BulkStamp, FileStamp,
};
use crate::gitfast::commit_graph::{BaseAncestors, CommitGraph};
use crate::gitfast::config::{RepoConfig, UpstreamConfig};
use crate::gitfast::refs::RefTable;
use crate::gitfast::registry::read_linked_entries;
use crate::gitfast::status::{worktree_dirty_count, SharedStatusContext};
use crate::gitfast::{from_git2_oid, to_git2_oid, Oid20};
use crate::landing::{self, History, Tip, Verdict};
use crate::model::{WorktreeInfo, WorktreeStatus};
use crate::repo::RepoContext;

/// Put the main worktree first, then the most recently committed ones. Entries
/// without a known commit time go last.
pub fn sort_by_recent(items: &mut [WorktreeInfo]) {
    items.sort_by_cached_key(|info| {
        (
            !info.is_main,
            std::cmp::Reverse(info.head_time),
            info.display_name().to_lowercase(),
        )
    });
}

/// Options for listing.
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// Compute per-worktree status (dirty/ahead/behind/gone/merged) in
    /// parallel with rayon. When false, `WorktreeInfo.status` is None.
    pub with_status: bool,
    /// Base ref for merged detection, e.g. "origin/main" (config
    /// default_base). Resolved via revparse in the main repo; only `None`
    /// falls back to the main worktree HEAD.
    pub base: Option<String>,
}

/// Enumerate ALL worktrees from git's own registry: the main worktree first,
/// then every linked worktree (wherever it lives on disk), including entries
/// created by raw `git worktree add`. Registry entries whose directory has
/// been moved/deleted are returned with `is_missing = true` (never an error).
///
/// Metadata (paths, locks, prunability, refs, commit times, upstream/merged
/// graph status) is resolved through `src/gitfast/` with OID and graph
/// memoization; per-worktree dirty checks run in parallel via rayon, and
/// missing worktrees get `status: None`.
pub fn list(ctx: &RepoContext, opts: &ListOptions) -> Result<Vec<WorktreeInfo>> {
    let repo_cfg = RepoConfig::load(&ctx.git_dir);
    if repo_cfg.needs_git2_ref_fallback() {
        return list_via_git2(ctx, opts);
    }

    let mut refs = RefTable::load(&ctx.git_dir);
    let commit_graph = CommitGraph::load(&ctx.git_dir);
    let mut oid_cache = OidMetaCache::new(&ctx.git_dir, commit_graph.as_deref());

    let main_head_content = fs::read_to_string(ctx.git_dir.join("HEAD")).ok();
    let (raw_main_branch, main_oid) = main_head_content
        .as_deref()
        .map_or((None, None), |c| refs.resolve_head_content(c));
    let main_branch = if main_oid.is_some() {
        raw_main_branch
    } else {
        None
    };
    let (main_head, main_time, main_tree) =
        main_oid.map_or((None, None, None), |oid| oid_cache.resolve(oid));

    let linked_entries = read_linked_entries(&ctx.git_dir);
    let mut infos = Vec::with_capacity(1 + linked_entries.len());
    let mut tip_oids: Vec<Option<Oid20>> = Vec::with_capacity(1 + linked_entries.len());
    let mut head_trees: Vec<Option<Oid20>> = Vec::with_capacity(1 + linked_entries.len());
    let mut index_stamps: Vec<Option<Option<BulkStamp>>> =
        Vec::with_capacity(1 + linked_entries.len());

    infos.push(WorktreeInfo {
        name: "main".to_string(),
        path: ctx.main_root.clone(),
        branch: main_branch.clone(),
        head: main_head,
        is_main: true,
        is_missing: !ctx.main_root.exists(),
        is_locked: false,
        lock_reason: None,
        head_time: main_time,
        is_prunable: false,
        status: None,
    });
    tip_oids.push(main_oid);
    head_trees.push(main_tree);
    index_stamps.push(None);

    for entry in linked_entries {
        let (branch, oid) = if let Some(oid) = entry.pre_resolved_oid {
            (entry.branch, Some(oid))
        } else {
            entry
                .head_content
                .as_deref()
                .map_or((None, None), |c| refs.resolve_head_content(c))
        };
        let (head, head_time, head_tree) = oid.map_or((None, None, None), |o| oid_cache.resolve(o));
        infos.push(WorktreeInfo {
            name: entry.name,
            path: entry.path,
            branch,
            head,
            is_main: false,
            is_missing: entry.is_missing,
            is_locked: entry.is_locked,
            lock_reason: entry.lock_reason,
            head_time,
            is_prunable: entry.is_prunable,
            status: None,
        });
        tip_oids.push(oid);
        head_trees.push(head_tree);
        index_stamps.push(entry.index_stamp);
    }

    if !opts.with_status {
        return Ok(infos);
    }

    // Resolve the merged base once. When `opts.base` is unset, main's tip OID
    // and branch are already resolved above with zero extra repository opens.
    let base = if let Some(spec) = opts.base.as_deref() {
        let bare = oid_cache.bare_repo()?;
        resolve_base(bare, Some(spec))?
    } else {
        main_oid.map(|oid20| ResolvedBase {
            oid: to_git2_oid(oid20),
            oid20: Some(oid20),
            names: main_branch.into_iter().collect(),
        })
    };

    let mut base_ancestors = base.as_ref().and_then(|b| {
        let cg = commit_graph.as_deref()?;
        let base_idx = cg.lookup(&b.oid20?)?;
        BaseAncestors::new(cg, base_idx)
    });

    let mut ab_cache: HashMap<(Oid20, Oid20), Option<(usize, usize)>> = HashMap::new();
    let mut merged_cache: HashMap<Oid20, bool> = HashMap::new();
    let mut graph_statuses: Vec<GraphStatus> = Vec::with_capacity(infos.len());
    let mut history: Option<History> = None;

    for (info, &tip_oid) in infos.iter().zip(&tip_oids) {
        if info.is_missing || crate::platform::is_foreign_path(&info.path) {
            graph_statuses.push(GraphStatus::default());
            continue;
        }

        let mut ahead = None;
        let mut behind = None;
        let mut gone = false;

        if let Some(branch_name) = info.branch.as_deref() {
            if !repo_cfg.needs_git2_config_fallback() {
                match repo_cfg.resolve_upstream_ref(branch_name) {
                    UpstreamConfig::None => {}
                    UpstreamConfig::Unmapped => {
                        gone = true;
                    }
                    UpstreamConfig::Ref(up_ref) => match refs.resolve(&up_ref) {
                        None => {
                            gone = true;
                        }
                        Some(up_oid) => {
                            if let Some(local_oid) = tip_oid {
                                if let Some((a, b)) = compute_ahead_behind(
                                    local_oid,
                                    up_oid,
                                    commit_graph.as_deref(),
                                    &mut ab_cache,
                                    &mut oid_cache,
                                ) {
                                    ahead = Some(a);
                                    behind = Some(b);
                                }
                            }
                        }
                    },
                }
            } else if let Ok(bare) = oid_cache.bare_repo() {
                if let Ok(local) = bare.find_branch(branch_name, git2::BranchType::Local) {
                    let local_oid = local.get().target();
                    if let Ok(upstream) = local.upstream() {
                        if let (Some(lo), Some(uo)) = (local_oid, upstream.get().target()) {
                            if lo == uo {
                                ahead = Some(0);
                                behind = Some(0);
                            } else if let Ok((a, b)) = bare.graph_ahead_behind(lo, uo) {
                                ahead = Some(a);
                                behind = Some(b);
                            }
                        }
                    }
                    gone = upstream_gone(bare, &local);
                }
            }
        }

        let is_base_itself = info
            .branch
            .as_deref()
            .zip(base.as_ref())
            .is_some_and(|(name, base_ref)| base_ref.names.iter().any(|n| n == name));
        let in_base = match (tip_oid, base.as_ref()) {
            (Some(tip), Some(base_ref)) if !info.is_main && !is_base_itself => {
                if base_ref.oid20 == Some(tip) {
                    true
                } else if let Some(&cached) = merged_cache.get(&tip) {
                    cached
                } else {
                    let from_cg = commit_graph.as_deref().and_then(|cg| {
                        let tip_idx = cg.lookup(&tip)?;
                        base_ancestors.as_mut()?.is_ancestor(tip_idx)
                    });
                    let is_merged = match from_cg {
                        Some(m) => m,
                        None => oid_cache
                            .bare_repo()
                            .ok()
                            .and_then(|r| {
                                r.graph_descendant_of(base_ref.oid, to_git2_oid(tip)).ok()
                            })
                            .unwrap_or(false),
                    };
                    merged_cache.insert(tip, is_merged);
                    is_merged
                }
            }
            _ => false,
        };

        let mut verdict = Verdict::default();
        if let Some(tip) = tip_oid.filter(|_| !info.is_main && !is_base_itself) {
            if history.is_none() {
                history = History::open(&ctx.git_dir, base.as_ref().map(|b| b.oid)).ok();
            }
            if let Some(history) = history.as_mut() {
                let branch = info.branch.as_deref();
                verdict = history.judge(&Tip {
                    oid: to_git2_oid(tip),
                    branch,
                    log: landing::reflog_path(&ctx.git_dir, &info.name, branch),
                    in_base,
                    own_upstream: branch.is_some_and(|b| history.has_own_upstream(b)),
                    upstream_gone: gone,
                });
            }
        }

        graph_statuses.push(GraphStatus {
            ahead,
            behind,
            upstream_gone: gone,
            verdict,
        });
    }

    drop(oid_cache);

    let shared_status = SharedStatusContext::load(&ctx.git_dir, &repo_cfg);
    let worktrees_dir = ctx.git_dir.join("worktrees");

    infos
        .par_iter_mut()
        .zip(graph_statuses.into_par_iter())
        .zip(head_trees.into_par_iter())
        .zip(index_stamps.into_par_iter())
        .for_each(|(((info, gs), head_tree), idx_stamp)| {
            if !info.is_missing && !crate::platform::is_foreign_path(&info.path) {
                let index_path = if info.is_main {
                    ctx.git_dir.join("index")
                } else {
                    worktrees_dir.join(&info.name).join("index")
                };
                if let Some((dirty, dirty_count)) = worktree_dirty_count(
                    &info.path,
                    &index_path,
                    idx_stamp,
                    head_tree,
                    &shared_status,
                ) {
                    info.status = Some(WorktreeStatus {
                        dirty,
                        dirty_count,
                        ahead: gs.ahead,
                        behind: gs.behind,
                        upstream_gone: gs.upstream_gone,
                        merged: gs.verdict.merged,
                        new: gs.verdict.new,
                        unique_commits: gs.verdict.unique_commits,
                    });
                }
            }
        });

    Ok(infos)
}

/// Full `git2` fallback path used only for repositories with unsupported
/// format extensions (`extensions.refStorage = reftable` or `sha256`).
fn list_via_git2(ctx: &RepoContext, opts: &ListOptions) -> Result<Vec<WorktreeInfo>> {
    let main_repo = ctx.open_main()?;

    let mut infos = vec![main_info(ctx, &main_repo)];
    let names = main_repo.worktrees()?;
    for name in names.iter().filter_map(|n| n.ok().flatten()) {
        infos.push(linked_info(ctx, &main_repo, name));
    }

    if opts.with_status {
        let base = resolve_base(&main_repo, opts.base.as_deref())?;
        drop(main_repo);
        infos.par_iter_mut().for_each(|info| {
            if !info.is_missing && !crate::platform::is_foreign_path(&info.path) {
                info.status = compute_status(ctx, info, base.as_ref());
            }
        });
    }

    Ok(infos)
}

#[derive(Debug, Default)]
struct GraphStatus {
    ahead: Option<usize>,
    behind: Option<usize>,
    upstream_gone: bool,
    verdict: Verdict,
}

type OidMeta = (Option<String>, Option<i64>, Option<Oid20>);

/// Memoizes `(short_id, head_time, root_tree_oid)` per unique commit OID,
/// backed by the global immutable commit-metadata cache and pack/loose-dir
/// validated `short_id` cache so warm calls avoid opening `git2::Repository`
/// completely.
struct OidMetaCache<'a> {
    git_dir: &'a Path,
    commit_graph: Option<&'a CommitGraph>,
    pack_dir_stamp: Option<Option<FileStamp>>,
    bare_repo: Option<git2::Repository>,
    cache: HashMap<Oid20, OidMeta>,
}

impl<'a> OidMetaCache<'a> {
    fn new(git_dir: &'a Path, commit_graph: Option<&'a CommitGraph>) -> Self {
        Self {
            git_dir,
            commit_graph,
            pack_dir_stamp: None,
            bare_repo: None,
            cache: HashMap::new(),
        }
    }

    fn pack_stamp(&mut self) -> Option<FileStamp> {
        *self
            .pack_dir_stamp
            .get_or_insert_with(|| FileStamp::of_path(&self.git_dir.join("objects").join("pack")))
    }

    fn bare_repo(&mut self) -> Result<&git2::Repository> {
        if self.bare_repo.is_none() {
            self.bare_repo = Some(git2::Repository::open_bare(self.git_dir)?);
        }
        Ok(self.bare_repo.as_ref().expect("just initialized"))
    }

    fn resolve(&mut self, oid: Oid20) -> (Option<String>, Option<i64>, Option<Oid20>) {
        if let Some(cached) = self.cache.get(&oid) {
            return cached.clone();
        }

        let immutable_meta = get_commit_meta(&oid).or_else(|| {
            let cg = self.commit_graph?;
            let idx = cg.lookup(&oid)?;
            let meta = (cg.commit_time(idx), cg.root_tree_oid(idx));
            put_commit_meta(oid, meta);
            Some(meta)
        });
        let pack_stamp = self.pack_stamp();
        let cached_short = get_short_id(self.git_dir, pack_stamp, oid);

        if let (Some(short), Some((ts, tree))) = (cached_short.clone(), immutable_meta) {
            let res = (Some(short), Some(ts), Some(tree));
            self.cache.insert(oid, res.clone());
            return res;
        }

        let git_dir = self.git_dir;
        let result = match self.bare_repo() {
            Ok(repo) => {
                let g_oid = to_git2_oid(oid);
                if let Some((ts, tree)) = immutable_meta {
                    let short = cached_short.or_else(|| short_id(repo, g_oid));
                    if let Some(s) = &short {
                        put_short_id(git_dir, pack_stamp, oid, s.clone());
                    }
                    (short, Some(ts), Some(tree))
                } else if let Ok(commit) = repo.find_commit(g_oid) {
                    let short = cached_short.or_else(|| {
                        commit
                            .as_object()
                            .short_id()
                            .ok()
                            .and_then(|b| b.as_str().ok().map(str::to_owned))
                    });
                    let ts = commit.time().seconds();
                    let tree = from_git2_oid(commit.tree_id());
                    if let Some(t) = tree {
                        put_commit_meta(oid, (ts, t));
                    }
                    if let Some(s) = &short {
                        put_short_id(git_dir, pack_stamp, oid, s.clone());
                    }
                    (short, Some(ts), tree)
                } else {
                    let obj = repo.find_object(g_oid, None).ok();
                    let short = cached_short.or_else(|| {
                        obj.as_ref()
                            .and_then(|o| o.short_id().ok())
                            .and_then(|b| b.as_str().ok().map(str::to_owned))
                    });
                    let peeled = obj.as_ref().and_then(|o| o.peel_to_commit().ok());
                    let time = peeled.as_ref().map(|c| c.time().seconds());
                    let tree = peeled.as_ref().and_then(|c| from_git2_oid(c.tree_id()));
                    if let (Some(ts), Some(t)) = (time, tree) {
                        put_commit_meta(oid, (ts, t));
                    }
                    if let Some(s) = &short {
                        put_short_id(git_dir, pack_stamp, oid, s.clone());
                    }
                    (short, time, tree)
                }
            }
            Err(_) => (
                cached_short,
                immutable_meta.map(|m| m.0),
                immutable_meta.map(|m| m.1),
            ),
        };

        self.cache.insert(oid, result.clone());
        result
    }
}

fn compute_ahead_behind(
    local_oid: Oid20,
    up_oid: Oid20,
    commit_graph: Option<&CommitGraph>,
    cache: &mut HashMap<(Oid20, Oid20), Option<(usize, usize)>>,
    oid_cache: &mut OidMetaCache<'_>,
) -> Option<(usize, usize)> {
    if local_oid == up_oid {
        return Some((0, 0));
    }
    if let Some(&cached) = cache.get(&(local_oid, up_oid)) {
        return cached;
    }

    let from_cg = commit_graph.and_then(|cg| {
        let li = cg.lookup(&local_oid)?;
        let ui = cg.lookup(&up_oid)?;
        cg.ahead_behind(li, ui)
    });
    let res = match from_cg {
        Some(pair) => Some(pair),
        None => oid_cache.bare_repo().ok().and_then(|r| {
            r.graph_ahead_behind(to_git2_oid(local_oid), to_git2_oid(up_oid))
                .ok()
        }),
    };

    cache.insert((local_oid, up_oid), res);
    res
}

/// Minimal worktree identity resolved directly from `.git` metadata without
/// opening `libgit2` or resolving commit/status metadata.
#[derive(Debug, Clone)]
pub struct LightWorktree {
    /// Registry name of the worktree (`"main"` for the main working tree).
    pub name: String,
    /// Absolute path to the worktree's working directory.
    pub path: PathBuf,
    /// Checked-out branch, or `None` when HEAD is detached or unreadable.
    pub branch: Option<String>,
    /// Whether this is the main working tree.
    pub is_main: bool,
    /// Whether the registry entry's directory is missing from disk.
    pub is_missing: bool,
}

impl LightWorktree {
    /// The label shown to users and matched by `<name>` arguments: the branch
    /// name when one is checked out, otherwise the registry name.
    pub fn display_name(&self) -> &str {
        self.branch.as_deref().unwrap_or(&self.name)
    }
}

impl From<WorktreeInfo> for LightWorktree {
    fn from(info: WorktreeInfo) -> Self {
        Self {
            name: info.name,
            path: info.path,
            branch: info.branch,
            is_main: info.is_main,
            is_missing: info.is_missing,
        }
    }
}

/// Resolve `<name>` to a lightweight worktree handle without opening `git2`
/// or reading commit/lock metadata:
///
/// 1. O(1) exact registry name match (`"main"` or direct
///    `<git_dir>/worktrees/<name>` probe);
/// 2. exact checked-out branch name match;
/// 3. unique substring of `display_name()` (branch name, or registry name
///    when detached — deliberately ignoring hidden registry ids).
///
/// Unknown names return [`Error::WorktreeNotFound`], or
/// [`Error::BranchWithoutWorktree`] when a local branch has that name.
/// Ambiguous substring matches return [`Error::WorktreeAmbiguous`].
pub fn find_light(ctx: &RepoContext, name: &str) -> Result<LightWorktree> {
    // Tier 1 (O(1)): exact registry name `"main"`.
    if name == "main" {
        return Ok(light_main(ctx));
    }

    // Tier 1 (O(1)): direct probe of `<git_dir>/worktrees/<name>`.
    if is_safe_worktree_entry_name(name) {
        let entry_dir = ctx.git_dir.join("worktrees").join(name);
        if is_valid_worktree_dir(&entry_dir) && has_exact_entry_name(&entry_dir, name) {
            return Ok(light_linked(ctx, name));
        }
    }

    // Tier 2 (exact branch) and Tier 3 (unique substring of display_name).
    // Only reads `<git_dir>/HEAD` and `<git_dir>/worktrees/*/HEAD`; never
    // opens `git2`, computes short_ids, or canonicalizes non-matching paths.
    struct Candidate {
        is_main: bool,
        name: String,
        branch: Option<String>,
    }

    impl Candidate {
        fn display_name(&self) -> &str {
            self.branch.as_deref().unwrap_or(&self.name)
        }
    }

    let mut exact_branch_match: Option<Candidate> = None;
    let mut substring_matches: Vec<Candidate> = Vec::new();

    let main_branch = read_head_branch(&ctx.git_dir.join("HEAD"));
    if main_branch.as_deref() == Some(name) {
        exact_branch_match = Some(Candidate {
            is_main: true,
            name: "main".to_string(),
            branch: main_branch,
        });
    } else {
        let main_display = main_branch.as_deref().unwrap_or("main");
        if main_display.contains(name) {
            substring_matches.push(Candidate {
                is_main: true,
                name: "main".to_string(),
                branch: main_branch,
            });
        }
    }

    let worktrees_dir = ctx.git_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees_dir) {
        for entry in entries.flatten() {
            let Ok(entry_name) = entry.file_name().into_string() else {
                continue;
            };
            let entry_path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_dir = file_type.is_dir() || (file_type.is_symlink() && entry_path.is_dir());
            if !is_dir
                || !entry_path.join("gitdir").is_file()
                || !entry_path.join("commondir").is_file()
            {
                continue;
            }

            let Ok(head_content) = fs::read_to_string(entry_path.join("HEAD")) else {
                continue;
            };
            let branch = parse_head_branch(&head_content);

            // Tier 1 (exact registry name) always beats Tier 2 (branch match),
            // even for symlinked registry entries regardless of `read_dir` order.
            if entry_name == name {
                return Ok(light_linked_with_branch(ctx, &entry_name, branch));
            }

            if exact_branch_match.is_none() && branch.as_deref() == Some(name) {
                exact_branch_match = Some(Candidate {
                    is_main: false,
                    name: entry_name,
                    branch,
                });
                continue;
            }

            let display = branch.as_deref().unwrap_or(&entry_name);
            if display.contains(name) {
                substring_matches.push(Candidate {
                    is_main: false,
                    name: entry_name,
                    branch,
                });
            }
        }
    }

    if let Some(matched) = exact_branch_match {
        return if matched.is_main {
            Ok(light_main_with_branch(ctx, matched.branch))
        } else {
            Ok(light_linked_with_branch(ctx, &matched.name, matched.branch))
        };
    }

    match substring_matches.as_slice() {
        [single] => {
            if single.is_main {
                Ok(light_main_with_branch(ctx, single.branch.clone()))
            } else {
                Ok(light_linked_with_branch(
                    ctx,
                    &single.name,
                    single.branch.clone(),
                ))
            }
        }
        [] if has_local_branch(ctx, name) => Err(Error::BranchWithoutWorktree(name.to_string())),
        [] => Err(Error::WorktreeNotFound(name.to_string())),
        many => {
            let candidates = many
                .iter()
                .map(Candidate::display_name)
                .collect::<Vec<_>>()
                .join(", ");
            Err(Error::WorktreeAmbiguous {
                name: name.to_string(),
                candidates,
            })
        }
    }
}

/// Compares names itself: on a case-insensitive disk, looking up `Feat` would
/// also find `feat`.
fn has_local_branch(ctx: &RepoContext, name: &str) -> bool {
    ctx.open_main().is_ok_and(|repo| {
        repo.branches(Some(git2::BranchType::Local))
            .is_ok_and(|branches| {
                branches
                    .flatten()
                    .any(|(branch, _)| branch.name().is_ok_and(|found| found == Some(name)))
            })
    })
}

/// Resolve `<name>` to a worktree: exact match on registry name, then branch
/// name, then unique substring of the **display name** (the branch, or the
/// registry name when HEAD is detached). Substring matching deliberately
/// ignores a hidden registry id that the user never typed — agent worktrees
/// share prefixes like `t3code-` while checking out unrelated branches.
/// Unknown names are [`Error::WorktreeNotFound`]. Ambiguous substring
/// matches are [`Error::WorktreeAmbiguous`], with the query kept separate
/// from the candidate list. Never computes status.
pub fn find(ctx: &RepoContext, name: &str) -> Result<WorktreeInfo> {
    let light = find_light(ctx, name)?;
    hydrate_light(ctx, &light)
}

/// Lightweight lookup of the worktree containing `path`, avoiding `git2` and
/// full registry enumeration. Walks upward from the deepest existing ancestor
/// of `path` to the nearest `.git` (innermost-first = longest prefix, which
/// naturally handles nested worktrees), verifies its common dir against
/// `ctx.git_dir`, and falls back to a lightweight `gitdir` scan only when the
/// upward walk finds no match.
pub fn containing_light(ctx: &RepoContext, path: &Path) -> Result<Option<LightWorktree>> {
    if crate::platform::is_foreign_path(path) {
        return Ok(None);
    }
    let (probe, start_dir) = resolve_probe_and_start_dir(path);

    if let Some(start) = start_dir {
        let worktrees_dir = ctx.git_dir.join("worktrees");
        for dir in start.ancestors() {
            let dot_git = dir.join(".git");
            let Ok(sym_meta) = fs::symlink_metadata(&dot_git) else {
                continue;
            };
            let is_symlink = sym_meta.file_type().is_symlink();
            let meta = if is_symlink {
                fs::metadata(&dot_git).ok()
            } else {
                Some(sym_meta)
            };
            let Some(meta) = meta else {
                continue;
            };

            if meta.is_dir() {
                if dot_git.join("HEAD").is_file() {
                    let git_dir = if is_symlink {
                        crate::repo::canonicalize_lossy(&dot_git)
                    } else {
                        dot_git
                    };
                    if git_dir == ctx.git_dir && dir == ctx.main_root {
                        return Ok(Some(light_main(ctx)));
                    }
                }
            } else if meta.is_file() {
                if let Some(gitdir_path) = crate::repo::parse_gitdir_file(&dot_git, dir) {
                    if crate::platform::is_foreign_path(&gitdir_path) {
                        continue;
                    }
                    if let Some(common_path) = crate::repo::read_commondir(&gitdir_path) {
                        if crate::platform::is_foreign_path(&common_path) {
                            continue;
                        }
                        if crate::repo::canonicalize_lossy(&common_path) == ctx.git_dir {
                            let canon_gitdir = crate::repo::canonicalize_lossy(&gitdir_path);
                            if canon_gitdir.parent() == Some(worktrees_dir.as_path()) {
                                if let Some(name) =
                                    canon_gitdir.file_name().and_then(|n| n.to_str())
                                {
                                    let branch = read_head_branch(&canon_gitdir.join("HEAD"));
                                    return Ok(Some(LightWorktree {
                                        name: name.to_string(),
                                        path: dir.to_path_buf(),
                                        branch,
                                        is_main: false,
                                        is_missing: false,
                                    }));
                                }
                            }
                        }
                    } else if crate::repo::canonicalize_lossy(&gitdir_path) == ctx.git_dir
                        && dir == ctx.main_root
                    {
                        return Ok(Some(light_main(ctx)));
                    }
                }
            }
        }
    }

    // Fallback: lightweight scan over main + `<git_dir>/worktrees/*/gitdir`
    // (handles paths outside the repo or worktrees whose `.git` file is missing).
    let mut best: Option<(bool, String, PathBuf, usize)> = None;

    if ctx.main_root.exists() && probe.starts_with(&ctx.main_root) {
        let depth = ctx.main_root.components().count();
        best = Some((true, "main".to_string(), ctx.main_root.clone(), depth));
    }

    let worktrees_dir = ctx.git_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees_dir) {
        for entry in entries.flatten() {
            let Ok(entry_name) = entry.file_name().into_string() else {
                continue;
            };
            let entry_path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_dir = file_type.is_dir() || (file_type.is_symlink() && entry_path.is_dir());
            if !is_dir {
                continue;
            }
            let Some(wt_path) = registered_path(&ctx.git_dir, &entry_name) else {
                continue;
            };
            if crate::platform::is_foreign_path(&wt_path) {
                continue;
            }
            let Ok(canon_wt) = crate::platform::canonicalize(&wt_path) else {
                continue;
            };
            if probe.starts_with(&canon_wt) {
                let depth = canon_wt.components().count();
                if best.as_ref().is_none_or(|b| depth > b.3) {
                    best = Some((false, entry_name, canon_wt, depth));
                }
            }
        }
    }

    Ok(best.map(|(is_main, name, wt_path, _)| {
        if is_main {
            light_main(ctx)
        } else {
            let branch = read_head_branch(&ctx.git_dir.join("worktrees").join(&name).join("HEAD"));
            LightWorktree {
                name,
                path: wt_path,
                branch,
                is_main: false,
                is_missing: false,
            }
        }
    }))
}

/// Worktree containing `path` (used to detect "you are removing the worktree
/// you are standing in"). None if path is in no known worktree.
pub fn containing(ctx: &RepoContext, path: &Path) -> Result<Option<WorktreeInfo>> {
    let Some(light) = containing_light(ctx, path)? else {
        return Ok(None);
    };
    Ok(Some(hydrate_light(ctx, &light)?))
}

/// Return the path of the worktree that currently has `branch` checked out, if
/// any, by reading `<git_dir>/HEAD` and `<git_dir>/worktrees/*/HEAD` directly.
pub(crate) fn find_branch_checked_out(ctx: &RepoContext, branch: &str) -> Result<Option<PathBuf>> {
    if read_head_branch(&ctx.git_dir.join("HEAD")).as_deref() == Some(branch) {
        return Ok(Some(ctx.main_root.clone()));
    }

    let worktrees_dir = ctx.git_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees_dir) {
        for entry in entries.flatten() {
            let Ok(entry_name) = entry.file_name().into_string() else {
                continue;
            };
            let entry_path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_dir = file_type.is_dir() || (file_type.is_symlink() && entry_path.is_dir());
            if !is_dir {
                continue;
            }
            if read_head_branch(&entry_path.join("HEAD")).as_deref() == Some(branch)
                && entry_path.join("gitdir").is_file()
            {
                let (wt_path, _) = linked_path(&ctx.git_dir, &entry_name);
                return Ok(Some(wt_path));
            }
        }
    }

    Ok(None)
}

fn hydrate_light(ctx: &RepoContext, light: &LightWorktree) -> Result<WorktreeInfo> {
    let main_repo = ctx.open_main()?;
    if light.is_main {
        Ok(main_info(ctx, &main_repo))
    } else {
        Ok(linked_info(ctx, &main_repo, &light.name))
    }
}

fn is_safe_worktree_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn is_valid_worktree_dir(entry_dir: &Path) -> bool {
    entry_dir.is_dir()
        && entry_dir.join("gitdir").is_file()
        && entry_dir.join("HEAD").is_file()
        && entry_dir.join("commondir").is_file()
}

/// Guard against case-insensitive filesystems (e.g. macOS APFS) matching
/// `"feat-a"` to an on-disk directory named `"Feat-A"` on the O(1) direct probe.
fn has_exact_entry_name(entry_dir: &Path, expected: &str) -> bool {
    let Ok(sym_meta) = fs::symlink_metadata(entry_dir) else {
        return false;
    };
    if sym_meta.file_type().is_symlink() {
        return false;
    }
    crate::platform::canonicalize(entry_dir)
        .ok()
        .and_then(|canon| canon.file_name().map(|n| n == expected))
        .unwrap_or(false)
}

fn light_main(ctx: &RepoContext) -> LightWorktree {
    let branch = read_head_branch(&ctx.git_dir.join("HEAD"));
    light_main_with_branch(ctx, branch)
}

fn light_main_with_branch(ctx: &RepoContext, branch: Option<String>) -> LightWorktree {
    LightWorktree {
        name: "main".to_string(),
        path: ctx.main_root.clone(),
        branch,
        is_main: true,
        is_missing: !ctx.main_root.exists(),
    }
}

fn light_linked(ctx: &RepoContext, name: &str) -> LightWorktree {
    let branch = read_head_branch(&ctx.git_dir.join("worktrees").join(name).join("HEAD"));
    light_linked_with_branch(ctx, name, branch)
}

fn light_linked_with_branch(
    ctx: &RepoContext,
    name: &str,
    branch: Option<String>,
) -> LightWorktree {
    let (path, is_missing) = linked_path(&ctx.git_dir, name);
    LightWorktree {
        name: name.to_string(),
        path,
        branch,
        is_main: false,
        is_missing,
    }
}

fn read_head_branch(head_file: &Path) -> Option<String> {
    let content = fs::read_to_string(head_file).ok()?;
    parse_head_branch(&content)
}

fn parse_head_branch(content: &str) -> Option<String> {
    let line = content.lines().next()?.trim();
    let refname = line.strip_prefix("ref:")?.trim();
    refname.strip_prefix("refs/heads/").map(str::to_owned)
}

/// Canonicalize `path` (or its deepest existing ancestor, preserving any
/// non-existent trailing components) and return the deepest existing directory
/// to start upward `.git` walks from.
fn resolve_probe_and_start_dir(path: &Path) -> (PathBuf, Option<PathBuf>) {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };

    if let Ok(canon) = crate::platform::canonicalize(&abs) {
        let start_dir = if canon.is_dir() {
            Some(canon.clone())
        } else {
            canon.parent().map(Path::to_path_buf)
        };
        return (canon, start_dir);
    }

    let mut suffix = Vec::new();
    let mut cur = abs.as_path();
    while let Some(part) = cur.file_name() {
        suffix.push(part.to_os_string());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                if let Ok(canon_ancestor) = crate::platform::canonicalize(parent) {
                    let start_dir = if canon_ancestor.is_dir() {
                        Some(canon_ancestor.clone())
                    } else {
                        canon_ancestor.parent().map(Path::to_path_buf)
                    };
                    let mut probe = canon_ancestor;
                    for s in suffix.into_iter().rev() {
                        probe.push(s);
                    }
                    return (probe, start_dir);
                }
                cur = parent;
            }
            _ => break,
        }
    }

    (abs, None)
}

/// Cap on dirty file paths stored in [`WorktreeDetails`] (the total count is
/// always exact).
const DETAIL_DIRTY_CAP: usize = 15;
/// Cap on recent commits stored in [`WorktreeDetails`].
const DETAIL_COMMIT_CAP: usize = 10;

/// One line of recent history in [`WorktreeDetails`].
#[derive(Debug, Clone)]
pub struct CommitLine {
    /// Abbreviated commit id.
    pub id: String,
    /// First line of the commit message.
    pub summary: String,
}

/// Read-only detail data for one worktree (TUI detail pane). Everything is
/// capped so computing it stays cheap on large repositories.
#[derive(Debug, Clone)]
pub struct WorktreeDetails {
    /// Upstream branch shorthand (e.g. "origin/main"), when configured.
    pub upstream: Option<String>,
    /// Dirty/untracked file paths, at most `DETAIL_DIRTY_CAP` entries.
    pub dirty_files: Vec<String>,
    /// Exact total number of dirty/untracked entries. `None` when the
    /// status scan failed — never `Some(0)` in that case, which would
    /// render as a known-clean worktree.
    pub dirty_total: Option<usize>,
    /// Most recent commits from HEAD, at most `DETAIL_COMMIT_CAP` entries.
    pub commits: Vec<CommitLine>,
}

/// Dirty-status semantics shared everywhere `wtm` checks for uncommitted
/// changes: untracked files count, ignored files and submodules don't.
pub fn dirty_status_options() -> git2::StatusOptions {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .include_ignored(false)
        .exclude_submodules(true);
    opts
}

/// Detail data for the worktree at `path`, read with git2 only (never a
/// spawned `git` process). Returns `None` when the directory cannot be
/// opened as a repository (e.g. a missing worktree); individual sub-reads
/// degrade to empty values rather than failing the whole lookup.
pub fn details(path: &Path) -> Option<WorktreeDetails> {
    if crate::platform::is_foreign_path(path) {
        return None;
    }
    let repo = git2::Repository::open(path).ok()?;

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

    let mut status_opts = dirty_status_options();
    let (dirty_files, dirty_total) = match repo.statuses(Some(&mut status_opts)) {
        Ok(statuses) => {
            let total = statuses.len();
            let mut files = Vec::with_capacity(total.min(DETAIL_DIRTY_CAP));
            for entry in statuses.iter().take(DETAIL_DIRTY_CAP) {
                if let Ok(path) = entry.path() {
                    files.push(path.to_owned());
                }
            }
            (files, Some(total))
        }
        Err(_) => (Vec::new(), None),
    };

    // Recent history from HEAD; an unborn branch yields no commits.
    let mut commits = Vec::new();
    if let Some(head_oid) = head_oid {
        if let Ok(mut walk) = repo.revwalk() {
            if walk.push(head_oid).is_ok() {
                commits.reserve(DETAIL_COMMIT_CAP);
                for oid in walk.take(DETAIL_COMMIT_CAP).flatten() {
                    if let Ok(c) = repo.find_commit(oid) {
                        commits.push(CommitLine {
                            id: short_hex(oid),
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

/// Fast 7-character lowercase hex abbreviation of `oid` without an ODB prefix
/// disambiguation scan.
fn short_hex(oid: git2::Oid) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let b = oid.as_bytes();
    let buf = [
        HEX[(b[0] >> 4) as usize],
        HEX[(b[0] & 0x0f) as usize],
        HEX[(b[1] >> 4) as usize],
        HEX[(b[1] & 0x0f) as usize],
        HEX[(b[2] >> 4) as usize],
        HEX[(b[2] & 0x0f) as usize],
        HEX[(b[3] >> 4) as usize],
    ];
    String::from_utf8(buf.to_vec()).expect("hex ASCII bytes are valid UTF-8")
}

/// Base tip resolved once in the main repository; shared read-only across the
/// rayon status tasks (only an `Oid` and owned strings, both `Sync`).
struct ResolvedBase {
    oid: git2::Oid,
    oid20: Option<Oid20>,
    /// Names identifying the base itself (the raw spec and the resolved
    /// reference shorthand): a worktree whose branch matches one of these is
    /// never flagged merged.
    names: Vec<String>,
}

/// When `default_base` is unset, prefer a remote default that actually
/// exists: the first of `origin/HEAD`, `origin/main`, `origin/master` that
/// peels to a commit. `None` leaves [`list`] on the main worktree HEAD.
pub fn effective_default_base(repo: &git2::Repository, configured: Option<&str>) -> Option<String> {
    if let Some(spec) = configured {
        return Some(spec.to_string());
    }
    for spec in ["origin/HEAD", "origin/main", "origin/master"] {
        if resolve_base_commit(repo, spec).is_ok() {
            return Some(spec.to_string());
        }
    }
    None
}

/// [`effective_default_base`] resolved directly from `<git_dir>` refs when
/// possible (zero `git2` opens when `configured` is set or when no remote
/// default exists).
pub fn listing_base(ctx: &RepoContext, configured: Option<&str>) -> Result<Option<String>> {
    if let Some(spec) = configured {
        return Ok(Some(spec.to_string()));
    }
    let repo_cfg = RepoConfig::load(&ctx.git_dir);
    if !repo_cfg.needs_git2_ref_fallback() {
        let mut refs = RefTable::load(&ctx.git_dir);
        let Some((spec, oid)) = refs.probe_default_base() else {
            return Ok(None);
        };
        if CommitGraph::load(&ctx.git_dir).is_some_and(|cg| cg.lookup(&oid).is_some()) {
            return Ok(Some(spec.to_string()));
        }
        let repo = git2::Repository::open_bare(&ctx.git_dir)?;
        if resolve_base_commit(&repo, spec).is_ok() {
            return Ok(Some(spec.to_string()));
        }
        return Ok(effective_default_base(&repo, None));
    }
    let repo = ctx.open_main()?;
    Ok(effective_default_base(&repo, None))
}

/// Resolve `spec` to a commit oid in `repo`, along with the reference it
/// went through (when any), for callers that also need its shorthand name.
/// The error message is shared with [`crate::commands::add`]'s base
/// validation so a bad `default_base` reads the same way everywhere.
pub fn resolve_base_commit<'repo>(
    repo: &'repo git2::Repository,
    spec: &str,
) -> Result<(git2::Oid, Option<git2::Reference<'repo>>)> {
    let unresolved = || {
        Error::Other(format!(
            "configured base '{spec}' does not resolve to a commit"
        ))
    };
    let (object, reference) = repo.revparse_ext(spec).map_err(|_| unresolved())?;
    let commit = object
        .peel(git2::ObjectType::Commit)
        .map_err(|_| unresolved())?;
    Ok((commit.id(), reference))
}

/// Resolve the merged-detection base in the MAIN repo. An explicit base is
/// strict; only an absent base falls back to HEAD.
fn resolve_base(repo: &git2::Repository, base: Option<&str>) -> Result<Option<ResolvedBase>> {
    if let Some(spec) = base {
        let (oid, reference) = resolve_base_commit(repo, spec)?;
        let mut names = vec![spec.to_string()];
        if let Some(short) = reference.as_ref().and_then(|r| r.shorthand().ok()) {
            if short != spec {
                names.push(short.to_string());
            }
        }
        // `origin/HEAD` or `origin/main` also protects a local `main`.
        if let Some(local) = reference
            .and_then(|r| r.resolve().ok())
            .and_then(|r| Some(r.name().ok()?.strip_prefix("refs/remotes/")?.to_string()))
            .and_then(|name| Some(name.split_once('/')?.1.to_string()))
        {
            names.push(local);
        }
        return Ok(Some(ResolvedBase {
            oid,
            oid20: from_git2_oid(oid),
            names,
        }));
    }

    let Some(head) = repo.head().ok() else {
        return Ok(None);
    };
    let Some(oid) = head.peel_to_commit().ok().map(|commit| commit.id()) else {
        return Ok(None);
    };
    let mut names = Vec::new();
    if head.is_branch() {
        if let Ok(short) = head.shorthand() {
            names.push(short.to_string());
        }
    }
    Ok(Some(ResolvedBase {
        oid,
        oid20: from_git2_oid(oid),
        names,
    }))
}

/// Compute expensive status for one worktree by opening a fresh repository at
/// `path` (safe to call from a rayon task). Returns None when the worktree
/// cannot be opened; individual sub-checks degrade to their zero values
/// rather than failing the whole listing.
fn compute_status(
    ctx: &RepoContext,
    info: &WorktreeInfo,
    base: Option<&ResolvedBase>,
) -> Option<WorktreeStatus> {
    let repo = git2::Repository::open(&info.path).ok()?;

    let dirty_count = repo.statuses(Some(&mut dirty_status_options())).ok()?.len();
    let dirty = dirty_count > 0;

    let mut ahead = None;
    let mut behind = None;
    let mut gone = false;
    let mut tip: Option<git2::Oid> = None;

    if let Some(name) = info.branch.as_deref() {
        if let Ok(local) = repo.find_branch(name, git2::BranchType::Local) {
            tip = local.get().target();
            if let Ok(upstream) = local.upstream() {
                if let (Some(local_oid), Some(upstream_oid)) = (tip, upstream.get().target()) {
                    if let Ok((a, b)) = repo.graph_ahead_behind(local_oid, upstream_oid) {
                        ahead = Some(a);
                        behind = Some(b);
                    }
                }
            }
            gone = upstream_gone(&repo, &local);
        }
    }

    // Detached HEAD (or unreadable branch ref): fall back to HEAD's commit.
    if tip.is_none() {
        tip = repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| c.id());
    }

    let verdict = tip.map_or(Verdict::default(), |tip| judge(ctx, info, tip, gone, base));
    Some(WorktreeStatus {
        dirty,
        dirty_count,
        ahead,
        behind,
        upstream_gone: gone,
        merged: verdict.merged,
        new: verdict.new,
        unique_commits: verdict.unique_commits,
    })
}

fn judge(
    ctx: &RepoContext,
    info: &WorktreeInfo,
    tip: git2::Oid,
    upstream_gone: bool,
    base: Option<&ResolvedBase>,
) -> Verdict {
    let branch = info.branch.as_deref();
    let is_base_itself = branch
        .zip(base)
        .is_some_and(|(name, base)| base.names.iter().any(|n| n == name));
    if info.is_main || is_base_itself {
        return Verdict::default();
    }
    let Ok(mut history) = History::open(&ctx.git_dir, base.map(|b| b.oid)) else {
        return Verdict::default();
    };
    history.judge(&Tip {
        oid: tip,
        branch,
        log: landing::reflog_path(&ctx.git_dir, &info.name, branch),
        in_base: history.in_base(tip),
        own_upstream: branch.is_some_and(|b| history.has_own_upstream(b)),
        upstream_gone,
    })
}

/// Judge one worktree outside a full listing, for the app's single-row
/// refresh. `base` is the listing's base (see [`listing_base`]).
pub fn judge_one(
    ctx: &RepoContext,
    info: &WorktreeInfo,
    tip: git2::Oid,
    upstream_gone: bool,
    base: Option<&str>,
) -> Verdict {
    let base = git2::Repository::open_bare(&ctx.git_dir)
        .ok()
        .and_then(|repo| resolve_base(&repo, base).ok().flatten());
    judge(ctx, info, tip, upstream_gone, base.as_ref())
}

/// Does `branch` have upstream configuration (`branch.<name>.merge`) whose
/// ref no longer exists? Shared with the GUI's branch listing so "upstream
/// gone" means the same thing everywhere.
pub fn upstream_gone(repo: &git2::Repository, branch: &git2::Branch) -> bool {
    match branch.upstream() {
        Ok(_) => false,
        Err(e) if e.code() == git2::ErrorCode::NotFound => {
            let Ok(Some(name)) = branch.name() else {
                return false;
            };
            repo.config()
                .and_then(|cfg| cfg.get_string(&format!("branch.{name}.merge")))
                .is_ok()
        }
        Err(_) => false,
    }
}

/// Info for the main working tree (always listed first, name "main").
fn main_info(ctx: &RepoContext, repo: &git2::Repository) -> WorktreeInfo {
    let head = repo.head().ok();
    let branch = head
        .as_ref()
        .filter(|h| h.is_branch())
        .and_then(|h| h.shorthand().ok())
        .map(str::to_owned);
    let head_commit = head.as_ref().and_then(|h| h.peel_to_commit().ok());
    let head_short = head_commit.as_ref().and_then(|c| short_id(repo, c.id()));
    let head_time = head_commit.as_ref().map(|c| c.time().seconds());

    WorktreeInfo {
        name: "main".to_string(),
        path: ctx.main_root.clone(),
        branch,
        head: head_short,
        is_main: true,
        is_missing: !ctx.main_root.exists(),
        is_locked: false,
        lock_reason: None,
        head_time,
        is_prunable: false,
        status: None,
    }
}

/// Info for one linked registry entry. Never fails: broken or moved/deleted
/// entries degrade to `is_missing: true` with whatever metadata can still be
/// recovered textually from the registry.
fn linked_info(ctx: &RepoContext, main_repo: &git2::Repository, name: &str) -> WorktreeInfo {
    let (path, is_locked, lock_reason, is_prunable, registered) =
        match main_repo.find_worktree(name) {
            Ok(wt) => {
                let (locked, reason) = match wt.is_locked() {
                    Ok(git2::WorktreeLockStatus::Locked(reason)) => {
                        let reason = reason.map(|s| s.trim_end().to_string());
                        (true, reason)
                    }
                    _ => (false, None),
                };
                let prunable = wt.is_prunable(None).unwrap_or(false);
                (
                    Some(wt.path().to_path_buf()),
                    locked,
                    reason,
                    prunable,
                    registered_path(&ctx.git_dir, name),
                )
            }
            Err(_) => {
                let reg = registered_path(&ctx.git_dir, name);
                (reg.clone(), false, None, true, reg)
            }
        };

    let foreign = registered.filter(|p| crate::platform::is_foreign_path(p));
    let (is_locked, lock_reason, is_prunable) = if foreign.is_some() {
        let reason = lock_reason
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| crate::platform::FOREIGN_LOCK_REASON.to_string());
        (true, Some(reason), false)
    } else {
        (is_locked, lock_reason, is_prunable)
    };

    let (path, is_missing) = match foreign {
        Some(p) => (p, false),
        None => match path {
            Some(p) if p.exists() => (crate::repo::canonicalize_lossy(&p), false),
            Some(p) => (p, true),
            None => (ctx.git_dir.join("worktrees").join(name), true),
        },
    };

    let (branch, head, head_time) = head_info(ctx, main_repo, name);

    WorktreeInfo {
        name: name.to_string(),
        path,
        branch,
        head,
        is_main: false,
        is_missing,
        is_locked,
        lock_reason,
        head_time,
        is_prunable,
        status: None,
    }
}

/// Recover a registry entry's worktree path textually from
/// `git_dir/worktrees/<name>/gitdir` (which stores `<worktree>/.git`, either
/// absolute or relative to `git_dir/worktrees/<name>`).
fn registered_path(git_dir: &Path, name: &str) -> Option<PathBuf> {
    let entry_dir = git_dir.join("worktrees").join(name);
    let content = fs::read_to_string(entry_dir.join("gitdir")).ok()?;
    crate::repo::parse_worktree_path(&entry_dir, &content)
}

/// Resolve a linked worktree's canonical path (when present on disk) and
/// whether its directory is missing.
fn linked_path(git_dir: &Path, name: &str) -> (PathBuf, bool) {
    match registered_path(git_dir, name) {
        Some(p) if crate::platform::is_foreign_path(&p) => (p, false),
        Some(p) if p.exists() => (crate::repo::canonicalize_lossy(&p), false),
        Some(p) => (p, true),
        None => (git_dir.join("worktrees").join(name), true),
    }
}

/// Cheap branch + short HEAD sha for a linked worktree, read textually from
/// `git_dir/worktrees/<name>/HEAD` (works even when the worktree directory
/// itself was deleted) and resolved through the main repo's shared ref/odb
/// store — no per-worktree repository open.
fn head_info(
    ctx: &RepoContext,
    main_repo: &git2::Repository,
    name: &str,
) -> (Option<String>, Option<String>, Option<i64>) {
    let head_file = ctx.git_dir.join("worktrees").join(name).join("HEAD");
    let Ok(content) = fs::read_to_string(&head_file) else {
        return (None, None, None);
    };
    let line = content.lines().next().unwrap_or("").trim();

    if let Some(refname) = line.strip_prefix("ref: ") {
        let branch = refname.strip_prefix("refs/heads/").map(str::to_owned);
        let oid = main_repo
            .find_reference(refname)
            .ok()
            .and_then(|r| r.resolve().ok())
            .and_then(|r| r.target());
        let (head, head_time) = oid.map_or((None, None), |o| commit_meta(main_repo, o));
        (branch, head, head_time)
    } else {
        // Detached HEAD: the file holds the raw commit id.
        let oid = git2::Oid::from_str(line).ok();
        let (head, head_time) = oid.map_or((None, None), |o| commit_meta(main_repo, o));
        (None, head, head_time)
    }
}

/// Short id and commit time from the main repository's object database.
fn commit_meta(repo: &git2::Repository, oid: git2::Oid) -> (Option<String>, Option<i64>) {
    let time = repo.find_commit(oid).ok().map(|c| c.time().seconds());
    (short_id(repo, oid), time)
}

/// Abbreviated (7+ chars, uniqueness-extended) object id via `short_id`.
pub fn short_id(repo: &git2::Repository, oid: git2::Oid) -> Option<String> {
    let object = repo.find_object(oid, None).ok()?;
    let buf = object.short_id().ok()?;
    buf.as_str().ok().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{commit_and_merge, commit_file, git, init_repo};

    /// tmp dir with `main/` containing an initialized repo (branch "main",
    /// one commit).
    fn fixture() -> (tempfile::TempDir, RepoContext) {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        (tmp, ctx)
    }

    fn add_worktree(ctx: &RepoContext, dest: &Path, branch: &str) {
        git(
            &ctx.main_root,
            &["worktree", "add", "-b", branch, dest.to_str().unwrap()],
        );
    }

    fn status_opts() -> ListOptions {
        ListOptions {
            with_status: true,
            base: None,
        }
    }

    fn entry<'a>(infos: &'a [WorktreeInfo], name: &str) -> &'a WorktreeInfo {
        infos
            .iter()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("no entry named {name}"))
    }

    #[test]
    fn lists_main_first_without_status() {
        let (_tmp, ctx) = fixture();
        let infos = list(&ctx, &ListOptions::default()).unwrap();
        assert_eq!(infos.len(), 1);
        let main = &infos[0];
        assert!(main.is_main);
        assert_eq!(main.name, "main");
        assert_eq!(main.branch.as_deref(), Some("main"));
        assert!(main.head.as_ref().is_some_and(|h| h.len() >= 7));
        assert!(main.status.is_none());
        let expected = ctx
            .open_main()
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .time()
            .seconds();
        assert_eq!(main.head_time, Some(expected));
    }

    #[test]
    fn lists_worktree_added_at_arbitrary_path() {
        let (tmp, ctx) = fixture();
        // Deliberately NOT a template-shaped location.
        let dest = tmp.path().join("elsewhere").join("deep").join("feat");
        add_worktree(&ctx, &dest, "feat");
        // Plus a detached worktree.
        let det = tmp.path().join("det");
        git(
            &ctx.main_root,
            &["worktree", "add", "--detach", det.to_str().unwrap()],
        );

        let infos = list(&ctx, &ListOptions::default()).unwrap();
        assert_eq!(infos.len(), 3);
        assert!(infos[0].is_main);

        let feat = entry(&infos, "feat");
        assert_eq!(feat.branch.as_deref(), Some("feat"));
        assert_eq!(feat.path, crate::platform::canonicalize(&dest).unwrap());
        assert!(!feat.is_missing);
        assert!(!feat.is_main);
        assert!(feat.head.is_some());

        let det = entry(&infos, "det");
        assert_eq!(det.branch, None, "detached HEAD has no branch");
        assert!(det.head.is_some());
        assert!(det.head_time.is_some());
        assert_eq!(det.head_time, feat.head_time);
        assert!(!det.is_locked);
        assert_eq!(det.lock_reason, None);
    }

    #[test]
    fn locked_worktree_exposes_lock_reason() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("locked");
        add_worktree(&ctx, &dest, "locked");
        git(
            &ctx.main_root,
            &[
                "worktree",
                "lock",
                dest.to_str().unwrap(),
                "--reason",
                "agent-in-use",
            ],
        );

        let infos = list(&ctx, &ListOptions::default()).unwrap();
        let locked = entry(&infos, "locked");
        assert!(locked.is_locked);
        assert_eq!(locked.lock_reason.as_deref(), Some("agent-in-use"));
        assert!(!entry(&infos, "main").is_locked);
        assert_eq!(entry(&infos, "main").lock_reason, None);
    }

    #[test]
    fn missing_worktree_is_listed_not_an_error() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("gone");
        add_worktree(&ctx, &dest, "doomed");
        fs::remove_dir_all(&dest).unwrap();

        let infos = list(&ctx, &status_opts()).unwrap();
        let gone = entry(&infos, "gone");
        assert!(gone.is_missing);
        // Branch recovered textually from git_dir/worktrees/gone/HEAD.
        assert_eq!(gone.branch.as_deref(), Some("doomed"));
        assert!(gone.is_prunable);
        assert!(gone.status.is_none(), "missing worktrees get no status");
    }

    #[test]
    fn dirty_includes_untracked_and_excludes_ignored() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &dest, "feat");

        // Clean right after creation.
        let infos = list(&ctx, &status_opts()).unwrap();
        let status = entry(&infos, "feat").status.clone().unwrap();
        assert!(!status.dirty);
        assert_eq!(status.dirty_count, 0);

        // Ignored files do not count as dirty.
        fs::write(dest.join(".gitignore"), "ignored.txt\n").unwrap();
        git(&dest, &["add", ".gitignore"]);
        git(&dest, &["commit", "-m", "gitignore"]);
        fs::write(dest.join("ignored.txt"), "x").unwrap();
        let infos = list(&ctx, &status_opts()).unwrap();
        let status = entry(&infos, "feat").status.clone().unwrap();
        assert!(!status.dirty);
        assert_eq!(status.dirty_count, 0);

        // An untracked file does.
        fs::write(dest.join("untracked.txt"), "x").unwrap();
        let infos = list(&ctx, &status_opts()).unwrap();
        let status = entry(&infos, "feat").status.clone().unwrap();
        assert!(status.dirty);
        assert_eq!(status.dirty_count, 1);

        // A second untracked file grows the exact count, not just the bool.
        fs::write(dest.join("untracked2.txt"), "x").unwrap();
        let infos = list(&ctx, &status_opts()).unwrap();
        let status = entry(&infos, "feat").status.clone().unwrap();
        assert!(status.dirty);
        assert_eq!(status.dirty_count, 2);
    }

    #[test]
    fn ahead_behind_with_and_without_upstream() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &dest, "feat");
        git(&dest, &["branch", "--set-upstream-to=main", "feat"]);

        // One commit on feat, one on main -> ahead 1, behind 1.
        commit_file(&dest, "feat.txt");
        commit_file(&ctx.main_root, "main.txt");

        let infos = list(&ctx, &status_opts()).unwrap();
        let feat = entry(&infos, "feat").status.as_ref().unwrap();
        assert_eq!(feat.ahead, Some(1));
        assert_eq!(feat.behind, Some(1));
        assert!(!feat.upstream_gone);

        // Main has no upstream -> both None.
        let main = entry(&infos, "main").status.as_ref().unwrap();
        assert_eq!(main.ahead, None);
        assert_eq!(main.behind, None);
        assert!(!main.upstream_gone);
    }

    #[test]
    fn upstream_gone_when_config_remains_but_ref_deleted() {
        let (tmp, ctx) = fixture();
        git(&ctx.main_root, &["branch", "tmp-up"]);
        let dest = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &dest, "feat");
        git(&dest, &["branch", "--set-upstream-to=tmp-up", "feat"]);
        git(&ctx.main_root, &["branch", "-D", "tmp-up"]);

        let infos = list(&ctx, &status_opts()).unwrap();
        let feat = entry(&infos, "feat").status.as_ref().unwrap();
        assert!(feat.upstream_gone);
        assert_eq!(feat.ahead, None);
        assert_eq!(feat.behind, None);
    }

    #[test]
    fn merged_against_default_base_main_head() {
        let (tmp, ctx) = fixture();
        // "done" has its commit in main -> merged.
        let done = tmp.path().join("wts").join("done");
        add_worktree(&ctx, &done, "done");
        commit_and_merge(&ctx.main_root, &done, "done.txt");
        // "fresh" points at main's tip and has no commits of its own -> new.
        let fresh = tmp.path().join("wts").join("fresh");
        add_worktree(&ctx, &fresh, "fresh");
        // "wip" has an extra commit -> not merged.
        let wip = tmp.path().join("wts").join("wip");
        add_worktree(&ctx, &wip, "wip");
        commit_file(&wip, "wip.txt");

        let infos = list(&ctx, &status_opts()).unwrap();
        assert!(entry(&infos, "done").status.as_ref().unwrap().merged);
        assert!(!entry(&infos, "wip").status.as_ref().unwrap().merged);
        let fresh = entry(&infos, "fresh").status.as_ref().unwrap();
        assert!(fresh.new && !fresh.merged);
        // The base's own worktree (branch == base shorthand) is never merged.
        assert!(!entry(&infos, "main").status.as_ref().unwrap().merged);
    }

    #[test]
    fn effective_default_base_prefers_origin_then_configured() {
        let (_tmp, ctx) = fixture();
        let repo = ctx.open_main().unwrap();
        assert_eq!(
            effective_default_base(&repo, None),
            None,
            "no origin refs: leave list on HEAD"
        );

        let oid = repo.head().unwrap().peel_to_commit().unwrap().id();
        git(
            &ctx.main_root,
            &["update-ref", "refs/remotes/origin/main", &oid.to_string()],
        );
        let repo = ctx.open_main().unwrap();
        assert_eq!(
            effective_default_base(&repo, None).as_deref(),
            Some("origin/main")
        );

        git(
            &ctx.main_root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        let repo = ctx.open_main().unwrap();
        assert_eq!(
            effective_default_base(&repo, None).as_deref(),
            Some("origin/HEAD")
        );
        assert_eq!(
            effective_default_base(&repo, Some("main")).as_deref(),
            Some("main"),
            "an explicit config wins"
        );
    }

    #[test]
    fn merged_with_explicit_base_and_rejects_unresolvable_base() {
        let (tmp, ctx) = fixture();
        let done = tmp.path().join("wts").join("done");
        add_worktree(&ctx, &done, "done");
        commit_and_merge(&ctx.main_root, &done, "done.txt");

        // Explicit base "main".
        let opts = ListOptions {
            with_status: true,
            base: Some("main".to_string()),
        };
        let infos = list(&ctx, &opts).unwrap();
        assert!(entry(&infos, "done").status.as_ref().unwrap().merged);
        assert!(!entry(&infos, "main").status.as_ref().unwrap().merged);

        // The main worktree remains non-merged when the configured base is
        // the remote-tracking ref for its local branch.
        git(
            &ctx.main_root,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        let remote_opts = ListOptions {
            with_status: true,
            base: Some("origin/main".to_string()),
        };
        let infos = list(&ctx, &remote_opts).unwrap();
        assert!(!entry(&infos, "main").status.as_ref().unwrap().merged);

        // An explicit unresolvable base is an error rather than a silent
        // fallback to HEAD.
        let opts = ListOptions {
            with_status: true,
            base: Some("no/such/ref".to_string()),
        };
        let err = list(&ctx, &opts).unwrap_err();
        assert!(err.to_string().contains("no/such/ref"), "{err}");
    }

    #[test]
    fn unreadable_worktree_status_is_unavailable() {
        let (tmp, ctx) = fixture();
        let not_a_repo = tmp.path().join("not-a-repository");
        fs::create_dir(&not_a_repo).unwrap();

        let mut info = list(&ctx, &ListOptions::default()).unwrap().remove(0);
        info.path = not_a_repo;
        assert!(compute_status(&ctx, &info, None).is_none());
    }

    #[test]
    fn find_resolves_name_branch_and_unique_substring() {
        let (tmp, ctx) = fixture();
        add_worktree(&ctx, &tmp.path().join("wts").join("feat-a"), "feat-a");
        add_worktree(&ctx, &tmp.path().join("wts").join("feat-b"), "feat-b");

        assert!(find(&ctx, "main").unwrap().is_main);
        assert_eq!(find(&ctx, "feat-a").unwrap().name, "feat-a");
        // Unique substring.
        assert_eq!(find(&ctx, "t-b").unwrap().name, "feat-b");
        // Resolution never computes status.
        assert!(find(&ctx, "feat-a").unwrap().status.is_none());
    }

    #[test]
    fn find_rejects_ambiguous_and_unknown_names() {
        let (tmp, ctx) = fixture();
        add_worktree(&ctx, &tmp.path().join("wts").join("feat-a"), "feat-a");
        add_worktree(&ctx, &tmp.path().join("wts").join("feat-b"), "feat-b");

        let err = find(&ctx, "feat").unwrap_err();
        match &err {
            Error::WorktreeAmbiguous { name, candidates } => {
                assert_eq!(name, "feat");
                assert!(
                    candidates.contains("feat-a") && candidates.contains("feat-b"),
                    "{candidates}"
                );
            }
            other => panic!("expected WorktreeAmbiguous, got {other}"),
        }
        let displayed = err.to_string();
        assert!(
            displayed.contains("named 'feat'"),
            "query must stay outside the hint: {displayed}"
        );
        assert!(
            !displayed.contains("named 'feat (ambiguous"),
            "hint must not nest inside the quoted name: {displayed}"
        );

        assert!(matches!(
            find(&ctx, "zzz").unwrap_err(),
            Error::WorktreeNotFound(_)
        ));
    }

    #[test]
    fn find_substring_ignores_hidden_registry_names() {
        let (tmp, ctx) = fixture();
        // Registry name is the directory basename (`t3code-aaaa`); the
        // user-facing branch is unrelated. Substring match on the hidden
        // id used to pull this in for a query like `t3code`.
        add_worktree(
            &ctx,
            &tmp.path().join("wts").join("t3code-aaaa"),
            "other/topic",
        );
        add_worktree(
            &ctx,
            &tmp.path().join("wts").join("t3code-bbbb"),
            "t3code/bbbb",
        );

        let found = find(&ctx, "t3code").unwrap();
        assert_eq!(found.branch.as_deref(), Some("t3code/bbbb"));

        // Exact registry name still resolves.
        assert_eq!(find(&ctx, "t3code-aaaa").unwrap().name, "t3code-aaaa");
    }

    #[test]
    fn details_reports_upstream_dirty_and_commits() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &dest, "feat");
        git(&dest, &["branch", "--set-upstream-to=main", "feat"]);
        commit_file(&dest, "one.txt");
        commit_file(&dest, "two.txt");
        fs::write(dest.join("dirty.txt"), "x").unwrap();

        let d = details(&dest).unwrap();
        assert_eq!(d.upstream.as_deref(), Some("main"));
        assert_eq!(d.dirty_total, Some(1));
        assert_eq!(d.dirty_files, vec!["dirty.txt".to_string()]);
        // README.md + one.txt + two.txt, newest first.
        assert_eq!(d.commits.len(), 3);
        assert_eq!(d.commits[0].summary, "two.txt");
        assert!(d.commits[0].id.len() >= 7);

        // The main worktree has no upstream and no dirty files.
        let main = details(&ctx.main_root).unwrap();
        assert_eq!(main.upstream, None);
        assert_eq!(main.dirty_total, Some(0));
        assert!(main.dirty_files.is_empty());
    }

    #[test]
    fn details_caps_lists_and_rejects_missing_directories() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &dest, "feat");

        // Commits first: `commit_file` stages everything in the worktree.
        for i in 0..(DETAIL_COMMIT_CAP + 2) {
            commit_file(&dest, &format!("c{i}.txt"));
        }
        for i in 0..(DETAIL_DIRTY_CAP + 5) {
            fs::write(dest.join(format!("f{i}.txt")), "x").unwrap();
        }
        let d = details(&dest).unwrap();
        assert_eq!(d.dirty_files.len(), DETAIL_DIRTY_CAP);
        assert_eq!(d.dirty_total, Some(DETAIL_DIRTY_CAP + 5));
        assert_eq!(d.commits.len(), DETAIL_COMMIT_CAP);

        assert!(details(&tmp.path().join("no-such-dir")).is_none());
    }

    #[test]
    fn containing_maps_paths_to_worktrees() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &dest, "feat");
        let sub = dest.join("src").join("deep");
        fs::create_dir_all(&sub).unwrap();

        assert_eq!(containing(&ctx, &sub).unwrap().unwrap().name, "feat");
        assert_eq!(
            containing(&ctx, &ctx.main_root.join("a"))
                .unwrap()
                .unwrap()
                .name,
            "main"
        );
        assert!(containing(&ctx, tmp.path()).unwrap().is_none());
    }

    #[test]
    fn find_light_enforces_precedence_safety_and_detached_and_missing() {
        let (tmp, ctx) = fixture();
        // Worktree A: registry name "alpha", branch "beta"
        add_worktree(&ctx, &tmp.path().join("wts").join("alpha"), "beta");
        // Worktree B: registry name "beta", branch "gamma"
        add_worktree(&ctx, &tmp.path().join("wts").join("beta"), "gamma");
        // Worktree C: detached HEAD, registry name "det-box"
        let det = tmp.path().join("wts").join("det-box");
        git(
            &ctx.main_root,
            &["worktree", "add", "--detach", det.to_str().unwrap()],
        );
        // Worktree D: mixed-case registry name to verify case-sensitive lookup
        add_worktree(&ctx, &tmp.path().join("wts").join("MixedCase"), "MixedCase");
        // Worktree E: missing directory on disk
        let gone = tmp.path().join("wts").join("gone-dir");
        add_worktree(&ctx, &gone, "gone-branch");
        fs::remove_dir_all(&gone).unwrap();

        // Tier 1 (exact registry name) beats Tier 2 (exact branch name).
        let exact_reg = find_light(&ctx, "beta").unwrap();
        assert_eq!(exact_reg.name, "beta");
        assert_eq!(exact_reg.branch.as_deref(), Some("gamma"));

        // Tier 2 (exact branch name) resolves when no registry dir shares the name.
        let exact_branch = find_light(&ctx, "gamma").unwrap();
        assert_eq!(exact_branch.name, "beta");

        // Detached HEAD resolves by registry name and unique substring of display_name.
        let det_exact = find_light(&ctx, "det-box").unwrap();
        assert_eq!(det_exact.branch, None);
        assert_eq!(det_exact.display_name(), "det-box");
        assert_eq!(find_light(&ctx, "t-bo").unwrap().name, "det-box");

        // Case-sensitive even on case-insensitive APFS.
        assert_eq!(find_light(&ctx, "MixedCase").unwrap().name, "MixedCase");
        assert!(matches!(
            find_light(&ctx, "mixedcase").unwrap_err(),
            Error::WorktreeNotFound(_)
        ));

        // Path traversal / unsafe component queries are never treated as registry paths.
        for unsafe_query in [".", "..", "../HEAD", "a\\b", "a\0b"] {
            assert!(
                matches!(
                    find_light(&ctx, unsafe_query).unwrap_err(),
                    Error::WorktreeNotFound(_)
                ),
                "query {unsafe_query:?} must not resolve"
            );
        }

        // Missing worktree resolves via both registry name and branch, and `find` hydrates metadata.
        let missing_by_reg = find_light(&ctx, "gone-dir").unwrap();
        assert!(missing_by_reg.is_missing);
        assert_eq!(missing_by_reg.branch.as_deref(), Some("gone-branch"));
        let missing_by_branch = find_light(&ctx, "gone-branch").unwrap();
        assert_eq!(missing_by_branch.name, "gone-dir");
        assert!(missing_by_branch.is_missing);

        let full = find(&ctx, "gone-dir").unwrap();
        assert!(full.is_missing);
        assert!(full.is_prunable);
        assert_eq!(full.branch.as_deref(), Some("gone-branch"));
    }

    #[test]
    fn find_light_resolves_main_when_on_non_main_branch() {
        let (_tmp, ctx) = fixture();
        git(&ctx.main_root, &["checkout", "-b", "develop"]);

        assert!(find_light(&ctx, "main").unwrap().is_main);
        assert!(find_light(&ctx, "develop").unwrap().is_main);
        assert!(find_light(&ctx, "velo").unwrap().is_main);
        assert!(matches!(
            find_light(&ctx, "mai").unwrap_err(),
            Error::WorktreeNotFound(_)
        ));
    }

    #[test]
    fn containing_handles_nested_worktrees_nonexistent_children_and_unrelated_repos() {
        let (tmp, ctx) = fixture();
        let nested = ctx
            .main_root
            .join(".claude")
            .join("worktrees")
            .join("agent");
        add_worktree(&ctx, &nested, "agent-branch");
        let nested_sub = nested.join("src");
        fs::create_dir_all(&nested_sub).unwrap();

        // Innermost nested worktree wins over main, including for non-existent descendants.
        assert_eq!(
            containing_light(&ctx, &nested_sub).unwrap().unwrap().name,
            "agent"
        );
        assert_eq!(
            containing_light(&ctx, &nested.join("no").join("such").join("file.rs"))
                .unwrap()
                .unwrap()
                .name,
            "agent"
        );
        // Existing file inside nested worktree.
        let file = nested_sub.join("f.txt");
        fs::write(&file, "hi").unwrap();
        assert_eq!(
            containing_light(&ctx, &file).unwrap().unwrap().name,
            "agent"
        );

        // Parent directory outside the nested worktree belongs to main.
        assert_eq!(
            containing_light(&ctx, &ctx.main_root.join(".claude"))
                .unwrap()
                .unwrap()
                .name,
            "main"
        );

        // Unrelated nested git repo inside main still maps to `ctx`'s main worktree.
        let other = ctx.main_root.join("vendor").join("other-repo");
        init_repo(&other);
        assert_eq!(
            containing_light(&ctx, &other.join("README.md"))
                .unwrap()
                .unwrap()
                .name,
            "main"
        );

        // Missing linked worktree is excluded (falls back to main when nested, None when outside).
        let outside_wt = tmp.path().join("wts").join("ephemeral");
        add_worktree(&ctx, &outside_wt, "ephemeral");
        fs::remove_dir_all(&outside_wt).unwrap();
        assert!(containing_light(&ctx, &outside_wt).unwrap().is_none());
    }

    #[test]
    fn find_branch_checked_out_checks_main_and_linked_worktrees() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &dest, "feat/topic");

        assert_eq!(
            find_branch_checked_out(&ctx, "main").unwrap(),
            Some(ctx.main_root.clone())
        );
        assert_eq!(
            find_branch_checked_out(&ctx, "feat/topic").unwrap(),
            Some(crate::platform::canonicalize(&dest).unwrap())
        );
        assert_eq!(find_branch_checked_out(&ctx, "unattached").unwrap(), None);
    }

    #[test]
    fn find_light_symlink_registry_beats_branch_and_requires_commondir() {
        let (tmp, ctx) = fixture();
        // Create worktree "alpha" on branch "sym-target".
        add_worktree(&ctx, &tmp.path().join("wts").join("alpha"), "sym-target");
        // Create another real worktree "real-wt" on branch "other".
        add_worktree(&ctx, &tmp.path().join("wts").join("real-wt"), "other");

        // Symlink `<git_dir>/worktrees/sym-target` -> `real-wt`.
        let wt_reg = ctx.git_dir.join("worktrees");
        #[cfg(unix)]
        std::os::unix::fs::symlink(wt_reg.join("real-wt"), wt_reg.join("sym-target")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(wt_reg.join("real-wt"), wt_reg.join("sym-target"))
            .unwrap();

        // Exact registry name ("sym-target") must win over branch "sym-target" on "alpha".
        let found = find_light(&ctx, "sym-target").unwrap();
        assert_eq!(found.name, "sym-target");
        assert_eq!(found.branch.as_deref(), Some("other"));

        // Invalid registry entry missing `commondir` must be ignored by `find_light`.
        let bogus = wt_reg.join("bogus-no-common");
        fs::create_dir(&bogus).unwrap();
        fs::write(bogus.join("HEAD"), "ref: refs/heads/bogus-branch\n").unwrap();
        fs::write(bogus.join("gitdir"), "/nonexistent/.git\n").unwrap();
        assert!(matches!(
            find_light(&ctx, "bogus-no-common").unwrap_err(),
            Error::WorktreeNotFound(_)
        ));
        assert!(matches!(
            find_light(&ctx, "bogus-branch").unwrap_err(),
            Error::WorktreeNotFound(_)
        ));
    }

    #[test]
    fn fast_list_matches_git2_across_packed_refs_commit_graph_and_status() {
        let (tmp, ctx) = fixture();

        // Set up a bare remote so we have real remote tracking + origin/main.
        let bare = tmp.path().join("origin.git");
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare"]);
        git(
            &ctx.main_root,
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        git(&ctx.main_root, &["push", "-u", "origin", "main"]);

        // 1. Merged branch tracking origin/main.
        let w_merged = tmp.path().join("wts").join("merged");
        add_worktree(&ctx, &w_merged, "merged-br");
        commit_and_merge(&ctx.main_root, &w_merged, "merged.txt");
        git(
            &w_merged,
            &["branch", "--set-upstream-to=origin/main", "merged-br"],
        );

        // 2. Diverged branch tracking local main (ahead 2, behind 1, not merged).
        let w_div = tmp.path().join("wts").join("diverged");
        add_worktree(&ctx, &w_div, "div-br");
        git(&w_div, &["branch", "--set-upstream-to=main", "div-br"]);
        commit_file(&w_div, "d1.txt");
        commit_file(&w_div, "d2.txt");

        // 3. Gone upstream branch.
        git(&ctx.main_root, &["branch", "ephemeral-up"]);
        let w_gone = tmp.path().join("wts").join("gone-up");
        add_worktree(&ctx, &w_gone, "gone-up");
        git(
            &w_gone,
            &["branch", "--set-upstream-to=ephemeral-up", "gone-up"],
        );
        git(&ctx.main_root, &["branch", "-D", "ephemeral-up"]);

        // 4. Detached HEAD + locked with reason.
        let w_det = tmp.path().join("wts").join("det-locked");
        git(
            &ctx.main_root,
            &["worktree", "add", "--detach", w_det.to_str().unwrap()],
        );
        git(
            &ctx.main_root,
            &[
                "worktree",
                "lock",
                w_det.to_str().unwrap(),
                "--reason",
                "busy",
            ],
        );

        // 5. Missing directory.
        let w_missing = tmp.path().join("wts").join("missing");
        add_worktree(&ctx, &w_missing, "missing-br");
        fs::remove_dir_all(&w_missing).unwrap();

        // Advance main by 1 commit and dirty div-br.
        commit_file(&ctx.main_root, "m2.txt");
        fs::write(w_div.join("dirty.txt"), "x").unwrap();

        // Test both BEFORE and AFTER pack-refs + commit-graph write!
        for pack_and_graph in [false, true] {
            if pack_and_graph {
                git(&ctx.main_root, &["pack-refs", "--all"]);
                git(&ctx.main_root, &["commit-graph", "write", "--reachable"]);
            }

            // Verify listing_base parity.
            let lb = listing_base(&ctx, None).unwrap();
            let repo = ctx.open_main().unwrap();
            assert_eq!(lb, effective_default_base(&repo, None));

            for opts in [
                ListOptions {
                    with_status: false,
                    base: None,
                },
                ListOptions {
                    with_status: true,
                    base: None,
                },
                ListOptions {
                    with_status: true,
                    base: Some("origin/main".to_string()),
                },
            ] {
                let mut fast = list(&ctx, &opts).unwrap();
                let mut slow = list_via_git2(&ctx, &opts).unwrap();
                fast.sort_by(|a, b| a.name.cmp(&b.name));
                slow.sort_by(|a, b| a.name.cmp(&b.name));
                assert_eq!(fast.len(), slow.len());
                for (f, s) in fast.iter().zip(slow.iter()) {
                    assert_eq!(f.name, s.name);
                    assert_eq!(f.path, s.path);
                    assert_eq!(f.branch, s.branch);
                    assert_eq!(f.head, s.head);
                    assert_eq!(f.is_main, s.is_main);
                    assert_eq!(f.is_missing, s.is_missing);
                    assert_eq!(f.is_locked, s.is_locked);
                    assert_eq!(f.lock_reason, s.lock_reason);
                    assert_eq!(f.head_time, s.head_time);
                    assert_eq!(f.is_prunable, s.is_prunable);
                    match (&f.status, &s.status) {
                        (Some(fs), Some(ss)) => {
                            assert_eq!(fs.dirty, ss.dirty, "dirty mismatch for {}", f.name);
                            assert_eq!(
                                fs.dirty_count, ss.dirty_count,
                                "dirty_count mismatch for {}",
                                f.name
                            );
                            assert_eq!(fs.ahead, ss.ahead, "ahead mismatch for {}", f.name);
                            assert_eq!(fs.behind, ss.behind, "behind mismatch for {}", f.name);
                            assert_eq!(
                                fs.upstream_gone, ss.upstream_gone,
                                "upstream_gone mismatch for {}",
                                f.name
                            );
                            assert_eq!(fs.merged, ss.merged, "merged mismatch for {}", f.name);
                            assert_eq!(fs.new, ss.new, "new mismatch for {}", f.name);
                            assert_eq!(
                                fs.unique_commits, ss.unique_commits,
                                "unique_commits mismatch for {}",
                                f.name
                            );
                        }
                        (None, None) => {}
                        other => panic!("status presence mismatch for {}: {other:?}", f.name),
                    }
                }
            }
        }
    }

    #[test]
    fn stat_validated_caches_observe_every_mutation_immediately() {
        let (tmp, ctx) = fixture();
        let wt = tmp.path().join("wts").join("feat");
        add_worktree(&ctx, &wt, "feat");
        let opts = status_opts();

        // Warm all caches (config, packed-refs, loose refs, admin, index, oid, gitignore).
        let infos = list(&ctx, &opts).unwrap();
        let initial_head = entry(&infos, "feat").head.clone().unwrap();
        assert!(!entry(&infos, "feat").is_locked);
        assert!(!entry(&infos, "feat").status.as_ref().unwrap().dirty);
        assert_eq!(entry(&infos, "feat").status.as_ref().unwrap().ahead, None);

        // 1. Worktree file edit immediately observed.
        fs::write(wt.join("untracked.log"), "x").unwrap();
        let infos = list(&ctx, &opts).unwrap();
        assert!(entry(&infos, "feat").status.as_ref().unwrap().dirty);
        assert_eq!(
            entry(&infos, "feat").status.as_ref().unwrap().dirty_count,
            1
        );

        // 2. `.gitignore` addition & modification immediately invalidates ignore cache.
        fs::write(wt.join(".gitignore"), "*.log\n").unwrap();
        git(&wt, &["add", ".gitignore"]);
        git(&wt, &["commit", "-m", "ignore logs"]);
        let infos = list(&ctx, &opts).unwrap();
        assert!(!entry(&infos, "feat").status.as_ref().unwrap().dirty);
        let head_after_commit = entry(&infos, "feat").head.clone().unwrap();
        assert_ne!(head_after_commit, initial_head);

        // Un-ignore via `.gitignore` edit: dirty immediately becomes true.
        fs::write(wt.join(".gitignore"), "!untracked.log\n").unwrap();
        let infos = list(&ctx, &opts).unwrap();
        assert!(entry(&infos, "feat").status.as_ref().unwrap().dirty);
        assert_eq!(
            entry(&infos, "feat").status.as_ref().unwrap().dirty_count,
            2
        );
        git(&wt, &["checkout", "--", ".gitignore"]);
        fs::remove_file(wt.join("untracked.log")).unwrap();

        // 3. `.git/config` mutation (setting upstream) immediately reflects ahead/behind.
        git(&wt, &["branch", "--set-upstream-to=main", "feat"]);
        let infos = list(&ctx, &opts).unwrap();
        assert_eq!(
            entry(&infos, "feat").status.as_ref().unwrap().ahead,
            Some(1)
        );
        assert_eq!(
            entry(&infos, "feat").status.as_ref().unwrap().behind,
            Some(0)
        );

        // 4. `packed-refs` mutation immediately updates resolved HEAD.
        git(&ctx.main_root, &["pack-refs", "--all"]);
        let infos = list(&ctx, &opts).unwrap();
        assert_eq!(
            entry(&infos, "feat").head.as_deref(),
            Some(head_after_commit.as_str())
        );
        commit_file(&wt, "packed-update.txt");
        git(&ctx.main_root, &["pack-refs", "--all"]);
        let infos = list(&ctx, &opts).unwrap();
        let head_after_pack = entry(&infos, "feat").head.clone().unwrap();
        assert_ne!(head_after_pack, head_after_commit);
        assert_eq!(
            entry(&infos, "feat").status.as_ref().unwrap().ahead,
            Some(2)
        );

        // 5. Worktree lock & unlock immediately invalidates admin cache.
        git(
            &ctx.main_root,
            &["worktree", "lock", wt.to_str().unwrap(), "--reason", "pin"],
        );
        let infos = list(&ctx, &opts).unwrap();
        assert!(entry(&infos, "feat").is_locked);
        assert_eq!(entry(&infos, "feat").lock_reason.as_deref(), Some("pin"));
        git(
            &ctx.main_root,
            &["worktree", "unlock", wt.to_str().unwrap()],
        );
        let infos = list(&ctx, &opts).unwrap();
        assert!(!entry(&infos, "feat").is_locked);
        assert_eq!(entry(&infos, "feat").lock_reason, None);

        // 6. `.git/index` mutation (staging a file) immediately reflects dirty count.
        fs::write(wt.join("staged.txt"), "hi\n").unwrap();
        git(&wt, &["add", "staged.txt"]);
        let infos = list(&ctx, &opts).unwrap();
        assert!(entry(&infos, "feat").status.as_ref().unwrap().dirty);
        assert_eq!(
            entry(&infos, "feat").status.as_ref().unwrap().dirty_count,
            1
        );
    }

    /// Every listing path, including the libgit2 one, must report a worktree
    /// registered from another system as locked instead of missing.
    #[test]
    fn entries_from_another_system_are_locked_not_missing() {
        let foreign = if cfg!(windows) {
            "/home/me/wt-foreign"
        } else {
            "C:/Users/me/wt-foreign"
        };
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wt-foreign");
        add_worktree(&ctx, &dest, "wt-foreign");
        fs::remove_dir_all(&dest).unwrap();
        let entry = ctx.git_dir.join("worktrees").join("wt-foreign");
        fs::write(entry.join("gitdir"), format!("{foreign}/.git\n")).unwrap();

        let opts = ListOptions::default();
        for items in [
            list(&ctx, &opts).unwrap(),
            list_via_git2(&ctx, &opts).unwrap(),
        ] {
            let info = items.iter().find(|i| i.name == "wt-foreign").unwrap();
            assert_eq!(info.path.as_os_str(), foreign);
            assert!(!info.is_missing && !info.is_prunable && info.is_locked);
            assert_eq!(
                info.lock_reason.as_deref(),
                Some(crate::platform::FOREIGN_LOCK_REASON)
            );
        }
        let light = find_light(&ctx, "wt-foreign").unwrap();
        assert_eq!(light.path.as_os_str(), foreign);
        assert!(!light.is_missing);
    }

    #[cfg(unix)]
    #[test]
    fn windows_backslash_drive_root_and_unc_entries_are_locked_not_missing() {
        let (tmp, ctx) = fixture();
        let cases = [
            ("wt-bs", r"C:\Users\me\wt-bs\.git", r"C:\Users\me\wt-bs"),
            ("wt-root", "C:/.git", "C:/"),
            (
                "wt-unc",
                "//wsl.localhost/Ubuntu/home/me/wt-unc/.git",
                "//wsl.localhost/Ubuntu/home/me/wt-unc",
            ),
            (
                "wt-bsunc",
                r"\\wsl.localhost\Ubuntu\home\me\wt-bsunc\.git",
                r"\\wsl.localhost\Ubuntu\home\me\wt-bsunc",
            ),
        ];
        for (name, gitdir, _) in cases {
            let dest = tmp.path().join(name);
            add_worktree(&ctx, &dest, name);
            fs::remove_dir_all(&dest).unwrap();
            let entry = ctx.git_dir.join("worktrees").join(name);
            fs::write(entry.join("gitdir"), format!("{gitdir}\n")).unwrap();
        }

        let opts = ListOptions {
            with_status: true,
            base: None,
        };
        for items in [
            list(&ctx, &opts).unwrap(),
            list_via_git2(&ctx, &opts).unwrap(),
        ] {
            for (name, _, expected_path) in cases {
                let info = items.iter().find(|i| i.name == name).unwrap();
                assert_eq!(info.path.as_os_str(), expected_path, "{name}");
                assert!(!info.is_missing && !info.is_prunable && info.is_locked);
                assert!(info.status.is_none());
                assert_eq!(
                    info.lock_reason.as_deref(),
                    Some(crate::platform::FOREIGN_LOCK_REASON)
                );
            }
        }
        for (name, _, expected_path) in cases {
            let light = find_light(&ctx, name).unwrap();
            assert_eq!(light.path.as_os_str(), expected_path, "{name}");
            assert!(!light.is_missing);
        }
    }

    #[cfg(windows)]
    #[test]
    fn foreign_path_matching_drive_relative_repo_never_reads_local_status_or_details() {
        let (tmp, ctx) = fixture();
        let other = tmp.path().join("other-repo");
        init_repo(&other);
        let other_canon = crate::platform::canonicalize(&other).unwrap();
        let other_s = other_canon.to_string_lossy();
        let foreign_other = other_s.get(2..).unwrap().replace('\\', "/");
        assert!(crate::platform::is_foreign_path(Path::new(&foreign_other)));

        let dest = tmp.path().join("wt-linux");
        add_worktree(&ctx, &dest, "wt-linux");
        fs::remove_dir_all(&dest).unwrap();
        let entry = ctx.git_dir.join("worktrees").join("wt-linux");
        fs::write(entry.join("gitdir"), format!("{foreign_other}/.git\n")).unwrap();

        let opts = ListOptions {
            with_status: true,
            base: None,
        };
        for items in [
            list(&ctx, &opts).unwrap(),
            list_via_git2(&ctx, &opts).unwrap(),
        ] {
            let info = items.iter().find(|i| i.name == "wt-linux").unwrap();
            assert_eq!(info.path.as_os_str(), foreign_other.as_str());
            assert!(info.status.is_none(), "must not probe C:{foreign_other}");
            assert!(info.is_locked && !info.is_missing && !info.is_prunable);
        }

        assert!(details(Path::new(&foreign_other)).is_none());

        let main_s = ctx.main_root.to_string_lossy();
        let foreign_main = main_s.get(2..).unwrap().replace('\\', "/");
        assert!(containing_light(&ctx, Path::new(&foreign_main))
            .unwrap()
            .is_none());

        // A directory with a `.git` file pointing at a foreign path whose
        // drive-less spelling matches `ctx.git_dir` must not match this repo.
        let fake_wt = tmp.path().join("fake-wt");
        fs::create_dir(&fake_wt).unwrap();
        let git_s = ctx.git_dir.to_string_lossy();
        let foreign_git_dir = git_s.get(2..).unwrap().replace('\\', "/");
        fs::write(fake_wt.join(".git"), format!("gitdir: {foreign_git_dir}\n")).unwrap();
        assert!(containing_light(&ctx, &fake_wt).unwrap().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn relative_gitdir_escaping_root_is_treated_as_foreign() {
        let (tmp, ctx) = fixture();
        let dest = tmp.path().join("wt-rel");
        add_worktree(&ctx, &dest, "wt-rel");
        fs::remove_dir_all(&dest).unwrap();
        let entry = ctx.git_dir.join("worktrees").join("wt-rel");
        // WSL with `worktree.useRelativePaths = true` writes more `..` than
        // the Windows drive path has components (e.g. from `/mnt/c/...` to `/home/...`).
        let ups = "../".repeat(entry.components().count() + 2);
        fs::write(entry.join("gitdir"), format!("{ups}home/me/wt-rel/.git\n")).unwrap();

        let opts = ListOptions::default();
        for items in [
            list(&ctx, &opts).unwrap(),
            list_via_git2(&ctx, &opts).unwrap(),
        ] {
            let info = items.iter().find(|i| i.name == "wt-rel").unwrap();
            assert_eq!(info.path.as_os_str(), "/home/me/wt-rel");
            assert!(!info.is_missing && !info.is_prunable && info.is_locked);
            assert_eq!(
                info.lock_reason.as_deref(),
                Some(crate::platform::FOREIGN_LOCK_REASON)
            );
        }
        let light = find_light(&ctx, "wt-rel").unwrap();
        assert_eq!(light.path.as_os_str(), "/home/me/wt-rel");
        assert!(!light.is_missing);
    }
}
