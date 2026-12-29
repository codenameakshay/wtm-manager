//! Where `wtm add` starts a branch from, what it tracks, and what it reports
//! afterwards.

mod common;

use std::fs;
use std::path::PathBuf;

use common::{stdout_str, TestRepo};
use predicates::prelude::*;

/// A repo whose `origin` has `main` and `fix/pay`. Only `main` exists
/// locally, and `fix/pay` holds `pay.txt`.
fn repo_with_origin() -> TestRepo {
    let repo = TestRepo::new();
    add_remote(&repo, "origin");
    repo.git(repo.root(), &["checkout", "-q", "-b", "fix/pay"]);
    repo.commit_file("pay.txt", "pay\n");
    repo.git(repo.root(), &["push", "-q", "origin", "main", "fix/pay"]);
    repo.git(repo.root(), &["checkout", "-q", "main"]);
    repo.git(repo.root(), &["branch", "-q", "-D", "fix/pay"]);
    repo
}

fn add_remote(repo: &TestRepo, name: &str) {
    let bare = repo.base().join(format!("{name}.git"));
    fs::create_dir_all(&bare).unwrap();
    repo.git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    repo.git(
        repo.root(),
        &["remote", "add", name, bare.to_str().unwrap()],
    );
}

/// Make the native path refuse, so `git worktree add` does the work.
fn force_git_fallback(repo: &TestRepo) {
    repo.git(repo.root(), &["config", "core.sharedRepository", "group"]);
}

fn upstream(repo: &TestRepo, branch: &str) -> String {
    let format = "--format=%(upstream:short)";
    repo.git(
        repo.root(),
        &["for-each-ref", format, &format!("refs/heads/{branch}")],
    )
    .trim()
    .to_string()
}

fn add_json(repo: &TestRepo, args: &[&str]) -> serde_json::Value {
    let assert = repo
        .wtm()
        .arg("add")
        .args(args)
        .arg("--json")
        .assert()
        .success();
    serde_json::from_str(&stdout_str(&assert)).expect("one JSON object")
}

#[test]
fn add_uses_the_remote_branch_of_the_same_name() {
    for fallback in [false, true] {
        let repo = repo_with_origin();
        if fallback {
            force_git_fallback(&repo);
        }
        repo.wtm()
            .args(["add", "fix/pay"])
            .assert()
            .success()
            .stderr(predicate::str::contains(
                "Starts from origin/fix/pay, and tracks it.",
            ));
        let path = repo.default_worktree_path("fix/pay");
        assert!(path.join("pay.txt").is_file(), "fallback: {fallback}");
        assert_eq!(upstream(&repo, "fix/pay"), "origin/fix/pay");
    }
}

#[test]
fn add_from_wins_over_a_remote_branch_of_the_same_name() {
    for fallback in [false, true] {
        let repo = repo_with_origin();
        if fallback {
            force_git_fallback(&repo);
        }
        let v = add_json(&repo, &["fix/pay", "--from", "origin/main"]);
        assert_eq!(v["base"], "origin/main");
        assert_eq!(v["upstream"], serde_json::Value::Null);
        assert!(!repo
            .default_worktree_path("fix/pay")
            .join("pay.txt")
            .exists());
    }
}

#[test]
fn add_asks_which_remote_when_several_have_the_branch() {
    let repo = repo_with_origin();
    add_remote(&repo, "fork");
    repo.git(
        repo.root(),
        &[
            "push",
            "-q",
            "fork",
            "refs/remotes/origin/fix/pay:refs/heads/fix/pay",
        ],
    );
    repo.wtm()
        .args(["add", "fix/pay"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("several remotes").and(predicate::str::contains("--from ")),
        );
    assert!(!repo.branch_exists("fix/pay"));
    assert!(!repo.default_worktree_path("fix/pay").exists());

    repo.git(repo.root(), &["config", "checkout.defaultRemote", "fork"]);
    assert_eq!(add_json(&repo, &["fix/pay"])["upstream"], "fork/fix/pay");
}

#[test]
fn a_new_branch_has_no_upstream_and_its_push_command_is_the_right_one() {
    for fallback in [false, true] {
        let repo = repo_with_origin();
        if fallback {
            force_git_fallback(&repo);
        }
        repo.wtm()
            .args(["add", "feature/login"])
            .assert()
            .success()
            .stderr(predicate::str::contains("New branch from origin/main"));
        assert_eq!(upstream(&repo, "feature/login"), "", "fallback: {fallback}");

        let path = repo.default_worktree_path("feature/login");
        repo.git(&path, &["push", "-q", "-u", "origin", "feature/login"]);
        assert_eq!(upstream(&repo, "feature/login"), "origin/feature/login");
    }
}

#[test]
fn an_explicit_auto_setup_merge_is_respected() {
    let repo = repo_with_origin();
    repo.git(repo.root(), &["config", "branch.autoSetupMerge", "always"]);
    assert_eq!(add_json(&repo, &["topic"])["upstream"], "origin/main");
    repo.git(repo.root(), &["config", "branch.autoSetupMerge", "false"]);
    let v = add_json(&repo, &["fix/pay"]);
    assert_eq!(v["base"], "origin/fix/pay");
    assert!(v["upstream"].is_null());
}

#[test]
fn a_base_of_origin_head_tracks_the_branch_behind_it() {
    let repo = repo_with_origin();
    force_git_fallback(&repo);
    repo.git(repo.root(), &["remote", "set-head", "origin", "main"]);
    repo.git(repo.root(), &["checkout", "-q", "-b", "other"]);
    repo.git(repo.root(), &["branch", "-q", "-D", "main"]);
    let v = add_json(&repo, &["main", "--from", "origin/HEAD"]);
    assert_eq!(v["upstream"], "origin/main");
}

#[test]
fn a_remote_prefix_is_not_part_of_the_branch_name() {
    let repo = repo_with_origin();
    let v = add_json(&repo, &["origin/fix/pay"]);
    assert_eq!(v["branch"], "fix/pay");
    assert_eq!(v["upstream"], "origin/fix/pay");

    // `main` is open in the main worktree, so there is nothing to create.
    repo.wtm()
        .args(["add", "origin/main"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "branch 'main' is already checked out",
        ));
    repo.wtm()
        .args(["add", "origin/typo"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no branch 'typo' was fetched"));
    assert_eq!(repo.git(repo.root(), &["branch", "--list", "origin/*"]), "");

    // A base says a new branch is really wanted.
    let v = add_json(&repo, &["origin/typo", "--from", "main"]);
    assert_eq!(v["branch"], "origin/typo");
}

#[test]
fn a_local_branch_named_like_a_remote_one_does_not_become_the_base() {
    let repo = repo_with_origin();
    // What `wtm add origin/main` used to leave behind, one commit ahead.
    repo.git(repo.root(), &["checkout", "-q", "-b", "origin/main"]);
    repo.commit_file("stray.txt", "stray\n");
    repo.git(repo.root(), &["checkout", "-q", "main"]);
    add_json(&repo, &["topic"]);
    assert!(!repo
        .default_worktree_path("topic")
        .join("stray.txt")
        .exists());
}

#[test]
fn add_says_how_old_the_last_fetch_is() {
    let repo = repo_with_origin();
    repo.git(repo.root(), &["fetch", "-q", "origin"]);
    let fetch_head = repo.root().join(".git").join("FETCH_HEAD");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400 + 60);
    let file = fs::File::options().write(true).open(&fetch_head).unwrap();
    file.set_modified(old).unwrap();
    drop(file);
    repo.wtm().args(["add", "stale"]).assert().success().stderr(
        predicate::str::contains("New branch from origin/main (last fetch: 3 days ago).")
            .and(predicate::str::contains("`git pull origin main`")),
    );
    let v = add_json(&repo, &["stale-json"]);
    let age = old.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_eq!(v["last_fetch"], age);

    // A failed fetch leaves an empty file, which says nothing about age.
    fs::write(&fetch_head, "").unwrap();
    assert!(add_json(&repo, &["unknown"])["last_fetch"].is_null());
}

#[test]
fn add_says_what_to_do_next() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["add", "one"])
        .assert()
        .success()
        .stderr(predicate::str::contains("Next: cd "));

    let cd_file = std::env::temp_dir().join(format!("wtm-cd.next-{}", std::process::id()));
    repo.wtm()
        .args(["add", "two"])
        .env("WTM_CD_FILE", &cd_file)
        .assert()
        .success()
        .stderr(predicate::str::contains("Next: wtm switch two"));
    repo.wtm()
        .args(["-q", "add", "three"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
}

#[test]
fn json_reports_the_worktree_when_setup_fails() {
    let repo = TestRepo::new();
    fs::write(
        repo.root().join(".worktree.local.toml"),
        "[setup]\ncommands = [\"echo chatter\", \"exit 3\"]\n",
    )
    .unwrap();
    let assert = repo
        .wtm()
        .args(["add", "js", "--json"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("chatter").and(predicate::str::contains("error: ")));
    let v: serde_json::Value =
        serde_json::from_str(&stdout_str(&assert)).expect("stdout holds only the JSON object");
    assert_eq!(v["ok"], false);
    assert_eq!(v["action"], "add");
    assert_eq!(v["branch"], "js");
    assert_eq!(v["failed_step"], "exit 3");
    assert!(v["error"].as_str().unwrap().contains("exit 3"));
    assert!(PathBuf::from(v["path"].as_str().unwrap()).is_dir());
}

#[test]
fn env_files_are_copied_only_after_someone_agreed() {
    let repo = TestRepo::new();
    repo.commit_file(".gitignore", ".env\n");
    fs::write(repo.root().join(".env"), "SECRET=1\n").unwrap();

    // Not a terminal: no question, no copy, and a note that says so.
    repo.wtm()
        .args(["add", "before"])
        .assert()
        .success()
        .stderr(predicate::str::contains("note: .env not copied"));
    assert!(!repo.default_worktree_path("before").join(".env").exists());

    repo.git(repo.root(), &["config", "wtm.copyEnv", ".env"]);
    repo.wtm().args(["add", "after"]).assert().success();
    let copied = repo.default_worktree_path("after").join(".env");
    assert_eq!(fs::read_to_string(copied).unwrap(), "SECRET=1\n");
    repo.wtm()
        .args(["add", "skipped", "--no-setup"])
        .assert()
        .success();
    assert!(!repo.default_worktree_path("skipped").join(".env").exists());
    assert_eq!(repo.git(repo.root(), &["status", "--porcelain"]), "");

    repo.git(repo.root(), &["config", "wtm.copyEnv", "false"]);
    repo.wtm()
        .args(["add", "never"])
        .assert()
        .success()
        .stderr(predicate::str::contains(".env").not());
    assert!(!repo.default_worktree_path("never").join(".env").exists());
}

#[test]
fn a_bad_name_is_refused_with_one_that_works() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["add", "bad name"])
        .assert()
        .failure()
        .stderr("error: 'bad name' is not a valid branch name; try 'bad-name'\n");
    for fallback in [false, true] {
        let repo = TestRepo::new();
        if fallback {
            force_git_fallback(&repo);
        }
        repo.wtm()
            .args(["add", "--", "-foo"])
            .assert()
            .failure()
            .stderr("error: '-foo' is not a valid branch name; try 'foo'\n");
        assert!(
            repo.git(repo.root(), &["branch", "--list", "--", "-foo"])
                .trim()
                .is_empty(),
            "fallback: {fallback}"
        );
    }
}

#[test]
fn auto_setup_merge_true_and_simple_track_only_the_same_name() {
    for fallback in [false, true] {
        let repo = repo_with_origin();
        if fallback {
            force_git_fallback(&repo);
        }
        for (value, topic) in [("true", "topic-1"), ("simple", "topic-2")] {
            repo.git(repo.root(), &["config", "branch.autoSetupMerge", value]);
            let v = add_json(&repo, &[topic]);
            assert!(v["upstream"].is_null(), "{value}, fallback: {fallback}");
        }
        let v = add_json(&repo, &["fix/pay"]);
        assert_eq!(v["upstream"], "origin/fix/pay", "fallback: {fallback}");
    }
}

#[test]
fn upstream_is_reported_when_remote_lives_in_an_included_git_config() {
    let repo = repo_with_origin();
    let cfg_path = repo.root().join(".git").join("config");
    let full = fs::read_to_string(&cfg_path).unwrap();
    let inc_path = repo.base().join("remotes.gitconfig");
    let remote_start = full.find("[remote \"origin\"]").unwrap();
    fs::write(&inc_path, &full[remote_start..]).unwrap();
    fs::write(
        &cfg_path,
        // Relative to the config file, so Windows needs no backslash escapes.
        format!(
            "{}[include]\n\tpath = ../../remotes.gitconfig\n",
            &full[..remote_start]
        ),
    )
    .unwrap();

    let v = add_json(&repo, &["fix/pay"]);
    assert_eq!(v["upstream"], "origin/fix/pay");
}

#[test]
fn remote_names_with_slashes_work() {
    let repo = TestRepo::new();
    add_remote(&repo, "team/sub");
    repo.git(repo.root(), &["checkout", "-q", "-b", "fix/pay"]);
    repo.commit_file("pay.txt", "pay\n");
    repo.git(repo.root(), &["push", "-q", "team/sub", "main", "fix/pay"]);
    repo.git(repo.root(), &["checkout", "-q", "main"]);
    repo.git(repo.root(), &["branch", "-q", "-D", "fix/pay"]);

    let v = add_json(&repo, &["team/sub/fix/pay"]);
    assert_eq!(v["branch"], "fix/pay");
    assert_eq!(v["upstream"], "team/sub/fix/pay");
    assert!(repo
        .default_worktree_path("fix/pay")
        .join("pay.txt")
        .is_file());

    // Make last fetch look stale and check the pull hint splits `team/sub` cleanly.
    repo.git(repo.root(), &["fetch", "-q", "team/sub"]);
    let fetch_head = repo.root().join(".git").join("FETCH_HEAD");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400 + 60);
    let file = fs::File::options().write(true).open(&fetch_head).unwrap();
    file.set_modified(old).unwrap();
    drop(file);
    repo.wtm()
        .args(["add", "topic", "--from", "team/sub/main"])
        .assert()
        .success()
        .stderr(predicate::str::contains("`git pull team/sub main`"));
}

#[test]
fn local_branch_named_origin_head_does_not_shadow_remote_default_base() {
    let repo = repo_with_origin();
    // Ensure `refs/remotes/origin/HEAD` does not exist, only `refs/remotes/origin/main`.
    let _ = fs::remove_file(repo.root().join(".git/refs/remotes/origin/HEAD"));
    repo.git(repo.root(), &["checkout", "-q", "-b", "origin/HEAD"]);
    repo.commit_file("stray-head.txt", "stray\n");
    repo.git(repo.root(), &["checkout", "-q", "main"]);
    repo.commit_file("local-only.txt", "local\n");

    let v = add_json(&repo, &["topic"]);
    assert_eq!(v["base"], "origin/main");
    let wt = repo.default_worktree_path("topic");
    assert!(!wt.join("stray-head.txt").exists());
    assert!(!wt.join("local-only.txt").exists());
}

#[test]
fn json_reports_the_worktree_when_open_fails() {
    let repo = TestRepo::new();
    let assert = repo
        .wtm()
        .env("EDITOR", "")
        .env("VISUAL", "")
        .args(["add", "open-fail", "--open", "--json"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("error: "));
    let v: serde_json::Value =
        serde_json::from_str(&stdout_str(&assert)).expect("stdout holds only the JSON object");
    assert_eq!(v["ok"], false);
    assert_eq!(v["failed_step"], "--open");
    assert!(!v["error"].as_str().unwrap().is_empty());
    assert!(PathBuf::from(v["path"].as_str().unwrap()).is_dir());
}

#[test]
fn local_env_copy_overrides_global_false() {
    let repo = TestRepo::new();
    repo.commit_file(".gitignore", ".env\n");
    fs::write(repo.root().join(".env"), "SECRET=1\n").unwrap();
    let global_cfg = repo.base().join("global.gitconfig");
    fs::write(&global_cfg, "[wtm]\n\tcopyEnv = false\n").unwrap();
    repo.git(repo.root(), &["config", "wtm.copyEnv", ".env"]);

    repo.wtm()
        .env("GIT_CONFIG_GLOBAL", &global_cfg)
        .args(["add", "copied"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(repo.default_worktree_path("copied").join(".env")).unwrap(),
        "SECRET=1\n"
    );
}
