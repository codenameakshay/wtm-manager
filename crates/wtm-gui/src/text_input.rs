//! A single-line text field.
//!
//! GPUI ships no editable text widget of its own, so this implements
//! [`EntityInputHandler`] directly — the interface every platform's IME,
//! dictation, and Unicode input palette route composed text through. The
//! implementation is adapted from gpui's own `examples/input.rs`
//! (Apache-2.0 licensed), trimmed to single line only: that is all a search
//! box, a rename field, or a new-worktree name ever needs, and dropping
//! wrapping keeps the layout math (and this file) small enough to read in
//! one sitting.
//!
//! Two things the original example did not need, added here: painting from
//! [`Theme::of`] instead of hard-coded colors, and an [`InputEvent`] stream
//! so a parent dialog can react to Enter/Escape without owning key dispatch
//! itself. One thing dropped: the character-palette action — this app has
//! no use for it, and every action left in `text_input` below binds a key a
//! dialog actually needs.
//!
//! # Paint
//!
//! The field is an inset well (`theme.surface_inset`); focus adds a
//! stronger edge (see [`TextInput::render`]'s use of
//! [`crate::ui::focus_ring`]), the placeholder reads at `text_faint`, and
//! the caret/selection band paint from `Theme`'s dedicated
//! `caret`/`selection` tokens (see their docs on `Theme` for why those
//! exist rather than a bare `theme.accent`). [`TextInput::borderless`] lets
//! an overlay that supplies its own containing well (the command palette's
//! search field, sitting inside `ui::popover`) opt out of this file's own
//! background/border so it doesn't nest a second box around the first.
//!
//! Cursor movement below steps by Unicode scalar value (`char`), not
//! extended grapheme cluster. The two only disagree inside a multi-codepoint
//! grapheme cluster (an emoji with a skin-tone modifier, a combining accent
//! typed as two codepoints); every string this app collects — worktree and
//! branch names — is plain ASCII/Latin in practice, so the simplification is
//! invisible in use.

use std::ops::Range;
use std::time::Duration;

use gpui::accesskit::{Node, TextPosition, TextSelection};
use gpui::prelude::*;
use gpui::{
    actions, div, fill, point, px, size, A11ySubtreeBuilder, App, Bounds, ClipboardItem, Context,
    CursorStyle, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, GlobalElementId, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, Role, ShapedLine, SharedString, Style, Subscription,
    Task, TextRun, UTF16Selection, UnderlineStyle, Window,
};

use crate::theme::{Theme, RADIUS_CONTROL, SPACE_6, SPACE_8};
use crate::ui;

/// How long the caret stays in each phase of its blink. Matches the ~530ms
/// most desktop text fields use — fast enough that the caret doesn't read
/// as "gone", slow enough not to flicker.
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
        Submit,
        Cancel,
    ]
);

/// What a parent needs to know about without owning key dispatch itself —
/// a dialog listens for `Submit`/`Cancel` instead of binding Enter/Escape
/// on top of whatever the field is already doing with them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// Enter was pressed.
    Submit,
    /// Escape was pressed.
    Cancel,
    /// The content changed: typing, IME composition, paste, cut, or an
    /// edit action (backspace/delete). `set_value` does not emit this — a
    /// programmatic reset is not something the user did.
    Changed,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    /// What a screen reader calls the field.
    name: SharedString,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    /// Flipped on an interval by `blink_task` while this field is focused in
    /// an active window. Only consulted while painting a focused field with no
    /// selection — with a selection there is no caret quad, blinking or
    /// otherwise.
    cursor_visible: bool,
    /// Active caret-blink loop; `None` whenever unfocused or the window is
    /// inactive so idle inputs do zero background wakeups and trigger zero
    /// repaints. Dropping the `Task` cancels the timer immediately.
    blink_task: Option<Task<()>>,
    _focus_sub: Subscription,
    _blur_sub: Subscription,
    _activation_sub: Subscription,
    /// When set, [`TextInput::render`] skips its own background/border
    /// entirely — see [`TextInput::borderless`]'s doc.
    borderless: bool,
    /// Whether this field is a real Tab stop (harden-pass finding: `.
    /// track_focus(&self.focus_handle)` alone never was one — see
    /// [`TextInput::render`]'s doc for the mechanism). Defaults to `true`;
    /// [`TextInput::set_tab_stop`] is the one guarded, change-detected way
    /// to flip it live, for the one field that must — see that method's
    /// doc.
    tab_stop: bool,
}

impl TextInput {
    pub fn new(
        name: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::ensure_keymap(cx);
        let focus_handle = cx.focus_handle();
        let focus_sub = cx.on_focus(&focus_handle, window, |this, window, cx| {
            if window.is_window_active() {
                this.start_blinking(cx);
            } else {
                this.stop_blinking(cx);
            }
        });
        let blur_sub = cx.on_blur(&focus_handle, window, |this, _window, cx| {
            this.stop_blinking(cx);
        });
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && this.focus_handle.is_focused(window) {
                this.start_blinking(cx);
            } else {
                this.stop_blinking(cx);
            }
        });

        Self {
            focus_handle,
            name: name.into(),
            content: "".into(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            cursor_visible: true,
            blink_task: None,
            _focus_sub: focus_sub,
            _blur_sub: blur_sub,
            _activation_sub: activation_sub,
            borderless: false,
            tab_stop: true,
        }
    }

    /// Live-toggle whether this field is reachable by Tab, without
    /// requiring the caller to know or care whether the value actually
    /// changed — a no-op (no `cx.notify()`) when `enabled` already matches,
    /// which is what makes it safe to call unconditionally from a `render`
    /// method that runs every frame.
    ///
    /// Every `TextInput` in this crate except one only ever exists while
    /// its own overlay (a dialog, the palette, the run-command sheet) is
    /// open, so it can stay a tab stop unconditionally — [`Self::new`]
    /// already defaults `tab_stop` to `true` and nothing needs to call
    /// this. The one exception is `WtmApp`'s worktree-list filter field: it
    /// stays mounted (and painted) behind an open dialog/palette/context
    /// menu, exactly like `ui.rs`'s row/button/icon_button components — the
    /// shell paints underneath overlays, it doesn't unmount, and
    /// [`crate::theme::Theme::tab_stops`]'s doc explains why gpui's own
    /// `tab_group()` can't keep Tab inside the overlay on its own. Those
    /// components get their per-frame `false` from
    /// `WtmApp::chrome_theme`'s `Theme` copy, threaded in as an explicit
    /// `&Theme` parameter; a `TextInput` is a separate `Entity` rendered by
    /// gpui on its own schedule with no such parameter to receive, so
    /// `app/chrome.rs::render_list` calls this instead, every render, with
    /// that same `chrome_theme(cx).tab_stops` value.
    pub fn set_tab_stop(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.tab_stop != enabled {
            self.tab_stop = enabled;
            cx.notify();
        }
    }

    /// Opt out of this field's own background/border/radius paint. Builder
    /// style so it chains straight onto [`TextInput::new`], before the
    /// value is wrapped in an `Entity` (e.g.
    /// `cx.new(|cx| TextInput::new(name, placeholder, window, cx).borderless())`).
    ///
    /// For every existing field (dialogs, the filter box, the run panel's
    /// command field) the default — a bordered inset well — is exactly
    /// right, so this is opt-in and changes nothing for them. It exists for
    /// the one caller that already supplies its own containing well: the
    /// command palette's search field sits inside `ui::popover` and wants
    /// to blend into it as a borderless inset well rather than draw a
    /// second, redundant box nested inside the first. Purely a
    /// paint switch — [`TextInput::render`] is the only reader of this
    /// field, and every IME/selection/keyboard path elsewhere in this file
    /// is unaffected either way.
    pub fn borderless(mut self) -> Self {
        self.borderless = true;
        self
    }

    pub fn set_placeholder(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.placeholder = text.into();
        cx.notify();
    }

    pub fn value(&self) -> &str {
        &self.content
    }

    /// Replace the content wholesale — for preloading a dialog field or
    /// clearing it after a submit. Does not emit [`InputEvent::Changed`];
    /// see that variant's doc comment for why.
    pub fn set_value(
        &mut self,
        text: impl Into<SharedString>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.content = text.into();
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        cx.notify();
    }

    /// Register this module's keymap once, no matter how many `TextInput`s
    /// exist — every field shares one static Backspace/Left/Right/… action
    /// set, so there is nothing per-instance to bind. Scoped to the
    /// `"TextInput"` key context so it only fires while a field is focused,
    /// leaving the app's own Enter/arrow bindings alone everywhere else.
    fn ensure_keymap(cx: &mut Context<Self>) {
        if cx.has_global::<KeymapRegistered>() {
            return;
        }
        cx.set_global(KeymapRegistered);
        cx.bind_keys([
            ui::key_binding("backspace", Backspace, Some("TextInput")),
            ui::key_binding("delete", Delete, Some("TextInput")),
            ui::key_binding("left", Left, Some("TextInput")),
            ui::key_binding("right", Right, Some("TextInput")),
            ui::key_binding("shift-left", SelectLeft, Some("TextInput")),
            ui::key_binding("shift-right", SelectRight, Some("TextInput")),
            ui::key_binding("cmd-a", SelectAll, Some("TextInput")),
            ui::key_binding("cmd-c", Copy, Some("TextInput")),
            ui::key_binding("cmd-v", Paste, Some("TextInput")),
            ui::key_binding("cmd-x", Cut, Some("TextInput")),
            ui::key_binding("home", Home, Some("TextInput")),
            ui::key_binding("end", End, Some("TextInput")),
            // The macOS convention for "line start/end" is cmd+left/right;
            // there is only one line here, so it is identical to Home/End.
            ui::key_binding("cmd-left", Home, Some("TextInput")),
            ui::key_binding("cmd-right", End, Some("TextInput")),
            ui::key_binding("enter", Submit, Some("TextInput")),
            ui::key_binding("escape", Cancel, Some("TextInput")),
        ]);
    }

    /// Start blinking the caret while this field has focus in an active
    /// window. A no-op if a blink task is already running.
    fn start_blinking(&mut self, cx: &mut Context<Self>) {
        if self.blink_task.is_some() {
            return;
        }
        self.cursor_visible = true;
        self.blink_task = Some(Self::spawn_blink_task(cx));
    }

    /// Stop blinking immediately by dropping the timer `Task` (which cancels
    /// it in gpui) and restore `cursor_visible = true` so refocusing never
    /// starts on the invisible half of a blink cycle.
    fn stop_blinking(&mut self, cx: &mut Context<Self>) {
        if self.blink_task.take().is_some() {
            self.cursor_visible = true;
            cx.notify();
        }
    }

    /// Keep the caret solid for a full blink interval after an edit or cursor
    /// move when blinking is active.
    fn reset_blink_timer(&mut self, cx: &mut Context<Self>) {
        self.cursor_visible = true;
        if self.blink_task.is_some() {
            self.blink_task = Some(Self::spawn_blink_task(cx));
        }
    }

    /// Flip `cursor_visible` on [`CURSOR_BLINK_INTERVAL`] until the returned
    /// `Task` is dropped (on blur, window deactivation, or entity drop).
    fn spawn_blink_task(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| loop {
            // `cx.background_executor().timer(..)`, not `gpui::Timer`/
            // `smol::Timer::after`: the latter is a raw wall-clock timer
            // that bypasses gpui's platform dispatcher, so nothing in a
            // `#[gpui::test]`'s `TestDispatcher` — including
            // `cx.executor().advance_clock(..)` — can see or control it.
            // See `crate::app::dialog_actions::submit_create_dialog`'s
            // matching fix for the full explanation (found via a real,
            // reproducible test failure caused by this exact pattern).
            cx.background_executor().timer(CURSOR_BLINK_INTERVAL).await;
            let alive = this
                .update(cx, |this, cx| {
                    this.cursor_visible = !this.cursor_visible;
                    cx.notify();
                })
                .is_ok();
            if !alive {
                break;
            }
        })
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx)
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn submit(&mut self, _: &Submit, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Submit);
    }

    fn cancel(&mut self, _: &Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Cancel);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;

        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            // Single line only: a pasted newline would otherwise split the
            // field's content across a line break it can never render.
            self.replace_text_in_range(None, &text.replace('\n', " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        // A movement always shows the caret immediately, rather than
        // risking the keystroke landing during the blink's invisible half.
        self.reset_blink_timer(cx);
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }

        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left())
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.reset_blink_timer(cx);
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        utf8_offset_from_utf16(&self.content, offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        utf16_offset_from_utf8(&self.content, offset)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        previous_char_boundary(&self.content, offset)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        next_char_boundary(&self.content, offset)
    }
}

/// Byte offset of the character boundary just before `offset`, or `0` if
/// `offset` is already at (or before) the start.
fn previous_char_boundary(content: &str, offset: usize) -> usize {
    content
        .char_indices()
        .rev()
        .find_map(|(idx, _)| (idx < offset).then_some(idx))
        .unwrap_or(0)
}

/// Byte offset of the character boundary just after `offset`, or the
/// content's length if `offset` is already at (or past) the end.
fn next_char_boundary(content: &str, offset: usize) -> usize {
    content
        .char_indices()
        .find_map(|(idx, _)| (idx > offset).then_some(idx))
        .unwrap_or(content.len())
}

/// Convert a UTF-16 code-unit offset (what the system input APIs speak) to
/// a UTF-8 byte offset (what `content` is indexed by).
fn utf8_offset_from_utf16(content: &str, utf16_offset: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;

    for ch in content.chars() {
        if utf16_count >= utf16_offset {
            break;
        }
        utf16_count += ch.len_utf16();
        utf8_offset += ch.len_utf8();
    }

    utf8_offset
}

/// Convert a UTF-8 byte offset to a UTF-16 code-unit offset.
fn utf16_offset_from_utf8(content: &str, utf8_offset: usize) -> usize {
    let mut utf16_offset = 0;
    let mut utf8_count = 0;

    for ch in content.chars() {
        if utf8_count >= utf8_offset {
            break;
        }
        utf8_count += ch.len_utf8();
        utf16_offset += ch.len_utf16();
    }

    utf16_offset
}

/// Marker global so [`TextInput::ensure_keymap`] binds its keys exactly
/// once per process.
struct KeymapRegistered;

impl gpui::Global for KeymapRegistered {}

impl EventEmitter<InputEvent> for TextInput {}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.marked_range.take();
        self.reset_blink_timer(cx);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .map(|new_range| new_range.start + range.start..new_range.end + range.end)
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());

        self.reset_blink_timer(cx);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start),
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;

        // An IME/accessibility query can arrive between an edit and the
        // next paint, when the cached layout's text is already stale.
        if last_layout.text != self.content {
            return None;
        }
        let utf8_index = last_layout.index_for_x(point.x - line_point.x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

/// The element that actually shapes and paints the field's text, caret, and
/// selection highlight. Everything in `TextInput` above only manages state
/// and dispatches actions — painting needs the lower-level `Element` trait
/// because a caret and a selection band are geometry gpui's text layout
/// alone can't produce.
struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let theme = Theme::of(cx);
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let cursor_visible = input.cursor_visible;
        let style = window.text_style();

        // Placeholder is text_faint.
        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), theme.text_faint)
        } else {
            (content, theme.text)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref() {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        // `theme.caret`/`theme.selection`: dedicated tokens for exactly
        // this — see their docs on `Theme` for why they exist (tuned per
        // appearance so `theme.text` painted on top stays readable, rather
        // than a bare `theme.accent` reused as-is).
        let cursor_pos = line.x_for_index(cursor);
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                cursor_visible.then(|| {
                    fill(
                        Bounds::new(
                            point(bounds.left() + cursor_pos, bounds.top()),
                            size(px(2.), bounds.bottom() - bounds.top()),
                        ),
                        theme.caret,
                    )
                }),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(
                            bounds.left() + line.x_for_index(selected_range.start),
                            bounds.top(),
                        ),
                        point(
                            bounds.left() + line.x_for_index(selected_range.end),
                            bounds.bottom(),
                        ),
                    ),
                    theme.selection,
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection)
        }
        let line = prepaint.line.take().unwrap();
        line.paint(
            bounds.origin,
            window.line_height(),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        )
        .unwrap();

        // Not a let-chain: this crate targets edition 2021, where those are
        // unstable.
        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

/// Gives screen readers the text and the caret, so they can read what is typed
/// and what the caret moves over. `selection` is its (anchor, caret) in bytes.
fn describe_text(tree: &mut A11ySubtreeBuilder, content: &str, selection: (usize, usize)) {
    let id = tree.synthetic_node_id("text");
    let mut run = Node::new(Role::TextRun);
    run.set_value(content);
    run.set_character_lengths(
        content
            .chars()
            .map(|c| c.len_utf8() as u8)
            .collect::<Vec<_>>(),
    );
    run.set_word_starts(word_starts(content));
    tree.push_child(id, run);

    let position = |byte: usize| TextPosition {
        node: id,
        character_index: content[..byte].chars().count(),
    };
    let (anchor, focus) = (position(selection.0), position(selection.1));
    tree.parent_node()
        .set_text_selection(TextSelection { anchor, focus });
}

/// Character indices where a word starts, as far as AccessKit's `u8` reaches.
fn word_starts(content: &str) -> Vec<u8> {
    let mut starts = Vec::new();
    let mut after_space = true;
    for (ix, c) in content.chars().enumerate().take(usize::from(u8::MAX) + 1) {
        if after_space && !c.is_whitespace() {
            starts.push(ix as u8);
        }
        after_space = c.is_whitespace();
    }
    starts
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        let focused = self.focus_handle.is_focused(window);
        // Keep the blink timer reconciled with focus + window-active state
        // even if focus was set before the first paint.
        if focused && window.is_window_active() {
            self.start_blinking(cx);
        } else if self.blink_task.take().is_some() {
            self.cursor_visible = true;
        }

        // `.track_focus(&self.focus_handle)` below hands gpui an
        // *already-built* `FocusHandle`, which bypasses the auto-create-and-
        // apply-tab_index path `InteractiveElement::tab_index`/`tab_stop`
        // normally goes through (verified against gpui-0.2.2's
        // `elements/div.rs`: that path only runs when `tracked_focus_handle`
        // is still `None`, and `track_focus` sets it unconditionally) — so
        // chaining `.tab_index(..)` on `field` below would silently do
        // nothing. `FocusHandle::tab_stop`/`tab_index` (gpui-0.2.2's
        // `window.rs`) are the ones that actually take effect here: both
        // write straight through to the shared focus map keyed by this
        // handle's id, so re-deriving `self.focus_handle` from itself on
        // every render (rather than only at construction) is what lets
        // [`Self::set_tab_stop`] change live behavior an already-existing
        // handle, not just a fresh one.
        self.focus_handle = self
            .focus_handle
            .clone()
            .tab_stop(self.tab_stop)
            .tab_index(0);

        let content = self.content.clone();
        let selection = if self.selection_reversed {
            (self.selected_range.end, self.selected_range.start)
        } else {
            (self.selected_range.start, self.selected_range.end)
        };
        let field = div()
            .id(("text-input", cx.entity_id()))
            .role(Role::TextInput)
            .aria_label(self.name.clone())
            .aria_value(content.clone())
            .aria_placeholder(self.placeholder.clone())
            .a11y_synthetic_children(move |tree| describe_text(tree, &content, selection))
            .key_context("TextInput")
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::cancel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .w_full()
            .text_size(px(ui::TEXT_BASE))
            .line_height(px(18.0));

        // The field itself is an inset well; `ui::focus_ring` (a real
        // border, since gpui has no inset box-shadow) already paints a 2px
        // accent edge on focus, which reads strictly stronger than the
        // resting 1px `border` hairline, so a separate `border_strong`
        // layer underneath it would never be visible — this applies the
        // ring directly rather than painting a border nothing would show.
        // Skipped in `borderless` mode — see [`TextInput::borderless`]'s
        // doc.
        let field = if self.borderless {
            field
        } else {
            field
                .px(px(SPACE_8))
                .py(px(SPACE_6))
                .rounded(px(RADIUS_CONTROL))
                .bg(theme.surface_inset)
                .border_1()
                .border_color(theme.border)
                .when(focused, ui::focus_ring(&theme))
        };

        field.child(TextElement { input: cx.entity() })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_boundaries_step_over_ascii() {
        assert_eq!(previous_char_boundary("abc", 3), 2);
        assert_eq!(previous_char_boundary("abc", 1), 0);
        assert_eq!(previous_char_boundary("abc", 0), 0);
        assert_eq!(next_char_boundary("abc", 0), 1);
        assert_eq!(next_char_boundary("abc", 2), 3);
        assert_eq!(next_char_boundary("abc", 3), 3);
    }

    #[test]
    fn char_boundaries_step_over_multibyte_scalars() {
        // 'é' (U+00E9) is 2 bytes in UTF-8; boundaries must land on either
        // side of it, never inside.
        let s = "a\u{e9}bc";
        assert_eq!(next_char_boundary(s, 1), 3);
        assert_eq!(previous_char_boundary(s, 3), 1);
    }

    #[test]
    fn utf16_roundtrip_for_ascii() {
        let s = "hello";
        for i in 0..=s.len() {
            let utf16 = utf16_offset_from_utf8(s, i);
            assert_eq!(utf8_offset_from_utf16(s, utf16), i);
        }
    }

    #[test]
    fn utf16_offset_accounts_for_surrogate_pairs() {
        // U+1F600 is 4 bytes in UTF-8 but a surrogate pair (2 code units)
        // in UTF-16 — the two encodings disagree about "one character in",
        // which is exactly what these conversions exist to reconcile.
        let s = "a\u{1F600}b";
        assert_eq!(utf16_offset_from_utf8(s, 0), 0);
        assert_eq!(utf16_offset_from_utf8(s, 1), 1);
        assert_eq!(utf16_offset_from_utf8(s, 5), 3);
        assert_eq!(utf8_offset_from_utf16(s, 3), 5);
        assert_eq!(utf8_offset_from_utf16(s, 1), 1);
    }

    #[test]
    fn word_starts_count_characters_not_bytes() {
        assert_eq!(word_starts("fix the \u{e9}cran"), vec![0, 4, 8]);
        assert_eq!(word_starts(" a"), vec![1]);
        assert!(word_starts("").is_empty());
        assert_eq!(word_starts(&"a ".repeat(300)).len(), 128);
    }

    #[gpui::test]
    fn blink_timer_only_runs_while_focused_and_window_active(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let (input, cx) =
            cx.add_window_view(|window, cx| TextInput::new("Filter", "Filter", window, cx));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();

        // 1. Active window, unfocused input: zero blink timer spawned, advancing
        // the clock must never flip `cursor_visible`.
        input.read_with(cx, |ti, _| {
            assert!(
                ti.blink_task.is_none(),
                "unfocused TextInput must not run a blink timer"
            );
            assert!(ti.cursor_visible);
        });
        cx.executor().advance_clock(CURSOR_BLINK_INTERVAL * 3);
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(ti.blink_task.is_none());
            assert!(
                ti.cursor_visible,
                "unfocused TextInput must not tick cursor_visible"
            );
        });

        // 2. Focusing in an active window starts the blink timer and flips
        // `cursor_visible` on interval.
        input.update_in(cx, |ti, window, cx| {
            window.focus(&ti.focus_handle, cx);
        });
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(
                ti.blink_task.is_some(),
                "focused TextInput in active window must start blink timer"
            );
            assert!(ti.cursor_visible);
        });

        cx.executor().advance_clock(CURSOR_BLINK_INTERVAL);
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(!ti.cursor_visible, "caret must blink off after interval");
        });

        // 3. Deactivating the window stops blinking even while the input holds
        // focus, so background windows stay at 0 Hz.
        cx.deactivate_window();
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(
                ti.blink_task.is_none(),
                "focused TextInput in inactive window must drop its blink timer"
            );
            assert!(ti.cursor_visible);
        });
        cx.executor().advance_clock(CURSOR_BLINK_INTERVAL * 3);
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(ti.blink_task.is_none());
            assert!(ti.cursor_visible);
        });

        // 4. Reactivating the window resumes blinking for the focused input.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(
                ti.blink_task.is_some(),
                "reactivating window must resume blinking for focused TextInput"
            );
        });

        // 5. Blurring cancels the timer immediately and restores visible caret.
        let other_focus = cx.update(|_window, cx| cx.focus_handle());
        cx.update(|window, cx| {
            window.focus(&other_focus, cx);
        });
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(
                ti.blink_task.is_none(),
                "blurred TextInput must drop its blink timer"
            );
            assert!(ti.cursor_visible);
        });

        cx.executor().advance_clock(CURSOR_BLINK_INTERVAL * 3);
        cx.run_until_parked();
        input.read_with(cx, |ti, _| {
            assert!(ti.blink_task.is_none());
            assert!(
                ti.cursor_visible,
                "blurred TextInput must stay idle after advancing clock"
            );
        });
    }
}
