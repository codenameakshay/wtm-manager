//! `wtm init` — print shell integration: the `wtm` wrapper function (which
//! implements cd-on-exit for `switch`, `add --cd`, and the TUI via a temp
//! cd file) plus completion loading for the chosen shell.

use crate::cli::{GlobalArgs, InitArgs, ShellKind};
use crate::error::{Error, Result};

/// The wrapper function. Valid in both zsh and bash.
///
/// Commands that never request a directory change bypass temp-file creation
/// completely (zero `mktemp`/`rm` forks). Commands that can write
/// `$WTM_CD_FILE` (`switch`, `add`, `tui`, bare `wtm`, or anything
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
    list|ls|path|remove|rm|prune|clean|fetch|host|config|open|app|gui|init|completions|upgrade|update|share|help|-h|--help|-V|--version)
      command wtm "$@"
      return $?
      ;;
  esac
  local cdfile
  cdfile="$(mktemp -t wtm-cd.XXXXXX)" || return
  WTM_CD_FILE="$cdfile" command wtm "$@"
  local _wtm_rc=$?
  if [ "$_wtm_rc" -eq 0 ] && [ -s "$cdfile" ]; then
    local target
    target="$(<"$cdfile")"
    target="${target%.}"
    builtin cd -- "$target" || _wtm_rc=$?
  fi
  rm -f "$cdfile"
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
  if ($wtmCmd -cin 'list', 'ls', 'path', 'remove', 'rm', 'prune', 'clean', 'fetch', 'host', 'config', 'open', 'app', 'gui', 'init', 'completions', 'upgrade', 'update', 'share', 'help', '-h', '--help', '-V', '--version') {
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

/// Print the shell wrapper and completion setup for `args.shell`.
pub fn run(args: &InitArgs, _global: &GlobalArgs) -> Result<()> {
    match args.shell {
        ShellKind::Zsh => {
            println!("# wtm shell integration (zsh).");
            println!("# Add to ~/.zshrc:  eval \"$(command wtm init zsh)\"");
            println!("{WRAPPER}");
            println!();
            println!("{ZSH_COMPLETIONS}");
        }
        ShellKind::Bash => {
            println!("# wtm shell integration (bash).");
            println!("# Add to ~/.bashrc:  eval \"$(command wtm init bash)\"");
            println!("{WRAPPER}");
            println!();
            println!("{BASH_COMPLETIONS}");
        }
        #[cfg(windows)]
        ShellKind::PowerShell => {
            println!("# wtm shell integration (PowerShell).");
            println!("# Add to $PROFILE:  wtm init powershell | Out-String | Invoke-Expression");
            println!("{POWERSHELL_WRAPPER}");
        }
        ShellKind::Fish => {
            return Err(Error::Other(
                "wtm init has no Fish wrapper yet; save `wtm completions fish` \
                 to ~/.config/fish/completions/wtm.fish"
                    .into(),
            ));
        }
    }
    Ok(())
}
