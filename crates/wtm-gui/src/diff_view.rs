//! Inline rendering of a [`FileDiff`]: unified-diff hunks with a line-number
//! gutter, the same visual language `git diff` output uses, drawn straight
//! into the detail panel instead of shelling out to a pager.
//!
//! Everything here is pure rendering over already-loaded data — no git, no
//! background spawn, no `Context<WtmApp>` — in the same spirit as
//! [`crate::detail_panel`] and [`crate::file_browser`]'s tree rendering.
//! Pre-flattened [`DiffDisplayRow`] items are rendered at fixed
//! [`DIFF_ROW_HEIGHT`] by [`render_display_row`] (and [`render_file_header`]
//! when a caller attaches click-to-collapse) inside a caller-owned
//! `gpui::uniform_list`.
//!
//! ## Long lines
//!
//! Each diff code line renders at fixed [`DIFF_ROW_HEIGHT`] with its text
//! column set to `.flex_1().min_w_0().overflow_x_scroll().whitespace_nowrap()`
//! and `restrict_scroll_to_axis = Some(true)` (see
//! [`restrict_scroll_to_horizontal_axis`]). That keeps every row a uniform
//! height for `uniform_list` virtualization while letting long lines scroll
//! horizontally in place instead of wrapping (which would break fixed-height
//! virtualization and misalign the line-number gutter) or silently clipping,
//! and ensures vertical wheel input always bubbles to the enclosing
//! `uniform_list`.

use std::collections::HashSet;

use gpui::prelude::*;
use gpui::{div, px, svg, AnyElement, Div, Hsla, Role, SharedString, Stateful};

use crate::assets::icons;
use crate::data::{DiffLineKind, FileDiff, FileStatus};
use crate::file_browser::{status_color, status_label};
use crate::theme::{Theme, RADIUS_CONTROL, SPACE_16, SPACE_24, SPACE_4, SPACE_6, SPACE_8};
use crate::ui;

/// Fixed height of every row in a virtualized diff [`gpui::uniform_list`].
/// Every display row kind (file header, hunk header, code line, notice banner,
/// inter-file spacer) renders at this exact height so virtual scroll geometry
/// stays exact across thousands of lines.
pub const DIFF_ROW_HEIGHT: f32 = 24.0;

/// Horizontal padding inside a gutter column, both sides combined.
const GUTTER_PADDING: f32 = 10.0;

/// Opts an `.overflow_x_scroll()` element out of gpui 0.2.2's default "either
/// axis" wheel routing.
///
/// `elements/div.rs`'s scroll-wheel handler never calls `stop_propagation()`,
/// so a wheel event always keeps bubbling up to the Changes tab's own
/// `.overflow_y_scroll()` in `app/chrome.rs` regardless of this element —
/// that part already works. The actual bug: without this, the *same* pure
/// vertical delta that reaches this element also gets reinterpreted as
/// horizontal input here, because its `overflow.x == Scroll` while its
/// `overflow.y != Scroll`. So every wheel tick that lands on a diff body
/// (see the module doc's "Long lines" section — these fill most of the
/// panel) also yanks that diff sideways, and with a whole tab of stacked
/// diff bodies, that turns an intended vertical scroll into a distracting
/// horizontal jitter that reads as "scrolling doesn't work" even though the
/// ancestor's offset is quietly moving too. `restrict_scroll_to_axis` stops
/// this element from repurposing vertical input as horizontal, so a
/// vertical wheel gesture over a diff body only ever moves the ancestor.
///
/// `restrict_scroll_to_axis` is gpui's own documented opt-in fix
/// (`gpui::Style::restrict_scroll_to_axis`), but there is no `Styled`
/// builder method for it — every other builder (`.overflow_x_scroll()`,
/// `.debug_below()`, …) is just sugar over poking the field on
/// `StyleRefinement` through `Styled::style()`, so this does the same thing
/// by hand. A genuine horizontal gesture (non-zero `delta.x`, which is what
/// a real trackpad swipe or Shift+wheel produces) is untouched — this only
/// changes what happens when `delta.x` is zero.
fn restrict_scroll_to_horizontal_axis<E: Styled>(mut element: E) -> E {
    element.style().restrict_scroll_to_axis = Some(true);
    element
}

/// Number of characters needed to print the largest line number appearing
/// anywhere in `diff`'s hunks — so a 9-line file's gutter isn't as wide as a
/// 12,000-line file's, and a 12,000-line file's numbers don't get clipped by
/// a gutter sized for 3 digits. `1` for a diff with no line numbers at all
/// (e.g. no hunks), so [`gutter_width`] never computes a zero-width column.
fn gutter_digits(diff: &FileDiff) -> usize {
    let max = diff
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .flat_map(|l| [l.old_lineno, l.new_lineno])
        .flatten()
        .max()
        .unwrap_or(1);
    max.to_string().len().max(1)
}

/// Pixel width of one gutter column sized for `digits` characters — see
/// [`ui::CHAR_WIDTH_APPROX`]'s doc for why this is an estimate, not a
/// measurement.
fn gutter_width(digits: usize) -> f32 {
    GUTTER_PADDING + digits as f32 * ui::CHAR_WIDTH_APPROX
}

/// The `+`/`-`/` ` origin marker `git diff` prints before each line. Kept in
/// its own fixed column in the gutter rather than prefixed onto the line's
/// own text, so a line that itself starts with `+` or `-` (a shell script, a
/// diff-of-a-diff) can never be confused with the marker.
fn line_marker(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Added => "+",
        DiffLineKind::Removed => "-",
        DiffLineKind::Context => " ",
    }
}

/// Text for one gutter cell: the line number, or blank when this side of the
/// diff has none (an added line has no old number; a removed line has no
/// new one).
fn lineno_cell(n: Option<u32>) -> String {
    n.map(|n| n.to_string()).unwrap_or_default()
}

/// Background wash for a line's kind — `theme.diff_add_wash`/
/// `diff_del_wash`, not an ad-hoc tint: washing the *background* and
/// tinting only the `+`/`-` marker ([`marker_color`]) is what keeps a long
/// diff's body text readable, rather than coloring the whole line's text.
/// `None` for context lines — they get no tint at all, not even a neutral
/// one, so the eye lands on what changed.
fn line_tint(kind: DiffLineKind, theme: &Theme) -> Option<Hsla> {
    match kind {
        DiffLineKind::Added => Some(theme.diff_add_wash),
        DiffLineKind::Removed => Some(theme.diff_del_wash),
        DiffLineKind::Context => None,
    }
}

fn marker_color(kind: DiffLineKind, theme: &Theme) -> Hsla {
    match kind {
        DiffLineKind::Added => theme.diff_add,
        DiffLineKind::Removed => theme.diff_del,
        DiffLineKind::Context => theme.text_ghost,
    }
}

/// One pre-flattened, fixed-height row rendered by a virtualized diff
/// `uniform_list`. Building this vector once when diffs arrive (or when a file
/// is collapsed/expanded) moves per-file `gutter_digits` scans and hunk
/// traversal out of `render()`, so scrolling a 10,000+ line diff mounts only
/// the ~30 visible rows per frame.
#[derive(Debug, Clone, PartialEq)]
pub enum DiffDisplayRow {
    /// Blank 24px separator between consecutive files in the Changes tab.
    FileSpacer,
    FileHeader {
        path: SharedString,
        status: FileStatus,
        collapsed: bool,
        collapsible: bool,
    },
    TruncatedBanner,
    EmptyNote(&'static str),
    HunkHeader {
        header: SharedString,
        /// First row inside this file's bordered diff body.
        is_first: bool,
        /// Last row inside this file's bordered diff body.
        is_last: bool,
    },
    Line {
        kind: DiffLineKind,
        old_lineno: Option<u32>,
        new_lineno: Option<u32>,
        /// Precomputed pixel width of each line-number gutter column for this
        /// file so scrolling never rescans hunks to measure gutter digits.
        gutter_px: f32,
        text: SharedString,
        /// Last row inside this file's bordered diff body.
        is_last: bool,
    },
}

/// Flatten a single [`FileDiff`] (used by the Files tab's selected-file diff
/// pane) into fixed-height [`DiffDisplayRow`]s.
pub fn flatten_diff(diff: &FileDiff) -> Vec<DiffDisplayRow> {
    let mut out = Vec::new();
    push_flattened_file(diff, false, false, &mut out);
    out
}

/// Flatten every [`FileDiff`] in the Changes tab into one contiguous
/// [`Vec<DiffDisplayRow>`], omitting body rows for any file path present in
/// `collapsed` and inserting a [`DiffDisplayRow::FileSpacer`] between files.
pub fn flatten_diffs(diffs: &[FileDiff], collapsed: &HashSet<String>) -> Vec<DiffDisplayRow> {
    let mut out = Vec::new();
    for (file_ix, diff) in diffs.iter().enumerate() {
        if file_ix > 0 {
            out.push(DiffDisplayRow::FileSpacer);
        }
        let is_collapsed = collapsed.contains(&diff.path);
        push_flattened_file(diff, true, is_collapsed, &mut out);
    }
    out
}

fn push_flattened_file(
    diff: &FileDiff,
    collapsible: bool,
    collapsed: bool,
    out: &mut Vec<DiffDisplayRow>,
) {
    out.push(DiffDisplayRow::FileHeader {
        path: SharedString::from(diff.path.clone()),
        status: diff.status,
        collapsed,
        collapsible,
    });
    if collapsed {
        return;
    }
    if diff.truncated {
        out.push(DiffDisplayRow::TruncatedBanner);
    }
    if diff.binary {
        out.push(DiffDisplayRow::EmptyNote("Binary file, no preview"));
        return;
    }
    if diff.hunks.is_empty() {
        out.push(DiffDisplayRow::EmptyNote(
            "No line changes to show for this file",
        ));
        return;
    }

    let gutter_px = gutter_width(gutter_digits(diff));
    let total_body_rows: usize = diff.hunks.iter().map(|h| 1 + h.lines.len()).sum();
    let mut body_ix = 0usize;
    for hunk in &diff.hunks {
        let is_first = body_ix == 0;
        let is_last = body_ix + 1 == total_body_rows;
        out.push(DiffDisplayRow::HunkHeader {
            header: SharedString::from(hunk.header.clone()),
            is_first,
            is_last,
        });
        body_ix += 1;
        for line in &hunk.lines {
            let is_last = body_ix + 1 == total_body_rows;
            out.push(DiffDisplayRow::Line {
                kind: line.kind,
                old_lineno: line.old_lineno,
                new_lineno: line.new_lineno,
                gutter_px,
                text: SharedString::from(ui::non_empty_or_space(&line.text).to_string()),
                is_last,
            });
            body_ix += 1;
        }
    }
}

/// The Changes tab's data, loaded in the background by `crate::app::loading`
/// and kept in `WtmApp::changes`, guarded by `details_generation` the same
/// way `WtmApp::details` already is.
pub enum ChangesState {
    Loading,
    Loaded(Vec<FileDiff>),
    Error(String),
}

/// Render a single pre-flattened [`DiffDisplayRow`] at fixed
/// [`DIFF_ROW_HEIGHT`] for a virtualized `uniform_list`.
///
/// For collapsible [`DiffDisplayRow::FileHeader`] rows, callers that want
/// click-to-collapse should inspect the row or call [`render_file_header`]
/// directly to attach their `.on_click(..)` handler (since `diff_view` owns
/// no `Context<WtmApp>`).
pub fn render_display_row(row_ix: usize, row: &DiffDisplayRow, theme: &Theme) -> AnyElement {
    let row_id = ("diff-row", row_ix);
    match row {
        DiffDisplayRow::FileSpacer => div().h(px(DIFF_ROW_HEIGHT)).w_full().into_any_element(),
        DiffDisplayRow::FileHeader {
            path,
            status,
            collapsed,
            collapsible,
        } => render_file_header(row_ix, path, *status, *collapsed, *collapsible, theme)
            .role(Role::Heading)
            .into_any_element(),
        DiffDisplayRow::TruncatedBanner => truncated_banner(row_id, theme).into_any_element(),
        DiffDisplayRow::EmptyNote(text) => {
            inline_empty_note(row_id, text, theme).into_any_element()
        }
        DiffDisplayRow::HunkHeader {
            header,
            is_first,
            is_last,
        } => ui::reads_as(
            render_hunk_header(header.clone(), *is_first, *is_last, theme),
            row_id,
            header.clone(),
        )
        .into_any_element(),
        DiffDisplayRow::Line {
            kind,
            old_lineno,
            new_lineno,
            gutter_px,
            text,
            is_last,
        } => ui::reads_as(
            render_flat_line(
                row_ix,
                *kind,
                *old_lineno,
                *new_lineno,
                *gutter_px,
                text.clone(),
                *is_last,
                theme,
            ),
            row_id,
            spoken_line(
                *kind,
                old_lineno.or(*new_lineno),
                new_lineno.or(*old_lineno),
                text,
            ),
        )
        .into_any_element(),
    }
}

/// A diff line in words: what the line's color, marker and number say.
fn spoken_line(kind: DiffLineKind, old: Option<u32>, new: Option<u32>, text: &str) -> String {
    let (kind, number) = match kind {
        DiffLineKind::Added => ("added ", new),
        DiffLineKind::Removed => ("removed ", old),
        DiffLineKind::Context => ("", new),
    };
    let number = number.map(|n| n.to_string()).unwrap_or_default();
    format!("{kind}{number}: {text}")
}

/// Render a file header row as a `Stateful<Div>` so callers (like the Changes
/// tab's `uniform_list`) can attach an `.on_click(..)` collapse toggle.
pub fn render_file_header(
    row_ix: usize,
    path: &SharedString,
    status: FileStatus,
    collapsed: bool,
    collapsible: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let chevron = collapsible.then(|| {
        let icon = svg()
            .path(icons::CHEVRON_RIGHT)
            .size(px(10.0))
            .flex_none()
            .text_color(theme.text_ghost);
        if collapsed {
            icon
        } else {
            icon.with_transformation(gpui::Transformation::rotate(gpui::radians(
                std::f32::consts::FRAC_PI_2,
            )))
        }
    });

    let name = format!("{path}, {}", status_label(status));
    div()
        .id(("diff-file-header", row_ix))
        .role(Role::Button)
        .aria_label(name.clone())
        .when(collapsible, |d| {
            ui::expandable(d, &name, !collapsed)
                .tab_index(0)
                .tab_stop(theme.tab_stops)
                .focus_visible(ui::focus_ring(theme))
        })
        .h(px(DIFF_ROW_HEIGHT))
        .w_full()
        .flex()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap(px(SPACE_8))
        .when(collapsible, |d| {
            d.cursor_default()
                .rounded(px(RADIUS_CONTROL))
                .hover(|s| s.bg(theme.element_hover))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(SPACE_6))
                .when_some(chevron, |d, c| d.child(c))
                .child(
                    // `.id(..)` (keyed on the file's own path, unique per diff) so
                    // `.tooltip(..)` — `StatefulInteractiveElement`-only in gpui
                    // 0.2.2 — is available on this div.
                    div()
                        .id(SharedString::from(format!("diff-header-path:{path}")))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(ui::TEXT_SM))
                        .text_color(theme.text)
                        .child(path.clone())
                        .tooltip(ui::tooltip(path.clone())),
                ),
        )
        .child(ui::pill(status_label(status), status_color(status, theme)))
}

fn truncated_banner(id: impl Into<gpui::ElementId>, theme: &Theme) -> impl IntoElement {
    const MESSAGE: &str =
        "Diff truncated at 2,000 lines for this file — later changes in it aren't shown.";
    ui::reads_as(div(), id, MESSAGE)
        .h(px(DIFF_ROW_HEIGHT))
        .w_full()
        .flex()
        .items_center()
        .px(px(SPACE_8))
        .rounded(px(RADIUS_CONTROL))
        // No general-purpose "warning wash" token exists in `theme.rs` yet
        // (only the diff-specific `diff_add_wash`/`diff_del_wash`) — this
        // keeps the same 0.10 alpha those use, for consistency.
        .bg(Hsla {
            a: 0.10,
            ..theme.warning
        })
        .text_size(px(ui::TEXT_XS))
        .text_color(theme.warning)
        .child(MESSAGE)
}

/// Centered empty-state note used when the Changes tab itself has no diffs.
pub fn empty_note(text: &'static str, theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .py(px(SPACE_24))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(ui::TEXT_SM))
        .text_color(theme.text_faint)
        .child(ui::text(text))
        .into_any_element()
}

/// Fixed-height variant of [`empty_note`] used inside a virtualized diff list
/// (e.g. "Binary file, no preview").
fn inline_empty_note(
    id: impl Into<gpui::ElementId>,
    text: &'static str,
    theme: &Theme,
) -> impl IntoElement {
    ui::reads_as(div(), id, text)
        .h(px(DIFF_ROW_HEIGHT))
        .w_full()
        .flex()
        .items_center()
        .px(px(SPACE_8))
        .text_size(px(ui::TEXT_SM))
        .text_color(theme.text_faint)
        .child(text)
}

fn render_hunk_header(header: SharedString, is_first: bool, is_last: bool, theme: &Theme) -> Div {
    div()
        .h(px(DIFF_ROW_HEIGHT))
        .w_full()
        .flex()
        .items_center()
        .px(px(SPACE_8))
        .bg(theme.diff_hunk_bg)
        .border_l_1()
        .border_r_1()
        .when(is_first, |d| d.border_t_1().rounded_t(px(RADIUS_CONTROL)))
        .when(is_last, |d| d.border_b_1().rounded_b(px(RADIUS_CONTROL)))
        .border_color(theme.border)
        .overflow_hidden()
        .whitespace_nowrap()
        .font(ui::mono_font())
        .text_size(px(ui::TEXT_XS))
        .text_color(theme.text_faint)
        .child(header)
}

/// Fixed width of the `+`/`-`/` ` marker column — sized for one monospace
/// glyph at the diff body's `TEXT_SM` text size; named because it doesn't
/// fit the `SPACE_*` scale.
const MARKER_COLUMN_WIDTH: f32 = 14.0;

#[allow(clippy::too_many_arguments)]
fn render_flat_line(
    row_ix: usize,
    kind: DiffLineKind,
    old_lineno: Option<u32>,
    new_lineno: Option<u32>,
    gutter_px: f32,
    text: SharedString,
    is_last: bool,
    theme: &Theme,
) -> Div {
    div()
        .h(px(DIFF_ROW_HEIGHT))
        .flex()
        .items_center()
        .w_full()
        .border_l_1()
        .border_r_1()
        .when(is_last, |d| d.border_b_1().rounded_b(px(RADIUS_CONTROL)))
        .border_color(theme.border)
        .font(ui::mono_font())
        // Wash the line's *background*; the marker color below is the only
        // thing that carries the added/removed tint into the text itself —
        // coloring the whole line's text would make a long diff unreadable.
        .when_some(line_tint(kind, theme), |d, c| d.bg(c))
        .child(lineno_col(old_lineno, gutter_px, theme))
        .child(lineno_col(new_lineno, gutter_px, theme))
        .child(
            div()
                .flex_none()
                .w(px(MARKER_COLUMN_WIDTH))
                .text_size(px(ui::TEXT_SM))
                .text_color(marker_color(kind, theme))
                .child(line_marker(kind)),
        )
        .child(
            // Restrict horizontal overflow to horizontal wheel gestures so
            // vertical wheel input always scrolls the enclosing `uniform_list`.
            restrict_scroll_to_horizontal_axis(
                div()
                    .id(("diff-line-text", row_ix))
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .whitespace_nowrap()
                    .pr(px(SPACE_16))
                    .text_size(px(ui::TEXT_SM))
                    .text_color(theme.text)
                    .child(text),
            ),
        )
}

fn lineno_col(n: Option<u32>, width: f32, theme: &Theme) -> impl IntoElement {
    div()
        .flex_none()
        .w(px(width))
        .px(px(SPACE_4))
        // Right-aligned so a run of different-width line numbers still
        // lines up on their trailing digit, rather than only sharing a
        // left edge.
        .text_right()
        .text_size(px(ui::TEXT_XS))
        .text_color(theme.text_ghost)
        .child(lineno_cell(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{DiffHunk, DiffLine, FileStatus};

    fn line(kind: DiffLineKind, old: Option<u32>, new: Option<u32>) -> DiffLine {
        DiffLine {
            kind,
            text: "x".to_string(),
            old_lineno: old,
            new_lineno: new,
        }
    }

    fn diff_with_lines(lines: Vec<DiffLine>) -> FileDiff {
        FileDiff {
            path: "f.txt".to_string(),
            status: FileStatus::Modified,
            hunks: vec![DiffHunk {
                header: "@@ -1,1 +1,1 @@".to_string(),
                lines,
            }],
            binary: false,
            truncated: false,
        }
    }

    // ---------------- gutter_digits / gutter_width ----------------

    #[test]
    fn gutter_digits_defaults_to_one_with_no_line_numbers() {
        let diff = diff_with_lines(vec![]);
        assert_eq!(gutter_digits(&diff), 1);
    }

    #[test]
    fn gutter_digits_tracks_the_largest_line_number_either_side() {
        let diff = diff_with_lines(vec![
            line(DiffLineKind::Context, Some(8), Some(8)),
            line(DiffLineKind::Added, None, Some(42)),
        ]);
        assert_eq!(gutter_digits(&diff), 2);
    }

    #[test]
    fn gutter_digits_handles_five_digit_files() {
        let diff = diff_with_lines(vec![line(DiffLineKind::Context, Some(12345), Some(12345))]);
        assert_eq!(gutter_digits(&diff), 5);
    }

    #[test]
    fn gutter_width_matches_padding_plus_digits_times_char_width() {
        assert_eq!(
            gutter_width(3),
            GUTTER_PADDING + 3.0 * ui::CHAR_WIDTH_APPROX
        );
    }

    // ---------------- restrict_scroll_to_horizontal_axis ----------------
    //
    // Headless regression coverage for the scroll-hijack bug (see the
    // function's own doc comment): a `TestAppContext`-driven `gpui::test`
    // exercises the real `elements/div.rs` wheel-dispatch code (hit-testing
    // included — `add_empty_window`/`draw` run a real prepaint+paint pass,
    // so `Window::mouse_hit_test` is genuinely populated, not stubbed), so
    // this is exactly the "reachable headlessly" case, not an event-routing
    // behavior `TestAppContext` cannot drive.
    //
    // Not under Coffee: its tests have no layout, and its scrolling is not
    // gpui's. `wtm-coffee/tests/real_window.rs` checks the same there.

    #[cfg(not(coffee))]
    use gpui::{
        point, size, Render, ScrollDelta, ScrollEvent, ScrollHandle, TestAppContext, Window,
    };

    /// Mirrors the real nesting this bug lives in: an outer vertically-
    /// scrolling container (`app/chrome.rs`'s `changes-scroll`/
    /// `file-diff-scroll`) wrapping an inner horizontally-scrolling one
    /// (`render_hunks`'s diff body). Sized so both axes genuinely overflow
    /// — asserted below — rather than trusting the layout by construction.
    #[cfg(not(coffee))]
    struct ScrollNestingTestView {
        outer: ScrollHandle,
        inner: ScrollHandle,
    }

    #[cfg(not(coffee))]
    impl Render for ScrollNestingTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("outer")
                .w(px(200.))
                .h(px(150.))
                .overflow_y_scroll()
                .track_scroll(&self.outer)
                .child(restrict_scroll_to_horizontal_axis(
                    div()
                        .id("inner")
                        .w(px(150.))
                        .h(px(400.))
                        .overflow_x_scroll()
                        .track_scroll(&self.inner)
                        .child(div().w(px(2000.)).h(px(400.))),
                ))
        }
    }

    #[cfg(not(coffee))]
    #[gpui::test]
    fn vertical_wheel_over_a_horizontally_scrolling_child_moves_only_the_ancestor(
        cx: &mut TestAppContext,
    ) {
        let cx = cx.add_empty_window();
        let outer = ScrollHandle::new();
        let inner = ScrollHandle::new();

        cx.draw(point(px(0.), px(0.)), size(px(200.), px(150.)), |_, cx| {
            cx.new(|_| ScrollNestingTestView {
                outer: outer.clone(),
                inner: inner.clone(),
            })
            .into_any_element()
        });

        // Sanity-check the fixture actually overflows on both axes — a
        // false pass from a fixture that never needed to scroll would prove
        // nothing.
        assert!(
            outer.max_offset().y > px(0.),
            "fixture bug: outer has nothing to scroll vertically"
        );
        assert!(
            inner.max_offset().x > px(0.),
            "fixture bug: inner has nothing to scroll horizontally"
        );

        // A pure vertical wheel gesture (delta.x == 0) landing on the inner
        // (horizontally-scrolling) element — same as a diff body filling
        // the panel under the user's cursor.
        cx.simulate_event(ScrollEvent {
            position: point(px(50.), px(50.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-40.))),
            ..Default::default()
        });

        assert_eq!(
            inner.offset().x,
            px(0.),
            "a pure vertical wheel gesture must not be reinterpreted as this \
             element's own horizontal scroll"
        );
        assert_eq!(
            outer.offset().y,
            px(-40.),
            "the same vertical wheel gesture must still reach the ancestor's \
             vertical scroll (gpui's wheel handler never calls \
             stop_propagation, so this was never the part that was broken)"
        );
    }

    // ---------------- flatten_diff / flatten_diffs ----------------

    #[test]
    fn flatten_diffs_maps_headers_hunks_lines_spacers_and_collapse() {
        let mut second = diff_with_lines(vec![
            line(DiffLineKind::Context, Some(1), Some(1)),
            line(DiffLineKind::Added, None, Some(2)),
        ]);
        second.path = "b.txt".to_string();
        second.truncated = true;

        let mut binary = diff_with_lines(vec![]);
        binary.path = "img.png".to_string();
        binary.binary = true;

        let diffs = vec![
            diff_with_lines(vec![line(DiffLineKind::Removed, Some(10), None)]),
            second,
            binary,
        ];

        let expanded = flatten_diffs(&diffs, &HashSet::new());
        // File 0: Header + HunkHeader + 1 Line = 3
        // Spacer = 1
        // File 1: Header + TruncatedBanner + HunkHeader + 2 Lines = 5
        // Spacer = 1
        // File 2: Header + EmptyNote(Binary) = 2
        // Total = 12
        assert_eq!(expanded.len(), 12);
        assert!(matches!(
            &expanded[0],
            DiffDisplayRow::FileHeader { path, collapsed: false, collapsible: true, .. } if path.as_ref() == "f.txt"
        ));
        assert!(matches!(
            &expanded[1],
            DiffDisplayRow::HunkHeader {
                is_first: true,
                is_last: false,
                ..
            }
        ));
        assert!(matches!(
            &expanded[2],
            DiffDisplayRow::Line {
                kind: DiffLineKind::Removed,
                old_lineno: Some(10),
                is_last: true,
                ..
            }
        ));
        assert_eq!(expanded[3], DiffDisplayRow::FileSpacer);
        assert_eq!(expanded[5], DiffDisplayRow::TruncatedBanner);
        assert_eq!(
            expanded[11],
            DiffDisplayRow::EmptyNote("Binary file, no preview")
        );

        // Collapsing file 1 drops its TruncatedBanner + HunkHeader + 2 Lines (4 rows).
        let collapsed_set = HashSet::from(["b.txt".to_string()]);
        let collapsed = flatten_diffs(&diffs, &collapsed_set);
        assert_eq!(collapsed.len(), 8);
        assert!(matches!(
            &collapsed[4],
            DiffDisplayRow::FileHeader { path, collapsed: true, .. } if path.as_ref() == "b.txt"
        ));
        assert_eq!(collapsed[5], DiffDisplayRow::FileSpacer);
    }

    #[test]
    fn flatten_diffs_stress_10000_lines_completes_quickly() {
        let diffs: Vec<FileDiff> = (0..10)
            .map(|f| {
                let lines: Vec<DiffLine> = (1..=1000u32)
                    .map(|n| DiffLine {
                        kind: if n % 3 == 0 {
                            DiffLineKind::Added
                        } else if n % 5 == 0 {
                            DiffLineKind::Removed
                        } else {
                            DiffLineKind::Context
                        },
                        text: format!("    let value_{n} = compute_something({n});"),
                        old_lineno: Some(n),
                        new_lineno: Some(n),
                    })
                    .collect();
                FileDiff {
                    path: format!("src/module_{f}.rs"),
                    status: FileStatus::Modified,
                    hunks: vec![DiffHunk {
                        header: format!("@@ -1,1000 +1,1000 @@ fn mod_{f}"),
                        lines,
                    }],
                    binary: false,
                    truncated: false,
                }
            })
            .collect();

        let start = std::time::Instant::now();
        let rows = flatten_diffs(&diffs, &HashSet::new());
        let elapsed = start.elapsed();

        // 10 files * (1 header + 1 hunk + 1000 lines) + 9 spacers = 10,029 rows
        assert_eq!(rows.len(), 10_029);
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "flattening 10,000 diff lines took {elapsed:?}"
        );
    }
}
