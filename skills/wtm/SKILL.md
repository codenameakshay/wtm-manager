---
name: wtm
description: Manages Git worktrees with the wtm CLI — installing wtm, creating/listing/switching/removing/pruning worktrees, running the wtm TUI, and setting up shell integration for cd-on-switch; fires on requests like "install wtm", "use worktrees", "create a worktree for branch X", "clean up merged worktrees", "switch worktree", "list my worktrees", or "set up wtm shell integration".
---

# wtm — fast Git worktree manager

`wtm` discovers worktrees straight from git's own registry (works no matter
where they live on disk), computes status in parallel, and exposes a small,
scriptable command set plus an optional full-screen TUI and a native desktop
app — neither of which an agent should ever launch (see the warning in
[Core usage for agents](#2-core-usage-for-agents) below).

## 1. Install

First check `git` is available (`git --version`); if not, tell the user to
install Git before continuing — wtm requires it. On Windows that means Git
for Windows, which also provides the `sh` that wtm runs editor and setup
commands through.

Then check whether `wtm` is already installed: `wtm --version`. If present,
skip to shell integration below.

Otherwise pick the best available method, in order:

1. **cargo**, if a Rust toolchain is on `PATH` (`cargo --version`):
   ```sh
   cargo install --git https://github.com/codenameakshay/wtm-manager --locked
   ```
2. **Prebuilt binary** via the cargo-dist shell installer, otherwise:
   ```sh
   curl --proto '=https' --tlsv1.2 -LsSf https://github.com/codenameakshay/wtm-manager/releases/latest/download/wtm-installer.sh | sh
   ```
   On Windows, use PowerShell instead:
   ```powershell
   powershell -ExecutionPolicy Bypass -c "irm https://github.com/codenameakshay/wtm-manager/releases/latest/download/wtm-installer.ps1 | iex"
   ```

Homebrew formula name will be `wtm-manager` (the crates.io name `wtm` is a
different project). Until a tap is published, install from git or the
shell installer as above.

`skills/wtm/scripts/install.sh` automates the available installation paths
(detection, install, and shell integration) — prefer running it over doing
these steps by hand. On Windows, run `skills/wtm/scripts/install.ps1` with the
PowerShell you use (`pwsh` or `powershell`) and `-ExecutionPolicy Bypass -File`
instead. After installing, verify with `wtm --version`.

### Shell integration

`wtm switch`/`wtm add --cd`/the TUI's Enter action can only change the
calling shell's directory through a small shell wrapper function. A plain
subprocess can never `cd` its parent shell. **With user confirmation**,
detect the user's shell (`$SHELL`) and run `wtm init --install <shell>` for
`zsh`, `bash`, or `fish`. It writes to the shell's startup file
(`$ZDOTDIR/.zshrc` or `~/.zshrc` for zsh; `~/.bashrc` for bash, or the login
profile on macOS unless it already loads `.bashrc`;
`$XDG_CONFIG_HOME/fish/config.fish` or `~/.config/fish/config.fish` for fish),
adds nothing when a `wtm init` line is already present, never edits existing
lines, and prints the file and exact lines added.

Manual lines (also used for Nushell and PowerShell, where `--install` prints
these steps instead):

- zsh (`$ZDOTDIR/.zshrc` or `~/.zshrc`): `eval "$(command wtm init zsh)"`
- bash (`~/.bashrc`, including Git Bash on Windows; login profile on macOS): `eval "$(command wtm init bash)"`
- fish (`$XDG_CONFIG_HOME/fish/config.fish` or `~/.config/fish/config.fish`): `command wtm init fish | source` (folder switching and completions)
- Nushell (alias `nu`, folder switching only; run again after each `wtm` update):
  ```nu
  mkdir ($nu.user-autoload-dirs | first)
  wtm init nushell | save -f ($nu.user-autoload-dirs | first | path join wtm.nu)
  ```
- PowerShell on Windows (`$PROFILE`, the CurrentUserCurrentHost profile): `wtm init powershell | Out-String | Invoke-Expression`

Tell the user the file and exact lines added, and that they need to open a
new terminal for the change to take effect.

## 2. Core usage for agents

| Task | Command |
|---|---|
| Create a throwaway worktree | `wtm add --unique --json` (optional stem: `wtm add --unique agent --json`) |
| Create a worktree for a named branch | `wtm add <branch> --json` (`--from <base>` to branch off something other than the default base) |
| List worktrees, machine-readable | `wtm list --json` |
| List worktrees, fast (no status) | `wtm list --json --fast` |
| Get a worktree's path | `wtm path <name>` |
| Remove a worktree | `wtm remove <name> --json` (add `--force` if dirty) |
| Preview leftover worktrees | `wtm prune --merged --gone --detached --json --dry-run` |
| Clean up leftover worktrees | `wtm prune --merged --gone --detached --json` |
| Create a Flutter/Dart worktree that needs no `pub get` | `wtm add --unique --hydrate --json` |
| Do the same for an existing worktree | `wtm hydrate <path> --json` |
| Preview freeing disk space (build caches) | `wtm sweep --dry-run --json` |
| Free disk space | `wtm sweep --json` (`--all --derived-data` for every repository and Xcode's data) |
| Fetch remotes so ahead/behind and gone are current | `wtm fetch` |
| Open a worktree in the editor | `wtm open <name>` |
| List a saved host's repos and worktrees, machine-readable | `wtm host scan <name> --json` |
| Preview stale worktrees on a host | `wtm host prune <name> --merged --gone --json --dry-run` |
| Remove a worktree on a host | `wtm host rm <name> <path> --json` |

**IMPORTANT for agents:**

- Always use non-interactive subcommands with explicit arguments and
  `--json`/`--no-status`/`--force` as needed — never rely on the
  interactive picker (it requires a TTY and will hang or fail otherwise).
- **Never invoke bare `wtm`, `wtm tui` (alias `wtm ui`), or `wtm app`
  (alias `wtm gui`) expecting a UI.** On a terminal, bare `wtm` now opens
  the native desktop app — falling back to the TUI only when the app isn't
  installed — which is even more disruptive to an automated caller than the
  TUI alone used to be. `wtm tui`/`wtm ui` force the terminal UI and
  `wtm app`/`wtm gui` force the desktop app; neither is safe to run
  automatically. In a non-TTY context (agent shells, pipes, CI), bare `wtm`
  still detects that and prints help with exit 0 instead of opening
  anything — but don't rely on that as a safety net; always use an explicit
  subcommand (`wtm list --json`, `wtm add --unique --json`, `wtm path`,
  `wtm remove --json`) instead of any of these three.
- Prefer `wtm add --unique --json` for agent sessions so you do not collide
  with `BranchInUse`. Do not invent a suffix yourself on a named `wtm add`.
- `wtm switch <name>` only changes the calling shell's directory when the
  user's shell wrapper (see above) is installed and active — which is never
  the case inside an agent's own subprocess. From an agent, resolve the
  path with `wtm path <name>` and `cd` yourself instead of running
  `wtm switch`. In PowerShell: `Set-Location (wtm path <name>)`.
- On Windows, paths in JSON are native (`C:\...`). Pass them as given;
  don't convert the separators.

## 3. Full reference

For the complete command/flag/alias list, JSON output shape, configuration
file format, the TUI and its keybindings, and common end-to-end workflows,
read `reference.md` in this skill's directory.
