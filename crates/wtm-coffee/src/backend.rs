//! Draws frames with Coffee and brings its events back.
//!
//! A window has one Coffee view, [`Root`]. Its render turns the window's
//! current [`Frame`](crate::element::Frame) into Coffee nodes. Each handler on
//! them borrows the app, runs, and then [`settle`]s: what the app asked of the
//! system happens after the borrow has ended.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use coffee::{col, row, Color, Cx, Event, Phase, View};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send, sel};

use crate::a11y;
use crate::app::{App, AppCell, AssetSource, MenuItem, OsAction, PathPromptOptions};
use crate::element::{Built, Frame, Kind};
use crate::executor::Sender;
use crate::geometry::{point, px, size, Background, Bounds, Hsla, Length, Pixels};
use crate::input::{
    Action, ClickEvent, KeyDownEvent, KeyUpEvent, Keystroke, MouseButton, MouseClickEvent,
    MouseDownEvent, MouseUpEvent,
};
use crate::style::{Align, CursorStyle, Justify, Overflow, Style, TextStyle};
use crate::window::{Window, WindowBackgroundAppearance, WindowOptions};
use crate::{ExternalPaths, WindowAppearance};

// ---------------------------------------------------------------------------
// What the app asks of the system
// ---------------------------------------------------------------------------

pub(crate) enum Op {
    OpenWindow(u64, WindowOptions),
    CloseWindow(u64),
    ActivateWindow(u64),
    Minimize(u64),
    Zoom(u64),
    SetBackground(u64, WindowBackgroundAppearance),
    Activate,
    Hide,
    HideOthers,
    ShowAll,
    Quit,
    OpenUrl(String),
    SetMenus,
    PromptForPaths(
        PathPromptOptions,
        Sender<anyhow::Result<Option<Vec<PathBuf>>>>,
    ),
    Prompt {
        title: String,
        detail: Option<String>,
        buttons: Vec<String>,
        answer: Sender<usize>,
    },
}

/// A window on screen.
struct Live {
    window: coffee::WindowId,
    view: usize,
    root: coffee::Entity<Root>,
    /// The text field Coffee was last told to focus.
    field: Option<String>,
    spoken: HashMap<String, String>,
}

impl Drop for Live {
    fn drop(&mut self) {
        a11y::window_closed(self.view as *const AnyObject);
    }
}

struct Backend {
    app: Rc<AppCell>,
    host: coffee::Entity<Host>,
    windows: HashMap<u64, Live>,
}

thread_local! {
    static BACKEND: RefCell<Option<Backend>> = const { RefCell::new(None) };
}

fn with_backend<R>(f: impl FnOnce(&mut Backend) -> R) -> Option<R> {
    BACKEND.with_borrow_mut(|backend| backend.as_mut().map(f))
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    let app = with_backend(|backend| backend.app.clone())?;
    let mut app = app.borrow_mut();
    Some(app.update(f))
}

/// Run `f` on a window after an event from Coffee.
fn dispatch(window: u64, cx: &mut Cx, f: impl FnOnce(&mut Window, &mut App)) {
    let bounds = with_backend(|b| b.windows.get(&window).map(|l| l.window))
        .flatten()
        .map(|live| bounds_of(cx.window_frame(live)));
    with_app(|app| {
        app.update_window(window, |w, app| {
            if let Some(bounds) = bounds {
                w.bounds = bounds;
            }
            f(w, app);
        })
    });
    settle(cx, Some(window));
}

/// Run async tasks that can go on.
pub(crate) fn run_tasks(cx: &mut Cx) {
    let app = with_backend(|backend| backend.app.clone());
    let Some(app) = app else { return };
    let foreground = app.borrow().foreground();
    if foreground.0.run_turn() {
        settle(cx, None);
    }
}

/// Run foreground tasks that are already ready (such as `open_window` from
/// `start`) and settle what they ask for, capped so a self-waking task cannot
/// stall startup.
fn drain_tasks(cx: &mut Cx) {
    const MAX_TURNS: usize = 16;
    let app = with_backend(|backend| backend.app.clone());
    let Some(app) = app else { return };
    let foreground = app.borrow().foreground();
    settle(cx, None);
    for _ in 0..MAX_TURNS {
        if !foreground.0.run_turn() {
            break;
        }
        settle(cx, None);
    }
}

/// Do what the app asked for. `rendering` is the window Coffee will draw
/// again anyway, because this runs in one of its handlers.
fn settle(cx: &mut Cx, rendering: Option<u64>) {
    loop {
        let ops = with_app(|app| {
            let mut ops = std::mem::take(&mut app.ops);
            for window in app.windows.values_mut().flatten() {
                ops.append(&mut window.ops);
            }
            ops
        });
        let ops = ops.unwrap_or_default();
        if ops.is_empty() {
            break;
        }
        for op in ops {
            perform(op, cx);
        }
    }

    let windows = with_backend(|b| b.windows.keys().copied().collect::<Vec<_>>());
    for id in windows.unwrap_or_default() {
        settle_window(id, cx, rendering == Some(id));
    }
}

/// Bring Coffee's window in line with the frame: scroll positions, the
/// keyboard, and what a screen reader hears.
fn settle_window(id: u64, cx: &mut Cx, rendering: bool) {
    struct Wanted {
        scrolls: Vec<(String, coffee::Point)>,
        field: Option<(String, usize)>,
        focus: Option<String>,
        say: Vec<(String, bool)>,
    }
    let Some((window, root, field_before, mut spoken)) = with_backend(|backend| {
        let live = backend.windows.get_mut(&id)?;
        let spoken = std::mem::take(&mut live.spoken);
        Some((live.window, live.root, live.field.clone(), spoken))
    })
    .flatten() else {
        return;
    };
    let wanted = with_app(|app| {
        app.update_window(id, |w, _| {
            let moved = w.frame.scrolls.iter().filter_map(|(key, handle)| {
                let mut state = handle.0.borrow_mut();
                std::mem::take(&mut state.moved).then(|| {
                    let offset = state.offset;
                    (key.clone(), coffee::pt(-offset.x.0, -offset.y.0))
                })
            });
            let scrolls = moved.collect();
            let focused = w.focus_id();
            let field = w
                .frame
                .fields
                .iter()
                .find(|(id, _, _)| Some(*id) == focused);
            Wanted {
                scrolls,
                field: field.map(|(_, key, field)| (key.clone(), field.value.len())),
                focus: match field {
                    Some(_) if w.frame.active_descendant.is_none() => None,
                    _ => w.frame.a11y_focus().map(|node| node.id.clone()),
                },
                say: a11y::announcements(&w.frame, &mut spoken),
            }
        })
    })
    .flatten();
    let Some(wanted) = wanted else { return };
    for (key, to) in wanted.scrolls {
        cx.scroll_to(&key, to, false);
    }
    let field = wanted.field.as_ref().map(|(key, _)| key.clone());
    if field != field_before {
        match wanted.field {
            // The caret goes to the end, where GPUI leaves it.
            Some((key, end)) => cx.focus_range(&key, end..end),
            None => cx.blur(),
        }
    }
    with_backend(|backend| {
        if let Some(live) = backend.windows.get_mut(&id) {
            live.field = field;
            live.spoken = spoken;
        }
    });
    if !cx.is_headless() {
        // Later, when the new frame's elements exist.
        coffee::post(move |cx| {
            let (ns_window, ns_view) = (cx.ns_window(window), cx.ns_view(window));
            if ns_window.is_null() {
                return;
            }
            // SAFETY: Coffee's live window and view, on the main thread.
            unsafe {
                a11y::focus_moved(ns_view.cast(), wanted.focus.as_deref());
                for (text, urgent) in &wanted.say {
                    a11y::announce(ns_window.cast(), text, *urgent);
                }
            }
        });
    }
    if !rendering && root.is_alive(cx) {
        root.update(cx, |_, _| {});
    }
}

fn perform(op: Op, cx: &mut Cx) {
    let live = |id: u64| with_backend(|b| b.windows.get(&id).map(|live| live.window)).flatten();
    // SAFETY, here and below: standard AppKit actions on the app and on a
    // live window, on the main thread.
    let app_action = |action: objc2::runtime::Sel| unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let none: *mut AnyObject = std::ptr::null_mut();
        let _: *mut AnyObject = msg_send![app, performSelector: action, withObject: none];
    };
    match op {
        Op::OpenWindow(id, options) => open_window(id, options, cx),
        Op::CloseWindow(id) => {
            let window = with_backend(|b| b.windows.remove(&id)).flatten();
            if let Some(live) = window {
                cx.close_window(live.window);
            }
        }
        Op::ActivateWindow(id) => {
            if let Some(window) = live(id) {
                cx.activate_window(window);
            }
        }
        Op::Minimize(id) | Op::Zoom(id) => {
            let action = match op {
                Op::Zoom(_) => sel!(performZoom:),
                _ => sel!(performMiniaturize:),
            };
            if let Some(window) = live(id) {
                let window: *mut AnyObject = cx.ns_window(window).cast();
                let none: *mut AnyObject = std::ptr::null_mut();
                unsafe {
                    let _: *mut AnyObject =
                        msg_send![window, performSelector: action, withObject: none];
                }
            }
        }
        Op::SetBackground(id, background) => {
            if let Some(window) = live(id) {
                cx.set_vibrancy(window, material(background));
            }
        }
        // A window coming to the front brings the app with it.
        Op::Activate => {}
        Op::Hide => app_action(sel!(hide:)),
        Op::HideOthers => app_action(sel!(hideOtherApplications:)),
        Op::ShowAll => app_action(sel!(unhideAllApplications:)),
        Op::Quit => cx.quit(),
        Op::OpenUrl(url) => cx.open_url(&url),
        Op::SetMenus => set_menus(cx),
        Op::PromptForPaths(options, answer) => {
            let mut panel = match (options.files, options.directories) {
                (true, true) => coffee::OpenPanel::any(),
                (true, false) => coffee::OpenPanel::files(),
                _ => coffee::OpenPanel::folders(),
            };
            if options.multiple {
                panel = panel.multiple();
            }
            if let Some(prompt) = &options.prompt {
                panel = panel.prompt(prompt);
            }
            let Some(host) = with_backend(|b| b.host) else {
                return;
            };
            // Coffee does not call back on Cancel. Dropping the closure drops
            // `answer`, which tells the one who waits.
            let answer = RefCell::new(Some(answer));
            cx.open_panel(panel, &host, move |_: &mut Host, e, cx| {
                let paths = e.paths.into_iter().map(PathBuf::from).collect();
                if let Some(answer) = answer.take() {
                    answer.send(Ok(Some(paths)));
                }
                settle(cx, None);
            });
        }
        Op::Prompt {
            title,
            detail,
            buttons,
            answer,
        } => {
            let Some(host) = with_backend(|b| b.host) else {
                return;
            };
            let mut alert = coffee::Alert::new(&title).style(coffee::AlertStyle::Info);
            if let Some(detail) = detail {
                alert = alert.message(&detail);
            }
            for button in &buttons {
                alert = alert.button(button);
            }
            let answer = RefCell::new(Some(answer));
            // The sheet goes on the window in use, which is the only one.
            cx.alert(alert, &host, move |_: &mut Host, e, cx| {
                if let Some(answer) = answer.take() {
                    answer.send(e.button);
                }
                settle(cx, None);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// The application
// ---------------------------------------------------------------------------

type Start = Box<dyn FnOnce(&mut App)>;
type OpenUrls = Box<dyn FnMut(Vec<String>)>;
type Reopen = Box<dyn FnMut(&mut App)>;

/// Receives events that belong to no window.
struct Host {
    start: Option<Start>,
    open_urls: Option<OpenUrls>,
    reopen: Option<Reopen>,
}

impl Host {
    fn start(&mut self, cx: &mut Cx) {
        if let Some(start) = self.start.take() {
            with_app(|app| {
                app.appearance = system_appearance();
                start(app);
            });
            // Run ready startup tasks (such as `open_window`) now so windows
            // exist before `on_launched` returns, instead of racing the main
            // queue against `coffee::run_test`'s run-loop timer.
            drain_tasks(cx);
        }
    }
}

/// An app before it runs.
pub struct Application {
    assets: Rc<dyn AssetSource>,
    open_urls: RefCell<Option<OpenUrls>>,
    reopen: RefCell<Option<Reopen>>,
}

pub fn application() -> Application {
    Application {
        assets: Rc::new(()),
        open_urls: RefCell::default(),
        reopen: RefCell::default(),
    }
}

impl Application {
    pub fn with_assets(mut self, assets: impl AssetSource) -> Self {
        self.assets = Rc::new(assets);
        self
    }

    /// The system asks the app to open files or folders, as `file://` URLs.
    /// Those the app was started for come before `run`'s callback if they
    /// arrive during the launch wait, or after it if they arrive later.
    pub fn on_open_urls(&self, f: impl FnMut(Vec<String>) + 'static) -> &Self {
        *self.open_urls.borrow_mut() = Some(Box::new(f));
        self
    }

    /// The Dock icon was clicked while no window was open.
    pub fn on_reopen(&self, f: impl FnMut(&mut App) + 'static) -> &Self {
        *self.reopen.borrow_mut() = Some(Box::new(f));
        self
    }

    pub fn run(self, start: impl FnOnce(&mut App) + 'static) {
        coffee::run(move |cx| self.set_up(start, true, cx))
    }

    /// Run `scenario` on the real windows, which stay hidden, and exit.
    #[cfg(feature = "test-support")]
    pub fn run_test(
        self,
        start: impl FnOnce(&mut App) + 'static,
        scenario: impl FnOnce(&mut Cx) + 'static,
    ) -> ! {
        // The scenario follows the launch at once, so the windows can't wait
        // for something to open, whatever macOS says.
        coffee::run_test(move |cx| self.set_up(start, false, cx), scenario)
    }

    fn set_up(self, start: impl FnOnce(&mut App) + 'static, wait_for_urls: bool, cx: &mut Cx) {
        let app = App::new(self.assets, false);
        let host = cx.new(Host {
            start: Some(Box::new(start)),
            open_urls: self.open_urls.into_inner(),
            reopen: self.reopen.into_inner(),
        });
        BACKEND.set(Some(Backend {
            app,
            host,
            windows: HashMap::new(),
        }));
        cx.stay_open_without_windows();
        cx.on_launched(&host, move |this: &mut Host, to_open, cx| {
            if !(to_open && wait_for_urls) {
                this.start(cx);
                return;
            }
            // `on_open_urls` is next, if there really is something to open.
            // macOS says so for a start from a terminal as well, so do not
            // keep the user waiting for long. A folder that comes later still
            // opens in the window.
            let late = Duration::from_millis(50);
            cx.after(late, &cx.entity(), |this: &mut Host, cx| this.start(cx))
                .detach();
        });
        cx.on_open_urls(&host, |this: &mut Host, urls, cx| {
            if let Some(open) = &mut this.open_urls {
                open(urls.to_vec());
            }
            this.start(cx);
            settle(cx, None);
        });
        cx.on_reopen(&host, |this: &mut Host, cx| {
            if let Some(reopen) = &mut this.reopen {
                with_app(|app| reopen(app));
            }
            settle(cx, None);
        });
        cx.on_quit(&host, |_: &mut Host, cx| {
            sync_bounds(cx);
            let futures = with_app(App::start_quit).unwrap_or_default();
            App::poll_quit_futures(futures);
        });
    }
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

fn bounds_of(rect: coffee::Rect) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(rect.x), px(rect.y)),
        size: size(px(rect.w), px(rect.h)),
    }
}

/// Note where the windows are, before the app asks.
fn sync_bounds(cx: &mut Cx) {
    let windows = with_backend(|b| {
        let windows = b.windows.iter().map(|(id, live)| (*id, live.window));
        windows.collect::<Vec<_>>()
    });
    for (id, window) in windows.unwrap_or_default() {
        let bounds = bounds_of(cx.window_frame(window));
        with_app(|app| app.update_window(id, |w, _| w.bounds = bounds));
    }
}

/// What shows through the window where the app paints nothing.
fn material(background: WindowBackgroundAppearance) -> Option<coffee::Material> {
    (background == WindowBackgroundAppearance::Blurred).then_some(coffee::Material::Sidebar)
}

fn open_window(id: u64, options: WindowOptions, cx: &mut Cx) {
    let titlebar = options.titlebar.unwrap_or_default();
    let mut window = coffee::Window::new(titlebar.title.as_deref().unwrap_or(""));
    if let Some(bounds) = options.window_bounds {
        let bounds = bounds.get_bounds();
        window = window
            .size(bounds.size.width.0, bounds.size.height.0)
            .position(bounds.origin.x.0, bounds.origin.y.0);
    }
    if let Some(min) = options.window_min_size {
        window = window.min_size(min.width.0, min.height.0);
    }
    if titlebar.appears_transparent {
        window = window.transparent_titlebar();
    }
    if let Some(at) = titlebar.traffic_light_position {
        window = window.traffic_lights(at.x.0, at.y.0);
    }
    if let Some(material) = material(options.window_background) {
        window = window.vibrancy(material);
    }
    let root = cx.new(Root {
        window: id,
        drawn: 0,
    });
    let opened = cx.window(window, root);
    let view = cx.ns_view(opened) as usize;
    // Coffee makes its view's class with the first window.
    a11y::install();
    with_backend(|backend| {
        backend.windows.insert(
            id,
            Live {
                window: opened,
                view,
                root,
                field: None,
                spoken: HashMap::new(),
            },
        )
    });
    cx.on_activate(&root, |this: &mut Root, cx| this.sync_active(cx));
    cx.on_deactivate(&root, |this: &mut Root, cx| this.sync_active(cx));
    cx.on_should_close(opened, &root, |this: &mut Root, cx| {
        sync_bounds(cx);
        let id = this.window;
        let close = with_app(|app| {
            app.update_window(id, |window, app| match window.should_close.clone() {
                Some(ask) => ask(window, app),
                None => true,
            })
        });
        settle(cx, Some(id));
        close.flatten().unwrap_or(true)
    });
    let host = with_backend(|b| b.host).expect("the app runs");
    cx.on_window_closed(opened, &host, move |_: &mut Host, cx| {
        with_backend(|b| b.windows.remove(&id));
        with_app(|app| app.windows.remove(&id));
        settle(cx, None);
    });
}

/// The view of one window.
struct Root {
    window: u64,
    /// The frame Coffee was given last.
    drawn: u64,
}

impl Root {
    fn sync_active(&mut self, cx: &mut Cx) {
        let own = with_backend(|b| b.windows.get(&self.window).map(|live| live.window)).flatten();
        let active = own.is_some() && cx.key_window() == own;
        dispatch(self.window, cx, |window, app| {
            window.set_active(active, app)
        });
    }

    /// Tell the window what Coffee knows: its size, the appearance, and where
    /// things were laid out and scrolled to.
    fn sync(&self, cx: &mut Cx) {
        let view = cx.window_size();
        let frame_bounds = with_backend(|b| b.windows.get(&self.window).map(|l| l.window))
            .flatten()
            .map(|live| bounds_of(cx.window_frame(live)));
        let appearance = if cx.is_dark() {
            WindowAppearance::Dark
        } else {
            WindowAppearance::Light
        };
        let asked = with_app(|app| {
            app.update_window(self.window, |w, _| {
                let scrolls = w.frame.scrolls.clone();
                (scrolls, w.frame.measure.clone())
            })
        });
        let Some((scrolls, measure)) = asked.flatten() else {
            return;
        };
        let scrolls: Vec<_> = scrolls
            .into_iter()
            .map(|(key, handle)| {
                let scroll = cx.scroll(&key);
                let origin = cx.anchor(&key).unwrap_or_default();
                (handle, scroll, origin)
            })
            .collect();
        let measured: Vec<_> = measure
            .into_iter()
            .filter_map(|key| Some((cx.rect(&key)?, key)))
            .collect();
        with_app(|app| {
            let changed = std::mem::replace(&mut app.appearance, appearance) != appearance;
            app.update_window(self.window, |w, app| {
                w.press_focused = false;
                w.press_claimed = false;
                if let Some(bounds) = frame_bounds {
                    w.bounds = bounds;
                }
                let viewport = size(px(view.w), px(view.h));
                if std::mem::replace(&mut w.viewport, viewport) != viewport {
                    w.refresh();
                }
                for (handle, scroll, at) in scrolls {
                    let mut state = handle.0.borrow_mut();
                    if state.moved || scroll.viewport.h <= 0.0 {
                        continue;
                    }
                    let most = |content: f32, view: f32| px((content - view).max(0.0));
                    let offset = point(px(-scroll.offset.x), px(-scroll.offset.y));
                    let max_offset = point(
                        most(scroll.content.w, scroll.viewport.w),
                        most(scroll.content.h, scroll.viewport.h),
                    );
                    let bounds = Bounds {
                        origin: point(px(at.x), px(at.y)),
                        size: size(px(scroll.viewport.w), px(scroll.viewport.h)),
                    };
                    let now = (offset, max_offset, bounds);
                    if now != (state.offset, state.max_offset, state.bounds) {
                        (state.offset, state.max_offset, state.bounds) = now;
                        w.refresh();
                    }
                }
                for (rect, key) in measured {
                    let bounds = bounds_of(rect);
                    if w.measured.insert(key, bounds) != Some(bounds) {
                        w.refresh();
                    }
                }
                w.appearance = appearance;
                if changed {
                    for listener in w.appearance_listeners.iter() {
                        listener(w, app);
                    }
                    w.refresh();
                }
                if w.frame.animating {
                    w.refresh();
                }
            });
        });
    }
}

impl View for Root {
    fn render(&mut self, cx: &mut Cx) -> coffee::Node {
        self.sync(cx);
        let scale = cx.scale_factor();
        let drawn = with_app(|app| {
            let asked = !app.ops.is_empty();
            app.update_window(self.window, |window, _| {
                let node = Draw {
                    window: self.window,
                    frame: &window.frame,
                    scale,
                }
                .root();
                let moved = window.frame.scrolls.iter().any(|(_, s)| s.0.borrow().moved);
                let new = window.frames != self.drawn;
                self.drawn = window.frames;
                // Scrollbars and fades follow sizes that are only known once
                // this frame is laid out, so look again after a new one.
                let again = new && !window.frame.scrolls.is_empty();
                (node, window.frame.animating || again, asked || moved)
            })
        });
        let Some((node, again, unsettled)) = drawn.flatten() else {
            return col();
        };
        if again {
            cx.next_frame(&cx.entity::<Root>());
        }
        if unsettled {
            coffee::post(|cx| settle(cx, None));
        }
        node
    }
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// How a parent lays its children out, which decides what they may give up.
#[derive(Clone, Copy, PartialEq)]
enum Flow {
    Row,
    Column,
}

struct Draw<'a> {
    window: u64,
    frame: &'a Frame,
    scale: f32,
}

fn modifiers(e: &Event) -> crate::Modifiers {
    e.mods.into()
}

fn position(e: &Event) -> crate::Point<Pixels> {
    point(px(e.window_pos.x), px(e.window_pos.y))
}

fn mouse_down(e: &Event, button: MouseButton) -> MouseDownEvent {
    MouseDownEvent {
        button,
        position: position(e),
        modifiers: modifiers(e),
        click_count: e.clicks.max(1) as usize,
    }
}

impl Draw<'_> {
    fn root(&self) -> coffee::Node {
        let Some(root) = &self.frame.root else {
            return col();
        };
        let window = self.window;
        let mut node = self.node(root, Flow::Column).on_any_key(
            move |_: &mut Root, e: &Event, cx: &mut Cx| {
                let keystroke = Keystroke {
                    modifiers: modifiers(e),
                    key: e.key.to_string(),
                    key_char: (!e.text.is_empty()).then(|| e.text.to_string()),
                };
                press_key(window, keystroke, e.repeat, cx);
            },
        );
        // The Edit menu sends these to the focused text field, and here while
        // there is none.
        for chord in ["cmd-x", "cmd-c", "cmd-v", "cmd-a"] {
            node = node.on_key(chord, move |_: &mut Root, e: &Event, cx: &mut Cx| {
                let keystroke = Keystroke::parse(chord).expect("a valid chord");
                press_key(window, keystroke, e.repeat, cx);
            });
        }
        for key in ["enter", "space"] {
            node = node.on_key_up(key, move |_: &mut Root, _: &Event, cx: &mut Cx| {
                let event = KeyUpEvent {
                    keystroke: Keystroke::parse(key).expect("a valid key"),
                };
                dispatch(window, cx, |window, app| window.key_up(&event, app));
            });
        }
        if let Some(listener) = self.frame.drop.clone() {
            node = node
                .on_drag_over(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                    let over = e.phase != Phase::Ended && !e.paths.is_empty();
                    dispatch(window, cx, |window, _| {
                        if std::mem::replace(&mut window.files_over, over) != over {
                            window.refresh();
                        }
                    });
                })
                .on_drop(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                    let paths = e.paths.into_iter().map(PathBuf::from).collect();
                    let paths = ExternalPaths(paths);
                    dispatch(window, cx, |window, app| {
                        window.files_over = false;
                        window.refresh();
                        listener(&paths, window, app);
                    });
                });
        }
        node
    }

    fn node(&self, built: &Built, flow: Flow) -> coffee::Node {
        match &built.kind {
            Kind::Box => self.container(built, flow),
            Kind::Text(text) => self.text(built, text, flow),
            Kind::Icon(bytes, name, transformation) => {
                let side = match built.style.width {
                    Some(Length::Px(side)) => side,
                    _ => built.text.size,
                };
                let Some(pixels) = icon(bytes, name, side, self.scale) else {
                    return col().w(side).h(side).shrink(0.0);
                };
                let degrees = transformation.rotate.0.to_degrees();
                coffee::image(&pixels)
                    .w(side)
                    .h(side)
                    .shrink(0.0)
                    .tint(built.text.color.to_coffee())
                    .rotate(degrees)
                    .ax_hidden()
            }
            Kind::Field(_) => self.field(built),
        }
    }

    fn text(&self, built: &Built, text: &str, flow: Flow) -> coffee::Node {
        let style = &built.text;
        let mut node = text_style(coffee::text(text), style);
        if style.right {
            node = node.text_end();
        }
        if style.truncate {
            node = node.truncate();
            if flow == Flow::Row {
                node = node.min_w(0);
            }
        } else if style.nowrap {
            // Coffee wraps text that is too long. At its full width it is cut
            // by what is around it instead.
            node = node.w(text_width(text, style).ceil()).shrink(0.0);
        } else if text.ends_with(' ') {
            // One piece of a line, such as the part before a match.
            node = node.w(text_width(text, style)).shrink(0.0);
        } else if flow == Flow::Column {
            node = node.shrink(0.0);
        }
        match built.a11y {
            Some(index) => {
                let entry = &self.frame.a11y[index];
                a11y::describe(node, &entry.node, &entry.id)
            }
            // Only drawn: the element around it has a name.
            None => node.ax_hidden(),
        }
    }

    fn field(&self, built: &Built) -> coffee::Node {
        let Kind::Field(field) = &built.kind else {
            unreachable!("called for fields");
        };
        let (window, style) = (self.window, &built.text);
        let key = built.id.clone().unwrap_or_default();
        let focus = built.focus.clone().expect("a field tracks the focus");
        let described = self.frame.a11y.iter().find(|n| n.focus == Some(focus.id()));
        let name = described.and_then(|n| n.node.label()).unwrap_or_default();
        let on_change = field.on_change.clone();
        let (focus_key, blur_key) = (key.clone(), key.clone());
        let empty = coffee::text(&field.placeholder);
        let placeholder = field.value.is_empty().then(|| {
            let mut style = style.clone();
            style.color = field.placeholder_color;
            text_style(empty, &style)
                .truncate()
                .absolute()
                .inset(0)
                .passthrough()
                .ax_hidden()
        });
        let input = text_style(coffee::input(&field.value), style)
            .key(&key)
            .label(name)
            .w_full()
            .caret_color(field.caret.to_coffee())
            .selection_color(field.selection.to_coffee())
            .on_change(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                let text = e.text.to_string();
                dispatch(window, cx, |window, app| on_change(&text, window, app));
            })
            .on_focus(move |_: &mut Root, _: &Event, cx: &mut Cx| {
                set_live_field(window, Some(focus_key.clone()));
                dispatch(window, cx, |window, app| window.focus(&focus, app));
            })
            .on_blur(move |_: &mut Root, _: &Event, cx: &mut Cx| {
                // If the app still wants the keyboard here, `settle` gives it
                // back.
                let was = with_backend(|b| b.windows.get(&window)?.field.clone()).flatten();
                if was.as_deref() == Some(&blur_key) {
                    set_live_field(window, None);
                    settle(cx, Some(window));
                }
            });
        // Coffee dims the field's own colour for a placeholder. The app names
        // one, so it is drawn on top. Claim the press so an outer focusable
        // container does not steal focus back and blur this field.
        coffee::stack()
            .w_full()
            .on_press(move |_: &mut Root, _: &Event, cx: &mut Cx| {
                dispatch(window, cx, |w, _| {
                    w.set_last_input_was_key(false);
                    claim_press(window, w, true);
                });
            })
            .child(input)
            .child(placeholder)
    }

    fn container(&self, built: &Built, flow: Flow) -> coffee::Node {
        let style = &built.style;
        let is_row = style.flex == Some(true) && style.column != Some(true);
        let mut node = if is_row { row() } else { col() };
        node = layout(node, style, flow);
        node = look(node, style);
        node = self.events(node, built);

        // A layer over its siblings takes the pointer in Coffee even when it
        // reacts to nothing. GPUI lets it through, and the app counts on that.
        if style.absolute == Some(true) && !reacts(built) {
            node = node.passthrough();
        }

        let described = built.a11y.map(|index| &self.frame.a11y[index]);
        if let Some(entry) = described {
            // A text field describes itself.
            if entry.node.role() != accesskit::Role::TextInput {
                node = a11y::describe(node, &entry.node, &entry.id);
            }
        }
        let asked = |id: &String| self.frame.measure.contains(id);
        if let Some(id) = &built.id {
            if described.is_some()
                || built.scroll.is_some()
                || built.drag.is_some()
                || built.drag_move.is_some()
                || asked(id)
            {
                node = node.key(id);
            }
        }
        for extra in more_shadows(style) {
            node = node.child(extra);
        }
        let inner = if is_row { Flow::Row } else { Flow::Column };
        node.children(built.children.iter().map(|child| self.node(child, inner)))
    }

    fn events(&self, mut node: coffee::Node, built: &Built) -> coffee::Node {
        let window = self.window;
        if let Some(hover) = built.hover.clone() {
            node = node.hover(move |n| look(n, &hover));
        }
        if let Some(active) = built.active.clone() {
            node = node.active(move |n| {
                let down = active.top.unwrap_or(0.0);
                look(n, &active).offset(0.0, down)
            });
        }
        if !built.clicks.is_empty() {
            let clicks = built.clicks.clone();
            node = node.on_click(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                let down = mouse_down(e, MouseButton::Left);
                let click = ClickEvent::Mouse(MouseClickEvent {
                    up: MouseUpEvent {
                        button: down.button,
                        position: down.position,
                        modifiers: down.modifiers,
                        click_count: down.click_count,
                    },
                    down,
                });
                dispatch(window, cx, |window, app| {
                    for listener in &clicks {
                        listener(&click, window, app);
                    }
                });
            });
        }
        let pick = |button| {
            let presses = built.presses.iter().filter(move |(b, _)| *b == button);
            presses.map(|(_, f)| f.clone()).collect::<Vec<_>>()
        };
        let (left, right) = (pick(MouseButton::Left), pick(MouseButton::Right));
        let is_field = matches!(built.kind, Kind::Field(_));
        let focus = built.focus.clone().filter(|_| !is_field);
        let interactive =
            !left.is_empty() || focus.is_some() || !built.clicks.is_empty() || built.drag.is_some();
        if interactive {
            node = node.on_press(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                let event = mouse_down(e, MouseButton::Left);
                dispatch(window, cx, |w, app| {
                    w.set_last_input_was_key(false);
                    for listener in &left {
                        listener(&event, w, app);
                    }
                    // The innermost element takes the keyboard. Coffee tells
                    // the ones around it too, in this same turn.
                    let takes_focus = focus.is_some() && !w.press_focused;
                    claim_press(window, w, takes_focus);
                    if let Some(focus) = focus.as_ref().filter(|_| takes_focus) {
                        w.focus(focus, app);
                    }
                });
            });
        }
        if !right.is_empty() {
            node = node.on_right_click(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                let event = mouse_down(e, MouseButton::Right);
                dispatch(window, cx, |window, app| {
                    window.set_last_input_was_key(false);
                    for listener in &right {
                        listener(&event, window, app);
                    }
                });
            });
        }
        if !built.hovers.is_empty() || built.group.is_some() {
            let (hovers, group) = (built.hovers.clone(), built.group.clone());
            node = node.on_hover(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                let over = e.value > 0.5;
                dispatch(window, cx, |window, app| {
                    if let Some(group) = &group {
                        let current = window.hovered_group.as_ref() == Some(group);
                        if over != current {
                            window.hovered_group = over.then(|| group.clone());
                            window.refresh();
                        }
                    }
                    for listener in &hovers {
                        listener(&over, window, app);
                    }
                });
            });
        }
        if let Some(payload) = built.drag.clone() {
            node = node.on_drag(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                drag(window, payload.clone(), e, cx);
            });
        }
        if built.occlude {
            node = node
                .opaque()
                .on_wheel(|_: &mut Root, _: &Event, _: &mut Cx| {});
        }
        if let Some(tooltip) = &built.tooltip {
            node = node.tooltip(tooltip);
        }
        if built.window_drag {
            node = node
                .titlebar_drag()
                .on_press(move |_: &mut Root, e: &Event, cx: &mut Cx| {
                    if e.clicks == 2 {
                        dispatch(window, cx, |window, _| {
                            if !window.press_claimed {
                                window.zoom_window();
                            }
                        });
                    }
                });
        }
        if built.scroll.is_some() {
            // The handler's return draws the window again, which reads the
            // new position.
            node = node.on_scroll(|_: &mut Root, _: &Event, _: &mut Cx| {});
        }
        node
    }
}

/// Whether the pointer does anything on the element itself.
fn reacts(built: &Built) -> bool {
    built.occlude
        || built.window_drag
        || built.drag.is_some()
        || built.focus.is_some()
        || built.group.is_some()
        || built.hover.is_some()
        || built.scroll.is_some()
        || built.tooltip.is_some()
        || !built.clicks.is_empty()
        || !built.presses.is_empty()
        || !built.hovers.is_empty()
}

fn claim_press(window: u64, w: &mut Window, focus: bool) {
    let was_claimed = w.press_claimed || w.press_focused;
    w.press_claimed = true;
    if focus {
        w.press_focused = true;
    }
    if !was_claimed {
        coffee::on_main(move |_| {
            with_app(|app| {
                app.update_window(window, |w, _| {
                    w.press_focused = false;
                    w.press_claimed = false;
                })
            });
        });
    }
}

fn set_live_field(window: u64, field: Option<String>) {
    with_backend(|backend| {
        if let Some(live) = backend.windows.get_mut(&window) {
            live.field = field;
        }
    });
}

fn press_key(window: u64, keystroke: Keystroke, is_held: bool, cx: &mut Cx) {
    let event = KeyDownEvent { keystroke, is_held };
    // Never passed on, even when nothing wanted it: macOS would beep.
    dispatch(window, cx, |w, app| {
        w.key_down(&event, app);
    });
}

/// Tell the elements that follow this kind of drag where the pointer is.
fn drag(window: u64, payload: Rc<dyn std::any::Any>, e: &Event, cx: &mut Cx) {
    fn followers(
        built: &Built,
        kind: std::any::TypeId,
        found: &mut Vec<(String, crate::element::DragMoveListener)>,
    ) {
        if let (Some((wanted, listener)), Some(id)) = (&built.drag_move, &built.id) {
            if *wanted == kind {
                found.push((id.clone(), listener.clone()));
            }
        }
        for child in &built.children {
            followers(child, kind, found);
        }
    }
    if e.phase != Phase::Changed {
        return;
    }
    let found = with_app(|app| {
        app.update_window(window, |w, _| {
            let mut found = Vec::new();
            if let Some(root) = &w.frame.root {
                followers(root, payload.as_ref().type_id(), &mut found);
            }
            found
        })
    });
    let at = position(e);
    for (key, listener) in found.flatten().unwrap_or_default() {
        let Some(rect) = cx.anchor(&key) else {
            continue;
        };
        let payload = payload.clone();
        dispatch(window, cx, |window, app| {
            listener(payload, bounds_of(rect), at, window, app);
            window.refresh();
        });
    }
}

// ---------------------------------------------------------------------------
// Styles
// ---------------------------------------------------------------------------

fn font(style: &TextStyle) -> coffee::Font {
    match &style.family {
        Some(family) => coffee::Font::family(family),
        None => coffee::Font::SYSTEM,
    }
}

fn text_style(node: coffee::Node, style: &TextStyle) -> coffee::Node {
    node.color(style.color.to_coffee())
        .size(style.size)
        .weight(style.weight)
        .font(font(style))
        .line_height(style.line_height() / style.size)
}

/// How wide `text` is on one line. Coffee leaves out spaces at the end.
fn text_width(text: &str, style: &TextStyle) -> f32 {
    let measure =
        |text: &str| coffee::text_width(text, style.size, style.weight as u16, font(style));
    if text.ends_with(' ') {
        measure(&format!("{text}.")) - measure(".")
    } else {
        measure(text)
    }
}

/// How far the offset of a relatively placed element moves it.
fn nudge(start: Option<f32>, end: Option<f32>) -> f32 {
    start.unwrap_or_else(|| -end.unwrap_or(0.0))
}

fn layout(mut node: coffee::Node, style: &Style, flow: Flow) -> coffee::Node {
    node = match style.width {
        Some(Length::Px(width)) => node.w(width),
        Some(Length::Fraction(1.0)) => node.w_full(),
        Some(Length::Fraction(part)) => node.w_frac(part),
        None => node,
    };
    node = match style.height {
        Some(Length::Px(height)) => node.h(height),
        Some(Length::Fraction(1.0)) => node.h_full(),
        Some(Length::Fraction(part)) => node.h_frac(part),
        None => node,
    };
    if let Some(Length::Px(width)) = style.min_width {
        node = node.min_w(width);
    }
    if let Some(Length::Px(height)) = style.min_height {
        node = node.min_h(height);
    }
    if let Some(Length::Px(width)) = style.max_width {
        node = node.max_w(width);
    }
    if let Some(Length::Px(height)) = style.max_height {
        node = node.max_h(height);
    }

    if style.grow.is_some_and(|grow| grow > 0.0) {
        node = node.grow();
    }
    // CSS never squeezes an element below its content unless it says it may.
    // Coffee always may, so a column's children have to refuse.
    let keeps_height =
        flow == Flow::Column && style.min_height.is_none() && style.overflow_y.is_none();
    match style.shrink {
        Some(shrink) if !keeps_height => node = node.shrink(shrink),
        None if !keeps_height => node = node.shrink(1.0),
        _ => node = node.shrink(0.0),
    }

    if style.wrap == Some(true) {
        node = node.wrap();
    }
    if let Some(gap) = style.gap {
        node = node.gap(gap);
    }
    node = match style.items {
        Some(Align::Center) => node.items_center(),
        Some(Align::End) => node.items_end(),
        None => node,
    };
    node = match style.justify {
        Some(Justify::Center) => node.justify_center(),
        Some(Justify::End) => node.justify_end(),
        Some(Justify::Between) => node.justify_between(),
        None => node,
    };
    node = node
        .pt(style.pad_top.unwrap_or(0.0))
        .pr(style.pad_right.unwrap_or(0.0))
        .pb(style.pad_bottom.unwrap_or(0.0))
        .pl(style.pad_left.unwrap_or(0.0))
        .mt(style.margin_top.unwrap_or(0.0))
        .mb(style.margin_bottom.unwrap_or(0.0));

    if style.absolute == Some(true) {
        node = node.absolute();
        if let Some(top) = style.top {
            node = node.top(top);
        }
        if let Some(right) = style.right {
            node = node.right(right);
        }
        if let Some(bottom) = style.bottom {
            node = node.bottom(bottom);
        }
        if let Some(left) = style.left {
            node = node.left(left);
        }
    } else {
        let (x, y) = (
            nudge(style.left, style.right),
            nudge(style.top, style.bottom),
        );
        if (x, y) != (0.0, 0.0) {
            node = node.offset(x, y);
        }
    }

    match (style.overflow_x, style.overflow_y) {
        (Some(Overflow::Scroll), Some(Overflow::Scroll)) => node.scroll(),
        (Some(Overflow::Scroll), _) => node.scroll_x(),
        (_, Some(Overflow::Scroll)) => node.scroll_y(),
        (Some(Overflow::Hidden), _) | (_, Some(Overflow::Hidden)) => node.clip(),
        (None, None) => node,
    }
}

/// Everything that changes the picture and not the layout, so it can also be
/// laid over an element while the pointer is on it.
fn look(mut node: coffee::Node, style: &Style) -> coffee::Node {
    node = match style.background {
        Some(Background::Solid(color)) => node.bg(color.to_coffee()),
        Some(Background::Linear { angle, from, to }) => {
            let stops = [from, to].map(|stop| (stop.percentage, stop.color.to_coffee()));
            node.bg_gradient(coffee::Gradient::linear(angle, &stops))
        }
        None => node,
    };
    let edge = style
        .border_color
        .map_or(Color::TRANSPARENT, Hsla::to_coffee);
    if let Some(width) = style.border_top {
        node = node.border_t(width, edge);
    }
    if let Some(width) = style.border_right {
        node = node.border_r(width, edge);
    }
    if let Some(width) = style.border_bottom {
        node = node.border_b(width, edge);
    }
    if let Some(width) = style.border_left {
        node = node.border_l(width, edge);
    }
    let corners = [
        style.round_top_left,
        style.round_top_right,
        style.round_bottom_right,
        style.round_bottom_left,
    ]
    .map(|radius| radius.unwrap_or(0.0));
    if corners[0].is_infinite() {
        node = node.rounded_full().circular();
    } else if corners.iter().any(|radius| *radius > 0.0) {
        let [tl, tr, br, bl] = corners;
        node = node.corners(tl, tr, br, bl).circular();
    }
    if let Some(shadow) = style.shadow.iter().flatten().last() {
        node = node.shadow(coffee_shadow(shadow));
    }
    if let Some(opacity) = style.opacity {
        node = node.opacity(opacity);
    }
    match style.cursor {
        Some(cursor) => node.cursor(match cursor {
            CursorStyle::Arrow => coffee::Cursor::Arrow,
            CursorStyle::IBeam => coffee::Cursor::Text,
            CursorStyle::PointingHand => coffee::Cursor::Pointer,
            CursorStyle::ResizeUpDown => coffee::Cursor::ResizeY,
            CursorStyle::ResizeLeftRight => coffee::Cursor::ResizeX,
            CursorStyle::ResizeUpLeftDownRight => coffee::Cursor::ResizeNwse,
            CursorStyle::ResizeUpRightDownLeft => coffee::Cursor::ResizeNesw,
        }),
        None => node,
    }
}

fn coffee_shadow(shadow: &crate::BoxShadow) -> coffee::Shadow {
    coffee::Shadow {
        x: shadow.offset.x.0,
        y: shadow.offset.y.0,
        blur: shadow.blur_radius.0,
        spread: shadow.spread_radius.0,
        color: shadow.color.to_coffee(),
    }
}

/// Coffee draws one shadow per element. Further ones go on empty plates of the
/// same shape behind its content.
fn more_shadows(style: &Style) -> Vec<coffee::Node> {
    let shadows = style.shadow.as_deref().unwrap_or_default();
    let Some((_, more)) = shadows.split_last() else {
        return Vec::new();
    };
    let edge = style.border_top.unwrap_or(0.0);
    more.iter()
        .map(|shadow| {
            let plate = Style {
                shadow: None,
                opacity: None,
                cursor: None,
                border_color: None,
                border_top: None,
                border_right: None,
                border_bottom: None,
                border_left: None,
                ..style.clone()
            };
            look(col(), &plate)
                .absolute()
                .inset(-edge)
                .shadow(coffee_shadow(shadow))
                .passthrough()
                .ax_hidden()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Menus
// ---------------------------------------------------------------------------

fn run_menu_action(action: &dyn Action, cx: &mut Cx) {
    sync_bounds(cx);
    with_app(|app| app.dispatch_action(action));
    settle(cx, None);
}

fn set_menus(cx: &mut Cx) {
    let Some(host) = with_backend(|b| b.host) else {
        return;
    };
    let menus = with_app(|app| {
        let menus = app.menus.iter().map(|menu| {
            let mut made = coffee::Menu::new(&menu.name);
            for item in &menu.items {
                made = match item {
                    MenuItem::Separator => made.separator(),
                    MenuItem::Services => made.services(),
                    MenuItem::Action {
                        name,
                        os_action: Some(os_action),
                        ..
                    } => {
                        let (chord, selector) = match os_action {
                            OsAction::Cut => ("cmd-x", "cut:"),
                            OsAction::Copy => ("cmd-c", "copy:"),
                            OsAction::Paste => ("cmd-v", "paste:"),
                            OsAction::SelectAll => ("cmd-a", "selectAll:"),
                        };
                        made.standard(name, chord, selector)
                    }
                    MenuItem::Action { name, action, .. } => {
                        let chord = app.shortcut_for(action.as_ref()).map(|key| key.chord());
                        let (run, ask) = (action.boxed_clone(), action.boxed_clone());
                        made.item(
                            name,
                            chord.as_deref().unwrap_or(""),
                            &host,
                            move |_: &mut Host, _: &Event, cx: &mut Cx| {
                                run_menu_action(run.as_ref(), cx);
                            },
                        )
                        .enabled(&host, move |_: &Host| {
                            with_app(|app| app.is_action_available(ask.as_ref())).unwrap_or(false)
                        })
                    }
                };
            }
            match &*menu.name {
                "Window" => made.windows_list(),
                "Help" => made.help_search(),
                _ => made,
            }
        });
        menus.collect::<Vec<_>>()
    });
    cx.menus(menus.unwrap_or_default());
}

// ---------------------------------------------------------------------------
// The system
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

// SAFETY: the layout of `CGRect`, which is two pairs of doubles.
unsafe impl objc2::encode::Encode for CGRect {
    const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Struct(
        "CGRect",
        &[
            objc2::encode::Encoding::Struct(
                "CGPoint",
                &[
                    objc2::encode::Encoding::Double,
                    objc2::encode::Encoding::Double,
                ],
            ),
            objc2::encode::Encoding::Struct(
                "CGSize",
                &[
                    objc2::encode::Encoding::Double,
                    objc2::encode::Encoding::Double,
                ],
            ),
        ],
    );
}

/// Core Graphics' own drawing context.
#[repr(C)]
struct CGContext {
    _private: [u8; 0],
}

// SAFETY: the name AppKit's methods use for a pointer to it.
unsafe impl objc2::encode::RefEncode for CGContext {
    const ENCODING_REF: objc2::encode::Encoding =
        objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("CGContext", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut CGContext;
    fn CGContextRelease(context: *mut CGContext);
    fn CGDataProviderCreateWithData(
        info: *mut c_void,
        data: *const c_void,
        size: usize,
        release: *const c_void,
    ) -> *mut c_void;
    fn CGDataProviderRelease(provider: *mut c_void);
    fn CGFontCreateWithDataProvider(provider: *mut c_void) -> *mut c_void;
    fn CGFontRelease(font: *mut c_void);
}

#[link(name = "CoreText", kind = "framework")]
extern "C" {
    fn CTFontManagerRegisterGraphicsFont(font: *mut c_void, error: *mut *mut c_void) -> bool;
}

/// The appearance of the app before it has a window.
fn system_appearance() -> WindowAppearance {
    // SAFETY: documented properties of the shared application, on the main
    // thread.
    let name: Option<Retained<objc2_foundation::NSString>> = unsafe {
        let app: *const AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let appearance: *const AnyObject = msg_send![app, effectiveAppearance];
        msg_send![appearance, name]
    };
    match name {
        Some(name) if name.to_string().contains("Dark") => WindowAppearance::Dark,
        _ => WindowAppearance::Light,
    }
}

/// Displays from the main one's top-left, the main one first.
pub(crate) fn displays() -> Vec<Bounds<Pixels>> {
    let mut ids = [0u32; 16];
    let mut count = 0;
    // SAFETY: room for as many displays as the first argument says.
    unsafe {
        CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count);
        ids[..count as usize]
            .iter()
            .map(|id| {
                let r = CGDisplayBounds(*id);
                Bounds {
                    origin: point(px(r.x as f32), px(r.y as f32)),
                    size: size(px(r.width as f32), px(r.height as f32)),
                }
            })
            .collect()
    }
}

/// Make fonts available to this process, under the names in them.
pub(crate) fn register_fonts(fonts: &[Cow<'static, [u8]>]) -> anyhow::Result<()> {
    for font in fonts {
        let Cow::Borrowed(bytes) = font else {
            anyhow::bail!("only fonts built into the app can be registered");
        };
        // SAFETY: the bytes live as long as the process, so nothing has to
        // free them, and each object made here is released once.
        let registered = unsafe {
            let provider = CGDataProviderCreateWithData(
                std::ptr::null_mut(),
                bytes.as_ptr().cast(),
                bytes.len(),
                std::ptr::null(),
            );
            let font = CGFontCreateWithDataProvider(provider);
            CGDataProviderRelease(provider);
            if font.is_null() {
                false
            } else {
                let done = CTFontManagerRegisterGraphicsFont(font, std::ptr::null_mut());
                CGFontRelease(font);
                done
            }
        };
        anyhow::ensure!(registered, "macOS rejected a bundled font");
    }
    Ok(())
}

thread_local! {
    static ICONS: RefCell<HashMap<(&'static str, u32), coffee::Pixels>> = RefCell::default();
}

/// An SVG as pixels, drawn by AppKit once per size.
fn icon(svg: &[u8], name: &'static str, side: f32, scale: f32) -> Option<coffee::Pixels> {
    let pixels = (side * scale).round().max(1.0) as u32;
    if let Some(drawn) = ICONS.with_borrow(|icons| icons.get(&(name, pixels)).cloned()) {
        return Some(drawn);
    }
    let bytes = rasterize(svg, pixels)?;
    let drawn = coffee::Pixels::new(pixels, pixels, pixels as f32 / side, bytes);
    ICONS.with_borrow_mut(|icons| icons.insert((name, pixels), drawn.clone()));
    Some(drawn)
}

/// `svg` in a square of `side` pixels, as premultiplied BGRA.
fn rasterize(svg: &[u8], side: u32) -> Option<Vec<u8>> {
    /// Alpha first, in the byte order of the machine: BGRA in memory.
    const PREMULTIPLIED_FIRST_LITTLE: u32 = 2 | (2 << 12);
    let side = side as usize;
    let mut bytes = vec![0u8; side * side * 4];
    // SAFETY: the context draws into `bytes`, which outlives it, and the rest
    // is AppKit drawing an image into a context on this thread.
    unsafe {
        let data: Retained<AnyObject> = msg_send![
            class!(NSData),
            dataWithBytes: svg.as_ptr().cast::<c_void>(),
            length: svg.len(),
        ];
        let image: *mut AnyObject = msg_send![class!(NSImage), alloc];
        let image: *mut AnyObject = msg_send![image, initWithData: &*data];
        let image: Retained<AnyObject> = Retained::from_raw(image)?;
        let space = CGColorSpaceCreateDeviceRGB();
        let context = CGBitmapContextCreate(
            bytes.as_mut_ptr().cast(),
            side,
            side,
            8,
            side * 4,
            space,
            PREMULTIPLIED_FIRST_LITTLE,
        );
        CGColorSpaceRelease(space);
        if context.is_null() {
            return None;
        }
        let graphics: Retained<AnyObject> = msg_send![
            class!(NSGraphicsContext),
            graphicsContextWithCGContext: context,
            flipped: false,
        ];
        let _: () = msg_send![class!(NSGraphicsContext), saveGraphicsState];
        let _: () = msg_send![class!(NSGraphicsContext), setCurrentContext: &*graphics];
        let all = CGRect {
            width: side as f64,
            height: side as f64,
            ..CGRect::default()
        };
        let _: () = msg_send![&*image, drawInRect: all];
        let _: () = msg_send![class!(NSGraphicsContext), restoreGraphicsState];
        CGContextRelease(context);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_svg_becomes_pixels_with_its_shape_in_the_alpha() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><rect x="0" y="0" width="12" height="24" fill="black"/></svg>"#;
        let pixels = rasterize(svg, 24).expect("AppKit reads SVG");
        let alpha = |x: usize, y: usize| pixels[(y * 24 + x) * 4 + 3];
        assert_eq!((alpha(3, 12), alpha(20, 12)), (255, 0));
    }

    #[test]
    fn relative_offsets_work_from_either_side() {
        assert_eq!(nudge(Some(2.0), None), 2.0);
        assert_eq!(nudge(None, Some(2.0)), -2.0);
        assert_eq!(nudge(None, None), 0.0);
    }

    #[test]
    fn the_main_display_comes_first() {
        let displays = displays();
        if let Some(main) = displays.first() {
            assert_eq!(main.origin, point(px(0.0), px(0.0)));
        }
    }
}
