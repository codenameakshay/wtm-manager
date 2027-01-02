//! Operating-system differences shared by the CLI and the desktop app.
//!
//! On macOS and Linux every function here is a direct pass-through to the
//! call it replaces (`std::fs::canonicalize`, `Command::new("sh")`, …). The
//! Windows versions exist because:
//! - `std::fs::canonicalize` returns `\\?\C:\…`, which git, editors, and
//!   shells reject, and which never compares equal to a path git wrote.
//! - `sh` is not on `PATH` in a default Git for Windows install, although git
//!   always ships one. Running commands through it keeps `editor`,
//!   `setup.commands`, and `--with` portable between platforms.
//! - A process without a console (the desktop app) opens a console window for
//!   every console program it starts unless told not to.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `std::fs::canonicalize`, without the `\\?\` prefix on Windows.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    let canonical = windows::strip_verbatim(canonical);
    Ok(canonical)
}

/// A symlink or, on Windows, a junction. `is_symlink` alone may miss a
/// junction, which redirects reads, writes and deletions the same way.
/// `meta` must come from `symlink_metadata` or a directory entry.
pub(crate) fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

/// Delete a file or a link, never what a link leads to. Windows deletes a
/// link to a folder the way it deletes an empty folder.
pub(crate) fn remove_file_or_link(path: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if is_link(meta) && meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return std::fs::remove_dir(path);
        }
    }
    let _ = meta;
    std::fs::remove_file(path)
}

/// A path read from git's own files. Git writes `C:/dir/file` on Windows;
/// this returns it with native separators.
pub fn native_path(raw: &str) -> PathBuf {
    #[cfg(windows)]
    {
        if is_foreign_path(Path::new(raw)) {
            PathBuf::from(raw)
        } else {
            PathBuf::from(raw.replace('/', "\\"))
        }
    }
    #[cfg(not(windows))]
    PathBuf::from(raw)
}

/// `$HOME`, which git uses for `~/` paths. Windows usually leaves it unset
/// and uses `%USERPROFILE%`, so that is the fallback there.
pub fn home_env() -> Option<OsString> {
    #[cfg(windows)]
    return std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|home| !home.is_empty()));
    #[cfg(not(windows))]
    std::env::var_os("HOME")
}

/// Is this local worktree path from another operating system? A repository
/// shared between Windows and WSL has registry entries from both, such as
/// `/home/me/wt` and `C:/Users/me/wt`. Neither side can tell whether the
/// other's worktrees still exist, so they must never count as missing.
/// Not for paths on remote hosts.
#[cfg(windows)]
pub(crate) fn is_foreign_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes.first() == Some(&b'/') && !is_unc_forward_slash(bytes)
}

/// The macOS and Linux side: `C:/...`, `C:\...`, `//server/share` (as git on
/// Windows writes `\\wsl.localhost\...`), or `\\server\share`. Git never writes
/// any of these for a path on Unix. A user can type `//tmp/wt` for `/tmp/wt`
/// though, so a path with leading slashes that exists here is not foreign.
#[cfg(not(windows))]
pub(crate) fn is_foreign_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    is_foreign_unix_bytes(bytes) && !(bytes.starts_with(b"/") && path.exists())
}

#[cfg(any(not(windows), test))]
pub(crate) fn is_foreign_unix_bytes(bytes: &[u8]) -> bool {
    matches!(bytes, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
        || is_unc_forward_slash(bytes)
        || is_unc_backslash(bytes)
}

/// `//server/share` (and `//?/C:/...`, `//./...`) as git writes it on Windows:
/// two leading slashes followed by two non-empty slash-separated components.
/// Redundant-slash POSIX paths like `///home/me/wt` or bare `//wt` are not UNC.
fn is_unc_forward_slash(bytes: &[u8]) -> bool {
    let Some(rest) = bytes.strip_prefix(b"//") else {
        return false;
    };
    let Some(sep) = rest.iter().position(|&b| b == b'/' || b == b'\\') else {
        return false;
    };
    sep > 0 && rest.get(sep + 1).is_some_and(|&b| b != b'/' && b != b'\\')
}

/// `\\server\share` (and `\\?\C:\...`, `\\.\...`) as Windows tools write UNC
/// paths. Bare `\\wt` or `\\\foo` are not UNC.
#[cfg(any(not(windows), test))]
fn is_unc_backslash(bytes: &[u8]) -> bool {
    let Some(rest) = bytes.strip_prefix(b"\\\\") else {
        return false;
    };
    let Some(sep) = rest.iter().position(|&b| b == b'\\' || b == b'/') else {
        return false;
    };
    sep > 0 && rest.get(sep + 1).is_some_and(|&b| b != b'\\' && b != b'/')
}

/// Refuse to open a local worktree that only another operating system can see.
/// Windows, for one, would resolve `/home/me/wt` to an unrelated `C:\home\me\wt`.
pub fn ensure_local(path: &Path) -> crate::error::Result<()> {
    if is_foreign_path(path) {
        return Err(crate::error::Error::Other(format!(
            "{} was {FOREIGN_LOCK_REASON}; open it there",
            path.display()
        )));
    }
    Ok(())
}

/// Lock reason shown for a worktree with a foreign path.
pub(crate) const FOREIGN_LOCK_REASON: &str = if cfg!(windows) {
    "created on Linux or WSL"
} else {
    "created on Windows"
};

/// `Command::new(program)`, without a console window when the current process
/// has no console of its own, and with the login shell's environment once the
/// app has read it (see [`crate::shell_env`]). Use it for every
/// non-interactive child process.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    crate::shell_env::apply(&mut command);
    #[cfg(windows)]
    windows::hide_console(&mut command);
    command
}

/// [`command`], but first waits for the login shell's environment. For
/// programs that run the user's own tools: `sh`, and git with its hooks and
/// credential helpers. Not for the UI thread.
pub(crate) fn user_command(program: impl AsRef<OsStr>) -> Command {
    // A failure is reported once by the app. The command still runs, with the
    // environment this process has.
    let _ = crate::shell_env::wait();
    command(program)
}

/// The POSIX `sh` that runs user-supplied command strings. Callers add `-c`.
pub fn shell() -> Command {
    #[cfg(windows)]
    return user_command(windows::sh_program());
    #[cfg(not(windows))]
    user_command("sh")
}

/// Is `path` a file the OS would run?
pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        windows::has_executable_extension(path) && path.is_file()
    }
}

/// First executable called `name` on `$PATH`. On Windows, `name` may omit its
/// extension (`code` finds `code.cmd`).
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = crate::shell_env::var("PATH")?;
    let mut dirs = search_dirs(&path);
    dirs.find_map(|dir| {
        #[cfg(windows)]
        return windows::with_executable_extension(&dir.join(name));
        #[cfg(not(windows))]
        Some(dir.join(name)).filter(|candidate| is_executable_file(candidate))
    })
}

/// The directories in a `PATH` value. An empty entry means the current
/// directory on macOS and Linux and is kept there; Windows skips it.
fn search_dirs(path: &OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    std::env::split_paths(path).filter(|dir| cfg!(unix) || !dir.as_os_str().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_foreign_unix_bytes_accepts_only_windows_paths() {
        for foreign in [
            "C:/Users/me/wt",
            "d:/wt",
            "C:/",
            r"C:\wt",
            r"C:\",
            "//wsl.localhost/Ubuntu/home/me/wt",
            "//?/C:/wt",
            r"\\wsl.localhost\Ubuntu\home\me\wt",
            r"\\?\C:\Users\me\wt",
            r"\\server\share",
        ] {
            assert!(is_foreign_unix_bytes(foreign.as_bytes()), "{foreign}");
        }
        for local in [
            "/home/me/wt",
            "/mnt/c/wt",
            "/tmp/C:/repo",
            "foo/C:/bar",
            "./C:/bar",
            "/",
            "//",
            "//wt",
            "///home/me/wt",
            r"\\",
            r"\\wt",
            r"\\\server\share",
            "../wt",
            "C:",
            "CC:/x",
            "",
        ] {
            assert!(!is_foreign_unix_bytes(local.as_bytes()), "{local}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_path_with_two_leading_slashes_is_local() {
        let tmp = tempfile::tempdir().unwrap();
        let doubled = PathBuf::from(format!("/{}", tmp.path().display()));
        assert!(doubled.to_string_lossy().starts_with("//"));
        assert!(ensure_local(&doubled).is_ok());
        assert!(ensure_local(&doubled.join("missing")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn is_foreign_path_accepts_only_windows_paths() {
        for foreign in [
            "C:/Users/me/wt",
            "d:/wt",
            "C:/",
            r"C:\wt",
            r"C:\",
            "//wsl.localhost/Ubuntu/home/me/wt",
            r"\\wsl.localhost\Ubuntu\home\me\wt",
            r"\\?\C:\Users\me\wt",
        ] {
            assert!(is_foreign_path(Path::new(foreign)), "{foreign}");
            assert!(ensure_local(Path::new(foreign)).is_err(), "{foreign}");
        }
        for local in [
            "/home/me/wt",
            "/mnt/c/wt",
            "/tmp/C:/repo",
            "foo/C:/bar",
            "./C:/bar",
            "/",
            "//",
            "//wt",
            "///home/me/wt",
            r"\\",
            r"\\wt",
            "../wt",
            "C:",
            "CC:/x",
            "",
        ] {
            assert!(!is_foreign_path(Path::new(local)), "{local}");
            assert!(ensure_local(Path::new(local)).is_ok(), "{local}");
        }
    }

    #[test]
    fn search_dirs_keeps_an_empty_entry_on_unix_and_skips_it_on_windows() {
        let path = std::env::join_paths(["a", "", "b"]).unwrap();
        let dirs: Vec<PathBuf> = search_dirs(&path).collect();
        #[cfg(unix)]
        assert_eq!(dirs, ["a", "", "b"].map(PathBuf::from));
        #[cfg(windows)]
        assert_eq!(dirs, ["a", "b"].map(PathBuf::from));
    }
}

#[cfg(windows)]
pub(crate) use windows::{
    copy_to_clipboard, file_identity, process_is_running, with_executable_extension,
};

#[cfg(windows)]
mod windows {
    use std::ffi::OsString;
    use std::fs::OpenOptions;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::process::Command;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GlobalFree, ERROR_INVALID_PARAMETER, STILL_ACTIVE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    };
    use windows_sys::Win32::System::Console::GetConsoleCP;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, CREATE_NO_WINDOW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// `\\?\C:\x` → `C:\x` and `\\?\UNC\server\share\x` → `\\server\share\x`.
    /// Other verbatim paths have no plain spelling and are returned unchanged.
    pub(super) fn strip_verbatim(path: PathBuf) -> PathBuf {
        let mut components = path.components();
        let Some(Component::Prefix(prefix)) = components.next() else {
            return path;
        };
        let mut plain = match prefix.kind() {
            Prefix::VerbatimDisk(letter) => OsString::from(format!("{}:", letter as char)),
            Prefix::VerbatimUNC(server, share) => {
                let mut root = OsString::from(r"\\");
                root.push(server);
                root.push(r"\");
                root.push(share);
                root
            }
            _ => return path,
        };
        plain.push(components.as_path());
        PathBuf::from(plain)
    }

    pub(super) fn hide_console(command: &mut Command) {
        // SAFETY: no preconditions. Zero means this process has no console, so
        // a console child would otherwise be given a new, visible one.
        if unsafe { GetConsoleCP() } == 0 {
            command.creation_flags(CREATE_NO_WINDOW);
        }
    }

    /// Git for Windows' `sh.exe`. `Git\bin\sh.exe` is preferred over the one
    /// in `usr\bin` because it also puts git's Unix tools on `PATH`. WSL's
    /// `bash.exe` is never considered: it runs in a different filesystem.
    pub(super) fn sh_program() -> &'static Path {
        static SH: OnceLock<PathBuf> = OnceLock::new();
        SH.get_or_init(|| locate_sh().unwrap_or_else(|| PathBuf::from("sh")))
    }

    fn locate_sh() -> Option<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if dir.join("git.exe").is_file() {
                    // `<root>\cmd`, `<root>\bin`, or `<root>\mingw64\bin`.
                    roots.extend(dir.ancestors().skip(1).take(2).map(Path::to_path_buf));
                }
            }
        }
        for (var, rest) in [
            ("ProgramFiles", r"Git"),
            ("LOCALAPPDATA", r"Programs\Git"),
            ("ProgramFiles(x86)", r"Git"),
        ] {
            if let Some(base) = std::env::var_os(var) {
                roots.push(PathBuf::from(base).join(rest));
            }
        }
        let bundled = |rel: &str| {
            roots
                .iter()
                .map(|root| root.join(rel))
                .find(|candidate| candidate.is_file())
        };
        bundled(r"bin\sh.exe")
            .or_else(|| bundled(r"usr\bin\sh.exe"))
            .or_else(|| super::find_program("sh"))
    }

    const EXECUTABLE_EXTENSIONS: [&str; 4] = ["exe", "cmd", "bat", "com"];

    pub(super) fn has_executable_extension(path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                EXECUTABLE_EXTENSIONS
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
            })
    }

    /// `path` when it is executable, else `path` with the first executable
    /// extension that names a file.
    pub(crate) fn with_executable_extension(path: &Path) -> Option<PathBuf> {
        if super::is_executable_file(path) {
            return Some(path.to_path_buf());
        }
        EXECUTABLE_EXTENSIONS.iter().find_map(|ext| {
            let mut candidate = path.as_os_str().to_os_string();
            candidate.push(".");
            candidate.push(ext);
            Some(PathBuf::from(candidate)).filter(|c| c.is_file())
        })
    }

    /// Is a process with this id still running? Unknown counts as running, so
    /// callers never clean up after a live process.
    pub(crate) fn process_is_running(pid: u32) -> bool {
        // SAFETY: the handle is checked and closed; `code` outlives the call.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return io::Error::last_os_error().raw_os_error()
                    != Some(ERROR_INVALID_PARAMETER as i32);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            ok == 0 || code == STILL_ACTIVE as u32
        }
    }

    /// What identifies one version of a file. Times are in 100 ns ticks.
    pub(crate) struct FileIdentity {
        pub(crate) volume: u64,
        pub(crate) index: u64,
        pub(crate) size: u64,
        pub(crate) modified: i64,
        pub(crate) changed: i64,
    }

    /// Identity of the file or directory at `path`, following symlinks. The
    /// file index matters: git replaces refs by renaming a same-sized file
    /// into place, which the coarse NTFS clock alone can miss.
    pub(crate) fn file_identity(path: &Path) -> io::Result<FileIdentity> {
        let file = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let handle = file.as_raw_handle();
        // SAFETY: both structs are plain data that all-zero bytes initialize,
        // and `handle` stays open for both calls.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(handle, &mut info) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut basic: FILE_BASIC_INFO = std::mem::zeroed();
            if GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(FileIdentity {
                volume: u64::from(info.dwVolumeSerialNumber),
                index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
                size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
                modified: basic.LastWriteTime,
                changed: basic.ChangeTime,
            })
        }
    }

    /// Replace the clipboard with `text`.
    pub(crate) fn copy_to_clipboard(text: &str) -> io::Result<()> {
        let wide: Vec<u16> = std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // Another program may hold the clipboard for a moment.
        let mut attempts = 0;
        // SAFETY: a null owner window is allowed.
        while unsafe { OpenClipboard(std::ptr::null_mut()) } == 0 {
            attempts += 1;
            if attempts == 10 {
                return Err(io::Error::last_os_error());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // SAFETY: the clipboard is open. The allocation holds `wide.len()`
        // UTF-16 units, and belongs to the system once SetClipboardData succeeds.
        let result = unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(wide.as_slice()));
            let target = if memory.is_null() {
                std::ptr::null_mut()
            } else {
                GlobalLock(memory).cast::<u16>()
            };
            if target.is_null() {
                Err(io::Error::last_os_error())
            } else {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
                GlobalUnlock(memory);
                EmptyClipboard();
                if SetClipboardData(u32::from(CF_UNICODETEXT), memory).is_null() {
                    let error = io::Error::last_os_error();
                    GlobalFree(memory);
                    Err(error)
                } else {
                    Ok(())
                }
            }
        };
        // SAFETY: opened above.
        unsafe { CloseClipboard() };
        result
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn strip_verbatim_returns_plain_paths() {
            for (verbatim, plain) in [
                (r"\\?\C:\a b\c", r"C:\a b\c"),
                (r"\\?\C:\", r"C:\"),
                (r"\\?\UNC\server\share\x", r"\\server\share\x"),
                (r"C:\a", r"C:\a"),
            ] {
                assert_eq!(
                    strip_verbatim(PathBuf::from(verbatim)).as_os_str(),
                    plain,
                    "{verbatim}"
                );
            }
        }

        #[test]
        fn is_foreign_path_accepts_only_posix_paths() {
            for foreign in [
                "/home/me/wt",
                "/mnt/c/wt",
                "/",
                "///home/me/wt",
                "//",
                "//wt",
            ] {
                assert!(
                    super::super::is_foreign_path(Path::new(foreign)),
                    "{foreign}"
                );
                assert_eq!(super::super::native_path(foreign).as_os_str(), foreign);
            }
            for local in [
                "C:/wt",
                r"C:\wt",
                "//server/share",
                "//server/share/wt",
                "//?/C:/wt",
                "//./C:/wt",
                r"\\server\share",
                "../wt",
                r"\wt",
                "",
            ] {
                assert!(!super::super::is_foreign_path(Path::new(local)), "{local}");
            }
            for unc in [
                "//server/share",
                "//server/share/wt",
                "//?/C:/wt",
                "//./C:/wt",
            ] {
                assert!(
                    super::super::native_path(unc).is_absolute(),
                    "native_path({unc:?}) should be absolute"
                );
            }
        }

        #[test]
        fn canonicalize_matches_paths_written_by_git() {
            let tmp = tempfile::tempdir().unwrap();
            let canonical = super::super::canonicalize(tmp.path()).unwrap();
            assert!(!canonical.to_string_lossy().starts_with(r"\\?\"));
            let git_style = canonical.to_string_lossy().replace('\\', "/");
            assert_eq!(
                super::super::native_path(&git_style).as_os_str(),
                canonical.as_os_str()
            );
        }

        #[test]
        fn shell_passes_scripts_and_arguments_through_unchanged() {
            let output = super::super::shell()
                .arg("-c")
                .arg(r#"printf '%s|' "$0" 'a\b' "c  d" '*' 'é' && command -v cp >/dev/null"#)
                .arg(r"C:\dir with space\é")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                "C:\\dir with space\\é|a\\b|c  d|*|é|"
            );
        }

        #[test]
        fn process_is_running_tells_live_from_dead() {
            assert!(process_is_running(std::process::id()));
            let mut child = super::super::shell()
                .args(["-c", "exit 0"])
                .spawn()
                .unwrap();
            let pid = child.id();
            child.wait().unwrap();
            drop(child);
            assert!(!process_is_running(pid));
        }

        #[test]
        fn file_identity_changes_when_a_same_sized_file_is_renamed_over() {
            let tmp = tempfile::tempdir().unwrap();
            let target = tmp.path().join("ref");
            let next = tmp.path().join("ref.lock");
            std::fs::write(&target, "aaaa").unwrap();
            let before = file_identity(&target).unwrap();
            std::fs::write(&next, "bbbb").unwrap();
            std::fs::rename(&next, &target).unwrap();
            let after = file_identity(&target).unwrap();
            assert_eq!(before.size, after.size);
            assert_ne!(before.index, after.index);
        }
    }
}
