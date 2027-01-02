//! `wtm sweep`: what it deletes, and above all what it never does.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{canon, stdout_str, TestRepo};
use serde_json::Value;

const IGNORE: &str = "build/\n.dart_tool/\nPods/\n.symlinks/\n.gradle/\nnode_modules/\n.turbo/\n\
                      .next/\n.env*\n*.jks\nGoogleService-Info.plist\n";

/// A Flutter repository with one linked worktree, `feat`.
fn flutter_repo() -> (TestRepo, PathBuf) {
    let repo = TestRepo::new();
    repo.commit_file(".gitignore", IGNORE);
    repo.commit_file("pubspec.yaml", "name: app\n");
    let feat = add_worktree(&repo, "feat");
    (repo, feat)
}

fn add_worktree(repo: &TestRepo, name: &str) -> PathBuf {
    repo.wtm().args(["add", name]).assert().success();
    canon(&repo.default_worktree_path(name))
}

fn put(root: &Path, rel: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn sweep(repo: &TestRepo, args: &[&str]) -> Value {
    let assert = repo
        .wtm()
        .args(["sweep", "--json"])
        .args(args)
        .assert()
        .success();
    serde_json::from_str(&stdout_str(&assert)).unwrap()
}

fn sweep_now(repo: &TestRepo, args: &[&str]) -> Value {
    sweep(repo, &[&["--min-age", "0s"], args].concat())
}

fn worktree<'a>(report: &'a Value, name: &str) -> &'a Value {
    let worktrees = report["worktrees"].as_array().unwrap();
    worktrees.iter().find(|w| w["name"] == name).unwrap()
}

fn cache<'a>(report: &'a Value, name: &str, path: &str) -> &'a Value {
    let caches = worktree(report, name)["caches"].as_array().unwrap();
    caches
        .iter()
        .find(|c| c["path"] == path)
        .unwrap_or_else(|| panic!("no cache {path} in {report:#}"))
}

#[test]
fn deletes_every_known_cache_and_nothing_else() {
    let repo = TestRepo::new();
    repo.commit_file(".gitignore", IGNORE);
    for dir in ["", "app/", "example/", "packages/core/"] {
        repo.commit_file(&format!("{dir}pubspec.yaml"), "name: x\n");
    }
    repo.commit_file("site/index.html", "hi");
    let feat = add_worktree(&repo, "feat");
    let caches = [
        "build",
        ".dart_tool",
        "app/build",
        "app/ios/Pods",
        "app/ios/.symlinks",
        "app/macos/Pods",
        "app/android/.gradle",
        "app/android/build",
        "app/android/app/build",
        "example/.dart_tool",
        "packages/core/build",
    ];
    for cache in caches {
        put(&feat, &format!("{cache}/deep/er/file.bin"), [1u8; 9000]);
        put(repo.root(), &format!("{cache}/file.bin"), "main's");
    }
    // Ignored folders that are not on the list, or not next to a pubspec.
    put(&feat, "site/build/out.js", "x");
    put(&feat, "app/lib/build/mine.dart", "x");
    put(&feat, "node_modules/a/index.js", "x");
    put(&feat, "app/lib/main.dart", "x");

    let report = sweep_now(&repo, &[]);
    assert_eq!(report["ok"], true);
    assert_eq!(report["action"], "sweep");
    for path in caches {
        assert!(!feat.join(path).exists(), "{path} should be gone");
        assert_eq!(cache(&report, "feat", path)["status"], "removed");
        assert!(repo.root().join(path).exists(), "main is not swept");
    }
    for kept in [
        "site/build/out.js",
        "app/lib/build/mine.dart",
        "node_modules/a/index.js",
        "app/lib/main.dart",
        "pubspec.yaml",
    ] {
        assert!(feat.join(kept).exists(), "{kept} should stay");
    }
    let skipped = worktree(&report, "main")["skipped"].as_str().unwrap();
    assert!(skipped.contains("--include-main"), "{skipped}");
}

#[test]
fn a_dry_run_deletes_nothing_and_promises_the_exact_bytes() {
    let (repo, feat) = flutter_repo();
    put(&feat, "build/a/one.bin", vec![1u8; 100_000]);
    put(&feat, "build/.env", "SECRET=1");
    put(&feat, ".dart_tool/two.bin", vec![1u8; 50_000]);

    let dry = sweep_now(&repo, &["--dry-run"]);
    assert!(feat.join("build/a/one.bin").exists());
    assert!(feat.join(".dart_tool/two.bin").exists());
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["reclaimed_bytes"], 0);
    assert_eq!(cache(&dry, "feat", "build")["status"], "would_remove");

    let promised = dry["reclaimable_bytes"].as_u64().unwrap();
    assert!(promised >= 150_000, "{promised}");
    let sum: u64 = ["build", ".dart_tool"]
        .map(|path| cache(&dry, "feat", path)["bytes"].as_u64().unwrap())
        .iter()
        .sum();
    assert_eq!(promised, sum);
    assert_eq!(worktree(&dry, "feat")["bytes"], promised);

    let real = sweep_now(&repo, &[]);
    assert_eq!(real["reclaimed_bytes"], promised);
    assert_eq!(real["reclaimable_bytes"], 0);
    assert!(!feat.join("build/a").exists());
}

#[test]
fn a_cache_with_a_tracked_file_is_skipped_and_says_why() {
    let (repo, feat) = flutter_repo();
    put(&feat, "build/keep.txt", "tracked");
    put(&feat, "build/other.bin", "ignored");
    repo.git(&feat, &["add", "-f", "build/keep.txt"]);
    put(&feat, ".dart_tool/x", "x");

    let report = sweep_now(&repo, &[]);
    let skipped = cache(&report, "feat", "build");
    assert_eq!(skipped["status"], "skipped");
    assert_eq!(skipped["reason"], "git tracks build/keep.txt");
    assert!(feat.join("build/keep.txt").exists());
    assert!(feat.join("build/other.bin").exists());
    assert!(!feat.join(".dart_tool").exists());
}

/// macOS and Windows open `Build` when asked for `build`.
#[test]
fn a_tracked_folder_in_other_letter_case_is_safe() {
    let (repo, feat) = flutter_repo();
    put(&feat, "Build/notes.md", "tracked");
    repo.git(&feat, &["add", "-f", "Build/notes.md"]);

    sweep_now(&repo, &[]);
    assert!(feat.join("Build/notes.md").exists());
}

#[test]
fn secrets_survive_outside_and_inside_the_caches() {
    let (repo, feat) = flutter_repo();
    let secrets = [
        ".env",
        ".env.local",
        "ios/Runner/GoogleService-Info.plist",
        "android/app/google-services.json",
        "android/app/upload.jks",
        "lib/firebase_options.dart",
        "certs/dist.p12",
        "build/.env.production",
        "build/release/upload.jks",
        "build/ios/Runner.app/GoogleService-Info.plist",
        ".dart_tool/dist.p12",
    ];
    for secret in secrets {
        put(&feat, secret, "secret");
    }
    put(&feat, "build/release/app.bin", "x");
    put(&feat, "build/other/app.bin", "x");

    let report = sweep_now(&repo, &[]);
    for secret in secrets {
        assert_eq!(
            fs::read_to_string(feat.join(secret)).unwrap(),
            "secret",
            "{secret}"
        );
    }
    assert!(!feat.join("build/release/app.bin").exists());
    assert!(!feat.join("build/other").exists());
    let kept = cache(&report, "feat", "build")["kept_files"]
        .as_array()
        .unwrap();
    assert_eq!(kept.len(), 3, "{kept:?}");

    // What is left is not offered again.
    let again = sweep_now(&repo, &[]);
    assert_eq!(again["reclaimed_bytes"], 0);
    assert_eq!(worktree(&again, "feat")["caches"], serde_json::json!([]));
}

#[test]
fn a_folder_git_does_not_ignore_may_be_unsaved_work() {
    let repo = TestRepo::new();
    repo.commit_file("pubspec.yaml", "name: app\n");
    let feat = add_worktree(&repo, "feat");
    put(&feat, "build/script.sh", "new, not added yet");

    let report = sweep_now(&repo, &[]);
    let reason = cache(&report, "feat", "build")["reason"].as_str().unwrap();
    assert!(reason.contains("does not ignore"), "{reason}");
    assert!(feat.join("build/script.sh").exists());
}

#[test]
fn checkouts_inside_a_cache_are_safe() {
    let (repo, feat) = flutter_repo();
    // A worktree of this repository, and one of another.
    repo.add_worktree_raw("inner", &feat.join("build/inner"));
    let other = repo.base().join("other");
    fs::create_dir(&other).unwrap();
    repo.git(&other, &["init", "-b", "main"]);
    repo.git(&other, &["commit", "--allow-empty", "-m", "x"]);
    let foreign = feat.join(".dart_tool/foreign");
    fs::create_dir(feat.join(".dart_tool")).unwrap();
    repo.git(
        &other,
        &["worktree", "add", "-b", "w", foreign.to_str().unwrap()],
    );

    let report = sweep_now(&repo, &[]);
    for path in ["build", ".dart_tool"] {
        assert_eq!(cache(&report, "feat", path)["status"], "skipped", "{path}");
    }
    assert!(feat.join("build/inner/pubspec.yaml").exists());
    assert!(foreign.join(".git").exists());
}

#[test]
fn a_fetched_package_with_submodules_does_not_block_the_sweep() {
    let (repo, feat) = flutter_repo();
    let package = "build/SourcePackages/checkouts/pkg";
    put(&feat, &format!("{package}/.git/modules/sub/HEAD"), "x");
    put(
        &feat,
        &format!("{package}/sub/.git"),
        "gitdir: ../.git/modules/sub\n",
    );

    sweep_now(&repo, &[]);
    assert!(!feat.join("build").exists());
}

#[cfg(unix)]
#[test]
fn symlinks_are_never_followed() {
    use std::os::unix::fs::symlink;
    let (repo, feat) = flutter_repo();
    let outside = repo.base().join("outside");
    put(&outside, "precious.txt", "x");
    put(&outside, "Pods/precious.txt", "x");
    // The cache itself, a folder on the way to it, and a link in a cache.
    symlink(&outside, feat.join("build")).unwrap();
    symlink(&outside, feat.join("ios")).unwrap();
    put(&feat, ".dart_tool/file", "x");
    symlink(&outside, feat.join(".dart_tool/link")).unwrap();

    let report = sweep_now(&repo, &[]);
    assert!(outside.join("precious.txt").exists());
    assert!(outside.join("Pods/precious.txt").exists());
    assert!(!feat.join(".dart_tool").exists());
    for path in ["build", "ios/Pods"] {
        let reason = &cache(&report, "feat", path)["reason"];
        assert_eq!(reason, "a symlink leads to it", "{path}");
    }
}

/// pnpm links packages with junctions, and they can lead to tracked files.
#[cfg(windows)]
#[test]
fn junctions_are_never_followed() {
    use common::junction;
    let (repo, feat) = flutter_repo();
    repo.commit_file_in(&feat, "packages/ui/index.js", "tracked");
    repo.commit_file_in(&feat, "package.json", "{}");
    let outside = repo.base().join("outside");
    put(&outside, "precious.txt", "x");
    put(&outside, "Pods/precious.txt", "x");
    junction(&feat.join("build"), &outside);
    junction(&feat.join("ios"), &outside);
    put(&feat, "node_modules/file", "x");
    junction(&feat.join("node_modules/ui"), &feat.join("packages/ui"));
    junction(&feat.join("node_modules/out"), &outside);

    let report = sweep_now(&repo, &["--js"]);
    assert!(feat.join("packages/ui/index.js").exists());
    assert!(outside.join("precious.txt").exists());
    assert!(outside.join("Pods/precious.txt").exists());
    for path in ["build", "ios/Pods"] {
        let reason = &cache(&report, "feat", path)["reason"];
        assert_eq!(reason, "a symlink leads to it", "{path}");
    }
    // The links themselves are part of the cache, and go with it.
    assert_eq!(cache(&report, "feat", "node_modules")["status"], "removed");
    assert!(!feat.join("node_modules").exists());
}

/// Make everything under `path` look `hours` old. Folders too, last.
#[cfg(unix)]
fn age(path: &Path, hours: u64) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            age(&entry.unwrap().path(), hours);
        }
    }
    let time = std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600);
    fs::File::open(path).unwrap().set_modified(time).unwrap();
}

#[cfg(unix)]
#[test]
fn recently_used_worktrees_are_left_alone() {
    let (repo, feat) = flutter_repo();
    put(&feat, "build/old.bin", "x");
    put(&feat, ".dart_tool/new.bin", "x");
    let git_dir = canon(&repo.root().join(".git/worktrees/feat"));
    age(&feat.join("build"), 48);

    // One fresh cache protects the old one next to it.
    age(&git_dir, 48);
    let report = sweep(&repo, &[]);
    assert_eq!(report["min_age_seconds"], 24 * 3600);
    let skipped = worktree(&report, "feat")["skipped"].as_str().unwrap();
    assert!(skipped.contains("used just now"), "{skipped}");
    assert!(feat.join("build/old.bin").exists());

    // So does a checkout or a commit, when all the caches are old.
    age(&feat.join(".dart_tool"), 48);
    age(&git_dir.join("HEAD"), 1);
    assert!(worktree(&sweep(&repo, &[]), "feat")["skipped"].is_string());

    age(&git_dir, 48);
    assert!(worktree(&sweep(&repo, &["--min-age", "7d"]), "feat")["skipped"].is_string());
    assert!(feat.join("build/old.bin").exists());

    sweep(&repo, &[]);
    assert!(!feat.join("build").exists());
    assert!(!feat.join(".dart_tool").exists());
}

#[test]
fn javascript_caches_are_opt_in() {
    let (repo, feat) = flutter_repo();
    repo.commit_file_in(&feat, "web/package.json", "{}");
    let caches = ["web/node_modules", "web/.turbo", "web/.next"];
    let fill = || {
        caches
            .iter()
            .for_each(|cache| put(&feat, &format!("{cache}/x"), "x"))
    };
    let gone = || caches.iter().all(|cache| !feat.join(cache).exists());

    fill();
    sweep_now(&repo, &[]);
    assert!(caches.iter().all(|cache| feat.join(cache).exists()));
    sweep_now(&repo, &["--js"]);
    assert!(gone());

    fill();
    repo.write_repo_config("[sweep]\njs = true\n");
    sweep_now(&repo, &[]);
    assert!(gone());
}

#[test]
fn main_and_dirty_worktrees_follow_their_flags() {
    let (repo, feat) = flutter_repo();
    put(repo.root(), "build/x", "x");
    put(&feat, "build/x", "x");
    put(&feat, "pubspec.yaml", "name: edited\n");

    let report = sweep_now(&repo, &["--include-dirty=false"]);
    assert_eq!(
        worktree(&report, "feat")["skipped"],
        serde_json::json!("uncommitted changes")
    );
    assert!(feat.join("build").exists());

    sweep_now(&repo, &["--include-dirty", "--include-main"]);
    assert!(!feat.join("build").exists());
    assert!(!repo.root().join("build").exists());
    assert_eq!(
        fs::read_to_string(feat.join("pubspec.yaml")).unwrap(),
        "name: edited\n"
    );
}

#[test]
fn all_sweeps_the_repositories_the_app_knows() {
    let (repo, feat) = flutter_repo();
    put(&feat, "build/x", "x");
    let gone = repo.base().join("gone");
    fs::write(
        repo.base().join("wtm-config/repos.json"),
        serde_json::json!({"version": 1, "repos": [
            {"path": repo.root(), "name": "repo"},
            {"path": gone, "name": "gone"},
        ]})
        .to_string(),
    )
    .unwrap();

    let assert = repo
        .wtm_in(repo.base())
        .args(["sweep", "--all", "--min-age", "0s", "--json"])
        .assert()
        .success()
        .stderr(predicates::str::contains("gone"));
    let report: Value = serde_json::from_str(&stdout_str(&assert)).unwrap();
    assert_eq!(cache(&report, "feat", "build")["status"], "removed");
    assert!(!feat.join("build").exists());
}

#[test]
fn text_output_names_the_caches_and_the_total() {
    let (repo, feat) = flutter_repo();
    put(&feat, "build/x", vec![1u8; 2 << 20]);
    repo.wtm()
        .args(["sweep", "--dry-run", "--min-age", "0s"])
        .assert()
        .success()
        .stdout(predicates::str::contains("  build  2.0 MB"))
        .stderr(predicates::str::contains(
            "would free 2.0 MB from 1 worktree(s)",
        ));
    repo.wtm()
        .args(["sweep"])
        .assert()
        .success()
        .stderr(predicates::str::contains("nothing to sweep"));
    repo.wtm()
        .args(["sweep", "--min-age", "soon"])
        .assert()
        .code(2);
}

#[cfg(target_os = "macos")]
mod derived_data {
    use super::*;

    fn derived(repo: &TestRepo, name: &str, workspace: &Path) -> PathBuf {
        let dir = repo
            .base()
            .join("home/Library/Developer/Xcode/DerivedData")
            .join(name);
        put(&dir, "Build/Products/app.bin", vec![1u8; 20_000]);
        // A copy of a build product, which must not keep the folder alive.
        put(&dir, "Build/Products/GoogleService-Info.plist", "x");
        put(
            &dir,
            "info.plist",
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
                 \t<key>LastAccessedDate</key>\n\t<date>2027-01-01T00:00:00Z</date>\n\
                 \t<key>WorkspacePath</key>\n\t<string>{}</string>\n</dict>\n</plist>\n",
                workspace.display()
            ),
        );
        dir
    }

    fn entry<'a>(report: &'a Value, dir: &Path) -> Option<&'a Value> {
        let data = report["derived_data"].as_array().unwrap();
        data.iter()
            .find(|d| d["path"].as_str() == Some(dir.to_str().unwrap()))
    }

    #[test]
    fn purges_orphaned_and_stale_data_of_this_repository_only() {
        let (repo, feat) = flutter_repo();
        let old = add_worktree(&repo, "old");
        let gone = add_worktree(&repo, "gone");
        let workspace = |root: &Path| root.join("ios/Runner.xcworkspace");

        let fresh_data = derived(&repo, "Runner-fresh", &workspace(&feat));
        let stale_data = derived(&repo, "Runner-stale", &workspace(&old));
        let orphan_data = derived(&repo, "Runner-orphan", &workspace(&gone));
        let main_data = derived(&repo, "Runner-main", &workspace(repo.root()));
        let other = repo.base().join("somewhere/else/App.xcworkspace");
        let other_data = derived(&repo, "App-other", &other);
        let unplugged = Path::new("/Volumes/wtm-no-such-disk/App.xcworkspace");
        let unplugged_data = derived(&repo, "App-unplugged", unplugged);
        age(&stale_data, 48);
        age(&main_data, 48);
        age(&other_data, 48);
        repo.wtm().args(["remove", "gone"]).assert().success();

        // Without the flag nothing in there is looked at.
        assert_eq!(sweep(&repo, &[])["derived_data"], serde_json::json!([]));

        let dry = sweep(&repo, &["--derived-data", "--dry-run"]);
        assert!(orphan_data.exists() && stale_data.exists());
        assert!(dry["reclaimable_bytes"].as_u64().unwrap() >= 40_000);

        let report = sweep(&repo, &["--derived-data"]);
        assert_eq!(report["reclaimed_bytes"], dry["reclaimable_bytes"]);
        let orphan = entry(&report, &orphan_data).unwrap();
        assert_eq!(orphan["kind"], "orphaned");
        assert_eq!(orphan["status"], "removed");
        assert_eq!(entry(&report, &stale_data).unwrap()["kind"], "stale");
        assert_eq!(entry(&report, &fresh_data).unwrap()["status"], "skipped");
        for dir in [&main_data, &other_data, &unplugged_data] {
            assert!(entry(&report, dir).is_none(), "{}", dir.display());
        }
        assert!(!orphan_data.exists() && !stale_data.exists());
        assert!(fresh_data.exists() && main_data.exists());
        assert!(other_data.exists() && unplugged_data.exists());

        sweep(&repo, &["--derived-data", "--include-main"]);
        assert!(!main_data.exists());
    }

    /// Two repositories can keep their worktrees in one folder. Then a missing
    /// one there may have been the other's.
    #[test]
    fn a_shared_worktree_folder_proves_nothing() {
        let (repo, feat) = flutter_repo();
        let other = feat.parent().unwrap().join("other");
        fs::create_dir(&other).unwrap();
        repo.git(&other, &["init", "-b", "main"]);
        let data = derived(
            &repo,
            "Runner-x",
            &feat
                .parent()
                .unwrap()
                .join("deleted/ios/Runner.xcworkspace"),
        );

        let report = sweep(&repo, &["--derived-data"]);
        assert!(entry(&report, &data).is_none());
        assert!(data.exists());
    }

    /// The folder of the path template may hold anybody's worktrees. With none
    /// of ours in it there is no telling.
    #[test]
    fn an_empty_worktree_folder_proves_nothing() {
        let repo = TestRepo::new();
        repo.write_repo_config("path_template = \"../shared/{branch}\"\n");
        let shared = repo.base().join("shared");
        let workspace = shared.join("gone/ios/Runner.xcworkspace");
        let data = derived(&repo, "Runner-x", &workspace);

        sweep(&repo, &["--derived-data"]);
        fs::create_dir(&shared).unwrap();
        sweep(&repo, &["--derived-data"]);
        assert!(data.exists());

        repo.wtm().args(["add", "ours"]).assert().success();
        sweep(&repo, &["--derived-data"]);
        assert!(!data.exists());
    }

    #[test]
    fn dirty_worktrees_keep_their_data_when_asked() {
        let (repo, feat) = flutter_repo();
        let data = derived(&repo, "Runner-x", &feat.join("ios/Runner.xcworkspace"));
        put(&feat, "pubspec.yaml", "name: edited\n");

        let report = sweep_now(&repo, &["--derived-data", "--include-dirty=false"]);
        let kept = entry(&report, &data).unwrap();
        assert_eq!(kept["status"], "skipped");
        assert_eq!(kept["reason"], "uncommitted changes");
        assert!(data.exists());

        sweep_now(&repo, &["--derived-data"]);
        assert!(!data.exists());
    }

    /// A deleted worktree that was inside the main one.
    #[test]
    fn worktrees_inside_the_main_one_are_told_apart() {
        let (repo, _) = flutter_repo();
        let home = repo.root().join(".worktrees");
        repo.add_worktree_raw("inner", &home.join("inner"));
        let orphan = derived(&repo, "Runner-a", &home.join("gone/ios/Runner.xcworkspace"));
        let main = derived(
            &repo,
            "Runner-b",
            &repo.root().join("ios/Runner.xcworkspace"),
        );

        sweep(&repo, &["--derived-data"]);
        assert!(!orphan.exists());
        assert!(main.exists());
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn derived_data_needs_macos() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["sweep", "--derived-data"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("only works on macOS"));
}
