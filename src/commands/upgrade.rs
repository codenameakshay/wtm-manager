//! `wtm upgrade` (alias `update`) — print upgrade instructions for how this
//! copy of `wtm` was installed. Never downloads, installs, or uses the network.

use std::fs;
use std::path::{Path, PathBuf};

use crate::cli::GlobalArgs;
use crate::error::Result;
use crate::update::{self, Version};

const BREW_UPGRADE: &str = "brew upgrade wtm-manager";
const CARGO_UPGRADE: &str =
    "cargo install --git https://github.com/codenameakshay/wtm-manager --locked --force";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallMethod {
    Homebrew,
    CargoSource,
    Installer,
    Manual,
}

/// Print the known version status and upgrade command on stdout.
pub fn run(_global: &GlobalArgs) -> Result<()> {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| crate::platform::canonicalize(&p).unwrap_or(p));
    let cargo_home = detect_cargo_home();
    let cargo_bin = cargo_home.as_deref().map(|h| {
        let bin = h.join("bin");
        crate::platform::canonicalize(&bin).unwrap_or(bin)
    });
    let cargo_installed = cargo_home
        .as_deref()
        .is_some_and(|h| crates_toml_mentions_wtm(&h.join(".crates.toml")));

    let method = match exe.as_deref() {
        Some(path) => install_method_with_cargo_bin(path, cargo_bin.as_deref(), cargo_installed),
        None => InstallMethod::Manual,
    };

    print!(
        "{}",
        render(
            update::current(),
            update::known_version(),
            exe.as_deref(),
            method
        )
    );
    Ok(())
}

fn status_line(current: Version, known: Option<Version>) -> String {
    match known {
        Some(latest) if latest > current => {
            format!("wtm {latest} is available. You have {current}.")
        }
        Some(_) => format!("wtm {current} is the latest version we know of."),
        None => format!("You have wtm {current}."),
    }
}

fn installer_command() -> &'static str {
    if cfg!(windows) {
        update::WINDOWS_INSTALLER
    } else {
        update::UNIX_INSTALLER
    }
}

fn render(
    current: Version,
    known: Option<Version>,
    exe: Option<&Path>,
    method: InstallMethod,
) -> String {
    let mut out = String::new();
    out.push_str(&status_line(current, known));
    out.push_str("\n\n");

    match method {
        InstallMethod::Homebrew => {
            out.push_str("Installed with Homebrew. To upgrade, run:\n");
            out.push_str(&format!("  {BREW_UPGRADE}\n"));
        }
        InstallMethod::CargoSource => {
            out.push_str("Installed from source with Cargo. To upgrade, run:\n");
            out.push_str(&format!("  {CARGO_UPGRADE}\n"));
        }
        InstallMethod::Installer => {
            out.push_str("Installed with the installer script. To upgrade, run:\n");
            out.push_str(&format!("  {}\n", installer_command()));
        }
        InstallMethod::Manual => {
            if let Some(path) = exe {
                out.push_str(&format!(
                    "The copy at {} looks installed by hand.\n",
                    path.display()
                ));
            } else {
                out.push_str("This copy looks installed by hand.\n");
            }
            out.push_str("Replace it with the installer script:\n");
            out.push_str(&format!("  {}\n", installer_command()));
            out.push_str("Or download a build from:\n");
            out.push_str(&format!("  {}\n", update::RELEASES_URL));
        }
    }

    out.push_str(&format!(
        "\nThe desktop app updates separately: {}\n",
        update::RELEASES_URL
    ));
    out
}

#[cfg(test)]
fn install_method(exe: &Path, cargo_installed: bool) -> InstallMethod {
    install_method_with_cargo_bin(exe, None, cargo_installed)
}

fn install_method_with_cargo_bin(
    exe: &Path,
    cargo_bin: Option<&Path>,
    cargo_installed: bool,
) -> InstallMethod {
    if exe.components().any(|c| c.as_os_str() == "Cellar") {
        return InstallMethod::Homebrew;
    }
    if in_cargo_bin(exe, cargo_bin) {
        return if cargo_installed {
            InstallMethod::CargoSource
        } else {
            InstallMethod::Installer
        };
    }
    InstallMethod::Manual
}

fn in_cargo_bin(exe: &Path, cargo_bin: Option<&Path>) -> bool {
    let Some(parent) = exe.parent() else {
        return false;
    };
    if let Some(bin) = cargo_bin {
        if parent == bin {
            return true;
        }
    }
    parent.file_name().is_some_and(|n| n == "bin")
        && parent
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == ".cargo")
}

fn detect_cargo_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CARGO_HOME") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    crate::platform::home_env().map(|h| PathBuf::from(h).join(".cargo"))
}

fn crates_toml_mentions_wtm(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|contents| crates_toml_has_wtm_git(&contents))
}

fn crates_toml_has_wtm_git(contents: &str) -> bool {
    contents.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("\"wtm ") && trimmed.contains(update::REPO_URL)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_method_detects_all_four_sources() {
        assert_eq!(
            install_method(
                Path::new("/opt/homebrew/Cellar/wtm-manager/0.12.0/bin/wtm"),
                false
            ),
            InstallMethod::Homebrew
        );
        assert_eq!(
            install_method(
                Path::new("/home/linuxbrew/.linuxbrew/Cellar/wtm-manager/0.12.0/bin/wtm"),
                true
            ),
            InstallMethod::Homebrew
        );
        assert_eq!(
            install_method(Path::new("/Users/me/.cargo/bin/wtm"), true),
            InstallMethod::CargoSource
        );
        assert_eq!(
            install_method(Path::new("/Users/me/.cargo/bin/wtm"), false),
            InstallMethod::Installer
        );
        assert_eq!(
            install_method(Path::new("/usr/local/bin/wtm"), false),
            InstallMethod::Manual
        );
        assert_eq!(
            install_method(Path::new("/usr/local/bin/wtm"), true),
            InstallMethod::Manual
        );
        assert_eq!(
            install_method_with_cargo_bin(
                Path::new("/custom/cargo/bin/wtm"),
                Some(Path::new("/custom/cargo/bin")),
                true,
            ),
            InstallMethod::CargoSource
        );
        assert_eq!(
            install_method_with_cargo_bin(
                Path::new("/custom/cargo/bin/wtm"),
                Some(Path::new("/custom/cargo/bin")),
                false,
            ),
            InstallMethod::Installer
        );
    }

    #[test]
    fn crates_toml_matching_checks_crate_name_and_repo_url() {
        let matching = r#"
[v1]
"wtm 0.12.0 (git+https://github.com/codenameakshay/wtm-manager#abc123)" = ["wtm"]
"#;
        assert!(crates_toml_has_wtm_git(matching));

        let other_crate = r#"
[v1]
"wtm-other 0.12.0 (git+https://github.com/codenameakshay/wtm-manager#abc123)" = ["wtm-other"]
"#;
        assert!(!crates_toml_has_wtm_git(other_crate));

        let crates_io_wtm = r#"
[v1]
"wtm 0.1.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["wtm"]
"#;
        assert!(!crates_toml_has_wtm_git(crates_io_wtm));
    }

    #[test]
    fn status_line_covers_newer_current_and_unknown() {
        let cur = Version::parse("0.12.0").unwrap();
        assert_eq!(
            status_line(cur, Version::parse("0.13.0")),
            "wtm 0.13.0 is available. You have 0.12.0."
        );
        assert_eq!(
            status_line(cur, Version::parse("0.12.0")),
            "wtm 0.12.0 is the latest version we know of."
        );
        assert_eq!(
            status_line(cur, Version::parse("0.11.0")),
            "wtm 0.12.0 is the latest version we know of."
        );
        assert_eq!(status_line(cur, None), "You have wtm 0.12.0.");
    }

    #[test]
    fn render_includes_separate_app_notice_for_every_method() {
        let cur = Version::parse("0.12.0").unwrap();
        let exe = Path::new("/tmp/wtm");
        for method in [
            InstallMethod::Homebrew,
            InstallMethod::CargoSource,
            InstallMethod::Installer,
            InstallMethod::Manual,
        ] {
            let out = render(cur, None, Some(exe), method);
            assert!(out.contains(&format!(
                "The desktop app updates separately: {}",
                update::RELEASES_URL
            )));
        }
        let manual = render(cur, None, Some(exe), InstallMethod::Manual);
        assert!(manual.contains("installed by hand"));
        assert!(manual.contains("/tmp/wtm"));
    }
}
