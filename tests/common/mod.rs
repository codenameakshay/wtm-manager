//! Shared fixtures for `wtm` integration tests.
//!
//! Everything here is hermetic: no user git config, no user wtm config, no
//! network. Each [`TestRepo`] owns its own temp directories, so tests are
//! parallel-safe. The test process's own cwd is never changed — child
//! commands always get an explicit `.current_dir(...)`.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::Duration;

use assert_cmd::Command;
use tempfile::TempDir;

/// Environment variables scrubbed from every child process so nothing from
/// the developer's real session (git identity, config, editors, wtm config)
/// can leak into a test.
const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "GIT_EDITOR",
    "GIT_PAGER",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "XDG_CONFIG_HOME",
    "HOME",
    "VISUAL",
    "EDITOR",
    "WTM_CONFIG_DIR",
    "WTM_SSH",
];

/// Hermetic environment values applied on top of the scrub list.
fn hermetic_env_pairs(home: &Path, wtm_config: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("HOME", home.display().to_string()),
        (
            "XDG_CONFIG_HOME",
            home.join(".config").display().to_string(),
        ),
        ("GIT_CONFIG_GLOBAL", "/dev/null".to_string()),
        ("GIT_CONFIG_SYSTEM", "/dev/null".to_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
        ("GIT_TERMINAL_PROMPT", "0".to_string()),
        ("WTM_CONFIG_DIR", wtm_config.display().to_string()),
        ("NO_COLOR", "1".to_string()),
    ]
}

/// A hermetic `wtm` command bound to the given HOME and wtm config dir.
fn wtm_with(home: &Path, wtm_config: &Path) -> Command {
    let mut cmd = Command::cargo_bin("wtm").expect("wtm binary should build");
    cmd.timeout(Duration::from_secs(60));
    for key in SCRUBBED_ENV {
        cmd.env_remove(key);
    }
    for (key, value) in hermetic_env_pairs(home, wtm_config) {
        cmd.env(key, value);
    }
    cmd
}

/// A throwaway real git repository plus the hermetic HOME / wtm-config dirs
/// every command run against it should use.
///
/// Layout inside the owned tempdir:
/// - `<base>/home`        — hermetic $HOME (with `.config/`)
/// - `<base>/wtm-config`  — empty $WTM_CONFIG_DIR
/// - `<base>/<name>`      — the main worktree (default name: `repo`), so the
///   default template `../{repo}-worktrees/{branch}` stays inside the tempdir.
pub struct TestRepo {
    tmp: TempDir,
    base: PathBuf,
    home: PathBuf,
    wtm_config: PathBuf,
    root: PathBuf,
}

impl TestRepo {
    /// New repo named `repo` on branch `main` with one seed commit.
    pub fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        // Canonicalize up front so every derived path compares equal on
        // macOS (/tmp vs /private/tmp).
        let base = canon(tmp.path());
        let home = base.join("home");
        let wtm_config = base.join("wtm-config");
        let root = base.join("repo");
        fs::create_dir_all(home.join(".config")).expect("create hermetic HOME");
        fs::create_dir_all(&wtm_config).expect("create hermetic WTM_CONFIG_DIR");
        fs::create_dir_all(&root).expect("create repo dir");

        let repo = TestRepo {
            tmp,
            base,
            home,
            wtm_config,
            root,
        };
        repo.git(repo.root(), &["init", "-b", "main"]);
        repo.commit_file("README.md", "seed\n");
        repo
    }

    /// Absolute, canonicalized path of the main worktree root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Canonicalized tempdir base — scratch space *outside* the repo, useful
    /// for custom worktree destinations and unrelated cwds.
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Where the default template `../{repo}-worktrees/{branch}` puts a
    /// worktree for `name`.
    pub fn default_worktree_path(&self, name: &str) -> PathBuf {
        self.root
            .parent()
            .expect("repo root has a parent")
            .join("repo-worktrees")
            .join(name)
    }

    /// A hermetic `wtm` command with cwd = the main worktree root.
    pub fn wtm(&self) -> Command {
        self.wtm_in(&self.root)
    }

    /// A hermetic `wtm` command with an explicit cwd.
    pub fn wtm_in(&self, dir: &Path) -> Command {
        let mut cmd = wtm_with(&self.home, &self.wtm_config);
        cmd.current_dir(dir);
        cmd
    }

    /// A plain child process (a shell, say) with the same hermetic environment
    /// as [`TestRepo::wtm`], started in the main worktree.
    pub fn hermetic_command(&self, program: impl AsRef<std::ffi::OsStr>) -> StdCommand {
        let mut cmd = StdCommand::new(program);
        cmd.current_dir(&self.root);
        for key in SCRUBBED_ENV {
            cmd.env_remove(key);
        }
        for (key, value) in hermetic_env_pairs(&self.home, &self.wtm_config) {
            cmd.env(key, value);
        }
        cmd
    }

    /// Run a fixture git command hermetically (fixed identity, no signing),
    /// panicking on failure. Returns captured stdout.
    pub fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let mut cmd = StdCommand::new("git");
        cmd.current_dir(cwd);
        for key in SCRUBBED_ENV {
            cmd.env_remove(key);
        }
        for (key, value) in hermetic_env_pairs(&self.home, &self.wtm_config) {
            cmd.env(key, value);
        }
        cmd.args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ]);
        cmd.args(args);
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "fixture `git {}` in {} failed ({}):\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            cwd.display(),
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Write + `git add` + `git commit` a file in the main worktree.
    pub fn commit_file(&self, name: &str, content: &str) {
        let root = self.root.clone();
        self.commit_file_in(&root, name, content);
    }

    /// Write + `git add` + `git commit` a file in an arbitrary worktree.
    pub fn commit_file_in(&self, worktree: &Path, name: &str, content: &str) {
        let dest = worktree.join(name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&dest, content).expect("write fixture file");
        self.git(worktree, &["add", name]);
        self.git(worktree, &["commit", "-m", &format!("add {name}")]);
    }

    /// Commit on the branch checked out at `worktree` and merge it into `main`.
    /// Without a commit of its own a branch is new, not merged.
    pub fn commit_and_merge(&self, worktree: &Path) {
        let branch = self.git(worktree, &["branch", "--show-current"]);
        let branch = branch.trim();
        self.commit_file_in(worktree, &format!("{branch}.txt"), "work\n");
        self.git(self.root(), &["merge", "--no-ff", "-m", "merge", branch]);
    }

    /// Raw `git worktree add -b <branch> <path>` — deliberately NOT via wtm,
    /// to exercise registry-based detection.
    pub fn add_worktree_raw(&self, branch: &str, path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs for raw worktree");
        }
        let path_str = path.to_str().expect("utf-8 path").to_string();
        self.git(self.root(), &["worktree", "add", "-b", branch, &path_str]);
    }

    /// `git rev-parse <spec>` in `cwd`, trimmed.
    pub fn rev_parse(&self, cwd: &Path, spec: &str) -> String {
        self.git(cwd, &["rev-parse", spec]).trim().to_string()
    }

    /// Whether a local branch exists (via `git branch --list`).
    pub fn branch_exists(&self, name: &str) -> bool {
        !self
            .git(self.root(), &["branch", "--list", name])
            .trim()
            .is_empty()
    }

    /// Raw `git worktree list --porcelain` output for registry assertions.
    pub fn registry_porcelain(&self) -> String {
        self.git(self.root(), &["worktree", "list", "--porcelain"])
    }

    /// Run `wtm list --json [extra]` from the repo root and parse the output.
    pub fn list_json(&self, extra: &[&str]) -> serde_json::Value {
        let root = self.root.clone();
        self.list_json_in(&root, extra)
    }

    /// Run `wtm list --json [extra]` from an arbitrary cwd and parse it.
    pub fn list_json_in(&self, dir: &Path, extra: &[&str]) -> serde_json::Value {
        let assert = self
            .wtm_in(dir)
            .args(["list", "--json"])
            .args(extra)
            .assert()
            .success();
        let stdout = stdout_str(&assert);
        serde_json::from_str(&stdout).unwrap_or_else(|err| {
            panic!("`wtm list --json` did not emit valid JSON: {err}\n---\n{stdout}")
        })
    }

    /// Write `<repo>/.worktree.toml`.
    pub fn write_repo_config(&self, contents: &str) {
        fs::write(self.root.join(".worktree.toml"), contents).expect("write .worktree.toml");
    }
}

/// Canonicalize, panicking with the offending path on failure (macOS
/// /tmp-vs-/private/tmp means both sides of a comparison must go through
/// this).
pub fn canon(path: &Path) -> PathBuf {
    wtm::platform::canonicalize(path)
        .unwrap_or_else(|err| panic!("canonicalize {}: {err}", path.display()))
}

/// Find the `list --json` entry whose branch OR registry name equals `name`.
pub fn find_entry<'a>(items: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    items
        .as_array()
        .expect("list --json output is an array")
        .iter()
        .find(|entry| {
            entry["branch"].as_str() == Some(name) || entry["name"].as_str() == Some(name)
        })
}

/// The `path` field of a `list --json` entry.
pub fn entry_path(entry: &serde_json::Value) -> PathBuf {
    PathBuf::from(entry["path"].as_str().expect("entry.path is a string"))
}

/// Captured stdout of a finished assert as UTF-8.
pub fn stdout_str(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8(assert.get_output().stdout.clone()).expect("stdout is UTF-8")
}

/// Write a POSIX shell script at `path` that can be run as `path`. Windows
/// cannot start scripts directly, so `<path>.cmd` runs it through git's `sh`.
#[cfg(windows)]
pub fn write_executable_script(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write script");
    let shell = wtm::platform::shell();
    let mut launcher = path.as_os_str().to_os_string();
    launcher.push(".cmd");
    fs::write(
        launcher,
        format!(
            "@\"{}\" \"{}\" %*\r\n",
            shell.get_program().to_string_lossy(),
            path.display()
        ),
    )
    .expect("write script launcher");
}

/// Write an executable POSIX shell script (mode 0o755) at `path`.
#[cfg(unix)]
pub fn write_executable_script(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, contents).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

/// Write a fake `ssh` at `<base>/fake-ssh` that ignores its arguments and
/// runs the piped script locally via `sh -s`, so a "remote" host in tests is
/// just the local machine. Point `WTM_SSH` at the returned path.
pub fn write_fake_ssh(base: &Path) -> PathBuf {
    let path = base.join("fake-ssh");
    write_executable_script(&path, "#!/bin/sh\nexec sh -s\n");
    path
}

/// Open a `(master, slave)` PTY pair with `FD_CLOEXEC` set on both descriptors.
///
/// On Linux both ends are opened atomically with `O_CLOEXEC` (rather than via
/// `openpty`, which leaves both descriptors inheritable) so parallel tests
/// spawning subprocesses in the same test binary cannot inherit the slave and
/// keep master reads blocked forever.
#[cfg(target_os = "linux")]
pub fn open_pty(rows: u16, cols: u16) -> (fs::File, std::os::fd::OwnedFd) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: posix_openpt and open return fresh O_CLOEXEC descriptors; each
    // is wrapped in an owning handle immediately so nothing leaks on panic.
    unsafe {
        let master_raw = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        assert!(
            master_raw >= 0,
            "posix_openpt: {}",
            std::io::Error::last_os_error()
        );
        let master = fs::File::from_raw_fd(master_raw);
        assert_eq!(
            libc::grantpt(master.as_raw_fd()),
            0,
            "grantpt: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(
            libc::unlockpt(master.as_raw_fd()),
            0,
            "unlockpt: {}",
            std::io::Error::last_os_error()
        );
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(
            libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()),
            0,
            "ptsname_r: {}",
            std::io::Error::last_os_error()
        );
        let slave_raw = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        assert!(
            slave_raw >= 0,
            "open pty slave: {}",
            std::io::Error::last_os_error()
        );
        let slave = OwnedFd::from_raw_fd(slave_raw);
        assert_eq!(
            libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ as _, &raw const size),
            0,
            "TIOCSWINSZ: {}",
            std::io::Error::last_os_error()
        );
        (master, slave)
    }
}

/// Open a `(master, slave)` PTY pair with `FD_CLOEXEC` set on both descriptors.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn open_pty(rows: u16, cols: u16) -> (fs::File, std::os::fd::OwnedFd) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let (mut main_fd, mut child_fd) = (0, 0);
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills both descriptors; each gets one owner immediately
    // and FD_CLOEXEC prevents leaking either descriptor across exec.
    unsafe {
        let opened = libc::openpty(
            &mut main_fd,
            &mut child_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        );
        assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
        let master = fs::File::from_raw_fd(main_fd);
        let slave = OwnedFd::from_raw_fd(child_fd);
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC),
                0,
                "F_SETFD(FD_CLOEXEC): {}",
                std::io::Error::last_os_error()
            );
        }
        (master, slave)
    }
}

/// Result of one bounded read from a PTY master descriptor.
#[cfg(unix)]
pub enum PtyRead {
    Data(usize),
    Eof,
    Timeout,
}

/// Wait up to `deadline` and read one chunk from `master`.
///
/// Retries `EINTR` and treats both `Ok(0)` (macOS/BSD) and `EIO` (Linux once
/// the last slave descriptor closes) as [`PtyRead::Eof`].
#[cfg(unix)]
pub fn read_pty_chunk(
    master: &mut fs::File,
    buf: &mut [u8],
    deadline: std::time::Instant,
) -> PtyRead {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return PtyRead::Timeout;
        };
        if remaining.is_zero() {
            return PtyRead::Timeout;
        }
        let timeout_ms = remaining.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `pollfd`.
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("poll pty master: {err}");
        }
        if ready == 0 {
            return PtyRead::Timeout;
        }
        match master.read(buf) {
            Ok(0) => return PtyRead::Eof,
            Ok(n) => return PtyRead::Data(n),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            // Linux reports EIO once every copy of the slave is closed.
            Err(err) if err.raw_os_error() == Some(libc::EIO) => return PtyRead::Eof,
            Err(err) => panic!("read pty master: {err}"),
        }
    }
}
