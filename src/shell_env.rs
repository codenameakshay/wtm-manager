//! The environment of the user's login shell, for the desktop app.
//!
//! macOS and Linux start desktop apps with a short `PATH` and without
//! anything the user's shell startup files export, so `npm` or `code` work in
//! a terminal and not in the app. The app calls [`load_in_background`] once at
//! startup. [`crate::platform::command`] then gives the result to every child
//! process, and [`var`] reads single variables from it.
//!
//! The CLI and TUI never load it: they already run inside the user's shell.
//!
//! The values can be secrets. They stay in memory, and nothing here may log
//! them, put them in an error, or derive `Debug` for them.

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    sync::OnceLock,
    time::Duration,
};

/// Set for the shell while it is being read, so startup files can skip slow or
/// interactive parts. Its value is the marker printed around the environment.
pub const RESOLVING_VAR: &str = "WTM_RESOLVING_ENVIRONMENT";

#[cfg(unix)]
const TIMEOUT: Duration = Duration::from_secs(10);

/// Describe the shell process itself, not the user's setup.
#[cfg(unix)]
const SHELL_ONLY_VARS: [&str; 6] = ["SHLVL", "PWD", "OLDPWD", "_", "TERM", RESOLVING_VAR];

#[cfg(unix)]
type Vars = Vec<(OsString, OsString)>;

/// Why the shell's environment could not be read. Never holds any of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The shell could not be started.
    Start,
    /// The shell was still running after the time limit.
    Timeout,
    /// The shell exited without printing its environment.
    NoOutput,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Failure::Start => "it could not be started",
            Failure::Timeout => "it took longer than 10 seconds",
            Failure::NoOutput => "it exited early",
        })
    }
}

#[cfg(unix)]
static STARTED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static LOADED: OnceLock<Result<Vars, Failure>> = OnceLock::new();

/// Start reading the login shell's environment on a background thread. Does
/// nothing on Windows, where apps already get the user's full environment, and
/// nothing when the app was started from a terminal, whose environment is the
/// one the user wants.
pub fn load_in_background() {
    #[cfg(unix)]
    {
        if started_from_terminal() || STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("shell-env".to_string())
            .spawn(|| {
                // A waiter must always be released, so a panic counts as a failure.
                let result = std::panic::catch_unwind(|| {
                    let helper = std::env::current_exe().map_err(|_| Failure::Start)?;
                    read(&login_shell(), &helper, &[], TIMEOUT)
                });
                let _ = LOADED.set(result.unwrap_or(Err(Failure::NoOutput)));
            });
        if spawned.is_err() {
            let _ = LOADED.set(Err(Failure::Start));
        }
    }
}

/// Wait until [`load_in_background`] is done, which its time limit guarantees.
/// Returns at once when it was never started. Not for the UI thread.
pub fn wait() -> Result<(), Failure> {
    #[cfg(unix)]
    if STARTED.load(Ordering::Acquire) {
        return LOADED.wait().as_ref().map(drop).map_err(Clone::clone);
    }
    Ok(())
}

/// One variable: from the login shell when it is loaded and sets it, else from
/// this process.
pub fn var(key: impl AsRef<OsStr>) -> Option<OsString> {
    let key = key.as_ref();
    #[cfg(unix)]
    if let Some(Ok(vars)) = LOADED.get() {
        if let Some((_, value)) = vars.iter().find(|(name, _)| name == key) {
            return Some(value.clone());
        }
    }
    std::env::var_os(key)
}

/// Give `command` the login shell's variables, when they are loaded.
pub(crate) fn apply(command: &mut std::process::Command) {
    #[cfg(unix)]
    if let Some(Ok(vars)) = LOADED.get() {
        command.envs(vars.iter().map(|(name, value)| (name, value)));
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// The other half of [`load_in_background`], run by the login shell: when
/// this process was started to report its environment, print it and return
/// true. The app must call this before anything else and exit on true.
///
/// The app runs itself instead of `env -0`, which older macOS versions lack;
/// without NUL separators, values that contain newlines are ambiguous.
pub fn print_if_requested() -> bool {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::ffi::OsStrExt;

        let Some(marker) = std::env::var_os(RESOLVING_VAR) else {
            return false;
        };
        let mut out = delimiter(marker.as_bytes());
        for (name, value) in std::env::vars_os() {
            out.extend_from_slice(name.as_bytes());
            out.push(b'=');
            out.extend_from_slice(value.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(&delimiter(marker.as_bytes()));
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&out).and_then(|()| stdout.flush());
        true
    }
    #[cfg(not(unix))]
    false
}

/// `wtm app` detaches the app from the terminal, but `open` passes `TERM` and
/// the rest of the terminal's environment on. A Linux desktop session can have
/// `TERM` from `~/.profile`, so there it proves nothing.
#[cfg(unix)]
fn started_from_terminal() -> bool {
    use std::io::IsTerminal;

    std::io::stdin().is_terminal()
        || (cfg!(target_os = "macos") && std::env::var_os("TERM").is_some())
}

#[cfg(unix)]
fn login_shell() -> PathBuf {
    std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|shell| crate::platform::is_executable_file(shell))
        .unwrap_or_else(|| {
            PathBuf::from(if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/sh"
            })
        })
}

/// NUL on both sides: no variable can contain it, and startup files do not
/// print it.
#[cfg(unix)]
fn delimiter(marker: &[u8]) -> Vec<u8> {
    [b"\0", marker, b"\0"].concat()
}

/// Flags that make `shell` read the files a terminal window would. nvm and
/// similar tools add themselves to the interactive ones (`.zshrc`).
#[cfg(unix)]
fn shell_flags(shell: &Path) -> &'static [&'static str] {
    match shell.file_name().and_then(OsStr::to_str) {
        // `-l` is only valid as their single argument.
        Some("tcsh" | "csh") => &["-i", "-c"],
        _ => &["-l", "-i", "-c"],
    }
}

/// Run `helper` inside `shell` and read the environment it prints (see
/// [`print_if_requested`]).
#[cfg(unix)]
fn read(
    shell: &Path,
    helper: &Path,
    helper_args: &[&str],
    timeout: Duration,
) -> Result<Vars, Failure> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let marker = format!("wtm-env-{}", std::process::id());
    let mut line = OsString::from("'");
    line.push(helper.to_string_lossy().replace('\'', r"'\''"));
    line.push("'");
    for arg in helper_args {
        line.push(" ");
        line.push(arg);
    }

    let mut command = Command::new(shell);
    command
        .args(shell_flags(shell))
        .arg(line)
        .env(RESOLVING_VAR, &marker)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // A terminal starts in the home directory, so per-directory tools see the
    // same thing here.
    if let Some(home) = std::env::var_os("HOME").filter(|home| Path::new(home).is_dir()) {
        command.current_dir(home);
    }
    // Its own session: an interactive shell cannot take over a terminal, and
    // everything it started can be stopped together.
    // SAFETY: setsid is async-signal-safe and touches no memory of this process.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let mut child = command.spawn().map_err(|_| Failure::Start)?;
    let stdout = child.stdout.take().expect("stdout was piped at spawn");
    let (tx, rx) = std::sync::mpsc::channel();
    let delimiter = delimiter(marker.as_bytes());
    std::thread::spawn(move || {
        let _ = tx.send(read_between(stdout, &delimiter));
    });

    let output = rx.recv_timeout(timeout);
    if output.is_err() {
        // SAFETY: plain syscall. The child has not been waited for, so its id,
        // which is also its process group, cannot have been reused.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    }
    // Reap it without making the caller wait for exit hooks.
    std::thread::spawn(move || child.wait());

    match output {
        Ok(Some(bytes)) => Ok(parse(&bytes)),
        Ok(None) => Err(Failure::NoOutput),
        Err(_) => Err(Failure::Timeout),
    }
}

/// What `reader` delivers between the first two `delimiter`s. Stops at the
/// second one: a daemon started by a startup file can keep the pipe open.
#[cfg(unix)]
fn read_between(mut reader: impl std::io::Read, delimiter: &[u8]) -> Option<Vec<u8>> {
    let find = |haystack: &[u8]| {
        haystack
            .windows(delimiter.len())
            .position(|window| window == delimiter)
    };
    let mut seen = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(start) = find(&seen) {
            let body = &seen[start + delimiter.len()..];
            if let Some(end) = find(body) {
                return Some(body[..end].to_vec());
            }
        }
        match reader.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => seen.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

#[cfg(unix)]
fn parse(bytes: &[u8]) -> Vars {
    use std::os::unix::ffi::OsStrExt;

    bytes
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let eq = entry.iter().position(|&b| b == b'=')?;
            let name = OsStr::from_bytes(&entry[..eq]);
            let keep = !name.is_empty() && !SHELL_ONLY_VARS.iter().any(|skip| name == *skip);
            keep.then(|| {
                (
                    name.to_os_string(),
                    OsStr::from_bytes(&entry[eq + 1..]).to_os_string(),
                )
            })
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    const HELPER: [&str; 3] = [
        "--exact",
        "shell_env::tests::print_environment_when_asked",
        "--nocapture",
    ];

    /// Not a check of its own: the other tests start this test binary again,
    /// inside a shell, with this test as the program to run.
    #[test]
    fn print_environment_when_asked() {
        print_if_requested();
    }

    fn get<'a>(vars: &'a Vars, name: &str) -> Option<&'a str> {
        vars.iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| value.to_str())
    }

    /// A shell with its own home directory and startup files, started from the
    /// bare environment the Dock gives an app. A wrapper script sets that up,
    /// because `read` passes this process's environment on.
    struct Shell {
        _home: tempfile::TempDir,
        program: PathBuf,
    }

    impl Shell {
        /// `None` when `name` is not installed on this machine.
        fn new(name: &str, startup_file: &str, startup: &str) -> Option<Self> {
            let Some(real) = crate::platform::find_program(name) else {
                eprintln!("skipped: {name} is not installed");
                return None;
            };
            let home = tempfile::tempdir().unwrap();
            let file = home.path().join(startup_file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, startup).unwrap();
            // Named like the shell, so `shell_flags` treats it as that shell.
            let program = home.path().join("bin").join(name);
            std::fs::create_dir(home.path().join("bin")).unwrap();
            std::fs::write(
                &program,
                format!(
                    "#!/bin/sh\nexec /usr/bin/env -i HOME='{home}' PATH=/usr/bin:/bin:/usr/sbin:/sbin \
                     {RESOLVING_VAR}=\"${RESOLVING_VAR}\" '{real}' \"$@\"\n",
                    home = home.path().display(),
                    real = real.display(),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            Some(Self {
                _home: home,
                program,
            })
        }

        fn read(&self, timeout: Duration) -> Result<Vars, Failure> {
            read(
                &self.program,
                &std::env::current_exe().unwrap(),
                &HELPER,
                timeout,
            )
        }
    }

    const POSIX_STARTUP: &str = "\
        echo 'Welcome back!'; echo 'a warning' >&2; printf 'PATH=/wrong\\n'\n\
        export PATH=\"/tools with space/bin:$PATH\"\n\
        export WTM_TEST_MULTILINE='one\nPATH=/also/wrong'\n";

    fn assert_reads_startup_file(shell: Option<Shell>) {
        let Some(shell) = shell else { return };
        let vars = shell.read(Duration::from_secs(60)).unwrap();
        let path = get(&vars, "PATH").unwrap();
        assert!(path.starts_with("/tools with space/bin:"), "{path}");
        assert!(path.contains("/usr/bin"), "{path}");
        assert_eq!(
            get(&vars, "WTM_TEST_MULTILINE"),
            Some("one\nPATH=/also/wrong")
        );
        for name in SHELL_ONLY_VARS {
            assert_eq!(get(&vars, name), None, "{name}");
        }
    }

    #[test]
    fn zsh_startup_file_is_read_and_its_output_ignored() {
        assert_reads_startup_file(Shell::new("zsh", ".zshrc", POSIX_STARTUP));
    }

    #[test]
    fn bash_startup_file_is_read_and_its_output_ignored() {
        assert_reads_startup_file(Shell::new("bash", ".bash_profile", POSIX_STARTUP));
    }

    #[test]
    fn fish_startup_file_is_read_and_its_output_ignored() {
        assert_reads_startup_file(Shell::new(
            "fish",
            ".config/fish/config.fish",
            "echo 'Welcome back!'\n\
             set -gx PATH '/tools with space/bin' $PATH\n\
             set -gx WTM_TEST_MULTILINE 'one\nPATH=/also/wrong'\n",
        ));
    }

    #[test]
    fn a_slow_shell_is_stopped_at_the_time_limit() {
        let shell = Shell::new("bash", ".bash_profile", "sleep 60\n").unwrap();
        let start = Instant::now();
        assert_eq!(
            shell.read(Duration::from_millis(500)).err(),
            Some(Failure::Timeout)
        );
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_shell_that_exits_early_or_is_missing_is_a_failure() {
        let shell = Shell::new("bash", ".bash_profile", "exit 3\n").unwrap();
        assert_eq!(
            shell.read(Duration::from_secs(60)).err(),
            Some(Failure::NoOutput)
        );
        assert_eq!(
            read(
                Path::new("/nonexistent/shell"),
                Path::new("/bin/ls"),
                &[],
                Duration::from_secs(1)
            )
            .err(),
            Some(Failure::Start)
        );
    }

    #[test]
    fn a_daemon_that_keeps_the_pipe_open_does_not_block() {
        let shell = Shell::new("bash", ".bash_profile", "sleep 30 &\n").unwrap();
        let start = Instant::now();
        assert!(shell.read(Duration::from_secs(25)).is_ok());
        assert!(start.elapsed() < Duration::from_secs(25));
    }

    #[test]
    fn tcsh_startup_file_is_read() {
        let startup = "echo hello\nsetenv WTM_TEST_CSH yes\n";
        let Some(shell) = Shell::new("tcsh", ".tcshrc", startup) else {
            return;
        };
        let vars = shell.read(Duration::from_secs(60)).unwrap();
        assert_eq!(get(&vars, "WTM_TEST_CSH"), Some("yes"));
    }
}
