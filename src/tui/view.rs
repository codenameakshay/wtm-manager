//! Pure view functions: render the [`App`] model into a ratatui frame.
//!
//! Nothing here mutates the model or performs I/O beyond drawing; every
//! function is a straight projection of state, which keeps rendering
//! testable with `ratatui::backend::TestBackend`.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::commands::add::{ago, DefaultBase};
use crate::model::WorktreeInfo;
use crate::output::{cut_end, cut_start, display_width, home_dirs, shorten_home};
use crate::tui::app::{App, CreateField, Overlay};

/// Persistent footer hints in priority order; `?` shows the full legend.
const FOOTER_HINTS: &[&str] = &[
    "? help",
    "q quit",
    "enter switch",
    "n new",
    "d remove",
    "/ filter",
    "p prune",
    "o open",
    "space mark",
    "x cmd",
    "y copy",
    "r refresh",
];

/// Footer hints while editing the filter (`?` and `q` are typed into it).
const FILTER_FOOTER_HINTS: &[&str] = &["enter apply", "esc clear", "ctrl-c quit"];

/// Join whole hints with two spaces while they fit inside `width` columns.
fn footer_line(hints: &[&str], width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for hint in hints {
        let hint_w = display_width(hint);
        let sep = if out.is_empty() { 0 } else { 2 };
        if used + sep + hint_w > width {
            break;
        }
        if sep > 0 {
            out.push_str("  ");
        }
        out.push_str(hint);
        used += sep + hint_w;
    }
    out
}

/// Render the whole screen: panes, footer, and any open overlay.
pub(crate) fn draw(f: &mut Frame, app: &App) {
    let outer = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(f.area());
    let panes = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(outer[0]);

    draw_list(f, app, panes[0]);
    draw_details(f, app, panes[1]);
    draw_message(f, app, outer[1]);
    let hints = if app.filter_editing {
        FILTER_FOOTER_HINTS
    } else {
        FOOTER_HINTS
    };
    f.render_widget(
        Paragraph::new(footer_line(hints, outer[2].width as usize))
            .style(Style::new().fg(Color::DarkGray)),
        outer[2],
    );

    match &app.overlay {
        Overlay::None => {}
        Overlay::Help => draw_help(f),
        Overlay::Notice { text } => draw_notice(f, text),
        Overlay::ConfirmRemove { info, force, dirty } => {
            draw_confirm_remove(f, info, *force, *dirty)
        }
        Overlay::ConfirmPrune { candidates, force } => draw_confirm_prune(f, candidates, *force),
        Overlay::Create {
            branch,
            base,
            field,
        } => draw_create(f, branch, base, *field, &app.default_base),
        Overlay::Command { input } => draw_command(f, input),
    }
}

/// Left pane: every worktree with its status badges.
fn draw_list(f: &mut Frame, app: &App, area: Rect) {
    let mut title = if !app.filter.is_empty() || app.filter_editing {
        format!(
            " Worktrees — /{}{} ",
            app.filter,
            if app.filter_editing { "▏" } else { "" }
        )
    } else {
        " Worktrees ".to_string()
    };
    if app.status_loading {
        title.push_str("(loading status…) ");
    }

    let block = Block::bordered().title(title);
    let inner_width = block.inner(area).width as usize;

    let items: Vec<ListItem> = app
        .filtered
        .iter()
        .map(|&i| {
            let row = &app.rows[i];
            ListItem::new(row_line(
                row,
                app.marked.contains(&row.path),
                app.current.as_deref() == Some(row.path.as_path()),
                inner_width,
            ))
        })
        .collect();

    let mut state = ListState::default();
    if !app.filtered.is_empty() {
        state.select(Some(app.cursor));
    }

    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    f.render_stateful_widget(list, area, &mut state);
}

/// One list row: two-char gutter (`✓` marked, `*` current), name, optional
/// detached HEAD ref, and status badges.
fn row_line(info: &WorktreeInfo, marked: bool, current: bool, width: usize) -> Line<'static> {
    let mark_ch = if marked { '✓' } else { ' ' };
    let here_ch = if current { '*' } else { ' ' };
    let gutter = format!("{mark_ch}{here_ch} ");
    let gutter_w = display_width(&gutter);

    let mut tail: Vec<Span> = Vec::new();
    // Show a second ref text only when HEAD is detached; attached branch
    // names are already returned by `display_name()`.
    if info.branch.is_none() {
        let refname = match &info.head {
            Some(h) => format!("({h})"),
            None => "(unknown)".to_string(),
        };
        tail.push(Span::styled(
            format!("{refname} "),
            Style::new().fg(Color::Cyan),
        ));
    }

    if let Some(status) = &info.status {
        if let (Some(a), Some(b)) = (status.ahead, status.behind) {
            if a > 0 || b > 0 {
                tail.push(Span::styled(
                    format!("↑{a} ↓{b} "),
                    Style::new().fg(Color::Yellow),
                ));
            }
        }
        if status.dirty {
            tail.push(Span::styled("[dirty] ", Style::new().fg(Color::Red)));
        }
        if status.merged {
            tail.push(Span::styled("[merged] ", Style::new().fg(Color::Green)));
        }
        if status.new {
            tail.push(Span::styled("[new] ", Style::new().fg(Color::Green)));
        }
        if status.upstream_gone {
            tail.push(Span::styled("[gone] ", Style::new().fg(Color::Magenta)));
        }
    }
    if info.is_main {
        tail.push(Span::styled("[main] ", Style::new().fg(Color::Blue)));
    }
    if info.is_missing {
        tail.push(Span::styled("[missing] ", Style::new().fg(Color::Red)));
    }
    if info.is_locked {
        tail.push(Span::raw("[locked] "));
    }

    let tail_w: usize = tail.iter().map(Span::width).sum();
    let name_gap = usize::from(tail_w > 0);
    let name_budget = width.saturating_sub(gutter_w + name_gap + tail_w).max(8);
    let mut name_text = cut_end(info.display_name(), name_budget);
    // Keep short names aligned at 20 columns only when badges still fit.
    let pad = if name_budget >= 20 && tail_w > 0 {
        20usize.saturating_sub(display_width(&name_text))
    } else {
        0
    };
    if tail_w > 0 {
        name_text.push_str(&" ".repeat(pad + 1));
    }

    let mut spans = Vec::with_capacity(2 + tail.len());
    spans.push(Span::raw(gutter));
    spans.push(Span::styled(
        name_text,
        Style::new().add_modifier(Modifier::BOLD),
    ));
    spans.extend(tail);

    Line::from(spans)
}

/// Right pane: everything known about the selected worktree.
fn draw_details(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().title(" Details ");
    let path_budget = (block.inner(area).width as usize).saturating_sub(10);
    let mut lines: Vec<Line> = Vec::new();

    if let Some(info) = app.selected() {
        let short_path = shorten_home(&info.path, &home_dirs());
        let label = |s: &str| Span::styled(format!("{s:<10}"), Style::new().fg(Color::DarkGray));
        lines.push(Line::from(vec![
            label("branch"),
            Span::raw(info.branch.clone().unwrap_or_else(|| "(detached)".into())),
        ]));
        lines.push(Line::from(vec![
            label("path"),
            Span::raw(cut_start(&short_path, path_budget)),
        ]));
        lines.push(Line::from(vec![
            label("head"),
            Span::raw(info.head.clone().unwrap_or_else(|| "?".into())),
        ]));
        if let Some(status) = &info.status {
            let mut s = String::new();
            if let (Some(a), Some(b)) = (status.ahead, status.behind) {
                s.push_str(&format!("↑{a} ↓{b} "));
            }
            if status.dirty {
                s.push_str("dirty ");
            }
            if status.merged {
                s.push_str("merged ");
            }
            if status.new {
                s.push_str("new (no commits of its own yet) ");
            }
            if status.upstream_gone {
                s.push_str("upstream gone ");
            }
            if s.is_empty() {
                s.push_str("clean");
            }
            lines.push(Line::from(vec![label("status"), Span::raw(s)]));
        }

        if info.is_missing {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                "directory is missing from disk",
                Style::new().fg(Color::Red),
            ));
        } else {
            match app.details.get(&info.path) {
                Some(Some(details)) => {
                    lines.push(Line::from(vec![
                        label("upstream"),
                        Span::raw(details.upstream.clone().unwrap_or_else(|| "(none)".into())),
                    ]));

                    lines.push(Line::raw(""));
                    match details.dirty_total {
                        Some(total) => {
                            lines.push(Line::styled(
                                format!("changes ({total})"),
                                Style::new().add_modifier(Modifier::BOLD),
                            ));
                            for file in &details.dirty_files {
                                lines.push(Line::from(format!("  {file}")));
                            }
                            let more = total.saturating_sub(details.dirty_files.len());
                            if more > 0 {
                                lines.push(Line::styled(
                                    format!("  … and {more} more"),
                                    Style::new().fg(Color::DarkGray),
                                ));
                            }
                        }
                        None => {
                            lines.push(Line::styled(
                                "changes (unavailable)",
                                Style::new().add_modifier(Modifier::BOLD),
                            ));
                        }
                    }

                    lines.push(Line::raw(""));
                    lines.push(Line::styled(
                        "recent commits",
                        Style::new().add_modifier(Modifier::BOLD),
                    ));
                    for commit in &details.commits {
                        lines.push(Line::from(vec![
                            Span::styled(
                                format!("  {} ", commit.id),
                                Style::new().fg(Color::Yellow),
                            ),
                            Span::raw(commit.summary.clone()),
                        ]));
                    }
                }
                Some(None) => {
                    lines.push(Line::raw(""));
                    lines.push(Line::raw("details unavailable"));
                }
                None => {
                    lines.push(Line::raw(""));
                    lines.push(Line::styled(
                        "loading details…",
                        Style::new().fg(Color::DarkGray),
                    ));
                }
            }
        }
    } else {
        lines.push(Line::raw("no worktree selected"));
    }

    f.render_widget(Paragraph::new(Text::from(lines)).block(block), area);
}

/// Footer message bar (errors in red, info in green).
fn draw_message(f: &mut Frame, app: &App, area: Rect) {
    let Some(message) = &app.message else {
        return;
    };
    let style = if message.error {
        Style::new().fg(Color::Red)
    } else {
        Style::new().fg(Color::Green)
    };
    f.render_widget(Paragraph::new(message.text.clone()).style(style), area);
}

/// Full keybinding legend.
fn draw_help(f: &mut Frame) {
    let bindings = [
        ("j/k, ↓/↑", "move selection"),
        ("g / G", "first / last"),
        ("enter", "switch to worktree (cd on exit)"),
        ("n", "create a new worktree"),
        ("d", "remove selected worktree"),
        ("space", "toggle multi-select"),
        ("p", "prune (selected rows, or stale worktrees)"),
        ("o", "open in editor"),
        ("x", "run a shell command in the worktree"),
        ("y", "copy path to clipboard"),
        ("/", "fuzzy filter (esc clears)"),
        ("r", "refresh status"),
        ("f", "fetch from the default remote"),
        ("?", "this help"),
        ("q / esc", "quit"),
        ("* in list", "the worktree you are in"),
    ];
    let mut lines: Vec<Line> = Vec::new();
    for (keys, what) in bindings {
        lines.push(Line::from(vec![
            Span::styled(format!("  {keys:<12}"), Style::new().fg(Color::Yellow)),
            Span::raw(what),
        ]));
    }
    let area = centered(f.area(), 60, (bindings.len() + 2) as u16);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Text::from(lines)).block(Block::bordered().title(" Help ")),
        area,
    );
}

/// A small, dismissible notice modal (rejected actions, etc.).
fn draw_notice(f: &mut Frame, text: &str) {
    let mut lines: Vec<Line> = text.lines().map(Line::from).collect();
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "press enter or esc to dismiss",
        Style::new().fg(Color::DarkGray),
    ));
    let longest = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = (longest + 4).clamp(28, f.area().width.max(28));
    // Wrapping at words can need one row more than the character count says.
    let inner = usize::from(width - 2);
    let rows: usize = lines
        .iter()
        .map(|l| match l.width() {
            w if w <= inner => 1,
            w => w.div_ceil(inner) + 1,
        })
        .sum();
    let area = centered(f.area(), width, (rows + 2) as u16);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Notice ")),
        area,
    );
}

fn draw_confirm_remove(f: &mut Frame, info: &WorktreeInfo, force: bool, dirty: bool) {
    let mut lines = vec![
        Line::from(format!("Remove worktree '{}'?", info.display_name())),
        Line::styled(
            info.path.display().to_string(),
            Style::new().fg(Color::DarkGray),
        ),
        Line::raw(""),
    ];
    if dirty {
        lines.push(Line::styled(
            "this worktree has uncommitted changes",
            Style::new().fg(Color::Red),
        ));
    }
    let commits = info.status.as_ref().and_then(|s| s.unique_commits);
    if let Some(commits) = commits.filter(|n| *n > 0 && info.branch.is_none()) {
        lines.push(Line::styled(
            format!("{commits} commit(s) here exist nowhere else"),
            Style::new().fg(Color::Red),
        ));
    }
    lines.push(Line::from(format!(
        "force: [{}]",
        if force { "x" } else { " " }
    )));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "enter confirm   f toggle force   esc cancel",
        Style::new().fg(Color::DarkGray),
    ));

    let area = centered(f.area(), 56, (lines.len() + 2) as u16);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Remove ")),
        area,
    );
}

fn draw_confirm_prune(
    f: &mut Frame,
    candidates: &[crate::commands::prune::PruneCandidate],
    force: bool,
) {
    let kept: Vec<Option<String>> = candidates.iter().map(|c| c.kept_because()).collect();
    let going = kept.iter().filter(|kept| force || kept.is_none()).count();
    let mut lines = vec![Line::from(format!("Prune {going} worktree(s)?"))];
    lines.push(Line::raw(""));
    for (c, reason) in candidates.iter().zip(&kept) {
        if let (Some(reason), false) = (reason, force) {
            lines.push(Line::styled(
                format!("  {} is kept: {reason}", c.info.display_name()),
                Style::new().fg(Color::DarkGray),
            ));
            continue;
        }
        lines.push(Line::from(vec![
            Span::raw(format!("  {} ", c.info.display_name())),
            Span::styled(
                format!("[{}]", c.reasons.join(", ")),
                Style::new().fg(Color::Yellow),
            ),
            Span::styled(
                if c.delete_branch {
                    " + delete branch"
                } else {
                    ""
                },
                Style::new().fg(Color::Red),
            ),
        ]));
        if let Some(reason) = reason {
            lines.push(Line::styled(
                format!("    will be lost: {reason}"),
                Style::new().fg(Color::Red),
            ));
        }
    }
    if kept.iter().any(Option::is_some) {
        lines.push(Line::raw(""));
        lines.push(Line::from(format!(
            "force: [{}]",
            if force { "x" } else { " " }
        )));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "enter confirm   f toggle force   esc cancel",
        Style::new().fg(Color::DarkGray),
    ));

    let area = centered(f.area(), 60, (lines.len() + 2) as u16);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Prune ")),
        area,
    );
}

fn draw_create(
    f: &mut Frame,
    branch: &str,
    base: &str,
    field: CreateField,
    default_base: &DefaultBase,
) {
    let input_line = |label: &str, value: &str, active: bool| {
        let marker = if active { "> " } else { "  " };
        let cursor = if active { "▏" } else { "" };
        Line::from(vec![
            Span::styled(
                format!("{marker}{label:<8}"),
                if active {
                    Style::new().fg(Color::Yellow)
                } else {
                    Style::new().fg(Color::DarkGray)
                },
            ),
            Span::raw(format!("{value}{cursor}")),
        ])
    };
    let mut lines = vec![
        input_line("branch", branch, field == CreateField::Branch),
        input_line("base", base, field == CreateField::Base),
        Line::raw(""),
        Line::styled(
            format!("empty base = {} (default)", default_base.name),
            Style::new().fg(Color::DarkGray),
        ),
    ];
    if let Some(time) = default_base.last_fetch {
        lines.push(Line::styled(
            format!("last fetch: {}", ago(time)),
            Style::new().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::styled(
        "enter create   tab switch field   esc cancel",
        Style::new().fg(Color::DarkGray),
    ));
    let area = centered(f.area(), 56, (lines.len() + 2) as u16);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Text::from(lines)).block(Block::bordered().title(" New worktree ")),
        area,
    );
}

fn draw_command(f: &mut Frame, input: &str) {
    let lines = vec![
        Line::from(vec![
            Span::styled("$ ", Style::new().fg(Color::Yellow)),
            Span::raw(format!("{input}▏")),
        ]),
        Line::raw(""),
        Line::styled(
            "enter run in worktree   esc cancel",
            Style::new().fg(Color::DarkGray),
        ),
    ];
    let area = centered(f.area(), 60, (lines.len() + 2) as u16);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(Text::from(lines)).block(Block::bordered().title(" Run command ")),
        area,
    );
}

/// A centered rect of at most `width` x `height`, clamped to `area`.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WorktreeStatus;
    use crate::tui::app::Msg;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::path::PathBuf;

    fn info(name: &str, is_main: bool) -> WorktreeInfo {
        WorktreeInfo {
            name: name.to_string(),
            path: PathBuf::from(format!("/wt/{name}")),
            branch: Some(name.to_string()),
            head: Some("abc1234".to_string()),
            is_main,
            is_missing: false,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status: Some(WorktreeStatus {
                dirty: name.contains("dirty"),
                dirty_count: usize::from(name.contains("dirty")),
                ahead: Some(2),
                behind: Some(1),
                upstream_gone: false,
                merged: name.contains("done"),
                new: false,
                unique_commits: None,
            }),
        }
    }

    fn new_app() -> App {
        App::new(
            DefaultBase {
                name: "origin/main".to_string(),
                last_fetch: Some(std::time::SystemTime::now()),
            },
            vec!["main".to_string()],
        )
    }

    fn app() -> App {
        let mut app = new_app();
        app.update(Msg::RowsLoaded {
            generation: 0,
            rows: vec![
                info("main", true),
                info("dirty-feat", false),
                info("done", false),
            ],
            with_status: true,
        });
        app
    }

    fn render(app: &App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn press(app: &mut App, code: KeyCode) {
        app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    #[test]
    fn list_screen_shows_rows_badges_and_footer() {
        let app = app();
        let out = render(&app, 120, 30);
        assert!(out.contains("Worktrees"));
        assert!(out.contains("main"));
        assert!(out.contains("dirty-feat"));
        assert!(out.contains("[main]"));
        assert!(out.contains("[merged]"));
        assert!(out.contains("↑2 ↓1"));
        assert!(out.contains("[dirty]"), "dirty badge");
        assert!(out.contains("? help"), "footer rendered");
    }

    #[test]
    fn footer_fits_and_keeps_whole_hints_with_help_and_quit_first() {
        let app = app();
        for width in [80u16, 60, 20] {
            let out = render(&app, width, 24);
            let footer = out.lines().last().unwrap().trim_end();
            assert!(
                display_width(footer) <= usize::from(width),
                "width {width}: {footer:?}"
            );
            assert!(
                footer.starts_with("? help  q quit"),
                "width {width}: {footer:?}"
            );
            for part in footer.split("  ") {
                assert!(
                    FOOTER_HINTS.contains(&part),
                    "width {width}: cut hint {part:?} in {footer:?}"
                );
            }
        }
    }

    #[test]
    fn filter_footer_replaces_help_and_quit_while_editing() {
        let mut app = app();
        press(&mut app, KeyCode::Char('/'));
        let out = render(&app, 80, 24);
        let footer = out.lines().last().unwrap().trim_end();
        assert_eq!(footer, "enter apply  esc clear  ctrl-c quit");
        assert!(!footer.contains("? help"));
        assert!(!footer.contains("q quit"));
    }

    #[test]
    fn list_row_shows_branch_once_and_detached_head_in_parens() {
        let mut app = app();
        let mut detached = info("detached-wt", false);
        detached.branch = None;
        detached.head = Some("deadbeef".to_string());
        app.update(Msg::RowsLoaded {
            generation: 0,
            rows: vec![info("main", true), info("dirty-feat", false), detached],
            with_status: true,
        });
        let out = render(&app, 80, 24);
        let dirty_line = out.lines().find(|l| l.contains("dirty-feat")).unwrap();
        let list_part = dirty_line.split('│').nth(1).unwrap();
        assert_eq!(
            list_part.matches("dirty-feat").count(),
            1,
            "branch should appear once: {list_part:?}"
        );
        let detached_line = out.lines().find(|l| l.contains("detached-wt")).unwrap();
        assert!(detached_line.contains("(deadbeef)"), "{detached_line:?}");
    }

    #[test]
    fn long_branch_keeps_dirty_and_merged_badges_visible_at_80_cols() {
        let long_name = "feature/customer-billing-portal-with-invoices";
        let mut long = info(long_name, false);
        long.status = Some(WorktreeStatus {
            dirty: true,
            dirty_count: 1,
            ahead: Some(2),
            behind: Some(1),
            upstream_gone: false,
            merged: true,
            new: false,
            unique_commits: None,
        });
        let mut app = new_app();
        app.update(Msg::RowsLoaded {
            generation: 0,
            rows: vec![info("main", true), long],
            with_status: true,
        });
        let out = render(&app, 80, 24);
        assert!(out.contains("[dirty]"), "{out}");
        assert!(out.contains("[merged]"), "{out}");
        assert!(!out.contains(long_name), "long name should be cut:\n{out}");
    }

    #[test]
    fn current_marker_appears_only_on_current_row() {
        let mut app = app();
        app.current = Some(PathBuf::from("/wt/dirty-feat"));
        let out = render(&app, 80, 24);
        let list_rows: Vec<&str> = out
            .lines()
            .filter_map(|l| l.split('│').nth(1))
            .filter(|cell| {
                cell.contains("main") || cell.contains("dirty-feat") || cell.contains("done")
            })
            .collect();
        let marked: Vec<&&str> = list_rows.iter().filter(|r| r.starts_with(" * ")).collect();
        assert_eq!(marked.len(), 1, "{list_rows:?}");
        assert!(marked[0].contains("dirty-feat"), "{marked:?}");
        assert!(
            list_rows.iter().filter(|r| r.contains('*')).count() == 1,
            "{list_rows:?}"
        );
    }

    #[test]
    fn detail_pane_shows_loaded_details() {
        let mut app = app();
        app.details.insert(
            PathBuf::from("/wt/main"),
            Some(crate::worktree::WorktreeDetails {
                upstream: Some("origin/main".to_string()),
                dirty_files: vec!["src/lib.rs".to_string()],
                dirty_total: Some(18),
                commits: vec![crate::worktree::CommitLine {
                    id: "abc1234".to_string(),
                    summary: "initial commit".to_string(),
                }],
            }),
        );
        let out = render(&app, 120, 30);
        assert!(out.contains("Details"));
        assert!(out.contains("origin/main"));
        assert!(out.contains("/wt/main"));
        assert!(out.contains("src/lib.rs"));
        assert!(out.contains("… and 17 more"));
        assert!(out.contains("initial commit"));
    }

    #[test]
    fn detail_pane_cuts_long_path_from_the_front() {
        let mut long = info("billing", false);
        long.path = PathBuf::from("/very/deep/nested/directory/tree/project-worktrees/billing");
        let mut app = new_app();
        app.update(Msg::RowsLoaded {
            generation: 0,
            rows: vec![long],
            with_status: true,
        });
        let out = render(&app, 80, 24);
        assert!(
            out.contains("…/billing") || out.contains("…\\billing"),
            "{out}"
        );
    }

    #[test]
    fn detail_pane_does_not_report_a_failed_dirty_scan_as_clean() {
        let mut app = app();
        app.details.insert(
            PathBuf::from("/wt/main"),
            Some(crate::worktree::WorktreeDetails {
                upstream: None,
                dirty_files: vec![],
                dirty_total: None,
                commits: vec![],
            }),
        );
        let out = render(&app, 120, 30);
        assert!(
            out.contains("changes (unavailable)"),
            "a failed status scan must not look like zero dirty files: {out}"
        );
        assert!(
            !out.contains("changes (0)"),
            "a failed status scan must not render as known-clean: {out}"
        );
    }

    #[test]
    fn detail_pane_shows_loading_placeholder() {
        let app = app();
        let out = render(&app, 120, 30);
        assert!(out.contains("loading details…"));
    }

    #[test]
    fn confirm_remove_modal_renders_force_state() {
        let mut app = app();
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('d'));
        let out = render(&app, 120, 30);
        assert!(out.contains("Remove worktree 'dirty-feat'?"));
        assert!(out.contains("uncommitted changes"));
        assert!(out.contains("force: [ ]"));
        press(&mut app, KeyCode::Char('f'));
        let out = render(&app, 120, 30);
        assert!(out.contains("force: [x]"));
    }

    #[test]
    fn confirm_prune_modal_lists_candidates() {
        let mut app = app();
        press(&mut app, KeyCode::Char('p'));
        let out = render(&app, 120, 30);
        assert!(out.contains("Prune 1 worktree(s)?"));
        assert!(out.contains("done"));
    }

    #[test]
    fn create_form_renders_fields_and_the_real_default_base() {
        let mut app = app();
        press(&mut app, KeyCode::Char('n'));
        let out = render(&app, 120, 30);
        assert!(out.contains("New worktree"));
        assert!(out.contains("branch"));
        assert!(out.contains("empty base = origin/main (default)"));
        assert!(out.contains("last fetch: just now"));
    }

    #[test]
    fn help_overlay_lists_bindings() {
        let mut app = app();
        press(&mut app, KeyCode::Char('?'));
        let out = render(&app, 120, 30);
        assert!(out.contains("Help"));
        assert!(out.contains("fuzzy filter"));
        let small = render(&app, 80, 24);
        assert!(small.contains("or stale worktrees)"), "{small}");
        assert!(small.contains("the worktree you are in"), "{small}");
    }

    #[test]
    fn filter_and_loading_indicator_show_in_title() {
        let mut app = app();
        app.status_loading = true;
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('d'));
        let out = render(&app, 120, 30);
        assert!(out.contains("/d"));
        assert!(out.contains("loading status…"));
    }
}
