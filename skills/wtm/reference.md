# wtm reference

Exhaustive command, configuration, and workflow reference for `wtm`. See
`SKILL.md` for the short version.

## Global flags

Apply to every subcommand:

| Flag | Description |
|---|---|
| `-C, --repo <PATH>` | Operate on the repository at `PATH` instead of the current directory. |
| `--color <auto\|always\|never>` | Control colored output. `auto` (default) colors when stdout is a TTY and `NO_COLOR` is unset. |
| `-v, --verbose` | Verbose output. |
| `-q, --quiet` | Quiet output (conflicts with `-v`). |

Exit status: `0` on success, non-zero on any error (bad args, git errors,
refused unsafe operations, etc.). Bare `wtm` with no subcommand: on a TTY,
opens the desktop app — falling back to the TUI only when the app isn't
installed — and in a non-TTY context (agent shells, pipes, CI) prints help
and exits `0` instead. Agents should never invoke bare `wtm`; always use an
explicit subcommand.

Paths in JSON output are absolute and in the platform's native form: `/...`
on macOS and Linux, `C:\...` on Windows. See [Windows](#windows).

## Commands

### `wtm add [branch]` (aliases: `new`, `create`)

Create a worktree for `<branch>`, creating the branch from a base ref if it
doesn't exist yet (checked out as-is, erroring if already checked out
elsewhere, if it does exist). When only a remote has `<branch>`, the new
branch starts from that remote branch and tracks it; when several remotes
have it, the command fails and asks for `--from`. `origin/<branch>` means
`<branch>` on `origin`. Any other new branch has no upstream: push it with
`git push -u origin <branch>`. `--unique` and `--detach` make `branch`
optional.

| Flag | Description |
|---|---|
| `--from <base>` | Base ref for a new branch. Always wins. Falls back to the remote branch named `<branch>`, then `default_base`, then `origin/HEAD` / `origin/main` / `origin/master`, then `HEAD`. |
| `--unique [stem]` | Create `stem/<8 hex>` (default stem: `wtm`) and retry on collision. |
| `--detach [name]` | Detached HEAD, no branch. `name` is only used in the path template. |
| `--path <path>` | Explicit destination path, overriding the path template. |
| `--cd` | cd into the new worktree after creation (requires the shell wrapper; writes to `$WTM_CD_FILE` when active). |
| `--open` | Open the new worktree in the configured editor after creation. |
| `--no-setup` | Skip `setup.commands`/`setup.copy`, and `auto_hydrate`, for this worktree. |
| `--hydrate` | Reuse the main worktree's Dart package config and compiled caches, as `wtm hydrate` does. Adds its report as `hydrate` to the JSON. A failure there never fails `add`. |
| `--json` | Print one object on stdout (`ok`, `action`, `name`, `branch`, `path`, `detached`, `base`, `upstream`, `last_fetch`; plus `failed_step` and `error` when setup failed). Silences git; setup output goes to stderr. |

Refuses if the destination path already exists. `base` is the ref the new
branch started from (`null` when an existing local branch was checked out),
`upstream` is the branch's upstream or `null`, and `last_fetch` is the unix
time of the last fetch or `null` when unknown. wtm never fetches here: run
`wtm fetch` first when `last_fetch` is old.

**Setup failed, worktree kept:** exit code 1, `error:` on stderr, and the
JSON object on stdout with `"ok": false`, the `path`, the `failed_step` (the
command, `copy <path>`, `--cd`, or `--open`) and the `error`. Do not run `wtm add` again: use
the worktree at `path`, fix the step there, or remove it. When stdout is
empty, no worktree was created.

Git-ignored `.env` files are copied only if a person agreed to it for this
repository (`wtm.copyEnv` in `.git/config`) or `setup.copy` lists them. Do
not set that key yourself; ask the person.

Example `--json` object:

```json
{
  "ok": true,
  "action": "add",
  "name": "wtm/a1b2c3d4",
  "branch": "wtm/a1b2c3d4",
  "path": "/abs/path",
  "detached": false,
  "base": "origin/main",
  "upstream": null,
  "last_fetch": 1757260800
}
```

### `wtm list` (alias: `ls`)

List every worktree in the repo's registry (main first, then linked ones),
including missing (moved/deleted) worktrees.

In a terminal, linked worktrees are sorted by most recent commit first, `*`
marks the worktree you are in, and `[main]` labels the main worktree. Every
worktree stays on one line: long paths are cut at the front with `…`, then
long names at the end (`wtm path <name>` prints the full path). The
`AHEAD/BEHIND` header becomes `↑/↓` when space is short. When output is piped,
paths are never cut, rows keep the registry order, and `*` marks main. Scripts
should use `--json`.

| Flag | Description |
|---|---|
| `--json` | Emit a JSON array instead of a table. |
| `--no-status`, `--fast` | Skip per-worktree status computation for near-instant enumeration. |

#### `--json` shape

An array of objects, one per worktree:

```json
{
  "name": "feature/login",
  "path": "/home/user/project-worktrees/feature-login",
  "branch": "feature/login",
  "head": "a1b2c3d",
  "is_main": false,
  "is_missing": false,
  "is_locked": false,
  "lock_reason": null,
  "head_time": 1757260800,
  "is_prunable": false,
  "status": {
    "dirty": false,
    "dirty_count": 0,
    "ahead": 2,
    "behind": 0,
    "upstream_gone": false,
    "merged": false,
    "new": false,
    "unique_commits": null
  }
}
```

- `branch` is `null` for a detached HEAD; `head` / `head_time` are `null`
  when the oid does not peel. `head_time` is unix seconds and is still
  present with `--fast`.
- `lock_reason` is `null` when unlocked, and a string (possibly empty) when
  `is_locked` is true.
- `status` is `null` entirely when `--no-status`/`--fast` was passed.
- `ahead`/`behind` are `null` when there is no upstream.
- `dirty_count` is `0` whenever `dirty` is `false`.
- `merged` means the branch's own work is in the base: by a merge, a
  fast-forward, or a squash or rebase merge (recognized by content).
- `new` means the branch has no commits of its own yet. It is never `merged`,
  and `prune` keeps it.
- `unique_commits` counts commits that no other branch, remote-tracking branch
  or tag has and whose content is not in the base. It is only counted for
  worktrees whose upstream is gone or whose HEAD is detached, else `null`.

### `wtm remove <name>` (alias: `rm`)

Remove a worktree. `<name>` matches a registry entry name, a branch name, or
an unambiguous substring of the **display name** (the branch, or the
registry name when HEAD is detached); omit for an interactive picker (requires
stdin/stderr TTYs — never rely on this from an agent).

| Flag | Description |
|---|---|
| `--force` | Remove even if that loses uncommitted changes or commits that exist nowhere else. |
| `--with-branch` | Also delete the branch after removal (refused for protected branches). |
| `-y`, `--yes` | Don't ask when `<name>` is not the worktree's full name. |
| `--json` | Print one object (`ok`, `action`, `name`, `path`, `branch_deleted`, `deleted_commit`). |

Refuses to remove the main worktree. Without `--force` it also refuses, before
touching anything, when commits would be lost: with `--with-branch`, or on a
detached HEAD. The text output has the command that restores a deleted branch.
The worktree containing the current directory is refused too, unless the shell
wrapper is active: then the shell moves to the main worktree. A question is only
asked at an interactive terminal, never with `--json`. A worktree whose directory is already gone is safely dropped
from the registry.

### `wtm switch <name>` (aliases: `cd`, `sw`)

Resolve `<name>` (or show the picker) and hand its path to the shell
wrapper to `cd` into. If `<name>` is a branch without a worktree, it fails and
names the `wtm add` command that creates one. Writes to `$WTM_CD_FILE` when the wrapper is active;
otherwise prints the path plus a hint to run `wtm init`. There is a hidden
`--print-path` flag used internally by the shell wrapper — don't rely on it
directly; use `wtm path <name>` instead.

### `wtm prune` (alias: `clean`)

Clean up worktrees that no longer need to exist: missing-directory or
git-prunable entries (always), plus opt-in merged/upstream-gone branches.

| Flag | Description |
|---|---|
| `--merged` | Include worktrees whose branch is merged into the resolved base, also by squash or rebase. New branches, without commits of their own, are kept. |
| `--gone` | Include worktrees whose upstream branch was deleted remotely. |
| `--detached` | Include linked worktrees whose HEAD is detached (no branch to delete). |
| `--dry-run` | Print the plan and exit without changing anything. |
| `--force` | Proceed even if that loses uncommitted changes or commits that exist nowhere else. |
| `-y`, `--yes` | Don't ask first. wtm only asks at an interactive terminal, never with `--json`. |
| `--json` | Print one object (`ok`, `action`, `removed`, `skipped`, `failures`, `candidates`, `kept`, `deleted_branches`). Dry-run sets `removed` to 0. |

`kept` lists worktrees left alone to protect work, as `{"name", "reason"}`:
new branches (with `--merged`), and ones whose commits exist nowhere else.
`deleted_branches` lists `{"branch", "commit"}`; `git branch <branch> <commit>`
restores one.

The main worktree and `protected_branches` are never candidates. Branches
for merged/gone candidates are deleted as part of pruning; missing-directory
entries only lose their registry entry. Always finishes with
`git worktree prune`.

### `wtm sweep`

Delete regenerable build caches in the linked worktrees: `build`, `.dart_tool`,
`ios/Pods`, `ios/.symlinks`, `macos/Pods`, `android/.gradle`, `android/build` and
`android/app/build` next to each tracked `pubspec.yaml`. Never asks.

| Flag | Description |
|---|---|
| `--dry-run` | Show what would be deleted, and its size, without touching anything. |
| `--min-age <duration>` | Leave worktrees alone that were used more recently (`90m`, `24h`, `7d`; default `24h`; `0s` sweeps everything). |
| `--include-main` | Sweep the main worktree too. |
| `--include-dirty=false` | Leave worktrees with uncommitted changes alone. They are swept by default, because sweep never touches those changes. |
| `--js` | Also delete `node_modules`, `.turbo` and `.next` next to a tracked `package.json`. Same as `js = true` under `[sweep]`. |
| `--derived-data` | macOS: also delete Xcode DerivedData built from these worktrees, when it is older than `--min-age` or the worktree is gone. |
| `--all` | Every repository in the app's sidebar, and the one you are in. |
| `--json` | Print one object. |

A cache is skipped when git tracks a file in it or does not ignore it, when a
symlink leads to it, or when another git checkout is in it. Secrets (`.env*`,
Firebase configs, key stores) stay, also inside a cache, and are listed in
`kept_files`.

```json
{
  "ok": true,
  "action": "sweep",
  "dry_run": false,
  "min_age_seconds": 86400,
  "reclaimed_bytes": 1288490188,
  "reclaimable_bytes": 0,
  "worktrees": [
    {
      "repo": "/src/app",
      "name": "feature/login",
      "path": "/src/app-worktrees/feature/login",
      "bytes": 1288490188,
      "skipped": null,
      "caches": [
        { "path": "build", "status": "removed", "bytes": 1288490188, "reason": null, "kept_files": [] },
        { "path": "ios/Pods", "status": "skipped", "bytes": 0, "reason": "git tracks ios/Pods/Podfile.lock", "kept_files": [] }
      ]
    }
  ],
  "derived_data": [],
  "failures": []
}
```

- `status` is `removed`, `would_remove` (dry run), `skipped` or `failed`.
- `skipped` of a worktree says why all of it was left alone, such as
  `used 2 hours ago`; otherwise it is `null`.
- A dry run reports its total as `reclaimable_bytes`, a real run as
  `reclaimed_bytes`.
- `derived_data` has the fields of a cache plus `workspace` and `kind`
  (`orphaned` or `stale`).
- With failures the exit code is 1, and the object is still printed.

### `wtm hydrate [worktree]`

Copy the Dart package config, compiled `build_runner` script and native
libraries from the main worktree, when `pubspec.lock` is the same, so that no
`pub get` or compile is needed. Also copies `setup.copy` files. `worktree` is a
path or a name (default: the current one).

| Flag | Description |
|---|---|
| `--from <worktree>` | Copy from this worktree (path or name) instead of the main one. |
| `--force` | Replace a package config and local files that are already there. Never files git tracks, nor compiled caches. |
| `--dry-run` | Show what would be copied without touching anything. |
| `--json` | Print one object. |

```json
{
  "ok": true,
  "action": "hydrate",
  "dry_run": false,
  "source": "/src/app",
  "target": "/src/app-worktrees/feature/login",
  "items": [
    { "path": ".dart_tool/package_config.json", "kind": "package_config", "status": "copied", "bytes": 53746, "reason": null },
    { "path": ".env", "kind": "local_file", "status": "skipped", "bytes": 0, "reason": "already there" }
  ],
  "failures": []
}
```

`kind` is `package_config`, `build_runner`, `native_assets` or `local_file`, and
`status` is `copied`, `would_copy`, `skipped` or `failed`. When the package
config is skipped for another reason than `already there`, run `pub get`.

### `wtm fetch`

Run `git fetch --prune` against the default remote (`origin` if configured,
otherwise the first remote name alphabetically) so ahead/behind counts and
`wtm prune --gone` see a current picture. Shells out to `git` so SSH
agents and `credential.helper` keep working.

| Flag | Description |
|---|---|
| `--remote <name>` | Fetch this remote instead of the default. |

### `wtm open [name]`

Open a worktree in the editor (resolves `<name>`, or shows the picker if
omitted).

| Flag | Description |
|---|---|
| `--with <cmd>` | Run `<cmd>` (via `sh -c`) in the worktree instead of launching an editor; waits for it and propagates its exit status. |

Editor resolution order: `config.editor` > `$VISUAL` > `$EDITOR`.

### `wtm path [name]`

Print a worktree's path and nothing else — no interactive picker, ever.
Safe to use from scripts and agents. Omit `name` to print the path of the
worktree containing the current directory.

### `wtm app` (alias: `gui`)

Open the desktop app explicitly, whatever the terminal context (not gated
on a TTY, unlike bare `wtm`). Errors with a non-zero exit and an actionable
message (naming `wtm tui` as the terminal alternative) if the app isn't
installed, rather than falling back automatically. **Never invoke this from
an agent** — it opens a GUI window.

### `wtm tui` (alias: `ui`)

Launch the full-screen interactive TUI directly. See [TUI](#tui) below.
Bare `wtm` no longer goes straight here: on a TTY it opens the desktop app
first, falling back to the TUI only when the app isn't installed. Never
invoke `wtm tui`, `wtm ui`, `wtm app`, `wtm gui`, or bare `wtm` in a
non-TTY context (agents, pipes, CI) — or from an agent at all — expecting
a UI.

### `wtm init [--install] [zsh|bash|fish|nushell|powershell]`

Print the shell integration snippet: the `wtm` wrapper function, plus
completion loading for `zsh`, `bash`, and `fish`. See
[Shell wrapper](#shell-wrapper). `nu` is an alias for `nushell`. `powershell`
(alias `pwsh`) is available on Windows only.

With `--install`, add the startup line for `zsh`, `bash`, or `fish`
(defaulting to the login shell in `$SHELL` when no shell is given). It prints
the file and exact lines added, adds nothing when the file already contains a
`wtm init` line, and never edits existing lines. Open a new terminal
afterwards.

- `zsh`: `$ZDOTDIR/.zshrc` or `~/.zshrc`
- `bash`: `~/.bashrc`, except on macOS, where Terminal opens login shells.
  There it uses the first existing file among `~/.bash_profile`,
  `~/.bash_login`, and `~/.profile` (or a new `~/.bash_profile`), unless that
  file already loads `.bashrc`.
- `fish`: `$XDG_CONFIG_HOME/fish/config.fish` or `~/.config/fish/config.fish`

For `nushell` and `powershell`, `--install` prints the manual steps instead.
For Nushell (folder switching only), run once and again after each `wtm`
update:

```nu
mkdir ($nu.user-autoload-dirs | first)
wtm init nushell | save -f ($nu.user-autoload-dirs | first | path join wtm.nu)
```

For PowerShell on Windows, add
`wtm init powershell | Out-String | Invoke-Expression` to `$PROFILE`.

### `wtm completions <zsh|bash|fish>`

Print a shell completion script for the given shell (`powershell` too, on
Windows only).

### `wtm config path` / `wtm config init`

`wtm config path` prints the global config file path and, inside a repo,
the repo-level config paths, each annotated with whether it exists.

`wtm config init` scaffolds a fully commented `.worktree.toml` at the repo
root (errors if one already exists) and lists `.worktree.local.toml` in
`.git/info/exclude`.

### `wtm upgrade` / `wtm share`

`wtm upgrade` (alias `update`) prints how to update for the way wtm was
installed; it changes nothing. `wtm share` prints a short setup text for a
teammate, and copies it when stdout is a terminal.

### `wtm host`

Manage remote hosts over ssh: list their repositories and worktrees with
disk usage, and remove or prune worktrees. Hosts are saved locally; nothing
is installed on the host itself.

| Subcommand | Description |
|---|---|
| `add <name> <destination>` | Save a host. `--root <path>` (repeatable; default: the remote home directory). |
| `list` (alias `ls`) | List saved hosts (name, destination, roots). `--json` emits it as a pretty-printed array. |
| `forget <name>` | Forget a saved host. Nothing on the host itself is touched. |
| `scan <name>` | List repositories and worktrees under the host's roots, with disk usage. `--json`; `--no-size` skips disk-usage computation. |
| `rm <name> <path>` (alias `remove`) | Remove the worktree at `<path>` on the host. `--force` removes it even if dirty; `--with-branch` also deletes its branch (refused for protected branches); `--json`. |
| `prune <name>` | Remove stale worktrees on the host: missing directories always, plus opt-in merged/gone/detached. `--merged`, `--gone`, `--detached`, `--in <path>` (restrict to one repository's main worktree path), `--dry-run`, `--force`, `--json`. |

#### `wtm host scan --json` shape

An array of repository objects:

```json
[
  {
    "name": "app",
    "path": "/home/ubuntu/src/app",
    "worktrees": [
      {
        "name": "main",
        "path": "/home/ubuntu/src/app",
        "branch": "main",
        "head": "3bc1518",
        "is_main": true,
        "is_missing": false,
        "is_locked": false,
        "lock_reason": null,
        "head_time": 1789546955,
        "is_prunable": false,
        "status": {
          "dirty": false,
          "dirty_count": 0,
          "ahead": null,
          "behind": null,
          "upstream_gone": false,
          "merged": false,
          "new": false,
          "unique_commits": null
        },
        "size_bytes": 143360
      },
      {
        "name": "app-feature",
        "path": "/home/ubuntu/src/app-feature",
        "branch": "feature",
        "head": "3bc1518",
        "is_main": false,
        "is_missing": false,
        "is_locked": false,
        "lock_reason": null,
        "head_time": 1789546955,
        "is_prunable": false,
        "status": {
          "dirty": false,
          "dirty_count": 0,
          "ahead": null,
          "behind": null,
          "upstream_gone": false,
          "merged": true,
          "new": false,
          "unique_commits": null
        },
        "size_bytes": 4096
      }
    ]
  }
]
```

Each worktree object has every `wtm list --json` field (see above) plus
`size_bytes`: the `du -sk` size of that worktree in bytes, `null` when the
directory is missing or `--no-size` was passed. The main worktree's size
includes `.git` but excludes linked worktrees nested inside it — those are
already counted on their own rows. Linked worktrees are listed under their
main repository's entry wherever they actually live on disk.

#### `wtm host rm --json` and `wtm host prune --json` shapes

`rm` prints one object: `ok`, `action` (`"remove"`), `host`, `name`,
`branch`, `path`, `branch_deleted`.

```json
{
  "ok": true,
  "action": "remove",
  "host": "vps",
  "name": "feature",
  "branch": "feature",
  "path": "/home/ubuntu/src/app-feature",
  "branch_deleted": true
}
```

`prune` prints one object: `ok`, `action` (`"prune"`), `host`, `removed`,
`skipped`, `failures`, `candidates`. `--dry-run` leaves `removed` at `0`
and adds `reclaimable_bytes` (the summed `size_bytes` of the candidates it
would remove; dirty ones listed in `skipped` are not counted).

```json
{
  "ok": true,
  "action": "prune",
  "host": "vps",
  "removed": 0,
  "skipped": [],
  "failures": [],
  "candidates": ["feature"],
  "reclaimable_bytes": 4096
}
```

**How it connects:** each subcommand that touches the host is one
`ssh <destination> sh -s` round trip piping a POSIX shell script that runs
plain `git` (and `du`) there — nothing is installed. ssh runs with
`BatchMode=yes` (key or agent login only; run `ssh <destination>` once
yourself first so the host key is in `known_hosts`) and
`ConnectTimeout=10`, `RemoteCommand=none`, and `ClearAllForwardings=yes`
(plus `-a -x`), so forwards and remote commands in your ssh config do not
apply to these calls. It reuses one connection
for 60 seconds via `ControlPath=~/.ssh/wtm-%C` when `~/.ssh` exists and
the socket path fits. On Windows no connection is shared (OpenSSH there has
no Unix sockets), so each operation opens its own connection. Set `$WTM_SSH` to use a different ssh program. `scan` searches each root (default: the remote
home) up to 4 directory levels deep for `.git` directories, skipping
`node_modules`, `.cache`, `.npm`, `.cargo`, `.rustup`, `.local`, `.venv`,
and `.pub-cache`. A root given as a symlink is followed. Status follows the
same rules as `wtm list`, with two differences: `default_base` is not read
from the host, so merged is checked against `origin/HEAD`, `origin/main`,
`origin/master`, then `HEAD`; and a squash merge is only recognized when the
base did not change the same files in between. Commits that exist nowhere else
are kept without `--force`, as with `wtm prune`. `protected_branches` come from the local
global config merged with each repository's `.worktree.toml` and
`.worktree.local.toml` on the host. If a mistake in one of those files may
hide them, `scan` warns and `prune` and `rm` fail. Removal always goes through `git worktree remove` (git
refuses a dirty worktree without `--force` and never deletes a directory
it doesn't manage), followed by `git worktree prune`. A worktree the scan
saw as missing is force-removed only if its directory is still gone. A
branch is deleted only if it still points at the commit the scan saw;
otherwise it is kept and the kept branch is reported as a failure. Quote a
`~` root (`--root '~/src'`) so your local shell does not expand it;
`host add` warns when a root is under your local home directory. Hosts are saved in `hosts.json`, next to
`config.toml` in the wtm config directory (`$WTM_CONFIG_DIR` /
`$XDG_CONFIG_HOME/wtm` / `~/.config/wtm`).

## Configuration

Layered, each layer overriding the previous **field-by-field** (list-valued
fields — `setup.commands`, `setup.copy`, `prune.protected_branches` — are
replaced wholesale by whichever layer last sets them, not merged):

1. Built-in defaults
2. `~/.config/wtm/config.toml` (global; honors `$WTM_CONFIG_DIR` and
   `$XDG_CONFIG_HOME/wtm`; on Windows `%USERPROFILE%\.config\wtm\config.toml`)
3. `<repo>/.worktree.toml` (checked in, shared with the team)
4. `<repo>/.worktree.local.toml` (machine-local; wtm lists it in
   `.git/info/exclude`)
5. Command-line flags

An entry wtm can't use is skipped with a `warning:` on stderr naming the file
and line; stdout stays clean. `remove`, `prune`, `host prune` and
`host rm` exit 1 when that entry may have held
`protected_branches` (an unknown name counts), and `add` exits 1 when
`path_template`, `default_base` or `[setup]` has an unreadable value.
`editor` and `setup.commands` are always ignored in `.worktree.toml`, and in a
`.worktree.local.toml` that is committed to git.

Keys (all optional):

```toml
# Destination path template for NEW worktrees created by `wtm add`. Only
# affects placement of new worktrees, never discovery of existing ones
# (which always comes from git's own registry).
#
# Placeholders: {repo} {branch} {slug} {home} {repo_dir}
path_template = "../{repo}-worktrees/{branch}"

# Base ref for "merged" detection (list/prune --merged) and the default
# base for `wtm add` when the branch doesn't exist yet. Unset tries
# origin/HEAD, origin/main, origin/master, then HEAD (no implicit fetch).
default_base = "origin/main"

# Editor for `wtm open`. Resolution at use time: config > $VISUAL > $EDITOR.
editor = "code"

# Look for a new wtm version once a day (terminal use only). Global config
# only; `WTM_NO_UPDATE_CHECK=1` also turns it off.
update_check = true

# Run `wtm hydrate` on every worktree wtm creates. wtm 0.14.0 and older refuse to
# remove or prune while a config file has this key or `[sweep]`.
auto_hydrate = true

[setup]
# Shell commands run via `sh -c`, in cwd = new worktree, right after
# creation. First failure stops the rest; the worktree is kept either way.
commands = ["npm install"]

[[setup.copy]]
path = ".env"
mode = "copy"      # "copy" | "symlink" (symlink targets the ABSOLUTE source path)

[[setup.copy]]
path = ".envrc"
mode = "symlink"

[prune]
# Never deleted, never selected as prune candidates.
protected_branches = ["main", "master", "develop"]

[sweep]
# `wtm sweep` deletes node_modules, .turbo and .next too.
js = true
```

## TUI

Invoke directly with `wtm tui`/`wtm ui`. On a TTY, bare `wtm` opens the
desktop app first and only falls back to the TUI when the app isn't
installed — it no longer goes straight to the TUI. Status (dirty,
ahead/behind, merged, upstream-gone) loads in the background so launch is
instant — the list appears immediately and status badges fill in as they
resolve.

Layout: left pane lists all worktrees in the same order as `wtm list` (main
first, then the most recent commit first) with each branch name shown once.
`*` marks the worktree you are in, and uncommitted changes show as `[dirty]`,
alongside short HEAD, ahead/behind, and new/merged/gone/missing markers. Right
pane shows details for the selected worktree (upstream, path, HEAD, dirty
files, recent commits).

Keybindings:

| Key | Action |
|---|---|
| `j`/`k` or `↓`/`↑` | Move selection |
| `g` / `G` | Jump to first / last |
| `Enter` | Switch to worktree (cd on exit, via shell wrapper) |
| `n` | New worktree (branch + base form; runs setup automation) |
| `d` | Remove selected worktree (confirm; force required if work would be lost) |
| `Space` | Toggle multi-select |
| `p` | Prune merged/gone/missing (or multi-selected rows) with confirm |
| `o` | Open in configured editor |
| `x` | Run a command in the worktree |
| `y` | Copy worktree path |
| `/` | Fuzzy filter |
| `r` | Refresh status |
| `f` | Fetch from the default remote |
| `?` | Help overlay |
| `q` / `Esc` | Quit |

## Shell wrapper

A `wtm` binary process can never change its parent shell's working
directory. Run `wtm init --install` to set up `zsh`, `bash`, or `fish`.
`wtm init <zsh|bash|fish|nushell>` prints a shell function (manual lines:
`eval "$(command wtm init zsh)"`, `eval "$(command wtm init bash)"`,
`command wtm init fish | source`, or saving `wtm init nushell` to `wtm.nu` in
`$nu.user-autoload-dirs`) that:

1. Creates a temp file and exports its path as `$WTM_CD_FILE`.
2. Runs the real `wtm` binary with the original arguments.
3. If the binary wrote a path into that file, `cd`s into it.
4. Cleans up the temp file and preserves the binary's exit status.

`wtm switch`, `wtm add --cd`, `wtm remove` of the worktree you are in, and the
TUI's `Enter` action all write to `$WTM_CD_FILE` when it's set; without the wrapper installed, they just
print the target path (plus, for `switch`, a hint to run `wtm init`). This
replaced the old stdout-capture-based wrapper design — the new mechanism
works uniformly for plain commands and for the full-screen TUI, which owns
the terminal and can't have its stdout captured that way.

For `zsh`, `bash`, and `fish`, the function also wires up completions (loaded
via `$fpath` for zsh, `eval`'d directly for bash, and sourced for fish).
Nushell provides folder switching only.

On Windows, `wtm init powershell` defines the same kind of `wtm` function for
PowerShell 5.1 and 7. It sets `$env:WTM_CD_FILE`, runs the binary, and calls
`Set-Location` on the path it wrote. It uses the same subcommand list, so
`wtm list` and the other non-cd commands pass straight through.

## Common workflows

**Spin up a throwaway worktree (agents):**
```sh
wtm add --unique --json
cd "$(wtm path wtm/<hex-from-json>)"
```

**Spin up a worktree for a branch:**
```sh
wtm add feature/login --json          # from default_base / origin / HEAD
wtm add --from origin/main hotfix/urgent --json
```

**Jump between worktrees (shell wrapper installed):**
```sh
wtm switch feature/login   # or: wtm cd feature/login / wtm sw feature/login
```

**From an agent (no shell wrapper in effect):**
```sh
cd "$(wtm path feature/login)"
```

In PowerShell (Windows), the same thing is:
```powershell
Set-Location (wtm path feature/login)
```

**Clean up merged/gone/detached worktrees:**
```sh
wtm prune --merged --gone --detached --json --dry-run
wtm prune --merged --gone --detached --json
```

**Bring `.env` into every new worktree automatically:**
```toml
# .worktree.toml
[[setup.copy]]
path = ".env"
mode = "copy"
```
Then `wtm add <branch>` copies it in after creation (skip with `--no-setup`).

## Windows

- **Git for Windows is required.** wtm runs `editor`, `setup.commands` and
  `wtm open --with` through its `sh.exe`. It looks in the Git for Windows
  folder first, then `sh` on `PATH`.
- **Paths** in JSON and text output are native (`C:\...`). Quote them in
  PowerShell, or pass them with `-LiteralPath`.
- **Config and state** live in `%USERPROFILE%\.config\wtm` (the same
  `$WTM_CONFIG_DIR` and `$XDG_CONFIG_HOME` overrides apply).
- **A repository shared between Windows and WSL** has worktrees from both.
  Each side shows the other's (`/home/me/wt` on Windows, `C:/Users/me/wt` in
  WSL) as locked, because it can't see whether they still exist: `prune` keeps
  them, and `remove`, `open` and `switch` refuse. Use the system that made them.
- **`setup.copy` with `mode = "symlink"`** needs Developer Mode, or an
  elevated shell. `mode = "copy"` works without either.
- **A worktree that another program has open** is refused by `wtm remove`
  and `wtm prune` (no `--force`), and nothing is deleted. With `--force`,
  wtm deletes in place, and a locked file can stop it partway through.
- **`wtm host`** uses the Windows OpenSSH client (`ssh`, or `$WTM_SSH`).
  Each operation opens its own connection.
- **Status and creation** use libgit2 and `git`, not the native fast path,
  so expect them to be slower than on macOS and Linux.
