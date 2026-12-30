//! Launching the desktop app from the CLI.
//!
//! The GUI ships as a separate binary (`wtm-gui`) so the CLI stays small and
//! starts instantly. This module finds that binary and hands it a repository
//! to open. On macOS it is normally packaged inside a `WTM.app` bundle and
//! started via `open -a`; on Linux there is no bundle concept, so `wtm-gui`
//! is looked for as a plain executable in the handful of places a Linux
//! install or a local build actually puts it (see `locate`).
//!
//! Bare `wtm` prefers the app, because that is what most people want once it
//! is installed. Everything degrades honestly: no app installed falls back to
//! the TUI on a terminal, and to `--help` when there is no terminal at all
//! (an agent, a pipe, or CI must never end up in a full-screen UI).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::cli::GlobalArgs;
#[cfg(target_os = "macos")]
use crate::error::Error;
use crate::error::Result;
use crate::platform::is_executable_file;

#[cfg(windows)]
const GUI_BINARY: &str = "wtm-gui.exe";
#[cfg(not(windows))]
const GUI_BINARY: &str = "wtm-gui";

/// How to start the desktop app.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AppLauncher {
    /// A macOS application bundle, started via `open -a`. `open` returns as
    /// soon as the app is launched or focused, which is exactly the behavior
    /// wanted from a terminal.
    #[cfg(target_os = "macos")]
    Bundle(PathBuf),
    /// A plain executable (a development build, or an installed binary),
    /// spawned directly and detached from this process.
    Binary(PathBuf),
}

impl AppLauncher {
    /// Start the app, asking it to open `repo` when one is given. Returns once
    /// the app has been started; this process does not wait for it to exit.
    fn launch(&self, repo: Option<&Path>) -> Result<()> {
        let mut command = match self {
            #[cfg(target_os = "macos")]
            AppLauncher::Bundle(path) => {
                let mut c = Command::new("open");
                c.args(open_arguments(path, repo));
                c
            }
            AppLauncher::Binary(path) => {
                let mut c = Command::new(path);
                if let Some(repo) = repo {
                    c.arg(repo);
                }
                c
            }
        };

        // Detach: the window outlives the shell command that opened it, and
        // the app's output must never mix into the terminal's stdout.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match self {
            // `open` exits immediately; surfacing its failure is useful.
            #[cfg(target_os = "macos")]
            AppLauncher::Bundle(path) => {
                let status = command.status()?;
                if !status.success() {
                    return Err(Error::Other(format!(
                        "could not open {}: {status}",
                        path.display()
                    )));
                }
            }
            AppLauncher::Binary(_) => {
                // Without this, closing the terminal would close the app.
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    use windows_sys::Win32::System::Threading::{
                        CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
                    };
                    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
                }
                command.spawn()?;
            }
        }
        Ok(())
    }
}

/// Arguments for `open`. `--args` only reaches an app that is starting, so
/// the repository also goes in as a document, which macOS delivers to a
/// running app too. App versions before 0.13 read only `--args`.
///
/// `open` refuses to do anything when a document does not exist, so a folder
/// that is gone goes in `--args` alone and the app itself reports it.
#[cfg(target_os = "macos")]
fn open_arguments(bundle: &Path, repo: Option<&Path>) -> Vec<std::ffi::OsString> {
    let mut args = vec!["-a".into(), bundle.into()];
    if let Some(repo) = repo {
        if repo.is_dir() {
            args.push(repo.into());
        }
        args.push("--args".into());
        args.push(repo.into());
    }
    args
}

/// Find the installed desktop app, if there is one.
///
/// Search order, most specific first:
/// 1. `$WTM_APP` — an explicit path to a bundle or binary (development and
///    tests).
/// 2. macOS only: `WTM.app` in the standard install locations
///    (`bundle_candidates`).
/// 3. A `wtm-gui` binary next to the running `wtm` (a cargo target directory,
///    or a shared install prefix) -- the same on every platform.
/// 4. Linux and Windows: `wtm-gui` in the fixed locations a Linux install actually
///    uses (`installed_binary_candidates`) -- there is no bundle-relative
///    layout to derive this from the way `bundle_candidates` does for step
///    2, so these are just the conventional per-user and system bin dirs.
/// 5. `wtm-gui` anywhere on `$PATH`.
fn locate() -> Option<AppLauncher> {
    if let Some(explicit) = std::env::var_os("WTM_APP") {
        if !explicit.is_empty() {
            let path = PathBuf::from(explicit);
            return classify(&path);
        }
    }

    #[cfg(target_os = "macos")]
    for candidate in bundle_candidates() {
        if candidate.is_dir() {
            return Some(AppLauncher::Bundle(candidate));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(GUI_BINARY);
            if is_executable_file(&sibling) {
                return Some(AppLauncher::Binary(sibling));
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    for candidate in installed_binary_candidates() {
        if is_executable_file(&candidate) {
            return Some(AppLauncher::Binary(candidate));
        }
    }

    crate::platform::find_program("wtm-gui").map(AppLauncher::Binary)
}

/// Launch the app for `global`'s repository (or the current directory).
///
/// Returns `Ok(false)` when no app is installed, so the caller can fall back
/// without treating it as an error.
pub fn try_launch(global: &GlobalArgs) -> Result<bool> {
    let Some(launcher) = locate() else {
        return Ok(false);
    };

    // Resolve the repository here rather than in the app: the CLI knows the
    // working directory, and a Dock-launched app does not. A directory that
    // is not a repository is not fatal — the app opens on its sidebar.
    let repo = match crate::repo::discover(global.repo.as_deref()) {
        Ok(ctx) => Some(ctx.main_root),
        Err(_) => match &global.repo {
            Some(path) => Some(std::path::absolute(path)?),
            None => None,
        },
    };

    launcher.launch(repo.as_deref())?;
    Ok(true)
}

/// Standard locations for the application bundle. macOS only: see
/// [`AppLauncher::Bundle`].
#[cfg(target_os = "macos")]
fn bundle_candidates() -> Vec<PathBuf> {
    let mut candidates = vec![PathBuf::from("/Applications/WTM.app")];
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join("Applications").join("WTM.app"));
    }
    candidates
}

/// Where a per-user Windows install puts the app.
#[cfg(windows)]
fn installed_binary_candidates() -> Vec<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|base| PathBuf::from(base).join(r"Programs\wtm").join(GUI_BINARY))
        .into_iter()
        .collect()
}

/// Fixed locations a `wtm-gui` binary lands at on Linux, checked after the
/// sibling-of-`wtm` check and before the generic `$PATH` search: a per-user
/// install (`~/.local/bin`, the XDG convention for user-installed binaries),
/// then the two conventional system prefixes for one installed system-wide
/// (`/usr/local/bin` for a manual install, `/usr/bin` for a distro package).
#[cfg(all(unix, not(target_os = "macos")))]
fn installed_binary_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/bin/wtm-gui"));
    }
    candidates.push(PathBuf::from("/usr/local/bin/wtm-gui"));
    candidates.push(PathBuf::from("/usr/bin/wtm-gui"));
    candidates
}

/// A `.app` directory is a bundle (macOS only -- see [`AppLauncher::Bundle`]);
/// anything else must be an executable file.
fn classify(path: &Path) -> Option<AppLauncher> {
    #[cfg(target_os = "macos")]
    if path.extension().is_some_and(|ext| ext == "app") && path.is_dir() {
        return Some(AppLauncher::Bundle(path.to_path_buf()));
    }
    if is_executable_file(path) {
        return Some(AppLauncher::Binary(path.to_path_buf()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn classify_recognizes_a_bundle_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("WTM.app");
        std::fs::create_dir(&bundle).unwrap();

        assert_eq!(classify(&bundle), Some(AppLauncher::Bundle(bundle)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_running_bundle_is_sent_the_repository_as_a_document() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = Path::new("/Apps/WTM.app");
        let gone = tmp.path().join("gone");

        assert_eq!(open_arguments(bundle, None), ["-a", "/Apps/WTM.app"]);
        assert_eq!(
            open_arguments(bundle, Some(tmp.path()))[2..],
            [
                tmp.path().as_os_str(),
                "--args".as_ref(),
                tmp.path().as_os_str()
            ]
        );
        assert_eq!(
            open_arguments(bundle, Some(&gone))[2..],
            ["--args".as_ref(), gone.as_os_str()]
        );
    }

    #[test]
    fn classify_rejects_a_non_executable_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("wtm-gui");
        std::fs::write(&file, b"not executable").unwrap();

        assert_eq!(classify(&file), None);
    }

    #[cfg(unix)]
    #[test]
    fn classify_accepts_an_executable_binary() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("wtm-gui");
        std::fs::write(&file, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(classify(&file), Some(AppLauncher::Binary(file)));
    }
}
