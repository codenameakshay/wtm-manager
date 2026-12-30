//! The worktree file browser: a lazily-expanding tree over a worktree's
//! working directory, shown in the detail panel's Files tab.
//!
//! Two concerns are deliberately kept apart, in the spirit of
//! [`crate::worktree_list`]/[`crate::detail_panel`]:
//! - [`FileBrowserState`] is pure bookkeeping — which directories are
//!   expanded, what [`crate::data::list_files`] returned for each (or that
//!   it's still loading, or failed), and which file is selected. It never
//!   touches git or the filesystem itself and is fully unit-testable.
//! - [`render_row`] turns one flattened row into an element. It returns a
//!   `Stateful<Div>` with no click handler attached — same convention
//!   [`crate::worktree_list::render_row`] uses — because wiring a click to
//!   `WtmApp::toggle_file_dir`/`select_tree_file` needs `Context<WtmApp>`,
//!   which only `crate::app::chrome` (the owner of this tree's on-screen
//!   assembly) has.
//!
//! The tree expands one level at a time: [`FileBrowserState::dirs_needing_load`]
//! only ever names the root and directories the user has actually opened, so
//! an unexpanded `node_modules` costs exactly one row, never a walk of its
//! contents — the whole reason [`crate::data::list_files`] is one-level-only
//! in the first place.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{div, px, svg, AnyElement, App, Div, Hsla, Role, SharedString, Stateful};

use crate::assets::icons;
use crate::data::{FileEntry, FileStatus};
use crate::motion;
use crate::theme::{Theme, SPACE_6, SPACE_8};
use crate::ui;

/// Indentation added per tree depth level.
const INDENT: f32 = 14.0;
/// Fixed width of the disclosure-chevron column — reserved for every row
/// (file rows just leave it empty) so names still line up under their
/// siblings instead of drifting left when a row has no chevron to show.
const DISCLOSURE_WIDTH: f32 = 10.0;
/// Height of one tree row: the shared [`ui::ROW_HEIGHT`] token, so a tree
/// row and a sidebar action row share a height for the same "literally the
/// same function" reason `ui.rs`'s own module doc gives for the rest of the
/// component vocabulary.
const ROW_HEIGHT: f32 = ui::ROW_HEIGHT;

/// What's known about one directory's contents: nothing requested yet
/// (absent from [`FileBrowserState`]'s map), a request in flight, a
/// successful listing, or a failure worth telling the user about instead of
/// silently leaving the row inert.
#[derive(Debug, Clone)]
pub enum DirState {
    Loading,
    Loaded(Vec<FileEntry>),
    Error(String),
}

/// Per-worktree file-browser state: which directories are expanded, what
/// has been loaded (or attempted) for each, and which file is selected for
/// the diff pane next to the tree.
///
/// One instance lives per worktree path in `WtmApp::file_trees`, not one
/// shared instance — that is what lets switching the selected worktree away
/// and back leave whatever the user had expanded exactly as they left it,
/// rather than collapsing to just the root the way a single shared tree
/// would if it were rebuilt (or cleared) on every selection change.
#[derive(Default)]
pub struct FileBrowserState {
    expanded: HashSet<PathBuf>,
    dirs: HashMap<PathBuf, DirState>,
    selected_file: Option<PathBuf>,
    /// How many times each directory has been toggled, ever — see
    /// [`toggle_generation`](Self::toggle_generation) for why this exists.
    toggle_gen: HashMap<PathBuf, u32>,
    /// Cached depth-first flattened visible tree, rebuilt only when `expanded`
    /// or `dirs` mutates so scrolling/repaints read `&[FlatFileRow]` in O(1).
    cached_rows: Vec<FlatFileRow>,
    /// Cached per-worktree git status map (`rel_path -> FileStatus`), scanned
    /// once per worktree and reused across every subsequent directory expansion
    /// until invalidated by a reload or watcher event.
    status_by_path: Option<Arc<HashMap<String, FileStatus>>>,
}

/// Owned, cached row of the flattened visible tree stored on
/// [`FileBrowserState`] for O(1) indexed access by `uniform_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatFileRow {
    pub rel_path: PathBuf,
    pub name: SharedString,
    pub is_dir: bool,
    pub depth: usize,
    pub status: Option<FileStatus>,
    pub dir: Option<FlatDirState>,
}

/// A directory row's cached disclosure/load state inside [`FlatFileRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatDirState {
    pub expanded: bool,
    pub loading: bool,
    pub error: Option<SharedString>,
    pub toggle_gen: u32,
}

impl FileBrowserState {
    #[cfg(test)]
    pub fn is_expanded(&self, rel_dir: &Path) -> bool {
        self.expanded.contains(rel_dir)
    }

    /// Flip whether `rel_dir` is expanded, returning the new state (`true`
    /// = now expanded). Collapsing never drops the cached listing — only
    /// which rows are *visible* changes, not what's known; re-expanding the
    /// same directory later is then free (see [`dirs_needing_load`]).
    ///
    /// Also bumps this directory's [`toggle_generation`](Self::toggle_generation).
    ///
    /// [`dirs_needing_load`]: FileBrowserState::dirs_needing_load
    pub fn toggle_expanded(&mut self, rel_dir: PathBuf) -> bool {
        *self.toggle_gen.entry(rel_dir.clone()).or_insert(0) += 1;
        let now_expanded = if self.expanded.remove(&rel_dir) {
            false
        } else {
            self.expanded.insert(rel_dir);
            true
        };
        self.rebuild_flat_rows();
        now_expanded
    }

    /// How many times `rel_dir` has been expanded/collapsed this session —
    /// `0` if it has never been toggled by hand (only ever set to its
    /// initial state, or never touched at all). Folded into
    /// `motion::disclosure_chevron`'s element id at the render site
    /// (`app::chrome::WtmApp::render_file_tree`) so every toggle is a fresh
    /// element identity and the chevron's rotation animates every time, not
    /// just the first — see that function's own doc for the full "why".
    #[cfg(test)]
    pub fn toggle_generation(&self, rel_dir: &Path) -> u32 {
        self.toggle_gen.get(rel_dir).copied().unwrap_or(0)
    }

    pub fn dir_state(&self, rel_dir: &Path) -> Option<&DirState> {
        self.dirs.get(rel_dir)
    }

    pub fn set_loading(&mut self, rel_dir: PathBuf) {
        self.dirs.insert(rel_dir, DirState::Loading);
        self.rebuild_flat_rows();
    }

    pub fn set_loaded(&mut self, rel_dir: PathBuf, entries: Vec<FileEntry>) {
        self.dirs.insert(rel_dir, DirState::Loaded(entries));
        self.rebuild_flat_rows();
    }

    pub fn set_error(&mut self, rel_dir: PathBuf, error: String) {
        self.dirs.insert(rel_dir, DirState::Error(error));
        self.rebuild_flat_rows();
    }

    /// Cached depth-first flattened visible rows for virtualized rendering.
    pub fn flat_rows(&self) -> &[FlatFileRow] {
        &self.cached_rows
    }

    fn rebuild_flat_rows(&mut self) {
        let mut out = Vec::with_capacity(self.cached_rows.len());
        if let Some(DirState::Loaded(entries)) = self.dirs.get(Path::new("")) {
            Self::push_flat_entries(
                &self.expanded,
                &self.dirs,
                &self.toggle_gen,
                entries,
                0,
                &mut out,
            );
        }
        self.cached_rows = out;
    }

    fn push_flat_entries(
        expanded_set: &HashSet<PathBuf>,
        dirs: &HashMap<PathBuf, DirState>,
        toggle_gen: &HashMap<PathBuf, u32>,
        entries: &[FileEntry],
        depth: usize,
        out: &mut Vec<FlatFileRow>,
    ) {
        for entry in entries {
            if entry.is_dir {
                let expanded = expanded_set.contains(&entry.rel_path);
                let state = dirs.get(&entry.rel_path);
                let (loading, error) = match state {
                    Some(DirState::Loading) => (true, None),
                    Some(DirState::Error(e)) => (false, Some(SharedString::from(e.clone()))),
                    _ => (false, None),
                };
                out.push(FlatFileRow {
                    rel_path: entry.rel_path.clone(),
                    name: SharedString::from(entry.name.clone()),
                    is_dir: true,
                    depth,
                    status: entry.status,
                    dir: Some(FlatDirState {
                        expanded,
                        loading,
                        error,
                        toggle_gen: toggle_gen.get(&entry.rel_path).copied().unwrap_or(0),
                    }),
                });
                if expanded {
                    if let Some(DirState::Loaded(children)) = state {
                        Self::push_flat_entries(
                            expanded_set,
                            dirs,
                            toggle_gen,
                            children,
                            depth + 1,
                            out,
                        );
                    }
                }
            } else {
                out.push(FlatFileRow {
                    rel_path: entry.rel_path.clone(),
                    name: SharedString::from(entry.name.clone()),
                    is_dir: false,
                    depth,
                    status: entry.status,
                    dir: None,
                });
            }
        }
    }

    pub fn selected_file(&self) -> Option<&Path> {
        self.selected_file.as_deref()
    }

    pub fn select_file(&mut self, rel_path: PathBuf) {
        self.selected_file = Some(rel_path);
    }

    /// Cached per-worktree git status map, if already scanned for this
    /// worktree since the last invalidation.
    pub fn status_by_path(&self) -> Option<Arc<HashMap<String, FileStatus>>> {
        self.status_by_path.clone()
    }

    pub fn set_status_by_path(&mut self, map: Arc<HashMap<String, FileStatus>>) {
        self.status_by_path = Some(map);
    }

    /// Drop cached status and loaded directory listings after a reload or
    /// watcher change while preserving which directories the user expanded and
    /// which file was selected.
    pub fn invalidate(&mut self) {
        self.status_by_path = None;
        self.dirs.clear();
        self.cached_rows.clear();
    }

    /// Remove any `DirState::Loading` entries whose background load tasks were
    /// cancelled (e.g. rapid selection change away from this worktree) so
    /// returning to the worktree re-requests them instead of staying stuck in
    /// "Loading files…". Already-loaded and errored directories stay intact.
    pub fn forget_pending_loads(&mut self) {
        let before = self.dirs.len();
        self.dirs
            .retain(|_, state| !matches!(state, DirState::Loading));
        if self.dirs.len() != before {
            self.rebuild_flat_rows();
        }
    }

    /// The root, plus every expanded directory, that has never been
    /// requested — `dirs` holding *any* [`DirState`] (loading, loaded, or
    /// even an error) counts as "already requested" and is left alone here;
    /// a failed listing is retried only by the user collapsing and
    /// re-expanding that row, not automatically on every call, so a
    /// directory this app can't list (permissions, a broken symlink) can't
    /// turn into a background request storm.
    pub fn dirs_needing_load(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let root = PathBuf::new();
        if !self.dirs.contains_key(&root) {
            out.push(root);
        }
        for dir in &self.expanded {
            if !self.dirs.contains_key(dir) {
                out.push(dir.clone());
            }
        }
        out
    }
}

/// One row of the flattened, currently-visible tree, produced by
/// [`visible_rows`]. Kept for direct unit-test inspection alongside the
/// owned [`FlatFileRow`] cache used by virtualized rendering.
#[cfg(test)]
pub struct VisibleRow<'a> {
    pub rel_path: &'a Path,
    pub name: &'a str,
    pub is_dir: bool,
    pub depth: usize,
    pub status: Option<FileStatus>,
    /// `Some(..)` for a directory row, `None` for a file.
    pub dir: Option<DirRowState<'a>>,
}

/// A directory row's extra state, alongside the fields [`VisibleRow`]
/// already gives every row.
#[cfg(test)]
pub struct DirRowState<'a> {
    pub expanded: bool,
    /// `None` when the directory hasn't been requested yet (a row can be
    /// expanded and still awaiting its first load).
    pub state: Option<&'a DirState>,
    /// [`FileBrowserState::toggle_generation`] for this directory — see
    /// that method's doc.
    #[allow(dead_code)]
    pub toggle_gen: u32,
}

/// Depth-first flatten of `state`'s tree starting at the worktree root.
/// Stops descending at any directory that isn't expanded — its children are
/// simply never visited, which is what keeps a huge, never-opened directory
/// free to display (see the module doc).
///
/// Pure and gpui-free, so the traversal/expansion logic is unit-tested
/// directly against a hand-built [`FileBrowserState`] rather than only
/// reachable by driving a live app.
#[cfg(test)]
pub fn visible_rows(state: &FileBrowserState) -> Vec<VisibleRow<'_>> {
    let mut out = Vec::new();
    if let Some(DirState::Loaded(entries)) = state.dir_state(Path::new("")) {
        push_entries(state, entries, 0, &mut out);
    }
    out
}

#[cfg(test)]
fn push_entries<'a>(
    state: &'a FileBrowserState,
    entries: &'a [FileEntry],
    depth: usize,
    out: &mut Vec<VisibleRow<'a>>,
) {
    for entry in entries {
        if entry.is_dir {
            let expanded = state.is_expanded(&entry.rel_path);
            out.push(VisibleRow {
                rel_path: &entry.rel_path,
                name: &entry.name,
                is_dir: true,
                depth,
                status: entry.status,
                dir: Some(DirRowState {
                    expanded,
                    state: state.dir_state(&entry.rel_path),
                    toggle_gen: state.toggle_generation(&entry.rel_path),
                }),
            });
            if expanded {
                if let Some(DirState::Loaded(children)) = state.dir_state(&entry.rel_path) {
                    push_entries(state, children, depth + 1, out);
                }
            }
        } else {
            out.push(VisibleRow {
                rel_path: &entry.rel_path,
                name: &entry.name,
                is_dir: false,
                depth,
                status: entry.status,
                dir: None,
            });
        }
    }
}

/// Map a [`FileStatus`] to the same semantic colors `worktree_list`/
/// `detail_panel` already use for a worktree's own status pills — modified
/// reads as "dirty" (warning), added as success, deleted/conflicted as
/// danger, untracked as the neutral `text_faint` a new, not-yet-tracked
/// file deserves rather than an alarm color. `Renamed` has no existing
/// worktree-level precedent to match (there is no per-worktree "renamed"
/// status); `info` is used for it here as the same "structurally different,
/// not necessarily bad" register `detail_panel` already gives "behind".
///
/// Centralized here rather than duplicated at every call site that shows a
/// [`FileStatus`] — the tree rows, the diff header pill, the Changes tab
/// list — so all of them read as one vocabulary; see `diff_view`'s re-use
/// of this function.
pub fn status_color(status: FileStatus, theme: &Theme) -> Hsla {
    match status {
        FileStatus::Modified => theme.warning,
        FileStatus::Added => theme.success,
        FileStatus::Deleted => theme.danger,
        FileStatus::Renamed => theme.info,
        FileStatus::Untracked => theme.text_faint,
        FileStatus::Conflicted => theme.danger,
    }
}

/// Short, lowercase label for a [`FileStatus`], for the diff header pill and
/// the Changes tab's per-file heading.
pub fn status_label(status: FileStatus) -> &'static str {
    match status {
        FileStatus::Modified => "modified",
        FileStatus::Added => "added",
        FileStatus::Deleted => "deleted",
        FileStatus::Renamed => "renamed",
        FileStatus::Untracked => "untracked",
        FileStatus::Conflicted => "conflicted",
    }
}

/// One tree row at fixed [`ROW_HEIGHT`], built from a cached [`FlatFileRow`].
/// Returns a stateful element with no click handler attached — see the module
/// doc for why the caller (`crate::app::chrome`) attaches one, the same split
/// `worktree_list::render_row` uses for the main list.
///
/// Built on [`ui::row`] rather than a hand-rolled selected/hover pairing —
/// the same wash-based selection every other selectable row in the app
/// uses.
pub fn render_flat_row(
    row: &FlatFileRow,
    selected_file: Option<&Path>,
    theme: &Theme,
    cx: &App,
) -> Stateful<Div> {
    let id = SharedString::from(format!("file-row:{}", row.rel_path.display()));
    let is_selected = !row.is_dir && selected_file == Some(row.rel_path.as_path());
    let expanded = row.dir.as_ref().is_some_and(|d| d.expanded);
    let toggle_gen = row.dir.as_ref().map_or(0, |d| d.toggle_gen);
    let name_color = match row.status {
        Some(status) => status_color(status, theme),
        None if row.is_dir => theme.text,
        None => theme.text_muted,
    };

    // A directory that's open but still loading (or failed) gets a small
    // trailing note so that state is never silently invisible — an empty
    // row with a spinner-less wait, or worse, an open folder that just
    // never shows anything, would both read as broken rather than pending.
    let trailing: Option<AnyElement> = if row.is_dir && expanded {
        match row.dir.as_ref() {
            Some(dir) if dir.loading => Some(
                div()
                    .flex_none()
                    .text_size(px(ui::TEXT_XS))
                    .text_color(theme.text_ghost)
                    .child("loading…")
                    .into_any_element(),
            ),
            Some(dir) => dir.error.as_ref().map(|e| {
                div()
                    .flex_none()
                    .max_w(px(140.0))
                    .truncate()
                    .text_size(px(ui::TEXT_XS))
                    .text_color(theme.danger)
                    .child(format!("error: {e}"))
                    .into_any_element()
            }),
            None => None,
        }
    } else {
        None
    };

    // Skip wrapping never-toggled (`toggle_gen == 0`) chevrons in an
    // `AnimationElement` so scrolling a large tree does not allocate per-row
    // animation state in GPUI's element-state map. Once the user toggles a
    // directory (`toggle_gen > 0`), `motion::disclosure_chevron` animates the
    // quarter-turn rotation smoothly.
    let disclosure: Option<AnyElement> = row.is_dir.then(|| {
        let icon = svg()
            .path(icons::CHEVRON_RIGHT)
            .size(px(10.0))
            .flex_none()
            .text_color(theme.text_ghost);
        if toggle_gen == 0 {
            if expanded {
                icon.with_transformation(gpui::Transformation::rotate(gpui::radians(
                    std::f32::consts::FRAC_PI_2,
                )))
                .into_any_element()
            } else {
                icon.into_any_element()
            }
        } else {
            let chevron_id =
                SharedString::from(format!("chevron:{}:{toggle_gen}", row.rel_path.display()));
            motion::disclosure_chevron(chevron_id, icon, expanded, cx)
        }
    });

    let name = match (row.status, row.dir.as_ref()) {
        (Some(status), _) => format!("{}, {}", row.name, status_label(status)),
        (None, Some(dir)) if expanded && dir.loading => format!("{}, loading", row.name),
        (None, Some(FlatDirState { error: Some(e), .. })) if expanded => {
            format!("{}, could not be read: {e}", row.name)
        }
        _ => row.name.to_string(),
    };

    ui::row(id, name.clone(), is_selected, theme)
        .role(Role::TreeItem)
        .aria_level(row.depth + 1)
        .when(row.is_dir, |this| ui::expandable(this, &name, expanded))
        // `ui::row` already rounds at `RADIUS_ROW` internally — no need to
        // restate it here.
        .h(px(ROW_HEIGHT))
        .pl(px(SPACE_8 + row.depth as f32 * INDENT))
        .flex()
        .items_center()
        .gap(px(SPACE_6))
        .child(
            // Fixed-width disclosure column: reserved for every row (see
            // `DISCLOSURE_WIDTH`'s doc) so file rows still line up under
            // their siblings' names.
            div()
                .flex_none()
                .w(px(DISCLOSURE_WIDTH))
                .flex()
                .items_center()
                .justify_center()
                .children(disclosure),
        )
        .when(row.is_dir, |d| {
            // A directory reads open/closed through `FOLDER_OPEN`/`FOLDER`,
            // matching its own disclosure state.
            d.child(ui::icon(
                if expanded {
                    icons::FOLDER_OPEN
                } else {
                    icons::FOLDER
                },
                12.0,
                theme.text_faint,
            ))
        })
        .when(!row.is_dir, |d| {
            d.child(ui::icon(icons::FILE, 12.0, theme.text_faint))
        })
        .child(
            // `.id(..)` (keyed on the row's own rel path, unique per row) so
            // `.tooltip(..)` — `StatefulInteractiveElement`-only in gpui
            // 0.2.2 — is available on this div.
            div()
                .id(SharedString::from(format!(
                    "file-row-name:{}",
                    row.rel_path.display()
                )))
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(ui::TEXT_SM))
                .text_color(name_color)
                .child(row.name.clone())
                .tooltip(ui::tooltip(row.rel_path.display().to_string())),
        )
        .when_some(trailing, |d, el| d.child(el))
}

/// The Files tab's selected-file diff pane state — loaded in the background
/// by `crate::app::loading` and kept in `WtmApp::selected_file_diff`, guarded
/// the same generation-counter way `WtmApp::details` already is (see that
/// module).
pub enum SelectedFileDiff {
    /// No file has been clicked in the tree yet.
    Unselected,
    Loading,
    /// The file has no uncommitted changes — deliberately distinct from
    /// `Unselected` so the panel can say so plainly instead of showing an
    /// empty box that looks like it just hasn't loaded yet.
    NoChanges,
    Changed(Vec<crate::diff_view::DiffDisplayRow>),
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, status: Option<FileStatus>) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            rel_path: PathBuf::from(name),
            is_dir,
            status,
        }
    }

    fn nested_entry(parent: &str, name: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            rel_path: Path::new(parent).join(name),
            is_dir,
            status: None,
        }
    }

    // ---------------- FileBrowserState bookkeeping ----------------

    #[test]
    fn new_state_needs_only_the_root_loaded() {
        let state = FileBrowserState::default();
        assert_eq!(state.dirs_needing_load(), vec![PathBuf::new()]);
    }

    #[test]
    fn toggle_expanded_flips_and_reports_new_state() {
        let mut state = FileBrowserState::default();
        let dir = PathBuf::from("src");
        assert!(!state.is_expanded(&dir));
        assert!(state.toggle_expanded(dir.clone()));
        assert!(state.is_expanded(&dir));
        assert!(!state.toggle_expanded(dir.clone()));
        assert!(!state.is_expanded(&dir));
    }

    #[test]
    fn toggle_generation_starts_at_zero_and_bumps_on_every_toggle() {
        let mut state = FileBrowserState::default();
        let dir = PathBuf::from("src");
        // Never toggled: 0, so a never-touched row's chevron element id
        // stays stable frame to frame (no spurious animation replay).
        assert_eq!(state.toggle_generation(&dir), 0);
        state.toggle_expanded(dir.clone());
        assert_eq!(state.toggle_generation(&dir), 1);
        state.toggle_expanded(dir.clone());
        assert_eq!(state.toggle_generation(&dir), 2);
        // A different directory's count is independent.
        assert_eq!(state.toggle_generation(&PathBuf::from("other")), 0);
    }

    #[test]
    fn collapsing_keeps_the_cached_listing() {
        let mut state = FileBrowserState::default();
        let dir = PathBuf::from("src");
        state.toggle_expanded(dir.clone());
        state.set_loaded(dir.clone(), vec![entry("lib.rs", false, None)]);
        state.toggle_expanded(dir.clone()); // collapse
        assert!(matches!(state.dir_state(&dir), Some(DirState::Loaded(_))));
        // Not re-requested just because it's collapsed and not currently
        // expanded (`dirs_needing_load` only reports the root here, which
        // has never been loaded in this test).
        assert!(!state.dirs_needing_load().contains(&dir));
    }

    #[test]
    fn dirs_needing_load_covers_root_and_expanded_unrequested_dirs() {
        let mut state = FileBrowserState::default();
        state.set_loaded(PathBuf::new(), vec![]);
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        state.toggle_expanded(a.clone());
        state.toggle_expanded(b.clone());
        state.set_loading(a.clone());

        let needing = state.dirs_needing_load();
        assert_eq!(needing, vec![b.clone()]);
    }

    #[test]
    fn dirs_needing_load_skips_dirs_with_any_recorded_state() {
        let mut state = FileBrowserState::default();
        state.set_loaded(PathBuf::new(), vec![]);
        let failed = PathBuf::from("broken");
        state.toggle_expanded(failed.clone());
        state.set_error(failed.clone(), "permission denied".to_string());
        assert!(state.dirs_needing_load().is_empty());
    }

    // ---------------- visible_rows ----------------

    #[test]
    fn visible_rows_is_empty_before_root_loads() {
        let state = FileBrowserState::default();
        assert!(visible_rows(&state).is_empty());
    }

    #[test]
    fn visible_rows_lists_root_entries_in_listing_order() {
        let mut state = FileBrowserState::default();
        state.set_loaded(
            PathBuf::new(),
            vec![
                entry("src", true, None),
                entry("Cargo.toml", false, Some(FileStatus::Modified)),
            ],
        );
        let rows = visible_rows(&state);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "src");
        assert_eq!(rows[0].depth, 0);
        assert!(rows[0].is_dir);
        assert_eq!(rows[1].name, "Cargo.toml");
        assert_eq!(rows[1].status, Some(FileStatus::Modified));
    }

    #[test]
    fn collapsed_directory_hides_its_children_entirely() {
        let mut state = FileBrowserState::default();
        state.set_loaded(PathBuf::new(), vec![entry("src", true, None)]);
        // "src" has a loaded listing but is not expanded — its children
        // must not appear.
        state.set_loaded(
            PathBuf::from("src"),
            vec![nested_entry("src", "lib.rs", false)],
        );
        let rows = visible_rows(&state);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "src");
    }

    #[test]
    fn expanded_directory_shows_children_indented_one_level() {
        let mut state = FileBrowserState::default();
        state.set_loaded(PathBuf::new(), vec![entry("src", true, None)]);
        state.toggle_expanded(PathBuf::from("src"));
        state.set_loaded(
            PathBuf::from("src"),
            vec![nested_entry("src", "lib.rs", false)],
        );

        let rows = visible_rows(&state);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "src");
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].name, "lib.rs");
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].rel_path, Path::new("src/lib.rs"));
    }

    #[test]
    fn expanded_directory_awaiting_its_listing_contributes_no_children_yet() {
        let mut state = FileBrowserState::default();
        state.set_loaded(PathBuf::new(), vec![entry("src", true, None)]);
        state.toggle_expanded(PathBuf::from("src"));
        state.set_loading(PathBuf::from("src"));

        let rows = visible_rows(&state);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "src");
        assert!(matches!(
            rows[0].dir,
            Some(DirRowState {
                expanded: true,
                state: Some(DirState::Loading),
                ..
            })
        ));
    }

    #[test]
    fn status_by_path_is_cached_across_expansions_and_cleared_on_invalidate() {
        let mut state = FileBrowserState::default();
        assert!(state.status_by_path().is_none());

        let map = Arc::new(HashMap::from([(
            "src/lib.rs".to_string(),
            FileStatus::Modified,
        )]));
        state.set_status_by_path(map.clone());
        state.toggle_expanded(PathBuf::from("src"));
        state.set_loaded(PathBuf::new(), vec![entry("src", true, None)]);
        state.select_file(PathBuf::from("src/lib.rs"));

        assert!(Arc::ptr_eq(&state.status_by_path().unwrap(), &map));

        // Invalidating drops status cache and directory listings, but preserves
        // expansion and selection so re-entering Files tab restores user view.
        state.invalidate();
        assert!(state.status_by_path().is_none());
        assert!(state.dir_state(Path::new("")).is_none());
        assert!(state.is_expanded(Path::new("src")));
        assert_eq!(state.selected_file(), Some(Path::new("src/lib.rs")));
        assert_eq!(
            state.dirs_needing_load(),
            vec![PathBuf::new(), PathBuf::from("src")]
        );
    }

    #[test]
    fn forget_pending_loads_clears_only_loading_dirs_and_rebuilds_rows() {
        let mut state = FileBrowserState::default();
        state.set_loaded(PathBuf::new(), vec![entry("src", true, None)]);
        state.toggle_expanded(PathBuf::from("src"));
        state.set_loading(PathBuf::from("src"));
        assert!(state.flat_rows()[0].dir.as_ref().unwrap().loading);

        state.forget_pending_loads();
        assert!(matches!(
            state.dir_state(Path::new("")),
            Some(DirState::Loaded(_))
        ));
        assert!(state.dir_state(Path::new("src")).is_none());
        assert!(!state.flat_rows()[0].dir.as_ref().unwrap().loading);
        assert_eq!(state.dirs_needing_load(), vec![PathBuf::from("src")]);
    }

    // ---------------- status_label ----------------

    #[test]
    fn status_label_is_lowercase_and_distinct() {
        let labels = [
            FileStatus::Modified,
            FileStatus::Added,
            FileStatus::Deleted,
            FileStatus::Renamed,
            FileStatus::Untracked,
            FileStatus::Conflicted,
        ]
        .map(status_label);
        let mut sorted = labels.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            labels.len(),
            "labels must be distinct: {labels:?}"
        );
        for label in labels {
            assert_eq!(label, label.to_lowercase());
        }
    }

    #[test]
    fn cached_flat_rows_match_visible_rows_and_update_on_expand_collapse() {
        let mut state = FileBrowserState::default();
        state.set_loaded(
            PathBuf::new(),
            vec![
                entry("src", true, None),
                entry("README.md", false, Some(FileStatus::Modified)),
            ],
        );
        assert_eq!(state.flat_rows().len(), 2);
        assert_eq!(state.flat_rows()[0].name.as_ref(), "src");
        assert_eq!(state.flat_rows()[0].dir.as_ref().unwrap().toggle_gen, 0);

        state.toggle_expanded(PathBuf::from("src"));
        state.set_loaded(
            PathBuf::from("src"),
            vec![
                nested_entry("src", "lib.rs", false),
                nested_entry("src", "main.rs", false),
            ],
        );
        assert_eq!(state.flat_rows().len(), 4);
        assert_eq!(state.flat_rows()[0].dir.as_ref().unwrap().toggle_gen, 1);
        assert_eq!(state.flat_rows()[1].name.as_ref(), "lib.rs");
        assert_eq!(state.flat_rows()[1].depth, 1);
        assert_eq!(state.flat_rows()[2].name.as_ref(), "main.rs");

        // Collapsing drops children immediately from cached flat_rows.
        state.toggle_expanded(PathBuf::from("src"));
        assert_eq!(state.flat_rows().len(), 2);
        assert_eq!(state.flat_rows()[0].dir.as_ref().unwrap().toggle_gen, 2);
        assert!(!state.flat_rows()[0].dir.as_ref().unwrap().expanded);
    }

    #[test]
    fn flat_rows_stress_2000_entries_rebuilds_quickly() {
        let mut state = FileBrowserState::default();
        let dirs: Vec<FileEntry> = (0..20)
            .map(|d| entry(&format!("pkg-{d}"), true, None))
            .collect();
        state.set_loaded(PathBuf::new(), dirs);
        for d in 0..20 {
            let parent = format!("pkg-{d}");
            let children: Vec<FileEntry> = (0..100)
                .map(|f| nested_entry(&parent, &format!("file_{f}.rs"), false))
                .collect();
            state.toggle_expanded(PathBuf::from(&parent));
            state.set_loaded(PathBuf::from(&parent), children);
        }
        assert_eq!(state.flat_rows().len(), 20 + 20 * 100);
        let start = std::time::Instant::now();
        // Reading cached flat_rows on scroll is O(1) slice borrow.
        let count = state.flat_rows().len();
        let elapsed = start.elapsed();
        assert_eq!(count, 2020);
        assert!(elapsed < std::time::Duration::from_millis(5));
    }
}
