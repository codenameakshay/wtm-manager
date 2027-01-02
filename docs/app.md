# The wtm desktop app

A deeper guide to the wtm desktop app (`crates/wtm-gui`; `WTM.app` on
macOS), which runs on macOS, Linux and Windows — see
[Platform support](#platform-support) below for what differs between them.
See the [README](../README.md#app) for the short version — installing it,
the keyboard shortcut table, and where its state lives. This document covers
what the README doesn't have room for: what each piece of the app actually
does and why it's built the way it is.

The app shares all of its git and worktree logic with the CLI and the
TUI — `commands::add::create`/`create_streaming`, `commands::prune::{candidates,
selection_candidates, execute}`, `commands::remove::remove`, and
`commands::open::configured_editor` are the same functions every frontend calls.
The app never talks to git directly and never rewrites `.worktree.toml` or
`config.toml`; it only reads the same layered configuration the CLI does.

## The window

Three parts, from the general to the particular:

- **The sidebar** lists repositories and hosts.
- **The list** shows the worktrees of the open repository. The mark in front of
  each name is its state, and the line under the name says it in words:

  | Mark | Means |
  |---|---|
  | pencil | files are changed and not committed |
  | arrow up, arrow down | commits to push, commits to pull |
  | merge | its work is in the base branch |
  | crossed circle | its branch was deleted on the remote |
  | triangle | its folder is missing |
  | house | the main worktree |
  | branch | nothing to do |

  With several states, the mark shows the one that needs you most.
- **The page** of the selected worktree is the sheet on the right: its name and
  folder, Open in Editor, Terminal, Run, a menu with everything else, and
  three tabs.

The toolbar above holds what applies to the whole repository: Search, Fetch,
Reload and New Worktree. Prune is at the foot of the list. Without the page
(`⌘I`) the list takes the whole width and also shows each folder and commit.

## Screen readers

Every control has a role, a name and its state, and the app says what changes
on its own: errors, progress, the number of worktrees that match a filter and
the highlighted result in the command palette.

This reaches VoiceOver on macOS, Orca on Linux and Narrator or NVDA on Windows
through each system's own accessibility interface. What the systems receive
was checked on all three. The screen readers themselves were not run yet, so
please [report](https://github.com/codenameakshay/wtm-manager/issues) what
sounds wrong. On Linux, Windows and Intel Macs the support comes from GPUI. It
is new there, and Zed, which GPUI comes from, still keeps it behind an
experimental setting.

- **The list.** ↑ and ↓ move through the worktrees. Each one is read with its
  branch, status, path and age. Enter opens it in your editor.
- **Everything else.** Tab and Shift-Tab go through the controls in the order
  on screen. Enter or Space presses the focused one.
- **Dialogs.** A dialog says its title and subject when it opens and keeps
  Tab inside. Escape closes it, and you are back where you were. Dialogs that
  delete something start on Cancel.
- **Context menus.** Shift-F10 opens the menu of the focused repository or
  host, or else of the selected worktree. On a Mac laptop that is
  Fn-Shift-F10.
- **Selecting several worktrees.** Press the checkbox before a row with your
  screen reader. It is not a Tab stop, so Tab does not stop twice per row.

The `wtm` commands print plain text and do the same work: `wtm list`,
`wtm add <branch>`, `wtm open <name>`, `wtm remove <name>` and
`wtm prune --merged --gone --dry-run`. With a name given, none of them opens
the interactive picker. `list`, `add`, `remove` and `prune` also take `--json`.
The [README](../README.md#commands) lists every command.

## Sidebar and repositories

The sidebar lists every repository you've opened in the app, sorted
alphabetically by name (case-insensitive, path as a tie-break), backed by a
registry at `~/.config/wtm/repos.json` (`src/registry.rs`). The CLI never
reads this file: it discovers a repository from the current directory or
`-C`. `last_opened` still picks the repo a fresh Dock/Spotlight window
opens. The sidebar sorts its own copy alphabetically so selecting a repo
does not jump it under the cursor. This is a convenience cache, not a source
of truth: worktrees are always discovered fresh from git's own registry, the
same way the CLI does it. A missing, corrupt, or unreadable registry file
just means an empty sidebar, never a startup failure.

A repository that no longer exists on disk (an unmounted drive, a deleted
directory) stays in the list, shown greyed out, rather than disappearing —
losing your list because a volume happened to be unplugged would be worse
than a stale entry. Right-click a sidebar entry for **Open**, **Reveal in
Finder**, **Copy Path**, or **Remove from Sidebar** — the last one only
forgets the registry entry; it never touches anything on disk. **Remove
Missing from Sidebar** (command palette, or the empty-space context menu)
forgets every greyed-out entry at once.

**Adding a repository** — the **+** beside Repositories, `⌘⇧O`, the
first screen's **Choose Folder…** button, and the menus open a native folder
picker that takes one or more folders. You can also drop folders on the window.

- A folder that is a repository, or is inside one, opens that repository.
- In any other folder the app looks for repositories up to four levels down.
  One repository opens. Several are listed, so you can pick the ones to add
  together. Hidden folders, `node_modules`, `target`, `Library` and symlinks
  are skipped, and so is the inside of a repository. The search runs in the
  background and reads at most 20,000 folders; the list says so when that
  limit cut it short.
- A folder with no repository reports that in the footer.

**One window.** Running `wtm` in another project, or opening the app again,
brings the window that is already open to the front and switches it to that
project. If the window was closed (on macOS the app keeps running), it opens
again. A dialog that was open for the previous project closes. On macOS the
folder arrives through `open -a WTM.app <folder>`. On Linux and Windows the
second process hands its folder to the first over a loopback port, protected
by a random token in `~/.config/wtm/gui-instance.json`, and exits
(`single_instance.rs`).

Opening the app without a folder falls back, in order: the current working
directory's repository (rarely meaningful for a Dock launch), then the last
repository that was open, recorded in `gui.json`.

**The macOS menu bar** has every command with its shortcut. **About wtm**
shows the version, and **Help** links to this guide, to the instructions for
installing the terminal command, and to **Report a Problem…**, which opens a
new GitHub issue with the version and system filled in. While no window is
open, About, Settings, and Add Repository open one first.

## Worktree list, status, and live refresh

The list loads in two passes, the same as the TUI: an immediate listing
without status so the window isn't blank, then a second pass with
dirty/ahead/behind/merged status computed in the background. A filesystem
watcher (`src/watcher.rs`) then keeps it current without a manual ⌘R: it
watches the repository's `.git` directory recursively (branch switches,
commits, worktree add/remove all touch something under there) plus each
worktree's own root directory non-recursively (so a worktree relocation or
its `.git` file/directory changing is caught, without recursing into
`node_modules` or build output and firing on every file a build touches).
Object-database writes, the reflog, and `*.lock` files are filtered out as
noise — they fire on nearly every git operation without changing anything
the app shows. A burst of filesystem events (a `git commit`, a `worktree
add`) is debounced into a single refresh. Nested edits inside a worktree
(for example `src/foo.rs`) are not watcher events, by design: recursing
into the working tree would watch `node_modules` and build output. Those
edits are picked up when the window becomes active again, or on ⌘R.

Watching can fail — a platform watch-descriptor limit, a permissions error —
and that's never surfaced as an error message: it just means live refresh is
unavailable for that repository and ⌘R keeps working normally.

**Status in words.** A row says "3 changed", "2 to push", "1 to pull",
"upstream gone", "merged" or "new", most urgent first
(`worktree_list::status_words`). A status that is not known yet says
"checking…". It is never called clean. The count of changed files is exact. It
comes from `WorktreeStatus::dirty_count`, which `wtm list --json` also has.

**Prune** at the foot of the list shows how many worktrees are finished: merged,
gone from the remote or missing, and with nothing that would be lost. Pressing
it opens the dialog with those already ticked. `⌘⇧P` opens the same dialog with
nothing ticked.

**Activity and sorting.** Each row also shows its last-commit age
(`data::worktree_activity`, loaded in the background after every listing
lands) on the right. A three-way control under the filter
— Name, Recent, Status — re-sorts the list (`worktree_list::sort_rows`)
the moment you click it, no reload needed; the main worktree is pinned
first in every mode, since it's the repo's anchor, not just another row
that happens to alphabetize or was touched first. Selection survives a
re-sort — it's tracked by the worktree's path rather than its row index, so
the worktree you had selected stays selected even though it moved. The
chosen sort mode is stored in `gui.json` and restored on the next launch.

**Fetch** (a toolbar button, `⌘⇧F`, and the empty-space context menu) runs
`git fetch --prune` against the repository's default remote — `origin` if
configured, otherwise whichever remote sorts first alphabetically — then
reloads the list. It exists because ahead/behind counts and "upstream gone"
detection are only ever as fresh as the last fetch anyone ran: without it,
the app could keep showing a worktree as 20 commits behind long after that
stopped being true, or miss that an upstream branch was deleted until
someone happened to fetch from a terminal. It shells out to the `git`
binary rather than going through `git2` directly, specifically so SSH
agents, keychains, and `credential.helper` keep working for whatever
transport the remote actually uses. It needs network access and uses
whatever git credentials are already configured for the repository — the
same as running `git fetch` yourself would. A second fetch can't start
while one is already running (the button and the menu item both show that
state); a failure leaves its message on screen instead of silently
reloading over it.

## Create, remove, and prune

**Create** (⌘N) is a two-phase dialog: fill in a branch name (with a
filtered picker of existing branches below it, showing which are already
checked out elsewhere, which exist only as a remote-tracking ref, or have
a gone upstream) and an optional base ref, then submit. Picking a
remote-only row fills the branch with the short name and the base with
the tracking ref (`origin/foo`), so the new worktree is created from that
tip rather than from the default base. Typing the name of a remote-only
branch and pressing Enter does the same. A line under the name says what
Create will do ("Starts from origin/foo and tracks it.", "New branch from
origin/main. Last fetch: 3 days ago.") next to a Fetch now button, or what
is wrong with the name, with a button that fixes it. The Base field doubles as a
searchable ref picker: typing (or just focusing the field) shows local
branches, remote-tracking branches, and
two marked entries — `current` (whatever the worktree you were looking at
has checked out) and `default` (the repo's configured `default_base`, or
the branch wtm falls back to, usually `origin/main`) — each labeled with what it is. `origin/main` and local `main` are
kept as separate, selectable entries rather than deduplicated into one
guess, since branching from one or the other is a real, different choice.
The field still accepts typed free text for a sha or a ref the picker
doesn't list; Escape closes the picker without closing the dialog underneath
it, and Enter picks whatever's highlighted or, if nothing matches, submits
exactly what you typed.

If the create fails, the form comes back with everything still filled in
and the reason above the buttons. Once submitted, the dialog
switches to a streaming progress log of the same setup automation
(`setup.commands`/`setup.copy`) the CLI runs, reported line-by-line as it
happens via `setup::run_streaming` (a second entry point into setup
alongside the CLI/TUI's `setup::run`, which inherits stdio instead of
capturing it — the app has no stdio to inherit into). A run-setup toggle is
disabled and explained, not hidden, when the repository has no setup
commands or copy entries configured. When the repository has git-ignored
`.env` files and configures no copies, a second toggle, off by default,
offers to copy them into this and every later worktree. The worktree is created and kept even
if a setup command fails; the log says which one and why.

**Remove** (⌘⌫ or Delete) confirms before doing anything, refuses on the
main worktree unconditionally, and requires the Force toggle before
losing uncommitted changes or commits that exist nowhere else. A "delete
branch too" toggle is disabled with a reason when the branch is in
`prune.protected_branches`. The footer then shows the deleted branch's commit
and the command that restores it, until you click it.

**Prune** (⌘⇧P) mirrors `wtm prune --merged --gone`: Merged and Gone toggles
recompute the candidate list live (the same selection logic as the CLI, so
the main worktree and protected branches are never candidates), a Force
toggle covers candidates whose work would be lost (without it, their rows say
why they are kept), and the footer reports counts removed/skipped/failed
honestly rather than claiming a uniform success. New branches, without commits
of their own, say `new` and are never candidates.

Selecting more than one row (see Multi-select below) and pressing ⌘⌫ opens a
bulk-remove confirmation instead of the single-target dialog, built from the
same safety-filtered candidate list the Prune dialog uses.

## The worktree's page

`⌘I` shows or hides it. It has three tabs: Overview, Files and Changes
(`⌘1`/`⌘2`/`⌘3`).

**Overview** starts with the worktree's state in sentences, most urgent first,
each with the button for what to do about it: Show Changes, Remove… or Prune….
Remove… is offered only when the worktree is merged or gone from the remote,
nothing is uncommitted, and no commit would be lost
(`detail_panel::notes`). Under it are the changed files, the recent commits, and
the branch: its HEAD, upstream and remote, with a drawing of how far it and its
remote have gone apart. It loads in the background per selection and is thrown
away if the selection moves on, so fast arrow-key presses never show another
worktree's page.

**In a narrow window** the page keeps the room it needs: 320px for Overview,
520px for Files and Changes. First the list narrows, from 304px to 264px, and
then the sidebar hides, below 1004px with Files or Changes open. It returns on
Overview or in a wider window. `⌘B` brings it back by switching to Overview.
The rule is `app::layout::panes`.

**Files** is a lazily-expanding tree of the worktree's working directory:
one directory level loads per click, gitignore-aware, so an unexpanded
`node_modules` costs exactly one row instead of a walk of its contents.
Clicking a file shows its diff (if any) in a column beside the tree.

**Changes** renders every uncommitted file's diff for the worktree in one
scrolling column, inline, with line-number gutters — the same unified-diff
shape `git diff` output uses, drawn directly instead of shelling out to a
pager. A binary file, or a diff past the data layer's 2000-line-per-file
cap, says so explicitly rather than rendering empty or silently truncated.
Both tabs load through the same generation-counter discipline the Details
tab already used, so a slow listing for a worktree you've since navigated
away from can't overwrite what's currently on screen.

## Run a command in a worktree

`⌘E`, or "Run Command…" from a worktree's context menu, opens a dialog to
run an arbitrary shell command inside that worktree — the same thing the
TUI's `x` binding already did, now reachable from the app. Submitting
switches the form to a live view streaming the command's output as it
runs, the same background-task-plus-channel-plus-foreground-drain-loop
shape the create dialog's setup-command streaming already uses. A
non-zero exit is shown as a completed run with its exit code, not an
error — seeing a command fail is often the point of running it. Recently
run commands are offered as one-click suggestions the next time you open
the dialog for that repository, filtered as you type.

Closing the dialog does **not** stop the command: it keeps running to
completion on its own background thread regardless of whether the dialog
is still open to show its output, exactly like a create dialog's setup
commands do if that dialog is closed mid-run. The dialog's footer says so
while a command is in flight, so it's never a silent surprise. If the
whole app quits while a command is still running, it isn't killed either —
there is no kill/terminate API for it — so it's orphaned and keeps running
until it exits on its own.

Recent-command suggestions are keyed by repository, stored in `gui.json`,
and restored on the next launch. At most 20 commands are kept per
repository. They can include secrets you typed; clear them by editing
`gui.json` if you need to.

## Open in Editor

⏎, a double-click, the button on the page and the row menu all open the
worktree in your editor. When no editor is set, the app asks: it lists the
editors it finds on the computer and takes any other command. It then opens
the worktree and remembers the answer.

The first of these that is set wins:

1. The choice made in the app, in that dialog or in Settings. It is stored in
   `gui.json` and applies to the app only.
2. `editor` in the wtm config (`.worktree.local.toml`, then the global
   `config.toml`).
3. `$VISUAL`, then `$EDITOR`.

The app's own choice comes first so that changing it in Settings always has an
effect. The CLI and the TUI never read it. The app also asks when the editor
that is set cannot start, or needs a terminal window (`vim`, `nano`), which
the app does not have.

How the app finds editors (`src/editors.rs`):

- **macOS:** by bundle identifier through Launch Services, so an editor counts
  wherever it is installed and without its `code`-style command.
- **Linux:** by program name on your shell's `PATH`, then JetBrains Toolbox
  scripts, Snap and Flatpak.
- **Windows:** in the usual install folders, then on `PATH`, then JetBrains
  Toolbox scripts.

## Your shell's environment

The Dock, Spotlight and most Linux app menus start programs with a short
`PATH`, without Homebrew, nvm or anything else your shell startup files add.
So at launch the app starts your login shell (`$SHELL`) once, in the
background, and reads its environment (`src/shell_env.rs`). Setup commands,
Run Command, the editor, the terminal, and git with its hooks and credential
helpers all get it.

- It reads what an interactive login shell reads (`-l -i`), such as
  `.zprofile` and `.zshrc`, or fish's `config.fish`. Text printed by those
  files is ignored.
- A command that you start before the shell is done waits for it. After 10
  seconds the app stops the shell, says so in the footer, and uses the
  environment it was started with.
- The values stay in memory. They are never logged or written to disk.
- Changed a startup file? Restart the app.
- To skip slow or interactive parts of a startup file, test for
  `$WTM_RESOLVING_ENVIRONMENT`, which is set only during this step.

The app does not do this on Windows, where apps already get your full
environment, or on macOS when you start it with `wtm app` from a terminal,
which passes that terminal's environment on.

## Open on Remote

"Open on Remote…", from a worktree's context menu or the command palette,
resolves the worktree's branch to its remote host and opens it in the
system browser, from either an SSH or an HTTPS remote URL. GitHub and
GitLab links land on `/tree/<branch>`, Bitbucket on `/src/<branch>`; any
other host still resolves to a working link to the repository itself,
just not a branch-scoped one. It's disabled, with the reason in place of
a shortcut, when there's nothing to open: a detached HEAD has no branch,
or the branch's remote (its own upstream, falling back to `origin`) has
no URL git recognizes. There's no fixed keyboard shortcut for it, since
which worktree it would act on depends on the current selection — it's
reachable from the palette and every row's context menu either way.

## Remote hosts

The sidebar's **Hosts** section lists machines the app reaches over SSH.
It shows the same `hosts.json` that `wtm host` reads and writes
(`src/remote.rs`), so a host added in either place shows up in both.

**Adding a host.** **Add Host…** (the **+** beside Hosts, or in the command
palette) asks for three things:

- **Name.** A label with no spaces.
- **SSH destination.** An `~/.ssh/config` alias, `user@host`, or
  `ssh://user@host:port`.
- **Roots.** Comma-separated directories to search. Empty means the
  remote home directory.

wtm runs the system `ssh` with `BatchMode=yes`, so it never asks for a
password. It also clears any port forwards from your ssh config for these
calls, so a host whose config forwards a port still scans while another
session holds that port. Key or agent login must work, and the host key must already be
in `known_hosts`: `ssh <destination>` must connect without asking for
anything. Adding the host tests this right away. A host that can't connect
yet stays saved.

**The host view.** Selecting a host closes the open repository and shows
the host in place of the worktree list. Nothing else stays live: no
watcher, no page, and no ssh call when the window gets focus.
The app never connects at launch either. A scan is one `ssh <destination>
sh -s` call. It pipes a POSIX shell script that runs `git` and `du` on the
host and prints records for the app to parse, so nothing is installed
there. The scan runs in two passes:

1. List the repositories and their worktree status. This takes a few
   seconds on a real host.
2. Add the `du` sizes. This can take tens of seconds.

A rescan keeps the previous sizes on screen until new ones arrive, so the
order does not jump. Repositories are sorted by total size, biggest
first. Inside each one, the main worktree comes first and the linked
worktrees follow by size. A main worktree's size includes `.git` but not
linked worktrees nested inside it, such as `.claude/worktrees/*`. Status
marks and words mean the same as in the local list. One difference: `default_base`
is not read from the host, so merged is checked against `origin/HEAD`,
`origin/main`, `origin/master`, then `HEAD`. Protected branches come from
your global config merged with each repository's `.worktree.toml` and
`.worktree.local.toml` on the host. If one of those files hides them behind
a mistake, the repository is still listed, but Remove and Clean Up stop and
name the line. ⌘R and the **Rescan** button
scan again. A failed scan shows ssh's own message, the next step to fix it,
and a **Retry** button.

**Freeing space.** Two actions remove worktrees. Both run on the
background executor, and both end with one confirmation that lists every
worktree, how much space it frees, and a **Force** toggle when any
worktree has uncommitted changes or commits that exist nowhere else:

- **Remove.** Click rows to select them, then press ⌘⌫ or use the
  selection bar. The main worktree cannot be selected, and protected
  branches are skipped. Branches are kept.
- **Clean Up.** This button is on each repository that has linked
  worktrees. It selects what `wtm prune --merged --gone` would, so a
  detached worktree is included only when its commit is merged. It
  deletes the branches of merged and upstream-gone worktrees.

Removal always goes through `git worktree remove` and then
`git worktree prune`. Without Force, git refuses a dirty worktree, and a
worktree whose commits exist nowhere else is kept. A
worktree the scan saw as missing is forced only if it is still gone, and a
branch is deleted only if it still points at the scanned commit. A second
removal on a host cannot start while one is still running there, even
after you leave the host and come back. The
footer then reports it as a failure, together with how many worktrees
were removed and about how much space was freed.

**Host context menu.** Right-click a host for **Rescan**, **Copy
Destination**, or **Forget Host**. Right-clicking does not select the
host. Forget only removes the saved entry and never touches the host.

<p align="center">
  <img src="../assets/app-hosts-cleanup.png" alt="The Clean Up confirmation over a host's repository list: three merged or detached worktrees to remove, a warning that one has uncommitted changes with a Force toggle, and a line saying it frees about 395 MB" width="840">
</p>

## Command palette

⌘K opens a fuzzy-search overlay over both the open repository's worktrees
and the app's own actions (New Worktree, Remove Worktree, Prune, Reload,
Open in Editor/Terminal, Reveal in Finder, Copy Path, Toggle Sidebar/Detail
Panel, Settings, Fetch, Add Repository, Remove Missing from Sidebar, Detail
Panel: Details/Files/Changes Tab, Run Command, Open on Remote, Copy Setup
for a Teammate, which copies the same text as `wtm share`). The scorer
favors matches at word boundaries — the start of the string, or right after
`/`, `-`, `_`, `.`, a space, or a lowercase-to-uppercase transition — so a
query like `mwg` lands on the initials of `migrate`/`wtm`/`gpui` in a branch
like `migrate-wtm-to-gpui-app` rather than on some earlier, less meaningful
triple of letters. Plain Enter (or a plain click) selects a worktree result
and closes the palette; ⌘+Enter (or a ⌘-click) additionally opens it in your
editor. Command results ignore that modifier — there's no "jump vs. open"
distinction for running a command.

## Filtering and multi-select

⌘F focuses a type-to-filter field above the list; it narrows which rows are
visible without re-ordering them (the list's "main first" order is part of
what makes it scannable). Arrow keys move through whatever's currently
visible.

Shift-click selects every visible row between the anchor and the clicked
row; ⌘-click toggles one row in or out of the selection and moves the anchor
to it, the same "last-touched row is the anchor" convention Finder uses. A
checkbox takes the place of a row's mark while the pointer is over the row, and
on every row once two or more are selected. An "N selected" bar with Clear and
Remove… then takes the place of Prune at the foot of the list, so no row moves
under the pointer. Remove… does what ⌘⌫ does.

When no dialog, overlay, or menu is open, Escape's last resort — instead of
doing nothing — is to collapse a multi-selection back to its anchor row;
that's the one thing Escape falls through to, since it's non-destructive,
consistent with Escape never falling through to anything that isn't.

## Keyboard navigation

Tab moves focus through the app's interactive controls — buttons, rows,
action rows, toolbar buttons, segmented controls — with a visible focus
ring (`ui::focus_ring`: a 2px border in the theme's accent color). It shows
while you use the keyboard, not after a mouse click. Whether a component
registers as a Tab stop at all is a single `Theme::tab_stops` flag threaded
through `ui.rs`'s component layer, rather than something decided
separately at each of its call sites.

**Dialogs trap Tab.** When a dialog, the settings sheet, the command
palette, or a context menu is open, `app::WtmApp::render` paints the
background shell (sidebar, toolbar, worktree list, page, footer)
from a *copy* of `Theme` with `tab_stops` forced to `false`, so none of it
is reachable by Tab while it's covered. The same panes are hidden from screen
readers for as long (`ui::region`). They stay focusable, so the focus can
return to the control that opened the dialog. That flag is what actually
keeps Tab inside the overlay. The overlay's own content always renders from
its own live `Theme::of(cx)`, never the flipped copy, so it keeps normal tab
stops throughout.

## Context menus

Every right-click menu shows each item's keyboard shortcut alongside its
label — that's how a shortcut gets learned rather than looked up in this
document.

Right-clicking a worktree row selects it (unless a multi-selection is
already active, in which case the row is only described, not folded into
it) and opens Open in Editor (⏎), Run Command… (⌘E), Open in Terminal
(⌘⇧T), Open on Remote… (disabled with a reason instead of missing when
there's nothing to open — see above), Reveal in Finder (⌘⇧R), Copy Path
(⌘C), a selection toggle labeled Select/Add to Selection/Remove from
Selection depending on the row's current state, and Remove… (⌘⌫) —
disabled, with "main worktree" in its shortcut slot, on the main worktree.

Right-clicking the list's own empty space (not a row) opens New Worktree
(⌘N), Fetch (⌘⇧F) — disabled with "fetching…" while one is already running,
same as the toolbar button — Prune… (⌘⇧P), and Reload (⌘R) — shown but
disabled when no repository is open, rather than hidden, so an empty
window's right-click never looks broken — plus Add Repository… (⌘⇧O) and
Remove Missing from Sidebar, which work either way.

Right-clicking a sidebar repository opens it and offers Open, Reveal in
Finder, Copy Path, and Remove from Sidebar — the last one only forgets the
registry entry, the same guarantee as the sidebar's own row menu above.

## Settings

⌘, opens the settings. They are on four pages: General (version, appearance,
motion), Editor and Terminal, Repository (the configuration that applies to the
open one) and Shortcuts.

- **Version** — the installed version, and a "New version available" line
  with a **Get It** button that opens the releases page. Opening Settings
  looks for a new version at most once a day; see
  [New versions](../README.md#new-versions) for how to turn that off.
- **Appearance** — System, Light, or Dark, persisted and applied
  immediately. Forcing Light or Dark survives a live OS appearance change;
  System keeps following it.
- **Reduce motion** — sits right below Appearance, since it's the other
  setting that changes how the app looks rather than what it does. A single
  toggle, persisted the same way (`prefs.reduce_motion`, applied
  immediately and again at the next launch), that turns off the app's
  animation catalog for anyone who finds motion distracting or has a system
  preference for it.
- **Open in Editor uses** — the editors found on this computer, plus a field
  for any other command. The first row uses the wtm config or `$EDITOR`, and
  shows what that is. See [Open in Editor](#open-in-editor) for which setting
  wins.
- **Terminal app** — a text field stored in `gui.json`. Empty means
  `$WTM_TERMINAL`, then the platform default (`Terminal` on macOS; the
  fallback list under [Platform support](#platform-support) on Linux and
  Windows).
  On macOS type an app name (`iTerm`). On Linux and Windows type a binary on
  `PATH` (on Windows, `wt`, `pwsh`, `wezterm`, `alacritty` and `git-bash` get
  the right working-directory flag).
- **Effective repository configuration** — a read-only view of `wtm`'s own
  layered TOML config as it applies to the open repository (path template,
  default base, editor, protected branches, setup commands/copy entries).
  Both the global config and the repo config are optional and typically
  don't exist on a fresh install, so each path is shown home-relative, with a
  "Not created" note when the file is absent, next to a **Reveal** button —
  labeled "Reveal Folder" instead of "Reveal" when the file itself isn't
  there, since Reveal in Finder's own missing-path fallback would land on
  the containing folder, not a file that doesn't exist. This is
  deliberately not editable here: it's the CLI's config, potentially
  checked into the repository, and the app must never rewrite it. An entry
  wtm had to skip is listed here with its file and line. While that entry
  may hide the protected branches, Remove and Prune stay blocked.
- **Keyboard Shortcuts** — generated from the same table `main.rs` uses to
  register the real key bindings (`cx.bind_keys`), so this list is
  structurally unable to drift from what's actually bound. See the
  [README](../README.md#app) for that table.

## Where its state lives

Three files, next to the CLI's own `~/.config/wtm/config.toml` (same
`$WTM_CONFIG_DIR`/`$XDG_CONFIG_HOME` overrides):

- `~/.config/wtm/repos.json` — the sidebar registry (`src/registry.rs`):
  each entry's path, display name, and last-opened timestamp.
- `~/.config/wtm/gui.json` — GUI-local preferences (`src/prefs.rs`):
  appearance, `editor`, `terminal`, reduce-motion, sort mode, recent commands,
  sidebar/detail-panel visibility, window frame, and last-opened
  repository path.
- `~/.config/wtm/hosts.json` — saved remote hosts (`src/remote.rs`): each
  host's name, SSH destination, and roots. `wtm host` shares this file.

All three use the same persistence pattern: an atomic write (temp file, then
rename) and a schema version, so a crash mid-write can't truncate the file
and a file from a newer build of the app is ignored wholesale rather than
partially trusted. The CLI does not read `repos.json` or `gui.json`; they
exist only for the app's own sidebar and window state.

## Testing

`cargo test -p wtm-gui` runs a headless integration suite alongside the
crate's unit tests, driving the real app through `TestAppContext`
(simulated keystrokes and clicks against a real temporary git repository)
rather than launching it by hand or relying on screen capture, neither of
which has been reliable in this environment. It asserts against git's own
state, not just the absence of a panic: creating a worktree checks it shows
up in `git worktree list`, removing one checks it leaves disk, removing the
main worktree checks it's refused. Coverage includes startup, create
(including the base-ref picker), remove, prune, multi-select (both
shift/⌘-click and the bulk-remove path), filtering, the command palette, the
page's Files and Changes tabs, adding a repository, sort-mode changes
(including that selection survives a re-sort by path, not index), Fetch
(its in-flight guard and a failure when offline), the Run Command dialog
(a successful run, a failing one presented as a completed run rather than
an error, and recent-command suggestions), remote hosts (adding one,
scanning it, removing and cleaning up its worktrees, switching between a
host and a repository, and an ssh failure, with `$WTM_SSH` pointing at a
script that runs the host script locally), and Escape's layered
close/collapse behavior.

On Apple silicon these tests run on `crates/wtm-coffee`, without a window.
`cargo test -p wtm-coffee --features test-support` adds a hidden window that
Coffee really draws: layout, clicks, typing, scrolling and drags.

`accessibility_tests.rs` checks what a screen reader gets: it presses Tab
through every screen and dialog and reads the accessibility tree. Every other
test runs with accessibility on too, so two elements with the same id, or a
focus that cannot be reported, fail wherever they appear. A control without a
role and a name panics in debug builds (`ui::Press::on_press`), and clippy
rejects a plain `on_click`.

Two things are deliberately not covered, and the suite says so rather than
faking it:

- **The filesystem watcher.** It's driven by real, non-deterministic OS
  filesystem events, which the headless dispatcher can't make reproducible —
  and starting a real one inside a test would block the dispatcher's single
  cooperative thread forever, since its consumer blocks on a channel `recv()`
  that's only ever safe on the real app's dedicated background thread. Tests
  disable the watcher and instead trigger the same `reload` it would
  eventually cause directly (⌘R, or a create/remove/prune completing).
- **The native folder picker** behind "Add Repository". GPUI's
  `TestPlatform` has no way to simulate the open/choose-existing dialog
  `cx.prompt_for_paths` calls — it's `unimplemented!()` and panics if
  invoked. What happens once folders come back is still tested directly,
  from `open_folders`; only the picker call and the drop itself are untested.

## Platform support

**macOS.** The release build (`WTM-macOS.zip`, attached to GitHub Releases
by `.github/workflows/release-app.yml`) runs on Apple silicon with macOS 14 or
later, and on Intel with macOS 12 or later. It is
signed with a Developer ID and notarized by Apple. A bundle you build yourself
with `scripts/bundle-mac.sh` is ad-hoc signed by default.

The two halves are drawn by different engines. On Apple silicon it is
[Coffee](https://instant.coffee), which draws with Metal and gives text fields
the system's editing keys and undo. Coffee does not run on Intel, so there, as
on Linux and Windows, it is GPUI. The screens are the same code:
`crates/wtm-coffee` has the part of GPUI's API that the app uses and draws it
with Coffee, and `main.rs` gives the one or the other the name `gpui`. A change
to a screen therefore reaches every system. A GPUI feature that the app has not
used before must first be added to `wtm-coffee`; the compiler says so.

**Linux.** `wtm-gui` also builds and runs on Linux, against both X11 and
Wayland sessions through GPUI's Linux backend, for `x86_64` and `aarch64`.
The CI gate for `crates/wtm-gui` (`.github/workflows/ci.yml`'s `gui` job) is
a matrix over `macos-latest`, `ubuntu-latest` and `windows-latest`, so every
push and PR exercises all three platforms equally, not just macOS.

**Installing it.** Two artifacts, both attached to GitHub Releases by
`.github/workflows/release-app.yml`, built natively on Ubuntu 22.04 (x86_64
and aarch64). They need glibc 2.35 or later:

- `WTM-linux-<arch>.tar.xz` — a self-contained tarball built by
  `scripts/package-linux.sh` (see [`scripts/README.md`](../scripts/README.md)):
  the `wtm-gui` binary, a `.desktop` entry, a hicolor icon set, and an
  `install.sh` that copies all three into `~/.local` (or `/usr/local` with
  `--system`) and refreshes the desktop/icon caches.
- `WTM-linux-<arch>.deb` — built by `cargo deb -p wtm-gui`, driven by the
  `[package.metadata.deb]` table in `crates/wtm-gui/Cargo.toml`, not by
  `scripts/package-linux.sh` (that script only produces the tarball).

**Runtime dependencies.** On top of base libraries essentially every
Debian/Ubuntu desktop already has (`libc6`, `libgcc-s1`, `zlib1g`,
`libxcb1`, `libxkbcommon0`, `libxkbcommon-x11-0`), the app needs
`libvulkan1` and `libwayland-client0`. Both are `dlopen`ed at startup
instead of being linked, so they leave no trace in `ldd`'s output and
`cargo-deb`'s automatic `$auto` dependency detection can't see them either —
they're added to the `.deb`'s `depends` field by hand instead. `libvulkan1`
matters most: GPUI's Linux backend renders through Vulkan (there is no
Metal-equivalent fallback), so without it the app cannot open a window at
all — it just fails to start, rather than starting and looking broken.
`libwayland-client0` is only touched under a Wayland session; an X11 session
never loads it.

**Desktop integrations** are native Linux mechanisms, not macOS behavior
papered over:

- **Reveal in Finder** (`data::reveal_in_finder`) calls the freedesktop
  `org.freedesktop.FileManager1.ShowItems` D-Bus method — implemented by
  GNOME Files/Nautilus, Dolphin, and most other file managers — so the
  target itself ends up selected, not just its containing folder. If
  nothing answers that call (no D-Bus, no file manager registered,
  `dbus-send` not installed), it falls back to `xdg-open`ing the containing
  directory instead, same as on any system without a compliant file
  manager.
- **Open in Terminal** (`data::open_in_terminal`) honors the Settings
  sheet's "Terminal app" field first, then `$WTM_TERMINAL`, then the
  platform default — a bare name resolved on `$PATH`, or a full path —
  then tries, in order, `x-terminal-emulator`, `gnome-terminal`, `konsole`,
  `alacritty`, `kitty`, `wezterm`, `foot`, `xterm`, launching the first one
  found. Each is spawned with whatever working-directory flag it actually
  supports (`--workdir` for konsole, `--working-directory` for alacritty
  and gnome-terminal, `start --cwd` for wezterm, and so on); xterm and
  `x-terminal-emulator` have no such flag and rely on inheriting the
  spawning process's working directory instead. The Settings sheet's
  editable "Terminal app" field takes the same precedence here as on
  macOS.
- **Copy Path** (`data::copy_to_clipboard`) uses whichever of `wl-copy`,
  `xclip -selection clipboard`, or `xsel -ib` is installed, tried in that
  order.

**Windows (`x86_64`).** The release zip `wtm-gui-<version>-x86_64-windows.zip`
is built by `.github/workflows/release-app.yml` on `windows-latest`, by
`scripts/package-windows.ps1`. It holds `wtm-gui.exe`, both licence files and
`install.ps1`. `install.ps1` copies the exe to `%LOCALAPPDATA%\Programs\wtm`,
where `wtm app` looks for it, and adds a "wtm" Start menu shortcut. It needs
no administrator rights. The build is not code-signed, so SmartScreen may warn.

Its desktop integrations use Windows mechanisms:

- **Reveal in Explorer** runs `explorer.exe /select,"<path>"`, so the target
  itself is selected.
- **Open in Terminal** tries the Settings sheet's "Terminal app", then
  `$WTM_TERMINAL`, then the first of `wt`, `pwsh`, `powershell` and `cmd` on
  `PATH`. The console shells open in a new console window.
- **Open a branch on its remote** opens the URL with the default browser
  (`rundll32.exe url.dll,FileProtocolHandler <url>`).
- **Copy Path** uses the Win32 clipboard, through the same `wtm::clipboard`
  module the CLI uses.

Git work runs through the same shared code as the CLI. Status and worktree
creation use libgit2 and `git`, not the native fast path, so they are slower
there (see [Windows](../README.md#windows) in the README). Remote hosts need
the Windows OpenSSH client; each operation opens its own connection.

**State** lives in exactly the same place as on macOS — see
[Where its state lives](#where-its-state-lives) above — because the
underlying config-directory resolution (`$WTM_CONFIG_DIR`, then
`$XDG_CONFIG_HOME/wtm`, then `~/.config/wtm`) was already
platform-independent before Linux support existed; nothing about `repos.json`
or `gui.json` had to change to work there.

**Honesty check.** The Linux build is verified in CI — `cargo build`,
`cargo test -p wtm-gui`, and `cargo clippy -p wtm-gui` all run on
`ubuntu-latest`, and the release tarball and `.deb` are
built, installed, and inspected (`dpkg -i`, `dpkg -c`,
`desktop-file-validate`, running `install.sh`) inside a headless container —
but nobody on the maintaining side has run the app on a real Linux desktop
session yet. Treat it as unverified beyond "it builds, tests, and lints
cleanly" until that changes.

**Windows, honesty check.** The `gui` job builds, lints and tests the app on
`windows-latest`, and the release zip is built there. Nobody on the
maintaining side has run the app on a Windows desktop yet, and the build is
not code-signed. Treat it the same way as Linux: verified to build and test
in CI, not yet exercised by hand.
