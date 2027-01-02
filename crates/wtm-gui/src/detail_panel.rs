//! The page of the selected worktree: what it is, what state it is in and what
//! to do next. The tabs under it hold the facts (this module), its files
//! ([`crate::file_browser`]) and its changes ([`crate::diff_view`]).
//!
//! Only pure rendering and wording is here, from values that are already
//! loaded. `details` is `None` while they still load. Whatever needs a click
//! handler is put together in `crate::app::page`.

use gpui::prelude::*;
use gpui::{div, px, AnyElement, FontWeight, Hsla, Role, SharedString};
use unicode_segmentation::UnicodeSegmentation;
use wtm::model::WorktreeInfo;
use wtm::worktree::{CommitLine, WorktreeDetails};

use crate::assets::icons;
use crate::theme::{Theme, SPACE_12, SPACE_6, SPACE_8};
use crate::ui;

/// Which section of the page is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetailTab {
    #[default]
    Details,
    Files,
    Changes,
}

/// What a note about a worktree offers to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextStep {
    ShowChanges,
    Remove,
    Prune,
}

/// One thing to know about a worktree, and what to do about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub icon: &'static str,
    pub color: Hsla,
    pub text: String,
    pub next: Option<NextStep>,
}

/// The worktree's state in sentences, most urgent first. Never empty: a
/// worktree with nothing to do says so.
pub fn notes(info: &WorktreeInfo, awaiting_status: bool, theme: &Theme) -> Vec<Note> {
    let note = |icon, color, text: String, next| Note {
        icon,
        color,
        text,
        next,
    };
    let mut notes = Vec::new();
    if info.is_locked {
        let reason = info.lock_reason.as_deref().unwrap_or("").trim();
        let text = if reason.is_empty() {
            "Locked, so Git keeps it.".to_string()
        } else {
            format!("Locked: {reason}")
        };
        notes.push(note(icons::LOCK, theme.text_muted, text, None));
    }
    if info.is_missing {
        let next = (!info.is_main && !info.is_locked).then_some(NextStep::Prune);
        notes.push(note(
            icons::WARNING,
            theme.danger,
            "Its folder is gone, but Git still lists it.".to_string(),
            next,
        ));
        return notes;
    }
    let Some(status) = &info.status else {
        let text = if awaiting_status {
            "Checking its status…"
        } else {
            "Its status could not be read."
        };
        notes.push(note(
            icons::CIRCLE_ALERT,
            theme.text_faint,
            text.to_string(),
            None,
        ));
        return notes;
    };
    let commits = |n: usize| format!("{n} commit{}", if n == 1 { "" } else { "s" });
    if status.dirty {
        let files = match status.dirty_count {
            1 => "1 file has".to_string(),
            n => format!("{n} files have"),
        };
        notes.push(note(
            icons::PENCIL,
            theme.warning,
            format!("{files} changes that are not committed."),
            Some(NextStep::ShowChanges),
        ));
    }
    if let Some(n) = status.ahead.filter(|n| *n > 0) {
        let text = format!("{} to push.", commits(n));
        notes.push(note(icons::ARROW_UP, theme.info, text, None));
    }
    if let Some(n) = status.behind.filter(|n| *n > 0) {
        let text = format!("{} to pull.", commits(n));
        notes.push(note(icons::ARROW_DOWN, theme.info, text, None));
    }
    // What removing it would lose decides whether to offer that. Locked
    // worktrees cannot be removed even with `--force`, and `unique_commits:
    // None` on an unmerged, non-new branch means commits could not be checked.
    let can_remove_base = !info.is_main && !info.is_locked && !status.dirty && !status.new;
    let can_remove_merged = can_remove_base && status.unique_commits.unwrap_or(0) == 0;
    let can_remove_gone = can_remove_base && status.unique_commits == Some(0);
    if info.branch.is_none() {
        let (icon, color, text) = if info.is_main {
            (
                icons::GIT_BRANCH,
                theme.text_muted,
                "Detached HEAD.".to_string(),
            )
        } else {
            match status.unique_commits {
                Some(1) => (
                    icons::WARNING,
                    theme.warning,
                    "Detached HEAD, and 1 commit is only here.".to_string(),
                ),
                Some(n) if n > 1 => (
                    icons::WARNING,
                    theme.warning,
                    format!("Detached HEAD, and {n} commits are only here."),
                ),
                None if !status.merged && !status.new => (
                    icons::CIRCLE_ALERT,
                    theme.text_muted,
                    "Detached HEAD, and its commits could not be checked.".to_string(),
                ),
                _ => (
                    icons::GIT_BRANCH,
                    theme.text_muted,
                    "Detached HEAD.".to_string(),
                ),
            }
        };
        notes.push(note(icon, color, text, None));
    }
    if status.upstream_gone {
        let text = match status.unique_commits {
            Some(1) => {
                "Its branch was deleted on the remote, and 1 commit is only here.".to_string()
            }
            Some(n) if n > 1 => {
                format!("Its branch was deleted on the remote, and {n} commits are only here.")
            }
            None if !status.merged && !status.new => {
                "Its branch was deleted on the remote, and its commits could not be checked."
                    .to_string()
            }
            _ => "Its branch was deleted on the remote.".to_string(),
        };
        let next = (!status.merged && can_remove_gone).then_some(NextStep::Remove);
        notes.push(note(icons::CIRCLE_SLASH, theme.danger, text, next));
    }
    if status.merged {
        let text = "Merged. Its work is in the base branch.".to_string();
        notes.push(note(
            icons::GIT_MERGE,
            theme.success_muted,
            text,
            can_remove_merged.then_some(NextStep::Remove),
        ));
    }
    if status.new {
        let text = "New. It has no commits of its own yet.".to_string();
        notes.push(note(icons::GIT_BRANCH, theme.text_muted, text, None));
    }
    if notes.is_empty() {
        let text = if status.ahead.is_some() {
            "Everything is committed and pushed."
        } else {
            "Everything is committed."
        };
        notes.push(note(icons::CHECK, theme.success, text.to_string(), None));
    }
    notes
}

/// The Details tab's facts: what the page does not say elsewhere.
pub fn render_facts(
    info: &WorktreeInfo,
    details: Option<&WorktreeDetails>,
    theme: &Theme,
) -> impl IntoElement {
    let upstream = details.map(|d| d.upstream.clone().unwrap_or_else(|| "none".to_string()));
    let remote = details.map(|d| {
        remote_name(d.upstream.as_deref())
            .unwrap_or("none")
            .to_string()
    });
    let sync = match &info.status {
        Some(status) if status.ahead.is_none() && status.behind.is_none() => {
            "no upstream".to_string()
        }
        Some(status) => format!(
            "{} ahead · {} behind",
            status.ahead.unwrap_or(0),
            status.behind.unwrap_or(0)
        ),
        None => "-".to_string(),
    };
    let head = info.head.clone().unwrap_or_else(|| "-".to_string());
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(SPACE_8))
        .child(fact_row("HEAD", Some(head), true, theme))
        .child(fact_row("Upstream", upstream, true, theme))
        .child(fact_row("Remote", remote, true, theme))
        .child(fact_row("Ahead/Behind", Some(sync), false, theme))
}

/// One label and its value, or a bar while the value loads.
fn fact_row(
    label: &'static str,
    value: Option<String>,
    mono: bool,
    theme: &Theme,
) -> impl IntoElement {
    let spoken = value.as_deref().unwrap_or("loading");
    ui::reads_as(
        div(),
        SharedString::from(format!("fact-{label}")),
        format!("{label}: {spoken}"),
    )
    .w_full()
    .min_w_0()
    .flex()
    .items_center()
    .gap(px(SPACE_12))
    .text_size(px(ui::TEXT_SM))
    .child(
        div()
            .flex_none()
            .w(px(92.0))
            .text_color(theme.text_muted)
            .child(label),
    )
    .child(match value {
        Some(value) => div()
            .id(label)
            .flex_1()
            .min_w_0()
            .truncate()
            .when(mono, |this| this.font_family(theme.font_mono))
            .text_color(theme.text)
            .child(value.clone())
            .tooltip(ui::tooltip(value))
            .into_any_element(),
        None => ui::skeleton(88.0, 10.0, theme).into_any_element(),
    })
}

/// The commits drawn for one side at most. The words beside them have the count.
const TRACK_DOTS: usize = 6;

/// How the branch and its remote went apart: the remote's line with the
/// commits to pull, and the worktree's line that leaves it with the commits to
/// push. `None` while they are the same. Only a drawing: the notes say it in
/// words.
pub fn render_track(info: &WorktreeInfo, theme: &Theme) -> Option<AnyElement> {
    const LANE: f32 = 20.0;
    const DOT: f32 = 7.0;
    const LINE: f32 = 2.0;
    const TURN: f32 = 24.0;
    let status = info.status.as_ref().filter(|_| !info.is_missing)?;
    let (ahead, behind) = (status.ahead.unwrap_or(0), status.behind.unwrap_or(0));
    if ahead == 0 && behind == 0 {
        return None;
    }
    let ink = theme.border_strong;
    let dot = |color| {
        div()
            .size(px(DOT))
            .flex_none()
            .rounded_full()
            .bg(color)
            .into_any_element()
    };
    let line = |width: f32| {
        div()
            .w(px(width))
            .h(px(LINE))
            .flex_none()
            .bg(ink)
            .into_any_element()
    };
    let lane = |start: Vec<AnyElement>, count: usize, color, label: String| {
        let dots = (0..count.min(TRACK_DOTS)).flat_map(|_| [dot(color), line(10.0)]);
        div()
            .w_full()
            .min_w_0()
            .h(px(LANE))
            .flex()
            .items_center()
            .children(start)
            .children(dots.collect::<Vec<_>>())
            .child(
                div()
                    .flex_1()
                    .pl(px(SPACE_8))
                    .min_w_0()
                    .truncate()
                    .text_size(px(ui::TEXT_SM))
                    .text_color(theme.text_muted)
                    .child(label),
            )
    };
    let turn = div()
        .absolute()
        .left(px((DOT - LINE) / 2.0))
        .top(px(LANE / 2.0))
        .w(px(TURN))
        .h(px(LANE + LINE / 2.0))
        .border_color(ink)
        .border_l(px(LINE))
        .border_b(px(LINE))
        .rounded_bl(px(8.0));
    let pull = match behind {
        0 => "remote".to_string(),
        n => format!("{n} to pull"),
    };
    let push = match ahead {
        0 => "this worktree".to_string(),
        n => format!("{n} to push"),
    };
    let track = div()
        .relative()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .child(turn)
        .child(lane(
            vec![dot(theme.text_ghost), line(TURN - DOT)],
            behind,
            theme.info,
            pull,
        ))
        .child(lane(
            vec![div()
                .w(px(TURN + (DOT - LINE) / 2.0))
                .flex_none()
                .into_any_element()],
            ahead,
            theme.accent,
            push,
        ));
    Some(track.into_any_element())
}

/// Recent commits, newest first, on the line that joins them.
pub fn render_commits(details: Option<&WorktreeDetails>, theme: &Theme) -> impl IntoElement {
    let rows: Vec<AnyElement> = match details {
        None => (0..4)
            .map(|_| {
                div()
                    .h(px(COMMIT_HEIGHT))
                    .flex()
                    .items_center()
                    .child(ui::skeleton(240.0, 10.0, theme))
                    .into_any_element()
            })
            .collect(),
        Some(details) if details.commits.is_empty() => vec![div()
            .text_size(px(ui::TEXT_SM))
            .text_color(theme.text_muted)
            .child(ui::text("No commits yet"))
            .into_any_element()],
        Some(details) => {
            let last = details.commits.len() - 1;
            let commits = details.commits.iter().enumerate();
            commits
                .map(|(ix, commit)| {
                    render_commit_row(ix, commit, ix == 0, ix == last, theme).into_any_element()
                })
                .collect()
        }
    };
    div().w_full().min_w_0().flex().flex_col().children(rows)
}

const COMMIT_HEIGHT: f32 = 28.0;

/// The column of the line and its dots.
const GRAPH_WIDTH: f32 = 9.0;

/// `CommitLine` has no author or date, so there is none to show.
fn render_commit_row(
    ix: usize,
    commit: &CommitLine,
    is_first: bool,
    is_last: bool,
    theme: &Theme,
) -> impl IntoElement {
    let subject = if commit.summary.is_empty() {
        "(no message)".to_string()
    } else {
        commit.summary.clone()
    };
    let line = |shown: bool| {
        div()
            .w(px(1.0))
            .flex_1()
            .when(shown, |this| this.bg(theme.border_strong))
    };
    let dot = if is_first {
        theme.accent
    } else {
        theme.text_ghost
    };
    ui::reads_as(
        div(),
        ("commit", ix),
        format!("Commit {}: {subject}", commit.id),
    )
    .h(px(COMMIT_HEIGHT))
    .w_full()
    .min_w_0()
    .flex()
    .items_center()
    .gap(px(SPACE_12))
    .text_size(px(ui::TEXT_SM))
    .child(
        div()
            .flex_none()
            .w(px(GRAPH_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .child(line(!is_first))
            .child(div().size(px(7.0)).flex_none().rounded_full().bg(dot))
            .child(line(!is_last)),
    )
    .child(
        div()
            .id(("commit-subject", ix))
            .flex_1()
            .min_w_0()
            .truncate()
            .text_color(theme.text)
            .child(subject.clone())
            .tooltip(ui::tooltip(subject)),
    )
    .child(
        div()
            .flex_none()
            .font_family(theme.font_mono)
            .text_size(px(ui::TEXT_XS))
            .text_color(theme.text_faint)
            .child(commit.id.clone()),
    )
}

/// The worktree's name, as the title of its page.
pub fn render_title(info: &WorktreeInfo, theme: &Theme) -> impl IntoElement {
    let mut name = info.display_name().to_string();
    if info.is_main {
        name.push_str(", main worktree");
    }
    if info.is_locked {
        name.push_str(", locked");
    }
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(SPACE_8))
        .child(
            div()
                .id("detail-header-name")
                .role(Role::Heading)
                .aria_label(name)
                .min_w_0()
                .truncate()
                .text_size(px(crate::theme::TEXT_TITLE))
                .line_height(px(28.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(info.display_name().to_string())
                .tooltip(ui::tooltip(info.display_name().to_string())),
        )
        .when(info.is_main, |this| {
            this.child(ui::badge("main worktree", theme))
        })
        .when(info.is_locked, |this| {
            this.child(ui::icon(icons::LOCK, 13.0, theme.text_faint))
        })
}

/// A note's icon and sentence. The caller adds the button for its next step.
pub fn render_note(ix: usize, note: &Note, theme: &Theme) -> impl IntoElement {
    ui::reads_as(div(), ("note", ix), note.text.clone())
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(SPACE_6 + 2.0))
        .child(ui::icon(note.icon, 14.0, note.color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(ui::TEXT_BASE))
                .text_color(theme.text)
                .child(note.text.clone()),
        )
}

/// The remote name is the segment before the first `/` in the upstream
/// shorthand (`"origin/main"` -> `"origin"`). `WorktreeDetails` has no
/// separate remote field, so this is derived rather than duplicated data.
fn remote_name(upstream: Option<&str>) -> Option<&str> {
    upstream.and_then(|u| u.split_once('/').map(|(remote, _)| remote))
}

/// Condense a long path to fit a target width, keeping the readable tail —
/// the worktree's own directory name matters far more than a prefix shared
/// by every worktree of the repo. `pub(crate)` so `worktree_list`/
/// `app::chrome` can reuse it for the other genuinely-fluid-width paths in
/// the app (a worktree row's path, a sidebar repo's path) instead of each
/// hand-rolling the same leading-ellipsis logic.
///
/// Counts and slices by **extended grapheme cluster**
/// ([`UnicodeSegmentation::graphemes`]), not `char`: git permits combining
/// accents and emoji (including multi-scalar ones) in paths, and slicing by
/// `char` — while never a panic, `char` boundaries are always valid UTF-8
/// slice points — can still cut a base character apart from its combining
/// mark, or split a multi-codepoint emoji, leaving a broken glyph on
/// screen. Grapheme clusters are the smallest unit that's always safe to
/// cut between.
pub(crate) fn truncate_path_tail(path: &str, max_chars: usize) -> String {
    // Fast path for plain ASCII without `\r` (avoiding CRLF which forms a
    // single extended grapheme cluster): every byte is one grapheme cluster,
    // so we skip two Unicode segmentation passes on 99.9% of paths.
    if path.is_ascii() && !path.as_bytes().contains(&b'\r') {
        if path.len() <= max_chars {
            return path.to_string();
        }
        let tail_len = max_chars.saturating_sub(1); // room for the leading ellipsis
        let tail = &path[path.len() - tail_len..];
        let mut out = String::with_capacity('…'.len_utf8() + tail.len());
        out.push('…');
        out.push_str(tail);
        return out;
    }
    let len = path.graphemes(true).count();
    if len <= max_chars {
        return path.to_string();
    }
    let tail_len = max_chars.saturating_sub(1); // room for the leading ellipsis
    let tail: String = path.graphemes(true).skip(len - tail_len).collect();
    format!("…{tail}")
}

/// Trailing-ellipsis counterpart to [`truncate_path_tail`]: keeps the
/// *start* of `s` and ellipsizes the end, instead of the other way around.
/// This is what every non-path value wants — a branch/ref name or a commit
/// subject is read from the front, so losing the end (not the beginning)
/// is what keeps the readable part on screen. See `LABEL_WIDTH`'s doc for
/// why this exists at all instead of gpui's own `.truncate()`.
///
/// `pub(crate)` (rather than private) so `worktree_list::render_row` can
/// reuse it for the branch name — same trailing-ellipsis shape, same reason
/// — instead of a second copy of this exact logic.
///
/// Grapheme-cluster-safe, for the same reason [`truncate_path_tail`] is —
/// see its doc.
pub(crate) fn truncate_tail(s: &str, max_chars: usize) -> String {
    if s.is_ascii() && !s.as_bytes().contains(&b'\r') {
        if s.len() <= max_chars {
            return s.to_string();
        }
        let head_len = max_chars.saturating_sub(1); // room for the trailing ellipsis
        let head = &s[..head_len];
        let mut out = String::with_capacity(head.len() + '…'.len_utf8());
        out.push_str(head);
        out.push('…');
        return out;
    }
    let len = s.graphemes(true).count();
    if len <= max_chars {
        return s.to_string();
    }
    let head_len = max_chars.saturating_sub(1); // room for the trailing ellipsis
    let head: String = s.graphemes(true).take(head_len).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wtm::model::WorktreeStatus;

    fn worktree(status: WorktreeStatus) -> WorktreeInfo {
        WorktreeInfo {
            name: "x".into(),
            path: "/tmp/x".into(),
            branch: Some("x".into()),
            head: None,
            is_main: false,
            is_missing: false,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status: Some(status),
        }
    }

    fn steps(info: &WorktreeInfo) -> Vec<NextStep> {
        let notes = notes(info, false, &Theme::dark());
        assert!(!notes.is_empty());
        notes.into_iter().filter_map(|note| note.next).collect()
    }

    #[test]
    fn removing_is_offered_once_and_only_when_nothing_would_be_lost() {
        let done = WorktreeStatus {
            merged: true,
            upstream_gone: true,
            ..Default::default()
        };
        assert_eq!(steps(&worktree(done.clone())), [NextStep::Remove]);

        let mut main = worktree(done.clone());
        main.is_main = true;
        assert_eq!(steps(&main), []);

        let dirty = WorktreeStatus {
            dirty: true,
            dirty_count: 2,
            ..done.clone()
        };
        assert_eq!(steps(&worktree(dirty)), [NextStep::ShowChanges]);

        let only_here = WorktreeStatus {
            merged: false,
            unique_commits: Some(1),
            ..done.clone()
        };
        assert_eq!(steps(&worktree(only_here)), []);

        // `unique_commits: None` on an unmerged upstream-gone branch means
        // commits could not be checked — never offer Remove or hide that fact.
        let unchecked_gone = WorktreeStatus {
            merged: false,
            upstream_gone: true,
            unique_commits: None,
            ..Default::default()
        };
        let unchecked_notes = notes(&worktree(unchecked_gone), false, &Theme::dark());
        assert_eq!(
            unchecked_notes[0].text,
            "Its branch was deleted on the remote, and its commits could not be checked."
        );
        assert_eq!(unchecked_notes[0].next, None);

        // Known-zero unique commits on upstream-gone IS removable.
        let safe_gone = WorktreeStatus {
            upstream_gone: true,
            unique_commits: Some(0),
            ..Default::default()
        };
        assert_eq!(steps(&worktree(safe_gone)), [NextStep::Remove]);

        // A new branch with upstream_gone is kept by prune and must not offer Remove.
        let new_gone = WorktreeStatus {
            upstream_gone: true,
            new: true,
            unique_commits: Some(0),
            ..Default::default()
        };
        assert_eq!(steps(&worktree(new_gone)), []);

        // Locked worktrees cannot be removed even with --force.
        let mut locked_merged = worktree(done);
        locked_merged.is_locked = true;
        assert_eq!(steps(&locked_merged), []);
    }

    #[test]
    fn detached_head_never_claims_everything_is_committed() {
        let mut detached = worktree(WorktreeStatus {
            unique_commits: Some(2),
            ..Default::default()
        });
        detached.branch = None;
        let result = notes(&detached, false, &Theme::dark());
        assert_eq!(
            result[0].text,
            "Detached HEAD, and 2 commits are only here."
        );
        assert_eq!(result[0].next, None);

        detached.status = Some(WorktreeStatus {
            unique_commits: None,
            ..Default::default()
        });
        let result = notes(&detached, false, &Theme::dark());
        assert_eq!(
            result[0].text,
            "Detached HEAD, and its commits could not be checked."
        );

        detached.status = Some(WorktreeStatus {
            unique_commits: Some(0),
            ..Default::default()
        });
        let result = notes(&detached, false, &Theme::dark());
        assert_eq!(result[0].text, "Detached HEAD.");

        // Main worktree on detached HEAD (landing check does not run on main).
        detached.is_main = true;
        detached.status = Some(WorktreeStatus {
            unique_commits: None,
            ..Default::default()
        });
        let result = notes(&detached, false, &Theme::dark());
        assert_eq!(result[0].text, "Detached HEAD.");
    }

    #[test]
    fn a_missing_or_unread_worktree_is_not_called_committed() {
        let mut info = worktree(WorktreeStatus::default());
        info.is_missing = true;
        assert_eq!(steps(&info), [NextStep::Prune]);

        // Locked or main missing worktrees must not offer Prune.
        info.is_locked = true;
        assert_eq!(steps(&info), []);
        info.is_locked = false;
        info.is_main = true;
        assert_eq!(steps(&info), []);
        info.is_main = false;

        info.is_missing = false;
        info.status = None;
        let text = |awaiting| notes(&info, awaiting, &Theme::dark())[0].text.clone();
        assert_eq!(text(true), "Checking its status…");
        assert_eq!(text(false), "Its status could not be read.");
    }

    #[test]
    fn short_path_is_unchanged() {
        assert_eq!(truncate_path_tail("/tmp/repo", 40), "/tmp/repo");
    }

    #[test]
    fn long_path_keeps_the_tail_and_fits_the_budget() {
        let path = "/Users/example/code/very/deeply/nested/worktrees/feature-branch";
        let out = truncate_path_tail(path, 24);
        assert_eq!(out.chars().count(), 24);
        assert!(out.starts_with('…'));
        assert!(out.ends_with("feature-branch"));
    }

    // -------------------------------------------------------------
    // Unicode edge cases (git permits emoji, CJK, and combining accents in
    // branch names and paths) — the truncation helpers must never panic on
    // a non-char-boundary slice, and must never split an extended grapheme
    // cluster (a base character plus its combining mark, or a multi-scalar
    // emoji) across the truncation point.
    // -------------------------------------------------------------

    #[test]
    fn truncate_tail_does_not_panic_or_split_a_wide_emoji_branch_name() {
        // Each of these is one grapheme cluster: a plain emoji, a
        // multi-codepoint family emoji (ZWJ sequence), and a flag (regional
        // indicator pair) — none of these are single `char`s, so a naive
        // byte-index or char-index cut through the middle would either
        // panic (byte) or emit a broken/partial glyph (char).
        let branch = "feature/🔥🔥🔥🔥🔥-launch-👨‍👩‍👧‍👦-🇯🇵-rollout";
        for budget in 0..=branch.chars().count() {
            let out = truncate_tail(branch, budget);
            // Must always be valid UTF-8 (guaranteed by the type) and must
            // never contain fewer grapheme clusters than it claims to.
            assert!(out.graphemes(true).count() <= budget.max(1));
            // Never emits a lone combining/joiner artifact: every grapheme
            // in the output is one of the source's own intact clusters, or
            // the ellipsis we added ourselves.
            for g in out.graphemes(true) {
                assert!(g == "…" || branch.graphemes(true).any(|src| src == g));
            }
        }
    }

    #[test]
    fn truncate_tail_does_not_panic_on_cjk_branch_names() {
        // Every CJK ideograph below is one grapheme cluster and 3 bytes in
        // UTF-8 — a byte-index cut anywhere but a multiple of 3 would panic
        // on this input under the old `.chars()`-unaware approach this
        // guards against regressing to.
        let branch = "功能/日本語のブランチ名はとても長くなることがあります";
        for budget in 0..=branch.chars().count() + 2 {
            let out = truncate_tail(branch, budget);
            assert!(out.graphemes(true).count() <= budget.max(1));
        }
    }

    #[test]
    fn truncate_tail_keeps_combining_accents_attached_to_their_base_char() {
        // "e" + U+0301 COMBINING ACUTE ACCENT is two `char`s but one
        // grapheme cluster ("é"). A `.chars()`-based truncation could stop
        // between them, leaving a bare accent mark on screen.
        let branch = "cafe\u{301}-e\u{301}toile\u{301}-branch";
        let cluster_count = branch.graphemes(true).count();
        for budget in 0..=cluster_count + 2 {
            let out = truncate_tail(branch, budget);
            // Every grapheme in the truncated output must be a complete,
            // intact cluster from the source (or the ellipsis) — never a
            // bare base character or a bare combining mark.
            for g in out.graphemes(true) {
                assert!(
                    g == "…" || branch.graphemes(true).any(|src| src == g),
                    "grapheme {g:?} in output was not an intact cluster from {branch:?}"
                );
            }
        }
    }

    #[test]
    fn truncate_path_tail_keeps_combining_accents_attached_at_the_leading_edge() {
        // Same guarantee as `truncate_tail`'s combining-accent case, but for
        // the leading-ellipsis path variant, which slices from the front
        // instead of the back.
        let path = "/répertoire/e\u{301}toile\u{301}/projet";
        let cluster_count = path.graphemes(true).count();
        for budget in 0..=cluster_count + 2 {
            let out = truncate_path_tail(path, budget);
            for g in out.graphemes(true) {
                assert!(
                    g == "…" || path.graphemes(true).any(|src| src == g),
                    "grapheme {g:?} in output was not an intact cluster from {path:?}"
                );
            }
        }
    }

    #[test]
    fn truncate_tail_handles_a_very_long_branch_name() {
        // 100+ chars: a pathological but real branch name (e.g. a
        // ticket-system-generated slug).
        let branch = "feature/".to_string() + &"a".repeat(150);
        let out = truncate_tail(&branch, 24);
        assert_eq!(out.chars().count(), 24);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn truncate_tail_handles_a_one_character_branch_name() {
        assert_eq!(truncate_tail("a", 24), "a");
        assert_eq!(truncate_tail("a", 0), "…");
        assert_eq!(truncate_tail("🔥", 0), "…");
    }

    #[test]
    fn truncate_path_tail_handles_a_one_character_path() {
        assert_eq!(truncate_path_tail("a", 24), "a");
        assert_eq!(truncate_path_tail("a", 0), "…");
    }

    #[test]
    fn remote_name_splits_on_first_slash() {
        assert_eq!(remote_name(Some("origin/main")), Some("origin"));
        assert_eq!(remote_name(Some("origin/feature/x")), Some("origin"));
        assert_eq!(remote_name(None), None);
    }
}
