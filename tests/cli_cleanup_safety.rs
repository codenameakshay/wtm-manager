//! Cleanup never deletes the only copy of someone's work, and still finds
//! everything that is finished.

mod common;

use std::path::{Path, PathBuf};

use common::{canon, find_entry, stdout_str, TestRepo};
use predicates::prelude::*;
use serde_json::Value;

/// A repo with an `origin` remote, both on `main` with a file that has room
/// for edits in different places.
struct Remote {
    repo: TestRepo,
    server: PathBuf,
}

const LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";

impl Remote {
    fn new() -> Self {
        let repo = TestRepo::new();
        repo.commit_file("app.txt", LINES);
        let server = repo.base().join("server.git");
        let path = server.to_str().unwrap();
        repo.git(repo.root(), &["init", "--bare", "-b", "main", path]);
        repo.git(repo.root(), &["remote", "add", "origin", path]);
        repo.git(repo.root(), &["push", "-u", "origin", "main"]);
        repo.git(repo.root(), &["remote", "set-head", "origin", "main"]);
        Self { repo, server }
    }

    /// A worktree for `branch` without an upstream, as if made by `wtm add`.
    fn add(&self, branch: &str) -> PathBuf {
        self.repo.wtm().args(["add", branch]).assert().success();
        canon(&self.repo.default_worktree_path(branch))
    }

    fn push(&self, worktree: &Path, branch: &str) {
        self.repo.git(
            worktree,
            &["push", "-u", "origin", &format!("HEAD:{branch}")],
        );
    }

    /// Commit on the server's `main`, the way a hosting service merges.
    fn on_server(&self, commands: &[&[&str]]) {
        let clone = self.repo.base().join("service");
        if !clone.exists() {
            let (from, to) = (self.server.to_str().unwrap(), clone.to_str().unwrap());
            self.repo.git(self.repo.base(), &["clone", from, to]);
        }
        self.repo.git(&clone, &["fetch", "--prune", "origin"]);
        self.repo
            .git(&clone, &["checkout", "-B", "main", "origin/main"]);
        for command in commands {
            self.repo.git(&clone, command);
        }
        self.repo.git(&clone, &["push", "origin", "main"]);
    }

    fn squash_merge(&self, branch: &str) {
        let source = format!("origin/{branch}");
        self.on_server(&[
            &["merge", "--squash", &source],
            &["commit", "-m", &format!("squash {branch}")],
        ]);
    }

    fn delete_on_server(&self, branch: &str) {
        self.repo
            .git(self.repo.root(), &["push", "origin", "--delete", branch]);
    }

    fn fetch(&self) {
        self.repo
            .git(self.repo.root(), &["fetch", "--prune", "origin"]);
    }

    fn status(&self, branch: &str) -> Value {
        let items = self.repo.list_json(&[]);
        find_entry(&items, branch).expect(branch)["status"].clone()
    }

    fn prune(&self, flags: &[&str]) -> Value {
        let run = self
            .repo
            .wtm()
            .args(["prune", "--json"])
            .args(flags)
            .assert()
            .success();
        serde_json::from_str(&stdout_str(&run)).unwrap()
    }
}

fn kept_names(result: &Value) -> Vec<&str> {
    let kept = result["kept"].as_array().unwrap();
    kept.iter().map(|k| k["name"].as_str().unwrap()).collect()
}

fn edit(worktree: &Path, from: &str, to: &str) {
    let file = worktree.join("app.txt");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains(from), "{from:?} not in {text:?}");
    std::fs::write(&file, text.replacen(from, to, 1)).unwrap();
}

fn commit_all(repo: &TestRepo, worktree: &Path, message: &str) {
    repo.git(worktree, &["add", "-A"]);
    repo.git(worktree, &["commit", "-m", message]);
}

// --- new branches -----------------------------------------------------------

#[test]
fn prune_merged_keeps_a_new_worktree_and_its_ignored_files() {
    let r = Remote::new();
    r.repo.commit_file(".gitignore", ".env\n");
    r.repo.git(r.repo.root(), &["push"]);
    let wt = r.add("spike");
    std::fs::write(wt.join(".env"), "KEY=1\n").unwrap();
    // The base moves on; the branch is still new.
    r.on_server(&[&["commit", "--allow-empty", "-m", "later"]]);
    r.fetch();

    let status = r.status("spike");
    assert_eq!(status["new"], true, "{status}");
    assert_eq!(status["merged"], false, "{status}");

    let result = r.prune(&["--merged", "--gone"]);
    assert_eq!(result["removed"], 0);
    assert_eq!(result["candidates"], serde_json::json!([]));
    assert_eq!(kept_names(&result), ["spike"]);
    assert!(wt.join(".env").is_file());
    assert!(r.repo.branch_exists("spike"));
}

#[test]
fn a_pushed_branch_without_commits_stays_new_when_its_remote_branch_is_deleted() {
    let r = Remote::new();
    r.repo.commit_file(".gitignore", ".env\n");
    r.repo.git(r.repo.root(), &["push"]);
    let wt = r.add("spike");
    std::fs::write(wt.join(".env"), "KEY=1\n").unwrap();
    // A cleanup job on the server deletes branches that add nothing to main.
    r.push(&wt, "spike");
    r.delete_on_server("spike");
    r.fetch();

    let status = r.status("spike");
    assert_eq!(status["upstream_gone"], true, "{status}");
    assert_eq!(status["new"], true, "{status}");
    assert_eq!(status["merged"], false, "{status}");
    // The same without a reflog, as with `core.logAllRefUpdates=false`.
    let log = r.repo.root().join(".git/logs/refs/heads/spike");
    for _ in 0..2 {
        let result = r.prune(&["--merged", "--gone"]);
        assert_eq!(result["removed"], 0, "{result}");
        assert!(wt.join(".env").is_file());
        assert!(r.repo.branch_exists("spike"));
        let _ = std::fs::remove_file(&log);
    }
}

#[test]
fn merging_the_base_into_a_new_branch_is_not_work() {
    let r = Remote::new();
    let wt = r.add("spike");
    r.on_server(&[&["commit", "--allow-empty", "-m", "later"]]);
    r.fetch();
    // What `git pull` does with `merge.ff = false`.
    r.repo
        .git(&wt, &["merge", "--no-ff", "-m", "catch up", "origin/main"]);

    let status = r.status("spike");
    assert_eq!(status["new"], true, "{status}");
    assert_eq!(status["merged"], false, "{status}");
    assert_eq!(r.prune(&["--merged"])["removed"], 0);
    assert!(wt.is_dir());
}

#[test]
fn a_new_branch_tracking_the_base_is_new_too() {
    // Older versions of wtm made new branches track origin/main.
    let r = Remote::new();
    let path = r.repo.base().join("old-style");
    r.repo.git(
        r.repo.root(),
        &[
            "worktree",
            "add",
            "-b",
            "old-style",
            path.to_str().unwrap(),
            "origin/main",
        ],
    );
    assert_eq!(r.status("old-style")["new"], true);
    // Catching up with the base is not work either.
    r.on_server(&[&["commit", "--allow-empty", "-m", "later"]]);
    r.repo.git(&path, &["pull"]);
    assert_eq!(r.status("old-style")["new"], true);
}

#[test]
fn a_new_branch_from_a_merged_feature_is_not_merged() {
    let r = Remote::new();
    let feature = r.add("feature");
    r.repo.commit_file_in(&feature, "f.txt", "f\n");
    r.repo
        .wtm()
        .args(["add", "next", "--from", "feature"])
        .assert()
        .success();
    r.repo.git(
        r.repo.root(),
        &["merge", "--no-ff", "-m", "merge", "feature"],
    );
    r.repo.git(r.repo.root(), &["push"]);

    assert_eq!(r.status("feature")["merged"], true);
    assert_eq!(r.status("next")["merged"], false);
    assert_eq!(r.status("next")["new"], true);
}

#[test]
fn a_new_detached_worktree_needs_the_detached_flag() {
    let r = Remote::new();
    r.repo
        .wtm()
        .args(["add", "--detach", "scratch"])
        .assert()
        .success();
    let wt = canon(&r.repo.default_worktree_path("scratch"));
    assert_eq!(r.prune(&["--merged", "--gone"])["removed"], 0);
    assert!(wt.is_dir());
    assert_eq!(r.prune(&["--detached"])["removed"], 1);
    assert!(!wt.exists());
}

// --- finished branches ------------------------------------------------------

#[test]
fn every_kind_of_merge_is_found() {
    let r = Remote::new();
    let edits = [
        ("ff", "one\n"),
        ("merge", "three\n"),
        ("rebase", "five\n"),
        ("squash", "nine\n"),
    ];
    for (branch, line) in edits {
        let wt = r.add(branch);
        edit(&wt, line, &format!("{branch} first\n"));
        commit_all(&r.repo, &wt, "first");
        edit(
            &wt,
            &format!("{branch} first\n"),
            &format!("{branch} second\n"),
        );
        commit_all(&r.repo, &wt, "second");
        r.push(&wt, branch);
    }
    r.on_server(&[&["merge", "--ff-only", "origin/ff"]]);
    r.on_server(&[&["merge", "--no-ff", "-m", "merge", "origin/merge"]]);
    r.on_server(&[&["cherry-pick", "main..origin/rebase"]]);
    r.squash_merge("squash");
    r.on_server(&[&["commit", "--allow-empty", "-m", "later"]]);
    r.fetch();

    for (branch, _) in edits {
        let status = r.status(branch);
        assert_eq!(status["merged"], true, "{branch}: {status}");
        assert_eq!(status["new"], false, "{branch}: {status}");
    }
    let result = r.prune(&["--merged"]);
    assert_eq!(result["removed"], 4, "{result}");
    assert_eq!(result["deleted_branches"].as_array().unwrap().len(), 4);
}

#[test]
fn a_squash_is_found_after_the_base_changed_the_same_file() {
    let r = Remote::new();
    let wt = r.add("sq");
    edit(&wt, "two\n", "two changed\n");
    commit_all(&r.repo, &wt, "one");
    edit(&wt, "nine\n", "nine changed\n");
    commit_all(&r.repo, &wt, "two");
    r.push(&wt, "sq");

    let service_edit = |from: &str, to: &str| {
        r.on_server(&[]);
        let clone = r.repo.base().join("service");
        edit(&clone, from, to);
        commit_all(&r.repo, &clone, "on main");
        r.repo.git(&clone, &["push", "origin", "main"]);
    };
    service_edit("five\n", "five on main\n");
    r.squash_merge("sq");
    service_edit("two changed\n", "two changed again\n");
    r.delete_on_server("sq");
    r.fetch();

    assert_eq!(r.status("sq")["merged"], true);
    let result = r.prune(&["--gone"]);
    assert_eq!(result["removed"], 1, "{result}");
    assert!(!wt.exists());
}

#[test]
fn stacked_squashes_and_a_base_merged_into_the_branch_are_found() {
    let r = Remote::new();
    let wt = r.add("stack");
    r.repo.commit_file_in(&wt, "a.txt", "a\n");
    edit(&wt, "two\n", "two changed\n");
    commit_all(&r.repo, &wt, "a2");
    r.push(&wt, "part-1");
    r.repo.commit_file_in(&wt, "b.txt", "b\n");
    r.push(&wt, "part-2");
    r.squash_merge("part-1");
    // The second pull request shows only what the first did not bring.
    r.squash_merge("part-2");

    let behind = r.add("behind");
    r.repo.commit_file_in(&behind, "c.txt", "c\n");
    r.fetch();
    r.repo
        .git(&behind, &["merge", "origin/main", "-m", "catch up"]);
    r.push(&behind, "behind");
    r.squash_merge("behind");
    r.fetch();

    assert_eq!(r.status("stack")["merged"], true);
    assert_eq!(r.status("behind")["merged"], true);
}

// --- work that must stay ----------------------------------------------------

/// Each case: two commits, landed by `land`, then one more local commit made by
/// `later`. The later commit must always keep the worktree.
fn later_commit_is_kept(land: &str, name: &str, later: impl Fn(&Path)) {
    let r = Remote::new();
    let wt = r.add("feat");
    std::fs::write(wt.join("debug.txt"), "debug\nsecret\n").unwrap();
    edit(&wt, "two\n", "two\n    added\nadded too\n");
    commit_all(&r.repo, &wt, "first");
    edit(&wt, "nine\n", "nine changed\n");
    commit_all(&r.repo, &wt, "second");
    r.push(&wt, "feat");
    match land {
        "squash" => r.squash_merge("feat"),
        "rebase" => {
            // Move the base first, so the picks get new ids.
            r.on_server(&[&["commit", "--allow-empty", "-m", "other"]]);
            r.on_server(&[&["cherry-pick", "origin/feat~2..origin/feat"]]);
        }
        other => panic!("{other}"),
    }
    r.delete_on_server("feat");
    r.fetch();
    assert_eq!(r.status("feat")["merged"], true, "{land}/{name}: before");

    later(&wt);
    commit_all(&r.repo, &wt, "ONLY COPY");
    let tip = r.repo.rev_parse(&wt, "HEAD");

    let status = r.status("feat");
    assert_eq!(status["merged"], false, "{land}/{name}: {status}");
    assert_ne!(status["unique_commits"], 0, "{land}/{name}: {status}");
    let result = r.prune(&["--merged", "--gone", "--detached"]);
    assert_eq!(result["removed"], 0, "{land}/{name}: {result}");
    assert_eq!(kept_names(&result), ["feat"], "{land}/{name}");
    let reason = result["kept"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("nowhere else") && reason.contains("ONLY COPY"));
    r.repo
        .wtm()
        .args(["remove", "feat", "--with-branch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("exist nowhere else"));
    assert!(wt.is_dir());
    assert_eq!(r.repo.rev_parse(r.repo.root(), "feat"), tip);
}

#[test]
fn a_later_local_commit_is_never_deleted_after_a_squash_merge() {
    later_commits_are_kept("squash");
}

#[test]
fn a_later_local_commit_is_never_deleted_after_a_rebase_merge() {
    later_commits_are_kept("rebase");
}

fn later_commits_are_kept(land: &str) {
    type Later = (&'static str, fn(&Path));
    let later: &[Later] = &[
        ("adds a file", |wt| {
            std::fs::write(wt.join("more.txt"), "more\n").unwrap();
        }),
        ("deletes a file the branch added", |wt| {
            std::fs::remove_file(wt.join("debug.txt")).unwrap();
        }),
        ("deletes one line the branch added", |wt| {
            edit(wt, "added too\n", "");
        }),
        ("deletes everything the first commit added", |wt| {
            std::fs::remove_file(wt.join("debug.txt")).unwrap();
            edit(wt, "    added\nadded too\n", "");
        }),
        ("re-indents a line the branch added", |wt| {
            edit(wt, "    added\n", "        added\n");
        }),
        ("moves a line the branch added", |wt| {
            edit(wt, "added too\n", "");
            edit(wt, "seven\n", "seven\nadded too\n");
        }),
        ("undoes the second commit", |wt| {
            edit(wt, "nine changed\n", "nine\n");
        }),
    ];
    for (name, later) in later {
        later_commit_is_kept(land, name, later);
    }
}

/// Two commits land one by one, then a local commit takes the first one back.
/// Together the three look like the second commit alone, which is in the base.
#[test]
fn a_later_commit_that_undoes_a_landed_commit_is_kept() {
    let cases = [
        // The line that is taken back is still in the file, further up.
        (
            "repeats a line",
            "two\none\n",
            ["origin/feat~1", "origin/feat"],
        ),
        // The base took the second commit before the first.
        (
            "other order",
            "two\nextra\n",
            ["origin/feat", "origin/feat~1"],
        ),
    ];
    for (name, added, picks) in cases {
        let r = Remote::new();
        let wt = r.add("feat");
        edit(&wt, "two\n", added);
        commit_all(&r.repo, &wt, "first");
        r.repo.commit_file_in(&wt, "b.txt", "b\n");
        r.push(&wt, "feat");
        r.on_server(&[&["commit", "--allow-empty", "-m", "other"]]);
        for pick in picks {
            r.on_server(&[&["cherry-pick", pick]]);
        }
        r.delete_on_server("feat");
        r.fetch();
        assert_eq!(r.status("feat")["merged"], true, "{name}: before");

        edit(&wt, added, "two\n");
        commit_all(&r.repo, &wt, "ONLY COPY");
        let tip = r.repo.rev_parse(&wt, "HEAD");

        let status = r.status("feat");
        assert_eq!(status["merged"], false, "{name}: {status}");
        let result = r.prune(&["--merged", "--gone"]);
        assert_eq!(result["removed"], 0, "{name}: {result}");
        assert_eq!(kept_names(&result), ["feat"], "{name}");
        assert!(wt.is_dir(), "{name}");
        assert_eq!(r.repo.rev_parse(r.repo.root(), "feat"), tip, "{name}");
    }
}

/// The base once had a change and took it back. A branch that starts later,
/// from a commit beside the base's own line, brings the change back: that is
/// new work, although an old commit of the base looks just like it.
#[test]
fn a_change_the_base_dropped_before_the_branch_started_has_not_landed() {
    let r = Remote::new();
    let root = r.repo.root();
    edit(root, "five\n", "five\nextra\n");
    commit_all(&r.repo, root, "add extra");
    r.repo.git(root, &["revert", "--no-edit", "HEAD"]);
    r.repo.git(root, &["push"]);
    let side = r.add("side");
    r.repo.commit_file_in(&side, "side.txt", "side\n");
    r.repo
        .wtm()
        .args(["add", "again", "--from", "side"])
        .assert()
        .success();
    let wt = canon(&r.repo.default_worktree_path("again"));
    edit(&wt, "five\n", "five\nextra\n");
    commit_all(&r.repo, &wt, "ONLY COPY");
    let tip = r.repo.rev_parse(&wt, "HEAD");
    r.repo
        .git(root, &["merge", "--no-ff", "-m", "merge", "side"]);
    r.repo.git(root, &["push"]);

    let status = r.status("again");
    assert_eq!(status["merged"], false, "{status}");
    let result = r.prune(&["--merged"]);
    assert_eq!(
        result["candidates"],
        serde_json::json!(["side"]),
        "{result}"
    );
    assert!(wt.is_dir());
    assert_eq!(r.repo.rev_parse(root, "again"), tip);
}

#[test]
fn a_merged_branch_checked_out_twice_is_deleted_once() {
    let r = Remote::new();
    let wt = r.add("twice");
    r.repo.commit_and_merge(&wt);
    r.repo.git(r.repo.root(), &["push"]);
    let second = r.repo.base().join("second");
    let path = second.to_str().unwrap();
    r.repo.git(
        r.repo.root(),
        &["worktree", "add", "--force", path, "twice"],
    );

    let result = r.prune(&["--merged"]);
    assert_eq!(result["removed"], 2, "{result}");
    assert_eq!(result["failures"], serde_json::json!([]), "{result}");
    assert_eq!(result["deleted_branches"].as_array().unwrap().len(), 1);
    assert!(!r.repo.branch_exists("twice"));
}

#[test]
fn prune_gone_keeps_unpushed_commits_until_forced_and_prints_the_id() {
    let r = Remote::new();
    let wt = r.add("wip");
    r.repo.commit_file_in(&wt, "a.txt", "a\n");
    r.push(&wt, "wip");
    r.delete_on_server("wip");
    r.fetch();
    let tip = r.repo.rev_parse(&wt, "HEAD");

    r.repo
        .wtm()
        .args(["prune", "--gone"])
        .assert()
        .success()
        .stderr(
            predicate::str::contains("keeping 'wip'")
                .and(predicate::str::contains("1 commit exists nowhere else")),
        );
    assert!(wt.is_dir());

    let forced = r
        .repo
        .wtm()
        .args(["prune", "--gone", "--force"])
        .assert()
        .success();
    let out = stdout_str(&forced);
    let restore = out
        .split("to restore: ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or_else(|| panic!("no restore command in {out}"));
    assert!(!r.repo.branch_exists("wip"));
    let args: Vec<&str> = restore.split(' ').skip(1).collect();
    r.repo.git(r.repo.root(), &args);
    assert_eq!(r.repo.rev_parse(r.repo.root(), "wip"), tip);
}

#[test]
fn two_gone_branches_on_one_commit_do_not_vouch_for_each_other() {
    let r = Remote::new();
    let a = r.add("a");
    r.repo.commit_file_in(&a, "a.txt", "a\n");
    r.push(&a, "a");
    let b = r.repo.base().join("b");
    r.repo.git(
        r.repo.root(),
        &["worktree", "add", "-b", "b", b.to_str().unwrap(), "a"],
    );
    r.repo.git(&b, &["commit", "--amend", "-m", "same tree"]);
    r.repo.git(&a, &["reset", "--hard", "b"]);
    r.push(&b, "b");
    r.repo.git(&a, &["push", "--force", "origin", "a"]);
    r.delete_on_server("a");
    r.delete_on_server("b");
    r.fetch();
    let tip = r.repo.rev_parse(&a, "HEAD");

    r.prune(&["--gone"]);
    let left: Vec<&str> = ["a", "b"]
        .into_iter()
        .filter(|name| r.repo.branch_exists(name))
        .collect();
    assert_eq!(left.len(), 1, "exactly one copy stays, got {left:?}");
    assert_eq!(r.repo.rev_parse(r.repo.root(), left[0]), tip);
}

#[test]
fn commits_of_a_detached_worktree_are_kept_even_when_its_folder_is_gone() {
    let r = Remote::new();
    r.repo
        .wtm()
        .args(["add", "--detach", "scratch"])
        .assert()
        .success();
    let wt = canon(&r.repo.default_worktree_path("scratch"));
    r.repo.commit_file_in(&wt, "only.txt", "only\n");
    let tip = r.repo.rev_parse(&wt, "HEAD");

    assert_eq!(r.prune(&["--detached"])["removed"], 0);
    r.repo
        .wtm()
        .args(["remove", "scratch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("exist nowhere else"));
    assert!(wt.is_dir());

    std::fs::remove_dir_all(&wt).unwrap();
    assert_eq!(kept_names(&r.prune(&[])), ["scratch"]);
    assert!(r.repo.registry_porcelain().contains(&tip));

    assert_eq!(r.prune(&["--force"])["removed"], 1);
    assert!(!r.repo.registry_porcelain().contains(&tip));
}

#[test]
fn remove_with_branch_refuses_the_only_copy_before_touching_anything() {
    let r = Remote::new();
    let wt = r.add("w1");
    r.repo.commit_file_in(&wt, "a.txt", "a\n");
    let tip = r.repo.rev_parse(&wt, "HEAD");

    r.repo
        .wtm()
        .args(["remove", "w1", "--with-branch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(&tip[..7]).and(predicate::str::contains("--force")));
    assert!(wt.is_dir());

    // Pushed under another name: the commit is safe, so no force is needed.
    r.push(&wt, "elsewhere");
    let run = r
        .repo
        .wtm()
        .args(["remove", "w1", "--with-branch", "--json"])
        .assert()
        .success();
    let result: Value = serde_json::from_str(&stdout_str(&run)).unwrap();
    assert_eq!(result["branch_deleted"], true);
    assert_eq!(result["deleted_commit"], tip.as_str());
}

#[test]
fn a_worktree_on_a_branch_without_commits_can_be_removed_with_its_branch() {
    let r = Remote::new();
    let wt = r.add("start");
    r.repo.git(&wt, &["checkout", "--orphan", "unborn"]);
    r.repo.git(&wt, &["rm", "-rfq", "."]);

    let run = r
        .repo
        .wtm()
        .args(["remove", "unborn", "--with-branch", "--json"])
        .assert()
        .success();
    let result: Value = serde_json::from_str(&stdout_str(&run)).unwrap();
    assert_eq!(result["branch_deleted"], false, "{result}");
    assert!(!wt.exists());
}

#[test]
fn a_worktree_in_the_middle_of_a_rebase_is_kept() {
    let r = Remote::new();
    let wt = r.add("mid");
    r.repo.commit_file_in(&wt, "a.txt", "a\n");
    r.repo.git(
        &wt,
        &[
            "-c",
            "sequence.editor=echo break >",
            "rebase",
            "-i",
            "HEAD~1",
        ],
    );
    assert!(r.repo.git(&wt, &["status", "--porcelain"]).is_empty());

    r.prune(&["--merged", "--gone", "--detached"]);
    assert!(wt.is_dir());
    r.repo
        .wtm_in(r.repo.root())
        .args(["remove", wt.file_name().unwrap().to_str().unwrap()])
        .assert()
        .failure();
    assert!(wt.is_dir());
}

// --- small things -----------------------------------------------------------

#[test]
fn removing_a_nested_branch_leaves_no_empty_folders() {
    let r = Remote::new();
    r.add("feature/login");
    r.add("feature/logout");
    let root = r.repo.default_worktree_path("feature");
    r.repo
        .wtm()
        .args(["remove", "feature/login"])
        .assert()
        .success();
    assert!(root.join("logout").is_dir());
    r.repo
        .wtm()
        .args(["remove", "feature/logout"])
        .assert()
        .success();
    assert!(!root.exists(), "the empty 'feature' folder must go");
    assert!(
        root.parent().unwrap().is_dir(),
        "the worktrees folder stays"
    );
}

#[test]
fn remove_from_inside_moves_the_shell_to_the_main_worktree() {
    let r = Remote::new();
    let wt = r.add("js");
    let cd_file = std::env::temp_dir().join(format!("wtm-cd.test-{}", std::process::id()));
    std::fs::write(&cd_file, "").unwrap();

    r.repo
        .wtm_in(&wt)
        .args(["rm", "js"])
        .env("WTM_CD_FILE", &cd_file)
        .assert()
        .success();
    let target = std::fs::read_to_string(&cd_file).unwrap();
    std::fs::remove_file(&cd_file).unwrap();
    assert!(!wt.exists());
    assert_eq!(target, format!("{}.", r.repo.root().display()));
}

#[test]
fn scripts_are_never_asked() {
    let r = Remote::new();
    r.add("feature/login");
    // A name that is not the full branch name, without a terminal and `--yes`.
    r.repo.wtm().args(["remove", "login"]).assert().success();
    r.add("other");
    r.repo
        .wtm()
        .args(["remove", "other", "--yes"])
        .assert()
        .success();
    r.repo
        .wtm()
        .args(["prune", "--merged", "--yes"])
        .assert()
        .success();
}
