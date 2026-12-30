//! The command palette (⌘K): one overlay, fuzzy search over both the open
//! repository's worktrees and the app's own actions.
//!
//! Split the same way [`crate::dialogs`] splits from [`crate::app`]: the
//! fuzzy scorer and result ranking ([`fuzzy_match`], [`compute_results`])
//! are pure and heavily unit tested here, while the interactive wiring
//! (subscribing to the search field, dispatching a chosen result) lives on
//! `WtmApp` in `app.rs` — the palette needs `Context<WtmApp>` to call back
//! into the very actions it lists (New Worktree, Reload, …), so unlike
//! `dialogs.rs` it cannot stay fully decoupled from the view that hosts it.
//!
//! # Focus
//!
//! The palette is exactly the overlay the focus-reclaim guard in
//! `WtmApp::render` warns about: its `TextInput` is mounted for the first
//! time on the same frame that opens it, so `WtmApp::overlay_open` must
//! already report `true` (via `self.palette.is_some()`) before that frame
//! renders, or the reclaim check would steal focus back to the root before
//! the palette's field ever gets it. See `app.rs`'s `on_open_palette` and
//! `overlay_open` for the two ends of that wiring.
//!
//! # Keyboard
//!
//! The search field's own keymap (`text_input::TextInput`) only binds
//! Enter (`InputEvent::Submit`) and Escape (`InputEvent::Cancel`) — both
//! wired through [`PaletteState::new`]'s subscription, the same shape
//! `dialogs::CreateState::new` uses for its fields. Up/Down are not part of
//! that keymap at all, so nothing would move the highlight without extra
//! wiring: `app.rs` attaches a raw `on_key_down` to the palette's card
//! (`WtmApp::on_palette_key_down`) that catches Up/Down directly, plus
//! ⌘+Enter — a keystroke distinct enough from plain Enter that it never
//! reaches `TextInput`'s "enter" binding at all (gpui keybindings match
//! modifiers exactly), so this is the only place that can see it.

use std::cell::RefCell;

use gpui::prelude::*;
use gpui::{
    div, px, AnyElement, App, Context, Entity, Role, ScrollHandle, SharedString, Subscription,
    Window,
};
use wtm::model::WorktreeInfo;

use crate::app::WtmApp;
use crate::assets::icons;
use crate::motion;
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{
    scrim, Theme, RADIUS_CONTROL, SCRIM_ALPHA_DARK, SPACE_12, SPACE_2, SPACE_4, SPACE_6, SPACE_8,
};
use crate::ui::{self, Press as _};

/// Width of the palette card. Deliberately wider than the ~400-440px
/// dialogs in `dialogs.rs`: a search result list reads two branch names or
/// a label-plus-shortcut pair per row, which needs more horizontal room
/// than a form field does.
const WIDTH: f32 = 560.0;
/// Distance from the top of the window to the palette's backdrop spacer —
/// a command palette anchored near the top (Spotlight/Sublime's "goto
/// anything" placement) reads as transient in a way a vertically centered
/// one does not, which matters here because the palette can jump-open
/// another repository's worktree out from under the user.
const TOP_OFFSET: f32 = 120.0;
const MAX_RESULTS_HEIGHT: f32 = 360.0;

// ---------------------------------------------------------------------
// Fuzzy scorer — pure, unit tested below.
// ---------------------------------------------------------------------

/// Base score for any matched character.
const BASE: i64 = 10;
/// Bonus for a character matched right at a word boundary (string start,
/// or right after `/`, `-`, `_`, `.`, ` `, or a lower-to-upper case
/// transition) — this is what lets `mwg` land on the initials of
/// `migrate`/`wtm`/`gpui` in `t3code/migrate-wtm-to-gpui-app` instead of
/// some earlier, less meaningful triple of letters.
const BOUNDARY_BONUS: i64 = 8;
/// Extra bonus when a match immediately follows the previous one — a
/// contiguous run reads as "found it" more than the same letters scattered
/// with gaps, even when both are otherwise equally boundary-aligned.
const CONSECUTIVE_BONUS: i64 = 6;

/// One scored match: `indices` are `char` offsets into `candidate`, in
/// increasing order, matched to `query`'s characters one-for-one — for
/// splitting the label into highlighted spans when rendering, and cheap
/// enough to always compute alongside the score since a palette's
/// candidate list is never more than a few hundred entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i64,
    pub indices: Vec<usize>,
}

/// Reusable flat DP scratch buffers so scoring hundreds of candidates allocates
/// zero intermediate DP vectors per candidate.
#[derive(Default)]
struct FuzzyScratch {
    prev_dp: Vec<i64>,
    curr_dp: Vec<i64>,
    back: Vec<usize>,
    q_chars: Vec<char>,
    c_lower: Vec<char>,
    c_orig: Vec<char>,
    c_orig_idx: Vec<usize>,
}

thread_local! {
    static FUZZY_SCRATCH: RefCell<FuzzyScratch> = RefCell::new(FuzzyScratch::default());
}

/// Zero-allocation O(N) case-insensitive ASCII subsequence check.
#[inline]
fn ascii_is_subsequence(qb: &[u8], cb: &[u8]) -> bool {
    if qb.len() > cb.len() {
        return false;
    }
    let mut qi = 0;
    for &b in cb {
        if b.eq_ignore_ascii_case(&qb[qi]) {
            qi += 1;
            if qi == qb.len() {
                return true;
            }
        }
    }
    false
}

/// Zero-allocation O(N) case-insensitive Unicode subsequence check.
fn unicode_is_subsequence(query: &str, candidate: &str) -> bool {
    let mut q_iter = query.chars().flat_map(char::to_lowercase);
    let Some(mut target) = q_iter.next() else {
        return true;
    };
    for c in candidate.chars().flat_map(char::to_lowercase) {
        if c == target {
            match q_iter.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}

/// Fast zero-allocation boolean predicate equivalent to
/// `fuzzy_match(query, candidate).is_some()`. Used by filter paths (like the
/// main worktree list filter) that only need match/no-match, not scores or
/// highlighted indices.
pub fn fuzzy_is_match(query: &str, candidate: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    if query.is_ascii() && candidate.is_ascii() {
        ascii_is_subsequence(query.as_bytes(), candidate.as_bytes())
    } else {
        unicode_is_subsequence(query, candidate)
    }
}

/// Score `candidate` as a fuzzy subsequence match for `query`, or `None`
/// if `query`'s characters do not all appear in `candidate` in order.
/// Case-insensitive. An empty (or all-whitespace) `query` matches every
/// candidate with a flat score of `0` and no highlighted characters — the
/// palette's "browse everything" state before the user types anything.
///
/// Runs a zero-allocation O(N) subsequence pre-filter first so non-matches
/// return `None` without touching the allocator, then scores matches with a
/// flat 1D dynamic program backed by reusable thread-local scratch buffers.
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    let query = query.trim();
    if query.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            indices: Vec::new(),
        });
    }

    if query.is_ascii() && candidate.is_ascii() {
        let qb = query.as_bytes();
        let cb = candidate.as_bytes();
        if !ascii_is_subsequence(qb, cb) {
            return None;
        }
        return FUZZY_SCRATCH.with(|cell| {
            if let Ok(mut scratch) = cell.try_borrow_mut() {
                fuzzy_match_ascii_with_scratch(qb, cb, &mut scratch)
            } else {
                let mut scratch = FuzzyScratch::default();
                fuzzy_match_ascii_with_scratch(qb, cb, &mut scratch)
            }
        });
    }

    if !unicode_is_subsequence(query, candidate) {
        return None;
    }

    FUZZY_SCRATCH.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            fuzzy_match_unicode_with_scratch(query, candidate, &mut scratch)
        } else {
            let mut scratch = FuzzyScratch::default();
            fuzzy_match_unicode_with_scratch(query, candidate, &mut scratch)
        }
    })
}

fn fuzzy_match_ascii_with_scratch(
    qb: &[u8],
    cb: &[u8],
    scratch: &mut FuzzyScratch,
) -> Option<FuzzyMatch> {
    let qlen = qb.len();
    let clen = cb.len();
    if qlen == 0 || qlen > clen {
        return None;
    }

    const NEG_INF: i64 = i64::MIN / 2;
    if scratch.prev_dp.len() < clen {
        scratch.prev_dp.resize(clen, NEG_INF);
    }
    if scratch.curr_dp.len() < clen {
        scratch.curr_dp.resize(clen, NEG_INF);
    }
    let back_needed = qlen * clen;
    if scratch.back.len() < back_needed {
        scratch.back.resize(back_needed, usize::MAX);
    }

    let prev_dp = &mut scratch.prev_dp[..clen];
    let curr_dp = &mut scratch.curr_dp[..clen];
    let back = &mut scratch.back[..back_needed];

    let q0 = qb[0];
    for j in 0..clen {
        prev_dp[j] = if cb[j].eq_ignore_ascii_case(&q0) {
            ascii_char_score(j, None, cb)
        } else {
            NEG_INF
        };
    }

    for (i, &qi) in qb.iter().enumerate().skip(1) {
        let mut running_best = NEG_INF;
        let mut running_best_k = usize::MAX;
        let row_offset = i * clen;
        for j in 0..clen {
            if j > 0 && prev_dp[j - 1] > running_best {
                running_best = prev_dp[j - 1];
                running_best_k = j - 1;
            }
            if cb[j].eq_ignore_ascii_case(&qi) && running_best > NEG_INF {
                curr_dp[j] = running_best + ascii_char_score(j, Some(running_best_k), cb);
                back[row_offset + j] = running_best_k;
            } else {
                curr_dp[j] = NEG_INF;
            }
        }
        prev_dp.copy_from_slice(curr_dp);
    }

    let mut best_score = NEG_INF;
    let mut best_j = usize::MAX;
    for (j, &score) in prev_dp.iter().enumerate() {
        // `>=` matches `Iterator::max_by_key`, which breaks ties in favor of
        // the last maximum element.
        if score > NEG_INF && (best_j == usize::MAX || score >= best_score) {
            best_score = score;
            best_j = j;
        }
    }
    if best_j == usize::MAX {
        return None;
    }

    let mut indices = vec![0usize; qlen];
    let mut j = best_j;
    for i in (0..qlen).rev() {
        indices[i] = j;
        if i > 0 {
            j = back[i * clen + j];
        }
    }
    Some(FuzzyMatch {
        score: best_score,
        indices,
    })
}

fn fuzzy_match_unicode_with_scratch(
    query: &str,
    candidate: &str,
    scratch: &mut FuzzyScratch,
) -> Option<FuzzyMatch> {
    scratch.q_chars.clear();
    scratch
        .q_chars
        .extend(query.chars().flat_map(char::to_lowercase));
    scratch.c_lower.clear();
    scratch.c_orig.clear();
    scratch.c_orig_idx.clear();
    // Map each lowered char back to its source character and char offset so
    // case-expanding characters (e.g. 'İ' -> 'i' + '\u{0307}') keep `c_orig`
    // aligned with `c_lower` (never panicking out of bounds) and yield valid
    // char indices into `candidate`.
    for (orig_ix, ch) in candidate.chars().enumerate() {
        for lc in ch.to_lowercase() {
            scratch.c_lower.push(lc);
            scratch.c_orig.push(ch);
            scratch.c_orig_idx.push(orig_ix);
        }
    }

    let qlen = scratch.q_chars.len();
    let clen = scratch.c_lower.len();
    if qlen == 0 || qlen > clen {
        return None;
    }

    const NEG_INF: i64 = i64::MIN / 2;
    if scratch.prev_dp.len() < clen {
        scratch.prev_dp.resize(clen, NEG_INF);
    }
    if scratch.curr_dp.len() < clen {
        scratch.curr_dp.resize(clen, NEG_INF);
    }
    let back_needed = qlen * clen;
    if scratch.back.len() < back_needed {
        scratch.back.resize(back_needed, usize::MAX);
    }

    let q = &scratch.q_chars[..qlen];
    let c_lower = &scratch.c_lower[..clen];
    let c_orig = &scratch.c_orig[..clen];
    let c_orig_idx = &scratch.c_orig_idx[..clen];
    let prev_dp = &mut scratch.prev_dp[..clen];
    let curr_dp = &mut scratch.curr_dp[..clen];
    let back = &mut scratch.back[..back_needed];

    for j in 0..clen {
        prev_dp[j] = if c_lower[j] == q[0] {
            char_score(j, None, c_orig)
        } else {
            NEG_INF
        };
    }
    for (i, &qi) in q.iter().enumerate().skip(1) {
        let mut running_best = NEG_INF;
        let mut running_best_k = usize::MAX;
        let row_offset = i * clen;
        for j in 0..clen {
            if j > 0 && prev_dp[j - 1] > running_best {
                running_best = prev_dp[j - 1];
                running_best_k = j - 1;
            }
            if c_lower[j] == qi && running_best > NEG_INF {
                curr_dp[j] = running_best + char_score(j, Some(running_best_k), c_orig);
                back[row_offset + j] = running_best_k;
            } else {
                curr_dp[j] = NEG_INF;
            }
        }
        prev_dp.copy_from_slice(curr_dp);
    }

    let mut best_score = NEG_INF;
    let mut best_j = usize::MAX;
    for (j, &score) in prev_dp.iter().enumerate() {
        if score > NEG_INF && (best_j == usize::MAX || score >= best_score) {
            best_score = score;
            best_j = j;
        }
    }
    if best_j == usize::MAX {
        return None;
    }

    let mut indices = vec![0usize; qlen];
    let mut j = best_j;
    for i in (0..qlen).rev() {
        indices[i] = c_orig_idx[j];
        if i > 0 {
            j = back[i * clen + j];
        }
    }
    indices.dedup();
    Some(FuzzyMatch {
        score: best_score,
        indices,
    })
}

/// ASCII counterpart to [`char_score`], operating directly on UTF-8 bytes
/// without building `Vec<char>` copies.
#[inline]
fn ascii_char_score(j: usize, prev: Option<usize>, bytes: &[u8]) -> i64 {
    let is_boundary = j == 0
        || matches!(bytes[j - 1], b'/' | b'-' | b'_' | b'.' | b' ')
        || (bytes[j - 1].is_ascii_lowercase() && bytes[j].is_ascii_uppercase());
    let mut score = BASE + if is_boundary { BOUNDARY_BONUS } else { 0 };
    score += match prev {
        Some(p) if j == p + 1 => CONSECUTIVE_BONUS,
        Some(p) => -((j - p - 1) as i64),
        None => -(j as i64),
    };
    score
}

/// The score contribution of matching a single character at position `j`,
/// given the position it followed (`None` for the query's first
/// character).
fn char_score(j: usize, prev: Option<usize>, chars: &[char]) -> i64 {
    let is_boundary = j == 0
        || matches!(chars[j - 1], '/' | '-' | '_' | '.' | ' ')
        || (chars[j - 1].is_lowercase() && chars[j].is_uppercase());
    let mut score = BASE + if is_boundary { BOUNDARY_BONUS } else { 0 };
    score += match prev {
        Some(p) if j == p + 1 => CONSECUTIVE_BONUS,
        Some(p) => -((j - p - 1) as i64),
        None => -(j as i64),
    };
    score
}

// ---------------------------------------------------------------------
// Commands table
// ---------------------------------------------------------------------

/// One of the app's actions, as offered in the palette's "Commands"
/// section. `app.rs`'s `WtmApp::run_palette_command` is the other half of
/// this table: every variant here has exactly one arm there, dispatching
/// through the same `WtmApp::on_*` method the real keystroke or button
/// already calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandId {
    NewWorktree,
    RemoveWorktree,
    Prune,
    Reload,
    OpenEditor,
    OpenTerminal,
    RevealFinder,
    CopyPath,
    ToggleSidebar,
    ToggleDetailPanel,
    Settings,
    FetchRemote,
    AddRepository,
    AddHost,
    RemoveMissingRepos,
    ShowDetailsTab,
    ShowFilesTab,
    ShowChangesTab,
    RunCommand,
    OpenRemote,
    CopyTeammateSetup,
}

#[derive(Clone, Copy)]
pub struct CommandSpec {
    pub id: CommandId,
    pub label: &'static str,
    /// Mirrors the glyph shown for this action's real keystroke in
    /// `main.rs`'s `key_bindings!` table — kept as a separate literal
    /// rather than looked up from `REGISTERED_BINDINGS` by label text,
    /// since a string-matched lookup would be its own, subtler source of
    /// drift if a label ever changed on one side and not the other. Empty
    /// (`""`) for a command with no keyboard binding at all (e.g.
    /// `OpenRemote`) — `render_entry` skips the shortcut chip entirely in
    /// that case rather than showing an empty one.
    pub shortcut: &'static str,
    pub icon: &'static str,
}

/// Every command the palette offers, in the order shown for an empty
/// query. "Open in Terminal" has no dedicated icon in `assets.rs` — same
/// tradeoff `app.rs`'s title bar already makes for the detail-panel
/// toggle — so it reuses [`icons::OPEN_EXTERNAL`], the closest available
/// fit for "launches something outside the window."
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: CommandId::NewWorktree,
        label: "New Worktree",
        shortcut: "⌘N",
        icon: icons::PLUS,
    },
    CommandSpec {
        id: CommandId::RemoveWorktree,
        label: "Remove Worktree",
        shortcut: "⌘⌫",
        icon: icons::TRASH,
    },
    CommandSpec {
        id: CommandId::Prune,
        label: "Prune…",
        shortcut: "⌘⇧P",
        icon: icons::TRASH,
    },
    CommandSpec {
        id: CommandId::Reload,
        label: "Reload",
        shortcut: "⌘R",
        icon: icons::REFRESH,
    },
    CommandSpec {
        id: CommandId::OpenEditor,
        label: "Open in Editor",
        shortcut: "⏎",
        icon: icons::OPEN_EXTERNAL,
    },
    CommandSpec {
        id: CommandId::OpenTerminal,
        label: "Open in Terminal",
        shortcut: "⌘⇧T",
        icon: icons::OPEN_EXTERNAL,
    },
    CommandSpec {
        id: CommandId::RevealFinder,
        label: ui::REVEAL_LABEL,
        shortcut: "⌘⇧R",
        icon: icons::FOLDER,
    },
    CommandSpec {
        id: CommandId::CopyPath,
        label: "Copy Path",
        shortcut: "⌘C",
        icon: icons::COPY,
    },
    CommandSpec {
        id: CommandId::ToggleSidebar,
        label: "Toggle Sidebar",
        shortcut: "⌘B",
        icon: icons::PANEL_LEFT,
    },
    CommandSpec {
        id: CommandId::ToggleDetailPanel,
        label: "Toggle Detail Panel",
        shortcut: "⌘I",
        icon: icons::PANEL_LEFT,
    },
    CommandSpec {
        id: CommandId::Settings,
        label: "Settings",
        shortcut: "⌘,",
        icon: icons::SETTINGS,
    },
    CommandSpec {
        id: CommandId::FetchRemote,
        label: "Fetch",
        shortcut: "⌘⇧F",
        icon: icons::REFRESH,
    },
    CommandSpec {
        id: CommandId::AddRepository,
        label: "Add Repository…",
        shortcut: "⌘⇧O",
        icon: icons::PLUS,
    },
    CommandSpec {
        id: CommandId::AddHost,
        label: "Add Host…",
        shortcut: "",
        icon: icons::PLUS,
    },
    CommandSpec {
        id: CommandId::RemoveMissingRepos,
        label: "Remove Missing from Sidebar",
        shortcut: "",
        icon: icons::TRASH,
    },
    CommandSpec {
        id: CommandId::ShowDetailsTab,
        label: "Detail Panel: Details Tab",
        shortcut: "⌘1",
        icon: icons::PANEL_LEFT,
    },
    CommandSpec {
        id: CommandId::ShowFilesTab,
        label: "Detail Panel: Files Tab",
        shortcut: "⌘2",
        icon: icons::FOLDER,
    },
    CommandSpec {
        id: CommandId::ShowChangesTab,
        label: "Detail Panel: Changes Tab",
        shortcut: "⌘3",
        icon: icons::GIT_BRANCH,
    },
    CommandSpec {
        id: CommandId::RunCommand,
        label: "Run Command…",
        shortcut: "⌘E",
        icon: icons::CHECK,
    },
    CommandSpec {
        id: CommandId::OpenRemote,
        label: "Open on Remote…",
        // No keyboard binding — see `app::commands::open_remote_menu_item`'s
        // doc comment on why this action's availability depends on the
        // selected worktree's branch/remote and so isn't a good fit for a
        // fixed, always-on global shortcut.
        shortcut: "",
        icon: icons::OPEN_EXTERNAL,
    },
    CommandSpec {
        id: CommandId::CopyTeammateSetup,
        label: "Copy Setup for a Teammate",
        shortcut: "",
        icon: icons::COPY,
    },
];

// ---------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------

/// One ranked, ready-to-render result — either a worktree to jump to, or a
/// command to run.
pub enum PaletteEntry {
    Worktree {
        row_ix: usize,
        label: String,
        indices: Vec<usize>,
    },
    Command {
        spec: CommandSpec,
        indices: Vec<usize>,
    },
}

impl PaletteEntry {
    fn label(&self) -> &str {
        match self {
            Self::Worktree { label, .. } => label,
            Self::Command { spec, .. } => spec.label,
        }
    }
}

/// Rank `rows` and [`COMMANDS`] against `query`, worktrees first — "Empty
/// query shows worktrees first (most useful default), then commands" is
/// just this ordering falling out of the two sections being concatenated
/// in that order, both scored (and stably sorted, so ties keep `rows`'/
/// `COMMANDS`' own order) the same way.
pub fn compute_results(query: &str, rows: &[WorktreeInfo]) -> Vec<PaletteEntry> {
    let mut worktrees: Vec<(i64, PaletteEntry)> = rows
        .iter()
        .enumerate()
        .filter_map(|(row_ix, row)| {
            let label = row.display_name().to_string();
            let m = fuzzy_match(query, &label)?;
            Some((
                m.score,
                PaletteEntry::Worktree {
                    row_ix,
                    label,
                    indices: m.indices,
                },
            ))
        })
        .collect();
    worktrees.sort_by_key(|(score, _)| std::cmp::Reverse(*score));

    let mut commands: Vec<(i64, PaletteEntry)> = COMMANDS
        .iter()
        .filter_map(|spec| {
            let m = fuzzy_match(query, spec.label)?;
            Some((
                m.score,
                PaletteEntry::Command {
                    spec: *spec,
                    indices: m.indices,
                },
            ))
        })
        .collect();
    commands.sort_by_key(|(score, _)| std::cmp::Reverse(*score));

    worktrees
        .into_iter()
        .chain(commands)
        .map(|(_, e)| e)
        .collect()
}

/// Position of the flat result index `highlighted` (as `compute_results`
/// numbers it: worktrees then commands, see that function's own doc) within
/// the `results_list` div `render` actually paints. `render` opens each
/// group with no eyebrow label; the only extra DOM child is a single
/// `ui::divider` between the two groups, and only when both are non-empty.
/// So the DOM child index matches the flat result index exactly until
/// `highlighted` reaches the commands section, where it is offset by one
/// for that divider (but only if there were worktrees ahead of it to
/// divide from). Pure, and given plain counts rather than the
/// `PaletteEntry` list itself, so `palette_move_highlight` can call it
/// without `render`'s own borrow of `self.palette`. Returns `None` for an
/// out-of-range `highlighted` (an empty results list, or a stale highlight
/// left over from a shorter query).
fn results_scroll_child_index(
    worktree_count: usize,
    command_count: usize,
    highlighted: usize,
) -> Option<usize> {
    if highlighted >= worktree_count + command_count {
        return None;
    }
    if highlighted < worktree_count {
        Some(highlighted)
    } else {
        let divider_offset = if worktree_count > 0 { 1 } else { 0 };
        Some(worktree_count + divider_offset + (highlighted - worktree_count))
    }
}

// ---------------------------------------------------------------------
// State
// ---------------------------------------------------------------------

pub struct PaletteState {
    pub input: Entity<TextInput>,
    // Held only to keep the subscription alive — see `dialogs::CreateState`
    // for the same convention.
    _input_sub: Subscription,
    /// Index into the *flat* result list `compute_results` produces
    /// (worktrees then commands).
    pub highlighted: usize,
    /// The results column's own scroll position — `ui::scrollbar` needs a
    /// handle that survives across renders.
    scroll: ScrollHandle,
    /// Cached `compute_results` output so mouse hover, ↑/↓ navigation, and
    /// unrelated repaints never re-run fuzzy matching unless the query or
    /// `WtmApp::rows_version` actually changed.
    cached_rows_version: u64,
    cached_query: SharedString,
    cached_results: Vec<PaletteEntry>,
    cached_worktree_count: usize,
    cache_valid: bool,
}

impl PaletteState {
    pub fn new(window: &mut Window, cx: &mut Context<WtmApp>) -> Self {
        // `.borderless()`: the palette's search field sits inside the
        // `ui::popover` card's own well — a borderless inset well — rather
        // than drawing a second box of its own — see
        // `TextInput::borderless`'s doc.
        let input = cx.new(|cx| {
            TextInput::new(
                "Search worktrees and commands",
                "Search worktrees and commands…",
                window,
                cx,
            )
            .borderless()
        });
        let sub = cx.subscribe_in(&input, window, {
            // Only ever calls back through `WtmApp`'s own `pub(crate)`
            // methods, never reaches into its fields directly — the same
            // discipline `dialogs::CreateState::new`'s subscription
            // follows, which is what lets `WtmApp`'s fields (including
            // `palette` itself) stay private.
            move |app: &mut WtmApp, _input, event, window, cx| match event {
                InputEvent::Submit => {
                    // Plain Enter: select-and-close only, never open — see
                    // the module doc on why `on_palette_key_down` is the
                    // only path that can open (⌘+Enter), and `app.rs`'s
                    // `palette_activate` for the full reasoning.
                    app.palette_activate_highlighted(false, window, cx);
                }
                InputEvent::Cancel => app.close_palette(window, cx),
                InputEvent::Changed => {
                    // A new query invalidates whatever the old highlight
                    // pointed at (the result under it may not even exist
                    // anymore) — resetting to the top result matches every
                    // other fuzzy picker's behavior and needs no knowledge
                    // of the new result count to stay in bounds.
                    app.palette_reset_highlight(cx);
                }
            }
        });
        Self {
            input,
            _input_sub: sub,
            highlighted: 0,
            scroll: ScrollHandle::new(),
            cached_rows_version: 0,
            cached_query: SharedString::default(),
            cached_results: Vec::new(),
            cached_worktree_count: 0,
            cache_valid: false,
        }
    }

    /// Ensure the cached result list matches `(rows_version, current query)`.
    pub(crate) fn ensure_results(&mut self, rows_version: u64, rows: &[WorktreeInfo], cx: &App) {
        let query = self.input.read(cx).value();
        if self.cache_valid
            && self.cached_rows_version == rows_version
            && self.cached_query.as_ref() == query
        {
            return;
        }
        let results = compute_results(query, rows);
        let worktree_count = results
            .iter()
            .take_while(|e| matches!(e, PaletteEntry::Worktree { .. }))
            .count();
        self.cached_rows_version = rows_version;
        self.cached_query = SharedString::from(query.to_string());
        self.cached_results = results;
        self.cached_worktree_count = worktree_count;
        self.cache_valid = true;
    }

    pub(crate) fn cached_results(&self) -> &[PaletteEntry] {
        &self.cached_results
    }

    pub(crate) fn cached_worktree_count(&self) -> usize {
        self.cached_worktree_count
    }

    /// Scroll `self.scroll` so the currently highlighted result is inside
    /// the results column's viewport, the same "arrow keys scroll the
    /// selection into view" rule the worktree list applies to its own.
    /// `worktree_count`/`command_count` describe the *current* query's
    /// results (`palette_move_highlight` computed them a moment ago to
    /// clamp `highlighted` itself); `results_scroll_child_index` is the
    /// pure translation from flat result index to DOM child index.
    /// `ScrollHandle::scroll_to_item`'s default strategy (`FirstVisible`)
    /// already no-ops when the row is already on screen, so this is safe
    /// to call unconditionally.
    pub(crate) fn scroll_highlighted_into_view(&self, worktree_count: usize, command_count: usize) {
        if let Some(child_ix) =
            results_scroll_child_index(worktree_count, command_count, self.highlighted)
        {
            self.scroll.scroll_to_item(child_ix);
        }
    }
}

// ---------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------

/// Render the palette overlay. `rows` is `WtmApp::rows` (handed in rather
/// than read off an entity this module doesn't own) so the worktree
/// section always reflects whatever the list is currently showing,
/// including a background reload that lands while the palette is open.
pub fn render(
    state: &mut PaletteState,
    rows_version: u64,
    rows: &[WorktreeInfo],
    theme: &Theme,
    cx: &mut Context<WtmApp>,
) -> AnyElement {
    state.ensure_results(rows_version, rows, cx);
    let results = state.cached_results();
    let worktree_count = state.cached_worktree_count();
    let highlighted = state.highlighted.min(results.len().saturating_sub(1));

    let worktree_entries = &results[..worktree_count];
    let command_entries = &results[worktree_count..];

    let results_list =
        div()
            .id("palette-results")
            .role(Role::ListBox)
            .aria_label("Results")
            .flex()
            .flex_col()
            .gap(px(SPACE_2))
            .max_h(px(MAX_RESULTS_HEIGHT))
            .overflow_y_scroll()
            .track_scroll(&state.scroll)
            .px(px(SPACE_6))
            .py(px(SPACE_6))
            .when(!worktree_entries.is_empty(), |this| {
                this.children(worktree_entries.iter().enumerate().map(|(ix, e)| {
                    render_entry(ix, results.len(), e, ix == highlighted, theme, cx)
                }))
            })
            // No "Worktrees" / "Commands" eyebrow labels: a hairline divider
            // between the groups (only when both are present) carries the
            // grouping instead, alongside the per-row icon that already differs
            // (branch glyph vs. command glyph, see `render_entry`).
            .when(
                !worktree_entries.is_empty() && !command_entries.is_empty(),
                |this| {
                    this.child(
                        div()
                            .px(px(SPACE_6))
                            .py(px(SPACE_4))
                            .child(ui::divider(theme)),
                    )
                },
            )
            .when(!command_entries.is_empty(), |this| {
                this.children(command_entries.iter().enumerate().map(|(offset, e)| {
                    let ix = worktree_count + offset;
                    render_entry(ix, results.len(), e, ix == highlighted, theme, cx)
                }))
            })
            .when(results.is_empty(), |this| {
                // A one-line empty state, not the full icon+headline
                // `ui::empty_state` — that component is sized for a panel
                // filling its own space, which would dwarf a "no matches" hint
                // inside an already-open search overlay. Same primitives
                // (`ui::icon`, muted text), composed at a scale that fits here.
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(SPACE_6))
                        .px(px(SPACE_8))
                        .py(px(SPACE_8))
                        .text_size(px(ui::TEXT_SM))
                        .text_color(theme.text_muted)
                        .child(ui::icon(icons::SEARCH, 13.0, theme.text_faint))
                        .child("No matches"),
                )
            });

    // `.relative()` wrapper, sibling of `results_list` itself — same
    // reasoning as `app::chrome`'s scroll regions (`ui::scrollbar`'s own
    // doc): the overlay must never be a descendant of the div it scrolls
    // with, or it scrolls away with the very results it's annotating.
    let results_col = div()
        .relative()
        .child(results_list)
        .child(ui::scrollbar("palette-results-scrollbar", &state.scroll));

    // Search field: a borderless inset well with a leading search icon.
    // `TextInput` itself paints no background/border in `.borderless()`
    // mode (see `PaletteState::new`), so this wrapper is the well:
    // `surface_inset` at `RADIUS_CONTROL`, concentric with the card's own
    // `RADIUS_PANEL` (10) at `SPACE_4` (4) padding: `10 - 4 == 6 ==
    // RADIUS_CONTROL`.
    let search = div().p(px(SPACE_4)).child(
        div()
            .id("palette-search")
            .flex()
            .items_center()
            .gap(px(SPACE_8))
            .h(px(ui::ROW_HEIGHT))
            .px(px(SPACE_12))
            .rounded(px(RADIUS_CONTROL))
            .bg(theme.surface_inset)
            .child(ui::icon(icons::SEARCH, 14.0, theme.text_faint))
            .child(div().flex_1().min_w_0().child(state.input.clone())),
    );

    // `ui::popover`: `RADIUS_PANEL` + `shadow_popover`, the same overlay
    // surface the context menu uses — not `ui::modal_card`
    // (`RADIUS_DIALOG`/`shadow_dialog`), which is the dialog ladder's step,
    // not the popover ladder's.
    let announced = match results.get(highlighted) {
        Some(entry) => format!(
            "{}, {} of {}",
            entry.label(),
            highlighted + 1,
            results.len()
        ),
        None => "No matches".to_string(),
    };

    #[expect(clippy::disallowed_methods, reason = "not a control")]
    let card = ui::popover(theme)
        .id("palette-card")
        .role(Role::Dialog)
        .aria_label("Command Palette")
        .w(px(WIDTH))
        // A click on the card must not reach the backdrop, which closes it.
        .on_click(|_, _, cx| cx.stop_propagation())
        .on_key_down(cx.listener(WtmApp::on_palette_key_down))
        .child(search)
        .child(ui::divider(theme))
        .child(results_col)
        .child(ui::announcement("palette-highlighted", announced));

    // The results list beneath never animates (touched on every
    // keystroke); the palette itself is touched rarely and enters with
    // `MENU_IN` so the motion tells the eye where it came from.
    let card = motion::menu_in("palette-card-motion", card, cx);

    #[expect(clippy::disallowed_methods, reason = "not a control")]
    let backdrop = div()
        .id("palette-backdrop")
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .items_center()
        .bg(scrim(SCRIM_ALPHA_DARK))
        // Covers the whole window; without this a scroll wheel anywhere
        // over the backdrop (or over `card`, which itself occludes via
        // `ui::popover`) would fall through to the worktree list behind
        // it — see `ui::modal_backdrop`'s doc for the same reasoning.
        .occlude()
        .on_click(cx.listener(|this, _, window, cx| this.close_palette(window, cx)))
        .child(div().h(px(TOP_OFFSET)).flex_none())
        .child(card);
    backdrop.into_any_element()
}

fn render_entry(
    ix: usize,
    total: usize,
    entry: &PaletteEntry,
    highlighted: bool,
    theme: &Theme,
    cx: &mut Context<WtmApp>,
) -> AnyElement {
    let (icon_path, label, indices, shortcut) = match entry {
        PaletteEntry::Worktree { label, indices, .. } => {
            (icons::GIT_BRANCH, label.as_str(), indices.as_slice(), None)
        }
        PaletteEntry::Command { spec, indices } => (
            spec.icon,
            spec.label,
            indices.as_slice(),
            // Empty means "no keyboard binding" — see `CommandSpec::shortcut`'s
            // doc comment — so no chip is shown at all rather than an empty one.
            (!spec.shortcut.is_empty()).then(|| SharedString::from(spec.shortcut)),
        ),
    };

    ui::row(
        ("palette-entry", ix),
        entry.label().to_string(),
        highlighted,
        theme,
    )
    .aria_position_in_set(ix + 1)
    .aria_size_of_set(total)
    .when_some(shortcut.clone(), |this, keys| {
        this.aria_keyshortcuts(ui::key_label(&keys).into_owned())
    })
    .flex()
    .items_center()
    .gap(px(SPACE_8))
    .child(ui::icon(icon_path, 13.0, theme.text_faint))
    .child(
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .children(highlighted_spans(label, indices, theme)),
    )
    // A small "press Enter" hint on the highlighted row only — reuses
    // `icons::ENTER`, otherwise unused anywhere in the app (`assets.rs`
    // embeds it but nothing consumed it before this).
    .when(highlighted, |this| {
        this.child(ui::icon(icons::ENTER, 11.0, theme.text_ghost))
    })
    .when_some(shortcut, |this, hint| this.child(ui::kbd(&hint, theme)))
    .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
        if *hovered {
            this.palette_set_highlight(ix, cx);
        }
    }))
    .on_press(
        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
            // See the module doc / `palette_activate`: plain click behaves
            // like plain Enter (select-and-close only); holding ⌘ also
            // opens a worktree result in the editor. Ignored for command
            // results — `palette_activate` never reads it for those.
            this.palette_activate(ix, ui::primary_held(event.modifiers()), window, cx);
        }),
    )
    .into_any_element()
}

/// Split `label` into contiguous runs at the boundaries between matched
/// and unmatched characters, rendered as a row of differently-colored text
/// spans — matched runs in `theme.accent`, the rest in `theme.text`. Works
/// in `char` space throughout (matching `fuzzy_match`'s `indices`), which
/// sidesteps ever slicing a `String` at a non-UTF8-boundary byte offset.
fn highlighted_spans(label: &str, indices: &[usize], theme: &Theme) -> Vec<AnyElement> {
    if indices.is_empty() {
        return vec![span(label, false, theme)];
    }
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_matched = false;
    for (i, ch) in label.chars().enumerate() {
        // `indices` is already sorted (`FuzzyMatch`'s own doc), so a binary
        // search finds a match in O(log n) with no set to build.
        let is_matched = indices.binary_search(&i).is_ok();
        if !run.is_empty() && is_matched != run_matched {
            spans.push(span(&run, run_matched, theme));
            run.clear();
        }
        run.push(ch);
        run_matched = is_matched;
    }
    if !run.is_empty() {
        spans.push(span(&run, run_matched, theme));
    }
    spans
}

fn span(text: &str, matched: bool, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .text_size(px(ui::TEXT_BASE))
        .text_color(if matched { theme.accent } else { theme.text })
        .child(text.to_string())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indices_of(query: &str, candidate: &str) -> Vec<usize> {
        fuzzy_match(query, candidate)
            .unwrap_or_else(|| panic!("expected {query:?} to match {candidate:?}"))
            .indices
    }

    #[test]
    fn non_subsequence_does_not_match() {
        assert_eq!(fuzzy_match("xyz", "abcdef"), None);
    }

    #[test]
    fn query_longer_than_candidate_does_not_match() {
        assert_eq!(fuzzy_match("abcdef", "abc"), None);
    }

    #[test]
    fn matching_is_case_insensitive() {
        assert!(fuzzy_match("ABC", "abcdef").is_some());
        assert!(fuzzy_match("abc", "ABCDEF").is_some());
    }

    #[test]
    fn empty_query_matches_everything_with_no_highlights() {
        let m = fuzzy_match("", "anything").unwrap();
        assert_eq!(m.score, 0);
        assert!(m.indices.is_empty());

        let m = fuzzy_match("   ", "anything").unwrap();
        assert_eq!(m.score, 0);
    }

    #[test]
    fn matched_indices_are_strictly_increasing_and_in_bounds() {
        for (q, c) in [
            ("mwg", "t3code/migrate-wtm-to-gpui-app"),
            ("nw", "New Worktree"),
            ("ab", "aabb"),
        ] {
            let indices = indices_of(q, c);
            assert_eq!(indices.len(), q.chars().count());
            for w in indices.windows(2) {
                assert!(w[0] < w[1], "indices must strictly increase: {indices:?}");
            }
            assert!(*indices.last().unwrap() < c.chars().count());
        }
    }

    /// The flagship example from the task spec: `mwg` should land on the
    /// initials of the three word-boundary segments `migrate`, `wtm`, and
    /// `gpui`, not on some earlier, less meaningful triple of letters (the
    /// candidate also contains an early, non-boundary `m`... `g` pair
    /// inside "migrate" itself).
    #[test]
    fn subsequence_query_prefers_word_boundaries() {
        let candidate = "t3code/migrate-wtm-to-gpui-app";
        // m(igrate) w(tm) g(pui): indices of 'm', 'w', 'g' right after '/',
        // '-', '-' respectively.
        assert_eq!(indices_of("mwg", candidate), vec![7, 15, 22]);
    }

    #[test]
    fn word_initial_match_outranks_a_closer_mid_word_letter() {
        // "New Worktree": query "nw" could match n(ew)+w(ithin "New") or
        // n(ew)+W(orktree). The second is a word boundary and, despite
        // being farther from `n`, must win.
        assert_eq!(indices_of("nw", "New Worktree"), vec![0, 4]);
    }

    #[test]
    fn earlier_match_outranks_a_later_one_when_neither_is_a_boundary() {
        let early = fuzzy_match("a", "zzazzz").unwrap();
        let late = fuzzy_match("a", "zzzzza").unwrap();
        assert!(
            early.score > late.score,
            "an earlier non-boundary match should still outscore a later one"
        );
    }

    #[test]
    fn boundary_match_can_outrank_a_slightly_earlier_non_boundary_one() {
        let non_boundary = fuzzy_match("c", "acxxxxxx").unwrap(); // c at index 1
        let boundary = fuzzy_match("c", "ax-cxxxx").unwrap(); // c at index 3, right after '-'
        assert!(
            boundary.score > non_boundary.score,
            "a word-boundary match should be able to outrank an earlier, buried one"
        );
    }

    #[test]
    fn consecutive_run_outranks_the_same_letters_scattered() {
        let consecutive = fuzzy_match("ab", "ab--------").unwrap();
        let scattered = fuzzy_match("ab", "a--------b").unwrap();
        assert!(consecutive.score > scattered.score);
    }

    #[test]
    fn compute_results_orders_worktrees_before_commands_on_empty_query() {
        let rows = sample_rows();
        let results = compute_results("", &rows);
        let first_command = results
            .iter()
            .position(|e| matches!(e, PaletteEntry::Command { .. }));
        let last_worktree = results
            .iter()
            .rposition(|e| matches!(e, PaletteEntry::Worktree { .. }));
        assert_eq!(results.len(), rows.len() + COMMANDS.len());
        assert!(last_worktree.unwrap() < first_command.unwrap());
    }

    #[test]
    fn compute_results_filters_out_non_matching_worktrees() {
        let rows = sample_rows();
        let results = compute_results("alpha", &rows);
        let worktree_labels: Vec<&str> = results
            .iter()
            .filter_map(|e| match e {
                PaletteEntry::Worktree { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(worktree_labels, vec!["feature/alpha"]);
    }

    #[test]
    fn compute_results_can_match_commands_by_label() {
        let results = compute_results("prune", &[]);
        assert!(results.iter().any(
            |e| matches!(e, PaletteEntry::Command { spec, .. } if spec.id == CommandId::Prune)
        ));
    }

    fn sample_rows() -> Vec<WorktreeInfo> {
        vec![
            row("main", true),
            row("feature/alpha", false),
            row("feature/beta", false),
        ]
    }

    fn row(branch: &str, is_main: bool) -> WorktreeInfo {
        WorktreeInfo {
            name: branch.to_string(),
            path: std::path::PathBuf::from(format!("/tmp/{branch}")),
            branch: Some(branch.to_string()),
            head: None,
            is_main,
            is_missing: false,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status: None,
        }
    }

    // -------------------------------------------------------------
    // `results_scroll_child_index` — palette highlight scrolling
    // -------------------------------------------------------------

    #[test]
    fn results_scroll_child_index_matches_the_flat_index_within_worktrees() {
        // 2 worktrees, 1 command: DOM is [wt0, wt1, divider, cmd0].
        assert_eq!(results_scroll_child_index(2, 1, 0), Some(0));
        assert_eq!(results_scroll_child_index(2, 1, 1), Some(1));
    }

    #[test]
    fn results_scroll_child_index_skips_the_divider_for_a_command() {
        assert_eq!(results_scroll_child_index(2, 1, 2), Some(3));
    }

    #[test]
    fn results_scroll_child_index_has_no_divider_when_worktrees_is_empty() {
        // DOM is [cmd0, cmd1] — no worktrees section, so no divider either.
        assert_eq!(results_scroll_child_index(0, 2, 0), Some(0));
        assert_eq!(results_scroll_child_index(0, 2, 1), Some(1));
    }

    #[test]
    fn results_scroll_child_index_is_none_when_out_of_range() {
        assert_eq!(results_scroll_child_index(2, 1, 3), None);
        assert_eq!(results_scroll_child_index(0, 0, 0), None);
    }

    /// Reference 2D-Vec DP implementation (the original algorithm) used to
    /// verify exact scoring and index parity + measure the speedup of the
    /// zero-alloc pre-filter and flat 1D DP.
    fn reference_fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
        let query = query.trim();
        if query.is_empty() {
            return Some(FuzzyMatch {
                score: 0,
                indices: Vec::new(),
            });
        }
        let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        let c_lower: Vec<char> = candidate.chars().flat_map(char::to_lowercase).collect();
        let c_orig: Vec<char> = candidate.chars().collect();
        let qlen = q.len();
        let clen = c_lower.len();
        if qlen == 0 || qlen > clen {
            return None;
        }
        const NEG_INF: i64 = i64::MIN / 2;
        let mut dp: Vec<Vec<i64>> = vec![vec![NEG_INF; clen]; qlen];
        let mut back: Vec<Vec<usize>> = vec![vec![usize::MAX; clen]; qlen];
        for j in 0..clen {
            if c_lower[j] == q[0] {
                dp[0][j] = char_score(j, None, &c_orig);
            }
        }
        for i in 1..qlen {
            let mut running_best = NEG_INF;
            let mut running_best_k = usize::MAX;
            for j in 0..clen {
                if j > 0 && dp[i - 1][j - 1] > running_best {
                    running_best = dp[i - 1][j - 1];
                    running_best_k = j - 1;
                }
                if c_lower[j] != q[i] || running_best <= NEG_INF {
                    continue;
                }
                dp[i][j] = running_best + char_score(j, Some(running_best_k), &c_orig);
                back[i][j] = running_best_k;
            }
        }
        let (best_score, best_j) = (0..clen)
            .filter(|&j| dp[qlen - 1][j] > NEG_INF)
            .map(|j| (dp[qlen - 1][j], j))
            .max_by_key(|(score, _)| *score)?;
        let mut indices = vec![0usize; qlen];
        let mut j = best_j;
        for i in (0..qlen).rev() {
            indices[i] = j;
            if i > 0 {
                j = back[i][j];
            }
        }
        Some(FuzzyMatch {
            score: best_score,
            indices,
        })
    }

    #[test]
    fn case_expanding_unicode_never_panics_and_returns_valid_char_indices() {
        // 'İ' (U+0130) expands to two chars on `.to_lowercase()` ('i' + U+0307),
        // making `c_lower` longer than `candidate.chars()`.
        let candidate = "İstanbul";
        let char_count = candidate.chars().count();

        for query in ["İ", "İstanbul", "istanbul", "bul", "İb"] {
            let m = fuzzy_match(query, candidate)
                .unwrap_or_else(|| panic!("expected {query:?} to match {candidate:?}"));
            assert!(fuzzy_is_match(query, candidate));
            assert!(!m.indices.is_empty());
            for w in m.indices.windows(2) {
                assert!(
                    w[0] < w[1],
                    "indices must strictly increase: {:?}",
                    m.indices
                );
            }
            assert!(
                *m.indices.last().unwrap() < char_count,
                "index out of candidate char bounds for {query:?}: {:?}",
                m.indices
            );
        }
        assert_eq!(indices_of("İ", candidate), vec![0]);
        assert_eq!(indices_of("bul", candidate), vec![5, 6, 7]);
    }

    #[test]
    fn fuzzy_match_exact_parity_with_reference_dp() {
        let candidates = [
            "main",
            "t3code/migrate-wtm-to-gpui-app",
            "New Worktree",
            "aabb",
            "ab--------",
            "a--------b",
            "camelCaseIdentifier",
            "feature/auth-oauth2-refresh-token",
            "origin/release/2026.04-hotfix",
            "cafe\u{e9}-branch",
            "功能/日本語-branch",
            "zzazzz",
            "zzzzza",
            "",
        ];
        let queries = [
            "",
            "   ",
            "a",
            "ab",
            "mwg",
            "nw",
            "CCI",
            "auth2",
            "xyz",
            "rel26hf",
            "café",
            "日本語",
            "longquerylongerthancandidate",
        ];
        for query in queries {
            for candidate in candidates {
                let expected = reference_fuzzy_match(query, candidate);
                let actual = fuzzy_match(query, candidate);
                assert_eq!(
                    actual, expected,
                    "parity mismatch for query={query:?} candidate={candidate:?}"
                );
                assert_eq!(
                    fuzzy_is_match(query, candidate),
                    expected.is_some(),
                    "fuzzy_is_match mismatch for query={query:?} candidate={candidate:?}"
                );
            }
        }
    }

    #[test]
    fn fuzzy_match_benchmark_500_candidates_matches_and_speeds_up() {
        let candidates: Vec<String> = (0..500)
            .map(|i| match i % 5 {
                0 => format!("feature/team-{}/implement-service-worker-{i}", i % 17),
                1 => format!("bugfix/issue-{i}-fix-metal-shader-cache"),
                2 => format!("origin/release/v{}.{}-patch", i / 50, i % 50),
                3 => format!("chore/deps-update-gpui-crate-{i}"),
                _ => format!("t3code/migrate-wtm-to-gpui-app-{i}"),
            })
            .collect();
        let queries = ["mwg", "shader", "oauth-missing", "v3", "gpui-42"];

        // Verify exact parity across all 500 candidates * 5 queries.
        for &query in &queries {
            for c in &candidates {
                assert_eq!(fuzzy_match(query, c), reference_fuzzy_match(query, c));
            }
        }

        // Measure reference vs optimized over 50 iterations of 500 candidates * 5 queries.
        let rounds = 50;
        let t0 = std::time::Instant::now();
        let mut ref_hits = 0usize;
        for _ in 0..rounds {
            for &query in &queries {
                for c in &candidates {
                    if let Some(m) = reference_fuzzy_match(query, c) {
                        ref_hits += m.indices.len();
                    }
                }
            }
        }
        let ref_elapsed = t0.elapsed();

        let t1 = std::time::Instant::now();
        let mut opt_hits = 0usize;
        for _ in 0..rounds {
            for &query in &queries {
                for c in &candidates {
                    if let Some(m) = fuzzy_match(query, c) {
                        opt_hits += m.indices.len();
                    }
                }
            }
        }
        let opt_elapsed = t1.elapsed();

        assert_eq!(opt_hits, ref_hits);
        let speedup = ref_elapsed.as_secs_f64() / opt_elapsed.as_secs_f64().max(1e-9);
        eprintln!(
            "fuzzy_match 500x5 ({rounds} rounds): ref={ref_elapsed:?} opt={opt_elapsed:?} ({speedup:.1}x)"
        );
        assert!(
            opt_elapsed < ref_elapsed,
            "optimized fuzzy_match ({opt_elapsed:?}) should beat reference 2D-Vec DP ({ref_elapsed:?})"
        );
    }
}
