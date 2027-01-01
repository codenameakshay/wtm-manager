//! The app's state: entities and the events between them.
//!
//! An `App` is borrowed for the length of one callback. What the callback asks
//! for (redraw, tell subscribers, run later) waits in `effects` until the
//! outermost `update` ends, so no callback runs inside another one's borrow.

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context as TaskContext, Waker};

use crate::backend::Op;
use crate::executor::{oneshot, BackgroundExecutor, ForegroundExecutor, Receiver, Task};
use crate::geometry::{Bounds, Pixels};
use crate::input::{Action, KeyBinding, Keymap, Keystroke};
use crate::window::{AnyWindowHandle, FocusHandle, Window, WindowHandle, WindowOptions};
use crate::{AnyView, Render, SharedString};

pub(crate) type AppCell = RefCell<App>;

// ---------------------------------------------------------------------------
// Entities
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityId(u64);

impl EntityId {
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

/// Counts handles. The last one to go queues the entity for release.
struct Handle {
    id: EntityId,
    dropped: Rc<RefCell<Vec<EntityId>>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.dropped.borrow_mut().push(self.id);
    }
}

#[derive(Default)]
struct Entities {
    /// `None` while an update has the value.
    values: HashMap<EntityId, Option<Box<dyn Any>>>,
    handles: HashMap<EntityId, Weak<Handle>>,
    dropped: Rc<RefCell<Vec<EntityId>>>,
    next: u64,
}

/// State the app owns, kept alive by its handles.
pub struct Entity<T> {
    handle: Rc<Handle>,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for Entity<T> {
    fn clone(&self) -> Self {
        Entity {
            handle: self.handle.clone(),
            marker: PhantomData,
        }
    }
}

impl<T> PartialEq for Entity<T> {
    fn eq(&self, other: &Self) -> bool {
        self.handle.id == other.handle.id
    }
}

impl<T: 'static> Entity<T> {
    pub fn entity_id(&self) -> EntityId {
        self.handle.id
    }

    pub fn downgrade(&self) -> WeakEntity<T> {
        WeakEntity {
            id: self.handle.id,
            handle: Rc::downgrade(&self.handle),
            marker: PhantomData,
        }
    }

    pub fn read<'a>(&self, cx: &'a App) -> &'a T {
        cx.entities
            .values
            .get(&self.handle.id)
            .and_then(Option::as_ref)
            .and_then(|value| value.downcast_ref())
            .unwrap_or_else(|| {
                panic!(
                    "cannot read {} while it is being updated",
                    std::any::type_name::<T>()
                )
            })
    }

    pub fn read_with<R>(&self, cx: &impl AppContext, f: impl FnOnce(&T, &App) -> R) -> R {
        cx.read_app(|cx| f(self.read(cx), cx))
    }

    pub fn update<R>(
        &self,
        cx: &mut impl AppContext,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        cx.update_app(|cx| {
            let id = self.handle.id;
            let mut value = cx
                .entities
                .values
                .get_mut(&id)
                .and_then(Option::take)
                .unwrap_or_else(|| {
                    panic!(
                        "cannot update {} while it is being updated",
                        std::any::type_name::<T>()
                    )
                });
            let this = value.downcast_mut().expect("the handle knows its type");
            let result = f(this, &mut Context::new(cx, self.downgrade()));
            cx.entities.values.insert(id, Some(value));
            result
        })
    }

    /// Update it together with the window `cx` is about.
    pub fn update_in<R>(
        &self,
        cx: &mut impl WindowContext,
        f: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
    ) -> R {
        cx.update_window_app(|window, cx| self.update(cx, |this, cx| f(this, window, cx)))
            .expect("the window is open")
    }
}

pub struct WeakEntity<T> {
    id: EntityId,
    handle: Weak<Handle>,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for WeakEntity<T> {
    fn clone(&self) -> Self {
        WeakEntity {
            id: self.id,
            handle: self.handle.clone(),
            marker: PhantomData,
        }
    }
}

/// The entity or the window is gone.
#[derive(Debug)]
pub struct Released;

impl std::fmt::Display for Released {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the entity or window is gone")
    }
}

impl std::error::Error for Released {}

impl<T: 'static> WeakEntity<T> {
    pub fn upgrade(&self) -> Option<Entity<T>> {
        Some(Entity {
            handle: self.handle.upgrade()?,
            marker: PhantomData,
        })
    }

    pub fn update<R>(
        &self,
        cx: &mut impl AppContext,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> Result<R, Released> {
        Ok(self.upgrade().ok_or(Released)?.update(cx, f))
    }

    pub fn update_in<R>(
        &self,
        cx: &mut impl WindowContext,
        f: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
    ) -> Result<R, Released> {
        let entity = self.upgrade().ok_or(Released)?;
        cx.update_window_app(|window, cx| entity.update(cx, |this, cx| f(this, window, cx)))
    }
}

pub trait EventEmitter<E> {}

/// A value the whole app has one of.
pub trait Global: 'static {}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

/// Keeps a listener. Dropping it removes the listener.
#[must_use = "dropping a subscription ends it"]
pub struct Subscription(Option<Box<dyn FnOnce()>>);

impl Subscription {
    /// Keep the listener for as long as what it listens to.
    pub fn detach(mut self) {
        self.0 = None;
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(remove) = self.0.take() {
            remove();
        }
    }
}

type ListenerMap<F> = Rc<RefCell<BTreeMap<u64, Rc<F>>>>;

pub(crate) struct Listeners<F: ?Sized> {
    map: ListenerMap<F>,
    next: Cell<u64>,
}

impl<F: ?Sized> Default for Listeners<F> {
    fn default() -> Self {
        Listeners {
            map: Rc::default(),
            next: Cell::new(0),
        }
    }
}

impl<F: ?Sized + 'static> Listeners<F> {
    pub fn add(&self, listener: Rc<F>) -> Subscription {
        let id = self.next.get();
        self.next.set(id + 1);
        self.map.borrow_mut().insert(id, listener);
        let map = Rc::downgrade(&self.map);
        Subscription(Some(Box::new(move || {
            let removed = map.upgrade().and_then(|map| map.borrow_mut().remove(&id));
            drop(removed);
        })))
    }

    /// The listeners as they are now. Each is asked for just before it runs,
    /// so one that an earlier listener removed is left out.
    pub fn iter(&self) -> impl Iterator<Item = Rc<F>> + 'static {
        let map = self.map.clone();
        let ids: Vec<u64> = map.borrow().keys().copied().collect();
        ids.into_iter()
            .filter_map(move |id| map.borrow().get(&id).cloned())
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

enum Effect {
    Emit(EntityId, Box<dyn Any>),
    Defer(Box<dyn FnOnce(&mut App)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAppearance {
    Light,
    Dark,
    VibrantLight,
    VibrantDark,
}

pub trait AssetSource: 'static {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>>;
    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>>;
}

/// An asset source without assets.
impl AssetSource for () {
    fn load(&self, _path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(None)
    }
    fn list(&self, _path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardItem(String);

impl ClipboardItem {
    pub fn new_string(text: String) -> Self {
        ClipboardItem(text)
    }

    pub fn text(&self) -> Option<String> {
        Some(self.0.clone())
    }
}

pub struct Display(Bounds<Pixels>);

impl Display {
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0
    }
}

/// What a folder picker lets the user choose.
pub struct PathPromptOptions {
    pub files: bool,
    pub directories: bool,
    pub multiple: bool,
    pub prompt: Option<SharedString>,
}

type GlobalActionListener = Rc<dyn Fn(&dyn Any, &mut App)>;
type EventListeners = Listeners<dyn Fn(&dyn Any, &mut App)>;
type QuitFuture = Pin<Box<dyn Future<Output = ()>>>;
type QuitListeners = Listeners<dyn Fn(&mut App) -> QuitFuture>;

pub struct App {
    entities: Entities,
    pub(crate) windows: BTreeMap<u64, Option<Box<Window>>>,
    next_window: u64,
    globals: HashMap<TypeId, Box<dyn Any>>,
    effects: VecDeque<Effect>,
    updates: usize,
    event_listeners: HashMap<EntityId, EventListeners>,
    action_listeners: HashMap<TypeId, Vec<GlobalActionListener>>,
    quit_listeners: QuitListeners,
    keymap: Rc<RefCell<Keymap>>,
    pub(crate) propagate: bool,
    pub(crate) ops: Vec<Op>,
    pub(crate) menus: Vec<Menu>,
    pub(crate) appearance: WindowAppearance,
    pub(crate) assets: Rc<dyn AssetSource>,
    foreground: ForegroundExecutor,
    background: BackgroundExecutor,
    next_focus: Cell<u64>,
    this: Weak<AppCell>,
    /// Stands in for the clipboard in a test.
    test_clipboard: Option<Option<ClipboardItem>>,
}

impl App {
    pub(crate) fn new(assets: Rc<dyn AssetSource>, test: bool) -> Rc<AppCell> {
        let foreground = ForegroundExecutor::new(test);
        Rc::new_cyclic(|this| {
            RefCell::new(App {
                entities: Entities::default(),
                windows: BTreeMap::new(),
                next_window: 1,
                globals: HashMap::new(),
                effects: VecDeque::new(),
                updates: 0,
                event_listeners: HashMap::new(),
                action_listeners: HashMap::new(),
                quit_listeners: Listeners::default(),
                keymap: Rc::default(),
                propagate: true,
                ops: Vec::new(),
                menus: Vec::new(),
                appearance: WindowAppearance::Light,
                assets,
                background: foreground.background(),
                foreground,
                next_focus: Cell::new(1),
                this: this.clone(),
                test_clipboard: test.then_some(None),
            })
        })
    }

    /// Run `f`, then everything it caused.
    pub(crate) fn update<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R {
        self.updates += 1;
        let result = f(self);
        if self.updates == 1 {
            self.flush();
        }
        self.updates -= 1;
        result
    }

    fn flush(&mut self) {
        const MAX_DRAWS_PER_FLUSH: usize = 16;
        let mut draws = 0;
        loop {
            self.release_dropped();
            match self.effects.pop_front() {
                Some(Effect::Emit(entity, event)) => {
                    let listeners = self.event_listeners.get(&entity).map(Listeners::iter);
                    for listener in listeners.into_iter().flatten() {
                        listener(event.as_ref(), self);
                    }
                }
                Some(Effect::Defer(f)) => f(self),
                None => {
                    let dirty = (draws < MAX_DRAWS_PER_FLUSH).then(|| {
                        self.windows.iter().find_map(|(id, window)| {
                            window.as_ref().filter(|w| w.is_dirty()).map(|_| *id)
                        })
                    });
                    let Some(id) = dirty.flatten() else {
                        if self.entities.dropped.borrow().is_empty() {
                            return;
                        }
                        continue;
                    };
                    draws += 1;
                    self.update_window(id, |window, cx| window.draw(cx));
                }
            }
        }
    }

    fn release_dropped(&mut self) {
        loop {
            let dropped = std::mem::take(&mut *self.entities.dropped.borrow_mut());
            if dropped.is_empty() {
                return;
            }
            for id in dropped {
                self.entities.handles.remove(&id);
                self.event_listeners.remove(&id);
                let value = self.entities.values.remove(&id);
                // Its fields may hold the last handles of other entities.
                drop(value);
            }
        }
    }

    /// Lend the window out next to the app. `None` when it is closed or
    /// already lent.
    pub(crate) fn update_window<R>(
        &mut self,
        id: u64,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R> {
        self.update(|cx| {
            let mut window = cx.windows.get_mut(&id)?.take()?;
            let result = f(&mut window, cx);
            if window.removed {
                cx.windows.remove(&id);
                cx.ops.push(Op::CloseWindow(id));
            } else if let Some(slot) = cx.windows.get_mut(&id) {
                *slot = Some(window);
            }
            Some(result)
        })
    }

    pub fn spawn<R: 'static>(&self, f: impl AsyncFnOnce(&mut AsyncApp) -> R + 'static) -> Task<R> {
        let mut cx = self.to_async();
        self.foreground.spawn(async move { f(&mut cx).await })
    }

    pub fn background_executor(&self) -> &BackgroundExecutor {
        &self.background
    }

    pub(crate) fn foreground(&self) -> ForegroundExecutor {
        self.foreground.clone()
    }

    pub fn to_async(&self) -> AsyncApp {
        AsyncApp {
            app: self.this.clone(),
            background: self.background.clone(),
        }
    }

    /// Run `f` once the current callback has finished.
    pub fn defer(&mut self, f: impl FnOnce(&mut App) + 'static) {
        self.effects.push_back(Effect::Defer(Box::new(f)));
    }

    pub(crate) fn mark_dirty(&mut self) {
        for window in self.windows.values_mut().flatten() {
            window.refresh();
        }
    }

    pub fn refresh_windows(&mut self) {
        self.defer(|cx| cx.mark_dirty());
    }

    // Globals.

    pub fn has_global<G: Global>(&self) -> bool {
        self.globals.contains_key(&TypeId::of::<G>())
    }

    pub fn try_global<G: Global>(&self) -> Option<&G> {
        self.globals.get(&TypeId::of::<G>())?.downcast_ref()
    }

    pub fn global<G: Global>(&self) -> &G {
        self.try_global()
            .unwrap_or_else(|| panic!("no global {}", std::any::type_name::<G>()))
    }

    pub fn global_mut<G: Global>(&mut self) -> &mut G {
        self.globals
            .get_mut(&TypeId::of::<G>())
            .and_then(|global| global.downcast_mut())
            .unwrap_or_else(|| panic!("no global {}", std::any::type_name::<G>()))
    }

    pub fn set_global<G: Global>(&mut self, global: G) {
        self.globals.insert(TypeId::of::<G>(), Box::new(global));
    }

    pub fn remove_global<G: Global>(&mut self) -> G {
        *self
            .globals
            .remove(&TypeId::of::<G>())
            .and_then(|global| global.downcast().ok())
            .unwrap_or_else(|| panic!("no global {}", std::any::type_name::<G>()))
    }

    // Keys and actions.

    pub fn bind_keys(&mut self, bindings: impl IntoIterator<Item = KeyBinding>) {
        self.keymap.borrow_mut().add(bindings);
    }

    pub fn key_bindings(&self) -> Rc<RefCell<Keymap>> {
        self.keymap.clone()
    }

    /// The key to show next to a menu item.
    pub(crate) fn shortcut_for(&self, action: &dyn Action) -> Option<Keystroke> {
        let keymap = self.keymap.borrow();
        // The first is the main one. A later one can be a bare key, which the
        // menu bar would take from a text field.
        let binding = keymap.bindings_for_action(action).next()?;
        Some(binding.keystrokes()[0].clone())
    }

    /// Handle `A` when nothing in the window does.
    pub fn on_action<A: Action>(&mut self, listener: impl Fn(&A, &mut App) + 'static) {
        self.action_listeners
            .entry(TypeId::of::<A>())
            .or_default()
            .push(Rc::new(move |action, cx| {
                if let Some(action) = action.downcast_ref() {
                    listener(action, cx);
                }
            }));
    }

    pub(crate) fn handles_globally(&self, action: &dyn Action) -> bool {
        self.action_listeners
            .contains_key(&action.as_any().type_id())
    }

    /// Run the app-wide handlers of `action`, the newest first.
    pub(crate) fn dispatch_global_action(&mut self, action: &dyn Action) {
        let listeners = self
            .action_listeners
            .get(&action.as_any().type_id())
            .cloned()
            .unwrap_or_default();
        for listener in listeners.iter().rev() {
            self.propagate = false;
            listener(action.as_any(), self);
            if !self.propagate {
                return;
            }
        }
    }

    /// Send `action` where a menu item or a key would.
    pub fn dispatch_action(&mut self, action: &dyn Action) {
        let action = action.boxed_clone();
        self.defer(move |cx| {
            let window = cx
                .windows
                .iter()
                .find_map(|(id, w)| w.as_ref().filter(|w| w.is_window_active()).map(|_| *id))
                .or_else(|| cx.windows.keys().next_back().copied());
            let sent = window.and_then(|id| {
                cx.update_window(id, |window, cx| window.send_action(action.as_ref(), cx))
            });
            if sent.is_none() {
                cx.dispatch_global_action(action.as_ref());
            }
        });
    }

    /// Whether anything would handle `action` now. Menus grey out the rest.
    pub(crate) fn is_action_available(&self, action: &dyn Action) -> bool {
        self.handles_globally(action)
            || self
                .windows
                .values()
                .flatten()
                .any(|window| window.handles_action(action))
    }

    /// Let handlers further out see the key or action too.
    pub fn propagate(&mut self) {
        self.propagate = true;
    }

    /// Keep the event from handlers further out.
    pub fn stop_propagation(&mut self) {
        self.propagate = false;
    }

    // Windows.

    pub fn windows(&self) -> Vec<AnyWindowHandle> {
        self.windows
            .keys()
            .map(|id| AnyWindowHandle { id: *id })
            .collect()
    }

    /// Open a window. It is on screen when the task is done.
    pub fn open_window<V: Render>(
        &mut self,
        options: WindowOptions,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
    ) -> Task<anyhow::Result<WindowHandle<V>>> {
        self.spawn(async move |cx| cx.update(|cx| Ok(cx.open_window_now(options, build))))
    }

    pub(crate) fn open_window_now<V: Render>(
        &mut self,
        options: WindowOptions,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
    ) -> WindowHandle<V> {
        self.update(|cx| {
            let id = cx.next_window;
            cx.next_window += 1;
            let mut window = Box::new(Window::new(id, &options));
            cx.ops.push(Op::OpenWindow(id, options));
            cx.windows.insert(id, None);
            let root = build(&mut window, cx);
            window.root = Some(AnyView::from(root));
            cx.windows.insert(id, Some(window));
            WindowHandle::new(id)
        })
    }

    pub fn displays(&self) -> Vec<Display> {
        crate::backend::displays()
            .into_iter()
            .map(Display)
            .collect()
    }

    pub fn window_appearance(&self) -> WindowAppearance {
        self.appearance
    }

    pub fn focus_handle(&self) -> FocusHandle {
        let id = self.next_focus.get();
        self.next_focus.set(id + 1);
        FocusHandle::new(id)
    }

    // The system.

    pub fn activate(&mut self, _ignoring_other_apps: bool) {
        self.ops.push(Op::Activate);
    }

    pub fn hide(&mut self) {
        self.ops.push(Op::Hide);
    }

    pub fn hide_other_apps(&mut self) {
        self.ops.push(Op::HideOthers);
    }

    pub fn unhide_other_apps(&mut self) {
        self.ops.push(Op::ShowAll);
    }

    pub fn quit(&mut self) {
        self.ops.push(Op::Quit);
    }

    /// Run `f` as the app quits. It must finish before it returns.
    pub fn on_app_quit<F: Future<Output = ()> + 'static>(
        &self,
        f: impl Fn(&mut App) -> F + 'static,
    ) -> Subscription {
        self.quit_listeners.add(Rc::new(move |cx| Box::pin(f(cx))))
    }

    /// Run quit listeners and return their futures to be polled once the app
    /// borrow has ended.
    pub(crate) fn start_quit(&mut self) -> Vec<QuitFuture> {
        self.update(|cx| cx.quit_listeners.iter().map(|l| l(cx)).collect())
    }

    pub(crate) fn poll_quit_futures(futures: Vec<QuitFuture>) {
        let mut cx = TaskContext::from_waker(Waker::noop());
        for mut future in futures {
            let _ = future.as_mut().poll(&mut cx);
        }
    }

    pub fn open_url(&self, url: &str) {
        let url = url.to_string();
        // `&self`, because GPUI's is: the op goes out with the next turn.
        self.spawn(async move |cx| cx.update(|cx| cx.ops.push(Op::OpenUrl(url))))
            .detach();
    }

    pub fn set_menus(&mut self, menus: Vec<Menu>) {
        self.menus = menus;
        self.ops.push(Op::SetMenus);
    }

    pub fn prompt_for_paths(
        &mut self,
        options: PathPromptOptions,
    ) -> Receiver<anyhow::Result<Option<Vec<PathBuf>>>> {
        let (sender, receiver) = oneshot();
        self.ops.push(Op::PromptForPaths(options, sender));
        receiver
    }

    pub fn write_to_clipboard(&mut self, item: ClipboardItem) {
        match &mut self.test_clipboard {
            Some(clipboard) => *clipboard = Some(item),
            None => coffee::pasteboard::general().set(&[coffee::pasteboard::Item::Text(&item.0)]),
        }
    }

    pub fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        match &self.test_clipboard {
            Some(clipboard) => clipboard.clone(),
            None => coffee::pasteboard::general().text().map(ClipboardItem),
        }
    }

    pub fn text_system(&self) -> TextSystem {
        TextSystem
    }
}

pub struct TextSystem;

impl TextSystem {
    /// Make bundled fonts available to this process by their family name.
    pub fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> anyhow::Result<()> {
        crate::backend::register_fonts(&fonts)
    }
}

// ---------------------------------------------------------------------------
// Menus
// ---------------------------------------------------------------------------

/// A menu of the menu bar.
pub struct Menu {
    pub name: SharedString,
    pub items: Vec<MenuItem>,
}

impl Menu {
    pub fn new(name: impl Into<SharedString>) -> Self {
        Menu {
            name: name.into(),
            items: Vec::new(),
        }
    }

    pub fn items(mut self, items: Vec<MenuItem>) -> Self {
        self.items = items;
        self
    }
}

/// The editing commands macOS sends to the focused text field itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsAction {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemMenuType {
    Services,
}

pub enum MenuItem {
    Separator,
    Services,
    Action {
        name: SharedString,
        action: Box<dyn Action>,
        os_action: Option<OsAction>,
    },
}

impl MenuItem {
    pub fn separator() -> Self {
        MenuItem::Separator
    }

    pub fn os_submenu(_name: impl Into<SharedString>, menu: SystemMenuType) -> Self {
        match menu {
            SystemMenuType::Services => MenuItem::Services,
        }
    }

    pub fn action(name: impl Into<SharedString>, action: impl Action) -> Self {
        MenuItem::Action {
            name: name.into(),
            action: Box::new(action),
            os_action: None,
        }
    }

    pub fn os_action(
        name: impl Into<SharedString>,
        action: impl Action,
        os_action: OsAction,
    ) -> Self {
        MenuItem::Action {
            name: name.into(),
            action: Box::new(action),
            os_action: Some(os_action),
        }
    }
}

// ---------------------------------------------------------------------------
// Contexts
// ---------------------------------------------------------------------------

/// Anything that reaches the app.
pub trait AppContext: Sized {
    fn update_app<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R;
    fn read_app<R>(&self, f: impl FnOnce(&App) -> R) -> R;

    /// Run `future` off the main thread.
    fn background_spawn<R: Send + 'static>(
        &self,
        future: impl Future<Output = R> + Send + 'static,
    ) -> Task<R> {
        self.read_app(|cx| cx.background.spawn(future))
    }

    /// Make an entity.
    #[allow(clippy::new_ret_no_self, clippy::wrong_self_convention)]
    fn new<T: 'static>(&mut self, build: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        self.update_app(|cx| {
            let id = EntityId(cx.entities.next);
            cx.entities.next += 1;
            let entity = Entity {
                handle: Rc::new(Handle {
                    id,
                    dropped: cx.entities.dropped.clone(),
                }),
                marker: PhantomData,
            };
            cx.entities.values.insert(id, None);
            cx.entities
                .handles
                .insert(id, Rc::downgrade(&entity.handle));
            let value = build(&mut Context::new(cx, entity.downgrade()));
            cx.entities.values.insert(id, Some(Box::new(value)));
            entity
        })
    }
}

/// A context that is about one window.
pub trait WindowContext {
    fn update_window_app<R>(
        &mut self,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Result<R, Released>;
}

impl AppContext for App {
    fn update_app<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R {
        self.update(f)
    }
    fn read_app<R>(&self, f: impl FnOnce(&App) -> R) -> R {
        f(self)
    }
}

/// The app, as a method of the entity `T` sees it.
pub struct Context<'a, T> {
    app: &'a mut App,
    this: WeakEntity<T>,
}

impl<T> Deref for Context<'_, T> {
    type Target = App;
    fn deref(&self) -> &App {
        self.app
    }
}

impl<T> DerefMut for Context<'_, T> {
    fn deref_mut(&mut self) -> &mut App {
        self.app
    }
}

impl<T> AppContext for Context<'_, T> {
    fn update_app<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R {
        self.app.update(f)
    }
    fn read_app<R>(&self, f: impl FnOnce(&App) -> R) -> R {
        f(self.app)
    }
}

impl<'a, T: 'static> Context<'a, T> {
    fn new(app: &'a mut App, this: WeakEntity<T>) -> Self {
        Context { app, this }
    }

    pub fn entity(&self) -> Entity<T> {
        self.this.upgrade().expect("its own callback is running")
    }

    pub fn entity_id(&self) -> EntityId {
        self.this.id
    }

    pub fn weak_entity(&self) -> WeakEntity<T> {
        self.this.clone()
    }

    /// Draw again: something this entity shows has changed.
    pub fn notify(&mut self) {
        self.app.refresh_windows();
    }

    pub fn emit<E: 'static>(&mut self, event: E)
    where
        T: EventEmitter<E>,
    {
        let effect = Effect::Emit(self.this.id, Box::new(event));
        self.app.effects.push_back(effect);
    }

    /// Hear the events of `entity`, with the window.
    pub fn subscribe_in<U, E>(
        &mut self,
        entity: &Entity<U>,
        window: &Window,
        listener: impl Fn(&mut T, &Entity<U>, &E, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription
    where
        U: EventEmitter<E> + 'static,
        E: 'static,
    {
        let (this, emitter, window) = (self.this.clone(), entity.downgrade(), window.id);
        self.app
            .event_listeners
            .entry(entity.entity_id())
            .or_default()
            .add(Rc::new(move |event, cx| {
                let (Some(event), Some(emitter)) = (event.downcast_ref(), emitter.upgrade()) else {
                    return;
                };
                cx.update_window(window, |window, cx| {
                    let _ = this.update(cx, |this, cx| listener(this, &emitter, event, window, cx));
                });
            }))
    }

    /// A handler for an element that runs as a method of this entity.
    pub fn listener<E: ?Sized>(
        &self,
        f: impl Fn(&mut T, &E, &mut Window, &mut Context<T>) + 'static,
    ) -> impl Fn(&E, &mut Window, &mut App) + 'static {
        let this = self.this.clone();
        move |event, window, cx| {
            let _ = this.update(cx, |this, cx| f(this, event, window, cx));
        }
    }

    /// [`Self::listener`] for a callback that returns something.
    pub fn processor<E, R>(
        &self,
        f: impl Fn(&mut T, E, &mut Window, &mut Context<T>) -> R + 'static,
    ) -> impl Fn(E, &mut Window, &mut App) -> R + 'static {
        let this = self.entity();
        move |event, window, cx| this.update(cx, |this, cx| f(this, event, window, cx))
    }

    pub fn spawn<R: 'static>(
        &self,
        f: impl AsyncFnOnce(WeakEntity<T>, &mut AsyncApp) -> R + 'static,
    ) -> Task<R> {
        let this = self.this.clone();
        self.app.spawn(async move |cx| f(this, cx).await)
    }

    pub fn spawn_in<R: 'static>(
        &self,
        window: &Window,
        f: impl AsyncFnOnce(WeakEntity<T>, &mut AsyncWindowContext) -> R + 'static,
    ) -> Task<R> {
        let (this, window) = (self.this.clone(), window.id);
        self.app.spawn(async move |cx| {
            let mut cx = AsyncWindowContext {
                app: cx.clone(),
                window,
            };
            f(this, &mut cx).await
        })
    }

    pub fn observe_window_activation(
        &self,
        window: &Window,
        f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.this.clone();
        window.activation_listeners.add(Rc::new(move |window, cx| {
            let _ = this.update(cx, |this, cx| f(this, window, cx));
        }))
    }

    pub fn on_focus(
        &self,
        handle: &FocusHandle,
        window: &Window,
        f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        let (this, id) = (self.this.clone(), handle.id());
        window
            .focus_listeners
            .add(Rc::new(move |change, window, cx| {
                if change.before != Some(id) && change.after == Some(id) {
                    let _ = this.update(cx, |this, cx| f(this, window, cx));
                }
            }))
    }

    pub fn on_blur(
        &self,
        handle: &FocusHandle,
        window: &Window,
        f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        let (this, id) = (self.this.clone(), handle.id());
        window
            .focus_listeners
            .add(Rc::new(move |change, window, cx| {
                if change.before == Some(id) && change.after != Some(id) {
                    let _ = this.update(cx, |this, cx| f(this, window, cx));
                }
            }))
    }

    /// Run `f` when the focused element leaves the window.
    pub fn on_focus_lost(
        &self,
        window: &Window,
        f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.this.clone();
        window.focus_lost_listeners.add(Rc::new(move |window, cx| {
            let _ = this.update(cx, |this, cx| f(this, window, cx));
        }))
    }
}

/// The app between the steps of an async task.
#[derive(Clone)]
pub struct AsyncApp {
    app: Weak<AppCell>,
    background: BackgroundExecutor,
}

impl AsyncApp {
    fn cell(&self) -> Rc<AppCell> {
        self.app.upgrade().expect("tasks end with the app")
    }

    pub fn update<R>(&self, f: impl FnOnce(&mut App) -> R) -> R {
        self.cell().borrow_mut().update(f)
    }

    pub fn spawn<R: 'static>(&self, f: impl AsyncFnOnce(&mut AsyncApp) -> R + 'static) -> Task<R> {
        // Not through `update`: the app may be borrowed by the caller.
        let mut cx = self.clone();
        let app = self.cell();
        let foreground = app.try_borrow().map(|app| app.foreground.clone());
        match foreground {
            Ok(foreground) => foreground.spawn(async move { f(&mut cx).await }),
            Err(_) => unreachable!("async code runs while nothing has the app"),
        }
    }

    pub fn background_executor(&self) -> &BackgroundExecutor {
        &self.background
    }
}

impl AppContext for AsyncApp {
    fn update_app<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R {
        self.update(f)
    }
    fn read_app<R>(&self, f: impl FnOnce(&App) -> R) -> R {
        f(&self.cell().borrow())
    }
}

/// [`AsyncApp`] with the window the task was started from.
pub struct AsyncWindowContext {
    app: AsyncApp,
    window: u64,
}

impl Deref for AsyncWindowContext {
    type Target = AsyncApp;
    fn deref(&self) -> &AsyncApp {
        &self.app
    }
}

impl AppContext for AsyncWindowContext {
    fn update_app<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R {
        self.app.update(f)
    }
    fn read_app<R>(&self, f: impl FnOnce(&App) -> R) -> R {
        self.app.read_app(f)
    }
}

impl WindowContext for AsyncWindowContext {
    fn update_window_app<R>(
        &mut self,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Result<R, Released> {
        let window = self.window;
        self.app
            .update(|cx| cx.update_window(window, f))
            .ok_or(Released)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;
    use crate::{actions, div, FocusHandle, WindowOptions};

    actions!(app_tests, [Ping]);

    #[test]
    fn on_app_quit_polls_its_future() {
        let app = App::new(Rc::new(()), true);
        let ran = Rc::new(Cell::new(false));
        let async_cx = app.borrow().to_async();
        let updated_via_async = Rc::new(Cell::new(false));
        app.borrow_mut()
            .on_app_quit({
                let (ran, async_cx, updated_via_async) =
                    (ran.clone(), async_cx.clone(), updated_via_async.clone());
                move |_| {
                    let (ran, async_cx, updated_via_async) =
                        (ran.clone(), async_cx.clone(), updated_via_async.clone());
                    async move {
                        ran.set(true);
                        async_cx.update(|_| updated_via_async.set(true));
                    }
                }
            })
            .detach();
        let futures = app.borrow_mut().start_quit();
        App::poll_quit_futures(futures);
        assert!(ran.get(), "async quit listener must be polled");
        assert!(
            updated_via_async.get(),
            "async quit listener must be able to borrow the app"
        );
    }

    #[test]
    fn focus_change_during_render_redraws_in_the_same_flush() {
        struct View {
            a: FocusHandle,
            b: FocusHandle,
            saw_a_focused: Rc<Cell<bool>>,
            moved: bool,
        }
        impl Render for View {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.saw_a_focused.set(self.a.is_focused(window));
                if !self.moved {
                    self.moved = true;
                    window.focus(&self.b, cx);
                }
                div()
                    .child(div().track_focus(&self.a))
                    .child(div().track_focus(&self.b))
            }
        }

        let app = App::new(Rc::new(()), true);
        let saw_a_focused = Rc::new(Cell::new(true));
        app.borrow_mut().open_window_now(WindowOptions::default(), {
            let saw_a_focused = saw_a_focused.clone();
            move |window, cx| {
                let a = cx.focus_handle();
                let b = cx.focus_handle();
                window.focus(&a, cx);
                cx.new(|_| View {
                    a,
                    b,
                    saw_a_focused,
                    moved: false,
                })
            }
        });
        assert!(
            !saw_a_focused.get(),
            "window must redraw after render() moves focus"
        );
    }

    #[test]
    fn a_view_that_notifies_every_render_does_not_hang_flush() {
        struct Loopy(Rc<Cell<usize>>);
        impl Render for Loopy {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let count = self.0.get() + 1;
                self.0.set(count);
                assert!(count <= 32, "infinite redraw loop in App::flush");
                cx.notify();
                div()
            }
        }

        let app = App::new(Rc::new(()), true);
        let renders = Rc::new(Cell::new(0));
        app.borrow_mut().open_window_now(WindowOptions::default(), {
            let renders = renders.clone();
            move |_, cx| cx.new(|_| Loopy(renders))
        });
        assert!(renders.get() >= 1 && renders.get() <= 32);
    }

    #[test]
    fn dispatch_action_prefers_the_active_window() {
        struct Receiver {
            focus: FocusHandle,
            hits: Rc<Cell<usize>>,
        }
        impl Render for Receiver {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let hits = self.hits.clone();
                div()
                    .track_focus(&self.focus)
                    .on_action(cx.listener(move |_, _: &Ping, _, _| {
                        hits.set(hits.get() + 1);
                    }))
            }
        }

        let app = App::new(Rc::new(()), true);
        let first_hits = Rc::new(Cell::new(0));
        let second_hits = Rc::new(Cell::new(0));
        let w1 = app.borrow_mut().open_window_now(WindowOptions::default(), {
            let hits = first_hits.clone();
            move |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                cx.new(|_| Receiver { focus, hits })
            }
        });
        let _w2 = app.borrow_mut().open_window_now(WindowOptions::default(), {
            let hits = second_hits.clone();
            move |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                cx.new(|_| Receiver { focus, hits })
            }
        });
        app.borrow_mut().update(|cx| {
            cx.update_window(w1.id, |window, cx| window.set_active(true, cx));
        });
        app.borrow_mut().update(|cx| cx.dispatch_action(&Ping));
        assert_eq!(first_hits.get(), 1, "active window must receive the action");
        assert_eq!(second_hits.get(), 0);
    }
}
