//! `wtm open` — open a worktree in the editor, or run a command inside it.

use std::path::Path;
use std::process::Stdio;

use crate::cli::{GlobalArgs, OpenArgs};
use crate::config::Config;
use crate::error::{Error, Result};

/// Open a worktree (picked interactively when no name is given).
pub fn run(args: &OpenArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare(global)?;
    let target = super::resolve_target(&ctx, args.name.as_deref(), "open")?;

    match &args.with {
        Some(cmd) => run_command_in(cmd, &target.path),
        None => {
            spawn_editor(&config, &target.path)?;
            if !global.quiet {
                eprintln!("opened {} in your editor", target.path.display());
            }
            Ok(())
        }
    }
}

/// Run `cmd` via `sh -c` with the worktree as cwd, streaming output, and
/// propagate a non-zero exit as an error.
fn run_command_in(cmd: &str, worktree: &Path) -> Result<()> {
    let status = crate::platform::shell()
        .arg("-c")
        .arg(cmd)
        .current_dir(worktree)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Other(format!(
            "command `{cmd}` failed with {status}"
        )))
    }
}

/// Launch the editor on `path` without waiting for it to exit.
///
/// Editor resolution order: config `editor` > `$VISUAL` > `$EDITOR`. The
/// editor value may contain arguments, so it runs through `sh -c` with the
/// path passed safely as `$0`.
pub fn spawn_editor(config: &Config, path: &Path) -> Result<()> {
    let editor = config
        .editor
        .clone()
        .or_else(|| env_nonempty("VISUAL"))
        .or_else(|| env_nonempty("EDITOR"))
        .ok_or_else(|| {
            Error::Config(
                "no editor configured (set `editor` in your wtm config, or export $VISUAL/$EDITOR)"
                    .to_string(),
            )
        })?;
    #[cfg(windows)]
    let editor = shell_editor_command(&editor);

    let program = first_shell_word(&editor).ok_or_else(|| {
        Error::Config("editor command is empty or has invalid quoting".to_string())
    })?;
    // Literal commands can be checked without running them. Rich shell forms
    // (environment assignments, `$HOME`, `~`, command substitution) are left
    // to the same shell that launches them so valid expansion is not rejected.
    if is_literal_program(&program) && !preflight_program_available(&program)? {
        return Err(Error::Config(format!(
            "editor command is not available: {editor}"
        )));
    }

    // `sh -c '<editor> "$0"' <path>` keeps paths with spaces intact without
    // hand-rolled quoting.
    crate::platform::shell()
        .arg("-c")
        .arg(format!("{editor} \"$0\""))
        .arg(path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    Ok(())
}

/// Windows editor settings are often native paths, unquoted and with
/// backslashes (`C:\Program Files\App\app.exe`), which `sh` would misread.
/// Quote a value that is a file as a whole, and otherwise turn the separators
/// of a drive path into `/`. Anything else already is shell syntax.
#[cfg(windows)]
fn shell_editor_command(editor: &str) -> String {
    let trimmed = editor.trim();
    let slashed = trimmed.replace('\\', "/");
    if Path::new(trimmed).is_file() {
        return format!("'{}'", slashed.replace('\'', r"'\''"));
    }
    let bytes = trimmed.trim_start_matches(['"', '\'']).as_bytes();
    let drive_path = matches!(bytes, [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic());
    if drive_path {
        slashed
    } else {
        editor.to_string()
    }
}

/// The shell gets the last word: `sh` also finds the tools bundled with git
/// (such as `vim`) that are not on the Windows `PATH`.
#[cfg(windows)]
fn preflight_program_available(program: &str) -> Result<bool> {
    if program.contains(['/', '\\']) {
        let path = Path::new(program);
        if crate::platform::with_executable_extension(path).is_some() {
            return Ok(true);
        }
    } else if crate::platform::find_program(program).is_some() {
        return Ok(true);
    }
    preflight_via_shell(program)
}

#[cfg(unix)]
fn preflight_program_available(program: &str) -> Result<bool> {
    if has_shell_metachar(program) || is_posix_builtin(program) {
        return preflight_via_shell(program);
    }

    if program.contains('/') {
        return Ok(is_executable_file(Path::new(program)));
    }

    let Some(path_var) = std::env::var_os("PATH") else {
        return preflight_via_shell(program);
    };

    for dir in std::env::split_paths(&path_var) {
        let candidate = if dir.as_os_str().is_empty() {
            Path::new(program).to_path_buf()
        } else {
            dir.join(program)
        };
        if is_executable_file(&candidate) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn preflight_via_shell(program: &str) -> Result<bool> {
    let status = crate::platform::shell()
        .arg("-c")
        .arg("command -v -- \"$1\" >/dev/null 2>&1")
        .arg("wtm-editor-check")
        .arg(program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(status.success())
}

#[cfg(unix)]
fn has_shell_metachar(program: &str) -> bool {
    program.bytes().any(|b| {
        matches!(
            b,
            b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>' | b'*' | b'?' | b'[' | b']' | b'\n'
        )
    })
}

#[cfg(unix)]
fn is_posix_builtin(program: &str) -> bool {
    matches!(
        program,
        ":" | "."
            | "alias"
            | "bg"
            | "break"
            | "cd"
            | "command"
            | "continue"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "false"
            | "fc"
            | "fg"
            | "getopts"
            | "hash"
            | "jobs"
            | "kill"
            | "newgrp"
            | "pwd"
            | "read"
            | "readonly"
            | "return"
            | "set"
            | "shift"
            | "times"
            | "trap"
            | "true"
            | "type"
            | "ulimit"
            | "umask"
            | "unalias"
            | "unset"
            | "wait"
    )
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cpath` is a valid NUL-terminated path string.
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

fn is_literal_program(program: &str) -> bool {
    let assignment = program.split_once('=').is_some_and(|(name, _)| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
            && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
    });
    !assignment && !program.starts_with('~') && !program.contains('$') && !program.contains('`')
}

/// Extract the executable token without executing shell expansions. This
/// covers ordinary commands and quoted executable paths while keeping the
/// availability check side-effect free.
fn first_shell_word(command: &str) -> Option<String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    let mut quote = Quote::None;
    let mut escaped = false;
    let mut started = false;
    let mut word = String::new();
    for ch in command.chars() {
        if escaped {
            word.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match quote {
            Quote::None => match ch {
                '\\' => {
                    escaped = true;
                    started = true;
                }
                '\'' => {
                    quote = Quote::Single;
                    started = true;
                }
                '"' => {
                    quote = Quote::Double;
                    started = true;
                }
                ch if ch.is_whitespace() => {
                    if started {
                        break;
                    }
                }
                _ => {
                    word.push(ch);
                    started = true;
                }
            },
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                } else {
                    word.push(ch);
                }
            }
            Quote::Double => match ch {
                '"' => quote = Quote::None,
                '\\' => escaped = true,
                _ => word.push(ch),
            },
        }
    }
    if escaped || quote != Quote::None || word.is_empty() {
        None
    } else {
        Some(word)
    }
}

/// A non-empty environment variable, if set.
fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::{first_shell_word, is_literal_program, preflight_program_available};

    #[test]
    fn editor_program_supports_arguments_and_quoted_paths() {
        assert_eq!(first_shell_word("code --wait").as_deref(), Some("code"));
        assert_eq!(
            first_shell_word("'/Applications/Visual Studio Code.app/bin/code' --wait").as_deref(),
            Some("/Applications/Visual Studio Code.app/bin/code")
        );
        assert_eq!(first_shell_word("  "), None);
        assert_eq!(first_shell_word("'unterminated"), None);
        assert!(is_literal_program("code"));
        assert!(is_literal_program(
            "/Applications/Visual Studio Code.app/bin/code"
        ));
        assert!(!is_literal_program("~/bin/editor"));
        assert!(!is_literal_program("$HOME/bin/editor"));
        assert!(!is_literal_program("TERM=xterm-256color"));
    }

    #[test]
    fn preflight_checks_executable_bit_path_and_builtins() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let dir_with_spaces = tmp.path().join("my tools");
        std::fs::create_dir(&dir_with_spaces).unwrap();

        let exec_file = dir_with_spaces.join("my editor");
        std::fs::write(&exec_file, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&exec_file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let non_exec = dir_with_spaces.join("not-exec");
        std::fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(preflight_program_available(exec_file.to_str().unwrap()).unwrap());
        assert!(!preflight_program_available(non_exec.to_str().unwrap()).unwrap());
        assert!(!preflight_program_available(dir_with_spaces.to_str().unwrap()).unwrap());
        assert!(!preflight_program_available("definitely-not-a-real-wtm-editor").unwrap());
        assert!(preflight_program_available("sh").unwrap());
        assert!(preflight_program_available(":").unwrap());
    }
}
