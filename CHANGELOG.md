# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **`wtm sweep` frees disk space.** It deletes the build caches of Flutter, Dart
  and CocoaPods in every linked worktree that was not used for a day, and with
  `--js` those of JavaScript tools. A folder goes only if git ignores it and
  tracks nothing in it, and files that look like secrets stay. `--dry-run`
  shows the size first, `--all` covers every repository the app knows, and
  `--derived-data` adds Xcode's DerivedData of stale and deleted worktrees.
- **`wtm hydrate` gets a Flutter or Dart worktree ready without `pub get`.** When
  `pubspec.lock` is the same, it copies the package config, the compiled
  `build_runner` script and the native libraries from the main worktree, and
  makes them point at the new one. It also copies the files in `setup.copy`.
  `wtm add --hydrate` does it on creation, and `auto_hydrate = true` in the
  config does it every time, in the app and the TUI too.

## [0.14.0] - 2027-01-02

### Changed

- **The app has a new design, on every system.** The selected worktree is now a
  page of its own: its state in plain sentences with a button for the next step,
  its changed files, its commits, and how far it and its remote have gone apart.
  The list beside it marks the state of each worktree, so you can see at a
  glance which one needs you. One toolbar replaces the buttons that were there
  twice. Settings is split into four pages, and the command palette shows
  worktrees with their state.
- **On Apple silicon the app needs macOS 14 or later.** Intel Macs still need
  macOS 12. If you have macOS 12 or 13 on Apple silicon, stay on 0.13.1. The
  command line tool has not changed.
- **On Apple silicon Macs, [Coffee](https://instant.coffee) draws the app**
  instead of GPUI. The app is smaller, text fields have the system's editing
  keys and undo, and tooltips are the system's. Intel Macs, Linux and Windows
  keep GPUI.
- "Dirty" is now "changed", and "ahead" and "behind" are "to push" and "to pull",
  in the app. The command line tool still uses the old words.
- The button at the foot of the list shows how many worktrees are finished, and
  opens Prune with those already ticked.
- The focus ring shows only while you use the keyboard.

### Fixed

- Prune in the app no longer lists locked worktrees. Removing them always
  failed.
- The Linux app uses versions of zbus and zgvariant without two known security
  problems (RUSTSEC-2026-0751, RUSTSEC-2026-0752).

## [0.13.1] - 2026-12-30

### Added

- **The app works with screen readers.** Every control has a name,
  a role and its state, and errors, progress and search results are read out.
  What VoiceOver, Orca and Narrator receive was checked, but not yet with the
  screen readers themselves.
  See [`docs/app.md`](docs/app.md#screen-readers).
- **Shift-F10 opens the context menu** of the focused repository or host, or
  of the selected worktree.

### Changed

- The app is built with GPUI 0.3.0, which needs Rust 1.100 to build. The
  command line tool still builds with Rust 1.88.
- Closing a dialog returns the keyboard to the control that opened it, when
  you opened it from the keyboard.

### Fixed

- **Arrow keys in the command palette**, in context menus and in the list
  under Base did nothing. Neither did Escape in a context menu.
- Enter on a focused button opened the selected worktree in the editor. It
  now presses the button.
- Tab skipped the options in dialogs, the Details, Files and Changes tabs and
  Reload, and did not follow the order on screen.
- Branch names with wide letters were cut in the middle of a letter.

## [0.13.0] - 2026-12-30

0.12.0 was tagged but never published, so this is the first release with the
0.12.0 changes too. The full list is in the
[changelog](https://github.com/codenameakshay/wtm-manager/blob/main/CHANGELOG.md#0120---2026-12-19).
The ones you are most likely to notice:

- `wtm init zsh` works. In 0.11.1 every command printed `read-only variable:
  status`, and `wtm switch` did not change the folder.
- `wtm prune --json` prints only JSON.
- Listing, creating and removing worktrees is faster.

### Added

- **`wtm add` copies `.env` files if you want.** It asks once per repository,
  on a terminal, whether to copy git-ignored `.env` files into new worktrees.
  The app's create form offers the same.
- **`wtm add` says what happens next.** It shows what the new branch starts
  from, how old the last fetch is and which command to run. `--json` reports
  `base`, `upstream` and `last_fetch`.
- **`new` status.** Branches without commits of their own are `new`, not
  `merged`.
- **Undo for deleted branches.** Every deleted branch is printed with the
  command that restores it.
- **`--yes` for `wtm remove` and `wtm prune`.** `wtm prune`, and `wtm remove`
  with a loose name match, now ask first at a terminal. Scripts, pipes,
  `--json`, CI and coding agents are never asked.
- **`wtm rm` works from inside the worktree** when the shell setup is active.
  Open a new terminal after the update.
- **fish and Nushell.** `wtm init` supports both, so `wtm switch` can change
  folders there. `wtm init --install` adds the setup line for zsh, bash or
  fish, and shows what it changed.
- **`wtm upgrade`** (alias `update`) prints how to update wtm for the way it
  was installed.
- **News about new versions.** wtm looks for a new version at most once a day,
  and tells you in the terminal at most once a week and in the app's Settings.
  Turn it off with `WTM_NO_UPDATE_CHECK=1` or `update_check = false`.
- **`wtm share`**, and "Copy Setup for a Teammate" in the app, copy the
  install line, the site link and the shell setup line.
- **The app adds several repositories at once.** Choose or drop folders, and
  pick from the repositories found in them.
- **A full Mac menu bar,** with every command and its shortcut, About, and
  Help with "Report a Problem…".
- **The app asks for your editor** the first time and lists the installed
  ones. Change it in Settings.
- **The app checks branch names while you type,** and has a Fetch now button
  in the create form.
- **Intel Macs can run the app.** `WTM-macOS.zip` holds one app for Apple
  silicon and Intel.
- **The terminal tool installs on older Linux systems.** Releases include
  static `musl` builds for x86_64 and ARM64. The installer picks them when
  glibc is older than 2.35, as on Ubuntu 20.04, Debian 11 and RHEL 9.
- **Every app download has a checksum.** The Mac zip, the `.deb` files and the
  tarballs now have a `.sha256` file, like the terminal archives.
- **Windows support.** The CLI, the TUI and the desktop app build and run on
  Windows. Git for Windows is required: wtm runs `editor`, `setup.commands`
  and `wtm open --with` through its `sh`. Shell integration is `wtm init
  powershell` (Windows PowerShell 5.1 and PowerShell 7) and `wtm init bash`
  (Git Bash). Config lives in `%USERPROFILE%\.config\wtm`.
- **Windows installers.** The cargo-dist release adds the
  `x86_64-pc-windows-msvc` target and a PowerShell installer,
  `wtm-installer.ps1`.
- **Windows desktop app.** `wtm-gui-<version>-x86_64-windows.zip` holds
  `wtm-gui.exe`, both licences and `install.ps1`. The script installs to
  `%LOCALAPPDATA%\Programs\wtm`, where `wtm app` looks, and adds a Start menu
  shortcut. It needs no administrator rights, and `-Uninstall` removes only
  what it installed. The build is not code-signed.
- **Agent skill on Windows.** `skills/wtm/scripts/install.ps1` is the
  PowerShell counterpart of `install.sh`. `SKILL.md` and `reference.md` now
  cover native `C:\` paths and PowerShell usage.

### Changed

- **New branches have no upstream.** Only a branch created from the remote
  branch of the same name tracks it. `wtm add origin/x` creates the branch
  `x`, not `origin/x`.
- **`wtm add --json` reports a failed setup.** It prints the object with
  `ok: false`, `failed_step` and `error` when the worktree was created but a
  later step failed. Setup output goes to stderr.
- **`wtm list` in a terminal** marks the current worktree with `*`, labels the
  main one `[main]`, puts recent work first and keeps each worktree on one
  line. Piped output and `--json` keep their format.
- **The terminal UI** always shows the help and quit keys, prints each branch
  name once and shows uncommitted changes as `[dirty]`.
- **Errors say what to do next** outside a repository, and for a branch
  without a worktree.
- **A mistake in a config file is skipped** with a warning that names the file
  and line. Commands that delete still stop when the protected branches can't
  be read.
- **`wtm host add` tests the connection** and says what to do when it fails.
- **`.worktree.local.toml` is ignored by git.** wtm lists it in
  `.git/info/exclude`.
- **One app window.** On Linux and Windows, opening the app again brings up
  the window that is already open. The first screen asks for a folder.
- **Files and Changes** work in app windows down to 820 pixels wide.
- **New website,** with a download that runs on each visitor's system.
- **The Linux app runs on more systems.** It needs glibc 2.35 (Ubuntu 22.04,
  Debian 12) instead of 2.39 (Ubuntu 24.04).
- **How to open the Mac app the first time.** Right-click, then **Open** no
  longer works on macOS 15 and later. The README and the release notes now give
  the steps through **System Settings**, **Privacy & Security**, **Open
  Anyway**.
- **Releases are all or nothing.** The terminal tool and the app are built
  together, and nothing is published when a build fails or when a download that
  the README or the website offers is missing. The Mac app is signed and
  notarized when the Apple secrets are set.
- **Worktrees from another system are kept.** In a repository shared between
  Windows and WSL, `wtm prune` on one side used to treat the other side's
  worktrees as missing and remove their entries. They now show as locked, and
  `remove`, `open` and `switch` refuse them. On macOS and Linux this changes
  how entries with Windows paths (`C:/...`) are listed.
- **CI.** The `test` and `gui` jobs run on `windows-latest`. The performance
  gate is skipped there, because its budgets were set for the native Unix
  status path.

### Fixed

- **Clean-up never deletes unfinished work.** `wtm prune`, `wtm remove`, the
  terminal UI, the app and remote hosts keep new worktrees and commits that
  exist nowhere else.
- **`wtm prune --merged` finds squash and rebase merges.**
- **`wtm add <branch>` uses the remote branch** when only a remote has it,
  instead of silently starting from main.
- Removing `feature/login` no longer leaves an empty `feature` folder.
- A mistyped command no longer suggests `remove` or `prune`.
- `wtm switch` works in bash and zsh when `rm` is an alias or a variable named
  `target` is read-only.
- The app keeps the create form when creating a worktree fails, and shows the
  real default base instead of `HEAD`.
- `wtm` in another project switches the open window to that project, and a
  closed window opens again from the Dock icon and from `wtm` (macOS).
- Commands the app runs get your login shell's environment, so tools from
  Homebrew, nvm and similar work.

### Security

- **A committed `.worktree.local.toml` can't run commands.** It can no longer
  set `editor` or `setup.commands` for people who clone the repository.
- **zbus 5.19.2 and zvariant 5.15.2.** On Linux, another program on the same
  computer could send the app a D-Bus message that cut it off from the desktop
  bus, crashed it or used up memory (RUSTSEC-2026-0724, RUSTSEC-2026-0740 and
  RUSTSEC-2026-0741).

## [0.12.0] - 2026-12-19

Tagged but never published. These changes ship in 0.13.0.

### Performance (NTR — Neon Time Reduction)

- **Native Git fast-path engine (`src/gitfast/`).** Replaces repeated `git2`
  repository opens, `repo.statuses()`, and `git` subprocess spawns with pure-Rust
  readers and native OS primitives (falling back transparently to `git2`/`git`
  whenever hooks, filters, attributes, submodules, or exotic repo extensions are
  present):
  - Pure-filesystem repository discovery (with CVE-2022-24765 ownership checks)
    and O(1) worktree lookup (`wtm path`, `wtm switch`, `wtm open`, `wtm remove`)
    (#19).
  - Direct worktree registry, `packed-refs`/loose ref table, single-pass
    `.git/config`, and binary `commit-graph` readers with OID/graph memoization
    (#24).
  - Binary `.git/index` (v2/v3/v4 + O(1) `TREE` cache-tree proof), compiled
    4-layer `.gitignore` (including ASCII case-insensitive matching under
    `core.ignorecase`), macOS `getattrlistbulk(2)` / Linux `openat`+`fstatat`
    directory walks, bounded streaming SHA-1 checks, and stat-validated in-process
    caches (#25, #28).
  - Native worktree creation using subtree-level APFS `clonefile(2)` on macOS
    (and CoW `fclonefileat`/`FICLONE` for `setup.copy`), cutting 100 MiB
    `setup.copy` from ~171 ms to ~6.2 ms and 1,000-file `wtm add` by ~8.4×
    (#26).
  - Native parallel `unlinkat`/`rmdir` removal, uncapped rayon bulk `wtm prune`,
    batch branch deletion with lock-safe config cleanup, and an opt-in
    `remove_worktree_async_reap` helper (#27).
- **Faster remote VPS & `wtm fetch`.** Batches remote `for-each-ref`, runs
  bounded parallel POSIX `sh` `status`/`du`, targets single-path `wtm host rm`
  directly (~30× faster), batches multi-repo `wtm host prune` into a single SSH
  round trip, adds a `/tmp/wtm-ssh-<euid>` ControlMaster fallback for long home
  paths, and parses `.git/config` remotes directly in `wtm fetch` (#20).
- **Faster shell wrapper, CLI dispatch, and TUI.** `wtm init` skips `mktemp`/`rm`
  on non-cd commands and caches zsh completions by binary mtime; `src/main.rs`
  adds a zero-`clap` hot-path dispatcher; the TUI uses an adaptive 16 ms / 250 ms
  event loop and zero-alloc filtering; `wtm list` uses buffered, `BrokenPipe`-safe
  writers (#29).
- **Faster macOS & desktop app (`wtm-gui`).**
  - Precompiled Metal shaders (`shaders.metallib`) in macOS release bundles and
    gated Linux-only static Geist font cuts (-376 KB on macOS) (#21).
  - Eliminates the permanent 3.8 Hz idle cursor-blink repaint loop and per-frame
    `stat()` syscalls in `render()`, moves startup persistence off the UI thread,
    and speeds up + caches fuzzy filtering (~16× faster) (#21).
  - Virtualizes Diff view (with per-file collapse), File browser, Run/Create
    logs, and Remote Host pane via GPUI `uniform_list` for locked 120 FPS (#23).
  - Reuses `WorktreeInfo.head_time` (eliminating 2N sequential `git2` opens per
    reload), switches to a zero-crawl `NoCache` watcher with O(1) single-worktree
    refresh, makes Detail/Files/Changes loading tab-gated, debounced, cancellable,
    and LRU-cached, unifies `⌘N` branch/ref loading, and adds stale-while-revalidate
    caching + sizes-only Pass 2 scans for Remote Hosts (#22).

### Fixed

- **`wtm prune --json` stdout corruption.** Non-dry-run `wtm prune --json` no
  longer prints human status lines ahead of the JSON payload (#27).
- **Zsh `status` variable conflict in `wtm init zsh`.** Replaced `local status=$?`
  with `local _wtm_rc=$?` so the shell wrapper never collides with zsh's
  read-only `$status` parameter (#29).

## [0.11.1] - 2026-09-16

### Fixed

- **Hosts with a `RemoteForward` in the ssh config scan again.** wtm
  inherited the forward, so a scan failed with "remote port forwarding
  failed" whenever another session already held the port. When the port
  was free, wtm's shared connection could hold it for a minute. wtm now
  passes `ClearAllForwardings=yes` (and `-a -x`). The "run ssh once" hint
  now appears only for login and host-key failures.

## [0.11.0] - 2026-09-16

### Added

- **`wtm host` manages remote repositories and worktrees over ssh.** `wtm
  host add` saves a destination and optional root directories; `wtm host
  scan` lists what's there with disk usage; `wtm host rm` and `wtm host
  prune` remove worktrees (optionally their branch, or merged/gone/detached
  ones in bulk) — all with `--json`. Nothing is installed on the host: each
  operation is one `ssh <destination> sh -s` round trip running plain `git`
  and `du`, so the host only needs `git`, a POSIX `sh`, and a working key-
  or agent-based login. Status and removal follow the same rules as `wtm
  list`/`wtm prune`.
- **Remote hosts in the desktop app.** A Hosts section in the sidebar
  saves SSH hosts to the same `hosts.json`. Selecting one lists every
  repository and worktree on it, the biggest first, with disk usage and
  status. Remove selected worktrees (`⌘⌫`) or use a repository's Clean Up
  button to free space; a confirmation shows what goes and what it frees.
  The app never connects over ssh at launch or on window focus.

### Security

- **rustls 0.23.45.** The desktop app's HTTP client (through gpui) used
  rustls 0.23.43, which is affected by RUSTSEC-2026-0285: it accepted TLS
  1.3 handshake messages across encryption-level boundaries. The lockfile
  now uses the patched release.

## [0.10.0] - 2026-09-08

### Added

- **`lock_reason` on `wtm list --json`.** git2 already returned why a
  worktree was locked; the JSON only had `is_locked`. Agents can now see
  the lock message (empty string if locked with no reason).
- **`head_time` on `wtm list --json`.** Unix seconds of HEAD, filled from
  the main repository so `--fast` still includes it. Agents can sort by
  recency without opening each worktree.
- **`wtm add --unique` and `--detach`.** Agents can create a throwaway
  `stem/<8 hex>` branch (default stem: `wtm`) without hitting
  `BranchInUse`, or a detached-HEAD worktree with no branch to delete.
  Normal `wtm add <branch>` still refuses when the branch is in use.
- **`--json` on `add`, `remove`, and `prune`.** One pretty object on
  stdout. Failures still print `error:` on stderr (no error envelope).
- **`wtm prune --detached`.** Linked worktrees with no branch (the leftovers
  agent tools often leave) can be swept. When `default_base` is unset,
  merged detection prefers `origin/HEAD`, then `origin/main` /
  `origin/master`, then local HEAD. `wtm fetch` is still required to
  refresh those remote-tracking refs.
- **Agent skill and `AGENTS.md`.** `skills/wtm/` documents `--unique`,
  mutation JSON, `dirty_count`, `lock_reason`, and `head_time`. Copy the
  same folder into `~/.claude/skills` or `~/.cursor/skills`. Repo-root
  `AGENTS.md` tells coding agents never to run bare `wtm`.
- **Fish completions.** `wtm completions fish` writes a Fish script.
  `wtm init fish` still has no cd wrapper. A Homebrew tap is not
  published; the formula name will be `wtm-manager`.

### Fixed

- **Name lookup ignores hidden git registry ids.** `wtm path t3code` used
  to substring-match a worktree whose directory was named `t3code-…` even
  when that row's branch was something else, then stuff the "ambiguous"
  hint inside the quoted name. Lookup now matches the display name
  (branch, or registry name when detached) and reports
  `named 't3code' (ambiguous: matches …)`.
- **App: Remove no longer uses the process cwd as a safety signal.**
  `remove_worktree` is shared with the GUI, whose working directory is not
  the user's shell. The CLI and TUI still refuse to remove the worktree
  you are standing in.

## [0.9.0] - 2026-09-07

### Added

- **App: sort mode and recent commands survive a restart.** Name / Recent /
  Status and per-repository Run Command suggestions are stored in `gui.json`.
- **App: Settings can set the terminal app.** The Terminal field writes
  `gui.json` and takes precedence over `$WTM_TERMINAL`. Leave it empty
  for the environment variable or the platform default.
- **`wtm fetch` and TUI `f`.** Fetch from the default remote so CLI and
  TUI ahead/behind and prune --gone match the app's Fetch button.
- **App: Remove Missing from Sidebar.** One palette / empty-space menu
  action forgets every sidebar entry whose folder is gone. It does not
  touch anything on disk.

### Changed

- **`WorktreeDetails::dirty_total` is `Option<usize>`.** `None` means the
  scan failed.

### Fixed

- **App: picking a remote-only branch in New Worktree now branches from
  that tracking ref.** The picker used to strip `origin/` and create a
  new local branch from `default_base`/`HEAD`, so clicking `origin/foo`
  could land you on an unrelated commit.
- **`wtm prune` refuses the worktree that contains the current directory**,
  the same way `wtm remove` already does. Pruning from inside a merged
  worktree used to delete the directory the shell was standing in.
- **App: dirty counts refresh when the window becomes active.** Nested
  file edits do not fire the worktree watcher (it does not recurse into
  `src/` or `node_modules`). Returning to the app now rescans status, so
  a worktree you dirtied in an editor no longer looks clean until ⌘R.
- **A failed dirty scan is no longer shown as zero dirty files.** The
  detail pane and Changes tab used to print `changes (0)` when libgit2
  could not scan the worktree. They now say `unavailable`, matching
  `wtm list`.
- **App: the Prune dialog updates when status finishes loading.** Opening
  Prune during the fast listing, then turning on Merged/Gone, used to keep
  an empty candidate list even after status landed. The open dialog now
  recomputes from the new rows.
- **App: untracked directories show an Untracked badge in the Files tab.**
  git2 reports a new directory as `src/`; the tree looked up `src` and
  left the row unbadged.
- **App: a late branch/ref listing cannot fill a newer New Worktree
  dialog.** Switching repository and reopening Create could apply the
  previous repo's branches to the new form. Each dialog now has a load
  id, and stale results are ignored.
- **App: Settings names `gui.json`, not `prefs.json`.** The terminal
  hint pointed at a file that does not exist.
- **TUI: idle frames no longer full-redraw at 10 Hz.** The loop still
  polls every 100ms so status can land, but it paints only when the
  model changed.

## [0.8.0] - 2026-09-07

### Changed

- **The desktop app is the headline.** The website and README now lead
  with the app: a direct download for macOS (`WTM-macOS.zip`) and Linux
  (`.deb` and tarball, x86_64 and ARM64) sits first, and the CLI's
  one-line installer follows as the terminal companion. The release
  assets themselves are unchanged.

### Fixed

- **Pruning many worktrees is fast and visibly makes progress.** With
  ~150 worktrees, a prune from the app took over five minutes and the
  window looked hung: every removal fired the filesystem watcher, and
  each event reloaded and re-scanned the status of every remaining
  worktree, so the app spent the whole prune re-scanning its own
  deletions. Watcher events during an app-started prune or bulk remove
  now only mark the repository stale and one reload runs at the end;
  the dialog shows "Removing n of N…" while it runs. Removal itself
  runs four worktrees at a time and deletes branches in one git call.
  On a 150-worktree fixture: `wtm prune` 29s → 13s; in the app 52s →
  13s with 1 reload instead of 19.
- **App: one monospace face.** The run-command log, the diff view, and
  the create-dialog log rendered in two different monospace fonts; all
  three now use the bundled Geist Mono.
- **App: keyboard scrolling in long lists.** Arrow-key selection assumed
  a 56px row pitch while rows are laid out at 58px, so deep in a long
  list a newly selected row could sit just below the viewport without
  scrolling into view.
- **App: the `terminal` setting is honored.** `gui.json`'s `terminal`
  field was saved but never read; it now takes precedence over
  `WTM_TERMINAL` when opening a worktree in a terminal, and the settings
  sheet shows the effective value.
- **App: a partial `gui.json` no longer resets every setting.** A file
  missing any one field previously failed to parse and fell back to
  defaults for everything.
- **TUI: clipboard fallback.** A clipboard tool that is installed but
  fails mid-write (for example `wl-copy` on an X11 session) no longer
  aborts the copy; the TUI moves on to the next tool and finally to
  OSC 52.
- **App: background repository refresh no longer runs while the window
  is hidden.** Watcher events while inactive only mark the repository
  stale; one reload runs when the window becomes active again.
- **`scripts/bundle-mac.sh` honors `CARGO_TARGET_DIR`**, matching the
  Linux packaging script.

## [0.7.0] - 2026-08-19

### Changed

- **App: visual redesign.** The desktop app's colors, type, icons, and
  motion are rebuilt from a real design system instead of one-off
  values scattered across the codebase. Light mode is designed on its
  own terms rather than an inverted dark mode. The app now bundles its
  own typeface (Geist and Geist Mono) instead of relying on the
  platform default, so it looks the same on Linux as it does on macOS.
  The icon set grows from 15 to 43, and animations follow a
  deliberate, restrained catalog — a new **Reduce motion** setting
  turns them off and is remembered across restarts. **Caveat:**
  verified on macOS; the Linux rendering path (fonts especially) is
  covered by CI builds and tests but has not yet been run on a real
  Linux desktop by the maintainer.

### Added

- **App: dirty file counts.** Every worktree row now shows how many
  files are dirty (`3 dirty`), and the detail panel and Changes tab
  show the same count. `wtm list --json` gains a `dirty_count` field
  alongside the existing `dirty` boolean.
- **App: a scrollbar**, in every scrollable region — there wasn't one
  anywhere before.
- **App: keyboard navigation.** Tab moves focus around the app with a
  visible focus ring, and an open dialog traps Tab inside it instead
  of leaking focus to the app behind it.
- **App: the detail panel auto-collapses** on narrow windows to keep
  the worktree list usable, and restores itself once there's room
  again.
- **App: empty states offer their next action directly** (e.g. "Add
  Repository") instead of just describing what's missing.

### Fixed

- **App: selecting a worktree could silently select a different one.**
  Under Status or Recent sort, a background refresh that reordered the
  list kept the selection by row position rather than by worktree
  identity — the highlighted row could quietly become a different
  worktree, with a destructive action (Remove) one keystroke away. The
  selection is now looked up by worktree path after every reload.
- **App: scrolling inside a dialog, menu, or the command palette also
  scrolled the list behind it.** Overlays now block the scroll wheel
  from reaching whatever they're covering.
- **App: arrow-key selection didn't scroll the list to follow it**, so
  ↑/↓ could walk the highlight off either edge of the visible list.
- **App: the repository sidebar reordered itself when you selected a
  repo** (it sorted most-recently-opened first). It's now stable and
  alphabetical; the CLI still uses recency to pick a default repo.
- **App: toolbar controls (the filter field, the sort control) were
  unreachable at the smallest supported window size.**
- **App: the Changes tab's diff bodies hijacked vertical scrolling**
  and jittered sideways instead of scrolling the tab normally.
- **App: long paths, branch names, and commit subjects were clipped
  mid-word** instead of ellipsised, and could split an emoji or an
  accented character in half.
- Bumped `h2` to 0.4.16 for RUSTSEC-2026-0258 (transitive, through
  gpui's HTTP client; low-severity denial of service).

## [0.6.0] - 2026-08-16

### Added

- **App: Linux support.** `wtm-gui` now runs on Linux (X11 and Wayland
  sessions), not just macOS. Install it from a self-contained tarball
  (`WTM-linux-x86_64.tar.xz`/`WTM-linux-aarch64.tar.xz`, with a bundled
  `install.sh` and a `.desktop`/icon set for your app launcher) or a `.deb`
  (`WTM-linux-x86_64.deb`/`WTM-linux-aarch64.deb`) built from
  `crates/wtm-gui/Cargo.toml`'s new `[package.metadata.deb]` table. Desktop
  integrations are native rather than macOS shims: Reveal in Finder goes
  through the freedesktop `FileManager1` D-Bus interface (falling back to
  `xdg-open`), Open in Terminal honors `$WTM_TERMINAL` and then tries a list
  of common terminal emulators, and Copy Path uses whichever of
  `wl-copy`/`xclip`/`xsel` is installed. `wtm`'s CLI-side app launcher
  (`wtm`/`wtm app`) looks for the installed binary in the matching Linux
  locations. **Caveat:** this is verified in CI only — it builds, passes its
  test suite, and passes Clippy on `ubuntu-latest` and `ubuntu-24.04-arm` —
  it has not yet been run on a real Linux desktop by the maintainer.

## [0.5.0] - 2026-08-16

### Added

- **App: Fetch** (`⌘⇧F`, a toolbar button, and the empty-space context
  menu). Ahead/behind counts and prune's "upstream gone" detection are only
  ever as fresh as the last fetch — without this, the app could confidently
  show a worktree as "20 behind" long after that stopped being true, and
  wouldn't notice a deleted upstream branch until someone happened to fetch
  from a terminal. It runs `git fetch --prune` and reloads the list
  afterward, so those numbers actually change. It shells out to `git`
  rather than using `git2` directly, specifically so SSH agents, keychains,
  and `credential.helper` keep working — anything using authenticated
  transport, not just unauthenticated HTTPS. Needs network access and uses
  whatever git credentials are already configured for the repository.
- **App: worktree activity and sorting.** Each row now shows its
  last-commit age, and the list can be sorted by Name, Recent, or Status
  from a new control in the list toolbar. The main worktree stays pinned
  first in every mode. The chosen sort mode is session-only for now — it
  resets to Name on restart.
- **App: run a command in a worktree** (`⌘E`). A dialog streams the
  command's output live, remembers recently-run commands per repository as
  one-click suggestions, and shows a non-zero exit as a completed run
  rather than an error. Closing the dialog does not stop the command — it
  keeps running in the background, and the dialog's footer says so.
  Recent-command suggestions are session-only and reset on restart.
- **App: Open on Remote.** Turns a worktree's branch into its
  GitHub/GitLab/Bitbucket URL and opens it in the system browser. Disabled
  with a reason when the worktree is a detached HEAD or the repository has
  no resolvable remote.
- **App: command palette catch-up.** Fetch, Add Repository, the three
  detail-panel tabs (Details/Files/Changes), Run Command, and Open on
  Remote are now all reachable from `⌘K` — they had shortcuts before this
  but were undiscoverable without one.

## [0.4.0] - 2026-08-16

### Added

- **App: discoverable repository/worktree actions.** A `+` button on the
  sidebar's Repositories header opens a folder picker to add a repository
  (also bound to `⌘⇧O`), matched by an entry in the sidebar's empty state
  and in a new right-click menu on empty list space. The worktree list's
  toolbar gained New Worktree and Prune buttons, the latter showing a live
  count of prunable worktrees. Right-click context menus now cover the full
  action set on worktree rows, sidebar repositories, and empty list space,
  each item labeled with its keyboard shortcut.
- **App: mouse-driven multi-select.** A checkbox appears on each worktree
  row — on hover, or on every row once a multi-selection is active — plus
  an "N selected" bar with Remove Selected and Clear buttons. Shift-click
  and `⌘`-click still work exactly as before; the checkbox is another way
  in, not a replacement.
- **App: a base-ref picker for New Worktree.** The Base field is now a
  searchable picker listing local and remote-tracking refs, each tagged
  `current`/`default`/`worktree`/`remote` — `origin/main` and local `main`
  show up as separate, selectable entries instead of one deduplicated
  guess — while still accepting typed free text for a sha or a ref the
  picker doesn't list.
- **App: Files and Changes tabs on the detail panel**, beside Details
  (`⌘1`/`⌘2`/`⌘3`). Files is a lazily-expanding, gitignore-aware tree of the
  worktree's contents; Changes renders the worktree's uncommitted diff
  inline, with line-number gutters. The panel widens from 320px to 640px on
  these two tabs to give a diff room to be readable.
- `crates/wtm-gui`: a headless integration-test suite (`cargo test -p
  wtm-gui`), driving the real app through simulated keystrokes and clicks
  against a real temporary git repository to check flows like create,
  remove, prune, multi-select, and the command palette end to end.

### Fixed

- **App: Reveal in Finder always failed when the target didn't exist.**
  Both of `wtm`'s config files are optional and typically absent on a
  default install, and revealing a path that isn't there used to just
  fail outright. It now reveals the nearest existing ancestor directory
  instead.
- **App: the Settings sheet showed config paths as a bare "…".** A flex
  column was missing `flex_1`, so the path label had no claim on the row's
  width and collapsed to nothing next to its button. Paths now render
  home-relative, with a "Not created" note when the file doesn't exist yet.
- **App: a fast worktree create could leave the New Worktree dialog stuck
  showing progress.** A create with little or nothing to set up could
  finish before the dialog's progress screen noticed — the completion
  message could go unread — leaving the dialog open with nothing left to
  wait for. Both the create dialog's progress polling and the text field's
  cursor blink now use a timer the app reliably wakes up for.

## [0.3.0] - 2026-08-16

### Added

- **Desktop app** (`crates/wtm-gui`, ships as `WTM.app`): a native macOS app
  built with GPUI (the UI framework behind Zed). Multi-repo sidebar,
  worktree list with live status, create/remove/prune dialogs, a filesystem
  watcher that refreshes the list without a manual reload, a detail panel
  (upstream, path, HEAD, dirty files, recent commits), a ⌘K command palette
  with fuzzy search over worktrees and actions, type-to-filter,
  multi-select (shift/⌘-click) with bulk remove, right-click context menus,
  and a settings sheet (appearance, read-only effective repo config,
  generated keyboard-shortcut reference). Build it with
  `scripts/bundle-mac.sh`, or download `WTM-macOS.zip` from a release; it is
  ad-hoc signed, not notarized, so first launch needs right-click → Open.
  macOS only for now.
- **`wtm app`** (alias `gui`): open the desktop app explicitly, erroring
  (rather than falling back to the TUI) if it isn't installed.
- **Repository registry** (`~/.config/wtm/repos.json`, `src/registry.rs`):
  the list of repositories the desktop app's sidebar remembers, most
  recently opened first. A convenience cache only — worktrees are still
  always discovered from git's own registry, never from this file — so a
  corrupt or missing registry degrades to an empty sidebar rather than an
  error. Not read by the CLI.
- `setup::run_streaming`: a second entry point into post-create setup
  automation, alongside the existing `setup::run`, that reports each
  copy/command step (and captured command output) through a callback
  instead of inheriting stdout/stderr — for callers with no terminal to
  inherit into. The desktop app's create-worktree dialog streams its
  progress log through this.

### Changed

- **Bare `wtm` on a terminal now opens the desktop app** instead of the TUI,
  falling back to the TUI when the app isn't installed (or, with a warning,
  when it fails to launch). Piped/non-TTY invocations are unchanged: they
  still print help and exit `0`. `wtm tui` continues to launch the terminal
  UI directly regardless of what's installed.
- `commands::add::{CreateRequest, create}`,
  `commands::prune::{PruneCandidate, PruneReport, candidates,
  selection_candidates, execute}`, `commands::remove::{remove_worktree,
  is_dirty}`, and `commands::open::spawn_editor` are now `pub` (previously
  crate-private), so the desktop app can call the same cores the CLI and
  TUI already share instead of reimplementing them.
- `config::global_config_path` is now built on a new, also-`pub`
  `config::global_config_dir`, which the repository registry and the
  desktop app's own `gui.json` preferences file share with the CLI's
  `config.toml`.

## [0.2.2] - 2026-08-10

### Security

- Repository-shared `.worktree.toml` files can no longer supply executable
  editor or setup commands; those values are restricted to global or local
  configuration.
- Setup copy paths are contained within the repository and new worktree, and
  recursive copies reject symlinks instead of following them.
- The shell directory-change handoff only writes to wrapper-created temporary
  files without following symlinks.

### Fixed

- Explicit base refs now fail clearly when invalid, the main worktree is never
  labeled merged, and unavailable status scans are no longer shown as clean.
- TUI refresh generations prevent stale row/detail results, failures settle
  loading state, and prune discloses dirty worktrees with an explicit force
  toggle.
- Pruning continues independent candidates after recoverable failures and
  always attempts final registry cleanup.
- Quiet add/remove suppress Git progress and success text; editor launch
  validates the command; `add --cd` changes directory only after setup passes.
- Shell path handoff preserves non-UTF-8 and newline-containing Unix paths.

### Performance

- Release-mode list auditing now measures first load and an eleven-run warm
  median across 64 linked worktrees.

### Changed

- Updated Ratatui to 0.30 and aligned Crossterm 0.29, removing the vulnerable
  `lru` and unmaintained `paste` transitive dependencies. The MSRV is now 1.88.

## [0.2.1] - 2026-07-21

### Fixed

- **TUI: force-delete no longer silently quits.** Pressing `d` while the
  cursor was on the main worktree only showed a footer note and left the list
  in normal mode, so a `d f Enter` burst fell through to the `Enter` = "switch
  worktree and quit" binding — exiting the TUI (and, via the cd-on-exit
  wrapper, dropping you back at the shell) without removing anything. A
  rejected `d` now opens a dismissible notice modal that absorbs the follow-up
  keystrokes instead of letting them leak into normal mode.

### Changed

- Corrected the package `repository` metadata to the actual repository
  (`codenameakshay/wtm-manager`); the previous value produced broken install
  and download links in release artifacts.

## [0.2.0] - 2026-07-21

### Added

- **Full-screen TUI** (`wtm tui`, alias `wtm ui`; bare `wtm` also launches it
  on a TTY, printing help and exiting 0 in non-TTY contexts instead): left
  pane lists all worktrees with status badges (branch, short HEAD,
  ahead/behind, dirty, merged/gone/missing markers), right pane shows
  details (upstream, path, HEAD, dirty files, recent commits). Status loads
  in the background so launch is instant. Keybindings: `j`/`k`/`↓`/`↑` move
  selection, `g`/`G` jump to first/last, `Enter` switch (cd on exit), `n`
  new worktree, `d` remove (confirm; force if dirty), `Space` multi-select,
  `p` prune merged/gone/missing (or selection) with confirm, `o` open in
  editor, `x` run a command, `y` copy path, `/` fuzzy filter, `r` refresh
  status, `?` help overlay, `q`/`Esc` quit.
- **Bundled Agent Skill** at `skills/wtm/` (`SKILL.md`, `reference.md`,
  `scripts/install.sh`) teaching coding agents to install and drive `wtm`
  non-interactively.

### Changed

- **Shell wrapper**: replaced the old stdout-capture-based `wtm init`
  wrapper with a unified cd-on-exit mechanism built on a `$WTM_CD_FILE` temp
  file, so `cd`-on-switch works uniformly for plain commands and for the
  full-screen TUI (which owns the terminal and can't have its stdout
  captured). `wtm add --cd` and `wtm switch` now write the resolved path to
  `$WTM_CD_FILE` when the wrapper is active, instead of relying on stdout
  capture.

## [0.1.0] - 2026-07-21

Initial release.

### Added

- **Registry-based discovery**: `wtm` enumerates worktrees straight from git's
  own registry rather than a bespoke database, so it works with worktrees
  created anywhere — including via raw `git worktree add` — regardless of
  where they live on disk.
- **Commands**:
  - `add` (aliases: `new`, `create`) — create a worktree for a new or
    existing branch, with `--from`, `--path`, `--cd`, `--open`, and
    `--no-setup`.
  - `list` (alias: `ls`) — enumerate all worktrees with parallel status
    computation, with `--json` and `--no-status`/`--fast`.
  - `remove` (alias: `rm`) — remove a worktree safely, with `--force` and
    `--with-branch`.
  - `switch` (aliases: `cd`, `sw`) — change directory into a worktree via the
    shell wrapper.
  - `prune` (alias: `clean`) — clean up missing, merged, and gone-upstream
    worktrees, with `--merged`, `--gone`, `--dry-run`, `--force`.
  - `open` — launch an editor (or `--with` a custom command) in a worktree.
  - `path` — print a worktree's path (scripting-friendly, no interactive
    picker).
  - `init` — emit the shell integration function for `zsh`/`bash`.
  - `completions` — generate shell completion scripts.
  - `config path` / `config init` — inspect and scaffold layered configuration.
- **Performance-first `list`**: status (dirty/ahead/behind/upstream-gone/merged)
  is computed in parallel via `rayon`, one `git2::Repository` open per
  worktree; `--no-status`/`--fast` skips this entirely for near-instant
  enumeration. Target budget: `wtm list` under ~50ms for 10-20 worktrees on
  a warm cache.
- **Layered configuration**: built-in defaults, `~/.config/wtm/config.toml`,
  `<repo>/.worktree.toml`, `<repo>/.worktree.local.toml`, then CLI flags —
  each layer overriding the previous field-by-field.
- **Path templates** for new worktree placement (`{repo}`, `{branch}`,
  `{slug}`, `{home}`, `{repo_dir}` placeholders); templates affect only where
  *new* worktrees are created, never how existing ones are discovered.
- **Post-create automation**: copy or symlink files into new worktrees and
  run setup commands, configured per-repo.
- **Safety model**: `remove`/`prune` refuse to touch a dirty worktree without
  `--force`; branches are never deleted without explicit `--with-branch` (or
  during `prune --merged`/`--gone`); `protected_branches` are never removed
  or deleted.
- **Shell integration**: `wtm init zsh` / `wtm init bash` emit a shell
  function so `wtm switch`/`sw`/`cd` and `wtm add --cd` can change the
  calling shell's working directory, plus completions wiring.
- **Interactive picker**: `remove`, `switch`, and `open` fall back to a fuzzy
  `inquire`-based picker when no name is given and stdin/stderr are TTYs.
- CI performance gate (`tests/perf_gate.rs`) asserting the full
  list-with-status pipeline stays well under budget, plus `criterion`
  benchmarks (`benches/list.rs`).
