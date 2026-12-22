//! End-to-end CLI tests for native worktree creation (APFS CoW subtree +
//! direct ODB materialization) and safety-gate fallbacks to `git worktree add`.

mod common;

use std::fs;
use std::path::Path;

use common::{canon, stdout_str, TestRepo};

/// A path spelled for `sh`: forward slashes on Windows, unchanged elsewhere.
fn sh_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[test]
fn add_native_new_existing_detached_and_from_pass_git_fsck_and_clean_status() {
    let repo = TestRepo::new();

    // Base commit before extra files.
    let base_sha = repo.rev_parse(repo.root(), "HEAD");
    repo.git(repo.root(), &["branch", "older"]);

    // Add nested directories, executable script, symlink, and non-ASCII file.
    fs::create_dir_all(repo.root().join("src").join("nested")).unwrap();
    fs::write(repo.root().join("src").join("lib.rs"), "pub fn a() {}\n").unwrap();
    fs::write(
        repo.root().join("src").join("nested").join("café.txt"),
        "naïve\n",
    )
    .unwrap();
    let script = repo.root().join("src").join("run.sh");
    fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("lib.rs", repo.root().join("src").join("link.rs")).unwrap();
    }
    repo.git(repo.root(), &["add", "."]);
    repo.git(repo.root(), &["commit", "-m", "rich tree"]);

    // Existing unchecked-out branch.
    repo.git(repo.root(), &["branch", "existing-br"]);

    // 1. New branch at HEAD.
    repo.wtm().args(["add", "feat-new"]).assert().success();
    let wt_new = canon(&repo.default_worktree_path("feat-new"));
    assert_eq!(repo.git(&wt_new, &["status", "--porcelain"]).trim(), "");
    repo.git(&wt_new, &["fsck", "--full"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(wt_new.join("src").join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o100,
            0o100
        );
        assert_eq!(
            fs::read_link(wt_new.join("src").join("link.rs")).unwrap(),
            Path::new("lib.rs")
        );
    }
    assert_eq!(
        fs::read_to_string(wt_new.join("src").join("nested").join("café.txt")).unwrap(),
        "naïve\n"
    );

    // 2. Existing branch.
    repo.wtm().args(["add", "existing-br"]).assert().success();
    let wt_ex = canon(&repo.default_worktree_path("existing-br"));
    assert_eq!(
        repo.git(&wt_ex, &["branch", "--show-current"]).trim(),
        "existing-br"
    );
    assert_eq!(repo.git(&wt_ex, &["status", "--porcelain"]).trim(), "");
    repo.git(&wt_ex, &["fsck", "--full"]);

    // 3. Detached worktree.
    let assert = repo
        .wtm()
        .args(["add", "--detach", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).unwrap();
    let wt_det = canon(Path::new(v["path"].as_str().unwrap()));
    assert_eq!(v["detached"], true);
    assert!(v["branch"].is_null());
    assert_eq!(repo.git(&wt_det, &["status", "--porcelain"]).trim(), "");
    repo.git(&wt_det, &["fsck", "--full"]);

    // 4. New branch from older commit (differs from main HEAD -> ODB walk).
    repo.wtm()
        .args(["add", "from-older", "--from", "older"])
        .assert()
        .success();
    let wt_old = canon(&repo.default_worktree_path("from-older"));
    assert_eq!(repo.rev_parse(&wt_old, "HEAD"), base_sha);
    assert!(!wt_old.join("src").exists());
    assert_eq!(repo.git(&wt_old, &["status", "--porcelain"]).trim(), "");
    repo.git(&wt_old, &["fsck", "--full"]);

    // Full fsck on main repo as well.
    repo.git(repo.root(), &["fsck", "--full"]);
}

#[test]
fn add_native_never_leaks_untracked_ignored_or_dirty_files() {
    let repo = TestRepo::new();

    fs::write(repo.root().join(".gitignore"), "target/\n.env\n").unwrap();
    fs::create_dir_all(repo.root().join("src").join("sub")).unwrap();
    fs::write(repo.root().join("src").join("tracked.rs"), "v1\n").unwrap();
    fs::write(repo.root().join("src").join("sub").join("a.rs"), "a1\n").unwrap();
    repo.git(repo.root(), &["add", "."]);
    repo.git(repo.root(), &["commit", "-m", "initial tree"]);

    // Populate main_root with untracked, ignored, and dirty tracked edits.
    fs::write(repo.root().join(".env"), "SECRET=123\n").unwrap();
    fs::write(repo.root().join("untracked.txt"), "root untracked\n").unwrap();
    fs::create_dir_all(repo.root().join("target").join("debug")).unwrap();
    fs::write(
        repo.root().join("target").join("debug").join("artifact"),
        "ignored build output",
    )
    .unwrap();
    fs::write(
        repo.root().join("src").join("inner_untracked.txt"),
        "nope\n",
    )
    .unwrap();
    fs::write(repo.root().join("src").join("tracked.rs"), "DIRTY EDIT\n").unwrap();

    repo.wtm().args(["add", "clean-wt"]).assert().success();
    let wt = canon(&repo.default_worktree_path("clean-wt"));

    assert!(!wt.join(".env").exists(), ".env must not leak");
    assert!(
        !wt.join("untracked.txt").exists(),
        "untracked.txt must not leak"
    );
    assert!(!wt.join("target").exists(), "target/ must not leak");
    assert!(
        !wt.join("src").join("inner_untracked.txt").exists(),
        "untracked file inside tracked dir must not leak"
    );
    assert_eq!(
        fs::read_to_string(wt.join("src").join("tracked.rs")).unwrap(),
        "v1\n",
        "dirty edits in main must not leak"
    );
    assert_eq!(
        fs::read_to_string(wt.join("src").join("sub").join("a.rs")).unwrap(),
        "a1\n"
    );
    assert_eq!(repo.git(&wt, &["status", "--porcelain"]).trim(), "");
    repo.git(&wt, &["fsck", "--full"]);
}

#[test]
fn add_falls_back_and_runs_executable_post_checkout_hook() {
    let repo = TestRepo::new();
    let marker = repo.base().join("hook-ran.txt");

    // 1. Standard `.git/hooks/post-checkout`.
    let hook = repo.root().join(".git").join("hooks").join("post-checkout");
    fs::write(
        &hook,
        format!("#!/bin/sh\necho ran-default > \"{}\"\n", sh_path(&marker)),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    repo.wtm().args(["add", "hook-default"]).assert().success();
    assert_eq!(
        fs::read_to_string(&marker)
            .expect("post-checkout hook must execute via fallback")
            .trim(),
        "ran-default"
    );
    fs::remove_file(&hook).unwrap();
    fs::remove_file(&marker).unwrap();

    // 2. Custom `core.hooksPath`.
    let custom_hooks = repo.base().join("custom-hooks");
    fs::create_dir(&custom_hooks).unwrap();
    let custom_hook = custom_hooks.join("post-checkout");
    fs::write(
        &custom_hook,
        format!("#!/bin/sh\necho ran-custom > \"{}\"\n", sh_path(&marker)),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&custom_hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    repo.git(
        repo.root(),
        &["config", "core.hooksPath", &sh_path(&custom_hooks)],
    );

    repo.wtm().args(["add", "hook-custom"]).assert().success();
    assert_eq!(
        fs::read_to_string(&marker)
            .expect("custom core.hooksPath post-checkout hook must execute via fallback")
            .trim(),
        "ran-custom"
    );
}

#[test]
fn add_falls_back_on_gitattributes_eol_and_filter() {
    let repo = TestRepo::new();

    // Commit `.gitattributes` with `eol=crlf` and an LF-stored text file.
    fs::write(repo.root().join(".gitattributes"), "*.crlf eol=crlf\n").unwrap();
    fs::write(repo.root().join("sample.crlf"), "line1\nline2\n").unwrap();
    repo.git(repo.root(), &["add", "."]);
    repo.git(repo.root(), &["commit", "-m", "add eol attr"]);

    repo.wtm().args(["add", "attr-eol"]).assert().success();
    let wt = canon(&repo.default_worktree_path("attr-eol"));
    let bytes = fs::read(wt.join("sample.crlf")).unwrap();
    assert_eq!(
        bytes, b"line1\r\nline2\r\n",
        "git fallback must apply `.gitattributes` eol=crlf transformation"
    );
    assert_eq!(repo.git(&wt, &["status", "--porcelain"]).trim(), "");
}

#[test]
fn add_handles_global_filter_lfs_config_with_and_without_gitattributes() {
    let repo = TestRepo::new();
    let global_cfg = repo.base().join("global-lfs.gitconfig");
    fs::write(
        &global_cfg,
        concat!(
            "[filter \"lfs\"]\n",
            "\tclean = git-lfs clean -- %f\n",
            "\tsmudge = git-lfs smudge -- %f\n",
            "\tprocess = git-lfs filter-process\n",
            "\trequired = true\n",
            "[filter \"upper\"]\n",
            "\tsmudge = tr a-z A-Z\n",
            "\tclean = tr A-Z a-z\n",
        ),
    )
    .unwrap();

    // 1. Without `.gitattributes`, global `[filter "lfs"]` is inert and `wtm add`
    //    succeeds cleanly via the native fast path.
    repo.wtm()
        .env("GIT_CONFIG_GLOBAL", &global_cfg)
        .args(["add", "no-attrs"])
        .assert()
        .success();
    let wt1 = canon(&repo.default_worktree_path("no-attrs"));
    assert_eq!(repo.git(&wt1, &["status", "--porcelain"]).trim(), "");
    repo.git(&wt1, &["fsck", "--full"]);

    // 2. With `.gitattributes` assigning `filter=upper`, `wtm add` falls back
    //    to `git` and the smudge filter transforms the checked-out bytes.
    fs::write(repo.root().join(".gitattributes"), "*.up filter=upper\n").unwrap();
    fs::write(repo.root().join("msg.up"), "hello world\n").unwrap();
    repo.git(repo.root(), &["add", "."]);
    repo.git(repo.root(), &["commit", "-m", "add filtered file"]);

    repo.wtm()
        .env("GIT_CONFIG_GLOBAL", &global_cfg)
        .args(["add", "with-filter"])
        .assert()
        .success();
    let wt2 = canon(&repo.default_worktree_path("with-filter"));
    assert_eq!(
        fs::read_to_string(wt2.join("msg.up")).unwrap(),
        "HELLO WORLD\n",
        "fallback to git must execute configured smudge filter from GIT_CONFIG_GLOBAL"
    );
}

#[test]
fn add_handles_slashed_non_ascii_and_registry_name_collisions() {
    let repo = TestRepo::new();

    // Slashed + non-ASCII branch.
    let assert = repo
        .wtm()
        .args(["add", "feat/café/sub", "--json"])
        .assert()
        .success();
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&assert)).unwrap();
    assert_eq!(v["branch"], "feat/café/sub");
    assert_eq!(v["name"], "feat/café/sub");
    let wt_slash = canon(Path::new(v["path"].as_str().unwrap()));
    assert_eq!(
        repo.git(&wt_slash, &["branch", "--show-current"]).trim(),
        "feat/café/sub"
    );
    assert_eq!(repo.git(&wt_slash, &["status", "--porcelain"]).trim(), "");

    // Registry name collisions (`spot`, `spot1`, `spot2`) via `--path`.
    let p1 = repo.base().join("c1").join("spot");
    let p2 = repo.base().join("c2").join("spot");
    let p3 = repo.base().join("c3").join("spot");

    let a1 = repo
        .wtm()
        .args(["add", "--detach", "--path", p1.to_str().unwrap(), "--json"])
        .assert()
        .success();
    let a2 = repo
        .wtm()
        .args(["add", "--detach", "--path", p2.to_str().unwrap(), "--json"])
        .assert()
        .success();
    let a3 = repo
        .wtm()
        .args(["add", "--detach", "--path", p3.to_str().unwrap(), "--json"])
        .assert()
        .success();

    let v1: serde_json::Value = serde_json::from_str(&stdout_str(&a1)).unwrap();
    let v2: serde_json::Value = serde_json::from_str(&stdout_str(&a2)).unwrap();
    let v3: serde_json::Value = serde_json::from_str(&stdout_str(&a3)).unwrap();
    assert_eq!(v1["name"], "spot");
    assert_eq!(v2["name"], "spot1");
    assert_eq!(v3["name"], "spot2");

    for p in [&p1, &p2, &p3] {
        assert_eq!(repo.git(p, &["status", "--porcelain"]).trim(), "");
        repo.git(p, &["fsck", "--full"]);
    }
}

#[test]
fn add_sets_upstream_tracking_when_branched_from_remote_ref() {
    let repo = TestRepo::new();
    let bare = repo.base().join("origin.git");
    fs::create_dir(&bare).unwrap();
    repo.git(&bare, &["init", "--bare", "-b", "main"]);
    repo.git(
        repo.root(),
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    repo.git(repo.root(), &["push", "-u", "origin", "main"]);

    repo.wtm()
        .args(["add", "tracked-feat", "--from", "origin/main"])
        .assert()
        .success();

    let wt = canon(&repo.default_worktree_path("tracked-feat"));
    assert_eq!(
        repo.git(repo.root(), &["config", "branch.tracked-feat.remote"])
            .trim(),
        "origin"
    );
    assert_eq!(
        repo.git(repo.root(), &["config", "branch.tracked-feat.merge"])
            .trim(),
        "refs/heads/main"
    );
    assert_eq!(repo.git(&wt, &["status", "--porcelain"]).trim(), "");
    repo.git(&wt, &["fsck", "--full"]);
}
