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

/// Internal argument passed when [`load_in_background`] runs this binary inside
/// the login shell. Requiring it ensures an inherited `WTM_RESOLVING_ENVIRONMENT`
/// variable alone can never make the app dump secrets to stdout.
#[cfg(unix)]
const PRINT_ENV_ARG: &str = "--wtm-print-shell-env";

/// Upper bound on the environment payload read between delimiters. Well above
/// OS `ARG_MAX`, while preventing unbounded memory growth if a startup file
/// misbehaves.
#[cfg(unix)]
const MAX_ENV_BYTES: usize = 16 * 1024 * 1024;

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
            Failure::Start => "your shell did not start",
            Failure::Timeout => "your shell took over 10 s",
            Failure::NoOutput => "your shell exited early",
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
                    read(&login_shell(), &helper, &[PRINT_ENV_ARG], TIMEOUT)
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
        use std::io::IsTerminal;

        let marker = std::env::var_os(RESOLVING_VAR);
        if !should_print(
            std::env::args_os(),
            std::io::stdout().is_terminal(),
            marker.as_deref(),
        ) {
            return false;
        }
        write_environment(marker.as_deref().expect("checked non-empty above"));
        true
    }
    #[cfg(not(unix))]
    false
}

#[cfg(unix)]
fn should_print<I, S>(args: I, stdout_is_tty: bool, marker: Option<&OsStr>) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut args = args.into_iter();
    let has_flag = args
        .nth(1)
        .is_some_and(|arg| arg.as_ref() == OsStr::new(PRINT_ENV_ARG))
        && args.next().is_none();
    has_flag && !stdout_is_tty && marker.is_some_and(|m| !m.is_empty())
}

#[cfg(unix)]
fn write_environment(marker: &OsStr) {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;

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
    // SAFETY: `setsid` and `last_os_error` (reading `errno`) are
    // async-signal-safe and allocate nothing.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = command.spawn().map_err(|_| Failure::Start)?;
    let stdout = child.stdout.take().expect("stdout was piped at spawn");
    let (tx, rx) = std::sync::mpsc::channel();
    let delimiter = delimiter(marker.as_bytes());
    let reader = std::thread::Builder::new()
        .name("shell-env-read".to_string())
        .spawn(move || {
            let _ = tx.send(read_between(stdout, &delimiter));
        });
    if reader.is_err() {
        kill_process_group(&child);
        reap_in_background(child);
        return Err(Failure::Start);
    }

    let output = rx.recv_timeout(timeout);
    if !matches!(output, Ok(Some(_))) {
        kill_process_group(&child);
    }
    // Reap it without making the caller wait for exit hooks.
    reap_in_background(child);

    match output {
        Ok(Some(bytes)) => Ok(parse(&bytes)),
        Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(Failure::NoOutput),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(Failure::Timeout),
    }
}

#[cfg(unix)]
fn kill_process_group(child: &std::process::Child) {
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        if pid > 1 {
            // SAFETY: plain syscall. The child has not been waited for, so its
            // id — which `setsid` made its process group — cannot have been
            // reused, and `pid > 1` guarantees `-pid` is never `0` (this
            // process group) or `-1` (every process).
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

#[cfg(unix)]
fn reap_in_background(mut child: std::process::Child) {
    let _ = std::thread::Builder::new()
        .name("shell-env-reap".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
}

/// What `reader` delivers between the first two `delimiter`s. Stops at the
/// second one: a daemon started by a startup file can keep the pipe open.
/// Output before the first delimiter is discarded in streaming chunks so a
/// noisy startup file stays in O(1) memory and O(N) time.
#[cfg(unix)]
fn read_between(reader: impl std::io::Read, delimiter: &[u8]) -> Option<Vec<u8>> {
    read_between_limited(reader, delimiter, MAX_ENV_BYTES)
}

#[cfg(unix)]
fn read_between_limited(
    mut reader: impl std::io::Read,
    delimiter: &[u8],
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if delimiter.is_empty() {
        return None;
    }
    let find = |haystack: &[u8]| {
        haystack
            .windows(delimiter.len())
            .position(|window| window == delimiter)
    };
    let overlap = delimiter.len() - 1;
    let mut buf = Vec::new();
    let mut found_start = false;
    let mut chunk = [0u8; 8192];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if !found_start {
            buf.extend_from_slice(&chunk[..n]);
            if let Some(start) = find(&buf) {
                buf = buf.split_off(start + delimiter.len());
                found_start = true;
                if let Some(end) = find(&buf) {
                    return (end <= max_bytes).then(|| buf[..end].to_vec());
                }
                if buf.len() > max_bytes {
                    return None;
                }
            } else if buf.len() > overlap {
                let drop_len = buf.len() - overlap;
                buf.drain(..drop_len);
            }
        } else {
            let search_from = buf.len().saturating_sub(overlap);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(rel_end) = find(&buf[search_from..]) {
                let end = search_from + rel_end;
                return (end <= max_bytes).then(|| buf[..end].to_vec());
            }
            if buf.len() > max_bytes {
                return None;
            }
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
        use std::io::IsTerminal;
        if !std::io::stdout().is_terminal() {
            if let Some(marker) = std::env::var_os(RESOLVING_VAR).filter(|m| !m.is_empty()) {
                write_environment(&marker);
            }
        }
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

    #[test]
    fn print_if_requested_requires_flag_non_tty_and_non_empty_marker() {
        let marker = Some(OsStr::new("wtm-env-1"));
        // Inherited WTM_RESOLVING_ENVIRONMENT without the internal flag must
        // never dump secrets to stdout.
        assert!(!should_print(["wtm-gui"], false, marker));
        assert!(!should_print(["wtm-gui", "/path/to/repo"], false, marker));
        assert!(!should_print(
            ["wtm-gui", PRINT_ENV_ARG, "/extra"],
            false,
            marker
        ));
        // Even with the flag, never dump secrets to a terminal or without a marker.
        assert!(!should_print(["wtm-gui", PRINT_ENV_ARG], true, marker));
        assert!(!should_print(["wtm-gui", PRINT_ENV_ARG], false, None));
        assert!(!should_print(
            ["wtm-gui", PRINT_ENV_ARG],
            false,
            Some(OsStr::new(""))
        ));
        // Only the exact piped invocation from load_in_background prints.
        assert!(should_print(["wtm-gui", PRINT_ENV_ARG], false, marker));
    }

    #[test]
    fn read_between_handles_large_noise_split_delimiters_and_cap() {
        struct TinyReader<'a> {
            data: &'a [u8],
            step: usize,
        }
        impl std::io::Read for TinyReader<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let n = self.data.len().min(self.step).min(out.len());
                out[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }

        let delim = delimiter(b"wtm-env-42");
        let mut noisy = vec![b'x'; 2 * 1024 * 1024];
        noisy.extend_from_slice(&delim);
        noisy.extend_from_slice(b"FOO=bar\0");
        noisy.extend_from_slice(&delim);
        noisy.extend_from_slice(b"trailing");

        // Large prefix before the delimiter is discarded in streaming chunks.
        assert_eq!(
            read_between(&noisy[..], &delim).as_deref(),
            Some(&b"FOO=bar\0"[..])
        );

        // Both delimiters split across tiny 3-byte reads.
        let small = [b"pre".as_slice(), &delim, b"A=1\0", &delim].concat();
        assert_eq!(
            read_between(
                TinyReader {
                    data: &small,
                    step: 3
                },
                &delim
            )
            .as_deref(),
            Some(&b"A=1\0"[..])
        );

        // Payload over the cap returns None instead of growing without bound.
        let huge = [&delim[..], &vec![b'y'; 256], &delim[..]].concat();
        assert_eq!(read_between_limited(&huge[..], &delim, 64), None);

        // Empty delimiter never panics.
        assert_eq!(read_between(&b"abc"[..], b""), None);
    }

    #[test]
    fn a_shell_that_closes_stdout_and_hangs_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("sleep.pid");
        let startup = format!(
            "sleep 60 >/dev/null &\necho $! > '{}'\nexec 1>&-\nwait\n",
            pidfile.display()
        );
        let shell = Shell::new("bash", ".bash_profile", &startup).unwrap();
        let start = Instant::now();
        assert_eq!(
            shell.read(Duration::from_secs(10)).err(),
            Some(Failure::NoOutput)
        );
        assert!(start.elapsed() < Duration::from_secs(5));

        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Wait briefly for the kernel to finish tearing down the killed child.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut gone = false;
        while Instant::now() < deadline {
            // SAFETY: signal 0 only probes whether `pid` exists.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !gone {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(gone, "process group member {pid} should have been killed");
    }

    #[test]
    fn a_shell_that_execs_another_shell_fails_without_hanging() {
        let shell = Shell::new("bash", ".bash_profile", "exec /bin/sh\n").unwrap();
        let start = Instant::now();
        assert_eq!(
            shell.read(Duration::from_secs(10)).err(),
            Some(Failure::NoOutput)
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
