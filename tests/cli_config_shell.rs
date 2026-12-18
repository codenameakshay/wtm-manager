//! Config layering (.worktree.toml: path_template, setup.copy,
//! setup.commands, --no-setup), `config init`/`config path`, shell
//! integration (`init`, `completions`), and non-TTY / error UX.

mod common;

use std::path::Path;
use std::time::Duration;

use common::{canon, stdout_str, TestRepo};
use predicates::prelude::*;

// ---------------------------------------------------------------------------
// Non-TTY and error UX
// ---------------------------------------------------------------------------

#[test]
fn remove_without_name_non_tty_fails_fast_instead_of_hanging() {
    let repo = TestRepo::new();
    repo.wtm()
        .arg("remove")
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .assert()
        .failure()
        .stderr(predicate::str::contains("requires a name argument"));
}

#[test]
fn path_without_args_prints_main_root() {
    let repo = TestRepo::new();
    let assert = repo.wtm().arg("path").assert().success();
    assert_eq!(
        canon(Path::new(stdout_str(&assert).trim())),
        canon(repo.root()),
        "`wtm path` inside the main repo must print the main root"
    );
}

#[test]
fn path_unknown_name_fails_helpfully() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["path", "nope"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("nope"));
}

// ---------------------------------------------------------------------------
// Shell integration
// ---------------------------------------------------------------------------

#[test]
fn init_emits_cd_file_shell_wrapper_for_zsh_and_bash() {
    let repo = TestRepo::new();
    for shell in ["zsh", "bash"] {
        repo.wtm().args(["init", shell]).assert().success().stdout(
            predicate::str::contains("WTM_CD_FILE=\"$cdfile\" command wtm")
                .and(predicate::str::contains("builtin cd -- \"$target\"")),
        );
    }
}

#[cfg(unix)]
fn available_shells() -> Vec<&'static str> {
    ["bash", "zsh"]
        .into_iter()
        .filter(|sh| {
            std::process::Command::new(sh)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .collect()
}

#[cfg(unix)]
fn shell_path_with(extra_dirs: &[&Path]) -> std::ffi::OsString {
    let mut dirs: Vec<std::path::PathBuf> = extra_dirs.iter().map(|p| p.to_path_buf()).collect();
    if let Some(existing) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(dirs).expect("join PATH")
}

#[cfg(unix)]
#[test]
fn shell_wrapper_bypasses_mktemp_for_non_cd_commands() {
    let repo = TestRepo::new();
    let wtm_bin = Path::new(env!("CARGO_BIN_EXE_wtm"));
    let wtm_dir = wtm_bin.parent().expect("wtm binary parent dir");

    let trap_bin = repo.base().join("trap-bin");
    std::fs::create_dir_all(&trap_bin).unwrap();
    common::write_executable_script(
        &trap_bin.join("mktemp"),
        "#!/bin/sh\necho 'mktemp must not be called for non-cd commands' >&2\nexit 99\n",
    );
    let cache_dir = repo.base().join("xdg-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let path_env = shell_path_with(&[&trap_bin, wtm_dir]);

    let shells = available_shells();
    assert!(!shells.is_empty(), "expected at least bash or zsh");

    for shell in shells {
        let script = format!(
            r#"
eval "$(command wtm init {shell})"
wtm --version >/dev/null || exit 11
wtm -V >/dev/null || exit 12
wtm path >/dev/null || exit 13
wtm list --fast --json >/dev/null || exit 14
wtm -C "$REPO_ROOT" list --fast >/dev/null || exit 15
wtm --repo="$REPO_ROOT" path >/dev/null || exit 16
"#
        );
        let mut cmd = std::process::Command::new(shell);
        if shell == "zsh" {
            cmd.arg("-f");
        } else {
            cmd.args(["--norc", "--noprofile"]);
        }
        let out = cmd
            .args(["-c", &script])
            .current_dir(repo.root())
            .env("PATH", &path_env)
            .env("REPO_ROOT", repo.root())
            .env("XDG_CACHE_HOME", &cache_dir)
            .env("WTM_CONFIG_DIR", repo.base().join("wtm-config"))
            .output()
            .expect("spawn shell");
        assert!(
            out.status.success(),
            "{shell} non-cd bypass failed ({}):\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.stderr.is_empty(),
            "{shell} wrapper emitted unexpected stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn shell_wrapper_cds_for_add_cd_switch_and_dash_c_switch() {
    let wtm_bin = Path::new(env!("CARGO_BIN_EXE_wtm"));
    let wtm_dir = wtm_bin.parent().expect("wtm binary parent dir");
    let path_env = shell_path_with(&[wtm_dir]);

    let shells = available_shells();
    assert!(!shells.is_empty(), "expected at least bash or zsh");

    for shell in shells {
        let repo = TestRepo::new();
        let outside = repo.base().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let cache_dir = repo.base().join("xdg-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let script = format!(
            r#"
eval "$(command wtm init {shell})"
wtm add feat --cd >/dev/null || exit 21
pwd
wtm switch main || exit 22
pwd
builtin cd -- "$OUTSIDE" || exit 23
wtm -C "$REPO_ROOT" switch feat || exit 24
pwd
builtin cd -- "$OUTSIDE" || exit 25
wtm --repo="$REPO_ROOT" switch main || exit 26
pwd
"#
        );
        let mut cmd = std::process::Command::new(shell);
        if shell == "zsh" {
            cmd.arg("-f");
        } else {
            cmd.args(["--norc", "--noprofile"]);
        }
        let out = cmd
            .args(["-c", &script])
            .current_dir(repo.root())
            .env("PATH", &path_env)
            .env("REPO_ROOT", repo.root())
            .env("OUTSIDE", &outside)
            .env("XDG_CACHE_HOME", &cache_dir)
            .env("WTM_CONFIG_DIR", repo.base().join("wtm-config"))
            .output()
            .expect("spawn shell");
        assert!(
            out.status.success(),
            "{shell} cd-on-exit failed ({}):\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let stdout = String::from_utf8(out.stdout).expect("utf-8 stdout");
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines.len(),
            4,
            "{shell} expected 4 pwd lines, got: {lines:?}"
        );

        let feat_path = canon(&repo.default_worktree_path("feat"));
        let main_path = canon(repo.root());
        assert_eq!(canon(Path::new(lines[0])), feat_path, "{shell} add --cd");
        assert_eq!(canon(Path::new(lines[1])), main_path, "{shell} switch main");
        assert_eq!(
            canon(Path::new(lines[2])),
            feat_path,
            "{shell} -C <dir> switch feat"
        );
        assert_eq!(
            canon(Path::new(lines[3])),
            main_path,
            "{shell} --repo=<dir> switch main"
        );
    }
}

#[cfg(unix)]
#[test]
fn zsh_init_caches_completions_when_newer_than_binary() {
    if !available_shells().contains(&"zsh") {
        return;
    }
    let repo = TestRepo::new();
    let wtm_bin = Path::new(env!("CARGO_BIN_EXE_wtm"));
    let wtm_dir = wtm_bin.parent().expect("wtm binary parent dir");
    let path_env = shell_path_with(&[wtm_dir]);
    let cache_dir = repo.base().join("xdg-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();

    // First init populates the cache file.
    let out = std::process::Command::new("zsh")
        .args(["-f", "-c", r#"eval "$(command wtm init zsh)""#])
        .env("PATH", &path_env)
        .env("XDG_CACHE_HOME", &cache_dir)
        .output()
        .expect("spawn zsh");
    assert!(out.status.success());

    let comp_file = cache_dir.join("wtm").join("_wtm");
    let first = std::fs::read_to_string(&comp_file).expect("cached completion file");
    assert!(first.contains("_wtm"), "first init must generate _wtm");

    // Overwrite with a newer sentinel; second init must reuse the cached file.
    std::fs::write(&comp_file, "# cached-sentinel\n").unwrap();
    let out = std::process::Command::new("zsh")
        .args(["-f", "-c", r#"eval "$(command wtm init zsh)""#])
        .env("PATH", &path_env)
        .env("XDG_CACHE_HOME", &cache_dir)
        .output()
        .expect("spawn zsh");
    assert!(out.status.success());
    assert_eq!(
        std::fs::read_to_string(&comp_file).unwrap(),
        "# cached-sentinel\n",
        "warm zsh init must skip regenerating completions when cache is up to date"
    );
}

// ---------------------------------------------------------------------------
// cd-on-exit (WTM_CD_FILE) mechanism
// ---------------------------------------------------------------------------

#[test]
fn switch_writes_cd_file_when_wrapper_is_active() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "feat"]).assert().success();

    let cd_file = repo.base().join("wtm-cd.switch");
    std::fs::write(&cd_file, "").unwrap();
    let assert = repo
        .wtm()
        .env("WTM_CD_FILE", &cd_file)
        .args(["switch", "feat"])
        .assert()
        .success();

    let recorded = std::fs::read_to_string(&cd_file).expect("switch must write the cd file");
    let recorded = recorded.strip_suffix('.').expect("cd sentinel");
    assert_eq!(
        canon(Path::new(recorded)),
        canon(&repo.default_worktree_path("feat")),
        "cd file must hold the target worktree path"
    );
    assert!(
        stdout_str(&assert).trim().is_empty(),
        "with the wrapper active, stdout stays empty (the cd file carries the path)"
    );
}

#[test]
fn switch_print_path_prints_even_with_cd_file() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "feat"]).assert().success();

    let cd_file = repo.base().join("wtm-cd.print");
    std::fs::write(&cd_file, "").unwrap();
    let assert = repo
        .wtm()
        .env("WTM_CD_FILE", &cd_file)
        .args(["switch", "feat", "--print-path"])
        .assert()
        .success();

    assert_eq!(
        canon(Path::new(stdout_str(&assert).trim())),
        canon(&repo.default_worktree_path("feat")),
        "--print-path must keep printing the path for scripts"
    );
    assert!(cd_file.is_file(), "the cd file is still written");
}

#[test]
fn switch_without_wrapper_prints_path_and_init_hint() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "feat"]).assert().success();

    let assert = repo
        .wtm()
        .args(["switch", "feat"])
        .assert()
        .success()
        .stderr(predicate::str::contains("wtm init"));
    assert_eq!(
        canon(Path::new(stdout_str(&assert).trim())),
        canon(&repo.default_worktree_path("feat"))
    );
}

#[test]
fn add_cd_writes_cd_file_when_wrapper_is_active() {
    let repo = TestRepo::new();
    let cd_file = repo.base().join("wtm-cd.add");
    std::fs::write(&cd_file, "").unwrap();
    repo.wtm()
        .env("WTM_CD_FILE", &cd_file)
        .args(["add", "feat", "--cd"])
        .assert()
        .success();

    let recorded = std::fs::read_to_string(&cd_file).expect("add --cd must write the cd file");
    let recorded = recorded.strip_suffix('.').expect("cd sentinel");
    assert_eq!(
        canon(Path::new(recorded)),
        canon(&repo.default_worktree_path("feat"))
    );
}

#[test]
fn add_cd_does_not_request_switch_when_setup_fails() {
    let repo = TestRepo::new();
    std::fs::write(
        repo.root().join(".worktree.local.toml"),
        "[setup]\ncommands = [\"exit 7\"]\n",
    )
    .unwrap();
    let cd_file = repo.base().join("wtm-cd.failed-setup");
    std::fs::write(&cd_file, "").unwrap();

    repo.wtm()
        .env("WTM_CD_FILE", &cd_file)
        .args(["add", "failed-setup", "--cd"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("setup step failed"));

    assert!(
        std::fs::read(&cd_file).unwrap().is_empty(),
        "failed setup must leave the shell handoff empty"
    );
    assert!(repo.default_worktree_path("failed-setup").is_dir());
}

#[test]
fn quiet_add_and_remove_emit_no_success_or_git_progress() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["--quiet", "add", "silent"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::is_empty());
    repo.wtm()
        .args(["--quiet", "remove", "silent"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::is_empty());
}

#[test]
fn invalid_editor_is_reported_before_success() {
    let repo = TestRepo::new();
    std::fs::write(
        repo.root().join(".worktree.local.toml"),
        "editor = \"definitely-not-a-real-wtm-editor\"\n",
    )
    .unwrap();
    repo.wtm()
        .args(["open", "main"])
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(
            predicate::str::contains("editor command is not available")
                .and(predicate::str::contains("opened").not()),
        );
}

#[cfg(unix)]
#[test]
fn quoted_editor_path_with_spaces_passes_preflight() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TestRepo::new();
    let editor_dir = repo.base().join("editor tools");
    std::fs::create_dir(&editor_dir).unwrap();
    let editor = editor_dir.join("mock editor");
    std::fs::write(&editor, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let command = format!("'{}' --reuse-window", editor.display());
    std::fs::write(
        repo.root().join(".worktree.local.toml"),
        format!("editor = {:?}\n", command),
    )
    .unwrap();

    repo.wtm()
        .args(["open", "main"])
        .assert()
        .success()
        .stderr(predicate::str::contains("opened"));
}

// ---------------------------------------------------------------------------
// Bare `wtm` in non-TTY contexts
// ---------------------------------------------------------------------------

#[test]
fn bare_wtm_non_tty_prints_help_and_exits_zero() {
    let repo = TestRepo::new();
    repo.wtm()
        .write_stdin("")
        .timeout(Duration::from_secs(10))
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage").and(predicate::str::contains("wtm")));
}

#[test]
fn completions_emit_shell_scripts() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["completions", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::contains("_wtm"));
    repo.wtm()
        .args(["completions", "fish"])
        .assert()
        .success()
        .stdout(predicate::str::contains("complete"));
}

#[test]
fn init_fish_has_no_wrapper_yet() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["init", "fish"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("completions fish"));
}

// ---------------------------------------------------------------------------
// Repo config: path_template
// ---------------------------------------------------------------------------

#[test]
fn repo_config_relative_path_template_lands_under_main_root() {
    let repo = TestRepo::new();
    repo.write_repo_config("path_template = \"wts/{slug}\"\n");

    repo.wtm()
        .args(["add", "feat/slug-test"])
        .assert()
        .success();

    // Relative template => under the main root; {slug} turns '/' into '-'.
    let wt = canon(&repo.root().join("wts").join("feat-slug-test"));
    assert!(wt.is_dir(), "worktree must land at wts/feat-slug-test");
    assert_eq!(
        repo.git(&wt, &["branch", "--show-current"]).trim(),
        "feat/slug-test",
        "the branch keeps its raw (slashed) name"
    );
}

// ---------------------------------------------------------------------------
// Repo config: setup.copy + setup.commands
// ---------------------------------------------------------------------------

const SETUP_CONFIG: &str = r#"
[setup]
copy = [{ path = ".env" }]
"#;

const LOCAL_SETUP_CONFIG: &str = r#"
[setup]
commands = ["touch setup-ran"]
"#;

#[test]
fn setup_copies_files_and_runs_commands_in_new_worktree() {
    let repo = TestRepo::new();
    // Untracked file in the main worktree, copied by setup.copy.
    std::fs::write(repo.root().join(".env"), "SECRET=1\n").unwrap();
    repo.write_repo_config(SETUP_CONFIG);
    std::fs::write(repo.root().join(".worktree.local.toml"), LOCAL_SETUP_CONFIG).unwrap();

    repo.wtm().args(["add", "with-setup"]).assert().success();

    let wt = canon(&repo.default_worktree_path("with-setup"));
    assert_eq!(
        std::fs::read_to_string(wt.join(".env")).expect(".env must be copied into the worktree"),
        "SECRET=1\n"
    );
    assert!(
        wt.join("setup-ran").is_file(),
        "setup commands must run with cwd = the new worktree"
    );
}

#[test]
fn no_setup_skips_copy_and_commands() {
    let repo = TestRepo::new();
    std::fs::write(repo.root().join(".env"), "SECRET=1\n").unwrap();
    repo.write_repo_config(SETUP_CONFIG);
    std::fs::write(repo.root().join(".worktree.local.toml"), LOCAL_SETUP_CONFIG).unwrap();

    repo.wtm()
        .args(["add", "without-setup", "--no-setup"])
        .assert()
        .success();

    let wt = canon(&repo.default_worktree_path("without-setup"));
    assert!(wt.is_dir());
    assert!(
        !wt.join(".env").exists(),
        "--no-setup must skip setup.copy entries"
    );
    assert!(
        !wt.join("setup-ran").exists(),
        "--no-setup must skip setup.commands"
    );
}

#[test]
fn shared_repo_setup_commands_are_rejected_with_actionable_error() {
    let repo = TestRepo::new();
    repo.write_repo_config(
        r#"
[setup]
commands = ["touch should-not-run"]
"#,
    );

    repo.wtm()
        .args(["add", "blocked"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains(".worktree.toml")
                .and(predicate::str::contains("setup.commands"))
                .and(predicate::str::contains(".worktree.local.toml")),
        );
}

// ---------------------------------------------------------------------------
// wtm config subcommands
// ---------------------------------------------------------------------------

#[test]
fn config_init_scaffolds_and_refuses_rerun() {
    let repo = TestRepo::new();

    repo.wtm().args(["config", "init"]).assert().success();
    assert!(
        repo.root().join(".worktree.toml").is_file(),
        "config init must scaffold .worktree.toml at the repo root"
    );

    repo.wtm()
        .args(["config", "init"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("exist"));
}

#[test]
fn config_path_prints_config_locations() {
    let repo = TestRepo::new();
    repo.wtm()
        .args(["config", "path"])
        .assert()
        .success()
        .stdout(predicate::str::contains("config.toml"));
}
