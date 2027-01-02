//! A window without a screen, for the app's tests. It builds the same frames
//! the real window draws and sends keys the same way; only Coffee is missing.

use std::ops::{Deref, DerefMut};
use std::rc::Rc;

use crate::app::{
    App, AppCell, AppContext, ClipboardItem, Context, Entity, Released, WindowContext,
};
use crate::backend::Op;
use crate::executor::BackgroundExecutor;
use crate::geometry::{Pixels, Point, Size};
use crate::input::{KeyUpEvent, Keystroke, Modifiers, MouseButton};
use crate::window::{AnyWindowHandle, Window, WindowHandle, WindowOptions};
use crate::Render;

/// An app in a test. Nothing runs until the test asks.
#[derive(Clone)]
pub struct TestAppContext {
    app: Rc<AppCell>,
}

/// Run a test with its own app.
pub fn run_test(test: impl FnOnce(&mut TestAppContext)) {
    crate::a11y::pretend_screen_reader(true);
    test(&mut TestAppContext {
        app: App::new(Rc::new(()), true),
    });
}

impl TestAppContext {
    pub fn update<R>(&self, f: impl FnOnce(&mut App) -> R) -> R {
        let result = self.app.borrow_mut().update(f);
        self.settle();
        result
    }

    /// Bring windows to the front that asked for it. Everything else the app
    /// asks of the system is dropped.
    fn settle(&self) {
        let mut app = self.app.borrow_mut();
        app.ops.clear();
        let asked: Vec<u64> = app
            .windows
            .values_mut()
            .flatten()
            .flat_map(|window| std::mem::take(&mut window.ops))
            .filter_map(|op| match op {
                Op::ActivateWindow(id) => Some(id),
                _ => None,
            })
            .collect();
        for id in asked {
            app.update_window(id, |window, cx| window.set_active(true, cx));
        }
    }

    /// Go on as if no screen reader was running.
    pub fn disable_accessibility(&mut self) {
        crate::a11y::pretend_screen_reader(false);
    }

    pub fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        self.app.borrow().read_from_clipboard()
    }

    pub fn executor(&self) -> BackgroundExecutor {
        self.app.borrow().background_executor().clone()
    }

    pub fn run_until_parked(&self) {
        self.executor().run_until_parked();
        self.settle();
    }

    pub fn windows(&self) -> Vec<AnyWindowHandle> {
        self.app.borrow().windows()
    }

    pub fn add_window<V: Render>(
        &mut self,
        build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
    ) -> WindowHandle<V> {
        self.update(|cx| {
            cx.open_window_now(WindowOptions::default(), |window, cx| {
                cx.new(|cx| build(window, cx))
            })
        })
    }

    /// Open a window on a view and get a context that is about it. Shadow the
    /// old one with it.
    pub fn add_window_view<V: Render>(
        &mut self,
        build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
    ) -> (Entity<V>, &mut VisualTestContext) {
        let window = self.add_window(build);
        let view = window.root(self).expect("it was just opened");
        let cx = VisualTestContext::from_window(AnyWindowHandle { id: window.id }, self);
        cx.run_until_parked();
        // The test ends with the process's thread, and so does this.
        (view, Box::leak(Box::new(cx)))
    }
}

impl AppContext for TestAppContext {
    fn update_app<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R {
        self.update(f)
    }
    fn read_app<R>(&self, f: impl FnOnce(&App) -> R) -> R {
        f(&self.app.borrow())
    }
}

/// [`TestAppContext`] for one window.
pub struct VisualTestContext {
    cx: TestAppContext,
    window: u64,
}

impl Deref for VisualTestContext {
    type Target = TestAppContext;
    fn deref(&self) -> &TestAppContext {
        &self.cx
    }
}

impl DerefMut for VisualTestContext {
    fn deref_mut(&mut self) -> &mut TestAppContext {
        &mut self.cx
    }
}

impl AppContext for VisualTestContext {
    fn update_app<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> R {
        self.cx.update(f)
    }
    fn read_app<R>(&self, f: impl FnOnce(&App) -> R) -> R {
        self.cx.read_app(f)
    }
}

impl WindowContext for VisualTestContext {
    fn update_window_app<R>(
        &mut self,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Result<R, Released> {
        let window = self.window;
        self.cx
            .update(|cx| cx.update_window(window, f))
            .ok_or(Released)
    }
}

impl VisualTestContext {
    pub fn from_window(window: AnyWindowHandle, cx: &TestAppContext) -> Self {
        VisualTestContext {
            cx: cx.clone(),
            window: window.id,
        }
    }

    pub fn update<R>(&mut self, f: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        self.update_window_app(f).expect("the window is open")
    }

    /// Press keys written as `"cmd-k down enter"`.
    pub fn simulate_keystrokes(&mut self, keys: &str) {
        for key in keys.split(' ') {
            let mut keystroke = Keystroke::parse(key).expect("a key");
            if key.chars().count() == 1 {
                keystroke.key_char = Some(key.to_string());
            }
            self.update(|window, cx| window.press_key(keystroke, cx));
        }
        self.run_until_parked();
    }

    /// Type text into the focused field.
    pub fn simulate_input(&mut self, text: &str) {
        for typed in text.chars() {
            let keystroke = Keystroke {
                key: typed.to_lowercase().to_string(),
                key_char: Some(typed.to_string()),
                ..Keystroke::default()
            };
            self.update(|window, cx| window.press_key(keystroke, cx));
        }
        self.run_until_parked();
    }

    /// Let a key go.
    pub fn simulate_event(&mut self, event: KeyUpEvent) {
        self.update(|window, cx| window.key_up(&event, cx));
        self.run_until_parked();
    }

    /// The user reaches for the mouse. Nothing is under it here.
    pub fn simulate_mouse_move(
        &mut self,
        _to: Point<Pixels>,
        _held: Option<MouseButton>,
        _modifiers: Modifiers,
    ) {
        self.update(|window, _| window.set_last_input_was_key(false));
    }

    pub fn simulate_resize(&mut self, size: Size<Pixels>) {
        self.update(|window, _| {
            window.viewport = size;
            window.bounds.size = size;
            window.refresh();
        });
        self.run_until_parked();
    }

    /// The user went to another app.
    pub fn deactivate_window(&mut self) {
        self.update(|window, cx| window.set_active(false, cx));
        self.run_until_parked();
    }

    /// A screen reader is there from the start, unless the test turned it off.
    pub fn simulate_accessibility_activation(&mut self) {}
}
