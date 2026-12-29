//! `wtm prune` — sweep stale worktrees (missing/prunable, and optionally
//! merged or upstream-gone branches).
//!
//! Candidate selection (`candidates` / `selection_candidates`) and
//! execution (`execute`) are shared with the TUI and GUI, which show the same
//! would-prune list in a confirm modal before acting.

use serde::Serialize;

use super::remove::DeletedBranch;
use crate::cli::{GlobalArgs, PruneArgs};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::gitfast::remove::{self as fast_remove, RemoveTarget};
use crate::landing::Guard;
use crate::model::WorktreeInfo;
use crate::repo::RepoContext;
use crate::worktree::{self, ListOptions};
use rayon::prelude::*;

/// One worktree selected for pruning, with why and what to do about its
/// branch.
#[derive(Debug, Clone)]
pub struct PruneCandidate {
    pub info: WorktreeInfo,
    pub reasons: Vec<&'static str>,
    /// Merged/gone candidates get their branch deleted (that is the point of
    /// pruning); missing-dir-only entries never (we only clean the registry).
    pub delete_branch: bool,
}

impl PruneCandidate {
    /// Why pruning would leave this one alone without `force`, as far as the
    /// listing knows. [`execute`] checks again before it deletes anything.
    pub fn kept_because(&self) -> Option<String> {
        if self.info.is_missing {
            return None;
        }
        let Some(status) = &self.info.status else {
            return Some("its status is unavailable".to_string());
        };
        if status.dirty {
            return Some("uncommitted changes".to_string());
        }
        let loses_commits = self.delete_branch || self.info.branch.is_none();
        match status.unique_commits {
            Some(commits) if commits > 0 && loses_commits => Some(only_here(commits)),
            None if loses_commits && !status.merged && !status.new => {
                Some("its commits could not be checked".to_string())
            }
            _ => None,
        }
    }
}

fn only_here(commits: usize) -> String {
    match commits {
        1 => "1 commit exists nowhere else".to_string(),
        n => format!("{n} commits exist nowhere else"),
    }
}

/// A worktree that prune left alone to protect work, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kept {
    pub name: String,
    pub reason: String,
}

/// What [`execute`] did.
#[derive(Debug, Default)]
pub struct PruneReport {
    /// How many worktrees were actually removed.
    pub removed: usize,
    /// Display names skipped because they were dirty and `force` was off.
    pub skipped: Vec<String>,
    /// Left alone because removing them would lose commits (`force` was off).
    pub kept: Vec<Kept>,
    /// Every branch that was deleted, with the commit to restore it from.
    pub deleted_branches: Vec<DeletedBranch>,
    /// One message per worktree that failed to prune, naming the worktree.
    pub failures: Vec<String>,
}

/// Prune stale worktrees and finish with `git worktree prune`.
pub fn run(args: &PruneArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare_checked(global, Config::require_protected_branches)?;

    // Status (merged/gone) is only needed when a status-derived selection
    // filter is requested. `execute()` always re-checks dirty state right
    // before removing each candidate, so `--force` does not require computing
    // full status across every worktree upfront.
    let with_status = args.merged || args.gone;
    let base = if with_status || global.verbose {
        let base = worktree::listing_base(&ctx, config.default_base.as_deref())?;
        if global.verbose {
            eprintln!("merged base: {}", base.as_deref().unwrap_or("HEAD"));
        }
        base
    } else {
        None
    };
    let items = worktree::list(&ctx, &ListOptions { with_status, base })?;

    let candidates = candidates(
        &items,
        &config.prune.protected_branches,
        args.merged,
        args.gone,
        args.detached,
        global.verbose,
    );
    let (candidates, cwd_skipped) = exclude_cwd(candidates);
    if !args.json {
        for c in &cwd_skipped {
            eprintln!(
                "warning: skipping '{}': it contains the current directory (cd elsewhere first)",
                c.info.display_name()
            );
        }
    }

    let mut kept: Vec<Kept> = Vec::new();
    if args.merged {
        kept.extend(
            items
                .iter()
                .filter(|info| info.status.as_ref().is_some_and(|s| s.new))
                .filter(|info| !candidates.iter().any(|c| c.info.path == info.path))
                .map(|info| Kept {
                    name: info.display_name().to_string(),
                    reason: "new, it has no commits of its own yet".to_string(),
                }),
        );
    }
    let losses = losses(&ctx, &candidates);
    let mut plan = Vec::with_capacity(candidates.len());
    let mut notes = Vec::with_capacity(candidates.len());
    for (candidate, loss) in candidates.into_iter().zip(losses) {
        let note = match (loss.reason, args.force) {
            (Some(reason), false) => {
                kept.push(Kept {
                    name: candidate.info.display_name().to_string(),
                    reason,
                });
                continue;
            }
            (Some(reason), true) => format!(" (will be lost: {reason})"),
            (None, _) => String::new(),
        };
        plan.push(candidate);
        notes.push(note);
    }

    if args.json {
        return run_json(&ctx, args, &plan, kept);
    }

    if !global.quiet {
        for Kept { name, reason } in &kept {
            eprintln!("keeping '{name}': {reason}");
        }
    }

    if plan.is_empty() {
        if !global.quiet {
            eprintln!("nothing to prune");
        }
        // Still tidy the worktree registry.
        if !args.dry_run {
            tidy_registry(&ctx)?;
        }
        return Ok(());
    }

    let describe = |c: &PruneCandidate, note: &str| {
        format!(
            "  {} ({}) [{}]{}{note}",
            c.info.display_name(),
            c.info.path.display(),
            c.reasons.join(", "),
            if c.delete_branch {
                " + delete branch"
            } else {
                ""
            }
        )
    };
    if args.dry_run {
        println!("Would prune {} worktree(s):", plan.len());
        for (candidate, note) in plan.iter().zip(&notes) {
            println!("{}", describe(candidate, note));
        }
        println!("Would run `git worktree prune`.");
        return Ok(());
    }

    let plan = if !args.yes && super::can_ask() {
        eprintln!("About to remove {} worktree(s):", plan.len());
        for (candidate, note) in plan.iter().zip(&notes) {
            eprintln!("{}", describe(candidate, note));
        }
        super::confirm("Remove them?")?;
        still_allowed(&crate::config::load(&ctx), plan)?
    } else {
        plan
    };

    let report = execute(&ctx, &plan, args.force, true, &|_| {});
    if !global.quiet {
        eprintln!("pruned {} worktree(s)", report.removed);
    }
    if !report.failures.is_empty() {
        return Err(Error::Other(format!(
            "prune completed with {} failure(s): {}",
            report.failures.len(),
            report.failures.join("; ")
        )));
    }
    Ok(())
}

fn run_json(
    ctx: &RepoContext,
    args: &PruneArgs,
    plan: &[PruneCandidate],
    mut kept: Vec<Kept>,
) -> Result<()> {
    let candidate_names: Vec<&str> = plan.iter().map(|c| c.info.display_name()).collect();
    let mut report = if args.dry_run {
        PruneReport::default()
    } else if plan.is_empty() {
        tidy_registry(ctx)?;
        PruneReport::default()
    } else {
        execute(ctx, plan, args.force, false, &|_| {})
    };
    kept.append(&mut report.kept);

    let ok = report.failures.is_empty();
    crate::output::print_json(&serde_json::json!({
        "ok": ok,
        "action": "prune",
        "removed": report.removed,
        "skipped": report.skipped,
        "failures": report.failures,
        "candidates": candidate_names,
        "kept": kept,
        "deleted_branches": report.deleted_branches,
    }));
    if !ok {
        return Err(Error::Other(format!(
            "prune completed with {} failure(s): {}",
            report.failures.len(),
            report.failures.join("; ")
        )));
    }
    Ok(())
}

/// What removing a candidate would lose, read from the repository right now.
#[derive(Debug, Clone, Default)]
struct Loss {
    /// `Some` when commits would be lost, or when that could not be checked.
    reason: Option<String>,
    /// The commit the candidate's branch is on, when it is to be deleted.
    branch_tip: Option<git2::Oid>,
}

fn losses(ctx: &RepoContext, candidates: &[PruneCandidate]) -> Vec<Loss> {
    let mut guard: Option<Guard> = None;
    candidates
        .iter()
        .map(|c| {
            // The listing can be old: the worktree may have left its branch.
            let detached = c.info.branch.is_none()
                || crate::landing::detached_head(&ctx.git_dir, &c.info.name).is_some();
            let branch = c.info.branch.as_deref();
            let branch = branch.filter(|_| c.delete_branch && !detached);
            if branch.is_none() && !detached {
                return Loss::default(); // The branch stays, and so do its commits.
            }
            let mut check = || -> Result<Loss> {
                let guard = match &mut guard {
                    Some(guard) => guard,
                    None => guard.insert(Guard::open(ctx)?),
                };
                let tip = match branch {
                    Some(branch) => guard.branch_tip(branch)?,
                    None => guard.detached_tip(&c.info.name)?,
                };
                let commits = guard.commits_lost(tip, branch)?;
                Ok(Loss {
                    reason: (commits > 0)
                        .then(|| format!("{} ({})", only_here(commits), guard.describe(tip))),
                    branch_tip: branch.map(|_| tip),
                })
            };
            check().unwrap_or_else(|error| Loss {
                reason: Some(format!("could not check its commits: {error}")),
                branch_tip: None,
            })
        })
        .collect()
}

/// `git worktree prune`, except that it keeps the entry of a detached worktree
/// whose folder is gone while that entry is all that still points at some
/// commits.
fn tidy_registry(ctx: &RepoContext) -> Result<()> {
    let stale: Vec<PruneCandidate> = worktree::list(ctx, &ListOptions::default())?
        .into_iter()
        .filter(|info| info.branch.is_none() && (info.is_missing || info.is_prunable))
        .map(|info| PruneCandidate {
            info,
            reasons: Vec::new(),
            delete_branch: false,
        })
        .collect();
    let keep = stale
        .iter()
        .zip(losses(ctx, &stale))
        .filter(|(_, loss)| loss.reason.is_some())
        .map(|(c, _)| c.info.name.clone())
        .collect();
    fast_remove::worktree_prune_native(&ctx.git_dir, &ctx.main_root, &keep)
}

/// Select prune candidates from a listing: never the main worktree, never a
/// protected branch; reasons are missing/prunable always, plus merged/gone
/// when the corresponding flag is set. `verbose` prints a stderr note for
/// each protected skip (CLI only; the TUI and GUI pass false to stay pure).
pub fn candidates(
    items: &[WorktreeInfo],
    protected: &[String],
    merged: bool,
    gone: bool,
    detached: bool,
    verbose: bool,
) -> Vec<PruneCandidate> {
    let mut selected: Vec<PruneCandidate> = Vec::new();

    for info in items {
        if info.is_main {
            continue;
        }
        if let Some(branch) = &info.branch {
            if protected.iter().any(|p| p == branch) {
                if verbose {
                    eprintln!("skipping '{branch}': protected branch");
                }
                continue;
            }
        }

        let mut reasons: Vec<&'static str> = Vec::new();
        if info.is_missing {
            reasons.push("missing");
        }
        if info.is_prunable {
            reasons.push("prunable");
        }
        let status = info.status.as_ref();
        let is_merged = merged && status.is_some_and(|s| s.merged);
        if is_merged {
            reasons.push("merged");
        }
        let is_gone = gone && status.is_some_and(|s| s.upstream_gone && !s.new);
        if is_gone {
            reasons.push("gone");
        }
        if detached && info.branch.is_none() && !info.is_locked {
            reasons.push("detached");
        }
        if reasons.is_empty() {
            continue;
        }

        let delete_branch = (is_merged || is_gone) && info.branch.is_some() && !info.is_missing;
        selected.push(PruneCandidate {
            info: info.clone(),
            reasons,
            delete_branch,
        });
    }

    selected
}

/// Candidates from an explicit user selection (TUI/GUI multi-select): protected
/// branches and the main worktree are still skipped, and branches are never
/// deleted — the user asked to remove worktrees, not branches.
pub fn selection_candidates(items: Vec<WorktreeInfo>, protected: &[String]) -> Vec<PruneCandidate> {
    items
        .into_iter()
        .filter(|info| !info.is_main)
        .filter(|info| {
            !info
                .branch
                .as_deref()
                .is_some_and(|b| protected.iter().any(|p| p == b))
        })
        .map(|info| {
            let mut reasons = vec!["selected"];
            if info.is_missing {
                reasons.push("missing");
            }
            PruneCandidate {
                info,
                reasons,
                delete_branch: false,
            }
        })
        .collect()
}

/// Split `candidates` into (kept, skipped), pulling out any candidate whose
/// path contains the current working directory. Selection (dry-run,
/// confirm overlays) must apply this before showing counts or a list, so a
/// worktree the caller is standing in never appears as a would-prune item
/// only to be silently skipped by `execute` later.
pub fn exclude_cwd(candidates: Vec<PruneCandidate>) -> (Vec<PruneCandidate>, Vec<PruneCandidate>) {
    candidates
        .into_iter()
        .partition(|c| !super::remove::contains_cwd(&c.info.path))
}

/// The candidates that `config` still lets [`execute`] remove. A confirmation
/// can stay open while the config changes, so read the config again and call
/// this just before deleting.
pub fn still_allowed(
    config: &Config,
    candidates: Vec<PruneCandidate>,
) -> Result<Vec<PruneCandidate>> {
    config.require_protected_branches()?;
    let protected = &config.prune.protected_branches;
    Ok(candidates
        .into_iter()
        .filter(|c| {
            !c.info
                .branch
                .as_ref()
                .is_some_and(|b| protected.contains(b))
        })
        .collect())
}

/// Remove every candidate (skipping dirty ones, and ones whose removal would
/// lose commits, unless `force`, exactly like `remove`), delete branches where
/// flagged, and finish by pruning the
/// worktree registry. `announce` prints the CLI's per-item stdout lines
/// and skip warnings; the TUI, GUI, and `--json` mode pass false and report
/// via the returned [`PruneReport`]. `progress` is called after each candidate
/// is dealt with, with the running count, so a UI can show "n of N".
///
/// Removals run in parallel across rayon's thread pool; any removal that fails
/// is retried once sequentially. Branch deletion runs through a single bare
/// repository handle with per-branch error attribution (falling back to
/// `git branch -D` when hooks or reftable require it).
pub fn execute(
    ctx: &RepoContext,
    candidates: &[PruneCandidate],
    force: bool,
    announce: bool,
    progress: &(dyn Fn(usize) + Sync),
) -> PruneReport {
    let losses = losses(ctx, candidates);
    let mut report = PruneReport::default();
    let mut going: Vec<(&PruneCandidate, Option<git2::Oid>)> = Vec::new();
    for (candidate, loss) in candidates.iter().zip(losses) {
        match loss.reason {
            Some(reason) if !force => {
                let name = candidate.info.display_name().to_string();
                if announce {
                    eprintln!("keeping '{name}': {reason}");
                }
                report.kept.push(Kept { name, reason });
            }
            _ => going.push((candidate, loss.branch_tip)),
        }
    }

    let done = std::sync::atomic::AtomicUsize::new(report.kept.len());
    let mut outcomes: Vec<Outcome> = going
        .par_iter()
        .map(|(candidate, _)| {
            let outcome = remove_one(ctx, candidate, force, announce);
            progress(done.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1);
            outcome
        })
        .collect();

    for ((candidate, _), outcome) in going.iter().zip(outcomes.iter_mut()) {
        if matches!(outcome, Outcome::Failed(_)) {
            *outcome = remove_one(ctx, candidate, force, announce);
        }
    }

    let mut branches: Vec<(&str, git2::Oid)> = Vec::new();
    for ((candidate, tip), outcome) in going.into_iter().zip(outcomes) {
        match outcome {
            Outcome::Removed => {
                report.removed += 1;
                branches.extend(candidate.info.branch.as_deref().zip(tip));
            }
            Outcome::Skipped => report
                .skipped
                .push(candidate.info.display_name().to_string()),
            Outcome::Failed(failure) => {
                if announce {
                    eprintln!("warning: failed to prune {failure}");
                }
                report.failures.push(failure);
            }
        }
    }

    let mut fail = |failure: String| {
        if announce {
            eprintln!("warning: {failure}");
        }
        report.failures.push(failure);
    };
    let (deleted, failed) = super::remove::delete_branches_at(ctx, &branches);
    for (branch, error) in failed {
        fail(format!("delete branch '{branch}': {error}"));
    }
    if let Err(error) = tidy_registry(ctx) {
        fail(format!("final git worktree prune: {error}"));
    }
    if announce {
        for branch in &deleted {
            println!("Deleted branch {branch}");
        }
    }
    report.deleted_branches = deleted;
    report
}

enum Outcome {
    Removed,
    Skipped,
    Failed(String),
}

/// Re-check the filesystem immediately before removal (the listing shown to
/// the user may be stale by the time they confirm; an unavailable scan fails
/// closed rather than counting as clean), then remove natively (with `gitcmd`
/// fallback when needed).
fn remove_one(ctx: &RepoContext, c: &PruneCandidate, force: bool, announce: bool) -> Outcome {
    let dirty_checked =
        !force && !c.info.is_missing && !crate::platform::is_foreign_path(&c.info.path);
    if dirty_checked {
        match super::remove::is_dirty(&c.info.path) {
            Ok(true) => {
                if announce {
                    eprintln!(
                        "warning: skipping '{}': uncommitted changes (use --force to override)",
                        c.info.display_name()
                    );
                }
                return Outcome::Skipped;
            }
            Ok(false) => {}
            Err(error) => {
                return Outcome::Failed(format!(
                    "{}: could not verify clean state: {error}",
                    c.info.display_name()
                ));
            }
        }
    }

    let target = RemoveTarget {
        registry_name: &c.info.name,
        display_name: c.info.display_name(),
        path: &c.info.path,
        is_missing: c.info.is_missing,
    };
    if let Err(error) =
        fast_remove::remove_worktree_native_checked(ctx, &target, force, dirty_checked)
    {
        return Outcome::Failed(format!("{}: {error}", c.info.display_name()));
    }
    if announce {
        println!(
            "Removed worktree '{}' ({}) [{}]",
            c.info.display_name(),
            c.info.path.display(),
            c.reasons.join(", ")
        );
    }
    Outcome::Removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WorktreeStatus;
    use crate::testgit::{git, init_repo};

    fn candidate(path: std::path::PathBuf, name: &str) -> PruneCandidate {
        PruneCandidate {
            info: WorktreeInfo {
                name: name.to_string(),
                path,
                branch: Some(name.to_string()),
                head: None,
                is_main: false,
                is_missing: false,
                is_locked: false,
                lock_reason: None,
                head_time: None,
                is_prunable: true,
                // Deliberately stale "clean" status: execute must re-check.
                status: Some(WorktreeStatus {
                    dirty: false,
                    dirty_count: 0,
                    ahead: None,
                    behind: None,
                    upstream_gone: false,
                    merged: false,
                    new: false,
                    unique_commits: None,
                }),
            },
            reasons: vec!["prunable"],
            delete_branch: false,
        }
    }

    #[test]
    fn still_allowed_follows_a_config_that_changed_after_the_selection() {
        let picked = || {
            vec![
                candidate("/x/feat".into(), "feat"),
                candidate("/x/release".into(), "release"),
            ]
        };
        let mut config = Config::default();
        assert_eq!(still_allowed(&config, picked()).unwrap().len(), 2);

        config.prune.protected_branches = vec!["release".to_string()];
        let kept = still_allowed(&config, picked()).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].info.name, "feat");

        let unknown = crate::config::load_with_repo_files(
            std::path::Path::new("/x"),
            Some("[prune]\nprotected_branch = [\"release\"]\n"),
            None,
        );
        assert!(still_allowed(&unknown, picked()).is_err());
    }

    #[test]
    fn exclude_cwd_skips_the_candidate_at_current_dir_and_keeps_others() {
        let _cwd = crate::commands::remove::CWD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cwd = std::env::current_dir().unwrap();
        let elsewhere = std::env::temp_dir().join("wtm-exclude-cwd-test-does-not-exist");
        let cands = vec![
            candidate(cwd.clone(), "here"),
            candidate(elsewhere.clone(), "elsewhere"),
        ];

        let (kept, skipped) = exclude_cwd(cands);

        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].info.path, elsewhere);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].info.path, cwd);
    }

    #[test]
    fn execute_rechecks_dirty_state_and_fails_closed_when_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        init_repo(&main);
        let dirty = temp.path().join("dirty");
        init_repo(&dirty);
        std::fs::write(dirty.join("untracked"), "changed\n").unwrap();
        let unavailable = temp.path().join("not-a-repository");
        std::fs::create_dir(&unavailable).unwrap();

        let ctx = RepoContext {
            main_root: main.clone(),
            git_dir: main.join(".git"),
            repo_name: "main".to_string(),
        };
        let report = execute(
            &ctx,
            &[
                candidate(dirty.clone(), "dirty"),
                candidate(unavailable.clone(), "unavailable"),
            ],
            false,
            false,
            &|_| {},
        );

        assert_eq!(report.removed, 0);
        assert_eq!(report.skipped, ["dirty"]);
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].contains("could not verify clean state"));
        assert!(dirty.is_dir());
        assert!(unavailable.is_dir());
    }

    /// `execute` removes candidates on its bounded rayon pool, reports "n of
    /// N" progress in completion order (not input order), and deletes every
    /// flagged branch in one `git branch -D` call.
    #[test]
    fn execute_removes_in_parallel_reports_progress_and_deletes_branches() {
        const N: usize = 12;
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        init_repo(&main);
        let ctx = RepoContext {
            main_root: main.clone(),
            git_dir: main.join(".git"),
            repo_name: "main".to_string(),
        };

        let mut paths = Vec::with_capacity(N);
        for i in 0..N {
            crate::testgit::commit_file(&main, &format!("{i}.txt"));
            let path = temp.path().join(format!("wt{i}"));
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-b",
                    &format!("feat/{i}"),
                    path.to_str().unwrap(),
                    "main",
                ],
            );
            crate::testgit::commit_and_merge(&main, &path, &format!("feat{i}.txt"));
            paths.push(path);
        }

        let items = worktree::list(
            &ctx,
            &ListOptions {
                with_status: true,
                base: None,
            },
        )
        .unwrap();
        let cands = candidates(&items, &[], true, false, false, false);
        assert_eq!(cands.len(), N);

        let progress_log: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
        let progress = |n: usize| progress_log.lock().unwrap().push(n);
        let report = execute(&ctx, &cands, false, false, &progress);

        assert_eq!(report.removed, N);
        assert!(report.failures.is_empty(), "{:?}", report.failures);

        let mut seen = progress_log.into_inner().unwrap();
        assert_eq!(seen.len(), N);
        assert_eq!(
            *seen.last().unwrap(),
            N,
            "the final progress call must report N"
        );
        seen.sort_unstable();
        assert_eq!(seen, (1..=N).collect::<Vec<_>>());

        for path in &paths {
            assert!(
                !path.is_dir(),
                "{} should have been removed",
                path.display()
            );
        }
        assert!(
            git(&main, &["branch", "--list", "feat/*"]).is_empty(),
            "every feat/* branch must be deleted"
        );
        assert_eq!(
            git(&main, &["worktree", "list"]).lines().count(),
            1,
            "only main should remain"
        );
    }

    /// The listing can be minutes old when someone confirms in the TUI or the
    /// app. By then the worktree may have left its branch and committed.
    #[test]
    fn a_worktree_that_left_its_branch_after_the_listing_keeps_its_commits() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        init_repo(&main);
        let ctx = RepoContext {
            main_root: main.clone(),
            git_dir: main.join(".git"),
            repo_name: "main".to_string(),
        };
        let path = temp.path().join("done");
        git(
            &main,
            &["worktree", "add", "-b", "done", path.to_str().unwrap()],
        );
        crate::testgit::commit_and_merge(&main, &path, "done.txt");
        let options = ListOptions {
            with_status: true,
            base: None,
        };
        let items = worktree::list(&ctx, &options).unwrap();
        let cands = candidates(&items, &[], true, false, false, false);
        assert_eq!(cands.len(), 1);

        git(&path, &["checkout", "--detach"]);
        crate::testgit::commit_file(&path, "later.txt");

        let report = execute(&ctx, &cands, false, false, &|_| {});
        assert_eq!(report.removed, 0);
        assert_eq!(report.kept.len(), 1, "{:?}", report.kept);
        let removed = crate::commands::remove::remove_worktree(&ctx, &cands[0].info, false, true);
        assert!(
            matches!(removed, Err(Error::OnlyCopy { .. })),
            "{removed:?}"
        );
        assert!(path.join("later.txt").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn execute_bulk_remove_refuses_foreign_without_force_or_probing_disk() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        init_repo(&main);

        // An unrelated dirty Windows repo whose drive-stripped path collides
        // with a foreign entry.
        let dirty_other = temp.path().join("dirty-other");
        init_repo(&dirty_other);
        std::fs::write(dirty_other.join("dirty.txt"), "x\n").unwrap();
        let dirty_canon = crate::platform::canonicalize(&dirty_other).unwrap();
        let dirty_s = dirty_canon.to_string_lossy();
        let foreign_colliding = dirty_s.get(2..).unwrap().replace('\\', "/");

        let wt1 = temp.path().join("wt-a");
        let wt2 = temp.path().join("wt-b");
        for (name, path) in [("wt-a", &wt1), ("wt-b", &wt2)] {
            git(
                &main,
                &["worktree", "add", "-b", name, path.to_str().unwrap()],
            );
            std::fs::remove_dir_all(path).unwrap();
        }
        let admin_a = main.join(".git").join("worktrees").join("wt-a");
        let admin_b = main.join(".git").join("worktrees").join("wt-b");
        std::fs::write(admin_a.join("gitdir"), "/home/me/wt-a/.git\n").unwrap();
        std::fs::write(
            admin_b.join("gitdir"),
            format!("{foreign_colliding}/.git\n"),
        )
        .unwrap();

        let ctx = RepoContext {
            main_root: main.clone(),
            git_dir: main.join(".git"),
            repo_name: "main".to_string(),
        };
        let items = worktree::list(&ctx, &ListOptions::default()).unwrap();
        let foreign_rows: Vec<_> = items.into_iter().filter(|i| !i.is_main).collect();
        let cands = selection_candidates(foreign_rows, &[]);
        assert_eq!(cands.len(), 2);

        let report = execute(&ctx, &cands, false, false, &|_| {});
        assert_eq!(report.removed, 0);
        assert!(report.skipped.is_empty(), "skipped: {:?}", report.skipped);
        assert_eq!(report.failures.len(), 2, "failures: {:?}", report.failures);
        for f in &report.failures {
            assert!(
                f.contains(crate::platform::FOREIGN_LOCK_REASON),
                "expected foreign refusal, got: {f}"
            );
        }
        assert!(admin_a.join("HEAD").is_file());
        assert!(admin_b.join("HEAD").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn execute_bulk_remove_refuses_windows_foreign_paths() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        init_repo(&main);

        let wt1 = temp.path().join("wt-a");
        let wt2 = temp.path().join("wt-b");
        for (name, path) in [("wt-a", &wt1), ("wt-b", &wt2)] {
            git(
                &main,
                &["worktree", "add", "-b", name, path.to_str().unwrap()],
            );
            std::fs::remove_dir_all(path).unwrap();
        }
        let admin_a = main.join(".git").join("worktrees").join("wt-a");
        let admin_b = main.join(".git").join("worktrees").join("wt-b");
        std::fs::write(admin_a.join("gitdir"), "C:/Users/me/wt-a/.git\n").unwrap();
        std::fs::write(admin_b.join("gitdir"), "C:\\Users\\me\\wt-b\\.git\n").unwrap();

        let ctx = RepoContext {
            main_root: main.clone(),
            git_dir: main.join(".git"),
            repo_name: "main".to_string(),
        };
        let items = worktree::list(&ctx, &ListOptions::default()).unwrap();
        let foreign_rows: Vec<_> = items.into_iter().filter(|i| !i.is_main).collect();
        let cands = selection_candidates(foreign_rows, &[]);
        assert_eq!(cands.len(), 2);

        let report = execute(&ctx, &cands, true, false, &|_| {});
        assert_eq!(report.removed, 0);
        assert!(report.skipped.is_empty(), "skipped: {:?}", report.skipped);
        assert_eq!(report.failures.len(), 2, "failures: {:?}", report.failures);
        for f in &report.failures {
            assert!(
                f.contains(crate::platform::FOREIGN_LOCK_REASON),
                "expected foreign refusal, got: {f}"
            );
        }
        assert!(admin_a.join("HEAD").is_file());
        assert!(admin_b.join("HEAD").is_file());
    }
}
