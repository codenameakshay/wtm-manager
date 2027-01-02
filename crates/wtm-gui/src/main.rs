//! `wtm-gui` — the wtm desktop app.
//!
//! This binary is what lives inside `WTM.app`. It is deliberately separate
//! from the `wtm` CLI binary: the CLI stays small and starts instantly, while
//! everything gpui pulls in (Metal, CoreText, a font stack) is confined to
//! this crate.
//!
//! Launch context: a path argument, or a folder macOS sends (`open -a WTM.app
//! <folder>`), names the repository to open. Without one the app falls back to
//! the current directory's repository, then to `prefs.last_repo`. There is one
//! window: every later launch goes to [`show_window`], which brings it to the
//! front or opens it again.
//!
//! This file also owns the keyboard-shortcut table (`key_bindings!` below)
//! and the startup wiring for persisted preferences: loading them before the
//! window opens, restoring the window frame and appearance they name, and
//! saving them back on the "meaningful change" triggers named in
//! `crate::app::WtmApp` (sidebar/detail-panel toggle, repo switch) plus
//! window close, handled here via `on_window_should_close`.

// A release build on Windows is a GUI app: no console window opens beside it.
// Debug builds keep the console so `cargo run` output stays visible.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

// One name for both engines, so the rest of the app does not say which draws
// it. See `wtm-coffee` for how the Mac one works.
#[cfg(coffee)]
extern crate wtm_coffee as gpui;

mod app;
mod assets;
mod context_menu;
mod data;
mod detail_panel;
mod dialogs;
mod diff_view;
mod editors;
mod file_browser;
#[cfg(all(target_os = "macos", not(coffee)))]
mod macos_focus;
mod menus;
mod motion;
mod palette;
mod prefs;
mod run_panel;
mod settings;
#[cfg(any(test, not(target_os = "macos")))]
mod single_instance;
#[cfg_attr(coffee, path = "text_input_coffee.rs")]
mod text_input;
mod theme;
mod ui;
mod watcher;
mod window_frame;
mod worktree_list;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    point, px, size, App, AsyncApp, Bounds, Context, Global, KeyBinding, Pixels, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowOptions,
};
// Only the client-side-decoration request below (`request_decorations`) uses
// this. macOS makes no such request, and Windows has no client-side
// decorations at all, so the import would be dead on both.
#[cfg(all(unix, not(target_os = "macos")))]
use gpui::WindowDecorations;

use app::WtmApp;
use assets::Assets;
use prefs::WindowFrame;

/// One macro invocation per keyboard shortcut this app registers: the
/// keystroke (gpui syntax), the action it triggers, the key context (`None`
/// for a window-global binding), a display glyph, and a human label.
///
/// Each entry is written exactly once. The macro expands it into both
/// `registered_key_bindings` — the real `Vec<KeyBinding>` `cx.bind_keys`
/// installs below — and `REGISTERED_BINDINGS`, the metadata the settings
/// sheet's "Keyboard Shortcuts" list reads (see `crate::settings`). Because
/// both come from the same list, the display can never silently drift from
/// what is actually bound the way two hand-maintained lists could.
macro_rules! key_bindings {
    ($( $keys:literal, $action:expr, $ctx:expr, $display:literal, $label:literal );* $(;)?) => {
        /// The real bindings, built fresh each call (gpui `Action`s are
        /// cheap unit structs) rather than cached, since `cx.bind_keys` only
        /// ever needs this once at startup.
        pub(crate) fn registered_key_bindings() -> Vec<KeyBinding> {
            vec![$( ui::key_binding($keys, $action, $ctx) ),*]
        }

        /// Display mirror of `registered_key_bindings`; see the macro doc
        /// above for why these cannot drift apart.
        pub(crate) const REGISTERED_BINDINGS: &[settings::ShortcutMeta] = &[
            $(
                settings::ShortcutMeta {
                    display: $display,
                    label: $label,
                }
            ),*
        ];
    };
}

key_bindings! {
    "cmd-q", menus::Quit, None, "⌘Q", "Quit";
    "cmd-r", app::Reload, Some("WtmApp"), "⌘R", "Reload";
    "cmd-shift-f", app::FetchRemote, Some("WtmApp"), "⌘⇧F", "Fetch";
    "enter", app::OpenSelected, Some("WtmApp"), "⏎", "Open in Editor";
    "down", app::SelectNext, Some("WtmApp"), "↓", "Select Next";
    "up", app::SelectPrev, Some("WtmApp"), "↑", "Select Previous";
    "cmd-b", app::ToggleSidebar, Some("WtmApp"), "⌘B", "Toggle Sidebar";
    "cmd-n", app::NewWorktree, Some("WtmApp"), "⌘N", "New Worktree";
    "cmd-backspace", app::RemoveSelected, Some("WtmApp"), "⌘⌫", "Remove Worktree";
    "delete", app::RemoveSelected, Some("WtmApp"), "⌦", "Remove Worktree";
    "cmd-shift-p", app::PruneRepo, Some("WtmApp"), "⌘⇧P", "Prune Worktrees";
    "cmd-c", app::CopyPath, Some("WtmApp"), "⌘C", "Copy Path";
    "cmd-shift-t", app::OpenInTerminal, Some("WtmApp"), "⌘⇧T", "Open in Terminal";
    "cmd-shift-r", app::RevealInFinder, Some("WtmApp"), "⌘⇧R", "Reveal in Finder";
    "escape", app::CloseDialog, Some("WtmApp"), "⎋", "Close Dialog or Menu";
    "cmd-i", app::ToggleDetailPanel, Some("WtmApp"), "⌘I", "Toggle Detail Panel";
    "cmd-1", app::ShowDetailsTab, Some("WtmApp"), "⌘1", "Detail Panel: Details Tab";
    "cmd-2", app::ShowFilesTab, Some("WtmApp"), "⌘2", "Detail Panel: Files Tab";
    "cmd-3", app::ShowChangesTab, Some("WtmApp"), "⌘3", "Detail Panel: Changes Tab";
    "cmd-,", app::OpenSettings, Some("WtmApp"), "⌘,", "Settings";
    "cmd-k", app::OpenPalette, Some("WtmApp"), "⌘K", "Command Palette";
    "cmd-f", app::FocusFilter, Some("WtmApp"), "⌘F", "Filter Worktrees";
    "cmd-shift-o", app::AddRepository, Some("WtmApp"), "⌘⇧O", "Add Repository";
    "cmd-e", app::RunCommand, Some("WtmApp"), "⌘E", "Run Command";
    // gpui-0.2.2 ships the tab-stop machinery (`Window::focus_next`/
    // `focus_prev`, `elements/div.rs`'s `tab_stop`/`tab_index`/
    // `tab_group`) but binds no key to it (verified: no default keymap
    // anywhere in the vendored source) — these two entries are what make
    // Tab/Shift-Tab actually move focus. See `app::FocusNext`'s doc.
    "tab", app::FocusNext, Some("WtmApp"), "⇥", "Focus Next Control";
    "shift-tab", app::FocusPrev, Some("WtmApp"), "⇧⇥", "Focus Previous Control";
    "shift-f10", app::ShowContextMenu, Some("WtmApp"), "⇧F10", "Show Context Menu";
}

/// The default window size and position, used when no saved frame exists or
/// the saved one fails to land on a connected display.
///
/// `pub(crate)`, not private: `app::layout::MIN_CONTENT_COLUMN` derives the
/// width-adaptation breakpoints from `DEFAULT_WINDOW_SIZE.0` directly
/// rather than repeating `1180.0` as a second, independently-typed literal
/// that could silently drift from this one.
pub(crate) const DEFAULT_WINDOW_SIZE: (f32, f32) = (1180.0, 760.0);

/// The titlebar `WindowOptions` asks for, per platform.
///
/// macOS: unchanged from before Linux support existed — a transparent
/// native titlebar with the traffic lights inset into the app's own
/// title-bar strip (see `app::chrome::render_titlebar`).
#[cfg(target_os = "macos")]
fn titlebar_options() -> TitlebarOptions {
    TitlebarOptions {
        title: Some("wtm".into()),
        appears_transparent: true,
        traffic_light_position: Some(point(px(16.0), px(17.0))),
    }
}

/// Linux and Windows: `appears_transparent` and `traffic_light_position` are
/// both documented as macOS-only concepts in gpui's own `TitlebarOptions` (the
/// former's doc comment points here, at `WindowOptions::window_decorations`,
/// for what to use on Linux instead — see `request_decorations` below).
/// `title` still does something real here though: X11's backend uses it to
/// set `WM_NAME` (the taskbar/alt-tab label) regardless of who ends up
/// drawing the frame around the window.
///
/// Windows: `appears_transparent: false` gives the native frame, with the
/// standard caption buttons, dragging, resizing and snap. The app's own strip
/// sits below it as a toolbar, without window controls, as on Linux when the
/// window manager draws the frame.
#[cfg(not(target_os = "macos"))]
fn titlebar_options() -> TitlebarOptions {
    TitlebarOptions {
        title: Some("wtm".into()),
        appears_transparent: false,
        traffic_light_position: None,
    }
}

/// The window background `WindowOptions` asks for, per platform.
///
/// macOS: unchanged — vibrancy behind the (mostly-opaque) sidebar tint, as
/// `theme::Theme::sidebar`'s own doc explains.
#[cfg(target_os = "macos")]
const WINDOW_BACKGROUND: WindowBackgroundAppearance = WindowBackgroundAppearance::Blurred;

/// Linux has no vibrancy equivalent, so `Blurred` is not an option — but
/// the choice between the two backgrounds gpui *does* support here is not
/// as simple as picking `Opaque` and moving on:
///
/// `window_frame::wrap` draws rounded corners under client-side
/// decorations, with a shadow cast into the margin outside them. An opaque
/// window background is a full, literal rectangle at the platform level —
/// window managers do not know or care that our own content stops short of
/// the corners with rounded edges, so the four corners outside the rounded
/// rect (and the whole shadow margin) would still be *opaque*, painted in
/// whatever the platform's default backing color is. That reads as a solid
/// square block sitting behind the rounded card, not a floating window with
/// a soft shadow. Only `Transparent` lets those pixels genuinely composite
/// with the desktop, which is what makes the rounded corners and the shadow
/// look like a window rather than a screenshot of one.
///
/// This costs nothing when the compositor instead draws server-side
/// decorations (`Decorations::Server`): `window_frame::wrap` is a no-op in
/// that case, our own content fills the window edge-to-edge exactly as it
/// would under `Opaque`, and a transparent background with 100%-opaque
/// content on top is visually identical to an opaque one. The one real
/// tradeoff is compositor dependence — on an X11 session with no compositor
/// running at all, a `Transparent` window can render incorrectly (this is a
/// limitation shared by every app that draws rounded, shadowed client-side
/// decorations, not specific to wtm); compositor-less X11 is rare enough
/// today that this is judged worth it for the common case.
#[cfg(all(unix, not(target_os = "macos")))]
const WINDOW_BACKGROUND: WindowBackgroundAppearance = WindowBackgroundAppearance::Transparent;

/// Windows draws a native rectangular frame and no client-side rounded
/// corners, so nothing needs to show through the window's edges. Opaque
/// is also the one choice that never depends on DWM composition settings.
#[cfg(windows)]
const WINDOW_BACKGROUND: WindowBackgroundAppearance = WindowBackgroundAppearance::Opaque;

/// Convert a persisted [`WindowFrame`] into gpui's `Bounds<Pixels>`.
fn window_frame_bounds(frame: &WindowFrame) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(frame.x), px(frame.y)),
        size: size(px(frame.width), px(frame.height)),
    }
}

/// Whether `frame` overlaps at least one display in `display_bounds`. A
/// window frame saved while on a monitor that has since been unplugged (or
/// on a display arrangement that doesn't exist anymore) would otherwise reopen
/// entirely off-screen — a position no mouse or keyboard shortcut can reach
/// back from — so a frame with zero overlap on every currently connected
/// display is rejected in favor of the centered default.
///
/// Pure and independent of gpui's real `PlatformDisplay` (nothing outside a
/// running `App` can construct one), so this is testable directly against
/// synthetic display bounds.
fn frame_is_reachable(frame: &WindowFrame, display_bounds: &[Bounds<Pixels>]) -> bool {
    if frame.width <= 0.0 || frame.height <= 0.0 {
        return false;
    }
    let frame_bounds = window_frame_bounds(frame);
    display_bounds.iter().any(|d| d.intersects(&frame_bounds))
}

/// Snapshot `app`'s live preferences, stamp in `window`'s current frame, and
/// persist. Shared by every way a window goes away: the red button, Close
/// Window, and quitting.
pub(crate) fn save_prefs_with_window_frame(app: &WtmApp, window: &Window) {
    let mut prefs = app.prefs_snapshot();
    let bounds = window.window_bounds().get_bounds();
    prefs.window = Some(WindowFrame {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
    });
    if let Err(e) = app::save_prefs_sync(&prefs) {
        eprintln!("wtm: could not save preferences: {e}");
    }
}

/// Folders macOS asked the app to open. A launch with a folder delivers it
/// before gpui has an `App` to open a window in, so it waits here.
#[derive(Default)]
struct OpenRequests {
    waiting: Vec<PathBuf>,
    app: Option<AsyncApp>,
}

impl OpenRequests {
    fn receive(&mut self, urls: &[String]) {
        let folders = folders_from_urls(urls);
        if folders.is_empty() {
            return;
        }
        match &self.app {
            Some(cx) => cx
                .spawn(async move |cx| cx.update(|cx| show_window(folders, cx)))
                .detach(),
            None => self.waiting.extend(folders),
        }
    }
}

fn folders_from_urls(urls: &[String]) -> Vec<PathBuf> {
    urls.iter()
        .filter_map(|url| url::Url::parse(url).ok()?.to_file_path().ok())
        .collect()
}

/// The folder this launch is about: the path argument, or the repository
/// around the current directory.
fn launch_folder() -> Option<PathBuf> {
    match std::env::args_os().nth(1) {
        Some(path) => std::path::absolute(path).ok(),
        None => wtm::repo::discover(None).ok().map(|repo| repo.main_root),
    }
}

fn main_window(cx: &App) -> Option<WindowHandle<WtmApp>> {
    cx.windows()
        .into_iter()
        .find_map(|window| window.downcast::<WtmApp>())
}

/// Bring the window to the front, opening it again if it was closed, and open
/// `folders` in it.
pub(crate) fn show_window(folders: Vec<PathBuf>, cx: &mut App) {
    if cx.has_global::<Quitting>() {
        return;
    }
    cx.activate(true);
    if main_window(cx).is_none() && !cx.has_global::<OpeningWindow>() {
        open_window(folders, cx);
        return;
    }
    update_window(cx, |app, window, cx| {
        window.activate_window();
        if !folders.is_empty() {
            app.open_folders(folders, window, cx);
        }
    });
}

type WindowUpdate = Box<dyn FnOnce(&mut WtmApp, &mut Window, &mut Context<WtmApp>)>;

/// Set while the window opens, which gpui finishes on a later turn. Holds the
/// menu actions and folders that arrive in between.
#[derive(Default)]
struct OpeningWindow(Vec<WindowUpdate>);

impl Global for OpeningWindow {}

/// Set once the app begins shutting down, so late folder requests do not open
/// a new window and a cancelled `open_window` does not log an error.
struct Quitting;

impl Global for Quitting {}

fn take_opening_window(cx: &mut App) -> Vec<WindowUpdate> {
    if cx.has_global::<OpeningWindow>() {
        cx.remove_global::<OpeningWindow>().0
    } else {
        Vec::new()
    }
}

fn handle_open_window_error(err: anyhow::Error, cx: &mut App) {
    take_opening_window(cx);
    if !cx.has_global::<Quitting>() {
        eprintln!("wtm: could not open the window: {err:#}");
        cx.quit();
    }
}

/// Run `f` on the window, or as soon as it has opened.
fn update_window(
    cx: &mut App,
    f: impl FnOnce(&mut WtmApp, &mut Window, &mut Context<WtmApp>) + 'static,
) {
    if let Some(window) = main_window(cx) {
        window.update(cx, f).ok();
    } else if cx.has_global::<OpeningWindow>() {
        cx.global_mut::<OpeningWindow>().0.push(Box::new(f));
    }
}

/// Run `f` on the window, showing it first. Deferred, because a menu action
/// is dispatched while the window is already being updated.
pub(crate) fn with_window(
    cx: &mut App,
    f: impl FnOnce(&mut WtmApp, &mut Window, &mut Context<WtmApp>) + 'static,
) {
    cx.defer(move |cx| {
        show_window(Vec::new(), cx);
        update_window(cx, f);
    });
}

fn main() {
    // This process may be the one the login shell runs to report its
    // environment, not the app.
    if wtm::shell_env::print_if_requested() {
        return;
    }
    let folder = launch_folder();

    #[cfg(not(target_os = "macos"))]
    let later_launches = match wtm::config::global_config_dir() {
        Some(dir) if single_instance::hand_over(&dir, folder.as_slice()) => return,
        Some(dir) => LaterLaunches::listen(dir),
        None => None,
    };

    wtm::shell_env::load_in_background();

    let requests = Rc::new(RefCell::new(OpenRequests::default()));
    #[cfg(coffee)]
    use gpui::application;
    #[cfg(not(coffee))]
    use gpui_platform::application;
    let application = application().with_assets(Assets);
    application.on_open_urls({
        let requests = requests.clone();
        move |urls| requests.borrow_mut().receive(&urls)
    });
    application.on_reopen({
        let requests = requests.clone();
        move |cx| {
            // `applicationShouldHandleReopen:` can run outside `App::update`,
            // and must never open a window before startup has initialized the
            // theme and menus.
            if requests.borrow().app.is_some() {
                cx.spawn(async move |cx| {
                    cx.update(|cx| show_window(Vec::new(), cx));
                })
                .detach();
            }
        }
    });
    application.run(move |cx: &mut App| {
        #[cfg(all(target_os = "macos", not(coffee)))]
        macos_focus::install();
        #[cfg(not(target_os = "macos"))]
        let mut later_launches = later_launches;
        #[cfg(not(target_os = "macos"))]
        if let Some(later_launches) = &mut later_launches {
            if later_launches.gave_way(folder.as_slice()) {
                // Nothing is open yet, and gpui ignores a quit requested
                // before its event loop runs.
                std::process::exit(0);
            }
        }

        // Register the bundled Geist/Geist Mono faces before anything
        // paints. Failure is non-fatal (see `assets::register_fonts`) —
        // this is best-effort, not a gate on startup.
        assets::register_fonts(cx);
        theme::init(cx);
        cx.bind_keys(registered_key_bindings());
        menus::init(cx);

        cx.on_app_quit(|cx| {
            cx.set_global(Quitting);
            take_opening_window(cx);
            if let Some(window) = main_window(cx) {
                let _ = window.update(cx, |app, window, _| {
                    save_prefs_with_window_frame(app, window)
                });
            }
            std::future::ready(())
        })
        .detach();

        #[cfg(not(target_os = "macos"))]
        if let Some(later_launches) = later_launches {
            later_launches.show(cx);
        }

        requests.borrow_mut().app = Some(cx.to_async());
        let mut folders = std::mem::take(&mut requests.borrow_mut().waiting);
        if folders.is_empty() {
            folders.extend(folder);
        }
        show_window(folders, cx);
    });
}

/// Launches after this one. Listening starts before gpui does, so a second
/// launch right behind the first waits here instead of opening its own window.
#[cfg(not(target_os = "macos"))]
struct LaterLaunches {
    config_dir: PathBuf,
    token: String,
    folders: futures::channel::mpsc::UnboundedReceiver<Vec<PathBuf>>,
}

#[cfg(not(target_os = "macos"))]
impl LaterLaunches {
    fn listen(config_dir: PathBuf) -> Option<Self> {
        let (tx, folders) = futures::channel::mpsc::unbounded();
        let listening = single_instance::listen(&config_dir, move |folders| {
            let _ = tx.unbounded_send(folders);
        });
        match listening {
            Ok(token) => Some(Self {
                config_dir,
                token,
                folders,
            }),
            Err(e) => {
                eprintln!("wtm: a second launch will open a second window: {e}");
                None
            }
        }
    }

    /// When another process started at the same moment and announced itself
    /// after this one, hand it `folders` and those of the launches that came
    /// here, so only its window opens.
    fn gave_way(&mut self, folders: &[PathBuf]) -> bool {
        use futures::{FutureExt, StreamExt};

        if !single_instance::replaced(&self.config_dir, &self.token)
            || !single_instance::hand_over(&self.config_dir, folders)
        {
            return false;
        }
        while let Some(Some(folders)) = self.folders.next().now_or_never() {
            single_instance::hand_over(&self.config_dir, &folders);
        }
        true
    }

    /// Show the window for each launch, and stop announcing it on quit.
    fn show(self, cx: &mut App) {
        use futures::StreamExt;

        let Self {
            config_dir,
            token,
            mut folders,
        } = self;
        cx.spawn(async move |cx| {
            while let Some(folders) = folders.next().await {
                cx.update(|cx| show_window(folders, cx));
            }
        })
        .detach();
        cx.on_app_quit(move |_| {
            single_instance::stop(&config_dir, &token);
            std::future::ready(())
        })
        .detach();
    }
}

/// Open the app's window on the repository in `folders`, or else on the one
/// that was open last.
fn open_window(folders: Vec<PathBuf>, cx: &mut App) {
    let prefs = prefs::load();
    match prefs.appearance {
        prefs::Appearance::System => theme::refresh(cx.window_appearance(), cx),
        prefs::Appearance::Light => theme::refresh(gpui::WindowAppearance::Light, cx),
        prefs::Appearance::Dark => theme::refresh(gpui::WindowAppearance::Dark, cx),
    }
    motion::set_reduced(cx, prefs.reduce_motion);

    // Resolve the repository before opening the window, so the first frame
    // already has its worktrees (see `WtmApp::seed_initial_rows`).
    let requested = match folders.as_slice() {
        [folder] if folder.join(".git").exists() => data::open_repo(folder).ok(),
        _ => None,
    };
    let unresolved = if requested.is_some() {
        Vec::new()
    } else {
        folders
    };
    let initial = requested.or_else(|| data::open_repo(prefs.last_repo.as_deref()?).ok());

    let display_bounds: Vec<Bounds<Pixels>> = cx.displays().iter().map(|d| d.bounds()).collect();
    let default_bounds = Bounds::centered(
        None,
        size(px(DEFAULT_WINDOW_SIZE.0), px(DEFAULT_WINDOW_SIZE.1)),
        cx,
    );
    let bounds = prefs
        .window
        .as_ref()
        .filter(|frame| frame_is_reachable(frame, &display_bounds))
        .map(window_frame_bounds)
        .unwrap_or(default_bounds);

    // GPUI has more options than `wtm-coffee`, where these are all of them.
    #[cfg_attr(coffee, allow(clippy::needless_update))]
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        // The app draws its own title bar so the sidebar can run to
        // the top of the window; macOS still owns the traffic lights,
        // which are inset to sit inside that strip. On Linux, this
        // titlebar has no OS-drawn buttons at all — see
        // `titlebar_options` and `app::chrome::render_titlebar`.
        titlebar: Some(titlebar_options()),
        window_background: WINDOW_BACKGROUND,
        window_min_size: Some(size(px(820.), px(520.))),
        app_id: Some("dev.wtm.app".to_string()),
        ..Default::default()
    };

    cx.set_global(OpeningWindow::default());
    let opening = cx.open_window(options, |window, cx| {
        let view = cx.new(|cx| WtmApp::new(initial, prefs, window, cx));
        view.update(cx, |app, cx| app.report_shell_env(cx));

        // Ask the compositor to let the app draw its own frame
        // (a title bar with no OS buttons, and — when granted —
        // `window_frame::wrap`'s rounded corners) instead of a
        // server-side one, so Linux gets the same custom-chrome
        // look macOS already has rather than a second, native title
        // bar sitting above this one. A no-op on macOS (there is no
        // Linux compositor to ask), and not guaranteed even here: a
        // window manager without client-decoration support silently
        // keeps `Decorations::Server` regardless of this request —
        // `window_frame::wrap` and `render_titlebar` both read the
        // real answer back from `window.window_decorations()` every
        // frame rather than assuming this call was honored.
        #[cfg(all(unix, not(target_os = "macos")))]
        window.request_decorations(WindowDecorations::Client);

        // Ask the platform to bring this window to the foreground
        // and make it key. This matters beyond the obvious UX
        // reason: gpui's macOS backend only (re)starts the
        // `CVDisplayLink` that drives repaints when Cocoa reports a
        // window occlusion/visibility change (or a screen change) —
        // `cx.notify()`/`window.refresh()` only mark state dirty,
        // they never themselves ask the platform for a frame. A
        // window that never becomes key can be left showing nothing
        // but the one frame painted synchronously during window
        // setup, forever, until something (a click) changes its
        // occlusion state. `activate_window` is the correct thing to
        // ask for here, but it is not a guaranteed fix on its own:
        // in at least one observed automated session the OS refused
        // to hand over focus at all, so this call did nothing. The
        // real mitigation for that failure mode is making sure the
        // *synchronous* first frame already has real content — see
        // `WtmApp::seed_initial_rows`.
        window.activate_window();

        // Keep the palette in step with the system appearance while
        // the app is open — but only when the user hasn't forced a
        // Light/Dark preference; overriding unconditionally here
        // would silently discard that preference the next time the
        // OS appearance changes.
        window
            .observe_window_appearance({
                let view = view.downgrade();
                move |window, cx| {
                    if view
                        .upgrade()
                        .is_some_and(|app| app.read(cx).follows_system_appearance())
                    {
                        theme::refresh(window.appearance(), cx);
                    }
                }
            })
            .detach();

        // Both callbacks here hold the view weakly: the window owns them, so a
        // strong handle would keep a closed window's state alive.
        //
        // Everything else in the preferences is saved as it changes; the
        // window's position is saved when the window goes away. Quitting
        // never asks a window whether it should close, so `main` saves it
        // there too.
        window.on_window_should_close(cx, {
            let view = view.downgrade();
            move |window, cx| {
                if let Some(app) = view.upgrade() {
                    save_prefs_with_window_frame(app.read(cx), window);
                }
                true
            }
        });

        let waiting = take_opening_window(cx);
        view.update(cx, |app, cx| {
            if !unresolved.is_empty() {
                app.open_folders(unresolved, window, cx);
            }
            for update in waiting {
                update(app, window, cx);
            }
        });

        view
    });
    cx.spawn(async move |cx| {
        let opened = opening.await;
        #[cfg(all(target_os = "macos", not(coffee)))]
        if opened.is_ok() {
            macos_focus::window_opened();
        }
        if let Err(e) = opened {
            cx.update(|cx| handle_open_window_error(e, cx));
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    fn frame(x: f32, y: f32, w: f32, h: f32) -> WindowFrame {
        WindowFrame {
            x,
            y,
            width: w,
            height: h,
        }
    }

    #[test]
    fn frame_fully_on_a_display_is_reachable() {
        let displays = [display(0.0, 0.0, 1920.0, 1080.0)];
        assert!(frame_is_reachable(
            &frame(100.0, 100.0, 800.0, 600.0),
            &displays
        ));
    }

    #[test]
    fn frame_off_every_display_is_rejected() {
        // A frame from a since-unplugged second monitor to the right of a
        // single remaining 1920-wide display.
        let displays = [display(0.0, 0.0, 1920.0, 1080.0)];
        assert!(!frame_is_reachable(
            &frame(2500.0, 100.0, 800.0, 600.0),
            &displays
        ));
    }

    #[test]
    fn frame_partially_overlapping_a_display_is_reachable() {
        // A sliver of titlebar overlap is enough to drag the window back.
        let displays = [display(0.0, 0.0, 1920.0, 1080.0)];
        assert!(frame_is_reachable(
            &frame(1900.0, 100.0, 800.0, 600.0),
            &displays
        ));
    }

    #[test]
    fn frame_reachable_on_a_secondary_display() {
        let displays = [
            display(0.0, 0.0, 1920.0, 1080.0),
            display(1920.0, 0.0, 1920.0, 1080.0),
        ];
        assert!(frame_is_reachable(
            &frame(2200.0, 200.0, 800.0, 600.0),
            &displays
        ));
    }

    #[test]
    fn zero_sized_frame_is_rejected_even_if_positioned_on_a_display() {
        let displays = [display(0.0, 0.0, 1920.0, 1080.0)];
        assert!(!frame_is_reachable(
            &frame(100.0, 100.0, 0.0, 0.0),
            &displays
        ));
    }

    #[test]
    fn no_displays_means_nothing_is_reachable() {
        assert!(!frame_is_reachable(&frame(0.0, 0.0, 800.0, 600.0), &[]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn open_requests_buffers_file_urls_before_launch_and_ignores_others() {
        let mut requests = OpenRequests::default();
        requests.receive(&[
            "file:///tmp/my%20project".to_string(),
            "https://example.com/ignored".to_string(),
            "not a url".to_string(),
        ]);
        assert_eq!(requests.waiting, vec![PathBuf::from("/tmp/my project")]);
    }

    #[gpui::test]
    fn open_window_error_clears_opening_window(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(OpeningWindow::default());
            cx.set_global(Quitting);
            handle_open_window_error(anyhow::anyhow!("app is quitting"), cx);
            assert!(!cx.has_global::<OpeningWindow>());
        });
    }

    #[gpui::test]
    fn show_window_does_nothing_while_quitting(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            theme::init(cx);
            cx.set_global(Quitting);
            show_window(Vec::new(), cx);
            assert!(!cx.has_global::<OpeningWindow>());
        });
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
    }
}
