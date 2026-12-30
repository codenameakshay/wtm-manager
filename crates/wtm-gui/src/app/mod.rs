//! The root view: a title bar that clears the traffic lights, a repository
//! sidebar, and the worktree list. Owns no git logic itself — it holds UI
//! state, dispatches work to [`crate::data`] on the background executor,
//! and applies results back on the foreground.
//!
//! This file is the table of contents: the `WtmApp` struct, its
//! constructor, and the `Render`/`Focusable` impls that assemble a frame
//! out of its sibling modules, each split by concern rather than by dialog
//! or widget. `MenuTarget`, `StatusMessage`, and `BulkRemoveState` stay
//! here because they're named in this struct's own fields; `set_status`,
//! `overlay_open`, and `render_modal_backdrop` stay here because nearly
//! every submodule calls them.

#[cfg(test)]
mod accessibility_tests;
mod add_repositories;
mod chrome;
#[cfg(test)]
mod cleanup_tests;
mod commands;
#[cfg(test)]
mod config_sharing_tests;
mod dialog_actions;
mod dialog_forms;
mod editor;
mod hosts;
#[cfg(test)]
mod integration_tests;
mod layout;
mod loading;
#[cfg(test)]
mod open_folders_tests;
mod selection;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    actions, deferred, div, px, uniform_list, AnyElement, App, ClickEvent, Context, Decorations,
    Div, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point,
    Role, ScrollHandle, ScrollStrategy, SharedString, Stateful, Subscription, Task,
    UniformListScrollHandle, Window, WindowAppearance,
};
use wtm::commands::prune::{PruneCandidate, PruneReport};
use wtm::commands::remove::{DeletedBranch, Removed};
use wtm::model::WorktreeInfo;
use wtm::registry::{self, RepoEntry};
use wtm::remote::{self, Host};
use wtm::setup::SetupEvent;
use wtm::worktree::WorktreeDetails;

use crate::assets::icons;
use crate::context_menu::{ContextMenu, MenuItem};
use crate::data::{self, OpenRepo};
use crate::detail_panel::{self, DetailTab};
use crate::dialogs::{
    self, CreatePhase, CreateState, Dialog, NameNote, ProgressState, PruneState, RemoveState,
    StreamMsg,
};
use crate::diff_view::{self, ChangesState};
use crate::editors::Editor;
use crate::file_browser::{self, FileBrowserState, SelectedFileDiff};
use crate::menus;
use crate::motion;
use crate::palette::{self, PaletteState};
use crate::prefs::{self, Appearance, Prefs};
use crate::run_panel::{self, RunCommandState};
use crate::settings;
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{self, Theme};
use crate::ui::{self, ButtonVariant, Press as _};
use crate::watcher::{RepoWatcher, WatchEvent, WatchTarget};
use crate::window_frame;
use crate::worktree_list::{self, SortMode};
use commands::KEYBOARD_MENU_POSITION;
use editor::EditorPrompt;
use hosts::{CachedHostScan, HostDialog, HostView};
use loading::DetailLruCache;

pub(crate) use add_repositories::AddRepositoriesState;

actions!(
    wtm,
    [
        /// Reload the active repository's worktrees.
        Reload,
        /// Open the selected worktree in the configured editor.
        OpenSelected,
        /// Move the selection down one row.
        SelectNext,
        /// Move the selection up one row.
        SelectPrev,
        /// Show or hide the repository sidebar.
        ToggleSidebar,
        /// Open the create-worktree dialog.
        NewWorktree,
        /// Open the remove-worktree confirmation for the selected row.
        RemoveSelected,
        /// Open the prune dialog.
        PruneRepo,
        /// Copy the selected worktree's path to the clipboard.
        CopyPath,
        /// Open the selected worktree in a terminal.
        OpenInTerminal,
        /// Reveal the selected worktree in Finder.
        RevealInFinder,
        /// Close whichever dialog is open; does nothing otherwise — Escape
        /// must never fall through to a destructive action.
        CloseDialog,
        /// Show or hide the detail panel for the selected worktree.
        ToggleDetailPanel,
        /// Open the settings sheet.
        OpenSettings,
        /// Open the command palette.
        OpenPalette,
        /// Focus the worktree-list filter field.
        FocusFilter,
        /// Open a native folder picker and add the repositories in the chosen
        /// folders to the sidebar.
        AddRepository,
        /// Open the Add Host form.
        AddHost,
        /// Forget sidebar repositories whose folder is gone.
        RemoveMissingRepositories,
        /// Open the selected worktree's branch on its remote host.
        OpenOnRemote,
        /// Show the detail panel's Details tab.
        ShowDetailsTab,
        /// Show the detail panel's Files tab (the worktree file browser).
        ShowFilesTab,
        /// Show the detail panel's Changes tab (every uncommitted diff).
        ShowChangesTab,
        /// Fetch the active repository's default remote (`git fetch
        /// --prune`), refreshing ahead/behind counts and "upstream gone"
        /// detection.
        FetchRemote,
        /// Open the "Run Command" dialog for the selected worktree.
        RunCommand,
        /// Move keyboard focus to the next Tab stop. gpui-0.2.2 ships the
        /// tab-stop machinery (`Window::focus_next`, `elements/div.rs`'s
        /// `tab_stop`/`tab_index`/`tab_group`) but binds no key to it — see
        /// `main.rs`'s `key_bindings!` entry for this action.
        FocusNext,
        /// Move keyboard focus to the previous Tab stop — the Shift-Tab
        /// counterpart to [`FocusNext`].
        FocusPrev,
        /// Open the context menu of the focused sidebar row, or else of the
        /// selected worktree. Same menu as a right-click.
        ShowContextMenu,
    ]
);

/// What a right-click context menu was opened for — a worktree row or a
/// sidebar repository row. One `ContextMenu` instance serves both, since at
/// most one may be open at a time, the same reasoning [`Dialog`] uses to be
/// an enum rather than three independent `Option`s.
#[derive(Clone)]
enum MenuTarget {
    Worktree(PathBuf),
    Repo(PathBuf),
    /// A sidebar host row, by name.
    Host(String),
    /// Right-clicked the list's own background rather than a row — see
    /// `commands::open_empty_space_context_menu`.
    EmptySpace,
}

/// A transient message shown in the status line.
struct StatusMessage {
    text: String,
    error: bool,
    /// Shown in full, and until it is clicked or replaced: it says how to
    /// restore something.
    keep: bool,
}

/// State for the bulk-remove confirmation shown when Remove is invoked
/// with more than one row selected. `Dialog::Remove` holds exactly one
/// [`WorktreeInfo`], so this lives beside `self.dialog` (mutually exclusive
/// with it) and reuses the dialogs' row/toggle rendering.
///
/// `candidates` comes from `data::selection_candidates`, which applies the
/// same never-main, never-protected filter as `wtm prune`.
struct BulkRemoveState {
    candidates: Vec<PruneCandidate>,
    force: bool,
    busy: bool,
    /// Candidates dealt with so far while `busy`, for the "n of N" line.
    done: usize,
    error: Option<String>,
}

pub struct WtmApp {
    /// Repositories in the sidebar, alphabetical by name (see
    /// `sidebar_sorted`) — a stable order that does not reshuffle when a
    /// repo is opened, unlike `Registry::entries()`'s own
    /// most-recently-opened-first order, which is what the CLI still uses.
    repos: Vec<RepoEntry>,
    /// Subset of `repos` whose folder was missing on disk at the last
    /// background probe — read in `render_repo_row` so rendering never runs
    /// `Path::is_dir()` (`stat()`) per sidebar row per frame.
    missing_repos: HashSet<PathBuf>,
    /// Generation guard for background `refresh_missing_repos` probes so a
    /// slower probe never overwrites a newer one.
    missing_repos_generation: u64,
    /// The repository currently shown, if any.
    active: Option<OpenRepo>,
    /// Worktrees of the active repository, in listing order (main first).
    rows: Vec<WorktreeInfo>,
    /// Monotonic counter bumped whenever `rows` changes (loaded, cleared, or
    /// re-sorted), used to invalidate cached palette results and list filters.
    rows_version: u64,
    /// Cached indices into `rows` matching `filter_input`, refreshed whenever
    /// `rows` or the filter query changes — read in O(1) by `render_list`,
    /// `uniform_list`, and arrow-key navigation instead of re-filtering twice
    /// per frame.
    visible_rows: Vec<usize>,
    /// Cached default prunable count for the toolbar's `Prune… (N)` button,
    /// recomputed only when `rows` or `active` changes instead of cloning
    /// `WorktreeInfo`s into a `Vec<PruneCandidate>` on every frame.
    cached_prunable_count: usize,
    /// Index into `rows`, kept in range whenever rows change.
    selected: Option<usize>,
    /// True until a listing carrying status fields has arrived, so the status
    /// pills can show "unknown" instead of implying "clean".
    awaiting_status: bool,
    status: Option<StatusMessage>,
    /// How `rows` is ordered — see [`SortMode`]. Persisted in `Prefs`.
    sort_mode: SortMode,
    /// HEAD commit unix-time per worktree path, for `Recent`-mode sorting
    /// and each row's age display — loaded in the background after every
    /// listing lands (see `loading::spawn_activity_load`), guarded by
    /// `generation` the same way `rows` itself is. A worktree missing from
    /// this map (still loading, or no resolvable HEAD) shows no age rather
    /// than a guess — see `worktree_list::render_row`.
    activity: HashMap<PathBuf, i64>,
    /// A `git fetch` is currently running — the in-flight guard `FetchRemote`
    /// checks before starting another one, since a second concurrent fetch
    /// against the same repository is at best wasted work. Cleared in
    /// `apply_fetch_result` regardless of outcome.
    fetching: bool,
    sidebar_visible: bool,
    /// Bumped on every load so a slow response for a repository the user has
    /// already navigated away from is discarded instead of overwriting the
    /// current listing.
    generation: u64,
    /// Dedicated staleness counter for async `open_repo` calls (`select_repo`,
    /// `open_folders`), kept separate from listing `generation` so a failed
    /// open never orphans an in-flight listing for the active repo and a
    /// watcher/⌘R reload never silently drops a pending repo click.
    open_generation: u64,
    loading: bool,
    focus_handle: FocusHandle,
    /// Where focus lands when a confirmation dialog with no text field
    /// opens (Remove, Prune, and the bulk-remove confirmation): the Cancel
    /// button in each — the safe action, never the destructive one. One
    /// shared handle rather than a field on each of `RemoveState`/
    /// `PruneState`/`BulkRemoveState`: `overlay_open` already guarantees at
    /// most one of those is ever showing, so there is never a collision,
    /// and keeping it here means `dialogs.rs`'s state constructors (and
    /// their existing plain, `cx`-free unit tests) don't need to grow a
    /// `Context<WtmApp>` parameter just to mint a `FocusHandle`.
    dialog_safe_focus: FocusHandle,
    /// Tracked by the card of a dialog that has no better place for the
    /// focus: Settings, the editor question, and running commands. Not a Tab
    /// stop, so Tab goes on to the first control in the card.
    dialog_focus: FocusHandle,
    /// Where the keyboard was when an overlay opened, to return to it.
    focus_before_overlay: Option<FocusHandle>,
    /// The one modal dialog that may be open at a time — see
    /// [`crate::dialogs::Dialog`].
    dialog: Option<Dialog>,
    /// Branch name to select once the next listing lands. Set right after a
    /// create succeeds so the worktree the user just made is what ends up
    /// selected, rather than whatever was selected beforehand.
    pending_select: Option<String>,
    /// Live filesystem watch on the active repository, retargeted by
    /// [`WtmApp::sync_watcher`] whenever the repository or its worktree set
    /// changes. `None` both before a repository is open and when watching
    /// failed to start — either way, manual ⌘R keeps working.
    watcher: Option<RepoWatcher>,
    /// The active watcher target, so `sync_watcher` can tell "nothing changed"
    /// from "retarget needed" without recreating OS watch descriptors on every
    /// reload.
    watched: Option<WatchTarget>,
    /// How many worktree removals are running on Windows. A directory watch
    /// holds a handle that blocks deleting the directory, so the watcher stays
    /// down until the last one ends. See `WtmApp::pause_watch_for_removal`.
    watch_pauses: usize,
    /// Whether the window is currently active. Filesystem changes received
    /// while inactive only mark the repository stale; becoming active
    /// performs one refresh (subject to a short cooldown when not stale).
    window_active: bool,
    repository_stale: bool,
    /// Monotonic timestamp (from GPUI's executor clock) of the last completed
    /// or started repository reload, used for the 2s activation cooldown.
    last_reload_at: Option<Instant>,
    /// A prune or bulk remove this app started is still running. Every
    /// worktree it deletes fires the watcher; reloading on each one would
    /// re-scan every remaining worktree per removal, so those events only
    /// set `repository_stale` and the operation's completion reloads once.
    prune_in_flight: bool,
    _activation_sub: Subscription,
    /// Reclaims focus onto the root list when the focused control disappears
    /// from the tree (for example, hiding the sidebar or dismissing a banner).
    _focus_lost_sub: Subscription,
    detail_panel_visible: bool,
    /// True once the user has explicitly reopened the detail panel
    /// (`commands::on_toggle_detail_panel`) while the window was too narrow
    /// for it to fit under `layout::DETAIL_PANEL_BREAKPOINT` — see
    /// `layout::detail_panel_should_show`'s doc for what this overrides and
    /// why. Session-only, never persisted to `Prefs`: it describes "the
    /// window is narrow right now and I asked for this anyway," not a
    /// standing preference, and `layout::narrow_override_after_resize`
    /// (called once per render in `Render::render`) drops it again the
    /// moment the window is wide enough that it isn't doing anything.
    detail_panel_narrow_override: bool,
    /// Detail data for the selected worktree, loaded in the background by
    /// [`WtmApp::load_details_for_selection`]. `None` while loading or when
    /// nothing is selected.
    details: Option<WorktreeDetails>,
    /// The path `details` belongs to (or is currently loading for), so a
    /// stale load for a row that has since fallen out of selection can be
    /// told apart from the current one — mirrors `generation`, but as a
    /// separate counter, because a manual reload and a selection change are
    /// independent events that must not invalidate each other's in-flight
    /// work.
    details_path: Option<PathBuf>,
    details_loaded: bool,
    details_generation: u64,
    /// Cancellable task handles for in-flight detail-panel loads; replacing or
    /// clearing them drops the task and cancels any pending debounce timer or
    /// continuation immediately.
    details_task: Option<Task<()>>,
    changes_task: Option<Task<()>>,
    file_diff_task: Option<Task<()>>,
    dir_load_tasks: Vec<Task<()>>,
    /// Per-worktree targeted refresh tasks spawned by `WatchEvent::WorktreeDirty`.
    single_refresh_tasks: HashMap<PathBuf, Task<()>>,
    /// Cooperative cancellation tokens checked inside `data::build_diffs` so
    /// stale diff scans abort mid-flight when selection changes.
    details_cancel_gen: Arc<AtomicU64>,
    file_diff_cancel_gen: Arc<AtomicU64>,
    /// Small LRU cache of Details/Changes per `(path, head, dirty_count)` so
    /// toggling back to a recently inspected worktree is instant (0ms).
    detail_cache: DetailLruCache,
    /// Which section of the detail panel is showing — see
    /// [`detail_panel::DetailTab`].
    detail_tab: DetailTab,
    /// Per-worktree file-browser state (expansion, loaded directory
    /// listings, selected file), keyed by worktree path so switching the
    /// selected worktree away and back leaves the tree exactly as the user
    /// left it — see [`file_browser::FileBrowserState`].
    file_trees: HashMap<PathBuf, FileBrowserState>,
    /// Diff for whichever file is selected in the Files tab tree.
    /// [`WtmApp::load_panel_data`]/[`WtmApp::select_tree_file`] load it in
    /// the background, guarded by `details_generation` and
    /// `selected_file_diff_key` together — see those methods.
    selected_file_diff: SelectedFileDiff,
    /// The `(worktree path, rel file path)` `selected_file_diff` belongs to
    /// (or is loading for). Selecting a different file never changes
    /// `details_generation` (only a worktree-selection change does), so
    /// this is what lets a slow diff load for a file the user has since
    /// clicked away from be told apart from the current one.
    selected_file_diff_key: Option<(PathBuf, PathBuf)>,
    /// Every changed file's diff for the selected worktree — the Changes
    /// tab. Loaded the same way `details` is; see `details_generation`.
    changes: ChangesState,
    /// Pre-flattened virtualized display rows for `changes`.
    changes_rows: Vec<diff_view::DiffDisplayRow>,
    /// File paths currently collapsed in the Changes tab.
    collapsed_diffs: HashSet<String>,
    /// The worktree path `changes` belongs to (or is loading for) — mirrors
    /// `details_path`.
    changes_path: Option<PathBuf>,
    /// True when the loaded `changes` hit `MAX_DIFF_FILES`, so an absent file
    /// in `changes` cannot be assumed unchanged and falls back to `file_diff`.
    changes_truncated: bool,
    /// Right-click menu shared by worktree rows and sidebar repository rows
    /// — see [`MenuTarget`].
    context_menu: ContextMenu,
    /// What `context_menu` was opened for. Kept separately from
    /// `context_menu.target()` because the menu clears its own state
    /// *before* invoking `on_select` (see `crate::context_menu`'s dismissal
    /// convention), so `target()` would already be `None` by the time a
    /// selection needs to be resolved.
    context_menu_target: Option<MenuTarget>,
    /// The settings sheet, mutually exclusive with `dialog` — see
    /// [`WtmApp::on_open_settings`].
    settings_open: bool,
    /// Snapshot of global/repo config file existence probed once when opening
    /// Settings so `settings::render` never stats the filesystem per frame.
    settings_config_paths: settings::ConfigPathsStatus,
    /// Looked up each time Settings opens (at most one request a day).
    newer_version: Option<wtm::update::Version>,
    /// Live GUI preferences, initialized from `prefs::load()` in `main.rs`
    /// and persisted by `save_prefs` on every meaningful change.
    prefs: Prefs,
    /// Terminal-app field in Settings. Empty means `$WTM_TERMINAL` / default.
    terminal_input: Entity<TextInput>,
    _terminal_sub: Subscription,
    /// Editors found on this machine, for Settings and the editor dialog.
    editors: Vec<Editor>,
    /// Custom editor command field, shared by Settings and the editor dialog.
    editor_input: Entity<TextInput>,
    _editor_sub: Subscription,
    /// The "choose an editor" dialog, mutually exclusive with `dialog` and
    /// the other overlays.
    editor_prompt: Option<EditorPrompt>,
    /// Worktrees whose editor is being started right now, so a repeated key
    /// press does not start it twice.
    opening_in_editor: HashSet<PathBuf>,
    /// Type-to-filter field shown in the list header (⌘F focuses it,
    /// Escape while it has focus clears it — see its `Changed`/`Cancel`
    /// subscription wired in `new`). Always present rather than
    /// constructed on demand — unlike the dialogs and the palette, which
    /// are one-shot overlays, this needs to persist across renders the way
    /// `self.rows` does.
    filter_input: Entity<TextInput>,
    _filter_sub: Subscription,
    /// Rows selected in addition to `selected` when a shift/cmd-click has
    /// built a multi-selection. Empty means "just `selected`" — the
    /// ordinary single-selection case every existing single-target action
    /// (detail panel, ⌘⌫ on one row, Open in Editor) already assumes.
    /// Never holds exactly one element; see `apply_selection_set`.
    multi_selected: BTreeSet<usize>,
    /// The command palette overlay (⌘K), mutually exclusive with
    /// `dialog`/`settings_open`/`bulk_remove` — see `overlay_open`.
    palette: Option<PaletteState>,
    /// The bulk-remove confirmation overlay, mutually exclusive with the
    /// above the same way — see [`BulkRemoveState`].
    bulk_remove: Option<BulkRemoveState>,
    /// The "Run Command" dialog, mutually exclusive with the above the same
    /// way — see [`crate::run_panel::RunCommandState`]'s module doc for why
    /// this is its own field rather than a fourth `dialogs::Dialog` variant.
    run_command: Option<RunCommandState>,
    /// Incremented each time the create dialog opens. Background branch/ref
    /// loads capture the value and ignore their result if it no longer
    /// matches the dialog currently on screen.
    create_load_id: u64,
    /// The worktree list's own scroll position — `ui::scrollbar`/
    /// `ui::scroll_fade_*` both need a live handle to read geometry off of,
    /// which `uniform_list` only exposes once tracked (`UniformListScrollHandle`
    /// wraps a plain `ScrollHandle` — see `UniformListScrollState::base_handle`
    /// in the vendored `gpui-0.2.2` source).
    list_scroll: UniformListScrollHandle,
    /// The Changes tab's own virtualized scroll position.
    changes_scroll: UniformListScrollHandle,
    /// The Files tab's tree column's own virtualized scroll position.
    files_tree_scroll: UniformListScrollHandle,
    /// The Files tab's diff column's own virtualized scroll position.
    files_diff_scroll: UniformListScrollHandle,
    /// The settings sheet's own scroll position, threaded into
    /// `settings::render` (`settings.rs` owns no persistent state of its
    /// own — see that module's doc — so this lives here like every other
    /// overlay's scroll handle).
    settings_scroll: ScrollHandle,
    /// Saved remote hosts, in the order they were added.
    hosts: Vec<Host>,
    /// The remote host shown in place of the worktree list. Mutually
    /// exclusive with `active`: selecting either clears the other.
    host: Option<HostView>,
    /// Last completed scan per host name so switching away and back is
    /// instant (0ms) instead of re-running a 20–40s SSH scan.
    host_cache: HashMap<String, CachedHostScan>,
    /// The Add Host form or a host removal confirmation, mutually exclusive
    /// with the other overlays like `run_command`.
    host_dialog: Option<HostDialog>,
    /// Host names with a removal running, so leaving and returning to a host
    /// mid-removal (which drops and rebuilds its `HostView`) cannot forget
    /// that one is in flight and let a second one start.
    removing_hosts: HashSet<String>,
}

/// Serializes atomic JSON writes (`repos.json.tmp` / `gui.json.tmp`) across
/// background persistence tasks and foreground mutations so rapid repo
/// switches can never race on the shared `.json.tmp` sibling path.
static PERSIST_LOCK: Mutex<()> = Mutex::new(());

/// Process-wide monotonic counter bumped on every `prefs` persistence request
/// (including `save_prefs_with_window_frame` on window close/quit), so a
/// background `prefs::save` from an earlier repo switch — even from a window
/// that has since been closed — never overwrites newer preferences on disk.
static PREFS_SAVE_GEN: AtomicU64 = AtomicU64::new(0);

/// Persist `prefs` synchronously under [`PERSIST_LOCK`], invalidating any
/// older background `prefs::save` still waiting to run.
pub(crate) fn save_prefs_sync(prefs: &Prefs) -> Result<(), String> {
    PREFS_SAVE_GEN.fetch_add(1, Ordering::AcqRel);
    let _guard = PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    prefs::save(prefs)
}

/// Monotonic per-path "forgotten" generation so a background
/// `registry::remember` spawned before `forget_repo` / `forget_missing_repos`
/// skips writing once it acquires `PERSIST_LOCK` instead of resurrecting a
/// removed sidebar entry on disk.
///
/// Lock ordering: whenever both locks are used together, `PERSIST_LOCK` is
/// always acquired first and `FORGOTTEN_GEN` is only held for the in-memory
/// map lookup/update (never across disk I/O), so reading the generation on
/// the UI thread never blocks on file writes.
static FORGOTTEN_GEN: LazyLock<Mutex<HashMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn forgotten_gen_for(path: &Path) -> u64 {
    FORGOTTEN_GEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .copied()
        .unwrap_or(0)
}

pub(super) fn bump_forgotten_gen(path: &Path) {
    let mut map = FORGOTTEN_GEN.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(path.to_path_buf()).or_insert(0);
    *entry = entry.wrapping_add(1);
}

/// Sort registry entries into the order the sidebar displays them in:
/// alphabetically by name (case-insensitive), path as tie-break.
///
/// `Registry::entries()` returns most-recently-opened first, which the CLI
/// relies on; using that here would make selecting a repo (which bumps
/// `last_opened`) jump it to the top under the user's cursor. Every
/// assignment to `self.repos` routes through this.
fn sidebar_sorted(mut entries: Vec<RepoEntry>) -> Vec<RepoEntry> {
    entries.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.path.cmp(&b.path))
    });
    entries
}

impl WtmApp {
    pub fn new(
        initial: Option<OpenRepo>,
        mut prefs: Prefs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // `prefs.recent_commands` is the single store for this list (see
        // `WtmApp`'s doc on why there is no separate in-memory field) — cap
        // each repository's list on load the same way every write already
        // does, so a `gui.json` from an older build (or hand-edited) can
        // never hand the Run Command dialog more suggestions than it's
        // meant to show.
        for recent in prefs.recent_commands.values_mut() {
            recent.truncate(run_panel::MAX_RECENT_STORED);
        }

        let filter_input = cx.new(|cx| TextInput::new("Filter worktrees", "Filter", window, cx));
        // Only ever calls back through `WtmApp`'s own methods — same
        // discipline `dialogs::CreateState::new` and `palette::PaletteState::new`
        // follow; see the latter's comment for why.
        let filter_sub = cx.subscribe_in(&filter_input, window, {
            move |app: &mut WtmApp, _input, event, window, cx| match event {
                InputEvent::Changed => app.clamp_selection_to_filter(cx),
                InputEvent::Cancel => app.clear_filter(window, cx),
                InputEvent::Submit => app.on_open_selected(&OpenSelected, window, cx),
            }
        });

        let terminal_input = cx.new(|cx| {
            TextInput::new(
                "Terminal app",
                data::effective_terminal(prefs.terminal.as_deref()),
                window,
                cx,
            )
        });
        if let Some(name) = prefs.terminal.as_deref() {
            terminal_input.update(cx, |input, cx| {
                input.set_value(name.to_string(), window, cx);
            });
        }
        let terminal_sub = cx.subscribe_in(&terminal_input, window, {
            move |app: &mut WtmApp, input, event, window, cx| match event {
                InputEvent::Changed => {
                    let value = input.read(cx).value().to_string();
                    app.update_terminal_pref(value, cx);
                }
                InputEvent::Cancel | InputEvent::Submit => app.close_dialog(window, cx),
            }
        });

        let editor_input =
            cx.new(|cx| TextInput::new("Editor command", "e.g. code --new-window", window, cx));
        let editor_sub = cx.subscribe_in(&editor_input, window, {
            move |app: &mut WtmApp, _input, event, window, cx| {
                app.on_editor_input(event, window, cx)
            }
        });

        let mut this = Self {
            repos: sidebar_sorted(registry::load().entries()),
            missing_repos: HashSet::new(),
            missing_repos_generation: 0,
            active: None,
            rows: Vec::new(),
            rows_version: 0,
            visible_rows: Vec::new(),
            cached_prunable_count: 0,
            selected: None,
            awaiting_status: true,
            status: None,
            sort_mode: prefs.sort_mode,
            activity: HashMap::new(),
            fetching: false,
            sidebar_visible: prefs.sidebar_visible,
            generation: 0,
            open_generation: 0,
            loading: false,
            focus_handle: cx.focus_handle(),
            dialog_safe_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            dialog_focus: cx.focus_handle(),
            focus_before_overlay: None,
            dialog: None,
            pending_select: None,
            watcher: None,
            watched: None,
            watch_pauses: 0,
            window_active: window.is_window_active(),
            repository_stale: false,
            last_reload_at: None,
            prune_in_flight: false,
            _activation_sub: cx.observe_window_activation(window, |app, window, cx| {
                app.on_window_activation(window, cx)
            }),
            _focus_lost_sub: cx.on_focus_lost(window, |app, window, cx| {
                if !app.overlay_open() {
                    window.focus(&app.focus_handle, cx);
                    cx.notify();
                }
            }),
            detail_panel_visible: prefs.detail_panel_visible,
            detail_panel_narrow_override: false,
            details: None,
            details_path: None,
            details_loaded: false,
            details_generation: 0,
            details_task: None,
            changes_task: None,
            file_diff_task: None,
            dir_load_tasks: Vec::new(),
            single_refresh_tasks: HashMap::new(),
            details_cancel_gen: Arc::new(AtomicU64::new(0)),
            file_diff_cancel_gen: Arc::new(AtomicU64::new(0)),
            detail_cache: DetailLruCache::default(),
            detail_tab: DetailTab::default(),
            file_trees: HashMap::new(),
            selected_file_diff: SelectedFileDiff::Unselected,
            selected_file_diff_key: None,
            changes: ChangesState::Loading,
            changes_rows: Vec::new(),
            collapsed_diffs: HashSet::new(),
            changes_path: None,
            changes_truncated: false,
            context_menu: ContextMenu::new(),
            context_menu_target: None,
            settings_open: false,
            settings_config_paths: settings::ConfigPathsStatus::default(),
            newer_version: None,
            prefs,
            terminal_input,
            _terminal_sub: terminal_sub,
            editors: Vec::new(),
            editor_input,
            _editor_sub: editor_sub,
            editor_prompt: None,
            opening_in_editor: HashSet::new(),
            filter_input,
            _filter_sub: filter_sub,
            multi_selected: BTreeSet::new(),
            palette: None,
            bulk_remove: None,
            run_command: None,
            create_load_id: 0,
            list_scroll: UniformListScrollHandle::new(),
            changes_scroll: UniformListScrollHandle::new(),
            files_tree_scroll: UniformListScrollHandle::new(),
            files_diff_scroll: UniformListScrollHandle::new(),
            settings_scroll: ScrollHandle::new(),
            hosts: remote::load_hosts(),
            host: None,
            host_cache: HashMap::new(),
            host_dialog: None,
            removing_hosts: HashSet::new(),
        };

        if let Some(repo) = initial {
            // A clone survives `begin_activate_repo` moving `repo` into
            // `self.active` — see `seed_initial_rows` for why the startup
            // path needs a listing call of its own rather than just calling
            // `reload` like every later activation does.
            let repo_for_listing = repo.clone();
            this.begin_activate_repo(repo, cx);
            this.seed_initial_rows(repo_for_listing, cx);
        }
        this.refresh_missing_repos(cx);

        this
    }

    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        self.status = Some(StatusMessage {
            text: text.into(),
            error,
            keep: false,
        });
    }

    /// Report a removal. When it deleted branches, the message stays, because
    /// it has the commands that bring them back.
    fn set_removal_status(
        &mut self,
        text: String,
        deleted: &[DeletedBranch],
        error: bool,
        cx: &mut Context<Self>,
    ) {
        let mut lines = vec![text];
        lines.extend(deleted.iter().map(|b| format!("Deleted branch {b}")));
        self.set_status(lines.join("\n"), error);
        if let Some(status) = &mut self.status {
            status.keep = !deleted.is_empty();
        }
        cx.notify();
    }

    /// `set_status(text, true)` plus the `cx.notify()` every call site
    /// needs anyway — an error worth reading, never cleared by a
    /// background refresh (see `apply_rows`'s doc on that guarantee).
    fn set_error(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.set_status(text, true);
        cx.notify();
    }

    /// `set_status(text, false)` plus `cx.notify()` — a purely
    /// informational message.
    fn set_info(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.set_status(text, false);
        cx.notify();
    }

    /// Whether any modal overlay currently owns the window: a dialog, the
    /// settings sheet, the context menu, the command palette, or the
    /// bulk-remove confirmation. List-navigation and dialog-opening
    /// actions all guard on this so a keystroke never double-acts on both
    /// the overlay and whatever is behind it.
    ///
    /// The context-menu check in particular is defensive: its own
    /// `on_key_down` (up/down/enter/escape) does not call
    /// `cx.stop_propagation()`, so without this guard the same keystroke
    /// could also dispatch as a `WtmApp` action (e.g. `SelectNext`) on the
    /// list beneath it — a defensive workaround here rather than a fix in
    /// `crate::context_menu` itself.
    ///
    /// The palette's own `TextInput` is exactly the "focus handle mounted
    /// on the current frame" case `WtmApp::render`'s reclaim guard exists
    /// for (see that doc comment) — it is included here for the same
    /// reason `settings_open` is: so opening it never races the reclaim
    /// check into stealing focus back before the new frame paints.
    fn overlay_open(&self) -> bool {
        self.dialog.is_some()
            || self.settings_open
            || self.context_menu.is_open()
            || self.palette.is_some()
            || self.bulk_remove.is_some()
            || self.run_command.is_some()
            || self.host_dialog.is_some()
            || self.editor_prompt.is_some()
    }

    /// `Theme::of(cx)` for the background shell specifically — the
    /// sidebar, title bar, worktree list, and detail panel (`chrome.rs`'s
    /// `render_sidebar`/`render_titlebar`/`render_list`/`render_footer`/
    /// `render_detail_panel`). Forces [`Theme::tab_stops`] to `false`
    /// whenever [`Self::overlay_open`], so Tab/Shift-Tab can't walk out of
    /// an open dialog into the shell painted behind it; see that field's
    /// doc for why gpui's own `tab_group()` alone can't do this. Every
    /// overlay's own render path (`render_dialog`, `settings::render`,
    /// `render_palette`, `render_bulk_remove_dialog`,
    /// `render_run_command_dialog`, `ContextMenu::render`) must keep
    /// calling `Theme::of(cx)` directly instead — routing an overlay's own
    /// content through this method would make its own controls
    /// unreachable by Tab too.
    fn chrome_theme(&self, cx: &App) -> Theme {
        let theme = Theme::of(cx);
        if self.overlay_open() {
            Theme {
                tab_stops: false,
                ..theme
            }
        } else {
            theme
        }
    }
}

/// The scrim behind every dialog: click anywhere outside the card to close
/// it. Shared across all three `dialogs::Dialog` variants, the bulk-remove
/// confirmation, and (from `crate::run_panel`, outside this module) the Run
/// Command dialog, so "click outside to dismiss" is one behavior, not
/// several copies of it. `pub(crate)`, not private, specifically so
/// `run_panel::render` — which lives outside `app` and so cannot be a
/// method on `WtmApp` the way the dialog-rendering methods are — can reuse
/// it too.
#[expect(clippy::disallowed_methods, reason = "not a control")]
pub(crate) fn render_modal_backdrop(cx: &mut Context<WtmApp>) -> Stateful<Div> {
    ui::modal_backdrop()
        .id("dialog-backdrop")
        .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
    // `ui::modal_backdrop()` already carries `.occlude()` — see its doc —
    // so the worktree list behind every dialog is safe from both the
    // click and the scroll-wheel leak this function's own doc describes.
}

/// The two-layer entrance every modal card in this app uses: `DIALOG_IN` on
/// the card itself, `FADE_QUICK` on the scrim behind it. `id` names the
/// dialog (e.g. `"settings-dialog"`) and must be unique per modal — it
/// becomes `"{id}-in"`/`"{id}-backdrop-in"` for the two animations' own ids.
pub(crate) fn present_modal(
    id: &'static str,
    card: impl IntoElement + gpui::Styled + 'static,
    cx: &mut Context<WtmApp>,
) -> AnyElement {
    let backdrop = render_modal_backdrop(cx).child(motion::dialog_in(
        SharedString::from(format!("{id}-in")),
        card,
        cx,
    ));
    motion::fade_quick(
        SharedString::from(format!("{id}-backdrop-in")),
        backdrop,
        cx,
    )
    .into_any_element()
}

impl Focusable for WtmApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WtmApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);

        // Width-adaptive state, resolved once per render before anything
        // below reads it — see `layout`'s module doc. The detail panel's
        // `narrow_override` (see that field's doc) is dropped the instant the
        // window is wide enough that it isn't overriding anything — so a
        // *future* narrowing auto-collapses fresh rather than staying silently
        // exempted by a click from an earlier, unrelated narrow session.
        let viewport_width = f32::from(window.viewport_size().width);
        self.detail_panel_narrow_override =
            layout::narrow_override_after_resize(viewport_width, self.detail_panel_narrow_override);

        // The list is the window's subject, so it holds focus by default —
        // but only when no overlay is open. When an overlay closes without a
        // window handle (async completion of Remove/Prune/BulkRemove/Host),
        // `focus_before_overlay` waits here until the next render.
        if !self.overlay_open() {
            if let Some(target) = self.focus_before_overlay.take() {
                if target.is_rendered(window) {
                    window.focus(&target, cx);
                } else {
                    window.focus(&self.focus_handle, cx);
                }
            } else if !self.focus_handle.contains_focused(window, cx) {
                window.focus(&self.focus_handle, cx);
            }
        }

        // At most one of the dialog / settings / palette / bulk-remove
        // overlays is ever shown, kept in lockstep by the
        // `overlay_open`-gated openers above; all four use the same
        // deferred-scrim treatment, so they share one insertion point in
        // the tree below.
        let overlay = if self.settings_open {
            Some(settings::render(
                &self.prefs,
                self.active.as_ref(),
                &self.settings_config_paths,
                self.newer_version,
                self.render_editor_setting(&theme, cx),
                self.terminal_input.clone(),
                &self.settings_scroll,
                &self.dialog_focus,
                cx,
            ))
        } else if self.palette.is_some() {
            Some(self.render_palette(&theme, cx))
        } else if self.bulk_remove.is_some() {
            Some(self.render_bulk_remove_dialog(&theme, cx))
        } else if self.run_command.is_some() {
            Some(self.render_run_command_dialog(&theme, cx))
        } else if self.host_dialog.is_some() {
            Some(self.render_host_dialog(&theme, cx))
        } else if self.editor_prompt.is_some() {
            Some(self.render_editor_prompt(&theme, cx))
        } else {
            self.render_dialog(cx)
        };
        let on_menu_select =
            cx.listener(|this, id: &str, window, cx| this.handle_menu_select(id, window, cx));
        let context_menu = self.context_menu.render(&theme, window, cx, on_menu_select);

        let root = div()
            .id("wtm-root")
            .role(Role::Application)
            .aria_label("wtm")
            .key_context("WtmApp")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_reload))
            .on_action(cx.listener(|this, action: &OpenSelected, window, cx| {
                // Enter belongs to the focused control, if there is one.
                if this.overlay_open() || !this.focus_handle.is_focused(window) {
                    cx.propagate();
                } else {
                    this.on_open_selected(action, window, cx);
                }
            }))
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(Self::on_select_prev))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_new_worktree))
            .on_action(cx.listener(Self::on_remove_selected))
            .on_action(cx.listener(Self::on_prune_repo))
            .on_action(cx.listener(Self::on_copy_path))
            .on_action(cx.listener(Self::on_open_in_terminal))
            .on_action(cx.listener(Self::on_reveal_in_finder))
            .on_action(cx.listener(Self::on_close_dialog))
            .on_action(cx.listener(Self::on_toggle_detail_panel))
            .on_action(cx.listener(Self::on_open_settings))
            .on_action(cx.listener(Self::on_open_palette))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_add_repository))
            .on_action(cx.listener(Self::on_show_details_tab))
            .on_action(cx.listener(Self::on_show_files_tab))
            .on_action(cx.listener(Self::on_show_changes_tab))
            .on_action(cx.listener(Self::on_fetch_remote))
            .on_action(cx.listener(Self::on_run_command))
            .on_action(cx.listener(Self::on_focus_next))
            .on_action(cx.listener(Self::on_focus_prev))
            .on_action(cx.listener(|this, _: &ShowContextMenu, _, cx| {
                if let (Some(ix), None) = (this.selected, &this.host) {
                    this.open_worktree_context_menu(ix, KEYBOARD_MENU_POSITION, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &AddHost, window, cx| this.open_add_host_dialog(window, cx)),
            )
            .on_action(cx.listener(|this, _: &RemoveMissingRepositories, _, cx| {
                if !this.overlay_open() {
                    this.forget_missing_repos(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenOnRemote, window, cx| {
                this.open_remote_selected(window, cx)
            }))
            .on_action(cx.listener(|this, _: &menus::OpenInEditor, window, cx| {
                this.on_open_selected(&OpenSelected, window, cx)
            }))
            .on_action(|_: &menus::Minimize, window, _| window.minimize_window())
            .on_action(|_: &menus::Zoom, window, _| window.zoom_window())
            .on_action(cx.listener(|this, _: &menus::CloseWindow, window, _| {
                menus::close_window(this, window)
            }))
            .size_full()
            .flex()
            .text_color(theme.text)
            // Sets the default text family for the whole window (and, via
            // gpui's text-style cascade, every deferred/anchored overlay
            // painted under it) — everything except `ui::Tooltip`, which
            // gpui prepaints as a separate root and sets this itself.
            .font_family(theme.font_sans)
            // The root itself stays unpainted so the window's blurred backing
            // shows through the sidebar, the way a native source list does.
            // Only the content column gets an opaque surface.
            .when(self.panes(window).sidebar, |this| {
                this.child(self.render_sidebar(cx))
            })
            .child(
                ui::region(
                    div(),
                    "main-pane",
                    Role::Main,
                    "Worktrees",
                    self.overlay_open(),
                )
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .bg(theme.bg)
                .child(self.render_titlebar(window, cx))
                .child(if self.host.is_some() {
                    self.render_host_pane(window, cx)
                } else {
                    self.render_list(window, cx).into_any_element()
                })
                .child(self.render_footer(window, cx)),
            )
            .child(self.render_detail_panel(window, cx))
            .child(self.render_drop_target(&theme, cx))
            // Rendered last and via `deferred` so it paints above the list
            // and sidebar regardless of source order, and is never clipped
            // by their `overflow_hidden`/scroll containers.
            .when_some(overlay, |this, overlay| {
                this.child(deferred(overlay).with_priority(1))
            })
            .when_some(context_menu, |this, menu| this.child(menu));

        // Client-side decorations (Linux, when the compositor grants them —
        // see `window_frame`'s module doc): wraps `root` in a shadow margin,
        // rounded corners, and resize handles. A no-op everywhere else,
        // including macOS, which never reports anything but
        // `Decorations::Server`.
        window_frame::wrap(root, &theme, window)
    }
}
