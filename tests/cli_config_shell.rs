//! Config layering (.worktree.toml: path_template, setup.copy,
//! setup.commands, --no-setup), `config init`/`config path`, shell
//! integration (`init`, `completions`), and non-TTY / error UX.

mod common;

use std::path::{Path, PathBuf};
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
            predicate::str::contains("WTM_CD_FILE=\"$_wtm_cd_file\" command wtm")
                .and(predicate::str::contains("builtin cd -- \"$_wtm_target\"")),
        );
    }
}

/// The shells the wrapper tests drive, with the program each one runs. On
/// Windows that is Git for Windows' bash; zsh is Unix-only.
fn available_shells() -> Vec<(&'static str, PathBuf)> {
    ["bash", "zsh"]
        .into_iter()
        .filter_map(|sh| shell_program(sh).map(|program| (sh, program)))
        .collect()
}

#[cfg(unix)]
fn shell_program(name: &str) -> Option<PathBuf> {
    std::process::Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
        .then(|| PathBuf::from(name))
}

/// Git for Windows' `bash.exe`, beside the `sh.exe` that wtm runs commands
/// through. WSL's `bash.exe` in System32 is never used: it has another
/// filesystem.
#[cfg(windows)]
fn shell_program(name: &str) -> Option<PathBuf> {
    if name != "bash" {
        return None;
    }
    let sh = PathBuf::from(wtm::platform::shell().get_program());
    let bash = sh.parent()?.join("bash.exe");
    bash.is_file().then_some(bash)
}

/// Prints the working directory as a path wtm can compare: `pwd -W` gives the
/// Windows spelling in Git Bash.
fn pwd_command() -> &'static str {
    if cfg!(windows) {
        "pwd -W"
    } else {
        "pwd"
    }
}

fn shell_path_with(extra_dirs: &[&Path]) -> std::ffi::OsString {
    let mut dirs: Vec<std::path::PathBuf> = extra_dirs.iter().map(|p| p.to_path_buf()).collect();
    if let Some(existing) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(dirs).expect("join PATH")
}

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

    for (shell, program) in shells {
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
        let mut cmd = std::process::Command::new(&program);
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

#[test]
fn shell_wrapper_cds_for_add_cd_switch_and_dash_c_switch() {
    let wtm_bin = Path::new(env!("CARGO_BIN_EXE_wtm"));
    let wtm_dir = wtm_bin.parent().expect("wtm binary parent dir");
    let path_env = shell_path_with(&[wtm_dir]);

    let shells = available_shells();
    assert!(!shells.is_empty(), "expected at least bash or zsh");

    for (shell, program) in shells {
        let repo = TestRepo::new();
        let outside = repo.base().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let cache_dir = repo.base().join("xdg-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let pwd = pwd_command();
        let script = format!(
            r#"
eval "$(command wtm init {shell})"
wtm add feat --cd >/dev/null || exit 21
{pwd}
wtm switch main || exit 22
{pwd}
builtin cd -- "$OUTSIDE" || exit 23
wtm -C "$REPO_ROOT" switch feat || exit 24
{pwd}
builtin cd -- "$OUTSIDE" || exit 25
wtm --repo="$REPO_ROOT" switch main || exit 26
{pwd}
"#
        );
        let mut cmd = std::process::Command::new(&program);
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

#[test]
fn shell_wrapper_cd_handles_spaces_and_removes_its_temp_file() {
    let wtm_bin = Path::new(env!("CARGO_BIN_EXE_wtm"));
    let wtm_dir = wtm_bin.parent().expect("wtm binary parent dir");
    let path_env = shell_path_with(&[wtm_dir]);

    let shells = available_shells();
    assert!(!shells.is_empty(), "expected at least bash or zsh");

    for (shell, program) in shells {
        let repo = TestRepo::new();
        let feat = repo.base().join("dir with space").join("feat-sp");
        std::fs::create_dir_all(feat.parent().unwrap()).unwrap();
        repo.wtm()
            .args(["add", "feat-sp", "--path", feat.to_str().unwrap()])
            .assert()
            .success();
        let outside = repo.base().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let temp = repo.base().join("temp");
        std::fs::create_dir_all(&temp).unwrap();

        let pwd = pwd_command();
        // `mktemp -t` on macOS ignores `$TMPDIR`, which wtm uses to check the
        // cd file, so create the file in the private directory directly.
        let mktemp = if cfg!(target_os = "macos") {
            r#"mktemp() { command mktemp "$TMPDIR/wtm-cd.XXXXXX"; }"#
        } else {
            ""
        };
        let script = format!(
            r#"
{mktemp}
eval "$(command wtm init {shell})"
builtin cd -- "$OUTSIDE" || exit 41
wtm -C "$REPO_ROOT" switch feat-sp || exit 42
{pwd}
"#
        );
        let mut cmd = std::process::Command::new(&program);
        if shell == "zsh" {
            cmd.arg("-f");
        } else {
            cmd.args(["--norc", "--noprofile"]);
        }
        let out = cmd
            .args(["-c", &script])
            .current_dir(repo.root())
            .env("PATH", &path_env)
            .env("OUTSIDE", &outside)
            .env("REPO_ROOT", repo.root())
            .env("TMPDIR", &temp)
            .env("XDG_CACHE_HOME", repo.base().join("xdg-cache"))
            .env("WTM_CONFIG_DIR", repo.base().join("wtm-config"))
            .output()
            .expect("spawn shell");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{shell}: switch through the wrapper failed ({}):\nstdout:\n{stdout}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(
            canon(Path::new(stdout.trim())),
            canon(&feat),
            "{shell}: switch must cd into the path with spaces"
        );
        assert_eq!(
            std::fs::read_dir(&temp).unwrap().count(),
            0,
            "{shell}: the wrapper must remove its temp cd file"
        );
    }
}

#[cfg(unix)]
#[test]
fn zsh_init_caches_completions_when_newer_than_binary() {
    if !available_shells().iter().any(|(shell, _)| *shell == "zsh") {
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

#[test]
fn quoted_editor_path_with_spaces_passes_preflight() {
    let repo = TestRepo::new();
    let editor_dir = repo.base().join("editor tools");
    std::fs::create_dir(&editor_dir).unwrap();
    let editor = editor_dir.join("mock editor");
    common::write_executable_script(&editor, "#!/bin/sh\nexit 0\n");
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
fn shared_repo_setup_commands_never_run_and_do_not_stop_the_team() {
    let repo = TestRepo::new();
    repo.write_repo_config(
        r#"
[setup]
commands = ["touch should-not-run"]
"#,
    );

    repo.wtm().args(["add", "feat"]).assert().success().stderr(
        predicate::str::contains(".worktree.toml line 3")
            .and(predicate::str::contains("setup.commands"))
            .and(predicate::str::contains(".worktree.local.toml")),
    );
    let wt = repo.default_worktree_path("feat");
    assert!(wt.is_dir());
    assert!(!wt.join("should-not-run").exists());
}

#[test]
fn a_committed_local_config_never_runs_its_commands() {
    let repo = TestRepo::new();
    repo.commit_file(
        ".worktree.local.toml",
        "editor = \"touch editor-ran\"\n[setup]\ncommands = [\"touch setup-ran\"]\n",
    );
    repo.wtm()
        .args(["add", "feat"])
        .assert()
        .success()
        .stderr(predicate::str::contains("git rm --cached"));
    assert!(!repo
        .default_worktree_path("feat")
        .join("setup-ran")
        .exists());
    repo.wtm().args(["open", "feat"]).assert().failure();
}

#[test]
fn a_config_typo_warns_when_reading_and_keeps_stdout_clean() {
    let repo = TestRepo::new();
    for contents in [
        "path_templat = \"x\"\n",
        "editor = \"vim\"\n",
        "not toml [[[\n",
    ] {
        repo.write_repo_config(contents);
        let assert = repo
            .wtm()
            .args(["list", "--json"])
            .assert()
            .success()
            .stderr(predicate::str::contains(".worktree.toml line 1"));
        let rows: serde_json::Value =
            serde_json::from_str(&common::stdout_str(&assert)).expect("only JSON on stdout");
        assert_eq!(rows.as_array().unwrap().len(), 1);

        repo.wtm()
            .args(["list", "--quiet"])
            .assert()
            .success()
            .stderr(predicate::str::is_empty());
        repo.wtm().arg("path").assert().success();
        repo.wtm().args(["switch", "main"]).assert().success();
    }
}

#[test]
fn deleting_stops_when_the_protected_branches_can_not_be_read() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "release"]).assert().success();
    let wt = repo.default_worktree_path("release");
    let release_exists = || {
        repo.git(repo.root(), &["branch", "--list", "release"])
            .contains("release")
    };

    for contents in [
        "[prune]\nprotected_branches = \"release\"\n",
        "[prune]\nprotected_branch = [\"release\"]\n",
        "[prune\nprotected_branches = [\"release\"]\n",
    ] {
        repo.write_repo_config(contents);
        for args in [
            &["prune", "--merged"][..],
            &["prune", "--merged", "--force", "--json"],
            &["prune", "--merged", "--dry-run"],
            &["prune"],
            &["remove", "release", "--with-branch"],
            &["remove", "release"],
        ] {
            repo.wtm().args(args).assert().failure().stderr(
                predicate::str::contains("nothing was deleted")
                    .and(predicate::str::contains(".worktree.toml line")),
            );
            assert!(wt.is_dir() && release_exists(), "{contents} {args:?}");
        }
    }

    repo.write_repo_config("editor = \"vim\"\n");
    repo.wtm().args(["remove", "release"]).assert().success();
    assert!(!wt.exists());
}

#[cfg(unix)]
#[test]
fn confirmed_remove_reads_the_config_again() {
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let run_confirmed = |repo: &TestRepo, new_config: &str, args: &[&str]| -> (bool, String) {
        let (mut main_fd, mut child_fd) = (0, 0);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty fills both descriptors; each gets one owner below.
        let (mut master, child_in, child_out, child_err) = unsafe {
            let opened = libc::openpty(
                &mut main_fd,
                &mut child_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            );
            assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
            let in_fd = OwnedFd::from_raw_fd(child_fd);
            let out_fd = in_fd.try_clone().unwrap();
            let err_fd = in_fd.try_clone().unwrap();
            (std::fs::File::from_raw_fd(main_fd), in_fd, out_fd, err_fd)
        };

        let mut cmd = repo.hermetic_command(env!("CARGO_BIN_EXE_wtm"));
        for var in [
            "CI",
            "AGENT",
            "AI_AGENT",
            "CLAUDECODE",
            "CODEX_THREAD_ID",
            "CODEX_SANDBOX",
            "CURSOR_AGENT",
            "GEMINI_CLI",
            "OPENCODE",
        ] {
            cmd.env_remove(var);
        }
        // Make the PTY slave this child's controlling terminal so crossterm's
        // `/dev/tty` reads come from our master fd.
        // SAFETY: `setsid` and `ioctl(TIOCSCTTY)` are async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .env("TERM", "xterm-256color")
            .args(args)
            .current_dir(repo.root())
            .stdin(child_in)
            .stdout(child_out)
            .stderr(child_err)
            .spawn()
            .unwrap();
        // `cmd` still owns our copies of the child's end. Linux only ends the
        // reads below once every copy is closed.
        drop(cmd);

        let mut shown = Vec::new();
        let mut buf = [0u8; 256];
        let mut replied = false;
        loop {
            let n = master.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            shown.extend_from_slice(chunk);
            if chunk.windows(4).any(|w| w == b"\x1b[6n") {
                let _ = master.write_all(b"\x1b[1;1R");
                let _ = master.flush();
            }
            if !replied && String::from_utf8_lossy(&shown).contains("Remove it?") {
                // Modify the config while the confirmation prompt is open.
                repo.write_repo_config(new_config);
                master.write_all(b"y\r").unwrap();
                master.flush().unwrap();
                replied = true;
            }
        }
        assert!(
            replied,
            "expected confirmation prompt, got: {}",
            String::from_utf8_lossy(&shown)
        );
        let status = child.wait().unwrap();
        (
            status.success(),
            String::from_utf8_lossy(&shown).into_owned(),
        )
    };

    let repo = TestRepo::new();
    repo.wtm().args(["add", "release"]).assert().success();
    let wt = repo.default_worktree_path("release");
    let release_exists = || {
        repo.git(repo.root(), &["branch", "--list", "release"])
            .contains("release")
    };

    // Case 1: config becomes unreadable while confirmation is open.
    let (ok, output) = run_confirmed(
        &repo,
        "[prune]\nprotected_branch = [\"release\"]\n",
        &["remove", "rel"],
    );
    assert!(!ok, "must fail on unreadable config:\n{output}");
    assert!(
        output.contains("nothing was deleted"),
        "expected protected-branches error:\n{output}"
    );
    assert!(wt.is_dir() && release_exists());

    // Reset to a valid config and protect `release` while confirmation is open.
    repo.write_repo_config("");
    let (ok, output) = run_confirmed(
        &repo,
        "[prune]\nprotected_branches = [\"release\"]\n",
        &["remove", "rel", "--with-branch"],
    );
    assert!(!ok, "must refuse newly protected branch:\n{output}");
    assert!(
        output.contains("protected"),
        "expected protected-branch refusal:\n{output}"
    );
    assert!(wt.is_dir() && release_exists());
}

#[test]
fn creating_stops_when_the_place_for_it_can_not_be_read() {
    let repo = TestRepo::new();
    repo.write_repo_config("path_template = 3\n");
    repo.wtm()
        .args(["add", "feat"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("nothing was created"));
    assert!(!repo.default_worktree_path("feat").exists());
}

#[test]
fn a_local_config_never_shows_up_in_git_status() {
    let repo = TestRepo::new();
    repo.wtm().args(["add", "feat"]).assert().success();
    let wt = repo.default_worktree_path("feat");
    std::fs::write(
        repo.root().join(".worktree.local.toml"),
        "editor = \"vim\"\n",
    )
    .unwrap();

    repo.wtm_in(&wt)
        .args(["list", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"dirty\": true").not());
    assert_eq!(repo.git(repo.root(), &["status", "--porcelain"]), "");
}

// ---------------------------------------------------------------------------
// wtm config subcommands
// ---------------------------------------------------------------------------

#[test]
fn config_init_scaffolds_and_refuses_rerun() {
    let repo = TestRepo::new();

    repo.wtm().args(["config", "init"]).assert().success();
    std::fs::write(repo.root().join(".worktree.local.toml"), "").unwrap();
    assert_eq!(
        repo.git(repo.root(), &["status", "--porcelain"]).trim(),
        "?? .worktree.toml",
        "config init must also ignore the local file"
    );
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

// ---------------------------------------------------------------------------
// PowerShell wrapper (Windows PowerShell 5.1 and PowerShell 7)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod powershell {
    use super::*;

    /// Run inside each host after the wrapper is loaded. Paths and names come
    /// from environment variables, and the output is ASCII only, so the
    /// result reads the same in Windows PowerShell 5.1 and PowerShell 7.
    const CHECKS: &str = r#"
& wtm init powershell | Out-String | Invoke-Expression

$repo = $env:WTM_TEST_REPO
$outside = $env:WTM_TEST_OUTSIDE
$feat = $env:WTM_TEST_FEAT
$featName = $env:WTM_TEST_FEAT_NAME
$cdPath = $env:WTM_TEST_CD
$cdName = $env:WTM_TEST_CD_NAME
$tempDir = $env:TEMP
$script:failures = 0

function Here { (Get-Location).ProviderPath }
function Count-CdFiles { @(Get-ChildItem -LiteralPath $tempDir -Filter 'wtm-cd.*' -Force -ErrorAction SilentlyContinue).Count }
function Report([string]$name, [bool]$ok, [string]$detail = '') {
    if ($ok) {
        Write-Output ('ok:' + $name)
    } else {
        $script:failures++
        Write-Output ('FAIL:' + $name + ':' + [Uri]::EscapeDataString($detail))
    }
}

Set-Location -LiteralPath $repo
wtm switch $featName
Report 'switch-cd' ((Here) -eq $feat) ('pwd=' + (Here) + ' exit=' + $LASTEXITCODE)

Set-Location -LiteralPath $repo
wtm add $cdName --cd
Report 'add-cd' ((Here) -eq $cdPath) ('pwd=' + (Here) + ' exit=' + $LASTEXITCODE)

Set-Location -LiteralPath $outside
$before = Count-CdFiles
wtm -C $repo list | Out-Null
$after = Count-CdFiles
Report 'list-no-cd' ((Here) -eq $outside) ('pwd=' + (Here))
Report 'list-no-temp-file' ($before -eq $after -and $LASTEXITCODE -eq 0) ('before=' + $before + ' after=' + $after + ' exit=' + $LASTEXITCODE)

Set-Location -LiteralPath $outside
wtm -q -C $repo list
Report 'quiet-list-no-cd' ((Here) -eq $outside -and $LASTEXITCODE -eq 0) ('pwd=' + (Here) + ' exit=' + $LASTEXITCODE)

Set-Location -LiteralPath $outside
wtm -C $repo switch $featName
Report 'dash-c-switch-cd' ((Here) -eq $feat) ('pwd=' + (Here) + ' exit=' + $LASTEXITCODE)

Set-Location -LiteralPath $outside
wtm ('--repo=' + $repo) switch main
Report 'repo-equals-switch-cd' ((Here) -eq $repo) ('pwd=' + (Here) + ' exit=' + $LASTEXITCODE)

Set-Location -LiteralPath $outside
wtm -C $repo switch no-such-worktree
$rc = $LASTEXITCODE
Report 'failure-keeps-pwd' ((Here) -eq $outside) ('pwd=' + (Here))
Report 'failure-exit-code' ($rc -eq 1) ('exit=' + $rc)

$texts = @((TabExpansion2 'wtm sw' 6).CompletionMatches | ForEach-Object { $_.CompletionText })
Report 'completion-switch' ($texts -contains 'switch') ('matches=' + ($texts -join ','))

Report 'no-temp-file-left' ((Count-CdFiles) -eq 0) ('left=' + (Count-CdFiles))
exit $script:failures
"#;

    /// The `ok:` lines a passing run prints, in the order the checks run.
    const EXPECTED_OK: &[&str] = &[
        "ok:switch-cd",
        "ok:add-cd",
        "ok:list-no-cd",
        "ok:list-no-temp-file",
        "ok:quiet-list-no-cd",
        "ok:dash-c-switch-cd",
        "ok:repo-equals-switch-cd",
        "ok:failure-keeps-pwd",
        "ok:failure-exit-code",
        "ok:completion-switch",
        "ok:no-temp-file-left",
    ];

    /// Hosts that are installed. A missing host is skipped; an installed one
    /// that cannot run the checks fails the test.
    fn hosts() -> Vec<&'static str> {
        ["pwsh", "powershell"]
            .into_iter()
            .filter(|host| {
                let installed = std::process::Command::new(host)
                    .args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"])
                    .output()
                    .is_ok();
                if !installed {
                    eprintln!("skipping {host}: not installed");
                }
                installed
            })
            .collect()
    }

    #[test]
    fn wrapper_changes_directory_and_registers_completions() {
        let hosts = hosts();
        assert!(
            !hosts.is_empty(),
            "expected pwsh (PowerShell 7) or powershell (5.1) on PATH"
        );

        let repo = TestRepo::new();
        let wtm_dir = Path::new(env!("CARGO_BIN_EXE_wtm"))
            .parent()
            .expect("wtm binary parent dir")
            .to_path_buf();
        let path_env = shell_path_with(&[&wtm_dir]);

        // A worktree whose path has a space and a non-ASCII letter.
        let feat_name = "feat-café";
        let feat_path = repo.base().join("dir with é").join("café");
        std::fs::create_dir_all(feat_path.parent().unwrap()).unwrap();
        repo.wtm()
            .args(["add", feat_name, "--path", feat_path.to_str().unwrap()])
            .assert()
            .success();

        let outside = repo.base().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let script = repo.base().join("wtm-checks.ps1");
        std::fs::write(&script, CHECKS).unwrap();

        // Each host gets its own branch: the worktrees persist between hosts.
        for host in hosts {
            let cd_name = format!("feat-cd-{host}");
            let cd_path = repo.default_worktree_path(&cd_name);
            let temp = repo.base().join(format!("temp-{host}"));
            std::fs::create_dir_all(&temp).unwrap();
            let output = repo
                .hermetic_command(host)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .env("PATH", &path_env)
                .env("TEMP", &temp)
                .env("TMP", &temp)
                .env("WTM_TEST_REPO", repo.root())
                .env("WTM_TEST_OUTSIDE", &outside)
                .env("WTM_TEST_FEAT", &feat_path)
                .env("WTM_TEST_FEAT_NAME", feat_name)
                .env("WTM_TEST_CD", &cd_path)
                .env("WTM_TEST_CD_NAME", &cd_name)
                .output()
                .expect("spawn powershell");
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(
                output.status.success(),
                "{host}: checks failed ({}):\n{stdout}\n--- stderr:\n{stderr}",
                output.status
            );
            for expected in EXPECTED_OK {
                assert!(
                    stdout.lines().any(|line| line.trim() == *expected),
                    "{host}: missing `{expected}`:\n{stdout}\n--- stderr:\n{stderr}"
                );
            }
            let leftovers: Vec<_> = std::fs::read_dir(&temp)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with("wtm-cd."))
                .collect();
            assert!(
                leftovers.is_empty(),
                "{host}: wtm-cd files left in TEMP: {leftovers:?}"
            );
        }
    }
}
