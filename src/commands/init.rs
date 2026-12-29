//! `wtm init` — print shell integration: the `wtm` wrapper function (which
//! implements cd-on-exit for `switch`, `add --cd`, and the TUI via a temp
//! cd file) plus completion loading for the chosen shell.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::ValueEnum;

use crate::cli::{GlobalArgs, InitArgs, InitShell};
use crate::error::{Error, Result};
use crate::output::abbreviate_path;

/// Shown when a command wanted to change folders and no wrapper was there.
pub(crate) const NO_WRAPPER_HINT: &str =
    "hint: to let wtm change folders in your shell, run `wtm init --install`";

/// The wrapper function. Valid in both zsh and bash.
///
/// Commands that never request a directory change bypass temp-file creation
/// completely (zero `mktemp`/`rm` forks). Commands that can write
/// `$WTM_CD_FILE` (`switch`, `add`, `remove`, `tui`, bare `wtm`, or anything
/// unrecognized) create a temp file, export its path as `$WTM_CD_FILE`, and
/// `cd` into whatever path the binary wrote there via the shell's built-in
/// `$(<file)` read (zero `cat` fork).
const WRAPPER: &str = r#"wtm() {
  local _wtm_arg _wtm_skip=0 _wtm_cmd=""
  for _wtm_arg do
    if [ "$_wtm_skip" -eq 1 ]; then
      _wtm_skip=0
      continue
    fi
    case "$_wtm_arg" in
      -C|--repo|--color) _wtm_skip=1 ;;
      -C*|--repo=*|--color=*|-v|--verbose|-q|--quiet) ;;
      -h|--help|-V|--version) _wtm_cmd="$_wtm_arg"; break ;;
      -*) _wtm_cmd=""; break ;;
      *) _wtm_cmd="$_wtm_arg"; break ;;
    esac
  done
  case "$_wtm_cmd" in
    list|ls|path|prune|clean|fetch|host|config|open|app|gui|init|completions|upgrade|update|share|help|-h|--help|-V|--version)
      command wtm "$@"
      return $?
      ;;
  esac
  local _wtm_cd_file
  _wtm_cd_file="$(mktemp -t wtm-cd.XXXXXX)" || return
  WTM_CD_FILE="$_wtm_cd_file" command wtm "$@"
  local _wtm_rc=$?
  if [ "$_wtm_rc" -eq 0 ] && [ -s "$_wtm_cd_file" ]; then
    local _wtm_target
    _wtm_target="$(<"$_wtm_cd_file")"
    _wtm_target="${_wtm_target%.}"
    builtin cd -- "$_wtm_target" || _wtm_rc=$?
  fi
  command rm -f "$_wtm_cd_file"
  return "$_wtm_rc"
}"#;

/// Completion loading for zsh. `eval "$(wtm completions zsh)"` alone does not
/// work: the script is a `#compdef` file that must be discovered via `$fpath`
/// (or registered with `compdef` after compinit). So: write it to a cache
/// file (only when missing, empty, or older than the `wtm` binary), put that
/// directory on `$fpath`, and if compinit already ran, register the function
/// explicitly.
const ZSH_COMPLETIONS: &str = r#"# Completions: cache the script and register it with the completion system.
_wtm_comp_dir="${XDG_CACHE_HOME:-$HOME/.cache}/wtm"
if [[ -d "$_wtm_comp_dir" ]] || command mkdir -p "$_wtm_comp_dir" 2>/dev/null; then
  _wtm_comp_file="$_wtm_comp_dir/_wtm"
  _wtm_bin="${commands[wtm]:-}"
  if [[ ! -s "$_wtm_comp_file" || ( -n "$_wtm_bin" && "$_wtm_bin" -nt "$_wtm_comp_file" ) ]]; then
    command wtm completions zsh >| "$_wtm_comp_file" 2>/dev/null
  fi
  fpath=("$_wtm_comp_dir" $fpath)
  if (( ${+functions[compdef]} )); then
    # compinit already ran; (re)load the cached completion now.
    unfunction _wtm 2>/dev/null
    autoload -Uz _wtm
    compdef _wtm wtm
  fi
  # Otherwise compinit will pick _wtm up from fpath when it runs.
fi
unset _wtm_comp_dir _wtm_comp_file _wtm_bin"#;

/// Completion loading for bash: the generated script is directly evalable.
const BASH_COMPLETIONS: &str = r#"# Completions.
eval "$(command wtm completions bash)""#;

/// The PowerShell version of [`WRAPPER`]. Works in Windows PowerShell 5.1 and
/// PowerShell 7.
#[cfg(windows)]
const POWERSHELL_WRAPPER: &str = r#"function wtm {
  $wtmExe = (Get-Command wtm -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
  $wtmCmd = ''
  $wtmSkip = $false
  foreach ($wtmArg in $args) {
    if ($wtmSkip) { $wtmSkip = $false; continue }
    $wtmArg = [string]$wtmArg
    if ($wtmArg -cin '-C', '--repo', '--color') { $wtmSkip = $true; continue }
    if ($wtmArg -cin '-v', '--verbose', '-q', '--quiet' -or $wtmArg -cmatch '^(-C.|--repo=|--color=)') { continue }
    if ($wtmArg -cin '-h', '--help', '-V', '--version' -or -not $wtmArg.StartsWith('-')) { $wtmCmd = $wtmArg }
    break
  }
  if ($wtmCmd -cin 'list', 'ls', 'path', 'prune', 'clean', 'fetch', 'host', 'config', 'open', 'app', 'gui', 'init', 'completions', 'upgrade', 'update', 'share', 'help', '-h', '--help', '-V', '--version') {
    & $wtmExe @args
    return
  }
  $wtmCdFile = Join-Path ([IO.Path]::GetTempPath()) ('wtm-cd.' + [guid]::NewGuid().ToString('N'))
  [IO.File]::WriteAllText($wtmCdFile, '')
  $wtmSaved = $env:WTM_CD_FILE
  try {
    $env:WTM_CD_FILE = $wtmCdFile
    & $wtmExe @args
    if ($LASTEXITCODE -eq 0) {
      $wtmTarget = [IO.File]::ReadAllText($wtmCdFile)
      if ($wtmTarget.EndsWith('.')) {
        Set-Location -LiteralPath $wtmTarget.Substring(0, $wtmTarget.Length - 1)
      }
    }
  } finally {
    $env:WTM_CD_FILE = $wtmSaved
    Remove-Item -LiteralPath $wtmCdFile -Force -ErrorAction SilentlyContinue
  }
}

# Completions.
& (Get-Command wtm -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source completions powershell | Out-String | Invoke-Expression"#;

/// The fish version of [`WRAPPER`]. `status` is special in fish and read-only
/// in zsh, so no wrapper may use it as a variable name.
const FISH_WRAPPER: &str = r#"function wtm --description 'Git worktree manager'
  set -l _wtm_cmd ''
  set -l _wtm_skip 0
  for _wtm_arg in $argv
    if test $_wtm_skip -eq 1
      set _wtm_skip 0
      continue
    end
    switch $_wtm_arg
      case -C --repo --color
        set _wtm_skip 1
      case '-C*' '--repo=*' '--color=*' -v --verbose -q --quiet
      case -h --help -V --version
        set _wtm_cmd $_wtm_arg
        break
      case '-*'
        break
      case '*'
        set _wtm_cmd $_wtm_arg
        break
    end
  end
  if contains -- "$_wtm_cmd" list ls path prune clean fetch host config open app gui init completions upgrade update share help -h --help -V --version
    command wtm $argv
    return $status
  end
  set -l _wtm_cd_file (mktemp -t wtm-cd.XXXXXX)
  or return
  WTM_CD_FILE=$_wtm_cd_file command wtm $argv
  set -l _wtm_rc $status
  if test $_wtm_rc -eq 0; and test -s "$_wtm_cd_file"
    set -l _wtm_target (string collect <$_wtm_cd_file)
    set -l _wtm_len (math (string length -- $_wtm_target) - 1)
    if test $_wtm_len -gt 0
      read -l -n $_wtm_len -z _wtm_target <$_wtm_cd_file
      cd -- $_wtm_target
      or set _wtm_rc $status
    end
  end
  command rm -f $_wtm_cd_file
  return $_wtm_rc
end"#;

/// Completion loading for fish: the generated script is directly sourceable.
const FISH_COMPLETIONS: &str = r#"# Completions.
command wtm completions fish | source"#;

/// The Nushell version of [`WRAPPER`]. It names the commands that may change
/// folders, and starts another `nu` to pass on a failed command's exit code.
const NUSHELL_WRAPPER: &str = r#"def --env --wrapped wtm [..._wtm_args] {
  mut _wtm_cmd = ''
  mut _wtm_skip = false
  mut _wtm_has_cd = false
  mut _wtm_has_json = false
  mut _wtm_bypass = false
  for _wtm_arg in ($_wtm_args | each { into string }) {
    if $_wtm_arg == '--' { break }
    if $_wtm_cmd == '' {
      if $_wtm_skip { $_wtm_skip = false; continue }
      if $_wtm_arg in ['-C' '--repo' '--color'] { $_wtm_skip = true; continue }
      if $_wtm_arg in ['-v' '--verbose' '-q' '--quiet'] or $_wtm_arg =~ '^(-C.|--repo=|--color=)' { continue }
      $_wtm_cmd = $_wtm_arg
    } else {
      if $_wtm_arg == '--cd' { $_wtm_has_cd = true }
      if $_wtm_arg == '--json' { $_wtm_has_json = true }
      if $_wtm_arg in ['--print-path' '-h' '--help' '-V' '--version'] { $_wtm_bypass = true }
    }
  }
  let _wtm_may_cd = (
    (not $_wtm_bypass) and (
      ($_wtm_cmd in ['' 'switch' 'cd' 'sw' 'tui' 'ui'])
      or (($_wtm_cmd in ['add' 'new' 'create']) and $_wtm_has_cd)
      or (($_wtm_cmd in ['remove' 'rm']) and not $_wtm_has_json)
    )
  )
  if not $_wtm_may_cd {
    ^wtm ...$_wtm_args
  } else {
    let _wtm_cd_file = (mktemp -t wtm-cd.XXXXXX)
    mut _wtm_done = false
    try {
      with-env { WTM_CD_FILE: $_wtm_cd_file } { ^wtm ...$_wtm_args }
      $_wtm_done = true
    } catch { }
    # `wtm rm` can remove the folder this shell is in, and then Nushell
    # refuses to do anything until the next `cd`.
    try { $env.PWD | path exists } catch { cd ($_wtm_cd_file | path dirname) }
    let _wtm_target = (open --raw $_wtm_cd_file | into string)
    rm -f $_wtm_cd_file
    if not $_wtm_done {
      ^$nu.current-exe -n -c $'exit ($env.LAST_EXIT_CODE? | default 1)'
    } else if $_wtm_target != '' {
      cd ($_wtm_target | str replace -r '\.\z' '')
    }
  }
}"#;

/// The comment `wtm init --install` writes above the setup line.
const INSTALL_COMMENT: &str = "# wtm: lets `wtm switch` change folders, and adds completions";

/// How to load the Nushell setup, which `source` cannot read from a pipe.
const NUSHELL_STEPS: &str = "mkdir ($nu.user-autoload-dirs | first)
  wtm init nushell | save -f ($nu.user-autoload-dirs | first | path join wtm.nu)";

/// Print the shell setup, or add it to the startup file with `--install`.
pub fn run(args: &InitArgs, _global: &GlobalArgs) -> Result<()> {
    if args.install {
        return install(args.shell.map_or_else(login_shell, Ok)?);
    }
    match args.shell {
        Some(InitShell::Zsh) => {
            println!("# wtm shell integration (zsh).");
            println!("# Add to ~/.zshrc:  {}", setup_line(InitShell::Zsh));
            println!("{WRAPPER}");
            println!();
            println!("{ZSH_COMPLETIONS}");
        }
        Some(InitShell::Bash) => {
            println!("# wtm shell integration (bash).");
            println!("# Add to ~/.bashrc:  {}", setup_line(InitShell::Bash));
            println!("{WRAPPER}");
            println!();
            println!("{BASH_COMPLETIONS}");
        }
        Some(InitShell::Fish) => {
            println!("# wtm shell integration (fish).");
            println!(
                "# Add to ~/.config/fish/config.fish:  {}",
                setup_line(InitShell::Fish)
            );
            println!("{FISH_WRAPPER}");
            println!();
            println!("{FISH_COMPLETIONS}");
        }
        Some(InitShell::Nushell) => {
            println!("# wtm shell integration (Nushell). Run these again after each wtm update:");
            for step in NUSHELL_STEPS.lines() {
                println!("#   {}", step.trim_start());
            }
            println!("{NUSHELL_WRAPPER}");
        }
        #[cfg(windows)]
        Some(InitShell::PowerShell) => {
            println!("# wtm shell integration (PowerShell).");
            println!("# Add to $PROFILE:  {}", setup_line(InitShell::PowerShell));
            println!("{POWERSHELL_WRAPPER}");
        }
        None => unreachable!("clap requires SHELL without --install"),
    }
    Ok(())
}

/// The line (or, for Nushell, the steps) that sets up `shell`.
fn setup_line(shell: InitShell) -> &'static str {
    match shell {
        InitShell::Zsh => r#"eval "$(command wtm init zsh)""#,
        InitShell::Bash => r#"eval "$(command wtm init bash)""#,
        InitShell::Fish => "command wtm init fish | source",
        InitShell::Nushell => NUSHELL_STEPS,
        #[cfg(windows)]
        InitShell::PowerShell => "wtm init powershell | Out-String | Invoke-Expression",
    }
}

/// The user's login shell, from `$SHELL`. PowerShell does not set it.
fn login_shell() -> Result<InitShell> {
    let shell = std::env::var_os("SHELL").filter(|shell| !shell.is_empty());
    #[cfg(windows)]
    if shell.is_none() {
        return Ok(InitShell::PowerShell);
    }
    shell
        .as_deref()
        .and_then(|shell| Path::new(shell).file_stem()?.to_str())
        .and_then(|name| InitShell::from_str(name, true).ok())
        .ok_or_else(|| {
            Error::Other(
                "could not tell which shell you use; name it, for example \
                 `wtm init --install zsh` (or bash, fish)"
                    .into(),
            )
        })
}

/// Add the setup line to the shell's startup file, once, and say what changed.
fn install(shell: InitShell) -> Result<()> {
    let line = setup_line(shell);
    match shell {
        InitShell::Nushell => {
            return Err(Error::Other(format!(
                "--install does not support Nushell; run these in Nushell, then open a new \
                 terminal:\n  {line}"
            )));
        }
        #[cfg(windows)]
        InitShell::PowerShell => {
            return Err(Error::Other(format!(
                "--install does not support PowerShell; add this line to your $PROFILE file, then \
                 open a new terminal:\n  {line}"
            )));
        }
        InitShell::Zsh | InitShell::Bash | InitShell::Fish => {}
    }
    let home = crate::platform::home_env()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| Error::Other("could not find your home folder: $HOME is not set".into()))?;
    let file = match shell {
        InitShell::Zsh => env_dir("ZDOTDIR")
            .unwrap_or_else(|| home.clone())
            .join(".zshrc"),
        InitShell::Bash => bash_startup_file(&home),
        InitShell::Fish => env_dir("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"))
            .join("fish")
            .join("config.fish"),
        InitShell::Nushell => unreachable!("handled above"),
        #[cfg(windows)]
        InitShell::PowerShell => unreachable!("handled above"),
    };
    let shown = abbreviate_path(&file, Some(&home));
    let failed = |e: std::io::Error| {
        Error::Other(format!(
            "could not change {shown}: {e}; add this line to it yourself:\n  {line}"
        ))
    };

    let current = read_or_empty(&file).map_err(failed)?;
    if let Some(number) = active_line_with(&current, "wtm init") {
        println!("Nothing to change: {shown} already sets up wtm on line {number}.");
        println!("If `wtm switch` does not change folders yet, open a new terminal.");
        return Ok(());
    }

    let gap = match current.last() {
        None => "",
        Some(b'\n') => "\n",
        Some(_) => "\n\n",
    };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    // Appending keeps the file's contents, permissions and symlink.
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&file)
        .and_then(|mut f| f.write_all(format!("{gap}{INSTALL_COMMENT}\n{line}\n").as_bytes()))
        .map_err(failed)?;

    println!("Added these lines to the end of {shown}:");
    println!();
    println!("  {INSTALL_COMMENT}");
    println!("  {line}");
    println!();
    println!("Open a new terminal, then `wtm switch <name>` changes folders for you.");
    if crate::platform::find_program("wtm").is_none() {
        println!("Your shell can't find `wtm` yet: add its folder to your PATH as well.");
    }
    Ok(())
}

/// The file bash reads in a new terminal. macOS terminals start login shells,
/// which skip `~/.bashrc` unless the login file loads it.
fn bash_startup_file(home: &Path) -> PathBuf {
    let bashrc = home.join(".bashrc");
    if !cfg!(target_os = "macos") {
        return bashrc;
    }
    let login = [".bash_profile", ".bash_login", ".profile"]
        .map(|name| home.join(name))
        .into_iter()
        .find(|file| file.exists())
        .unwrap_or_else(|| home.join(".bash_profile"));
    let loads_bashrc =
        read_or_empty(&login).is_ok_and(|text| active_line_with(&text, ".bashrc").is_some());
    if loads_bashrc {
        bashrc
    } else {
        login
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

fn read_or_empty(file: &Path) -> std::io::Result<Vec<u8>> {
    match std::fs::read(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        other => other,
    }
}

/// The number of the first line that contains `needle` outside a comment. A
/// quoted ` #` also counts as a comment, which at worst repeats the setup.
fn active_line_with(text: &[u8], needle: &str) -> Option<usize> {
    String::from_utf8_lossy(text)
        .lines()
        .position(|line| {
            let comment = line.match_indices('#').find(|(at, _)| {
                line[..*at]
                    .chars()
                    .next_back()
                    .is_none_or(char::is_whitespace)
            });
            line[..comment.map_or(line.len(), |(at, _)| at)].contains(needle)
        })
        .map(|index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrappers_follow_rm_and_bypass_non_cd_commands() {
        // zsh/bash and fish bypass lists must include upgrade, update, share
        // and must NOT include remove or rm (so `wtm rm` from inside a
        // worktree gets WTM_CD_FILE and moves the shell).
        for (name, body, bypass_prefix) in [
            ("posix", WRAPPER, "list|ls|path|"),
            ("fish", FISH_WRAPPER, "list ls path "),
        ] {
            let line = body
                .lines()
                .find(|l| l.contains(bypass_prefix))
                .unwrap_or_else(|| panic!("{name} bypass line missing"));
            for cmd in ["upgrade", "update", "share"] {
                assert!(line.contains(cmd), "{name} must bypass {cmd}: {line}");
            }
            for cmd in ["remove", "rm"] {
                let tokens: Vec<&str> = line
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                    .collect();
                assert!(
                    !tokens.contains(&cmd),
                    "{name} must not bypass {cmd}: {line}"
                );
            }
        }

        // Nushell must allow cd for remove/rm without --json, while passing
        // stdout through for `rm --json` pipelines.
        assert!(NUSHELL_WRAPPER.contains("if $_wtm_arg == '--json' { $_wtm_has_json = true }"));
        assert!(NUSHELL_WRAPPER.contains("($_wtm_cmd in ['remove' 'rm']) and not $_wtm_has_json"));
    }
}
