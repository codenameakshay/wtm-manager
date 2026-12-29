//! Background update checking for the latest public GitHub release.
//!
//! Sends a single HTTPS request via the system `curl` binary with `-q` (so
//! `~/.curlrc` is ignored) and reads only the redirect URL; no user data or
//! current version is sent. State lives in two files under
//! [`crate::config::global_config_dir`]: `update-check` (curl's raw stdout,
//! mtime = last check attempt) and `update-notice` (last announced version,
//! mtime = last announcement).

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, SystemTime};
use std::{fmt, io};

/// GitHub repository URL.
pub(crate) const REPO_URL: &str = "https://github.com/codenameakshay/wtm-manager";

/// Public releases page URL.
pub const RELEASES_URL: &str = "https://github.com/codenameakshay/wtm-manager/releases";

/// Endpoint whose redirect URL names the latest release tag.
const LATEST_RELEASE_URL: &str = "https://github.com/codenameakshay/wtm-manager/releases/latest";

/// One-line shell installer for macOS and Linux (mirrors the README).
pub(crate) const UNIX_INSTALLER: &str =
    "curl --proto '=https' --tlsv1.2 -LsSf https://github.com/codenameakshay/wtm-manager/releases/latest/download/wtm-installer.sh | sh";

/// One-line PowerShell installer for Windows (mirrors the README).
pub(crate) const WINDOWS_INSTALLER: &str = r#"powershell -ExecutionPolicy ByPass -c "irm https://github.com/codenameakshay/wtm-manager/releases/latest/download/wtm-installer.ps1 | iex""#;

const CHECK_FILE: &str = "update-check";
const NOTICE_FILE: &str = "update-notice";
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const NOTICE_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_STATE_BYTES: u64 = 4096;

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

/// Strict `major.minor.patch` release version.
///
/// Everything printed to the user goes through this type rather than raw
/// state-file contents, so control characters or unexpected text cannot leak.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    /// Parse an optional leading `v` followed by exactly three ASCII-digit
    /// numeric components separated by `.` (rejects prereleases and extras).
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.strip_prefix('v').unwrap_or(raw);
        let mut parts = s.split('.');
        let major = parse_component(parts.next()?)?;
        let minor = parse_component(parts.next()?)?;
        let patch = parse_component(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_component(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// The running binary's version, without any prerelease suffix.
pub fn current() -> Version {
    let part = |text: &str| text.parse().unwrap_or(0);
    Version {
        major: part(env!("CARGO_PKG_VERSION_MAJOR")),
        minor: part(env!("CARGO_PKG_VERSION_MINOR")),
        patch: part(env!("CARGO_PKG_VERSION_PATCH")),
    }
}

/// Cached latest release version if it is strictly newer than [`current`].
/// Never uses the network.
pub fn known_newer() -> Option<Version> {
    let dir = crate::config::global_config_dir()?;
    known_newer_in(&dir.join(CHECK_FILE), current())
}

/// Cached latest release version from `update-check`, whether newer or not.
/// Never uses the network.
pub(crate) fn known_version() -> Option<Version> {
    let dir = crate::config::global_config_dir()?;
    read_check_version(&dir.join(CHECK_FILE))
}

/// Whether update checking is enabled (env override and config setting).
pub fn enabled() -> bool {
    enabled_from(
        std::env::var_os("WTM_NO_UPDATE_CHECK").as_deref(),
        crate::config::load_global().update_check,
    )
}

fn enabled_from(no_update_env: Option<&OsStr>, config_enabled: bool) -> bool {
    !is_non_empty(no_update_env) && config_enabled
}

fn is_non_empty(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// Check for a newer release synchronously when enabled and due. Intended for
/// the desktop app's background thread.
pub fn refresh_blocking() -> Option<Version> {
    if !enabled() {
        return None;
    }
    let dir = crate::config::global_config_dir()?;
    let check_path = dir.join(CHECK_FILE);
    if is_check_due(file_mtime(&check_path), SystemTime::now()) {
        if let Some(mut child) = spawn_curl(&dir, &check_path) {
            let _ = child.wait();
        }
    }
    known_newer_in(&check_path, current())
}

/// Run the non-blocking post-command notice and background refresh.
/// Never fails, never prints errors, and never waits for the network.
pub fn after_command(args: &[OsString], quiet: bool) {
    let stdout_is_tty = io::stdout().is_terminal();
    let stderr_is_tty = io::stderr().is_terminal();
    if !(stdout_is_tty && stderr_is_tty) {
        return;
    }
    let has_json = args.iter().any(|arg| arg == "--json");
    let ci = is_non_empty(std::env::var_os("CI").as_deref());
    if !should_run_after_command(stdout_is_tty, stderr_is_tty, quiet, ci, has_json, enabled()) {
        return;
    }

    let Some(dir) = crate::config::global_config_dir() else {
        return;
    };
    let now = SystemTime::now();
    let check_path = dir.join(CHECK_FILE);
    let check_mtime = file_mtime(&check_path);

    if check_mtime.is_some() {
        let current = current();
        if let Some(newer) = known_newer_in(&check_path, current) {
            let notice_path = dir.join(NOTICE_FILE);
            let last_notice = read_notice(&notice_path);
            if should_show_notice(newer, last_notice, now) {
                let _ = writeln!(
                    io::stderr(),
                    "wtm {newer} is available (you have {current}). Run `wtm upgrade` to see how to update."
                );
                record_notice(&dir, &notice_path, newer, now);
            }
        }
    }

    if is_check_due(check_mtime, now) {
        let _ = spawn_curl(&dir, &check_path);
    }
}

fn should_run_after_command(
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    quiet: bool,
    ci_set: bool,
    has_json_arg: bool,
    check_enabled: bool,
) -> bool {
    stdout_is_tty && stderr_is_tty && !quiet && !ci_set && !has_json_arg && check_enabled
}

fn is_check_due(mtime: Option<SystemTime>, now: SystemTime) -> bool {
    let Some(mtime) = mtime else {
        return true;
    };
    match now.duration_since(mtime) {
        Ok(age) => age > CHECK_INTERVAL,
        Err(_) => true,
    }
}

fn should_show_notice(
    newer: Version,
    last_notice: Option<(Version, SystemTime)>,
    now: SystemTime,
) -> bool {
    let Some((last_version, last_mtime)) = last_notice else {
        return true;
    };
    if last_version != newer {
        return true;
    }
    match now.duration_since(last_mtime) {
        Ok(age) => age > NOTICE_INTERVAL,
        Err(_) => true,
    }
}

fn parse_redirect_url(contents: &str) -> Option<Version> {
    let (_, tag) = contents.trim().rsplit_once("/tag/")?;
    Version::parse(tag)
}

fn known_newer_in(check_path: &Path, current: Version) -> Option<Version> {
    read_check_version(check_path).filter(|&latest| latest > current)
}

fn read_check_version(path: &Path) -> Option<Version> {
    let contents = read_small_string(path)?;
    parse_redirect_url(&contents)
}

fn read_notice(path: &Path) -> Option<(Version, SystemTime)> {
    let mtime = file_mtime(path)?;
    let contents = read_small_string(path)?;
    let version = Version::parse(contents.trim())?;
    Some((version, mtime))
}

fn record_notice(dir: &Path, path: &Path, version: Version, now: SystemTime) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(mut file) = File::create(path) {
        let _ = writeln!(file, "{version}");
        let _ = file.set_modified(now);
    }
}

fn read_small_string(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = String::new();
    file.take(MAX_STATE_BYTES).read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn spawn_curl(dir: &Path, check_path: &Path) -> Option<Child> {
    fs::create_dir_all(dir).ok()?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(check_path)
        .ok()?;
    // Explicitly stamp mtime so truncating an already-empty file still pushes
    // back the next retry by 24h even if curl is missing or offline.
    let _ = file.set_modified(SystemTime::now());

    let mut cmd = crate::platform::command("curl");
    cmd.args([
        "-q",
        "-s",
        "-m",
        "5",
        "--proto",
        "=https",
        "-A",
        "wtm",
        "-o",
        NULL_DEVICE,
        "-w",
        "%{redirect_url}",
        LATEST_RELEASE_URL,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::from(file))
    .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_accepts_strict_semver_with_optional_v() {
        assert_eq!(
            Version::parse("v0.11.1"),
            Some(Version {
                major: 0,
                minor: 11,
                patch: 1
            })
        );
        assert_eq!(
            Version::parse("1.2.3"),
            Some(Version {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert_eq!(Version::parse("v0.12.0").unwrap().to_string(), "0.12.0");
    }

    #[test]
    fn version_parse_rejects_prereleases_garbage_and_escapes() {
        for bad in [
            "",
            "v",
            "V1.2.3",
            "vv1.2.3",
            "1.2",
            "1.2.3.4",
            "1.2.3-rc.1",
            "v1.2.3-beta",
            "1.2.3+build.1",
            " 1.2.3",
            "1.2.3\n",
            "1.2.3\x1b[31m",
            "\x1b]0;title\x071.2.3",
            "+1.2.3",
            "1.-2.3",
            "1..3",
            "a.b.c",
            "99999999999999999999999999.0.0",
        ] {
            assert_eq!(Version::parse(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn version_ordering_compares_numeric_components() {
        let v0_9 = Version::parse("0.9.9").unwrap();
        let v0_10 = Version::parse("0.10.0").unwrap();
        let v0_12 = Version::parse("0.12.0").unwrap();
        let v0_12_1 = Version::parse("0.12.1").unwrap();
        let v1_0 = Version::parse("1.0.0").unwrap();

        assert!(v0_9 < v0_10);
        assert!(v0_10 < v0_12);
        assert!(v0_12 < v0_12_1);
        assert!(v0_12_1 < v1_0);
        assert_eq!(Version::parse("v0.12.0"), Version::parse("0.12.0"));
    }

    #[test]
    fn parse_redirect_url_extracts_last_tag_component() {
        assert_eq!(
            parse_redirect_url(
                "https://github.com/codenameakshay/wtm-manager/releases/tag/v0.13.0"
            ),
            Version::parse("0.13.0")
        );
        assert_eq!(
            parse_redirect_url(
                "https://github.com/codenameakshay/wtm-manager/releases/tag/v0.13.0\n"
            ),
            Version::parse("0.13.0")
        );
        assert_eq!(parse_redirect_url(""), None);
        assert_eq!(
            parse_redirect_url(
                "https://github.com/codenameakshay/wtm-manager/releases/tag/v0.13.0-rc.1"
            ),
            None
        );
        assert_eq!(
            parse_redirect_url(
                "https://github.com/codenameakshay/wtm-manager/releases/tag/v0.13.0\x1b[2J"
            ),
            None
        );
        assert_eq!(
            parse_redirect_url("https://github.com/codenameakshay/wtm-manager/releases/latest"),
            None
        );
    }

    #[test]
    fn check_due_handles_missing_fresh_stale_and_future_mtimes() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000_000);
        assert!(is_check_due(None, now));
        assert!(!is_check_due(Some(now), now));
        assert!(!is_check_due(Some(now - CHECK_INTERVAL), now));
        assert!(is_check_due(
            Some(now - CHECK_INTERVAL - Duration::from_secs(1)),
            now
        ));
        assert!(is_check_due(Some(now + Duration::from_secs(1)), now));
    }

    #[test]
    fn notice_shows_once_then_after_seven_days_or_for_new_version() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000_000);
        let v13 = Version::parse("0.13.0").unwrap();
        let v14 = Version::parse("0.14.0").unwrap();

        assert!(should_show_notice(v13, None, now));
        assert!(!should_show_notice(v13, Some((v13, now)), now));
        assert!(!should_show_notice(
            v13,
            Some((v13, now - NOTICE_INTERVAL)),
            now
        ));
        assert!(should_show_notice(
            v13,
            Some((v13, now - NOTICE_INTERVAL - Duration::from_secs(1))),
            now
        ));
        assert!(should_show_notice(v14, Some((v13, now)), now));
        assert!(should_show_notice(
            v13,
            Some((v13, now + Duration::from_secs(60))),
            now
        ));
    }

    #[test]
    fn silence_rules_suppress_after_command_and_enabled() {
        assert!(should_run_after_command(
            true, true, false, false, false, true
        ));
        assert!(!should_run_after_command(
            false, true, false, false, false, true
        ));
        assert!(!should_run_after_command(
            true, false, false, false, false, true
        ));
        assert!(!should_run_after_command(
            true, true, true, false, false, true
        ));
        assert!(!should_run_after_command(
            true, true, false, true, false, true
        ));
        assert!(!should_run_after_command(
            true, true, false, false, true, true
        ));
        assert!(!should_run_after_command(
            true, true, false, false, false, false
        ));

        assert!(enabled_from(None, true));
        assert!(enabled_from(Some(OsStr::new("")), true));
        assert!(!enabled_from(Some(OsStr::new("1")), true));
        assert!(!enabled_from(Some(OsStr::new("0")), true));
        assert!(!enabled_from(None, false));
    }

    #[test]
    fn known_newer_in_compares_against_current() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(CHECK_FILE);
        let cur = Version::parse("0.12.0").unwrap();

        assert_eq!(known_newer_in(&file, cur), None);

        fs::write(&file, "").unwrap();
        assert_eq!(known_newer_in(&file, cur), None);

        fs::write(
            &file,
            "https://github.com/codenameakshay/wtm-manager/releases/tag/v0.12.0",
        )
        .unwrap();
        assert_eq!(known_newer_in(&file, cur), None);

        fs::write(
            &file,
            "https://github.com/codenameakshay/wtm-manager/releases/tag/v0.11.0",
        )
        .unwrap();
        assert_eq!(known_newer_in(&file, cur), None);

        fs::write(
            &file,
            "https://github.com/codenameakshay/wtm-manager/releases/tag/v0.13.0",
        )
        .unwrap();
        assert_eq!(known_newer_in(&file, cur), Version::parse("0.13.0"));
    }
}
