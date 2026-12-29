//! What someone new sees in a terminal: shell setup in real shells, and
//! errors that say what to do next.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
use common::canon;
use common::{stdout_str, TestRepo};
use predicates::prelude::*;

const WTM: &str = env!("CARGO_BIN_EXE_wtm");

#[cfg(unix)]
fn installed(shell: &str) -> bool {
    Command::new(shell)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// `PATH` with the tested `wtm` first.
fn path_with_wtm() -> std::ffi::OsString {
    let mut dirs = vec![Path::new(WTM).parent().unwrap().to_path_buf()];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    std::env::join_paths(dirs).unwrap()
}

/// An empty home folder with a space in its name.
fn empty_home(repo: &TestRepo) -> PathBuf {
    let home = repo.base().join("my home");
    fs::create_dir(&home).unwrap();
    // Ubuntu's /etc/bash.bashrc prints a sudo notice without this file.
    fs::write(home.join(".hushlogin"), "").unwrap();
    home
}

/// `program` as the owner of `home` would start it.
fn command_at(repo: &TestRepo, home: &Path, program: &str) -> Command {
    let mut cmd = repo.hermetic_command(program);
    cmd.env("HOME", home)
        .env("PATH", path_with_wtm())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("ZDOTDIR")
        .env_remove("SHELL")
        .env_remove("WTM_CD_FILE")
        // Ubuntu's /etc/zsh/zshrc runs compinit, which can ask a question.
        .env("skip_global_compinit", "1");
    cmd
}

fn install(repo: &TestRepo, home: &Path, args: &[&str]) -> String {
    let out = command_at(repo, home, WTM)
        .args(["init", "--install"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[cfg(unix)]
fn bash_file() -> &'static str {
    if cfg!(target_os = "macos") {
        ".bash_profile"
    } else {
        ".bashrc"
    }
}

/// A switch into a folder with spaces, a failed switch, a plain command, and
/// removing the worktree the shell is in, all through the wrapper that a new shell loads.
#[cfg(unix)]
fn check_wrapper(shell: &str, args: &[&str], script: &str, repo: &TestRepo, home: &Path) {
    let feat = repo.base().join("dir with space").join("feat");
    repo.wtm()
        .args(["add", "feat", "--path", feat.to_str().unwrap()])
        .assert()
        .success();
    // Read now: the script removes the folder.
    let feat_shown = canon(&feat).display().to_string();
    let temp = repo.base().join("temp");
    let outside = repo.base().join("outside");
    fs::create_dir(&temp).unwrap();
    fs::create_dir(&outside).unwrap();

    let out = command_at(repo, home, shell)
        .args(args)
        .arg(script)
        .env("REPO", repo.root())
        .env("OUTSIDE", &outside)
        .env("TMPDIR", &temp)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let shown = format!(
        "{shell}:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{shown}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{shown}");
    assert!(
        feat_shown.ends_with(lines[0].trim_start_matches("/private")),
        "{shown}"
    );
    assert_eq!(lines[1], "failed with 1", "{shown}");
    assert_eq!(canon(Path::new(lines[2])), canon(repo.root()), "{shown}");
    // `wtm rm` from inside the worktree moves the shell to the main one.
    assert_eq!(canon(Path::new(lines[3])), canon(repo.root()), "{shown}");
    assert!(!feat.exists(), "{shown}");
    assert!(shown.contains("named 'nope'"), "{shown}");
    assert_eq!(fs::read_dir(&temp).unwrap().count(), 0, "{shown}");
}

#[cfg(unix)]
const POSIX_SCRIPT: &str = r#"
mktemp() { command mktemp "$TMPDIR/wtm-cd.XXXXXX"; }
builtin cd -- "$OUTSIDE" || exit 41
wtm -C "$REPO" switch feat || exit 42
pwd
wtm switch nope
echo "failed with $?"
wtm path main || exit 43
wtm -q rm feat || exit 44
pwd
"#;

#[cfg(unix)]
#[test]
fn installed_setup_works_in_a_new_shell() {
    let fish = POSIX_SCRIPT
        .replace(
            r#"mktemp() { command mktemp "$TMPDIR/wtm-cd.XXXXXX"; }"#,
            r#"function mktemp; command mktemp "$TMPDIR/wtm-cd.XXXXXX"; end"#,
        )
        .replace("$?", "$status")
        .replace("||", "; or");
    let shells: [(&str, &[&str], &str, &str); 3] = [
        ("zsh", &["-i", "-c"], POSIX_SCRIPT, ".zshrc"),
        (
            "bash",
            if cfg!(target_os = "macos") {
                &["--login", "-c"]
            } else {
                &["-i", "-c"]
            },
            POSIX_SCRIPT,
            bash_file(),
        ),
        ("fish", &["-c"], &fish, ".config/fish/config.fish"),
    ];
    for (shell, args, script, file) in shells {
        if !installed(shell) {
            eprintln!("skipped: {shell} is not installed");
            continue;
        }
        let repo = TestRepo::new();
        let home = empty_home(&repo);

        let first = install(&repo, &home, &[shell]);
        let text = fs::read_to_string(home.join(file)).unwrap();
        assert!(first.contains(&format!("~/{file}")), "{first}");
        for line in text.lines() {
            assert!(first.contains(line), "must show {line:?}:\n{first}");
        }

        let second = install(&repo, &home, &[shell]);
        assert!(second.contains("Nothing to change"), "{second}");
        assert_eq!(fs::read_to_string(home.join(file)).unwrap(), text);

        check_wrapper(shell, args, script, &repo, &home);
    }
}

#[cfg(unix)]
#[test]
fn nushell_setup_works() {
    if !installed("nu") {
        eprintln!("skipped: nu is not installed");
        return;
    }
    let repo = TestRepo::new();
    let home = empty_home(&repo);
    let setup = repo.wtm().args(["init", "nushell"]).assert().success();
    let file = home.join("wtm.nu");
    fs::write(&file, stdout_str(&setup)).unwrap();
    let script = format!(
        "source '{}'
cd $env.OUTSIDE
wtm -C $env.REPO switch feat
print $env.PWD
try {{ wtm switch nope }}
print $'failed with ($env.LAST_EXIT_CODE)'
wtm path main
wtm -q rm feat
print $env.PWD",
        file.display()
    );
    check_wrapper("nu", &["-n", "-c"], &script, &repo, &home);

    // Non-cd add, --print-path, and `rm --json` must pass stdout into Nushell
    // pipelines, and `add --cd` must still print its message and change folders.
    let pipe_script = format!(
        "source '{}'
cd $env.OUTSIDE
let created = (wtm -C $env.REPO add nu-json --json | from json)
print $created.name
let p = (wtm -C $env.REPO switch nu-json --print-path | str trim)
print $p
let removed = (wtm -C $env.REPO rm nu-json --json | from json)
print $removed.ok
wtm -C $env.REPO add nu-cd --cd
print $env.PWD",
        file.display()
    );
    let out = command_at(&repo, &home, "nu")
        .args(["-n", "-c", &pipe_script])
        .env("REPO", repo.root())
        .env("OUTSIDE", repo.base())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let shown = format!(
        "nu pipe:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{shown}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "{shown}");
    assert_eq!(lines[0], "nu-json", "{shown}");
    // The script has removed this folder, so only its name can be compared.
    assert!(Path::new(lines[1]).ends_with("nu-json"), "{shown}");
    assert_eq!(lines[2], "true", "{shown}");
    assert!(lines[3].contains("Created worktree 'nu-cd'"), "{shown}");
    assert_eq!(
        canon(Path::new(lines[4])),
        canon(&repo.default_worktree_path("nu-cd")),
        "{shown}"
    );
}

#[cfg(unix)]
#[test]
fn wrappers_handle_trailing_newlines_readonly_vars_and_rm_override() {
    let repo = TestRepo::new();
    let home = empty_home(&repo);
    let trail = repo.base().join("dir-trailing-nl\n");
    repo.wtm()
        .args(["add", "nl-trail", "--path", trail.to_str().unwrap()])
        .assert()
        .success();
    let outside = repo.base().join("outside");
    fs::create_dir(&outside).unwrap();

    for shell in ["zsh", "bash"] {
        if !installed(shell) {
            continue;
        }
        let script = r#"
eval "$(command wtm init "$TARGET_SHELL")"
readonly target="keep_target" cdfile="keep_cdfile"
rm() { echo "USER_RM_CALLED" >&2; return 99; }
builtin cd -- "$OUTSIDE" || exit 41
wtm -C "$REPO" switch nl-trail || exit 42
[ "$PWD" = "$EXPECTED" ] || exit 43
[ "$target" = "keep_target" ] && [ "$cdfile" = "keep_cdfile" ] || exit 44
"#;
        let out = command_at(&repo, &home, shell)
            .args(["-c", script])
            .env("TARGET_SHELL", shell)
            .env("REPO", repo.root())
            .env("OUTSIDE", &outside)
            .env("EXPECTED", canon(&trail))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{shell}: {stderr}");
        assert!(!stderr.contains("USER_RM_CALLED"), "{shell}: {stderr}");
    }

    if installed("fish") {
        let script = r#"
command wtm init fish | source
cd -- "$OUTSIDE" ; or exit 41
wtm -C "$REPO" switch nl-trail ; or exit 42
test "$PWD" = "$EXPECTED" ; or exit 43
"#;
        let out = command_at(&repo, &home, "fish")
            .args(["-c", script])
            .env("REPO", repo.root())
            .env("OUTSIDE", &outside)
            .env("EXPECTED", canon(&trail))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "fish: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn install_keeps_what_the_startup_file_already_has() {
    let repo = TestRepo::new();
    let home = empty_home(&repo);
    let rc = home.join(".zshrc");

    fs::write(
        &rc,
        "# try: wtm init zsh\nexport A=1 # note about wtm init zsh",
    )
    .unwrap();
    install(&repo, &home, &["zsh"]);
    let text = fs::read_to_string(&rc).unwrap();
    assert!(
        text.starts_with("# try: wtm init zsh\nexport A=1 # note about wtm init zsh\n\n# wtm"),
        "{text}"
    );
    assert!(
        text.ends_with("eval \"$(command wtm init zsh)\"\n"),
        "{text}"
    );

    let by_hand = "eval \"$(wtm init zsh)\"\n";
    fs::write(&rc, by_hand).unwrap();
    install(&repo, &home, &["zsh"]);
    assert_eq!(fs::read_to_string(&rc).unwrap(), by_hand);
}

#[cfg(unix)]
#[test]
fn install_follows_a_symlinked_startup_file_and_zdotdir() {
    let repo = TestRepo::new();
    let home = empty_home(&repo);
    let dotfiles = home.join("dot files");
    fs::create_dir(&dotfiles).unwrap();
    fs::write(dotfiles.join("zshrc"), "").unwrap();
    std::os::unix::fs::symlink(dotfiles.join("zshrc"), dotfiles.join(".zshrc")).unwrap();

    let out = command_at(&repo, &home, WTM)
        .args(["init", "--install"])
        .env("SHELL", "/usr/local/bin/zsh")
        .env("ZDOTDIR", &dotfiles)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(fs::symlink_metadata(dotfiles.join(".zshrc"))
        .unwrap()
        .is_symlink());
    assert!(fs::read_to_string(dotfiles.join("zshrc"))
        .unwrap()
        .contains("wtm init zsh"));
    assert!(!home.join(".zshrc").exists());
}

/// macOS terminals start login shells, which only read `.bashrc` when the
/// login file loads it.
#[cfg(target_os = "macos")]
#[test]
fn install_picks_the_bash_file_that_new_terminals_read() {
    for (login, text, target) in [
        (".bash_profile", ". ~/.bashrc\n", ".bashrc"),
        (".bash_profile", "# . ~/.bashrc\n", ".bash_profile"),
        (
            ".bash_profile",
            "export A=1 # see .bashrc\n",
            ".bash_profile",
        ),
        (".profile", "export A=1\n", ".profile"),
    ] {
        let repo = TestRepo::new();
        let home = empty_home(&repo);
        fs::write(home.join(login), text).unwrap();
        install(&repo, &home, &["bash"]);
        let written = fs::read_to_string(home.join(target)).unwrap();
        assert!(written.contains("wtm init bash"), "{login} {text:?}");
    }
}

#[test]
fn install_says_what_to_do_when_it_cannot() {
    let repo = TestRepo::new();
    let home = empty_home(&repo);
    let run = |shell: Option<&str>, args: &[&str]| {
        let mut cmd = command_at(&repo, &home, WTM);
        cmd.args(["init", "--install"]).args(args);
        if let Some(shell) = shell {
            cmd.env("SHELL", shell);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        String::from_utf8(out.stderr).unwrap()
    };
    assert!(run(Some("/bin/tcsh"), &[]).contains("wtm init --install zsh"));
    assert!(run(None, &["nu"]).contains("wtm init nushell | save"));

    // Unsupported shell gives its instructions even if HOME is empty.
    let no_home_nu = command_at(&repo, &home, WTM)
        .args(["init", "--install", "nu"])
        .env("HOME", "")
        .env_remove("USERPROFILE")
        .output()
        .unwrap();
    assert!(!no_home_nu.status.success());
    assert!(String::from_utf8_lossy(&no_home_nu.stderr).contains("wtm init nushell | save"));

    fs::create_dir(home.join(".zshrc")).unwrap();
    let stderr = run(None, &["zsh"]);
    assert!(
        stderr.contains("~") && stderr.contains("command wtm init zsh"),
        "{stderr}"
    );

    // A read-only startup file that is already set up needs no change.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro_home = repo.base().join("ro home");
        fs::create_dir(&ro_home).unwrap();
        let rc = ro_home.join(".zshrc");
        fs::write(&rc, "eval \"$(command wtm init zsh)\"\n").unwrap();
        fs::set_permissions(&rc, fs::Permissions::from_mode(0o444)).unwrap();

        let ok = install(&repo, &ro_home, &["zsh"]);
        assert!(ok.contains("Nothing to change"), "{ok}");
        fs::set_permissions(&rc, fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn no_repository_error_ends_with_a_next_step() {
    let repo = TestRepo::new();
    let outside = repo.base().join("outside");
    fs::create_dir(&outside).unwrap();
    repo.wtm_in(&outside).arg("list").assert().code(1).stderr(
        predicate::str::starts_with("error: not inside a git repository (searched from ")
            .and(predicate::str::contains("\nhint: "))
            .and(predicate::str::contains("cd ~/code/my-app")),
    );
    repo.wtm()
        .args(["-C", outside.to_str().unwrap(), "list"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("\nhint: `-C` needs a folder"));
}

#[test]
fn switch_to_a_branch_without_a_worktree_says_how_to_create_it() {
    let repo = TestRepo::new();
    repo.git(repo.root(), &["branch", "team/lonely"]);
    repo.wtm()
        .args(["switch", "team/lonely"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "no worktree named 'team/lonely' was found, but that branch exists\nhint: create its worktree with `wtm add team/lonely --cd`",
        ));
    repo.wtm()
        .args(["remove", "team/lonely"])
        .assert()
        .code(1)
        .stderr(
            predicate::str::contains("but that branch exists")
                .and(predicate::str::contains("wtm add").not()),
        );
    repo.wtm()
        .args(["switch", "nothing"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "no worktree or branch named 'nothing' was found",
        ));
}

#[test]
fn a_mistyped_command_never_suggests_a_delete_command() {
    let repo = TestRepo::new();
    for typo in [
        "upgrad", "move", "prunee", "remov", "removee", "clen", "cleanup", "rmm",
    ] {
        let assert = repo.wtm().arg(typo).assert().code(2);
        let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
        assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
        assert!(!stderr.contains("\n\n\n"), "{stderr:?}");
        for name in ["'remove'", "'rm'", "'prune'", "'clean'"] {
            assert!(!stderr.contains(name), "{typo}: {stderr}");
        }
    }
    repo.wtm()
        .arg("swich")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("'switch'"));
    repo.wtm()
        .args(["host", "prun"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("'prune'").not());
}

/// Run `wtm` in a terminal of 80 columns and return what it shows.
#[cfg(unix)]
fn in_terminal(repo: &TestRepo, dir: &Path, args: &[&str]) -> String {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};

    let (mut main_fd, mut child_fd) = (0, 0);
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills both descriptors, and each gets one owner below.
    let (mut terminal, child_end) = unsafe {
        let opened = libc::openpty(
            &mut main_fd,
            &mut child_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        );
        assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
        (
            fs::File::from_raw_fd(main_fd),
            OwnedFd::from_raw_fd(child_fd),
        )
    };
    let mut child = repo
        .hermetic_command(WTM)
        .args(args)
        .current_dir(dir)
        .stdout(child_end)
        .spawn()
        .unwrap();
    let mut shown = Vec::new();
    // Linux reports an error instead of the end once the child is gone.
    let _ = terminal.read_to_end(&mut shown);
    assert!(child.wait().unwrap().success());
    String::from_utf8(shown).unwrap().replace('\r', "")
}

#[cfg(unix)]
#[test]
fn list_in_a_terminal_shows_where_you_are() {
    let repo = TestRepo::new();
    let folder = repo.base().join("a-long-folder-name-that-does-not-fit");
    for (branch, date) in [("older", "2030-01-01"), ("newer", "2031-01-01")] {
        let path = folder.join(branch);
        repo.add_worktree_raw(branch, &path);
        let status = repo
            .hermetic_command("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["commit", "--allow-empty", "-qm", branch])
            .env("GIT_COMMITTER_DATE", format!("{date}T00:00:00Z"))
            .current_dir(&path)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let inside = folder.join("older").join("src");
    fs::create_dir(&inside).unwrap();

    for args in [&["list"][..], &["list", "--fast"]] {
        let shown = in_terminal(&repo, &inside, args);
        let names: Vec<&str> = shown
            .lines()
            .skip(1)
            .map(|line| {
                line.split("  ")
                    .find(|part| !part.trim().is_empty())
                    .unwrap()
                    .trim()
            })
            .collect();
        assert_eq!(names, ["main [main]", "newer", "* older"], "{shown}");
        assert!(shown.lines().all(|l| l.chars().count() <= 80), "{shown}");
    }
    let elsewhere = in_terminal(
        &repo,
        repo.base(),
        &["-C", repo.root().to_str().unwrap(), "list"],
    );
    assert!(!elsewhere.contains('*'), "{elsewhere}");
}

#[test]
fn piped_list_keeps_its_layout() {
    let repo = TestRepo::new();
    let feat = repo
        .base()
        .join("a-long-folder-name-that-would-be-cut")
        .join("feat");
    repo.wtm()
        .args(["add", "feat", "--path", feat.to_str().unwrap()])
        .assert()
        .success();
    let out = repo.wtm_in(&feat).arg("list").assert().success();
    let text = stdout_str(&out);
    assert!(text.lines().nth(1).unwrap().contains("main *"), "{text}");
    assert_eq!(text.matches('*').count(), 1, "{text}");
    assert!(text.contains("AHEAD/BEHIND"), "{text}");
    assert!(
        text.contains("a-long-folder-name-that-would-be-cut"),
        "{text}"
    );
}
