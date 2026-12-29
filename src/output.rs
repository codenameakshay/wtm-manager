//! Output rendering: color decisions, the human table for `wtm list`, and
//! JSON output.

use std::ffi::OsStr;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::path::Path;

use comfy_table::{Cell, Color, ContentArrangement, Table};

use crate::model::WorktreeInfo;

/// When to use colored output on stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorMode {
    /// Color only when stdout is a terminal and `NO_COLOR` is unset.
    Auto,
    /// Always emit color escapes.
    Always,
    /// Never emit color escapes.
    Never,
}

/// True when color should be used on stdout: `Always` ⇒ true; `Never` ⇒
/// false; `Auto` ⇒ stdout is a TTY and the `NO_COLOR` environment variable
/// is unset or empty.
pub fn use_color(mode: ColorMode) -> bool {
    color_enabled(mode, std::io::stdout().is_terminal())
}

/// Shared `--color`/`NO_COLOR` decision for any output stream: `Always` ⇒
/// true; `Never` ⇒ false; `Auto` ⇒ `is_tty` and `NO_COLOR` unset or empty.
pub fn color_enabled(mode: ColorMode, is_tty: bool) -> bool {
    decide_color(mode, is_tty, std::env::var_os("NO_COLOR").as_deref())
}

fn decide_color(mode: ColorMode, is_tty: bool, no_color: Option<&OsStr>) -> bool {
    match mode {
        ColorMode::Always => true,
        ColorMode::Never => false,
        ColorMode::Auto => is_tty && no_color.is_none_or(|v| v.is_empty()),
    }
}

/// Render the human-readable table for `wtm list`.
///
/// Columns: NAME (branch or registry name, the main worktree marked with
/// `*`), PATH (with `~` abbreviation), HEAD, AHEAD/BEHIND (`↑2 ↓1`, `-`
/// when there is no upstream, `gone` when the upstream vanished), STATUS
/// (badges: dirty/new/merged/missing/locked/prunable). When `with_status` is
/// false the status-derived columns are omitted entirely.
pub fn render_table(items: &[WorktreeInfo], color: bool, with_status: bool) -> String {
    let home = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
    let mut table = Table::new();
    table.load_preset(comfy_table::presets::NOTHING);
    table.set_content_arrangement(ContentArrangement::Dynamic);
    if color {
        table.enforce_styling();
    } else {
        table.force_no_tty();
    }

    let cols = if with_status { 5 } else { 3 };
    let mut header = Vec::with_capacity(cols);
    header.extend(["NAME", "PATH", "HEAD"]);
    if with_status {
        header.push("AHEAD/BEHIND");
        header.push("STATUS");
    }
    table.set_header(header);

    for info in items {
        let name = if info.is_main {
            format!("{} *", info.display_name())
        } else {
            info.display_name().to_string()
        };
        let mut row = Vec::with_capacity(cols);
        row.push(Cell::new(name));
        row.push(Cell::new(abbreviate_path(&info.path, home.as_deref())));
        row.push(Cell::new(info.head.as_deref().unwrap_or("-")));
        if with_status {
            row.push(ahead_behind_cell(info));
            row.push(status_cell(info));
        }
        table.add_row(row);
    }

    table.to_string()
}

/// Write the rendered human-readable table to stdout via a locked buffered
/// writer in a single write + flush.
pub fn print_table(items: &[WorktreeInfo], color: bool, with_status: bool) {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let _ = write_table(&mut out, items, color, with_status);
    let _ = out.flush();
}

fn write_table<W: Write>(
    writer: &mut W,
    items: &[WorktreeInfo],
    color: bool,
    with_status: bool,
) -> io::Result<()> {
    let rendered = render_table(items, color, with_status);
    writer.write_all(rendered.as_bytes())?;
    writer.write_all(b"\n")
}

/// Render the `--json` output: a pretty-printed array of [`WorktreeInfo`]
/// with the stable field names declared in `model.rs`.
pub fn render_json(items: &[WorktreeInfo]) -> String {
    let mut buf = Vec::with_capacity(items.len().saturating_mul(320).max(2));
    serde_json::to_writer_pretty(&mut buf, items).expect(
        "WorktreeInfo serialization is infallible (plain data, no maps with non-string keys)",
    );
    String::from_utf8(buf).expect("serde_json always emits valid UTF-8")
}

/// Pretty-print a mutation `--json` object to stdout via a locked buffered
/// writer (zero intermediate `String` allocation).
pub fn print_json(value: &impl serde::Serialize) {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    write_json(&mut out, value);
    let _ = out.flush();
}

fn write_json<W: Write>(writer: &mut W, value: &impl serde::Serialize) {
    if let Err(err) = serde_json::to_writer_pretty(&mut *writer, value) {
        assert!(
            err.is_io(),
            "mutation JSON is plain data with string keys: {err}"
        );
        return;
    }
    let _ = writer.write_all(b"\n");
}

/// Replace a leading `$HOME` prefix with `~`, using the platform's separator.
pub fn abbreviate_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Ok(rest) = path.strip_prefix(home) {
            return if rest.as_os_str().is_empty() {
                "~".to_string()
            } else {
                format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display())
            };
        }
    }
    path.display().to_string()
}

/// The AHEAD/BEHIND cell: `gone` when the upstream vanished, `↑a ↓b` when an
/// upstream exists, `-` otherwise (no upstream, or status not computed).
fn ahead_behind_cell(info: &WorktreeInfo) -> Cell {
    match &info.status {
        Some(s) if s.upstream_gone => Cell::new("gone").fg(Color::Red),
        Some(s) => match (s.ahead, s.behind) {
            (Some(0), Some(0)) => Cell::new("↑0 ↓0"),
            (Some(a), Some(b)) => Cell::new(format!("↑{a} ↓{b}")).fg(Color::Cyan),
            _ => Cell::new("-"),
        },
        None if info.is_missing || crate::platform::is_foreign_path(&info.path) => Cell::new("-"),
        None => Cell::new("unavailable").fg(Color::Red),
    }
}

/// The STATUS cell: space-separated badges. The whole cell is tinted by the
/// most significant badge (missing > dirty > prunable > locked > merged/new);
/// comfy-table styles per cell, not per word.
fn status_cell(info: &WorktreeInfo) -> Cell {
    if info.status.is_none() && !info.is_missing && !crate::platform::is_foreign_path(&info.path) {
        return Cell::new("unavailable").fg(Color::Red);
    }
    let mut badges = [""; 5];
    let mut len = 0usize;
    if let Some(s) = &info.status {
        if s.dirty {
            badges[len] = "dirty";
            len += 1;
        }
        if s.merged {
            badges[len] = "merged";
            len += 1;
        } else if s.new {
            badges[len] = "new";
            len += 1;
        }
    }
    if info.is_missing {
        badges[len] = "missing";
        len += 1;
    }
    if info.is_locked {
        badges[len] = "locked";
        len += 1;
    }
    if info.is_prunable {
        badges[len] = "prunable";
        len += 1;
    }
    if len == 0 {
        return Cell::new("-");
    }
    let color = if info.is_missing {
        Color::Red
    } else if info.status.as_ref().is_some_and(|s| s.dirty) {
        Color::Yellow
    } else if info.is_prunable {
        Color::Magenta
    } else if info.is_locked {
        Color::Blue
    } else {
        // Only "merged" or "new" remains possible here.
        Color::Green
    };
    if len == 1 {
        Cell::new(badges[0]).fg(color)
    } else {
        Cell::new(badges[..len].join(" ")).fg(color)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::PathBuf;

    use super::*;
    use crate::model::{WorktreeInfo, WorktreeStatus};

    fn info(name: &str, branch: Option<&str>, is_main: bool) -> WorktreeInfo {
        WorktreeInfo {
            name: name.to_string(),
            path: PathBuf::from(format!("/work/{name}")),
            branch: branch.map(str::to_string),
            head: Some("abc1234".to_string()),
            is_main,
            is_missing: false,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status: None,
        }
    }

    fn status(
        dirty: bool,
        ahead: Option<usize>,
        behind: Option<usize>,
        upstream_gone: bool,
        merged: bool,
    ) -> WorktreeStatus {
        WorktreeStatus {
            dirty,
            dirty_count: usize::from(dirty),
            ahead,
            behind,
            upstream_gone,
            merged,
            new: false,
            unique_commits: None,
        }
    }

    #[test]
    fn auto_color_requires_tty() {
        assert!(!decide_color(ColorMode::Auto, false, None));
        assert!(decide_color(ColorMode::Auto, true, None));
    }

    #[test]
    fn auto_color_respects_no_color() {
        assert!(!decide_color(ColorMode::Auto, true, Some(OsStr::new("1"))));
        // An empty NO_COLOR counts as unset per the informal spec.
        assert!(decide_color(ColorMode::Auto, true, Some(OsStr::new(""))));
    }

    #[test]
    fn abbreviates_home_prefix() {
        let home = PathBuf::from("/Users/me");
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            abbreviate_path(&home.join("dev").join("x"), Some(&home)),
            format!("~{sep}dev{sep}x")
        );
        #[cfg(windows)]
        assert_eq!(
            abbreviate_path(
                Path::new(r"C:\Users\me\AppData\Local\x"),
                Some(Path::new(r"C:\Users\me"))
            ),
            r"~\AppData\Local\x"
        );
        assert_eq!(abbreviate_path(Path::new("/Users/me"), Some(&home)), "~");
        assert_eq!(
            abbreviate_path(Path::new("/opt/dev/x"), Some(&home)),
            "/opt/dev/x"
        );
        assert_eq!(abbreviate_path(Path::new("/opt/dev/x"), None), "/opt/dev/x");
    }

    #[test]
    fn table_marks_main_and_shows_ahead_behind() {
        let mut main = info("main", Some("main"), true);
        main.status = Some(status(false, Some(0), Some(0), false, false));
        let mut feat = info("feature-x", Some("feature/x"), false);
        feat.status = Some(status(true, Some(2), Some(1), false, false));
        let rendered = render_table(&[main, feat], false, true);

        assert!(rendered.contains("NAME"));
        assert!(rendered.contains("AHEAD/BEHIND"));
        assert!(rendered.contains("STATUS"));
        assert!(rendered.contains("main *"));
        assert!(rendered.contains("feature/x"));
        assert!(rendered.contains("↑2 ↓1"));
        assert!(rendered.contains("↑0 ↓0"));
        assert!(rendered.contains("dirty"));
        assert!(rendered.contains("abc1234"));
        // No ANSI escapes when color is off.
        assert!(!rendered.contains('\u{1b}'));
    }

    #[test]
    fn table_shows_gone_and_missing_badges() {
        let mut gone = info("old", Some("old-branch"), false);
        gone.status = Some(status(false, None, None, true, true));
        let mut missing = info("lost", None, false);
        missing.is_missing = true;
        missing.head = None;
        let rendered = render_table(&[gone, missing], false, true);

        assert!(rendered.contains("gone"));
        assert!(rendered.contains("merged"));
        assert!(rendered.contains("missing"));
        // Missing worktree without a branch falls back to the registry name.
        assert!(rendered.contains("lost"));
    }

    #[test]
    fn table_without_status_omits_status_columns() {
        let rendered = render_table(&[info("main", Some("main"), true)], false, false);
        assert!(rendered.contains("NAME"));
        assert!(rendered.contains("HEAD"));
        assert!(!rendered.contains("AHEAD/BEHIND"));
        assert!(!rendered.contains("STATUS"));
    }

    #[test]
    fn table_with_color_emits_ansi() {
        let mut dirty = info("d", Some("d"), false);
        dirty.status = Some(status(true, None, None, false, false));
        let rendered = render_table(&[dirty], true, true);
        assert!(rendered.contains('\u{1b}'));
    }

    #[test]
    fn json_is_a_stable_pretty_array() {
        let mut item = info("feature-x", Some("feature/x"), false);
        item.status = Some(status(true, Some(2), Some(1), false, false));
        let json = render_json(&[item]);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        let arr = value.as_array().expect("top-level array");
        assert_eq!(arr.len(), 1);
        let obj = &arr[0];
        assert_eq!(obj["name"], "feature-x");
        assert_eq!(obj["branch"], "feature/x");
        assert_eq!(obj["is_main"], false);
        assert_eq!(obj["status"]["dirty"], true);
        assert_eq!(obj["status"]["ahead"], 2);
        assert_eq!(obj["status"]["behind"], 1);
        // Pretty-printed (multi-line) output.
        assert!(json.contains('\n'));
    }

    #[test]
    fn json_of_empty_list_is_empty_array() {
        assert_eq!(render_json(&[]), "[]");
    }

    #[test]
    fn buffered_writers_emit_trailing_newline() {
        let items = vec![info("main", Some("main"), true)];
        let mut table_buf = Vec::new();
        write_table(&mut table_buf, &items, false, false).unwrap();
        let table_str = String::from_utf8(table_buf).unwrap();
        assert_eq!(
            table_str,
            format!("{}\n", render_table(&items, false, false))
        );

        let mut json_buf = Vec::new();
        write_json(&mut json_buf, &items);
        let json_str = String::from_utf8(json_buf).unwrap();
        assert_eq!(json_str, format!("{}\n", render_json(&items)));
    }

    #[test]
    fn table_shows_locked_not_unavailable_for_foreign_worktree() {
        let mut foreign = info("wt-foreign", Some("wt-foreign"), false);
        foreign.path = PathBuf::from(if cfg!(windows) {
            "/home/me/wt-foreign"
        } else {
            "C:/Users/me/wt-foreign"
        });
        foreign.is_locked = true;
        foreign.lock_reason = Some(crate::platform::FOREIGN_LOCK_REASON.to_string());
        foreign.status = None;

        let rendered = render_table(&[foreign], false, true);
        assert!(
            rendered.contains("locked"),
            "foreign worktree must show locked badge:\n{rendered}"
        );
        assert!(
            !rendered.contains("unavailable"),
            "foreign worktree must not show unavailable:\n{rendered}"
        );
    }
}
