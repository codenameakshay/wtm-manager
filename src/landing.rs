//! Decides whether a worktree's work is finished, and whether deleting it
//! would lose commits. Every cleanup path (CLI, TUI, app) uses these rules.
//!
//! - **merged**: the work is in the base, by history (the tip is an ancestor
//!   of the base) or by content (see [`History::has_landed`]).
//! - **new**: the tip got here without a commit made on this branch, so there
//!   is no work that could be finished. Read from the branch's reflog.
//! - **unique commits**: commits that no other branch, remote-tracking branch
//!   or tag reaches, and whose changes are not in the base.
//!
//! Whenever the evidence is missing or unclear, the answer is the one that
//! keeps the worktree.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use git2::{Oid, Repository};

use crate::error::Result;
use crate::repo::RepoContext;

/// How far back in the base's history to look for a branch's changes.
const MAX_BASE_STEPS: usize = 2000;
/// Longest branch that is checked commit by commit.
const MAX_OWN_COMMITS: usize = 100;

/// One worktree tip to judge.
pub(crate) struct Tip<'a> {
    pub oid: Oid,
    /// `None` for a detached HEAD.
    pub branch: Option<&'a str>,
    /// The reflog that records how `oid` was reached; see [`reflog_path`].
    pub log: PathBuf,
    /// `oid` is an ancestor of (or equal to) the base.
    pub in_base: bool,
    /// The configured upstream is this branch's own remote branch, not the
    /// base or another branch it was created from.
    pub own_upstream: bool,
    pub upstream_gone: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Verdict {
    pub merged: bool,
    pub new: bool,
    /// Only counted where cleanup needs it: detached worktrees and branches
    /// whose upstream is gone.
    pub unique_commits: Option<usize>,
}

/// The branch's reflog, or the worktree's own HEAD log when detached.
pub(crate) fn reflog_path(git_dir: &Path, worktree: &str, branch: Option<&str>) -> PathBuf {
    match branch {
        Some(branch) => git_dir.join("logs/refs/heads").join(branch),
        None => git_dir.join("worktrees").join(worktree).join("logs/HEAD"),
    }
}

/// The commit a worktree is on when its HEAD is detached, `None` when it is on
/// a branch. Read from the registry, so it is what is true now, whatever a
/// listing said, and it also works when the worktree's folder is gone.
pub(crate) fn detached_head(git_dir: &Path, worktree: &str) -> Option<Oid> {
    let head = fs::read_to_string(git_dir.join("worktrees").join(worktree).join("HEAD")).ok()?;
    Oid::from_str(head.trim()).ok()
}

/// How a tip came to be where it is, according to its reflog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Committed (or rebased, or merged) on this branch.
    Committed,
    /// Created there, reset, or fast-forwarded.
    Arrived { committed_before: bool },
    /// The log is there but its entries have expired: an old branch.
    Expired,
    /// No log, or one that does not know this tip.
    Unknown,
}

/// `moved` tells whether a commit only brought the base in; see
/// [`History::base_merge_parent`].
fn origin(log: &Path, tip: Oid, moved: &dyn Fn(&str) -> bool) -> Origin {
    let Ok(content) = fs::read(log) else {
        return Origin::Unknown;
    };
    let content = String::from_utf8_lossy(&content);
    let mut entries = content.lines().rev().filter_map(|line| {
        let (ids, message) = line.split_once('\t').unwrap_or((line, ""));
        let mut ids = ids.split(' ');
        let (old, new) = (ids.next()?, ids.next()?);
        // Renaming a branch logs an entry that does not move it.
        (old != new).then_some((new, message))
    });
    let Some((new, message)) = entries.next() else {
        return Origin::Expired;
    };
    if new != tip.to_string() {
        return Origin::Unknown;
    }
    let committed = |new: &str, message: &str| is_commit_message(new, message) && !moved(new);
    if committed(new, message) {
        return Origin::Committed;
    }
    Origin::Arrived {
        committed_before: entries.any(|(new, message)| committed(new, message)),
    }
}

/// Whether a reflog message says the entry created a commit on this branch.
fn is_commit_message(new: &str, message: &str) -> bool {
    let (action, detail) = message.split_once(':').unwrap_or((message, ""));
    match action.split(' ').next().unwrap_or("") {
        "commit" => true,
        "cherry-pick" | "revert" | "am" | "merge" | "pull" | "rebase" => {
            // `rebase (finish): refs/heads/x onto <id>`: without commits to
            // replay, the branch ends up exactly on `<id>`.
            if let Some((_, onto)) = detail.rsplit_once(" onto ") {
                if action.ends_with("(finish)") || detail.starts_with(" refs/heads/") {
                    return onto.trim() != new;
                }
            }
            let detail = detail.trim_start().to_ascii_lowercase();
            !["fast-forward", "checkout ", "returning to "]
                .iter()
                .any(|moved| detail.starts_with(moved))
        }
        _ => false,
    }
}

/// Whether the tip is there because of work done on this branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Done,
    None,
    Unclear,
}

/// Files changed between two trees: path to (old id, old mode, new id, new mode).
type Changes = BTreeMap<Vec<u8>, (Oid, i32, Oid, i32)>;

/// Added and removed lines per file, byte for byte. A binary file has one
/// entry naming its two versions.
type Edits = BTreeMap<Vec<u8>, Vec<(char, Vec<u8>)>>;

fn delta_path(delta: &git2::DiffDelta<'_>) -> Vec<u8> {
    let path = delta.new_file().path_bytes();
    path.or(delta.old_file().path_bytes())
        .unwrap_or_default()
        .to_vec()
}

fn tree_diff<'r>(repo: &'r Repository, old: Oid, new: Oid) -> Result<git2::Diff<'r>> {
    let mut options = git2::DiffOptions::new();
    options.include_typechange(true).context_lines(0);
    let (old, new) = (repo.find_tree(old)?, repo.find_tree(new)?);
    Ok(repo.diff_tree_to_tree(Some(&old), Some(&new), Some(&mut options))?)
}

/// Compares the trees directly. `diff_tree_to_tree` copies the whole git
/// config each time, which takes milliseconds when there are many branches,
/// and this runs for every commit of the base.
fn changes(repo: &Repository, old: Oid, new: Oid) -> Result<Changes> {
    let mut found = Changes::new();
    collect_changes(repo, Some(old), Some(new), &mut Vec::new(), &mut found)?;
    Ok(found)
}

fn collect_changes(
    repo: &Repository,
    old: Option<Oid>,
    new: Option<Oid>,
    dir: &mut Vec<u8>,
    found: &mut Changes,
) -> Result<()> {
    const TREE: i32 = 0o040000;
    let missing = (Oid::ZERO_SHA1, 0);
    let mut entries: BTreeMap<Vec<u8>, [(Oid, i32); 2]> = BTreeMap::new();
    for (side, tree) in [old, new].into_iter().enumerate() {
        let Some(tree) = tree else { continue };
        for entry in repo.find_tree(tree)?.iter() {
            let both = entries.entry(entry.name_bytes().to_vec());
            both.or_insert([missing; 2])[side] = (entry.id(), entry.filemode());
        }
    }
    for (name, [old, new]) in entries {
        if old == new {
            continue;
        }
        let parent = dir.len();
        dir.extend_from_slice(&name);
        let subtree = |(id, mode): (Oid, i32)| (mode == TREE).then_some(id);
        let file = |side: (Oid, i32)| if side.1 == TREE { missing } else { side };
        if file(old) != file(new) {
            let (old, new) = (file(old), file(new));
            found.insert(dir.clone(), (old.0, old.1, new.0, new.1));
        }
        if old.1 == TREE || new.1 == TREE {
            dir.push(b'/');
            collect_changes(repo, subtree(old), subtree(new), dir, found)?;
        }
        dir.truncate(parent);
    }
    Ok(())
}

fn edits(repo: &Repository, old: Oid, new: Oid) -> Result<Edits> {
    let edits = std::cell::RefCell::new(Edits::new());
    tree_diff(repo, old, new)?.foreach(
        &mut |delta, _| {
            edits.borrow_mut().entry(delta_path(&delta)).or_default();
            true
        },
        Some(&mut |delta, _| {
            let versions = format!("{} {}", delta.old_file().id(), delta.new_file().id());
            edits
                .borrow_mut()
                .entry(delta_path(&delta))
                .or_default()
                .push(('B', versions.into_bytes()));
            true
        }),
        None,
        Some(&mut |delta, _, line| {
            edits
                .borrow_mut()
                .entry(delta_path(&delta))
                .or_default()
                .push((line.origin(), line.content().to_vec()));
            true
        }),
    )?;
    Ok(edits.into_inner())
}

fn to_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

/// One commit of the base's first-parent history.
struct Step {
    commit: Oid,
    before: Oid,
    after: Oid,
    changes: Changes,
}

/// The base's history, loaded as far back as the tips being judged need.
pub(crate) struct History {
    repo: Repository,
    base: Option<Oid>,
    steps: Vec<Step>,
    /// The next older base commit to load into `steps`.
    next: Option<Oid>,
}

impl History {
    pub(crate) fn open(git_dir: &Path, base: Option<Oid>) -> Result<Self> {
        let repo = Repository::open_bare(git_dir)?;
        // Comparing merges creates objects. Keep them in memory: judging a
        // branch must not write to the user's repository.
        repo.odb()?.add_new_mempack_backend(1000)?;
        Ok(Self {
            repo,
            base,
            steps: Vec::new(),
            next: base,
        })
    }

    pub(crate) fn in_base(&self, oid: Oid) -> bool {
        self.base.is_some_and(|base| {
            base == oid || self.repo.graph_descendant_of(base, oid).unwrap_or(false)
        })
    }

    /// Does `branch` track a remote branch with its own name? Older versions
    /// of wtm made every new branch track the base instead.
    pub(crate) fn has_own_upstream(&self, branch: &str) -> bool {
        let config = self.repo.config();
        let get = |key: &str| {
            let name = format!("branch.{branch}.{key}");
            config.as_ref().ok()?.get_string(&name).ok()
        };
        get("remote").is_some_and(|remote| remote != ".")
            && get("merge")
                .is_some_and(|merge| merge.strip_prefix("refs/heads/").unwrap_or(&merge) == branch)
    }

    pub(crate) fn judge(&mut self, tip: &Tip<'_>) -> Verdict {
        let work = self.work(tip);
        let needs_count = tip.branch.is_none() || tip.upstream_gone;
        let landed =
            tip.in_base || ((work == Work::Done || needs_count) && self.has_landed(tip.oid));
        Verdict {
            merged: landed && work == Work::Done,
            new: work == Work::None,
            unique_commits: if !needs_count {
                None
            } else if landed {
                Some(0)
            } else {
                self.unreachable_commits(tip.oid, tip.branch, &HashSet::new())
                    .ok()
            },
        }
    }

    fn work(&self, tip: &Tip<'_>) -> Work {
        let moved =
            |id: &str| Oid::from_str(id).is_ok_and(|id| self.base_merge_parent(id).is_some());
        let origin = origin(&tip.log, tip.oid, &moved);
        // Pushed, and deleted on the remote: finished. But a reflog that shows
        // how the tip got here still has the last word: a branch that was
        // pushed without a commit of its own is new.
        if tip.own_upstream && tip.upstream_gone && !matches!(origin, Origin::Arrived { .. }) {
            return Work::Done;
        }
        // Merging the base into a branch adds no work to it.
        let mut below = tip.oid;
        while let Some(parent) = self.base_merge_parent(below) {
            below = parent;
        }
        let in_base = if below == tip.oid {
            tip.in_base
        } else {
            self.in_base(below)
        };
        // The tip is not a commit of the base itself: it came from a branch.
        let from_a_branch = || !in_base || !self.on_base_line(below);
        let done = match origin {
            Origin::Committed => true,
            Origin::Arrived { committed_before } => {
                (tip.own_upstream || committed_before) && from_a_branch()
            }
            Origin::Expired => from_a_branch(),
            Origin::Unknown if tip.own_upstream => from_a_branch(),
            Origin::Unknown if !in_base => return Work::Unclear,
            Origin::Unknown => false,
        };
        if done {
            Work::Done
        } else {
            Work::None
        }
    }

    /// When `oid` is a merge that only brought the base into a branch (its
    /// files are exactly the merged base commit's), the commit it was made
    /// on. Such a merge moves a branch like a fast-forward does.
    fn base_merge_parent(&self, oid: Oid) -> Option<Oid> {
        let commit = self.repo.find_commit(oid).ok()?;
        if commit.parent_count() != 2 {
            return None;
        }
        let merged = commit.parent(1).ok()?;
        if !self.in_base(merged.id()) || merged.tree_id() != commit.tree_id() {
            return None;
        }
        commit.parent_id(0).ok()
    }

    /// Is `oid` on the base's own line of commits (first parents), rather than
    /// brought in by a merge? `true` when the answer is out of reach.
    fn on_base_line(&self, oid: Oid) -> bool {
        let mut next = self.base;
        for _ in 0..MAX_BASE_STEPS * 10 {
            let Some(current) = next else {
                return false;
            };
            if current == oid {
                return true;
            }
            let Ok(commit) = self.repo.find_commit(current) else {
                return true;
            };
            next = commit.parent_id(0).ok();
        }
        true
    }

    /// Are the changes of every commit between the base and `tip` in the base,
    /// even though the commits are not? True for squash and rebase merges.
    /// Callers check [`Self::in_base`] first.
    ///
    /// The commits must split into groups that each landed as one commit of
    /// the base; [`Self::landed_as_one`] is strict about what that means, so
    /// a later local commit that only deletes, moves or re-indents something
    /// the branch added is still noticed.
    pub(crate) fn has_landed(&mut self, tip: Oid) -> bool {
        // Objects never change, so neither does the answer.
        static KNOWN: Mutex<Option<HashMap<(Oid, Oid), bool>>> = Mutex::new(None);
        let Some(base) = self.base else {
            return false;
        };
        let known = || KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&landed) = known().get_or_insert_default().get(&(base, tip)) {
            return landed;
        }
        let Ok(landed) = self.compare_with_base(base, tip) else {
            return false;
        };
        let mut known = known();
        let known = known.get_or_insert_default();
        if known.len() > 4096 {
            known.clear();
        }
        known.insert((base, tip), landed);
        landed
    }

    fn compare_with_base(&mut self, base: Oid, mut tip: Oid) -> Result<bool> {
        // Merging the base into a branch that has already landed leaves the
        // base's own files. Judge what was there before that merge.
        while let Some(parent) = self.base_merge_parent(tip) {
            tip = parent;
            if self.in_base(tip) {
                return Ok(true);
            }
        }

        let fork = self.repo.merge_base(base, tip)?;
        let mut walk = self.repo.revwalk()?;
        walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::REVERSE)?;
        walk.push(tip)?;
        walk.hide(base)?;
        let own: Vec<Oid> = walk.collect::<std::result::Result<_, _>>()?;
        if own.len() > MAX_OWN_COMMITS {
            return Ok(false);
        }

        let mut linear = true;
        let mut trees = vec![self.repo.find_commit(fork)?.tree_id()];
        for &id in &own {
            let commit = self.repo.find_commit(id)?;
            linear &= commit.parent_count() == 1;
            trees.push(commit.tree_id());
        }

        let last = own.len();
        // The last commits changed something and undid it again. That shows up
        // in no comparison, so nothing could prove that they landed.
        let undone = |start: usize, end: usize| trees[start..end].contains(&trees[end]);
        if !linear {
            if undone(0, last) {
                return Ok(false);
            }
            let Some(whole) = self.landed_as_one(fork, trees[0], trees[last], &own, None)? else {
                return Ok(false);
            };
            // As in `part_landed_apart`, for the commits that can be told apart.
            for &id in &own {
                let (from, to) = {
                    let commit = self.repo.find_commit(id)?;
                    if commit.parent_count() != 1 {
                        continue;
                    }
                    (commit.parent(0)?.tree_id(), commit.tree_id())
                };
                if self
                    .landed_as_one(fork, from, to, &[id], Some(whole))?
                    .is_some()
                {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        // `reached[n]`: the first n commits have all landed.
        let mut reached = vec![false; last + 1];
        reached[0] = true;
        let mut any_landed = false;
        for start in 0..last {
            if !reached[start] {
                continue;
            }
            // An empty commit (often made to restart CI) holds no work.
            reached[start + 1] |= trees[start] == trees[start + 1];
            for end in start + 1..=last {
                if reached[end] || undone(start, end) {
                    continue;
                }
                let (trees, own) = (&trees[start..=end], &own[start..end]);
                let whole = self.landed_as_one(fork, trees[0], trees[own.len()], own, None)?;
                let Some(whole) = whole else {
                    continue;
                };
                if !self.part_landed_apart(fork, trees, own, whole)? {
                    reached[end] = true;
                    any_landed = true;
                }
            }
        }
        Ok(any_landed && reached[last])
    }

    /// Did some of `commits` (`trees` before and after each) land as a commit
    /// of the base other than `whole`, the one all of them seem to have landed
    /// as? Then the others changed that part again, and the base never saw
    /// it: the total only looks like `whole` because the two cancel out.
    ///
    /// ponytail: tries every run of commits, so the cost grows with the square
    /// of their number. `MAX_OWN_COMMITS` bounds it; compare each run once and
    /// remember the answer if long squashed branches make `wtm list` slow.
    fn part_landed_apart(
        &mut self,
        fork: Oid,
        trees: &[Oid],
        commits: &[Oid],
        whole: Oid,
    ) -> Result<bool> {
        let last = commits.len();
        for start in 0..last {
            for end in start + 1..=last {
                if (start, end) == (0, last) {
                    continue;
                }
                let part = &commits[start..end];
                let landed =
                    self.landed_as_one(fork, trees[start], trees[end], part, Some(whole))?;
                if landed.is_some() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Did the change `from`..`to`, made by `commits`, land as one commit of
    /// the base other than `except`? Returns that commit. All three must hold
    /// for it:
    ///
    /// 1. It adds and removes exactly the same lines in the same files.
    /// 2. Applying the change to the commit's parent gives the commit, so the
    ///    lines are also in the same places.
    /// 3. No line the branch touched along the way is in the base but not in
    ///    `to`, or the other way round. A branch that undoes a part of itself
    ///    shows no trace of that in its total change.
    fn landed_as_one(
        &mut self,
        fork: Oid,
        from: Oid,
        to: Oid,
        commits: &[Oid],
        except: Option<Oid>,
    ) -> Result<Option<Oid>> {
        let own = changes(&self.repo, from, to)?;
        if own.is_empty() {
            return Ok(None);
        }
        let mut own_edits = None;
        let mut index = 0;
        while self.load_step(index)? {
            let step = &self.steps[index];
            if step.commit == fork {
                break;
            }
            index += 1;
            let same_files = step.changes.len() == own.len()
                && step.changes.iter().zip(&own).all(|(a, b)| {
                    // Same path, and the same modes before and after.
                    a.0 == b.0 && a.1 .1 == b.1 .1 && a.1 .3 == b.1 .3
                });
            if !same_files || except == Some(step.commit) {
                continue;
            }
            // The very same versions before and after need no closer look.
            if step.changes != own {
                if own_edits.is_none() {
                    own_edits = Some(edits(&self.repo, from, to)?);
                }
                if own_edits != Some(edits(&self.repo, step.before, step.after)?)
                    || !self.replays_as(from, to, step)?
                {
                    continue;
                }
            }
            if self.agrees_on_touched_lines(to, step.after, commits)? {
                // The branch started with this commit in it (the base's line
                // of first parents need not pass through `fork`), and so with
                // every older one: none of them can be the branch's work.
                if self.repo.graph_descendant_of(fork, step.commit)? {
                    break;
                }
                return Ok(Some(step.commit));
            }
        }
        Ok(None)
    }

    /// Does applying `from`..`to` to the base just before `step` give `step`?
    fn replays_as(&self, from: Oid, to: Oid, step: &Step) -> Result<bool> {
        let mut merged = self.repo.merge_trees(
            &self.repo.find_tree(from)?,
            &self.repo.find_tree(step.before)?,
            &self.repo.find_tree(to)?,
            None,
        )?;
        Ok(!merged.has_conflicts() && merged.write_tree_to(&self.repo)? == step.after)
    }

    fn agrees_on_touched_lines(&self, branch: Oid, base: Oid, commits: &[Oid]) -> Result<bool> {
        let mut commit_edits = Vec::with_capacity(commits.len());
        for &id in commits {
            let commit = self.repo.find_commit(id)?;
            // A merge brings the base's own changes along; the total covers
            // what it adds itself.
            if commit.parent_count() == 1 {
                let before = commit.parent(0)?.tree_id();
                commit_edits.push(edits(&self.repo, before, commit.tree_id())?);
            }
        }
        let (branch, base) = (self.repo.find_tree(branch)?, self.repo.find_tree(base)?);
        for (path, lines) in commit_edits.iter().flatten() {
            let Some(path) = to_path(path) else {
                return Ok(false);
            };
            let (ours, theirs) = match (branch.get_path(&path), base.get_path(&path)) {
                (Ok(ours), Ok(theirs)) => (ours, theirs),
                (Err(_), Err(_)) => continue,
                _ => return Ok(false),
            };
            if ours.filemode() != theirs.filemode() {
                return Ok(false);
            }
            if ours.id() == theirs.id() {
                continue;
            }
            let (Ok(ours), Ok(theirs)) = (
                self.repo.find_blob(ours.id()),
                self.repo.find_blob(theirs.id()),
            ) else {
                return Ok(false);
            };
            if ours.is_binary() || theirs.is_binary() {
                return Ok(false);
            }
            let split = |content: &[u8]| -> HashSet<Vec<u8>> {
                content
                    .split_inclusive(|b| *b == b'\n')
                    .map(<[u8]>::to_vec)
                    .collect()
            };
            let (ours, theirs) = (split(ours.content()), split(theirs.content()));
            if lines
                .iter()
                .any(|(_, line)| ours.contains(line) != theirs.contains(line))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn load_step(&mut self, index: usize) -> Result<bool> {
        while self.steps.len() <= index {
            if index >= MAX_BASE_STEPS {
                return Ok(false);
            }
            let Some(id) = self.next else {
                return Ok(false);
            };
            let commit = self.repo.find_commit(id)?;
            let Ok(parent) = commit.parent(0) else {
                self.next = None;
                return Ok(false);
            };
            let step = Step {
                commit: id,
                before: parent.tree_id(),
                after: commit.tree_id(),
                changes: changes(&self.repo, parent.tree_id(), commit.tree_id())?,
            };
            self.next = Some(parent.id());
            self.steps.push(step);
        }
        Ok(true)
    }

    /// Commits reachable from `tip` but from no branch, remote-tracking branch
    /// or tag, other than `own` and the `doomed` branches.
    fn unreachable_commits(
        &self,
        tip: Oid,
        own: Option<&str>,
        doomed: &HashSet<String>,
    ) -> Result<usize> {
        let mut walk = self.repo.revwalk()?;
        walk.push(tip)?;
        for reference in self.repo.references()? {
            let reference = reference?;
            let Ok(name) = reference.name() else {
                continue;
            };
            let keeps_commits = match name.strip_prefix("refs/heads/") {
                Some(branch) => own != Some(branch) && !doomed.contains(branch),
                None => name.starts_with("refs/remotes/") || name.starts_with("refs/tags/"),
            };
            if !keeps_commits {
                continue;
            }
            if let Ok(commit) = reference.peel_to_commit() {
                walk.hide(commit.id())?;
            }
        }
        let mut count = 0;
        for id in walk {
            id?;
            count += 1;
        }
        Ok(count)
    }
}

/// The last check before anything is deleted. A listing can be minutes old by
/// the time someone confirms, so this reads the repository as it is now.
pub(crate) struct Guard {
    history: History,
    git_dir: PathBuf,
    doomed: HashSet<String>,
}

impl Guard {
    pub(crate) fn open(ctx: &RepoContext) -> Result<Self> {
        // Without a base nothing counts as landed, which only keeps more.
        let base = crate::config::load(&ctx.main_root)
            .and_then(|config| crate::worktree::listing_base(ctx, config.default_base.as_deref()))
            .and_then(|spec| {
                let repo = Repository::open_bare(&ctx.git_dir)?;
                Ok(match spec {
                    Some(spec) => crate::worktree::resolve_base_commit(&repo, &spec)?.0,
                    None => repo.head()?.peel_to_commit()?.id(),
                })
            })
            .ok();
        Ok(Self {
            history: History::open(&ctx.git_dir, base)?,
            git_dir: ctx.git_dir.clone(),
            doomed: HashSet::new(),
        })
    }

    pub(crate) fn branch_tip(&self, branch: &str) -> Result<Oid> {
        let repo = &self.history.repo;
        let found = repo.find_branch(branch, git2::BranchType::Local)?;
        Ok(found.get().peel_to_commit()?.id())
    }

    /// The commit a detached worktree is on. Read from the registry, so it
    /// also works when the worktree's folder is gone.
    pub(crate) fn detached_tip(&self, worktree: &str) -> Result<Oid> {
        let head = fs::read_to_string(self.git_dir.join("worktrees").join(worktree).join("HEAD"))?;
        Ok(Oid::from_str(head.trim())?)
    }

    /// `tip` for a message: short id and subject.
    pub(crate) fn describe(&self, tip: Oid) -> String {
        let id = tip.to_string();
        let id = id.get(..7).unwrap_or(&id);
        let commit = self.history.repo.find_commit(tip);
        let subject = commit
            .as_ref()
            .ok()
            .and_then(|commit| commit.summary().ok().flatten());
        format!("{id} {}", subject.unwrap_or_default())
            .trim_end()
            .to_string()
    }

    /// How many commits would be lost if nothing pointed at `tip` any more.
    /// `branch` is the branch about to be deleted, if any. Once this returns
    /// 0 for a branch it no longer keeps commits alive for later questions,
    /// so of two branches holding the same commit one always stays.
    pub(crate) fn commits_lost(&mut self, tip: Oid, branch: Option<&str>) -> Result<usize> {
        let commits = self
            .history
            .unreachable_commits(tip, branch, &self.doomed)?;
        if commits > 0 && !self.history.in_base(tip) && !self.history.has_landed(tip) {
            return Ok(commits);
        }
        self.doomed.extend(branch.map(str::to_string));
        Ok(0)
    }
}
