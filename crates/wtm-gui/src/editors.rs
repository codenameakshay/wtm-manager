//! Which editor the app opens worktrees in: the ones installed on this
//! machine, and the choice between the app's own setting and the shared one.
//!
//! An editor is a shell command, the same kind of value as `editor` in the
//! wtm config. On macOS it is `open -b <bundle id>`, which needs no `code`
//! command and keeps working when the app is moved or updated.

use std::path::Path;
use std::time::Duration;

use wtm::commands::open;

/// An installed editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    pub name: &'static str,
    pub command: String,
}

struct Known {
    name: &'static str,
    /// macOS bundle identifiers.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    bundles: &'static [&'static str],
    /// Program names on Linux and Windows.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    programs: &'static [&'static str],
    /// Flatpak application id.
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
    flatpak: &'static str,
    /// Below `%LOCALAPPDATA%\Programs` or `%ProgramFiles%`.
    #[cfg_attr(not(windows), allow(dead_code))]
    windows_exe: &'static str,
}

const fn known(
    name: &'static str,
    bundles: &'static [&'static str],
    programs: &'static [&'static str],
    flatpak: &'static str,
    windows_exe: &'static str,
) -> Known {
    Known {
        name,
        bundles,
        programs,
        flatpak,
        windows_exe,
    }
}

/// In the order the picker shows them.
#[rustfmt::skip]
const KNOWN: &[Known] = &[
    known("VS Code", &["com.microsoft.VSCode"], &["code"], "com.visualstudio.code", r"Microsoft VS Code\Code.exe"),
    known("VS Code Insiders", &["com.microsoft.VSCodeInsiders"], &["code-insiders"], "", r"Microsoft VS Code Insiders\Code - Insiders.exe"),
    known("Cursor", &["com.todesktop.230313mzl4w4u92"], &["cursor"], "", r"cursor\Cursor.exe"),
    known("Zed", &["dev.zed.Zed"], &["zed", "zeditor", "zedit"], "dev.zed.Zed", r"Zed\Zed.exe"),
    known("Zed Preview", &["dev.zed.Zed-Preview"], &["zed-preview"], "", ""),
    known("Windsurf", &["com.exafunction.windsurf"], &["windsurf"], "", r"Windsurf\Windsurf.exe"),
    known("Antigravity", &["com.google.antigravity"], &["antigravity"], "", r"Antigravity\Antigravity.exe"),
    known("Kiro", &["dev.kiro.desktop"], &["kiro"], "", r"Kiro\Kiro.exe"),
    known("Trae", &["com.trae.app"], &["trae"], "", r"Trae\Trae.exe"),
    known("VSCodium", &["com.vscodium"], &["codium"], "com.vscodium.codium", r"VSCodium\VSCodium.exe"),
    known("Sublime Text", &["com.sublimetext.4", "com.sublimetext.3"], &["subl"], "com.sublimetext.three", r"Sublime Text\sublime_text.exe"),
    known("IntelliJ IDEA", &["com.jetbrains.intellij", "com.jetbrains.intellij.ce"], &["idea", "intellij-idea-ultimate", "intellij-idea-community"], "com.jetbrains.IntelliJ-IDEA-Community", ""),
    known("WebStorm", &["com.jetbrains.WebStorm"], &["webstorm"], "com.jetbrains.WebStorm", ""),
    known("PyCharm", &["com.jetbrains.pycharm", "com.jetbrains.pycharm.ce"], &["pycharm", "pycharm-professional", "pycharm-community"], "com.jetbrains.PyCharm-Community", ""),
    known("GoLand", &["com.jetbrains.goland"], &["goland"], "com.jetbrains.GoLand", ""),
    known("RustRover", &["com.jetbrains.rustrover"], &["rustrover"], "com.jetbrains.RustRover", ""),
    known("CLion", &["com.jetbrains.CLion"], &["clion"], "com.jetbrains.CLion", ""),
    known("PhpStorm", &["com.jetbrains.PhpStorm"], &["phpstorm"], "com.jetbrains.PhpStorm", ""),
    known("RubyMine", &["com.jetbrains.rubymine"], &["rubymine"], "com.jetbrains.RubyMine", ""),
    known("Rider", &["com.jetbrains.rider"], &["rider"], "com.jetbrains.Rider", ""),
    known("Android Studio", &["com.google.android.studio"], &["studio", "android-studio"], "com.google.AndroidStudio", r"Android\Android Studio\bin\studio64.exe"),
    known("Nova", &["com.panic.Nova"], &[], "", ""),
    known("BBEdit", &["com.barebones.bbedit"], &[], "", ""),
    known("TextMate", &["com.macromates.TextMate"], &[], "", ""),
    known("Kate", &[], &["kate"], "org.kde.kate", ""),
];

/// The editors installed on this machine. Looks at the filesystem, and on
/// macOS asks Launch Services, so not for the UI thread.
pub fn installed() -> Vec<Editor> {
    KNOWN
        .iter()
        .filter_map(|known| {
            Some(Editor {
                name: known.name,
                command: installed_command(known)?,
            })
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn installed_command(known: &Known) -> Option<String> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;

    let workspace = NSWorkspace::sharedWorkspace();
    let bundle = known.bundles.iter().find(|bundle| {
        workspace
            .URLsForApplicationsWithBundleIdentifier(&NSString::from_str(bundle))
            .iter()
            .filter_map(|url| url.path())
            // Launch Services still lists an app that is in the Trash.
            .map(|path| path.to_string())
            .any(|path| !path.contains("/.Trash/") && Path::new(&path).exists())
    })?;
    Some(format!("open -b {bundle}"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn installed_command(known: &Known) -> Option<String> {
    let on_path = known
        .programs
        .iter()
        .find(|name| wtm::platform::find_program(name).is_some());
    if let Some(name) = on_path {
        return Some(name.to_string());
    }
    // Places a desktop session's PATH often lacks.
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from);
    let toolbox = home
        .as_ref()
        .map(|h| h.join(".local/share/JetBrains/Toolbox/scripts"));
    let in_dirs = known.programs.iter().flat_map(|name| {
        toolbox
            .iter()
            .map(|dir| dir.join(name))
            .chain(std::iter::once(Path::new("/snap/bin").join(name)))
            .collect::<Vec<_>>()
    });
    let flatpak = (!known.flatpak.is_empty())
        .then(|| {
            home.as_ref()
                .map(|h| h.join(".local/share/flatpak/exports/bin"))
                .into_iter()
                .chain(std::iter::once(std::path::PathBuf::from(
                    "/var/lib/flatpak/exports/bin",
                )))
                .map(|dir| dir.join(known.flatpak))
                .collect::<Vec<_>>()
        })
        .into_iter()
        .flatten();
    let program = in_dirs
        .chain(flatpak)
        .find(|path| wtm::platform::is_executable_file(path))?;
    let quoted = program.to_str()?.replace('\'', r"'\''");
    Some(format!("'{quoted}'"))
}

/// The `.exe` first: the `code` command is a script that shows a console
/// window for a moment.
#[cfg(windows)]
fn installed_command(known: &Known) -> Option<String> {
    let dir = |var: &str, rest: &str| {
        std::env::var_os(var).map(|base| std::path::PathBuf::from(base).join(rest))
    };
    let exe = (!known.windows_exe.is_empty())
        .then(|| [dir("LOCALAPPDATA", "Programs"), dir("ProgramFiles", "")])
        .into_iter()
        .flatten()
        .flatten()
        .map(|dir| dir.join(known.windows_exe))
        .find(|path| path.is_file());
    if let Some(exe) = exe {
        return exe.to_str().map(str::to_string);
    }
    if let Some(name) = known
        .programs
        .iter()
        .find(|name| wtm::platform::find_program(name).is_some())
    {
        return Some(name.to_string());
    }
    let toolbox = dir("LOCALAPPDATA", r"JetBrains\Toolbox\scripts")?;
    known
        .programs
        .iter()
        .map(|name| toolbox.join(format!("{name}.cmd")))
        .find(|path| path.is_file())
        .and_then(|path| path.to_str().map(str::to_string))
}

/// What pressing Open in Editor should do.
#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    Open(String),
    /// Let the user choose first. The text says why, when something is set
    /// but cannot be used.
    Ask(Option<String>),
}

/// The app's own setting wins over the shared one (`configured`, from
/// [`open::configured_editor`]): a choice made in the app's Settings has to
/// take effect there, and the config also serves the terminal, where `vim` is
/// a good answer.
pub fn choose(app_setting: Option<&str>, configured: Option<(String, &str)>) -> Choice {
    let (command, source) = match (app_setting, configured) {
        (Some(command), _) => (command.to_string(), "Settings"),
        (None, Some(configured)) => configured,
        (None, None) => return Choice::Ask(None),
    };
    match terminal_only(&command) {
        Some(reason) => Choice::Ask(Some(format!("Set in {source}: {reason}"))),
        None => Choice::Open(command),
    }
}

/// Why `command` cannot be used here, if it is an editor that draws inside a
/// terminal. The app has none, so it would start and never be seen.
pub fn terminal_only(command: &str) -> Option<String> {
    let program = open::editor_program(command)?;
    let name = Path::new(&program).file_stem()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    let mut args = command.split_whitespace().skip(1);
    let terminal = match lower.as_str() {
        "vi" | "vim" | "nvim" => !args.any(|arg| arg == "-g"),
        "emacs" => args.any(|arg| matches!(arg, "-nw" | "--no-window-system")),
        "ed" | "ex" | "hx" | "helix" | "joe" | "kak" | "micro" | "nano" | "ne" | "pico"
        | "view" => true,
        _ => false,
    };
    terminal.then(|| format!("“{name}” needs a terminal window, so the app can't open it."))
}

/// `command` as shown to the user: the editor's name when it is a known one.
pub fn label<'a>(command: &'a str, installed: &[Editor]) -> &'a str {
    installed
        .iter()
        .find(|editor| editor.command == command)
        .map_or(command, |editor| editor.name)
}

/// Start `command` on `path`, and notice when it fails right away. An editor
/// that keeps running (`code --wait`) counts as opened.
pub fn launch(command: &str, path: &Path) -> Result<(), String> {
    let mut child = open::launch_editor(command, path).map_err(|e| e.to_string())?;
    let (tx, rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .name("editor-wait".to_string())
        .spawn(move || {
            let _ = tx.send(child.wait());
        })
        .is_err()
    {
        return Ok(());
    }
    match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(Ok(status)) if !status.success() => Err(format!("`{command}` failed ({status})")),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_setting_wins_then_the_shared_one_then_ask() {
        let config = || Some(("cursor".to_string(), "the wtm config"));
        assert_eq!(choose(Some("zed"), config()), Choice::Open("zed".into()));
        assert_eq!(choose(None, config()), Choice::Open("cursor".into()));
        assert_eq!(choose(None, None), Choice::Ask(None));
    }

    #[test]
    fn an_editor_that_needs_a_terminal_leads_to_the_question() {
        let Choice::Ask(Some(reason)) = choose(None, Some(("vim".into(), "$EDITOR"))) else {
            panic!("vim must not be started without a terminal");
        };
        assert!(reason.contains("$EDITOR") && reason.contains("vim"));
        for command in [
            "/usr/bin/nvim -p",
            "nano",
            "hx",
            "emacs -nw",
            "VIM",
            "Nano.exe",
        ] {
            assert!(terminal_only(command).is_some(), "{command}");
        }
        for command in [
            "code --wait",
            "vim -g",
            "VIM -g",
            "emacs",
            "open -b dev.zed.Zed",
            "",
        ] {
            assert!(terminal_only(command).is_none(), "{command}");
        }
    }

    #[test]
    fn a_command_that_fails_at_once_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = launch("sh -c 'exit 3'", dir.path()).unwrap_err();
        assert!(error.contains("exit"), "{error}");
        launch("sh -c 'exit 0'", dir.path()).unwrap();
        launch("definitely-not-a-real-wtm-editor", dir.path()).unwrap_err();
    }

    /// Finder is on every Mac, so this checks the real lookup.
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_apps_are_found_by_bundle_id() {
        let app = |bundles| known("Finder", bundles, &[], "", "");
        assert_eq!(
            installed_command(&app(&["dev.wtm.missing", "com.apple.finder"])).as_deref(),
            Some("open -b com.apple.finder")
        );
        assert_eq!(installed_command(&app(&["dev.wtm.missing"])), None);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn programs_on_path_are_found_by_name() {
        let app = |programs| known("Git", &[], programs, "", "");
        assert_eq!(
            installed_command(&app(&["definitely-not-a-real-wtm-editor", "git"])).as_deref(),
            Some("git")
        );
        assert_eq!(
            installed_command(&app(&["definitely-not-a-real-wtm-editor"])),
            None
        );
    }
}
