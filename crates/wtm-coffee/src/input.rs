//! Keys, clicks and actions.

use std::any::Any;
use std::path::PathBuf;
use std::rc::Rc;

use crate::geometry::{Bounds, Pixels, Point};
use crate::SharedString;

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

/// Something the user can ask for with a key, a menu item or a button.
pub trait Action: Any {
    fn boxed_clone(&self) -> Box<dyn Action>;
    fn partial_eq(&self, other: &dyn Action) -> bool;
    fn as_any(&self) -> &dyn Any;
}

/// Declares actions without data: `actions!(wtm, [Reload, Quit]);`.
#[macro_export]
macro_rules! actions {
    ($namespace:ident, [$($(#[$doc:meta])* $name:ident),* $(,)?]) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Debug, Default, PartialEq, Eq)]
            pub struct $name;

            impl $crate::Action for $name {
                fn boxed_clone(&self) -> Box<dyn $crate::Action> {
                    Box::new(self.clone())
                }
                fn partial_eq(&self, other: &dyn $crate::Action) -> bool {
                    other.as_any().is::<Self>()
                }
                fn as_any(&self) -> &dyn std::any::Any {
                    self
                }
            }
        )*
    };
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    /// ⌘.
    pub platform: bool,
}

impl Modifiers {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn modified(&self) -> bool {
        self.control || self.alt || self.shift || self.platform
    }
}

impl From<coffee::Mods> for Modifiers {
    fn from(mods: coffee::Mods) -> Self {
        Modifiers {
            control: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
            platform: mods.cmd,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keystroke {
    pub modifiers: Modifiers,
    /// The key's name without modifiers: `"o"`, `"enter"`.
    pub key: String,
    /// What the key types, if anything.
    pub key_char: Option<String>,
}

impl Keystroke {
    /// Read a key written as `cmd-shift-p`.
    pub fn parse(source: &str) -> Result<Self, String> {
        let mut stroke = Keystroke::default();
        let mut rest = source;
        while let Some((modifier, tail)) = rest.split_once('-') {
            match modifier {
                "cmd" => stroke.modifiers.platform = true,
                "shift" => stroke.modifiers.shift = true,
                "alt" => stroke.modifiers.alt = true,
                "ctrl" => stroke.modifiers.control = true,
                // The key is `-` itself.
                "" => break,
                _ => return Err(format!("{modifier:?} in {source:?} is no modifier")),
            }
            rest = tail;
        }
        if rest.is_empty() {
            return Err(format!("{source:?} names no key"));
        }
        stroke.key = rest.to_string();
        Ok(stroke)
    }

    /// The key as Coffee writes it, for menus and key handlers.
    pub(crate) fn chord(&self) -> String {
        let mut chord = String::new();
        for (held, name) in [
            (self.modifiers.control, "ctrl-"),
            (self.modifiers.alt, "alt-"),
            (self.modifiers.shift, "shift-"),
            (self.modifiers.platform, "cmd-"),
        ] {
            if held {
                chord.push_str(name);
            }
        }
        chord + &self.key
    }

    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    fn same_key(&self, other: &Keystroke) -> bool {
        self.modifiers == other.modifiers && self.key == other.key
    }
}

#[derive(Clone, Debug, Default)]
pub struct KeyDownEvent {
    pub keystroke: Keystroke,
    /// The key is held down and this press is the system's repeat.
    pub is_held: bool,
}

#[derive(Clone, Debug, Default)]
pub struct KeyUpEvent {
    pub keystroke: Keystroke,
}

/// A key that runs an action, everywhere or while `context` has the focus.
pub struct KeyBinding {
    keystroke: [Keystroke; 1],
    action: Box<dyn Action>,
    context: Option<SharedString>,
}

impl Clone for KeyBinding {
    fn clone(&self) -> Self {
        KeyBinding {
            keystroke: self.keystroke.clone(),
            action: self.action.boxed_clone(),
            context: self.context.clone(),
        }
    }
}

impl KeyBinding {
    pub fn new(keys: &str, action: impl Action, context: Option<&str>) -> Self {
        KeyBinding {
            keystroke: [Keystroke::parse(keys).unwrap_or_else(|e| panic!("key binding: {e}"))],
            action: Box::new(action),
            context: context.map(SharedString::from),
        }
    }

    pub fn keystrokes(&self) -> &[Keystroke] {
        &self.keystroke
    }

    pub fn action(&self) -> &dyn Action {
        self.action.as_ref()
    }
}

/// The names an element adds for key bindings to ask for.
#[derive(Clone, Debug, Default)]
pub struct KeyContext(Vec<SharedString>);

impl KeyContext {
    pub fn new_with_defaults(_os: OperatingSystem) -> Self {
        Self::default()
    }

    pub fn add(&mut self, name: impl Into<SharedString>) {
        self.0.push(name.into());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatingSystem {
    Mac,
}

#[derive(Default)]
pub struct Keymap(Vec<KeyBinding>);

impl Keymap {
    pub(crate) fn add(&mut self, bindings: impl IntoIterator<Item = KeyBinding>) {
        self.0.extend(bindings);
    }

    pub fn bindings_for_action<'a>(
        &'a self,
        action: &'a dyn Action,
    ) -> impl Iterator<Item = &'a KeyBinding> + 'a {
        self.0.iter().filter(|b| b.action.partial_eq(action))
    }

    /// The bindings for `input`, the one to try first in front. `contexts` go
    /// from the window to the focused element. A binding for a nearer context
    /// wins, then the one added last. The second value, for keys pressed one
    /// after the other, is always false: the app has no such bindings.
    pub fn bindings_for_input(
        &self,
        input: &[Keystroke],
        contexts: &[KeyContext],
    ) -> (Vec<KeyBinding>, bool) {
        let [stroke] = input else {
            return (Vec::new(), false);
        };
        let mut found: Vec<(usize, &KeyBinding)> = self
            .0
            .iter()
            .rev()
            .filter(|b| b.keystroke[0].same_key(stroke))
            .filter_map(|b| {
                let depth = match &b.context {
                    None => contexts.len(),
                    Some(name) => 1 + contexts.iter().rposition(|c| c.0.contains(name))?,
                };
                Some((depth, b))
            })
            .collect();
        found.sort_by_key(|(depth, _)| std::cmp::Reverse(*depth));
        (found.into_iter().map(|(_, b)| b.clone()).collect(), false)
    }
}

// ---------------------------------------------------------------------------
// Pointer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseButton {
    #[default]
    Left,
    Right,
}

#[derive(Clone, Debug, Default)]
pub struct MouseDownEvent {
    pub button: MouseButton,
    pub position: Point<Pixels>,
    pub modifiers: Modifiers,
    pub click_count: usize,
}

#[derive(Clone, Debug, Default)]
pub struct MouseUpEvent {
    pub button: MouseButton,
    pub position: Point<Pixels>,
    pub modifiers: Modifiers,
    pub click_count: usize,
}

#[derive(Clone, Debug, Default)]
pub struct MouseMoveEvent {
    pub position: Point<Pixels>,
    pub modifiers: Modifiers,
}

#[derive(Clone, Debug, Default)]
pub struct MouseClickEvent {
    pub down: MouseDownEvent,
    pub up: MouseUpEvent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboardButton {
    #[default]
    Enter,
    Space,
}

#[derive(Clone, Debug, Default)]
pub struct KeyboardClickEvent {
    pub button: KeyboardButton,
    pub bounds: Bounds<Pixels>,
}

/// A control was pressed, with the mouse or with the keyboard.
#[derive(Clone, Debug)]
pub enum ClickEvent {
    Mouse(MouseClickEvent),
    Keyboard(KeyboardClickEvent),
}

impl ClickEvent {
    pub fn modifiers(&self) -> Modifiers {
        match self {
            ClickEvent::Mouse(click) => click.up.modifiers,
            ClickEvent::Keyboard(_) => Modifiers::default(),
        }
    }

    pub fn click_count(&self) -> usize {
        match self {
            ClickEvent::Mouse(click) => click.up.click_count,
            ClickEvent::Keyboard(_) => 1,
        }
    }
}

/// Files and folders dragged in from another app.
#[derive(Clone, Debug, Default)]
pub struct ExternalPaths(pub(crate) Vec<PathBuf>);

impl ExternalPaths {
    pub fn paths(&self) -> &[PathBuf] {
        &self.0
    }
}

/// A drag that started in the window passed over an element that follows it.
pub struct DragMoveEvent<T> {
    pub event: MouseMoveEvent,
    /// Where the element that listens is.
    pub bounds: Bounds<Pixels>,
    pub(crate) payload: Rc<dyn Any>,
    pub(crate) marker: std::marker::PhantomData<T>,
}

impl<T: 'static> DragMoveEvent<T> {
    pub fn drag(&self, _cx: &crate::App) -> &T {
        self.payload
            .downcast_ref()
            .expect("only drags of this type are sent here")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    actions!(test, [InList, InField, AlsoInField]);

    #[test]
    fn keystrokes_round_trip_to_coffee_chords() {
        for (source, chord) in [
            ("cmd-shift-p", "shift-cmd-p"),
            ("shift-f10", "shift-f10"),
            ("enter", "enter"),
            ("cmd--", "cmd--"),
        ] {
            assert_eq!(Keystroke::parse(source).unwrap().chord(), chord);
        }
        assert!(Keystroke::parse("command-p").is_err());
        assert!(Keystroke::parse("cmd-").is_err());
    }

    #[test]
    fn the_nearest_context_wins_then_the_last_binding() {
        let mut keymap = Keymap::default();
        keymap.add([
            KeyBinding::new("cmd-c", InField, Some("Field")),
            KeyBinding::new("cmd-c", AlsoInField, Some("Field")),
            KeyBinding::new("cmd-c", InList, Some("List")),
        ]);
        let context = |name: &'static str| {
            let mut context = KeyContext::default();
            context.add(name);
            context
        };
        let keys = [Keystroke::parse("cmd-c").unwrap()];
        let (found, _) = keymap.bindings_for_input(&keys, &[context("List"), context("Field")]);
        let order: Vec<bool> = found
            .iter()
            .map(|b| b.action().partial_eq(&AlsoInField))
            .collect();
        assert_eq!(order, [true, false, false]);
        assert!(found[2].action().partial_eq(&InList));
        let (found, _) = keymap.bindings_for_input(&keys, &[context("List")]);
        assert_eq!(found.len(), 1, "no field, no field bindings");
    }
}
