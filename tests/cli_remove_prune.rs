//! Safety and cleanup coverage: dirty-worktree refusal, --force,
//! --with-branch, main-worktree refusal, missing-directory handling, and
//! prune (--dry-run, --merged, protected branches).

mod common;

use std::path::Path;

use common::{canon, find_entry, stdout_str, TestRepo};
use predicates::prelude::*;

#[test]
fn remove_refuses_dirty_worktree_without_force() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "feature-x"]).assert().success();
    let wt = canon(&repo.default_worktree_path("feature-x"));

    // An untracked file makes the worktree dirty.
    std::fs::write(wt.join("untracked.txt"), "dirty\n").unwrap();

    repo.wtm()
        .args(["remove", "feature-x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--force"));
    assert!(wt.is_dir(), "dirty worktree must survive a refused remove");

    repo.wtm()
        .args(["remove", "feature-x", "--force"])
        .assert()
        .success();
    assert!(!wt.exists(), "--force must remove the dirty worktree");
}

#[test]
fn remove_keeps_branch_unless_with_branch() {
    let repo = TestRepo::new();

    repo.wtm().args(["add", "keeper"]).assert().success();
    repo.wtm().args(["remove", "keeper"]).assert().success();
    assert!(
        repo.branch_exists("keeper"),
        "the branch must survive a plain remove"
    );

    repo.wtm().args(["add", "goner"]).assert().success();
    repo.wtm()
        .args(["remove", "goner", "--with-branch"])
        .assert()
        .success();
    assert!(
        !repo.branch_exists("goner"),
        "--with-branch must delete the branch after removal"
    );
}

#[test]
fn remove_with_branch_refuses_protected_branch_before_removal() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "develop"]).assert().success();
    let wt = canon(&repo.default_worktree_path("develop"));

    repo.wtm()
        .args(["remove", "develop", "--with-branch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is protected"));

    assert!(
        wt.is_dir(),
        "a protected branch refusal must leave the worktree in place"
    );
    assert!(
        repo.branch_exists("develop"),
        "a protected branch refusal must leave the branch in place"
    );
}

#[test]
fn remove_refuses_main_worktree() {
    let repo = TestRepo::new();
    // Run from an unrelated cwd so the "you are standing in it" rule cannot
    // fire first — this isolates the main-worktree refusal.
    let elsewhere = repo.base().join("unrelated");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let root_str = repo.root().to_str().unwrap().to_string();

    repo.wtm_in(&elsewhere)
        .args(["-C", &root_str, "remove", "main"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("main worktree"));
    assert!(
        repo.root().join(".git").exists(),
        "the main worktree must be untouched"
    );
}

#[test]
fn missing_dir_listed_then_pruned() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "vanish"]).assert().success();
    let wt = canon(&repo.default_worktree_path("vanish"));

    // Simulate an rm -rf'd worktree: registry entry remains, dir is gone.
    std::fs::remove_dir_all(&wt).unwrap();

    let items = repo.list_json(&[]);
    let entry = find_entry(&items, "vanish")
        .expect("registry entry must still be listed after its directory is deleted");
    assert_eq!(entry["is_missing"], true);

    // Dry run previews the candidate without touching the registry.
    repo.wtm()
        .args(["prune", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("vanish"));
    assert!(
        repo.registry_porcelain().contains("vanish"),
        "--dry-run must not modify the registry"
    );

    // Real prune cleans the registry entry.
    repo.wtm().args(["prune"]).assert().success();
    assert!(
        !repo.registry_porcelain().contains("vanish"),
        "prune must drop the stale registry entry"
    );
}

#[test]
fn prune_merged_removes_worktree_and_branch() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "merged-feat"]).assert().success();
    let wt = canon(&repo.default_worktree_path("merged-feat"));

    // Do real work on the branch, then merge it into main.
    repo.commit_file_in(&wt, "feature.txt", "feature work\n");
    repo.git(
        repo.root(),
        &["merge", "--no-ff", "-m", "merge merged-feat", "merged-feat"],
    );

    // Dry run lists it but removes nothing.
    repo.wtm()
        .args(["prune", "--merged", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("merged-feat"));
    assert!(wt.is_dir(), "--dry-run must not remove the worktree");
    assert!(repo.branch_exists("merged-feat"));

    // Real prune removes the worktree AND deletes the merged branch.
    repo.wtm().args(["prune", "--merged"]).assert().success();
    assert!(!wt.exists(), "merged worktree must be pruned");
    assert!(
        !repo.branch_exists("merged-feat"),
        "pruning a merged worktree must delete its branch"
    );
}

#[test]
fn prune_refuses_the_worktree_that_contains_cwd() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "standing-in"]).assert().success();
    let wt = canon(&repo.default_worktree_path("standing-in"));

    repo.git(
        repo.root(),
        &["merge", "--no-ff", "-m", "merge standing-in", "standing-in"],
    );

    repo.wtm_in(&wt)
        .args(["prune", "--merged"])
        .assert()
        .success()
        .stderr(predicate::str::contains("current directory"));
    assert!(
        wt.is_dir(),
        "prune must not delete the worktree that contains cwd"
    );
    assert!(
        repo.branch_exists("standing-in"),
        "the branch must survive when the worktree is skipped"
    );

    // --dry-run must apply the same exclusion: the worktree containing cwd
    // never even appears in the would-prune list.
    repo.wtm_in(&wt)
        .args(["prune", "--merged", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("standing-in").not())
        .stderr(predicate::str::contains("current directory"));
}

#[test]
fn remove_refuses_the_worktree_that_contains_cwd() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "standing-in"]).assert().success();
    let wt = canon(&repo.default_worktree_path("standing-in"));

    repo.wtm_in(&wt)
        .args(["remove", "standing-in"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("current directory"));
    assert!(
        wt.is_dir(),
        "CLI remove must not delete the worktree that contains cwd"
    );
}

#[test]
fn prune_merged_never_touches_protected_branches() {
    let repo = TestRepo::new();
    // "develop" is in the default protected_branches list.
    repo.wtm().args(["add", "develop"]).assert().success();
    let wt = canon(&repo.default_worktree_path("develop"));

    repo.commit_file_in(&wt, "dev.txt", "dev work\n");
    repo.git(
        repo.root(),
        &["merge", "--no-ff", "-m", "merge develop", "develop"],
    );

    repo.wtm().args(["prune", "--merged"]).assert().success();
    assert!(
        wt.is_dir(),
        "a protected branch's worktree must never be pruned"
    );
    assert!(
        repo.branch_exists("develop"),
        "a protected branch must never be deleted"
    );
}

#[test]
fn invalid_configured_base_fails_list_add_and_prune() {
    let repo = TestRepo::new();
    repo.write_repo_config("default_base = \"no/such/ref\"\n");

    for args in [
        vec!["list"],
        vec!["add", "must-not-exist"],
        vec!["prune", "--merged"],
    ] {
        repo.wtm().args(args).assert().failure().stderr(
            predicate::str::contains("no/such/ref")
                .and(predicate::str::contains("does not resolve")),
        );
    }
    assert!(!repo.branch_exists("must-not-exist"));
}

#[test]
fn add_rejects_non_commit_base_objects() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["add", "tree-base", "--from", "HEAD^{tree}"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("does not resolve to a commit"));
    assert!(!repo.branch_exists("tree-base"));
}

#[test]
fn prune_continues_after_candidate_failure() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "locked-merged"]).assert().success();
    repo.wtm().args(["add", "later-merged"]).assert().success();
    let locked = canon(&repo.default_worktree_path("locked-merged"));
    let later = canon(&repo.default_worktree_path("later-merged"));

    repo.git(repo.root(), &["worktree", "lock", locked.to_str().unwrap()]);

    repo.wtm()
        .args(["prune", "--merged"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("locked-merged").and(predicate::str::contains("failure")));

    assert!(locked.exists(), "locked failing candidate must remain");
    assert!(
        !later.exists(),
        "later independent candidate must still be pruned"
    );
    assert!(!repo.branch_exists("later-merged"));
}

#[test]
fn prune_detached_dry_run_lists_detached_only_with_flag() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "--detach"]).assert().success();

    let without = repo
        .wtm()
        .args(["prune", "--json", "--dry-run"])
        .assert()
        .success();
    let without: serde_json::Value = serde_json::from_str(&stdout_str(&without)).unwrap();
    assert!(
        without["candidates"].as_array().unwrap().is_empty(),
        "detached leftovers are not pruned without --detached, got {without}"
    );

    let with = repo
        .wtm()
        .args(["prune", "--json", "--detached", "--dry-run"])
        .assert()
        .success();
    let with: serde_json::Value = serde_json::from_str(&stdout_str(&with)).unwrap();
    assert_eq!(with["removed"], 0);
    assert!(
        !with["candidates"].as_array().unwrap().is_empty(),
        "--detached dry-run must name the leftover, got {with}"
    );
}

#[test]
fn prune_merged_uses_origin_main_when_default_base_unset() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "feature"]).assert().success();
    let wt = repo.default_worktree_path("feature");
    repo.commit_file_in(&wt, "feat.txt", "landed on origin\n");
    let feature_tip = repo.rev_parse(&wt, "HEAD");
    repo.git(
        repo.root(),
        &["update-ref", "refs/remotes/origin/main", &feature_tip],
    );

    let assert = repo
        .wtm()
        .args(["prune", "--merged", "--json", "--dry-run"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).unwrap();
    let candidates = v["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(
        candidates.contains(&"feature"),
        "feature is merged into origin/main even though local main is behind, got {candidates:?}"
    );
}

#[test]
fn remove_refuses_locked_worktree_even_with_force() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "locked-wt"]).assert().success();
    let wt = canon(&repo.default_worktree_path("locked-wt"));
    repo.git(
        repo.root(),
        &[
            "worktree",
            "lock",
            wt.to_str().unwrap(),
            "--reason",
            "do-not-delete",
        ],
    );

    repo.wtm()
        .args(["remove", "locked-wt", "--force"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("locked").and(predicate::str::contains("do-not-delete")));
    assert!(
        wt.is_dir(),
        "locked worktree must survive single --force removal"
    );
}

#[test]
fn remove_with_branch_cleans_branch_config_section() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "cfg-branch"]).assert().success();
    repo.git(
        repo.root(),
        &["config", "branch.cfg-branch.description", "temp branch"],
    );

    repo.wtm()
        .args(["remove", "cfg-branch", "--with-branch"])
        .assert()
        .success();
    assert!(!repo.branch_exists("cfg-branch"));
    let cfg = std::fs::read_to_string(repo.root().join(".git/config")).unwrap();
    assert!(
        !cfg.contains("[branch \"cfg-branch\"]") && !cfg.contains("temp branch"),
        "branch config section must be removed on --with-branch:\n{cfg}"
    );
}

/// Mark `path` read-only: mode bits on Unix, the read-only attribute on Windows.
fn set_read_only(path: &Path, is_dir: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if is_dir { 0o555 } else { 0o444 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(windows)]
    {
        let _ = is_dir;
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}

#[test]
fn remove_handles_readonly_files_and_dirs_with_force() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "ro-wt"]).assert().success();
    let wt = canon(&repo.default_worktree_path("ro-wt"));
    let nested = wt.join("ro_dir").join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    let file = nested.join("readonly.txt");
    std::fs::write(&file, "locked content\n").unwrap();
    set_read_only(&file, false);
    set_read_only(&nested, true);
    set_read_only(&wt.join("ro_dir"), true);

    repo.wtm()
        .args(["remove", "ro-wt", "--force"])
        .assert()
        .success();
    assert!(
        !wt.exists(),
        "worktree with read-only files must be removed"
    );
}

/// A repository shared with WSL has registry entries with Linux paths. Windows
/// cannot see those worktrees, so nothing may treat them as missing.
#[cfg(windows)]
mod entries_from_linux {
    use super::common::{find_entry, stdout_str, TestRepo};
    use std::fs;
    use std::path::PathBuf;

    const LINUX_PATH: &str = "/home/me/wt-linux";

    /// A repo with one worktree registered from Linux (detached when asked)
    /// and one whose directory is really gone. Returns both admin directories.
    fn fixture(detached: bool) -> (TestRepo, PathBuf, PathBuf) {
        let repo = TestRepo::new();
        for name in ["wt-linux", "wt-gone"] {
            let path = repo.base().join(name);
            repo.add_worktree_raw(name, &path);
            if detached && name == "wt-linux" {
                repo.git(&path, &["checkout", "--detach"]);
            }
            fs::remove_dir_all(&path).unwrap();
        }
        let admin = repo.root().join(".git").join("worktrees");
        let linux = admin.join("wt-linux");
        fs::write(linux.join("gitdir"), format!("{LINUX_PATH}/.git\n")).unwrap();
        (repo, linux, admin.join("wt-gone"))
    }

    #[test]
    fn list_shows_them_as_locked_with_their_linux_path() {
        let (repo, _, _) = fixture(false);
        for extra in [&[][..], &["--fast"][..]] {
            let items = repo.list_json(extra);
            let entry = find_entry(&items, "wt-linux").unwrap();
            assert_eq!(entry["path"], LINUX_PATH);
            assert_eq!(entry["is_missing"], false);
            assert_eq!(entry["is_prunable"], false);
            assert_eq!(entry["is_locked"], true);
            assert_eq!(entry["lock_reason"], "created on Linux or WSL");
            assert_eq!(find_entry(&items, "wt-gone").unwrap()["is_missing"], true);
        }
    }

    #[test]
    fn prune_keeps_them_and_still_removes_missing_entries() {
        for detached in [false, true] {
            let (repo, linux, gone) = fixture(detached);
            let dry = repo
                .wtm()
                .args([
                    "prune",
                    "--merged",
                    "--gone",
                    "--detached",
                    "--json",
                    "--dry-run",
                ])
                .assert()
                .success();
            let dry: serde_json::Value = serde_json::from_str(&stdout_str(&dry)).unwrap();
            assert_eq!(dry["candidates"], serde_json::json!(["wt-gone"]));

            repo.wtm()
                .args(["prune", "--merged", "--gone", "--detached", "--force"])
                .assert()
                .success();
            assert!(!gone.exists());
            assert!(linux.join("HEAD").is_file(), "detached={detached}");

            // With nothing left to prune, the final tidy-up must keep it too.
            repo.wtm().arg("prune").assert().success();
            assert!(linux.join("HEAD").is_file(), "detached={detached}");
        }
    }

    /// This setting makes wtm hand the tidy-up to `git worktree prune`, which
    /// would drop the entry.
    #[test]
    fn prune_keeps_them_when_git_prune_expiry_is_configured() {
        let (repo, linux, _) = fixture(false);
        repo.git(repo.root(), &["config", "gc.worktreePruneExpire", "now"]);
        repo.wtm().arg("prune").assert().success();
        repo.wtm().args(["prune", "--force"]).assert().success();
        assert!(linux.join("HEAD").is_file());
    }

    /// `open --with` must not run the command in an unrelated `C:\home\...`.
    #[test]
    fn open_and_switch_refuse_them_but_path_prints_them() {
        let (repo, _, _) = fixture(false);
        for args in [
            &["open", "wt-linux", "--with", "echo ran"][..],
            &["open", "wt-linux"][..],
            &["switch", "wt-linux"][..],
        ] {
            repo.wtm()
                .args(args)
                .env("EDITOR", "true")
                .assert()
                .failure()
                .stdout("")
                .stderr(predicates::str::contains("created on Linux or WSL"));
        }
        let path = repo.wtm().args(["path", "wt-linux"]).assert().success();
        assert_eq!(stdout_str(&path).trim(), LINUX_PATH);
    }

    #[test]
    fn remove_refuses_them_even_with_force() {
        let (repo, linux, _) = fixture(false);
        for args in [
            &["remove", "wt-linux"][..],
            &["remove", "wt-linux", "--force"][..],
            &["remove", "wt-linux", "--with-branch", "--force"][..],
        ] {
            repo.wtm()
                .args(args)
                .assert()
                .failure()
                .stderr(predicates::str::contains("created on Linux or WSL"))
                .stderr(predicates::str::contains(LINUX_PATH));
        }
        assert!(linux.join("HEAD").is_file());
        assert!(repo.branch_exists("wt-linux"));
    }

    #[test]
    fn list_table_shows_locked_and_not_unavailable() {
        let (repo, _, _) = fixture(false);
        let out = repo.wtm().arg("list").assert().success();
        let table = stdout_str(&out);
        let row = table
            .lines()
            .find(|line| line.contains("wt-linux"))
            .unwrap_or_else(|| panic!("wt-linux row missing from table:\n{table}"));
        assert!(row.contains("locked"), "expected locked in row: {row}");
        assert!(
            !row.contains("unavailable"),
            "foreign row must not say unavailable: {row}"
        );
    }

    #[test]
    fn prune_merged_keeps_foreign_even_when_drive_relative_repo_exists() {
        let (repo, linux, gone) = fixture(false);
        // Create an unrelated Windows repo at a path whose drive-stripped
        // spelling matches the foreign worktree's `gitdir`.
        let other = repo.base().join("other-repo");
        fs::create_dir(&other).unwrap();
        repo.git(&other, &["init", "-b", "main"]);
        let other_canon = wtm::platform::canonicalize(&other).unwrap();
        let other_s = other_canon.to_string_lossy();
        let foreign_other = other_s.get(2..).unwrap().replace('\\', "/");
        fs::write(linux.join("gitdir"), format!("{foreign_other}/.git\n")).unwrap();

        let dry = repo
            .wtm()
            .args(["prune", "--merged", "--gone", "--json", "--dry-run"])
            .assert()
            .success();
        let dry: serde_json::Value = serde_json::from_str(&stdout_str(&dry)).unwrap();
        assert_eq!(dry["candidates"], serde_json::json!(["wt-gone"]));

        repo.wtm()
            .args(["prune", "--merged", "--gone"])
            .assert()
            .success();
        assert!(!gone.exists());
        assert!(linux.join("HEAD").is_file());
        assert!(repo.branch_exists("wt-linux"));
    }

    #[test]
    fn prune_keeps_triple_slash_and_escaping_relative_gitdir_entries() {
        let (repo, linux, gone) = fixture(false);
        let wt_rel = repo.base().join("wt-rel");
        repo.add_worktree_raw("wt-rel", &wt_rel);
        fs::remove_dir_all(&wt_rel).unwrap();
        let admin_rel = repo.root().join(".git").join("worktrees").join("wt-rel");

        fs::write(linux.join("gitdir"), "///home/me/wt-linux/.git\n").unwrap();
        let ups = "../".repeat(admin_rel.components().count() + 2);
        fs::write(
            admin_rel.join("gitdir"),
            format!("{ups}home/me/wt-rel/.git\n"),
        )
        .unwrap();

        repo.wtm()
            .args(["prune", "--merged", "--gone", "--detached", "--force"])
            .assert()
            .success();
        assert!(!gone.exists());
        assert!(linux.join("HEAD").is_file());
        assert!(admin_rel.join("HEAD").is_file());

        // Also protected when gc.worktreePruneExpire forces the git fallback check.
        repo.git(repo.root(), &["config", "gc.worktreePruneExpire", "now"]);
        repo.wtm().arg("prune").assert().success();
        assert!(linux.join("HEAD").is_file());
        assert!(admin_rel.join("HEAD").is_file());
    }
}
