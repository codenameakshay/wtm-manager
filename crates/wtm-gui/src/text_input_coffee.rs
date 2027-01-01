//! A single-line text field, where Coffee draws the app.
//!
//! The same field as `text_input.rs`, which has to build editing from scratch
//! because GPUI has no text widget. Coffee has one, with the system's editing
//! keys, input methods, undo and caret, so this only keeps the text, its look,
//! and the [`InputEvent`]s a dialog listens for.

use gpui::prelude::*;
use gpui::{
    actions, div, px, text_field, App, Context, EventEmitter, FocusHandle, Focusable, Role,
    SharedString, Window,
};

use crate::theme::{Theme, RADIUS_CONTROL, SPACE_6, SPACE_8};
use crate::ui;

actions!(
    text_input,
    [
        // Editing keys belong to the field itself. These four name its entries
        // in the Edit menu, which macOS sends to the field.
        SelectAll, Paste, Cut, Copy, Submit, Cancel,
    ]
);

/// What a parent needs to know about without owning key dispatch itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// Enter was pressed.
    Submit,
    /// Escape was pressed.
    Cancel,
    /// The user changed the text. `set_value` does not emit this.
    Changed,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    /// What a screen reader calls the field.
    name: SharedString,
    content: SharedString,
    placeholder: SharedString,
    /// Draw no box: something around the field already does.
    borderless: bool,
}

impl TextInput {
    pub fn new(
        name: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::ensure_keymap(cx);
        Self {
            focus_handle: cx.focus_handle().tab_stop(true),
            name: name.into(),
            content: "".into(),
            placeholder: placeholder.into(),
            borderless: false,
        }
    }

    /// Whether Tab reaches the field. Off for one that a dialog covers.
    pub fn set_tab_stop(&mut self, enabled: bool, _cx: &mut Context<Self>) {
        self.focus_handle = self.focus_handle.clone().tab_stop(enabled);
    }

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

    /// Replace the text, without an [`InputEvent::Changed`].
    pub fn set_value(
        &mut self,
        text: impl Into<SharedString>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.content = text.into();
        cx.notify();
    }

    /// Bind Enter and Escape once for all fields.
    fn ensure_keymap(cx: &mut Context<Self>) {
        if cx.has_global::<KeymapRegistered>() {
            return;
        }
        cx.set_global(KeymapRegistered);
        cx.bind_keys([
            ui::key_binding("enter", Submit, Some("TextInput")),
            ui::key_binding("escape", Cancel, Some("TextInput")),
        ]);
    }

    fn submit(&mut self, _: &Submit, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Submit);
    }

    fn cancel(&mut self, _: &Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Cancel);
    }

    fn edited(&mut self, text: &str, _window: &mut Window, cx: &mut Context<Self>) {
        self.content = text.to_string().into();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }
}

struct KeymapRegistered;

impl gpui::Global for KeymapRegistered {}

impl EventEmitter<InputEvent> for TextInput {}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        let focused = self.focus_handle.is_focused(window);
        let field = div()
            .id(("text-input", cx.entity_id()))
            .role(Role::TextInput)
            .aria_label(self.name.clone())
            .aria_value(self.content.clone())
            .aria_placeholder(self.placeholder.clone())
            .key_context("TextInput")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::cancel))
            .w_full()
            .text_size(px(ui::TEXT_BASE))
            .line_height(px(18.0))
            .text_color(theme.text);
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
        field.child(
            text_field(
                &self.focus_handle,
                self.content.clone(),
                cx.listener(Self::edited),
            )
            .placeholder(self.placeholder.clone(), theme.text_faint)
            .caret(theme.caret, theme.selection),
        )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
