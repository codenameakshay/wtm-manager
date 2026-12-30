//! `wtm host` — saved remote hosts, and scan/rm/prune over a fake `ssh` that
//! runs the piped script locally, so the "remote" host is the local machine.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{stdout_str, TestRepo};
use predicates::prelude::*;

/// `path` in the form the POSIX shell uses (`/c/…` on Windows). Remote paths
/// (roots, `host rm` arguments, the scripts' output) are always in that form.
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

/// A `wtm` command whose fake host runs the scripts with a POSIX-style git.
fn wtm_posix(repo: &TestRepo) -> assert_cmd::Command {
    let mut cmd = repo.wtm();
    if let Some((name, value)) = posix_git_env() {
        cmd.env(name, value);
    }
    cmd
}

/// The environment that gives the fake hosts' `sh` a POSIX-style `git`, or
/// nothing on Unix. Git on Windows prints `C:/…` where a POSIX host prints
/// `/…`; the scripts compare the two (see `remote.rs`). An exported function
/// reaches the `sh` that the fake-ssh launcher starts.
fn posix_git_env() -> Option<(String, String)> {
    #[cfg(windows)]
    {
        static FUNCTION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let function = FUNCTION.get_or_init(|| {
            let real = wtm::platform::shell()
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

fn host_add(
    repo: &TestRepo,
    ssh: &Path,
    destination: &str,
    roots: &[&Path],
) -> assert_cmd::assert::Assert {
    let mut cmd = wtm_posix(repo);
    cmd.env("WTM_SSH", ssh);
    cmd.args(["host", "add", "vps", destination]);
    for root in roots {
        cmd.arg("--root").arg(posix(root));
    }
    cmd.assert()
}

fn host_list_json(repo: &TestRepo, ssh: &Path) -> serde_json::Value {
    let assert = wtm_posix(repo)
        .env("WTM_SSH", ssh)
        .args(["host", "list", "--json"])
        .assert()
        .success();
    serde_json::from_str(&stdout_str(&assert)).expect("valid JSON")
}

#[test]
fn host_add_list_forget_round_trip() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());

    let base = repo.base().to_path_buf();
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "add", "vps", "ubuntu@example.com"])
        .arg("--root")
        .arg(posix(&base.join("code")))
        .arg("--root")
        .arg(posix(&base.join("work")))
        .assert()
        .success();

    let list = host_list_json(&repo, &ssh);
    let arr = list.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "vps");
    assert_eq!(arr[0]["destination"], "ubuntu@example.com");
    assert_eq!(
        arr[0]["roots"],
        serde_json::json!([
            posix(&base.join("code")).to_string_lossy(),
            posix(&base.join("work")).to_string_lossy(),
        ])
    );

    host_add(&repo, &ssh, "ubuntu@other.example.com", &[]).success();
    let list = host_list_json(&repo, &ssh);
    let arr = list.as_array().expect("array");
    assert_eq!(arr.len(), 1, "re-adding must replace, not duplicate");
    assert_eq!(arr[0]["destination"], "ubuntu@other.example.com");

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "forget", "vps"])
        .assert()
        .success();
    assert_eq!(host_list_json(&repo, &ssh), serde_json::json!([]));

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "forget", "vps"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no host named 'vps'"));
}

#[test]
fn host_add_rejects_bad_destination() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "add", "vps", "--", "-oProxyCommand=evil"])
        .assert()
        .failure();

    assert_eq!(host_list_json(&repo, &ssh), serde_json::json!([]));
}

#[test]
fn host_scan_json_lists_repo_worktrees_and_sizes() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo)
        .args(["add", "feature-a"])
        .assert()
        .success();
    wtm_posix(&repo)
        .args(["add", "feature-b"])
        .assert()
        .success();

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps", "--json"])
        .assert()
        .success();
    let repos: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    let arr = repos.as_array().expect("array of repos");
    assert_eq!(arr.len(), 1);
    let repo_obj = &arr[0];
    assert_eq!(repo_obj["name"], "repo");
    assert_eq!(
        PathBuf::from(repo_obj["path"].as_str().expect("path")),
        posix(repo.root())
    );

    let worktrees = repo_obj["worktrees"].as_array().expect("worktrees array");
    assert_eq!(worktrees.len(), 3);
    assert_eq!(worktrees[0]["is_main"], true, "main worktree listed first");

    let mut branches: Vec<String> = worktrees
        .iter()
        .map(|w| w["branch"].as_str().expect("branch").to_string())
        .collect();
    branches.sort();
    assert_eq!(branches, ["feature-a", "feature-b", "main"]);

    for w in worktrees {
        if w["is_missing"] == serde_json::json!(false) {
            let size = w["size_bytes"].as_u64().expect("numeric size_bytes");
            assert!(size > 0, "expected a positive size, got {w}");
        }
    }
}

#[test]
fn host_scan_no_size_omits_sizes_and_text_table_shows_repo() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo)
        .args(["add", "feature-a"])
        .assert()
        .success();

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps", "--no-size", "--json"])
        .assert()
        .success();
    let repos: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    for repo_obj in repos.as_array().expect("array") {
        for w in repo_obj["worktrees"].as_array().expect("worktrees") {
            assert!(w["size_bytes"].is_null(), "expected null size, got {w}");
        }
    }

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps"])
        .assert()
        .success();
    let stdout = stdout_str(&assert);
    assert!(stdout.contains("repo"), "{stdout}");
    assert!(stdout.contains("feature-a"), "{stdout}");
    assert!(stdout.contains("main"), "{stdout}");
}

#[test]
fn host_rm_removes_worktree_and_branch() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo)
        .args(["add", "feature-a"])
        .assert()
        .success();
    let path = repo.default_worktree_path("feature-a");

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .arg("host")
        .arg("rm")
        .arg("vps")
        .arg(posix(&path))
        .arg("--with-branch")
        .arg("--json")
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["ok"], true);
    assert_eq!(v["branch_deleted"], true);

    assert!(!path.exists());
    assert!(repo
        .git(repo.root(), &["branch", "--list", "feature-a"])
        .trim()
        .is_empty());
}

#[test]
fn host_rm_with_branch_refuses_the_only_copy_of_a_commit() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo).args(["add", "wip"]).assert().success();
    let path = repo.default_worktree_path("wip");
    repo.commit_file_in(&path, "wip.txt", "wip\n");
    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();
    let rm = |flags: &[&str]| {
        wtm_posix(&repo)
            .env("WTM_SSH", &ssh)
            .args(["host", "rm", "vps"])
            .arg(posix(&path))
            .arg("--with-branch")
            .args(flags)
            .assert()
    };

    rm(&[])
        .failure()
        .stderr(predicate::str::contains("exist nowhere else"));
    // A repo config sends the request down another path on the host.
    repo.write_repo_config("[prune]\nprotected_branches = [\"main\"]\n");
    rm(&[])
        .failure()
        .stderr(predicate::str::contains("exist nowhere else"));
    assert!(path.is_dir() && repo.branch_exists("wip"));

    rm(&["--force"]).success();
    assert!(!path.exists() && !repo.branch_exists("wip"));
}

#[test]
fn host_rm_refuses_dirty_without_force() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo)
        .args(["add", "feature-a"])
        .assert()
        .success();
    let path = repo.default_worktree_path("feature-a");
    fs::write(path.join("scratch.txt"), "x").expect("write scratch file");

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .arg("host")
        .arg("rm")
        .arg("vps")
        .arg(posix(&path))
        .assert()
        .failure();
    assert!(path.exists());

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .arg("host")
        .arg("rm")
        .arg("vps")
        .arg(posix(&path))
        .arg("--force")
        .assert()
        .success();
    assert!(!path.exists());
}

#[test]
fn host_rm_refuses_main_worktree() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .arg("host")
        .arg("rm")
        .arg("vps")
        .arg(posix(repo.root()))
        .assert()
        .failure()
        .stderr(predicate::str::contains("main worktree"));
}

#[test]
fn host_rm_with_branch_refuses_protected_branch() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();
    wtm_posix(&repo).args(["add", "develop"]).assert().success();
    let path = repo.default_worktree_path("develop");

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&path))
        .arg("--with-branch")
        .assert()
        .failure()
        .stderr(predicate::str::contains("branch 'develop' is protected"));
    assert!(path.exists());
}

#[test]
fn host_rm_with_branch_respects_repo_protected_branches() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo).args(["add", "keep"]).assert().success();
    let keep_path = repo.default_worktree_path("keep");

    repo.write_repo_config("[prune]\nprotected_branches = [\"main\", \"keep\"]\n");

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&keep_path))
        .arg("--with-branch")
        .assert()
        .failure()
        .stderr(predicate::str::contains("branch 'keep' is protected"));
    assert!(keep_path.exists());
}

#[test]
fn host_scan_lists_past_an_invalid_repo_config_but_prune_stops() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    repo.write_repo_config("not toml [[[");

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"name\": \"repo\""))
        .stderr(predicate::str::contains(".worktree.toml line 1"));

    let wt = repo.default_worktree_path("feat");
    repo.git(
        repo.root(),
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--merged"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("nothing was deleted"));
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps", "--with-branch"])
        .arg(posix(&common::canon(&wt)))
        .assert()
        .failure()
        .stderr(predicate::str::contains("nothing was deleted"));
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&common::canon(&wt)))
        .assert()
        .failure()
        .stderr(predicate::str::contains("nothing was deleted"));
    assert!(wt.is_dir());

    // Also when the worktree directory is already missing on disk.
    let vanished = repo.default_worktree_path("vanished");
    repo.git(
        repo.root(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "vanished",
            vanished.to_str().unwrap(),
        ],
    );
    let vanished_canon = common::canon(&vanished);
    fs::remove_dir_all(&vanished).unwrap();
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&vanished_canon))
        .assert()
        .failure()
        .stderr(predicate::str::contains("nothing was deleted"));

    // Also when the local global config hides protected branches (even in a
    // repo with no `.worktree.toml`).
    repo.write_repo_config("");
    fs::remove_file(repo.root().join(".worktree.toml")).unwrap();
    fs::write(
        repo.base().join("wtm-config").join("config.toml"),
        "[prune]\nprotected_branch = [\"feat\"]\n",
    )
    .unwrap();
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&common::canon(&wt)))
        .assert()
        .failure()
        .stderr(predicate::str::contains("nothing was deleted"));
    assert!(wt.is_dir());
}

#[test]
fn host_add_tests_the_connection_and_saves_even_when_it_fails() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    host_add(&repo, &ssh, "ubuntu@example.com", &[])
        .success()
        .stderr(predicate::str::contains("connected"));

    let failing = repo.base().join("failing-ssh");
    common::write_executable_script(
        &failing,
        "#!/bin/sh\necho 'ubuntu@new.example.com: Permission denied (publickey,password).' >&2\nexit 255\n",
    );
    host_add(&repo, &failing, "ubuntu@new.example.com", &[])
        .success()
        .stderr(
            predicate::str::contains("vps is saved, but wtm can't use it yet")
                .and(predicate::str::contains("Permission denied"))
                .and(predicate::str::contains(
                    "ssh-copy-id ubuntu@new.example.com",
                ))
                .and(predicate::str::contains("wtm host scan vps")),
        );
    let list = host_list_json(&repo, &ssh);
    assert_eq!(list[0]["destination"], "ubuntu@new.example.com");
}

#[test]
fn host_add_warns_about_locally_expanded_root() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    #[cfg(windows)]
    let home = directories::BaseDirs::new()
        .unwrap()
        .home_dir()
        .to_path_buf();
    #[cfg(not(windows))]
    let home = repo.base().join("home");
    let root = home.join("projects");

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "add", "vps", "x"])
        .arg("--root")
        .arg(&root)
        .assert()
        .success()
        .stderr(predicate::str::contains("quote it: --root '~/projects'"));
}

#[test]
fn host_prune_merged_dry_run_then_prune() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo)
        .args(["add", "feature-a"])
        .assert()
        .success();
    wtm_posix(&repo)
        .args(["add", "feature-b"])
        .assert()
        .success();
    let path_a = repo.default_worktree_path("feature-a");
    let path_b = repo.default_worktree_path("feature-b");
    repo.commit_and_merge(&path_a);
    repo.commit_file_in(&path_b, "b.txt", "b");

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--merged", "--dry-run", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    let candidates: Vec<String> = v["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .map(|c| c.as_str().expect("string").to_string())
        .collect();
    assert_eq!(candidates, ["feature-a"]);
    assert_eq!(v["removed"], 0);
    assert!(v["reclaimable_bytes"].as_u64().expect("numeric") > 0, "{v}");
    assert!(path_a.exists());

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--merged", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["removed"], 1, "{v}");
    assert!(!path_a.exists());
    assert!(repo
        .git(repo.root(), &["branch", "--list", "feature-a"])
        .trim()
        .is_empty());
    assert!(path_b.exists());
}

#[test]
fn host_prune_respects_repo_protected_branches() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo).args(["add", "keep"]).assert().success();
    wtm_posix(&repo).args(["add", "drop"]).assert().success();
    let keep_path = repo.default_worktree_path("keep");
    let drop_path = repo.default_worktree_path("drop");
    repo.commit_and_merge(&keep_path);
    repo.commit_and_merge(&drop_path);

    repo.write_repo_config("[prune]\nprotected_branches = [\"main\", \"keep\"]\n");

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--merged", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    let candidates: Vec<String> = v["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .map(|c| c.as_str().expect("string").to_string())
        .collect();
    assert_eq!(candidates, ["drop"]);
    assert_eq!(v["removed"], 1, "{v}");
    assert!(keep_path.exists());
    assert!(!drop_path.exists());
}

#[test]
fn host_unknown_name_errors() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "nope"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no host named 'nope'"));
}

#[test]
fn host_ssh_connection_failure_is_reported_without_login_hint() {
    let repo = TestRepo::new();
    let ssh = repo.base().join("fake-ssh-fail");
    common::write_executable_script(
        &ssh,
        "#!/bin/sh\necho 'ssh: connect to host x port 22: Connection refused' >&2\nexit 255\n",
    );

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "add", "vps", "ubuntu@example.com"])
        .assert()
        .success();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Connection refused"))
        .stderr(predicate::str::contains("ssh-copy-id").not());
}

#[test]
fn host_ssh_login_failure_explains_the_key_login() {
    let repo = TestRepo::new();
    let ssh = repo.base().join("fake-ssh-denied");
    common::write_executable_script(
        &ssh,
        "#!/bin/sh\necho 'ubuntu@example.com: Permission denied (publickey).' >&2\nexit 255\n",
    );
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "add", "vps", "ubuntu@example.com"])
        .assert()
        .success();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Permission denied (publickey)."))
        .stderr(predicate::str::contains("ssh-copy-id ubuntu@example.com"));
}

#[test]
fn host_ssh_ignores_configured_port_forwards() {
    let repo = TestRepo::new();
    let args_file = repo.base().join("ssh-args");
    let ssh = repo.base().join("fake-ssh-forward");
    common::write_executable_script(
        &ssh,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncase \" $* \" in\n  *' ClearAllForwardings=yes '*) exec sh -s ;;\nesac\necho 'Error: remote port forwarding failed for listen port 8317' >&2\nexit 255\n",
            posix(&args_file).display()
        ),
    );
    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps", "--no-size", "--json"])
        .assert()
        .success();

    let args = std::fs::read_to_string(&args_file).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert!(args.contains(&"ClearAllForwardings=yes"), "{args:?}");
    assert!(args.contains(&"-a") && args.contains(&"-x"), "{args:?}");
    let dash_dash = args.iter().position(|a| *a == "--").unwrap();
    assert_eq!(&args[dash_dash + 1..], ["ubuntu@example.com", "sh -s"]);
}

#[test]
fn host_rm_targeted_uses_one_ssh_call_and_handles_detached_missing_and_override() {
    let repo = TestRepo::new();
    let count_file = repo.base().join("ssh-count");
    let ssh = repo.base().join("fake-ssh-count");
    common::write_executable_script(
        &ssh,
        &format!(
            "#!/bin/sh\necho 1 >> '{}'\nexec sh -s\n",
            posix(&count_file).display()
        ),
    );

    // Plant an unrelated broken repo in the same host root: a full-VPS scan
    // would fail parsing its `.worktree.toml`, proving targeted `host rm`
    // never scans unrelated repos.
    let broken_repo = repo.base().join("other-broken");
    fs::create_dir_all(&broken_repo).unwrap();
    repo.git(&broken_repo, &["init", "-b", "main"]);
    repo.commit_file_in(&broken_repo, "a.txt", "a\n");
    fs::write(broken_repo.join(".worktree.toml"), "not valid toml [[[").unwrap();

    wtm_posix(&repo).args(["add", "feat-1"]).assert().success();
    wtm_posix(&repo)
        .args(["add", "--detach", "det-1"])
        .assert()
        .success();
    let feat_path = repo.default_worktree_path("feat-1");
    let det_path = repo.default_worktree_path("det-1");

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();
    fs::remove_file(&count_file).unwrap();

    // 1) Targeted removal with --with-branch on repo without .worktree.toml -> 1 SSH RTT
    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&feat_path))
        .args(["--with-branch", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["ok"], true);
    assert_eq!(v["branch"], "feat-1");
    assert_eq!(v["branch_deleted"], true);
    let calls = fs::read_to_string(&count_file).unwrap().lines().count();
    assert_eq!(
        calls, 1,
        "targeted host rm must use 1 SSH call, got {calls}"
    );
    assert!(!feat_path.exists());

    // 2) Targeted removal of detached worktree with --with-branch -> 1 SSH RTT
    fs::remove_file(&count_file).unwrap();
    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&det_path))
        .args(["--with-branch", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["ok"], true);
    assert!(v["branch"].is_null(), "{v}");
    assert_eq!(v["branch_deleted"], false);
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);
    assert!(!det_path.exists());

    // 3) Repo `.worktree.toml` that unprotects `develop` (overriding global defaults)
    wtm_posix(&repo).args(["add", "develop"]).assert().success();
    let dev_path = repo.default_worktree_path("develop");
    repo.write_repo_config("[prune]\nprotected_branches = [\"main\"]\n");
    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&dev_path))
        .args(["--with-branch", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["branch_deleted"], true);
    assert!(!dev_path.exists());

    // 4) Missing directory fallback (remove broken repo first so light scan of root succeeds)
    fs::remove_dir_all(&broken_repo).unwrap();
    wtm_posix(&repo)
        .args(["add", "vanished"])
        .assert()
        .success();
    let vanished_path = repo.default_worktree_path("vanished");
    fs::remove_dir_all(&vanished_path).unwrap();
    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps"])
        .arg(posix(&vanished_path))
        .args(["--with-branch", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["ok"], true);
    assert_eq!(v["branch_deleted"], true);
}

#[test]
fn host_prune_in_repo_scans_only_that_repo() {
    let repo = TestRepo::new();
    let ssh = common::write_fake_ssh(repo.base());
    wtm_posix(&repo)
        .args(["add", "merged-br"])
        .assert()
        .success();
    let merged_path = repo.default_worktree_path("merged-br");
    repo.commit_and_merge(&merged_path);

    // Another repo under the same host root has broken config; `--in` must ignore it.
    let other = repo.base().join("other-repo");
    fs::create_dir_all(&other).unwrap();
    repo.git(&other, &["init", "-b", "main"]);
    repo.commit_file_in(&other, "a.txt", "a\n");
    fs::write(other.join(".worktree.toml"), "broken [[[").unwrap();

    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--in"])
        .arg(posix(repo.root()))
        .args(["--merged", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["removed"], 1, "{v}");
    assert!(!merged_path.exists());

    // Unknown repo path reports clearly
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--in"])
        .arg(posix(&repo.base().join("nope")))
        .arg("--merged")
        .assert()
        .failure()
        .stderr(predicate::str::contains("no repository at"));
}

#[test]
fn host_prune_multi_repo_batches_removal_into_one_ssh_round_trip() {
    let repo = TestRepo::new();
    let count_file = repo.base().join("ssh-count");
    let ssh = repo.base().join("fake-ssh-count");
    common::write_executable_script(
        &ssh,
        &format!(
            "#!/bin/sh\necho 1 >> '{}'\nexec sh -s\n",
            posix(&count_file).display()
        ),
    );

    let root = repo.base().join("vps-root");
    fs::create_dir_all(&root).unwrap();
    let mut merged_paths = Vec::new();
    let mut kept_paths = Vec::new();
    for i in 0..3 {
        let r = root.join(format!("repo-{i}"));
        fs::create_dir_all(&r).unwrap();
        repo.git(&r, &["init", "-b", "main"]);
        repo.commit_file_in(&r, "seed.txt", "seed\n");
        let m1 = root.join(format!("repo-{i}-m1"));
        let m2 = root.join(format!("repo-{i}-m2"));
        let wip = root.join(format!("repo-{i}-wip"));
        repo.git(
            &r,
            &[
                "worktree",
                "add",
                "-b",
                &format!("m1-{i}"),
                m1.to_str().unwrap(),
            ],
        );
        repo.git(
            &r,
            &[
                "worktree",
                "add",
                "-b",
                &format!("m2-{i}"),
                m2.to_str().unwrap(),
            ],
        );
        repo.git(
            &r,
            &[
                "worktree",
                "add",
                "-b",
                &format!("wip-{i}"),
                wip.to_str().unwrap(),
            ],
        );
        for (path, branch) in [(&m1, format!("m1-{i}")), (&m2, format!("m2-{i}"))] {
            repo.commit_file_in(path, &format!("{branch}.txt"), "work\n");
            repo.git(&r, &["merge", "--no-ff", "-m", "merge", &branch]);
        }
        repo.commit_file_in(&wip, "wip.txt", "wip\n");
        merged_paths.push(m1);
        merged_paths.push(m2);
        kept_paths.push(wip);
    }

    host_add(&repo, &ssh, "ubuntu@example.com", &[&root]).success();
    fs::remove_file(&count_file).unwrap();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--merged", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["removed"], 6, "{v}");

    // 1 scan + 1 single-RTT batch removal across all 3 repos = 2 SSH calls total
    let calls = fs::read_to_string(&count_file).unwrap().lines().count();
    assert_eq!(
        calls, 2,
        "expected 2 SSH calls (scan + batch rm), got {calls}"
    );

    for p in &merged_paths {
        assert!(!p.exists(), "expected {} removed", p.display());
    }
    for p in &kept_paths {
        assert!(p.exists(), "expected {} kept", p.display());
    }
}

// Windows OpenSSH has no connection sharing, so there is no ControlPath.
#[test]
#[cfg(unix)]
fn host_ssh_mux_falls_back_to_private_tmp_dir_on_long_home() {
    let repo = TestRepo::new();
    let args_file = repo.base().join("ssh-mux-args");
    let ssh = repo.base().join("fake-ssh-mux");
    common::write_executable_script(
        &ssh,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexec sh -s\n",
            posix(&args_file).display()
        ),
    );
    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();

    // TestRepo sets HOME to a tempdir without `.ssh` (and typically long path);
    // verify ControlMaster falls back to `/tmp/wtm-ssh-<euid>/%C` while keeping
    // all required security flags intact.
    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps", "--no-size", "--json"])
        .assert()
        .success();

    let raw = fs::read_to_string(&args_file).unwrap();
    let args: Vec<&str> = raw.lines().collect();
    assert!(args.contains(&"ControlMaster=auto"), "{args:?}");
    assert!(args.contains(&"ClearAllForwardings=yes"), "{args:?}");
    assert!(args.contains(&"-a") && args.contains(&"-x"), "{args:?}");
    assert!(
        args.iter()
            .any(|a| a.starts_with("ControlPath=/tmp/wtm-ssh-") && a.ends_with("/%C")),
        "expected private /tmp ControlPath fallback, got {args:?}"
    );
    let dash_dash = args.iter().position(|a| *a == "--").unwrap();
    assert_eq!(&args[dash_dash + 1..], ["ubuntu@example.com", "sh -s"]);
}

#[test]
fn host_prune_fails_cleanly_without_deleting_worktrees_when_remote_mktemp_fails() {
    let repo = TestRepo::new();
    let count_file = repo.base().join("ssh-mktemp-count");
    let ssh = repo.base().join("fake-ssh-mktemp-fail");
    // Call 1 is `scan` (runs normally); call 2 is `remove_worktrees_batch`,
    // where TMPDIR=/nonexistent forces `mktemp -d` to fail on the host.
    common::write_executable_script(
        &ssh,
        &format!(
            "#!/bin/sh\necho 1 >> '{0}'\ncalls=$(wc -l < '{0}')\nif [ \"$((calls))\" -ge 2 ]; then\n  TMPDIR=/nonexistent exec sh -s\nfi\nexec sh -s\n",
            posix(&count_file).display()
        ),
    );

    wtm_posix(&repo)
        .args(["add", "merged-safe"])
        .assert()
        .success();
    let wt_path = repo.default_worktree_path("merged-safe");
    repo.commit_and_merge(&wt_path);
    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();
    fs::remove_file(&count_file).unwrap();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "prune", "vps", "--merged", "--json"])
        .assert()
        .failure();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).expect("valid JSON");
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["removed"], 0, "{v}");
    let failures = v["failures"].as_array().expect("failures array");
    assert!(
        failures.iter().any(|f| f
            .as_str()
            .unwrap_or("")
            .contains("cannot create a temp directory on the host")),
        "expected mktemp failure message, got {v}"
    );
    assert!(
        wt_path.exists(),
        "worktree must not be deleted on mktemp failure"
    );
    assert!(repo
        .git(repo.root(), &["branch", "--list", "merged-safe"])
        .contains("merged-safe"));
}

#[test]
fn host_rm_rejects_relative_path_without_invoking_ssh() {
    let repo = TestRepo::new();
    let count_file = repo.base().join("ssh-rel-count");
    let ssh = repo.base().join("fake-ssh-rel");
    common::write_executable_script(
        &ssh,
        &format!(
            "#!/bin/sh\necho 1 >> '{}'\nexec sh -s\n",
            posix(&count_file).display()
        ),
    );

    // Create a worktree at `<fake-HOME>/wt` so a relative `wt` would resolve
    // to a real worktree if passed unchecked to remote `sh -s` in `$HOME`.
    let home_wt = repo.base().join("home").join("wt");
    repo.git(
        repo.root(),
        &["worktree", "add", "-b", "rel-wt", home_wt.to_str().unwrap()],
    );
    host_add(&repo, &ssh, "ubuntu@example.com", &[repo.base()]).success();
    fs::remove_file(&count_file).unwrap();

    wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "rm", "vps", "wt", "--with-branch"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("absolute path"));

    assert!(!count_file.exists(), "must reject relative path before ssh");
    assert!(home_wt.exists(), "worktree in $HOME must remain untouched");
    assert!(repo
        .git(repo.root(), &["branch", "--list", "rel-wt"])
        .contains("rel-wt"));
}

#[test]
fn host_missing_ssh_program_is_reported() {
    let repo = TestRepo::new();
    let ssh = repo.base().join("no-such-ssh");
    host_add(&repo, &ssh, "ubuntu@example.com", &[]).success();

    let assert = wtm_posix(&repo)
        .env("WTM_SSH", &ssh)
        .args(["host", "scan", "vps"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
    assert!(stderr.contains("could not run"), "{stderr}");
    if cfg!(windows) {
        assert!(stderr.contains("OpenSSH"), "{stderr}");
    }
}
