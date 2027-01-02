//! A window: what it shows, which element has the keyboard, and where keys go.

use std::any::Any;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::Arc;

use crate::app::{App, AppContext, Context, Entity, Listeners, Released};
use crate::backend::Op;
use crate::element::{Builder, Frame};
use crate::executor::{oneshot, Receiver};
use crate::geometry::{point, px, size, Bounds, Pixels, Point, Size};
#[cfg(any(test, feature = "test-support"))]
use crate::input::Keystroke;
use crate::input::{
    Action, ClickEvent, KeyContext, KeyDownEvent, KeyUpEvent, KeyboardButton, KeyboardClickEvent,
};
use crate::{AnyView, Render, SharedString};

// ---------------------------------------------------------------------------
// Focus
// ---------------------------------------------------------------------------

pub type FocusId = u64;

struct FocusSettings {
    id: FocusId,
    tab_index: AtomicIsize,
    tab_stop: AtomicBool,
}

/// An element's claim to the keyboard.
#[derive(Clone)]
pub struct FocusHandle(Arc<FocusSettings>);

impl PartialEq for FocusHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl std::fmt::Debug for FocusHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FocusHandle({})", self.id())
    }
}

impl FocusHandle {
    pub(crate) fn new(id: FocusId) -> Self {
        FocusHandle(Arc::new(FocusSettings {
            id,
            tab_index: AtomicIsize::new(0),
            tab_stop: AtomicBool::new(false),
        }))
    }

    pub(crate) fn id(&self) -> FocusId {
        self.0.id
    }

    /// Where Tab finds it among the others: lower first, then as drawn.
    pub fn tab_index(self, index: isize) -> Self {
        self.0.tab_index.store(index, Relaxed);
        self
    }

    /// Whether Tab stops at it.
    pub fn tab_stop(self, stop: bool) -> Self {
        self.0.tab_stop.store(stop, Relaxed);
        self
    }

    pub(crate) fn is_tab_stop(&self) -> bool {
        self.0.tab_stop.load(Relaxed)
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        window.focus.as_ref() == Some(self)
    }

    /// Whether it or an element inside it has the keyboard.
    pub fn contains_focused(&self, window: &Window, _cx: &App) -> bool {
        window
            .frame
            .focus_path(window.focus_id())
            .contains(&self.id())
    }

    /// Whether an element on screen has it.
    pub fn is_rendered(&self, window: &Window) -> bool {
        window.frame.focus_node(self.id()).is_some()
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(self, cx);
    }
}

pub trait Focusable: 'static {
    fn focus_handle(&self, cx: &App) -> FocusHandle;
}

impl<V: Focusable> Focusable for Entity<V> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }
}

/// The keyboard moved from one element to another.
pub(crate) struct FocusChange {
    pub before: Option<FocusId>,
    pub after: Option<FocusId>,
}

// ---------------------------------------------------------------------------
// Options and handles
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WindowBounds {
    Windowed(Bounds<Pixels>),
}

impl WindowBounds {
    pub fn get_bounds(&self) -> Bounds<Pixels> {
        let WindowBounds::Windowed(bounds) = self;
        *bounds
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowBackgroundAppearance {
    #[default]
    Opaque,
    Transparent,
    /// See what is behind the window, blurred.
    Blurred,
}

#[derive(Clone, Debug, Default)]
pub struct TitlebarOptions {
    pub title: Option<SharedString>,
    pub appears_transparent: bool,
    pub traffic_light_position: Option<Point<Pixels>>,
}

#[derive(Clone, Debug, Default)]
pub struct WindowOptions {
    pub window_bounds: Option<WindowBounds>,
    pub titlebar: Option<TitlebarOptions>,
    pub window_background: WindowBackgroundAppearance,
    pub window_min_size: Option<Size<Pixels>>,
    pub app_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnyWindowHandle {
    pub(crate) id: u64,
}

pub struct WindowHandle<V> {
    pub(crate) id: u64,
    marker: PhantomData<fn() -> V>,
}

impl<V> Clone for WindowHandle<V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> Copy for WindowHandle<V> {}

impl AnyWindowHandle {
    /// This window as one whose root is a `V`. The app has one kind of window,
    /// so this does not check.
    pub fn downcast<V: 'static>(&self) -> Option<WindowHandle<V>> {
        Some(WindowHandle::new(self.id))
    }

    pub fn update<R>(
        &self,
        cx: &mut impl AppContext,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R, Released> {
        cx.update_app(|cx| {
            cx.update_window(self.id, |window, cx| {
                let root = window.root.clone()?;
                Some(f(root, window, cx))
            })
        })
        .flatten()
        .ok_or(Released)
    }
}

impl<V> WindowHandle<V> {
    pub(crate) fn new(id: u64) -> Self {
        WindowHandle {
            id,
            marker: PhantomData,
        }
    }
}

impl<V> From<WindowHandle<V>> for AnyWindowHandle {
    fn from(window: WindowHandle<V>) -> Self {
        AnyWindowHandle { id: window.id }
    }
}

impl<V: Render> WindowHandle<V> {
    pub fn read_with<R>(
        &self,
        cx: &impl AppContext,
        f: impl FnOnce(&V, &App) -> R,
    ) -> Result<R, Released> {
        cx.read_app(|cx| {
            let window = cx.windows.get(&self.id)?.as_ref()?;
            Some(f(window.root_entity::<V>()?.read(cx), cx))
        })
        .ok_or(Released)
    }

    pub fn root(&self, cx: &mut impl AppContext) -> Result<Entity<V>, Released> {
        cx.update_app(|cx| cx.update_window(self.id, |window, _| window.root_entity()))
            .flatten()
            .ok_or(Released)
    }

    pub fn update<R>(
        &self,
        cx: &mut impl AppContext,
        f: impl FnOnce(&mut V, &mut Window, &mut Context<V>) -> R,
    ) -> Result<R, Released> {
        cx.update_app(|cx| {
            cx.update_window(self.id, |window, cx| {
                let root = window.root_entity::<V>()?;
                Some(root.update(cx, |view, cx| f(view, window, cx)))
            })
        })
        .flatten()
        .ok_or(Released)
    }
}

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

/// Who draws the window's frame. macOS does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decorations {
    Server,
    Client { tiling: Tiling },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tiling {
    pub top: bool,
    pub left: bool,
    pub right: bool,
    pub bottom: bool,
}

impl Tiling {
    pub fn is_tiled(&self) -> bool {
        self.top || self.left || self.right || self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeEdge {
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    TopLeft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptLevel {
    Info,
}

type WindowListener = dyn Fn(&mut Window, &mut App);
type FocusListener = dyn Fn(&FocusChange, &mut Window, &mut App);
type ShouldClose = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

pub struct Window {
    pub(crate) id: u64,
    pub(crate) root: Option<AnyView>,
    pub(crate) frame: Frame,
    dirty: bool,
    pub(crate) removed: bool,
    /// What to ask of the real window once this callback ends.
    pub(crate) ops: Vec<Op>,
    pub(crate) viewport: Size<Pixels>,
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) appearance: crate::WindowAppearance,
    /// Counts frames, to tell a new one from one already on screen.
    pub(crate) frames: u64,
    active: bool,
    /// Whether the window was active when it was last drawn.
    drawn_active: bool,
    focus: Option<FocusHandle>,
    /// Counts focus moves, so a key let go after one clicks nothing.
    focus_moves: u64,
    /// Enter or Space is down since this focus move.
    pending_click: Option<u64>,
    /// The last thing the user did here was press a key.
    pub(crate) last_input_was_key: bool,
    /// A press already gave its element the keyboard.
    pub(crate) press_focused: bool,
    /// An interactive child already took this press.
    pub(crate) press_claimed: bool,
    /// What elements keep between frames, by their id.
    pub(crate) element_state: HashMap<String, Box<dyn Any>>,
    /// The [`group`](crate::InteractiveElement::group) under the pointer.
    pub(crate) hovered_group: Option<String>,
    /// Files from outside are over the window.
    pub(crate) files_over: bool,
    /// Where elements the frame asked about were laid out.
    pub(crate) measured: HashMap<String, Bounds<Pixels>>,
    pub(crate) activation_listeners: Listeners<WindowListener>,
    pub(crate) appearance_listeners: Listeners<WindowListener>,
    pub(crate) focus_listeners: Listeners<FocusListener>,
    pub(crate) focus_lost_listeners: Listeners<WindowListener>,
    pub(crate) should_close: Option<ShouldClose>,
}

impl Window {
    pub(crate) fn new(id: u64, options: &WindowOptions) -> Self {
        let bounds = options.window_bounds.map_or(
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(1920.0), px(1080.0)),
            },
            |bounds| bounds.get_bounds(),
        );
        Window {
            id,
            root: None,
            frame: Frame::default(),
            dirty: true,
            removed: false,
            ops: Vec::new(),
            viewport: bounds.size,
            bounds,
            appearance: crate::WindowAppearance::Light,
            frames: 0,
            active: false,
            drawn_active: false,
            focus: None,
            focus_moves: 0,
            pending_click: None,
            last_input_was_key: false,
            press_focused: false,
            press_claimed: false,
            element_state: HashMap::new(),
            hovered_group: None,
            files_over: false,
            measured: HashMap::new(),
            activation_listeners: Listeners::default(),
            appearance_listeners: Listeners::default(),
            focus_listeners: Listeners::default(),
            focus_lost_listeners: Listeners::default(),
            should_close: None,
        }
    }

    fn root_entity<V: Render>(&self) -> Option<Entity<V>> {
        self.root.as_ref()?.downcast()
    }

    pub fn window_handle(&self) -> AnyWindowHandle {
        AnyWindowHandle { id: self.id }
    }

    // Drawing.

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty && !self.removed
    }

    /// Draw the window again.
    pub fn refresh(&mut self) {
        self.dirty = true;
    }

    /// Build the next frame and tell who follows the keyboard what changed.
    pub(crate) fn draw(&mut self, cx: &mut App) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let before = self.frame.focus_path(self.frame.focused).last().copied();
        let before = before.filter(|_| self.drawn_active);
        let was_focused = self
            .frame
            .focused
            .is_some_and(|id| self.frame.focus_node(id).is_some());

        self.dirty = false;
        let frame = Builder::build(root, self, cx);
        self.frame = frame;
        self.frames += 1;
        self.frame.focused = self.focus_id();
        self.drawn_active = self.active;
        let live = &self.frame.live_ids;
        self.element_state.retain(|id, _| live.contains(id));
        self.measured.retain(|id, _| live.contains(id));

        let after = self.frame.focus_path(self.focus_id()).last().copied();
        if was_focused && after.is_none() {
            for listener in self.focus_lost_listeners.iter() {
                listener(self, cx);
            }
        }
        let after = after.filter(|_| self.active);
        if before != after {
            let change = FocusChange { before, after };
            for listener in self.focus_listeners.iter() {
                listener(&change, self, cx);
            }
        }
    }

    // Focus.

    pub(crate) fn focus_id(&self) -> Option<FocusId> {
        self.focus.as_ref().map(FocusHandle::id)
    }

    pub fn focused(&self, _cx: &App) -> Option<FocusHandle> {
        self.focus.clone()
    }

    pub fn focus(&mut self, handle: &FocusHandle, _cx: &mut App) {
        if self.focus.as_ref() != Some(handle) {
            self.focus = Some(handle.clone());
            self.focus_moves += 1;
            self.refresh();
        }
    }

    pub fn focus_next(&mut self, cx: &mut App) {
        self.move_focus(false, cx);
    }

    pub fn focus_prev(&mut self, cx: &mut App) {
        self.move_focus(true, cx);
    }

    fn move_focus(&mut self, back: bool, cx: &mut App) {
        let mut stops = self.frame.focusables.clone();
        // Stable, so equal indices keep the order they are drawn in.
        stops.sort_by_key(|handle| handle.0.tab_index.load(Relaxed));
        if back {
            stops.reverse();
        }
        let start = stops
            .iter()
            .position(|handle| Some(handle) == self.focus.as_ref())
            .map_or(0, |at| at + 1);
        let start = start.min(stops.len());
        stops.rotate_left(start);
        if let Some(next) = stops.iter().find(|handle| handle.is_tab_stop()) {
            self.focus(next, cx);
        }
    }

    // State of the real window.

    pub fn viewport_size(&self) -> Size<Pixels> {
        self.viewport
    }

    pub fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.bounds)
    }

    pub fn is_window_active(&self) -> bool {
        self.active
    }

    pub(crate) fn set_active(&mut self, active: bool, cx: &mut App) {
        if self.active == active {
            return;
        }
        self.active = active;
        self.refresh();
        for listener in self.activation_listeners.iter() {
            listener(self, cx);
        }
    }

    pub fn appearance(&self) -> crate::WindowAppearance {
        self.appearance
    }

    pub fn observe_window_appearance(
        &self,
        f: impl Fn(&mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        self.appearance_listeners.add(Rc::new(f))
    }

    /// Ask `f` whether the red button may close the window.
    pub fn on_window_should_close(
        &mut self,
        _cx: &App,
        f: impl Fn(&mut Window, &mut App) -> bool + 'static,
    ) {
        self.should_close = Some(Rc::new(f));
    }

    /// Whether the user got here with the keyboard and not with the mouse.
    pub fn last_input_was_keyboard(&self) -> bool {
        self.last_input_was_key
    }

    pub(crate) fn set_last_input_was_key(&mut self, was_key: bool) {
        if self.last_input_was_key != was_key {
            self.last_input_was_key = was_key;
            self.refresh();
        }
    }

    /// Whether a screen reader is running.
    pub fn is_a11y_active(&self) -> bool {
        crate::a11y::is_screen_reader_running()
    }

    pub fn set_background_appearance(&mut self, background: WindowBackgroundAppearance) {
        self.ops.push(Op::SetBackground(self.id, background));
    }

    pub fn window_decorations(&self) -> Decorations {
        Decorations::Server
    }

    pub fn set_client_inset(&mut self, _inset: Pixels) {}

    pub fn start_window_resize(&mut self, _edge: ResizeEdge) {}

    pub fn start_window_move(&mut self) {}

    pub fn activate_window(&mut self) {
        self.ops.push(Op::ActivateWindow(self.id));
    }

    pub fn minimize_window(&mut self) {
        self.ops.push(Op::Minimize(self.id));
    }

    pub fn zoom_window(&mut self) {
        self.ops.push(Op::Zoom(self.id));
    }

    /// Close the window, without asking.
    pub fn remove_window(&mut self) {
        self.removed = true;
    }

    /// Ask the user something in a sheet. The answer is a button's index.
    pub fn prompt(
        &mut self,
        _level: PromptLevel,
        title: &str,
        detail: Option<&str>,
        buttons: &[&str],
        cx: &mut App,
    ) -> Receiver<usize> {
        let (sender, receiver) = oneshot();
        cx.ops.push(Op::Prompt {
            title: title.to_string(),
            detail: detail.map(str::to_string),
            buttons: buttons.iter().map(|b| b.to_string()).collect(),
            answer: sender,
        });
        receiver
    }

    // Keys.

    fn key_contexts(&self, path: &[usize]) -> Vec<KeyContext> {
        path.iter()
            .filter_map(|node| self.frame.nodes[*node].context.clone())
            .map(|name| {
                let mut context = KeyContext::default();
                context.add(name);
                context
            })
            .collect()
    }

    /// Handle a key. False when nothing wanted it.
    pub(crate) fn key_down(&mut self, event: &KeyDownEvent, cx: &mut App) -> bool {
        let was_dirty = self.is_dirty();
        self.set_last_input_was_key(true);
        if was_dirty {
            self.draw(cx);
        }
        let path = self.frame.path_to_focus(self.focus_id());
        let keymap = cx.key_bindings();
        let (bindings, _) = keymap.borrow().bindings_for_input(
            std::slice::from_ref(&event.keystroke),
            &self.key_contexts(&path),
        );
        for binding in bindings {
            self.send_action_along(&path, binding.action(), cx);
            if !cx.propagate {
                return true;
            }
        }

        cx.propagate = true;
        let focused = path.last().copied();
        for node in path.iter().rev() {
            let listeners = self.frame.nodes[*node].key_down.clone();
            for listener in listeners {
                listener(event, self, cx);
                if !cx.propagate {
                    return true;
                }
            }
        }
        let stroke = &event.keystroke;
        let clicks = focused.is_some_and(|node| !self.frame.nodes[node].clicks.is_empty());
        let activates = clicks
            && !stroke.modifiers.modified()
            && matches!(stroke.key.as_str(), "enter" | "space");
        self.pending_click = activates.then_some(self.focus_moves);
        activates
    }

    /// Enter or Space came up: click the focused control, if it also went down
    /// there.
    pub(crate) fn key_up(&mut self, event: &KeyUpEvent, cx: &mut App) {
        let pending = self.pending_click.take();
        let button = match event.keystroke.key.as_str() {
            "enter" => KeyboardButton::Enter,
            "space" => KeyboardButton::Space,
            _ => return,
        };
        if event.keystroke.modifiers.modified() || pending != Some(self.focus_moves) {
            return;
        }
        let path = self.frame.path_to_focus(self.focus_id());
        let Some(node) = path.last() else { return };
        let click = ClickEvent::Keyboard(KeyboardClickEvent {
            button,
            ..Default::default()
        });
        for listener in self.frame.nodes[*node].clicks.clone() {
            listener(&click, self, cx);
        }
    }

    /// Send `action` to the focused element and outward, then to the app.
    pub(crate) fn send_action(&mut self, action: &dyn Action, cx: &mut App) {
        let path = self.frame.path_to_focus(self.focus_id());
        self.send_action_along(&path, action, cx);
    }

    fn send_action_along(&mut self, path: &[usize], action: &dyn Action, cx: &mut App) {
        cx.propagate = true;
        let wanted = action.as_any().type_id();
        for node in path.iter().rev() {
            let listeners = self.frame.nodes[*node].actions.clone();
            for (kind, listener) in listeners {
                if kind == wanted {
                    // A handler takes the action unless it says otherwise.
                    cx.propagate = false;
                    listener(action.as_any(), self, cx);
                    if !cx.propagate {
                        return;
                    }
                }
            }
        }
        cx.dispatch_global_action(action);
    }

    pub(crate) fn handles_action(&self, action: &dyn Action) -> bool {
        let wanted = action.as_any().type_id();
        self.frame
            .path_to_focus(self.focus_id())
            .iter()
            .any(|node| {
                let actions = &self.frame.nodes[*node].actions;
                actions.iter().any(|(kind, _)| *kind == wanted)
            })
    }

    /// The accessibility tree, as GPUI writes it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn debug_a11y_tree_json(&self) -> Option<String> {
        let mut stops: Vec<FocusId> = self
            .frame
            .focusables
            .iter()
            .filter(|handle| handle.is_tab_stop())
            .map(FocusHandle::id)
            .collect();
        stops.sort_unstable();
        stops.dedup();
        Some(crate::a11y::tree_json(&self.frame, stops.len()))
    }

    /// A key press in a test, which also types into a focused field.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn press_key(&mut self, keystroke: Keystroke, cx: &mut App) {
        let event = KeyDownEvent {
            keystroke,
            is_held: false,
        };
        if !self.key_down(&event, cx) {
            self.type_into_field(&event.keystroke, cx);
        }
    }

    /// What Coffee's own text field does with a key, as far as tests need it:
    /// the caret is always at the end.
    #[cfg(any(test, feature = "test-support"))]
    fn type_into_field(&mut self, keystroke: &Keystroke, cx: &mut App) {
        let Some(field) = self.frame.focused_field(self.focus_id()) else {
            return;
        };
        let mut text = field.value.to_string();
        match (keystroke.key.as_str(), &keystroke.key_char) {
            ("backspace", _) => {
                text.pop();
            }
            (_, Some(typed)) if !keystroke.modifiers.platform => text.push_str(typed),
            _ => return,
        }
        let on_change = field.on_change.clone();
        on_change(&text, self, cx);
    }
}
