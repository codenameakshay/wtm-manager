//! The worktree list: the app's main surface.
//!
//! Each row answers two questions: which worktree is this, and what state is it
//! in? The mark in front carries the state in shape and color, and the second
//! line says it in words. Everything else is on the worktree's page
//! ([`crate::detail_panel`]), unless the list has the window to itself: then
//! there is room for the path and the commit too.
//!
//! Nothing here touches git: rows are [`WorktreeInfo`] values loaded by
//! [`crate::data`].

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{div, px, AnyElement, App, Div, FontWeight, Hsla, SharedString, Stateful};
use wtm::model::{WorktreeInfo, WorktreeStatus};

use crate::assets::icons;
use crate::detail_panel::truncate_path_tail;
use crate::theme::{Theme, LIST_ROW_HEIGHT, SPACE_12, SPACE_2, SPACE_4, SPACE_8};
use crate::ui;

/// The square in front of a row that holds its mark, or its checkbox.
pub const MARK_SIZE: f32 = 16.0;

/// From here on a row also shows its path and commit.
const WIDE_ROW: f32 = 520.0;

/// How the worktree list orders its rows, selectable via the list
/// toolbar's sort control (`app::chrome::render_sort_control`). Persisted
/// on [`crate::prefs::Prefs::sort_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortMode {
    /// Main worktree first, then every other row alphabetically by branch
    /// (case-insensitive) — the list's original ordering.
    #[default]
    Name,
    /// Main worktree first, then most-recently-committed-to first.
    Recent,
    /// Main worktree first, then whichever rows most need attention:
    /// dirty, then ahead/behind an upstream, then clean.
    Status,
}

impl SortMode {
    /// Every mode, in the order the toolbar's segmented control shows them.
    pub const ALL: [SortMode; 3] = [SortMode::Name, SortMode::Recent, SortMode::Status];
}

/// Label for `mode` in the toolbar's sort control.
pub fn sort_mode_label(mode: SortMode) -> &'static str {
    match mode {
        SortMode::Name => "Name",
        SortMode::Recent => "Recent",
        SortMode::Status => "Status",
    }
}

/// Sort `rows` per `mode`, in place.
///
/// The main worktree is always pinned first, in every mode: it is the
/// repository's anchor — what nearly every other worktree branches from,
/// and the one row every repo-scoped action (Prune, the config file
/// Settings can reveal) implicitly concerns — not just another row that
/// happens to alphabetize first or was committed to most recently. Burying
/// it under a feature branch touched five minutes ago would make the one
/// row users most reliably orient around the *least* discoverable one, in
/// exactly the mode (`Recent`) where that would happen most often.
///
/// `activity` (HEAD commit unix-time by worktree path, from
/// `data::worktree_activity`) drives `Recent`'s ordering only; `Status`
/// reads a row's own `status` field, `Name` neither. Any of those can be
/// incomplete (activity still loading, status not yet computed) — a row
/// missing the active mode's key sorts after every row that has one,
/// never into some arbitrary position, so a partially-loaded list reads as
/// "the unknowns are at the bottom" rather than looking scrambled.
pub fn sort_rows(rows: &mut [WorktreeInfo], mode: SortMode, activity: &HashMap<PathBuf, i64>) {
    // `sort_by_cached_key` computes each row's key exactly once (rather than
    // re-lowercasing a branch name on every comparison a plain `sort_by`
    // makes), then sorts from the cached values. The leading `bool` pins the
    // main worktree first in every mode — at most one row is ever
    // `is_main`, so this ordering is always well-defined.
    rows.sort_by_cached_key(|info| {
        let name = name_key(info);
        match mode {
            SortMode::Name => (!info.is_main, 0u8, std::cmp::Reverse(0), name),
            SortMode::Recent => {
                let (unknown, ts) = recent_key(info, activity);
                (!info.is_main, unknown as u8, ts, name)
            }
            SortMode::Status => (!info.is_main, status_key(info), std::cmp::Reverse(0), name),
        }
    });
}

/// Case-insensitive branch/display name — `Name`'s own primary key, and
/// the tie-break every other mode falls back to so two rows with an
/// otherwise-equal key still land in a stable, predictable order.
fn name_key(info: &WorktreeInfo) -> String {
    info.display_name().to_lowercase()
}

/// `Recent`'s sort key: a worktree with known activity always sorts before
/// one without (the `bool` component), and within "known" a later
/// (more recent) timestamp sorts first — `Reverse` turns the ordinary
/// ascending comparison `sort_by` performs into "largest first" without a
/// second, separately-reasoned comparator.
fn recent_key(
    info: &WorktreeInfo,
    activity: &HashMap<PathBuf, i64>,
) -> (bool, std::cmp::Reverse<i64>) {
    match activity.get(&info.path) {
        Some(&t) => (false, std::cmp::Reverse(t)),
        None => (true, std::cmp::Reverse(i64::MIN)),
    }
}

/// `Status`'s sort key: needs-attention rows first. `dirty` outranks
/// ahead/behind (uncommitted work is more at risk of being lost than a
/// commit that simply hasn't been pushed/pulled yet), which outranks a
/// clean-or-unknown row. Unknown status (not yet computed) is folded into
/// the same bucket as clean rather than treated as urgent — claiming a row
/// needs attention before its status has even been computed would be a
/// guess, not a fact.
fn status_key(info: &WorktreeInfo) -> u8 {
    match &info.status {
        Some(status) if status.dirty => 0,
        Some(status)
            if status.ahead.is_some_and(|n| n > 0) || status.behind.is_some_and(|n| n > 0) =>
        {
            1
        }
        _ => 2,
    }
}

/// A status in words, most urgent first: what is not safe yet, then how far the
/// branch is from its remote, then whether the worktree is done.
fn status_words(status: &WorktreeStatus) -> Vec<String> {
    let count = |n: Option<usize>, what: &str| n.filter(|n| *n > 0).map(|n| format!("{n} {what}"));
    let flag = |on: bool, word: &str| on.then(|| word.to_string());
    [
        flag(status.dirty, &format!("{} changed", status.dirty_count)),
        count(status.ahead, "to push"),
        count(status.behind, "to pull"),
        flag(status.upstream_gone, "upstream gone"),
        flag(status.merged, "merged"),
        flag(status.new, "new"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// A row's state in words, for the screen and for screen readers.
///
/// A status that is not known is never called clean: that is the one wrong
/// answer here.
pub(crate) fn status_text(info: &WorktreeInfo, awaiting_status: bool, separator: &str) -> String {
    let Some(status) = info.status.as_ref().filter(|_| !info.is_missing) else {
        return match (info.is_missing, awaiting_status) {
            (true, _) => "folder missing",
            (false, true) => "checking…",
            (false, false) => "status unknown",
        }
        .to_string();
    };
    let words = status_words(status);
    if words.is_empty() {
        return "clean".to_string();
    }
    words.join(separator)
}

/// The mark in front of a worktree: what most deserves attention about it.
pub(crate) fn mark(info: &WorktreeInfo, theme: &Theme) -> (&'static str, Hsla) {
    let status = info.status.as_ref();
    let is = |flag: fn(&WorktreeStatus) -> bool| status.is_some_and(flag);
    if info.is_missing {
        (icons::WARNING, theme.danger)
    } else if is(|s| s.dirty) {
        (icons::PENCIL, theme.warning)
    } else if info.is_main {
        (icons::HOUSE, theme.text_muted)
    } else if is(|s| s.merged) {
        (icons::GIT_MERGE, theme.success_muted)
    } else if is(|s| s.upstream_gone) {
        (icons::CIRCLE_SLASH, theme.danger)
    } else if is(|s| s.ahead.is_some_and(|n| n > 0)) {
        (icons::ARROW_UP, theme.info)
    } else if is(|s| s.behind.is_some_and(|n| n > 0)) {
        (icons::ARROW_DOWN, theme.info)
    } else {
        (icons::GIT_BRANCH, theme.text_faint)
    }
}

/// What a screen reader says for a row: everything it shows and the full path,
/// without the colors that carry meaning on screen.
fn row_name(info: &WorktreeInfo, awaiting_status: bool, trailing: Option<&str>) -> String {
    let mut parts = vec![info.display_name().to_string()];
    if info.is_main {
        parts.push("main worktree".to_string());
    }
    if info.is_locked {
        parts.push("locked".to_string());
    }
    parts.push(status_text(info, awaiting_status, ", "));
    parts.push(ui::display_path(&info.path));
    parts.extend(trailing.map(str::to_string));
    parts.join(", ")
}

/// Everything about a row that is not the worktree itself.
pub struct RowView {
    pub selected: bool,
    pub awaiting_status: bool,
    /// On the right: the age of the last commit, or a host's disk usage.
    /// `None` while it is not known, which shows nothing.
    pub trailing: Option<String>,
    /// How wide the row is, in points.
    pub width: f32,
    /// Leave the mark's place to the caller's checkbox: always, or while the
    /// pointer is over the group with this name.
    pub checkbox: bool,
    pub group: SharedString,
}

/// One worktree. The caller adds the click handling, so this module does not
/// need to know the app's state.
pub fn render_row(
    info: &WorktreeInfo,
    row_ix: usize,
    view: RowView,
    theme: &Theme,
) -> Stateful<Div> {
    let trailing = view.trailing.as_deref();
    let name = row_name(info, view.awaiting_status, trailing);
    let status = status_text(info, view.awaiting_status, " · ");
    let (icon, color) = mark(info, theme);
    let where_at = (view.width >= WIDE_ROW).then(|| {
        // The end of a path is the part that tells worktrees apart, so it is
        // the start that gives way.
        let room = view.width - 200.0 - status.chars().count() as f32 * ui::CHAR_WIDTH_APPROX;
        let path = ui::display_path(&info.path);
        let path = truncate_path_tail(&path, (room / ui::CHAR_WIDTH_APPROX).max(12.0) as usize);
        (path, info.head.clone().unwrap_or_default())
    });

    ui::row(("worktree", row_ix), name, view.selected, theme)
        .h(px(LIST_ROW_HEIGHT))
        .flex()
        .items_center()
        .gap(px(SPACE_12))
        .child(
            div()
                .size(px(MARK_SIZE))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .when(view.checkbox, |this| this.opacity(0.0))
                .group_hover(view.group, |style| style.opacity(0.0))
                .child(ui::icon(icon, 14.0, color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(SPACE_2))
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap(px(SPACE_4))
                        .line_height(px(18.0))
                        .child(
                            div()
                                .id(("worktree-name", row_ix))
                                .min_w_0()
                                .truncate()
                                .text_size(px(ui::TEXT_BASE))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(info.display_name().to_string())
                                .tooltip(ui::tooltip(format!(
                                    "{}\n{}",
                                    info.display_name(),
                                    info.path.display()
                                ))),
                        )
                        .when(info.is_locked, |this| {
                            this.child(ui::icon(icons::LOCK, 11.0, theme.text_faint))
                        }),
                )
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .overflow_hidden()
                        .items_center()
                        .gap(px(SPACE_12))
                        .line_height(px(16.0))
                        .text_size(px(ui::TEXT_SM))
                        .text_color(theme.text_muted)
                        .child(div().min_w_0().truncate().child(status))
                        .when_some(where_at, |this, (path, head)| {
                            this.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(theme.font_mono)
                                    .text_color(theme.text_faint)
                                    .child(path),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(theme.font_mono)
                                    .text_color(theme.text_ghost)
                                    .child(head),
                            )
                        }),
                ),
        )
        .when_some(view.trailing, |this, trailing| {
            this.child(
                div()
                    .flex_none()
                    .text_size(px(ui::TEXT_XS))
                    .text_color(theme.text_faint)
                    .child(trailing),
            )
        })
}

/// How many worktrees there are, or "N of M" while a filter hides some.
///
/// `announce` is for typing in the filter. Otherwise the count would be read
/// out again each time a dialog closes and the list comes back.
pub fn render_header(shown: usize, total: usize, announce: bool, cx: &App) -> impl IntoElement {
    let theme = Theme::of(cx);
    let count_text = if shown == total {
        match total {
            1 => "1 worktree".to_string(),
            n => format!("{n} worktrees"),
        }
    } else {
        format!("{shown} of {total} worktrees")
    };

    div()
        .flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(SPACE_8))
        .text_size(px(ui::TEXT_SM))
        .text_color(theme.text_muted)
        .child(
            if announce {
                ui::announces(div(), "worktree-count", count_text.clone(), false)
            } else {
                ui::reads_as(div(), "worktree-count", count_text.clone())
            }
            .min_w_0()
            .truncate()
            .child(count_text),
        )
}

/// Shown in place of the list when a repository has no worktrees — the
/// first thing a new user of this repo sees, so it gets the full
/// `ui::empty_state` treatment (icon, headline, hint, and an action) rather
/// than two lines of grey text in a void.
///
/// `action` is built by the caller (`app::chrome::WtmApp::render_list`),
/// which owns the `Context<WtmApp>` a real "New Worktree" click handler
/// needs — this module renders `WorktreeInfo` values with no such context
/// (see the module doc) and never will. An empty state whose next action is
/// one click away is the highest-value delight this app has: a brand-new
/// user's very first screen is otherwise a dead end until they discover the
/// sidebar button or the `⌘N` shortcut on their own.
pub fn render_empty(action: AnyElement, cx: &App) -> impl IntoElement {
    let theme = Theme::of(cx);
    ui::empty_state(
        icons::GIT_BRANCH,
        "No worktrees yet",
        "Create one from a branch to get started.",
        Some(action),
        &theme,
    )
}

/// Shown when no repository is selected at all. Same action-slot wiring as
/// [`render_empty`].
pub fn render_no_repo(action: AnyElement, cx: &App) -> impl IntoElement {
    let theme = Theme::of(cx);
    ui::empty_state(
        icons::FOLDER_OPEN,
        "No repository open",
        "Choose the folder that holds your Git repositories, or drop it here.",
        Some(action),
        &theme,
    )
}

#[cfg(test)]
mod row_tests {
    use super::*;

    fn worktree(status: Option<WorktreeStatus>) -> WorktreeInfo {
        WorktreeInfo {
            name: "x".into(),
            path: PathBuf::from("/tmp/x"),
            branch: Some("x".into()),
            head: None,
            is_main: false,
            is_missing: false,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status,
        }
    }

    #[test]
    fn every_status_has_words_and_the_urgent_one_comes_first() {
        let all = WorktreeStatus {
            dirty: true,
            dirty_count: 3,
            ahead: Some(1),
            behind: Some(2),
            upstream_gone: true,
            merged: true,
            new: true,
            unique_commits: None,
        };
        assert_eq!(
            status_text(&worktree(Some(all)), false, " · "),
            "3 changed · 1 to push · 2 to pull · upstream gone · merged · new"
        );
        let even = WorktreeStatus {
            ahead: Some(0),
            behind: Some(0),
            ..Default::default()
        };
        assert_eq!(status_text(&worktree(Some(even)), false, ", "), "clean");
    }

    #[test]
    fn a_status_that_is_not_known_is_never_called_clean() {
        let mut info = worktree(None);
        assert_eq!(status_text(&info, true, ", "), "checking…");
        assert_eq!(status_text(&info, false, ", "), "status unknown");
        info.status = Some(WorktreeStatus::default());
        info.is_missing = true;
        assert_eq!(status_text(&info, false, ", "), "folder missing");
    }

    #[test]
    fn the_mark_shows_what_can_be_lost_before_anything_else() {
        let theme = Theme::dark();
        let done = WorktreeStatus {
            merged: true,
            upstream_gone: true,
            ..Default::default()
        };
        let mut info = worktree(Some(done.clone()));
        assert_eq!(mark(&info, &theme).0, icons::GIT_MERGE);
        info.status = Some(WorktreeStatus {
            dirty: true,
            dirty_count: 1,
            ..done
        });
        assert_eq!(mark(&info, &theme).0, icons::PENCIL);
        info.is_main = true;
        assert_eq!(
            mark(&info, &theme).0,
            icons::PENCIL,
            "main can be dirty too"
        );
        info.is_missing = true;
        assert_eq!(mark(&info, &theme).0, icons::WARNING);
    }
}

#[cfg(test)]
mod sort_tests {
    use super::*;

    /// A worktree with a given name/main-ness and, optionally, a status.
    /// `path` is always `/tmp/<name>` — unique per name, which is all
    /// `sort_rows`'s `activity` lookup (keyed by path) needs.
    fn wt(name: &str, is_main: bool, status: Option<WorktreeStatus>) -> WorktreeInfo {
        WorktreeInfo {
            name: name.to_string(),
            path: PathBuf::from(format!("/tmp/{name}")),
            branch: Some(name.to_string()),
            head: None,
            is_main,
            is_missing: false,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status,
        }
    }

    fn clean() -> WorktreeStatus {
        WorktreeStatus {
            dirty: false,
            dirty_count: 0,
            ahead: None,
            behind: None,
            upstream_gone: false,
            merged: false,
            new: false,
            unique_commits: None,
        }
    }

    fn dirty() -> WorktreeStatus {
        WorktreeStatus {
            dirty: true,
            dirty_count: 3,
            ..clean()
        }
    }

    fn behind(n: usize) -> WorktreeStatus {
        WorktreeStatus {
            behind: Some(n),
            ..clean()
        }
    }

    fn names(rows: &[WorktreeInfo]) -> Vec<&str> {
        rows.iter().map(|r| r.display_name()).collect()
    }

    #[test]
    fn name_mode_pins_main_first_then_sorts_alphabetically_case_insensitively() {
        let mut rows = vec![
            wt("zebra", false, None),
            wt("main", true, None),
            wt("Apple", false, None),
            wt("banana", false, None),
        ];
        sort_rows(&mut rows, SortMode::Name, &HashMap::new());
        assert_eq!(names(&rows), vec!["main", "Apple", "banana", "zebra"]);
    }

    #[test]
    fn recent_mode_pins_main_first_then_orders_by_most_recent_commit() {
        let mut rows = vec![
            wt("old", false, None),
            wt("main", true, None),
            wt("new", false, None),
            wt("mid", false, None),
        ];
        let activity: HashMap<PathBuf, i64> = HashMap::from([
            (PathBuf::from("/tmp/old"), 100),
            (PathBuf::from("/tmp/new"), 300),
            (PathBuf::from("/tmp/mid"), 200),
        ]);
        sort_rows(&mut rows, SortMode::Recent, &activity);
        assert_eq!(names(&rows), vec!["main", "new", "mid", "old"]);
    }

    #[test]
    fn recent_mode_puts_unknown_activity_after_every_known_row() {
        let mut rows = vec![
            wt("no-data", false, None),
            wt("main", true, None),
            wt("has-data", false, None),
        ];
        let activity: HashMap<PathBuf, i64> = HashMap::from([(PathBuf::from("/tmp/has-data"), 42)]);
        sort_rows(&mut rows, SortMode::Recent, &activity);
        assert_eq!(names(&rows), vec!["main", "has-data", "no-data"]);
    }

    #[test]
    fn status_mode_pins_main_first_then_dirty_then_ahead_behind_then_clean() {
        let mut rows = vec![
            wt("clean-one", false, Some(clean())),
            wt("main", true, Some(dirty())), // even a dirty main worktree stays first
            wt("stale", false, Some(behind(3))),
            wt("wip", false, Some(dirty())),
            wt("unknown", false, None),
        ];
        sort_rows(&mut rows, SortMode::Status, &HashMap::new());
        assert_eq!(
            names(&rows),
            vec!["main", "wip", "stale", "clean-one", "unknown"]
        );
    }

    #[test]
    fn status_mode_treats_unknown_status_the_same_as_clean_not_as_urgent() {
        let mut rows = vec![
            wt("main", true, None),
            wt("unknown", false, None),
            wt("dirty-one", false, Some(dirty())),
        ];
        sort_rows(&mut rows, SortMode::Status, &HashMap::new());
        // `unknown` must not jump ahead of a genuinely dirty row just
        // because its status hasn't been computed yet.
        assert_eq!(names(&rows), vec!["main", "dirty-one", "unknown"]);
    }

    #[test]
    fn every_mode_keeps_the_main_worktree_first_regardless_of_its_own_data() {
        // Main is alphabetically last, least recently active, and dirty —
        // the worst case for every other key — and must still stay first.
        let make = || {
            vec![
                wt("aardvark", false, Some(clean())),
                wt("zzz-main", true, Some(dirty())),
            ]
        };
        let activity: HashMap<PathBuf, i64> =
            HashMap::from([(PathBuf::from("/tmp/aardvark"), 1_000_000)]);

        for mode in SortMode::ALL {
            let mut rows = make();
            sort_rows(&mut rows, mode, &activity);
            assert_eq!(
                rows[0].name, "zzz-main",
                "main must sort first under {mode:?}"
            );
        }
    }
}
