//! The wtm app's interface on [Coffee](https://instant.coffee), for Apple
//! silicon Macs.
//!
//! The app is written against GPUI, which draws it on Linux, Windows and Intel
//! Macs. Coffee runs only on Apple silicon. This crate has the part of GPUI's
//! API the app uses, under the same names, and draws it with Coffee, so the
//! app's screens exist once. `wtm-gui` picks the engine in `main.rs`.
//!
//! It is part of the app and not a UI framework of its own: it has what wtm
//! needs and nothing else, and Coffee's licence does not allow publishing one.
//!
//! - `element` builds the frame: a tree with settled styles, plus where keys
//!   go, what Tab reaches and what a screen reader hears.
//! - `backend` turns the frame into Coffee nodes and brings events back.
//! - `app`, `window` and `executor` are the state, focus and async tasks.
//! - `test` runs all of it without a screen.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

mod a11y;
mod app;
mod backend;
mod element;
mod executor;
mod geometry;
mod input;
mod shared_string;
mod style;
#[cfg(any(test, feature = "test-support"))]
mod test;
mod window;

pub use accesskit::{self, Role, Toggled};
pub use app::{
    App, AppContext, AssetSource, AsyncApp, AsyncWindowContext, ClipboardItem, Context, Display,
    Entity, EntityId, EventEmitter, Global, Menu, MenuItem, OsAction, PathPromptOptions, Released,
    Subscription, SystemMenuType, TextSystem, WeakEntity, WindowAppearance, WindowContext,
};
pub use backend::{application, Application};
pub use element::{
    anchored, deferred, div, svg, text_field, uniform_list, A11ySubtreeBuilder, Anchor, Anchored,
    Animation, AnimationElement, AnimationExt, AnyElement, AnyView, Deferred, Div, Element,
    ElementId, FluentBuilder, InteractiveElement, Interactivity, IntoElement, ItemSize,
    ParentElement, Render, ScrollHandle, ScrollStrategy, Stateful, StatefulInteractiveElement, Svg,
    Text, TextField, UniformList, UniformListScrollHandle, UniformListScrollState,
};
pub use executor::{BackgroundExecutor, Canceled, ForegroundExecutor, Receiver, Task};
pub use geometry::*;
pub use input::*;
pub use shared_string::SharedString;
pub use style::*;
#[cfg(any(test, feature = "test-support"))]
pub use test::{run_test, TestAppContext, VisualTestContext};
pub use window::{
    AnyWindowHandle, Decorations, FocusHandle, Focusable, PromptLevel, ResizeEdge, Tiling,
    TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowOptions,
};
#[cfg(feature = "test-support")]
pub use wtm_coffee_macros::test;

/// The traits whose methods the app chains.
pub mod prelude {
    pub use crate::{
        AppContext as _, Element as _, FluentBuilder as _, InteractiveElement, IntoElement,
        ParentElement, Render, StatefulInteractiveElement, Styled,
    };
}
