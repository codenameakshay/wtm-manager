//! `wtm hydrate`, and the same thing during `wtm add`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::{canon, stdout_str, TestRepo};
use serde_json::{json, Value};

const PUBSPEC: &str = "name: app\nenvironment:\n  sdk: ^3.5.0\n";
const CONFIG: &str = ".dart_tool/package_config.json";
const ENTRYPOINT: &str = ".dart_tool/build/entrypoint";
const PUB_CACHE: &str = "file:///home/me/.pub-cache/hosted/pub.dev/path-1.9.0";

fn put(root: &Path, rel: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn uri(path: &Path) -> String {
    let path = path.to_str().unwrap().replace('\\', "/");
    format!("file:///{}", path.trim_start_matches('/'))
}

fn package(name: &str, root: &str) -> Value {
    json!({"name": name, "rootUri": root, "packageUri": "lib/", "languageVersion": "3.5"})
}

fn package_config(packages: &[Value]) -> String {
    json!({"configVersion": 2, "packages": packages, "generator": "pub"}).to_string()
}

/// A repository with a resolved Flutter app in `app/` and a worktree `feat`
/// that has never seen `pub get`.
fn repo() -> (TestRepo, PathBuf) {
    let repo = TestRepo::new();
    repo.commit_file(".gitignore", ".dart_tool/\nbuild/\n.env\n/secrets/\n");
    repo.commit_file("app/pubspec.yaml", PUBSPEC);
    repo.commit_file("app/pubspec.lock", "packages: {}\n");
    repo.commit_file("app/packages/ui/pubspec.yaml", PUBSPEC);
    let main = repo.root().join("app");
    put(
        &main,
        CONFIG,
        package_config(&[
            package("path", PUB_CACHE),
            package("ui", &uri(&main.join("packages/ui"))),
            package("app", "../"),
        ]),
    );
    put(&main, ".dart_tool/version", "3.50.4");
    put(
        &main,
        ".dart_tool/package_graph.json",
        r#"{"roots":["app"]}"#,
    );
    repo.wtm().args(["add", "feat"]).assert().success();
    let feat = canon(&repo.default_worktree_path("feat"));
    (repo, feat)
}

fn hydrate(repo: &TestRepo, dir: &Path, args: &[&str]) -> Value {
    let assert = repo
        .wtm_in(dir)
        .args(["hydrate", "--json"])
        .args(args)
        .assert()
        .success();
    serde_json::from_str(&stdout_str(&assert)).unwrap()
}

fn item<'a>(report: &'a Value, path: &str) -> &'a Value {
    let items = report["items"].as_array().unwrap();
    items
        .iter()
        .find(|item| item["path"] == path)
        .unwrap_or_else(|| panic!("no item {path} in {report:#}"))
}

fn config_reason(report: &Value) -> String {
    let item = item(report, "app/.dart_tool/package_config.json");
    assert_eq!(item["status"], "skipped", "{report:#}");
    item["reason"].as_str().unwrap().to_string()
}

fn roots(worktree: &Path) -> Vec<String> {
    let config: Value = serde_json::from_str(&read(worktree, &format!("app/{CONFIG}"))).unwrap();
    let packages = config["packages"].as_array().unwrap();
    packages
        .iter()
        .map(|package| package["rootUri"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn the_package_config_points_at_the_new_worktree() {
    let (repo, feat) = repo();
    let report = hydrate(&repo, &feat, &[]);
    assert_eq!(report["ok"], true);
    assert_eq!(report["action"], "hydrate");
    assert_eq!(report["source"], json!(repo.root()));
    assert_eq!(report["target"], json!(feat));
    assert_eq!(
        item(&report, "app/.dart_tool/package_config.json")["status"],
        "copied"
    );

    let ui = uri(&feat.join("app/packages/ui"));
    assert_eq!(roots(&feat), [PUB_CACHE, &ui, "../"]);
    // Flutter resolves again without these two.
    assert_eq!(read(&feat, "app/.dart_tool/version"), "3.50.4");
    assert!(feat.join("app/.dart_tool/package_graph.json").exists());

    // pub trusts a package config only when it is newer than the lock file.
    let modified = |rel: &str| fs::metadata(feat.join(rel)).unwrap().modified().unwrap();
    assert!(modified(&format!("app/{CONFIG}")) >= modified("app/pubspec.lock"));
    assert_eq!(repo.git(&feat, &["status", "--porcelain"]), "");
}

#[test]
fn a_relative_path_out_of_the_repository_still_leads_there() {
    let (repo, feat) = repo();
    put(&repo.base().join("shared"), "pubspec.yaml", PUBSPEC);
    let shared = package("shared", "../../../shared");
    put(
        repo.root(),
        &format!("app/{CONFIG}"),
        package_config(&[shared]),
    );

    hydrate(&repo, &feat, &[]);
    assert_eq!(roots(&feat), [uri(&repo.base().join("shared"))]);
}

#[test]
fn nothing_is_reused_when_the_packages_could_differ() {
    let (repo, feat) = repo();
    let main = repo.root().join("app");
    put(&main, &format!("{ENTRYPOINT}/build.dart.dill"), "dill");
    let untouched = || assert!(!feat.join("app/.dart_tool").exists());

    put(&feat, "app/pubspec.lock", "packages: {path: 2}\n");
    let reason = config_reason(&hydrate(&repo, &feat, &[]));
    assert!(reason.contains("pubspec.lock is different"), "{reason}");
    untouched();
    repo.git(&feat, &["checkout", "app/pubspec.lock"]);

    put(&feat, ".fvmrc", r#"{"flutter": "3.38.0"}"#);
    let reason = config_reason(&hydrate(&repo, &feat, &[]));
    assert!(reason.contains(".fvmrc"), "{reason}");
    untouched();
    fs::remove_file(feat.join(".fvmrc")).unwrap();

    put(
        &feat,
        "app/packages/ui/pubspec.yaml",
        PUBSPEC.replace("3.5", "3.9"),
    );
    let reason = config_reason(&hydrate(&repo, &feat, &[]));
    assert!(reason.contains("SDK constraints"), "{reason}");
    untouched();

    fs::remove_file(feat.join("app/packages/ui/pubspec.yaml")).unwrap();
    let reason = config_reason(&hydrate(&repo, &feat, &[]));
    assert!(reason.contains("ui is not in this worktree"), "{reason}");
    untouched();
    repo.git(&feat, &["checkout", "app/packages"]);

    // The main worktree pulled a new lock file and did not resolve since.
    let old = SystemTime::now() - Duration::from_secs(3600);
    let config = fs::File::options()
        .write(true)
        .open(main.join(CONFIG))
        .unwrap();
    config.set_modified(old).unwrap();
    let reason = config_reason(&hydrate(&repo, &feat, &[]));
    assert!(reason.contains("older than its pubspec.lock"), "{reason}");
    untouched();

    put(&main, CONFIG, "{ not json");
    let reason = config_reason(&hydrate(&repo, &feat, &[]));
    assert!(reason.contains("not valid JSON"), "{reason}");
    untouched();
}

#[test]
fn compiled_caches_are_cloned_and_their_paths_moved() {
    let (repo, feat) = repo();
    let main = repo.root().join("app");
    let script = format!("{ENTRYPOINT}/build.dart");
    let (from, to) = (
        main.display().to_string(),
        feat.join("app").display().to_string(),
    );
    // Dart tools write Windows paths with either slash.
    let deps = |root: &str| {
        let forward = root.replace('\\', "/");
        format!("{root}/{script}.dill: {root}/{script} {forward}/lib/x.dart /pub/build.dart\n")
    };
    put(&main, &script, "void main() {}");
    put(&main, &format!("{script}.dill"), [0u8, 159, 146, 150]);
    put(&main, &format!("{script}.dill.deps"), deps(&from));
    put(&main, &format!("{script}.dill.digest"), "abc=");
    let assets = |root: &str| {
        let library = format!("{root}/build/native_assets/macos/libsqlite3.dylib");
        json!({"native-assets": {"macos_arm64": {"package:sqlite3/x": ["absolute", library]}}})
    };
    put(&main, "build/native_assets/macos/libsqlite3.dylib", "lib");
    put(
        &main,
        "build/native_assets/macos/native_assets.json",
        assets(&from).to_string(),
    );
    let yaml = "build/native_assets/macos/native_assets.yaml";
    let library = |root: &str| format!("x:\n  - absolute\n  - '{root}/build/libx.dylib'\n");
    put(&main, yaml, library(&from));
    let hook = ".dart_tool/hooks_runner/sqlite3/8eadb9ea24";
    put(&main, &format!("{hook}/hook.dill.d"), deps(&from));
    let old = SystemTime::now() - Duration::from_secs(7200);
    let digest = main.join(format!("{script}.dill.digest"));
    let file = fs::File::options().write(true).open(&digest).unwrap();
    file.set_modified(old).unwrap();

    let report = hydrate(&repo, &feat, &[]);
    for path in [
        "app/.dart_tool/build/entrypoint",
        "app/.dart_tool/hooks_runner",
        "app/build/native_assets",
    ] {
        assert_eq!(item(&report, path)["status"], "copied", "{report:#}");
    }
    let app = feat.join("app");
    assert_eq!(
        fs::read(app.join(format!("{script}.dill"))).unwrap(),
        [0u8, 159, 146, 150]
    );
    assert_eq!(read(&app, &format!("{script}.dill.deps")), deps(&to));
    assert_eq!(read(&app, &format!("{hook}/hook.dill.d")), deps(&to));
    assert_eq!(read(&app, yaml), library(&to));
    let moved = read(&app, "build/native_assets/macos/native_assets.json");
    assert_eq!(
        serde_json::from_str::<Value>(&moved).unwrap(),
        assets(&to),
        "the new worktree must not load the old one's libraries"
    );
    // build_runner compares times, so they have to survive.
    let time = fs::metadata(app.join(format!("{script}.dill.digest")))
        .unwrap()
        .modified()
        .unwrap();
    assert!(time.duration_since(old).unwrap_or_default() < Duration::from_secs(2));
    // No half-made copies left behind, and the source is as it was.
    let names = fs::read_dir(app.join(".dart_tool/build")).unwrap().count();
    assert_eq!(names, 1);
    assert_eq!(read(&main, &format!("{script}.dill.deps")), deps(&from));

    // What is there stays, also with --force.
    put(&app, &script, "mine");
    let again = hydrate(&repo, &feat, &["--force"]);
    assert_eq!(
        item(&again, "app/.dart_tool/build/entrypoint")["reason"],
        "already there"
    );
    assert_eq!(read(&app, &script), "mine");
}

#[test]
fn an_ignored_sdk_pin_only_counts_when_both_have_it() {
    let (repo, feat) = repo();
    let pin = ".fvm/fvm_config.json";
    repo.commit_file(".fvm/.gitignore", "fvm_config.json\n");
    put(repo.root(), pin, "3.50.4");
    put(&feat, pin, "3.38.0");
    assert!(config_reason(&hydrate(&repo, &feat, &[])).contains(pin));

    fs::remove_dir_all(feat.join(".fvm")).unwrap();
    hydrate(&repo, &feat, &[]);
    assert_eq!(roots(&feat).len(), 3);
}

#[test]
fn a_cmake_build_stays_where_it_was_made() {
    let (repo, feat) = repo();
    let cmake = "app/.dart_tool/hooks_runner/shared/x/CMakeCache.txt";
    put(repo.root(), cmake, "CMAKE_HOME_DIRECTORY");
    let report = hydrate(&repo, &feat, &[]);
    let hooks = item(&report, "app/.dart_tool/hooks_runner");
    assert_eq!(hooks["status"], "skipped");
    assert!(!feat.join("app/.dart_tool/hooks_runner").exists());
}

#[test]
fn an_existing_package_config_needs_force() {
    let (repo, feat) = repo();
    put(&feat, &format!("app/{CONFIG}"), "{}");
    assert_eq!(config_reason(&hydrate(&repo, &feat, &[])), "already there");
    assert_eq!(read(&feat, &format!("app/{CONFIG}")), "{}");

    hydrate(&repo, &feat, &["--force"]);
    assert_eq!(roots(&feat).len(), 3);
}

#[test]
fn workspace_members_get_their_reference_and_caches() {
    let (repo, feat) = repo();
    let reference = "app/packages/ui/.dart_tool/pub/workspace_ref.json";
    let contents = r#"{"workspaceRoot": "../../../.."}"#;
    put(repo.root(), reference, contents);
    put(
        repo.root(),
        "app/packages/ui/build/native_assets/x/a.so",
        "a",
    );

    let report = hydrate(&repo, &feat, &[]);
    assert_eq!(read(&feat, reference), contents);
    assert_eq!(
        read(&feat, "app/packages/ui/build/native_assets/x/a.so"),
        "a"
    );
    // Two items: the shared package config is checked and written once.
    assert_eq!(report["items"].as_array().unwrap().len(), 2, "{report:#}");
}

#[test]
fn local_files_are_copied_but_never_silently_replaced() {
    let (repo, feat) = repo();
    repo.write_repo_config(
        "[[setup.copy]]\npath = \".env\"\n[[setup.copy]]\npath = \"secrets\"\n\
         [[setup.copy]]\npath = \"README.md\"\n[[setup.copy]]\npath = \"missing\"\n",
    );
    put(repo.root(), ".env", "A=main");
    put(repo.root(), "secrets/a.json", "main");
    put(&feat, "secrets/a.json", "mine");
    put(&feat, "secrets/only-here.json", "mine");
    put(repo.root(), "README.md", "changed in main");

    let report = hydrate(&repo, &feat, &[]);
    assert_eq!(item(&report, ".env")["status"], "copied");
    assert_eq!(item(&report, "secrets")["reason"], "already there");
    assert_eq!(item(&report, "missing")["status"], "skipped");
    assert_eq!(read(&feat, ".env"), "A=main");
    assert_eq!(read(&feat, "secrets/a.json"), "mine");

    put(&feat, ".env", "A=mine");
    hydrate(&repo, &feat, &[]);
    assert_eq!(read(&feat, ".env"), "A=mine");

    let forced = hydrate(&repo, &feat, &["--force"]);
    assert_eq!(read(&feat, ".env"), "A=main");
    assert_eq!(read(&feat, "secrets/a.json"), "main");
    assert_eq!(read(&feat, "secrets/only-here.json"), "mine");
    assert_eq!(item(&forced, "README.md")["reason"], "git tracks it here");
    assert_eq!(read(&feat, "README.md"), "seed\n");
}

#[cfg(unix)]
#[test]
fn local_files_never_go_through_a_symlink() {
    let (repo, feat) = repo();
    repo.write_repo_config("[[setup.copy]]\npath = \"secrets/a.json\"\n");
    put(repo.root(), "secrets/a.json", "main");
    let outside = repo.base().join("outside");
    put(&outside, "a.json", "outside");
    std::os::unix::fs::symlink(&outside, feat.join("secrets")).unwrap();

    repo.wtm_in(&feat)
        .args(["hydrate", "--force"])
        .assert()
        .failure();
    assert_eq!(read(&outside, "a.json"), "outside");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
}

/// macOS and Windows open `README.md` when asked for `readme.md`.
#[test]
fn a_tracked_file_is_safe_however_its_path_is_written() {
    let (repo, feat) = repo();
    repo.write_repo_config(
        "[[setup.copy]]\npath = \"readme.md\"\n[[setup.copy]]\npath = \"./README.md\"\n",
    );
    put(repo.root(), "README.md", "changed in main");

    let report = hydrate(&repo, &feat, &["--force"]);
    assert_eq!(item(&report, "readme.md")["status"], "skipped");
    assert_eq!(item(&report, "./README.md")["reason"], "git tracks it here");
    assert_eq!(read(&feat, "README.md"), "seed\n");
}

/// Without its package config a worktree has no use for the caches.
#[cfg(unix)]
#[test]
fn a_linked_dart_tool_folder_stops_the_package_and_its_caches() {
    let (repo, feat) = repo();
    let outside = repo.base().join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, feat.join("app/.dart_tool")).unwrap();
    put(repo.root(), "app/build/native_assets/x/a.so", "a");

    for args in [&["--dry-run"][..], &[]] {
        let report = hydrate(&repo, &feat, args);
        assert_eq!(config_reason(&report), "a symlink leads to it");
        assert_eq!(report["items"].as_array().unwrap().len(), 1, "{report:#}");
    }
    assert!(!feat.join("app/build").exists());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn no_folder_is_made_behind_a_symlink() {
    let (repo, feat) = repo();
    let reference = "app/packages/ui/.dart_tool/pub/workspace_ref.json";
    put(
        repo.root(),
        reference,
        r#"{"workspaceRoot": "../../../.."}"#,
    );
    let outside = repo.base().join("outside");
    fs::create_dir(&outside).unwrap();
    let link = feat.join("app/packages/ui/.dart_tool");
    std::os::unix::fs::symlink(&outside, link).unwrap();

    hydrate(&repo, &feat, &[]);
    assert_eq!(roots(&feat).len(), 3);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(windows)]
#[test]
fn a_cache_with_a_junction_is_not_copied() {
    let (repo, feat) = repo();
    let outside = repo.base().join("outside");
    put(&outside, "precious.txt", "x");
    let source = repo.root().join("app").join(ENTRYPOINT);
    put(&source, "build.dart", "x");
    common::junction(&source.join("link"), &outside);

    let report = hydrate(&repo, &feat, &[]);
    let cache = item(&report, "app/.dart_tool/build/entrypoint");
    assert!(cache["reason"].as_str().unwrap().contains("symlink"));
    assert!(!feat.join("app").join(ENTRYPOINT).exists());
}

#[test]
fn env_files_wait_for_a_persons_yes() {
    let (repo, feat) = repo();
    put(repo.root(), ".env", "A=1");
    let report = hydrate(&repo, &feat, &[]);
    assert_eq!(item(&report, ".env")["status"], "skipped");
    assert!(!feat.join(".env").exists());

    repo.git(repo.root(), &["config", "wtm.copyEnv", ".env"]);
    hydrate(&repo, &feat, &[]);
    assert_eq!(read(&feat, ".env"), "A=1");
}

#[test]
fn a_dry_run_writes_nothing() {
    let (repo, feat) = repo();
    repo.write_repo_config("[[setup.copy]]\npath = \".env\"\n");
    put(repo.root(), ".env", "A=1");
    put(repo.root(), &format!("app/{ENTRYPOINT}/build.dart"), "x");

    let report = hydrate(&repo, &feat, &["--dry-run"]);
    assert_eq!(report["dry_run"], true);
    for path in [
        ".env",
        "app/.dart_tool/package_config.json",
        "app/.dart_tool/build/entrypoint",
    ] {
        assert_eq!(item(&report, path)["status"], "would_copy");
    }
    assert!(!feat.join("app/.dart_tool").exists());
    assert!(!feat.join(".env").exists());
}

#[test]
fn the_worktrees_can_be_named_or_given_as_paths() {
    let (repo, feat) = repo();
    repo.wtm().args(["add", "second"]).assert().success();
    let second = canon(&repo.default_worktree_path("second"));
    hydrate(&repo, repo.root(), &["feat"]);
    fs::remove_dir_all(repo.root().join("app/.dart_tool")).unwrap();

    let path = second.to_str().unwrap();
    let report = hydrate(&repo, repo.root(), &[path, "--from", "feat"]);
    assert_eq!(report["source"], json!(feat));
    let ui = uri(&second.join("app/packages/ui"));
    assert_eq!(roots(&second), [PUB_CACHE, &ui, "../"]);

    repo.wtm()
        .arg("hydrate")
        .assert()
        .failure()
        .stderr(predicates::str::contains("from itself"));
}

#[test]
fn add_hydrates_with_the_flag_or_the_setting() {
    let (repo, _) = repo();
    put(repo.root(), &format!("app/{ENTRYPOINT}/build.dart"), "x");
    let add = |args: &[&str]| -> Value {
        let assert = repo.wtm().args(["add", "--json"]).args(args).assert();
        serde_json::from_str(&stdout_str(&assert.success())).unwrap()
    };
    let hydrated = |name: &str| {
        let app = repo.default_worktree_path(name).join("app");
        app.join(CONFIG).exists() && app.join(ENTRYPOINT).join("build.dart").exists()
    };

    assert!(add(&["plain"]).get("hydrate").is_none());
    assert!(!hydrated("plain"));

    let created = add(&["flagged", "--hydrate"]);
    assert_eq!(created["hydrate"]["ok"], true);
    assert!(hydrated("flagged"));

    // Before the setup commands, which then find it there.
    fs::write(
        repo.root().join(".worktree.local.toml"),
        "auto_hydrate = true\n[setup]\ncommands = [\"test -f app/.dart_tool/package_config.json\"]\n",
    )
    .unwrap();
    add(&["configured"]);
    assert!(hydrated("configured"));
    add(&["bare", "--no-setup"]);
    assert!(!hydrated("bare"));

    // A reason is more use than "nothing to hydrate".
    fs::remove_file(repo.root().join("app").join(CONFIG)).unwrap();
    repo.wtm()
        .args(["add", "unresolved", "--hydrate", "--no-setup"])
        .assert()
        .success()
        .stderr(predicates::str::contains("run `pub get` there"));
}
