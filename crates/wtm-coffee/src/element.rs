//! Elements: what `render` returns, and the frame that is built from them.
//!
//! An element tree lives for one frame. [`Builder`] turns it into [`Built`]
//! nodes, which `backend` draws with Coffee, and collects what the window
//! needs to know about the frame: where keys go, what Tab reaches and what a
//! screen reader hears.

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
#[cfg(any(test, feature = "test-support"))]
use std::hash::{DefaultHasher, Hash, Hasher};
use std::marker::PhantomData;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use accesskit::{Node, Role, Toggled};

use crate::app::{App, Context, Entity, EntityId};
use crate::geometry::{point, px, Bounds, Pixels, Point, Size, Transformation};
use crate::input::{
    ClickEvent, DragMoveEvent, ExternalPaths, KeyDownEvent, MouseButton, MouseDownEvent,
};
use crate::style::{Overflow, Style, StyleRefinement, Styled, TextStyle};
use crate::window::{FocusHandle, FocusId, Window};
use crate::SharedString;

// ---------------------------------------------------------------------------
// Ids
// ---------------------------------------------------------------------------

/// Names an element among its siblings, so it is the same one next frame.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ElementId {
    Name(SharedString),
    Integer(u64),
    NamedInteger(SharedString, u64),
}

impl std::fmt::Display for ElementId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ElementId::Name(name) => f.write_str(name),
            ElementId::Integer(number) => write!(f, "{number}"),
            ElementId::NamedInteger(name, number) => write!(f, "{name}-{number}"),
        }
    }
}

impl From<&'static str> for ElementId {
    fn from(name: &'static str) -> Self {
        ElementId::Name(name.into())
    }
}

impl From<SharedString> for ElementId {
    fn from(name: SharedString) -> Self {
        ElementId::Name(name)
    }
}

impl From<usize> for ElementId {
    fn from(number: usize) -> Self {
        ElementId::Integer(number as u64)
    }
}

impl From<(&'static str, usize)> for ElementId {
    fn from((name, number): (&'static str, usize)) -> Self {
        ElementId::NamedInteger(name.into(), number as u64)
    }
}

impl From<(&'static str, u64)> for ElementId {
    fn from((name, number): (&'static str, u64)) -> Self {
        ElementId::NamedInteger(name.into(), number)
    }
}

impl From<(SharedString, usize)> for ElementId {
    fn from((name, number): (SharedString, usize)) -> Self {
        ElementId::NamedInteger(name, number as u64)
    }
}

impl From<(&'static str, EntityId)> for ElementId {
    fn from((name, entity): (&'static str, EntityId)) -> Self {
        ElementId::NamedInteger(name.into(), entity.as_u64())
    }
}

// ---------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------

pub(crate) type ClickListener = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;
pub(crate) type PressListener = Rc<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;
pub(crate) type HoverListener = Rc<dyn Fn(&bool, &mut Window, &mut App)>;
pub(crate) type KeyListener = Rc<dyn Fn(&KeyDownEvent, &mut Window, &mut App)>;
pub(crate) type ActionListener = Rc<dyn Fn(&dyn Any, &mut Window, &mut App)>;
pub(crate) type DropListener = Rc<dyn Fn(&ExternalPaths, &mut Window, &mut App)>;
pub(crate) type TextListener = Rc<dyn Fn(&str, &mut Window, &mut App)>;
pub(crate) type DragMoveListener =
    Rc<dyn Fn(Rc<dyn Any>, Bounds<Pixels>, Point<Pixels>, &mut Window, &mut App)>;

pub(crate) enum Kind {
    Box,
    Text(SharedString),
    Icon(Cow<'static, [u8]>, &'static str, Transformation),
    Field(Rc<Field>),
}

/// An element with its style settled and its children built.
pub(crate) struct Built {
    pub kind: Kind,
    /// Its id in the window. Coffee's key.
    pub id: Option<String>,
    pub style: Style,
    pub text: TextStyle,
    pub hover: Option<Style>,
    pub active: Option<Style>,
    pub children: Vec<Built>,
    pub clicks: Vec<ClickListener>,
    pub presses: Vec<(MouseButton, PressListener)>,
    pub hovers: Vec<HoverListener>,
    /// Hovering it also styles elements that name this group.
    pub group: Option<String>,
    pub focus: Option<FocusHandle>,
    pub scroll: Option<ScrollHandle>,
    pub drag: Option<Rc<dyn Any>>,
    pub drag_move: Option<(TypeId, DragMoveListener)>,
    pub tooltip: Option<SharedString>,
    /// Hides what is beneath it from the pointer, the scroll wheel included.
    pub occlude: bool,
    pub window_drag: bool,
    /// Index into [`Frame::a11y`].
    pub a11y: Option<usize>,
}

impl Built {
    fn new(kind: Kind, text: TextStyle) -> Self {
        Built {
            kind,
            id: None,
            style: Style::default(),
            text,
            hover: None,
            active: None,
            children: Vec::new(),
            clicks: Vec::new(),
            presses: Vec::new(),
            hovers: Vec::new(),
            group: None,
            focus: None,
            scroll: None,
            drag: None,
            drag_move: None,
            tooltip: None,
            occlude: false,
            window_drag: false,
            a11y: None,
        }
    }
}

/// An element keys can go to, and the one around it.
#[derive(Default)]
pub(crate) struct KeyNode {
    parent: Option<usize>,
    focus: Option<FocusId>,
    pub context: Option<SharedString>,
    pub actions: Vec<(TypeId, ActionListener)>,
    pub key_down: Vec<KeyListener>,
    pub clicks: Vec<ClickListener>,
}

/// An element a screen reader knows.
pub(crate) struct A11yNode {
    pub node: Node,
    pub id: String,
    pub children: Vec<usize>,
    pub focus: Option<FocusId>,
}

pub(crate) struct Frame {
    pub root: Option<Built>,
    /// The first is the window's root.
    pub nodes: Vec<KeyNode>,
    pub a11y: Vec<A11yNode>,
    pub active_descendant: Option<usize>,
    /// Everything that can have the keyboard, as drawn.
    pub focusables: Vec<FocusHandle>,
    pub fields: Vec<(FocusId, String, Rc<Field>)>,
    pub scrolls: Vec<(String, ScrollHandle)>,
    /// Ids of elements whose place the next frame needs.
    pub measure: Vec<String>,
    pub drop: Option<DropListener>,
    pub live_ids: HashSet<String>,
    /// Something still moves: draw again at the next refresh.
    pub animating: bool,
    /// What had the keyboard when the frame was drawn.
    pub focused: Option<FocusId>,
}

impl Default for Frame {
    fn default() -> Self {
        Frame {
            root: None,
            nodes: vec![KeyNode::default()],
            a11y: Vec::new(),
            active_descendant: None,
            focusables: Vec::new(),
            fields: Vec::new(),
            scrolls: Vec::new(),
            measure: Vec::new(),
            drop: None,
            live_ids: HashSet::new(),
            animating: false,
            focused: None,
        }
    }
}

impl Frame {
    pub fn focus_node(&self, id: FocusId) -> Option<usize> {
        self.nodes.iter().position(|node| node.focus == Some(id))
    }

    fn path(&self, node: usize) -> Vec<usize> {
        let mut path: Vec<usize> =
            std::iter::successors(Some(node), |node| self.nodes[*node].parent).collect();
        path.reverse();
        path
    }

    /// Nodes from the root to the focused one. Only the root without a focus.
    pub fn path_to_focus(&self, focus: Option<FocusId>) -> Vec<usize> {
        self.path(focus.and_then(|id| self.focus_node(id)).unwrap_or(0))
    }

    /// Focus ids from the outermost to `focus` itself, or none if it is not
    /// on screen.
    pub fn focus_path(&self, focus: Option<FocusId>) -> Vec<FocusId> {
        let Some(node) = focus.and_then(|id| self.focus_node(id)) else {
            return Vec::new();
        };
        self.path(node)
            .into_iter()
            .filter_map(|node| self.nodes[node].focus)
            .collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn focused_field(&self, focus: Option<FocusId>) -> Option<Rc<Field>> {
        let focus = focus?;
        let field = self.fields.iter().find(|(id, _, _)| *id == focus)?;
        Some(field.2.clone())
    }

    /// The element a screen reader treats as focused.
    pub fn a11y_focus(&self) -> Option<&A11yNode> {
        if let Some(active) = self.active_descendant {
            return self.a11y.get(active);
        }
        let focused = self.focused?;
        self.a11y.iter().find(|node| node.focus == Some(focused))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn node_id(element: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    element.hash(&mut hasher);
    hasher.finish()
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

pub(crate) struct Builder {
    frame: Frame,
    path: String,
    key_parent: usize,
    a11y_parent: Option<usize>,
    text: TextStyle,
    deferred: Vec<(usize, Built)>,
    anon_ids: HashMap<String, usize>,
}

impl Builder {
    pub fn build(root: AnyView, window: &mut Window, cx: &mut App) -> Frame {
        let mut builder = Builder {
            frame: Frame::default(),
            path: String::new(),
            key_parent: 0,
            a11y_parent: None,
            text: TextStyle::default(),
            deferred: Vec::new(),
            anon_ids: HashMap::new(),
        };
        let root = root.into_any_element();
        let mut root = root.0.build(&mut builder, window, cx);
        let mut deferred = std::mem::take(&mut builder.deferred);
        deferred.sort_by_key(|(priority, _)| *priority);
        root.children.extend(deferred.into_iter().map(|(_, b)| b));
        builder.frame.root = Some(root);
        builder.frame
    }

    fn child_id(&self, id: &ElementId) -> String {
        format!("{}/{id}", self.path)
    }

    /// A generated id that stays unique among siblings under the same path.
    fn next_id(&mut self, kind: &str) -> String {
        let base = format!("{}/{kind}", self.path);
        let count = self.anon_ids.entry(base.clone()).or_insert(0);
        let index = *count;
        *count += 1;
        if index == 0 {
            base
        } else {
            format!("{base}-{index}")
        }
    }

    fn enter<R>(&mut self, id: String, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer = std::mem::replace(&mut self.path, id);
        let result = f(self);
        self.path = outer;
        result
    }

    /// Ask where `built` is laid out.
    fn measure(&mut self, built: &mut Built, name: impl FnOnce() -> String) -> String {
        let id = built.id.get_or_insert_with(name).clone();
        self.frame.live_ids.insert(id.clone());
        self.frame.measure.push(id.clone());
        id
    }
}

pub(crate) trait Build {
    fn build(self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built;
}

/// Any element, its type forgotten.
pub struct AnyElement(Box<dyn Build>);

pub trait IntoElement: Sized {
    fn into_any_element(self) -> AnyElement;
}

impl IntoElement for AnyElement {
    fn into_any_element(self) -> AnyElement {
        self
    }
}

macro_rules! into_element {
    ($($type:ty),*) => {
        $(impl IntoElement for $type {
            fn into_any_element(self) -> AnyElement {
                AnyElement(Box::new(self))
            }
        })*
    };
}

into_element!(
    Div,
    Stateful<Div>,
    Svg,
    Text,
    UniformList,
    Deferred,
    Anchored,
    TextField,
    AnyView
);

/// An element that can say what a screen reader would hear of it.
pub trait Element: IntoElement {
    fn a11y_role(&self) -> Option<Role>;
    fn write_a11y_info(&self, node: &mut Node);
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

/// An entity that draws itself.
pub trait Render: Sized + 'static {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement;
}

type RenderFn = fn(&dyn Any, &mut Window, &mut App) -> AnyElement;

/// Any entity that draws itself, its type forgotten.
#[derive(Clone)]
pub struct AnyView {
    entity: Rc<dyn Any>,
    id: EntityId,
    render: RenderFn,
}

impl<V: Render> From<Entity<V>> for AnyView {
    fn from(entity: Entity<V>) -> Self {
        AnyView {
            id: entity.entity_id(),
            entity: Rc::new(entity),
            render: |entity, window, cx| {
                let entity: &Entity<V> = entity.downcast_ref().expect("made for this type");
                entity.update(cx, |view, cx| view.render(window, cx).into_any_element())
            },
        }
    }
}

impl AnyView {
    pub(crate) fn downcast<V: 'static>(&self) -> Option<Entity<V>> {
        self.entity.downcast_ref::<Entity<V>>().cloned()
    }
}

impl Build for AnyView {
    fn build(self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        let id = b.child_id(&("view", self.id).into());
        b.enter(id, |b| {
            let element = (self.render)(self.entity.as_ref(), window, cx);
            element.0.build(b, window, cx)
        })
    }
}

impl<V: Render> IntoElement for Entity<V> {
    fn into_any_element(self) -> AnyElement {
        AnyView::from(self).into_any_element()
    }
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

impl Build for SharedString {
    fn build(self: Box<Self>, b: &mut Builder, _: &mut Window, _: &mut App) -> Built {
        Built::new(Kind::Text(*self), b.text.clone())
    }
}

impl IntoElement for SharedString {
    fn into_any_element(self) -> AnyElement {
        AnyElement(Box::new(self))
    }
}

impl IntoElement for &'static str {
    fn into_any_element(self) -> AnyElement {
        SharedString::from(self).into_any_element()
    }
}

impl IntoElement for String {
    fn into_any_element(self) -> AnyElement {
        SharedString::from(self).into_any_element()
    }
}

/// Text a screen reader reads. Plain strings are only drawn.
pub struct Text {
    id: ElementId,
    text: SharedString,
}

impl Text {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Text {
            id: id.into(),
            text: text.into(),
        }
    }
}

impl Build for Text {
    fn build(self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        let mut node = Node::new(Role::Label);
        node.set_value(self.text.to_string());
        let id = b.child_id(&self.id);
        let mut built = Box::new(self.text).build(b, window, cx);
        built.a11y = Some(b.describe(node, id.clone(), None));
        built.id = Some(id);
        built
    }
}

impl Builder {
    /// Add an element to what screen readers see.
    fn describe(&mut self, node: Node, id: String, focus: Option<FocusId>) -> usize {
        if !self.frame.live_ids.insert(id.clone()) && cfg!(debug_assertions) {
            panic!("two elements have the id {id}");
        }
        let index = self.frame.a11y.len();
        self.frame.a11y.push(A11yNode {
            node,
            id,
            children: Vec::new(),
            focus,
        });
        if let Some(parent) = self.a11y_parent {
            self.frame.a11y[parent].children.push(index);
        }
        index
    }
}

// ---------------------------------------------------------------------------
// Div
// ---------------------------------------------------------------------------

type DescribeNode = Box<dyn Fn(&mut Node)>;
type DescribeMore = Box<dyn FnOnce(&mut A11ySubtreeBuilder)>;

/// What a screen reader is told about an element.
#[derive(Default)]
struct Aria {
    role: Option<Role>,
    set: Vec<DescribeNode>,
    extra: Option<DescribeMore>,
    active_descendant: bool,
}

pub struct A11ySubtreeBuilder<'a>(&'a mut Node);

impl A11ySubtreeBuilder<'_> {
    /// The node of the element itself.
    pub fn parent_node(&mut self) -> &mut Node {
        self.0
    }
}

/// How an element looks and what it reacts to.
#[derive(Default)]
pub struct Interactivity {
    id: Option<ElementId>,
    style: Style,
    hover: Option<Style>,
    active: Option<Style>,
    focus_style: Option<Style>,
    focus_visible_style: Option<Style>,
    group: Option<SharedString>,
    group_hover: Option<(SharedString, Style)>,
    files_over: Option<Style>,
    context: Option<SharedString>,
    focus: Option<FocusHandle>,
    tab_index: Option<isize>,
    tab_stop: Option<bool>,
    actions: Vec<(TypeId, ActionListener)>,
    key_down: Vec<KeyListener>,
    clicks: Vec<ClickListener>,
    presses: Vec<(MouseButton, PressListener)>,
    hovers: Vec<HoverListener>,
    drag: Option<Rc<dyn Any>>,
    drag_move: Option<(TypeId, DragMoveListener)>,
    drop: Option<DropListener>,
    tooltip: Option<SharedString>,
    occlude: bool,
    window_drag: bool,
    scroll: Option<ScrollHandle>,
    aria: Aria,
}

pub struct Div {
    interactivity: Box<Interactivity>,
    children: Vec<AnyElement>,
}

/// A box. Its children stack, or flow as a line with [`Styled::flex`].
pub fn div() -> Div {
    Div {
        interactivity: Box::default(),
        children: Vec::new(),
    }
}

/// An element with an id, which lets it remember things between frames.
pub struct Stateful<E>(E);

impl Styled for Div {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.interactivity.style
    }
}

impl<E: Styled> Styled for Stateful<E> {
    fn style(&mut self) -> &mut StyleRefinement {
        self.0.style()
    }
}

pub trait ParentElement: Sized {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>);

    fn child(mut self, child: impl IntoElement) -> Self {
        self.extend(std::iter::once(child.into_any_element()));
        self
    }

    fn children(mut self, children: impl IntoIterator<Item = impl IntoElement>) -> Self {
        self.extend(children.into_iter().map(IntoElement::into_any_element));
        self
    }
}

impl ParentElement for Div {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(children);
    }
}

impl<E: ParentElement> ParentElement for Stateful<E> {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
        self.0.extend(children);
    }
}

macro_rules! aria {
    ($($(#[$doc:meta])* $name:ident($value:ident: $type:ty) => $set:expr;)*) => {
        $($(#[$doc])*
        fn $name(mut self, $value: $type) -> Self {
            let set: fn(&mut Node, &_) = $set;
            let value = $value;
            self.interactivity().aria.set.push(Box::new(move |node| set(node, &value)));
            self
        })*
    };
}

pub trait InteractiveElement: Sized {
    fn interactivity(&mut self) -> &mut Interactivity;

    fn id(mut self, id: impl Into<ElementId>) -> Stateful<Self> {
        self.interactivity().id = Some(id.into());
        Stateful(self)
    }

    /// Look different while the pointer is over it.
    fn hover(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        self.interactivity().hover = Some(f(Style::default()));
        self
    }

    /// Look different while an element in the same [`group`](Self::group) is
    /// under the pointer.
    fn group_hover(
        mut self,
        group: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self {
        self.interactivity().group_hover = Some((group.into(), f(Style::default())));
        self
    }

    fn group(mut self, group: impl Into<SharedString>) -> Self {
        self.interactivity().group = Some(group.into());
        self
    }

    /// Look different while it has the keyboard.
    /// Like `focus`, but only while the keyboard is what moves the focus.
    fn focus_visible(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        self.interactivity().focus_visible_style = Some(f(Style::default()));
        self
    }

    fn focus(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        self.interactivity().focus_style = Some(f(Style::default()));
        self
    }

    fn key_context(mut self, name: impl Into<SharedString>) -> Self {
        self.interactivity().context = Some(name.into());
        self
    }

    fn track_focus(mut self, handle: &FocusHandle) -> Self {
        self.interactivity().focus = Some(handle.clone());
        self
    }

    /// Let Tab reach it, at `index` among the others.
    fn tab_index(mut self, index: isize) -> Self {
        let interactivity = self.interactivity();
        interactivity.tab_index = Some(index);
        interactivity.tab_stop.get_or_insert(true);
        self
    }

    fn tab_stop(mut self, stop: bool) -> Self {
        self.interactivity().tab_stop = Some(stop);
        self
    }

    fn on_action<A: crate::Action>(
        mut self,
        listener: impl Fn(&A, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().actions.push((
            TypeId::of::<A>(),
            Rc::new(move |action, window, cx| {
                if let Some(action) = action.downcast_ref() {
                    listener(action, window, cx);
                }
            }),
        ));
        self
    }

    fn on_key_down(
        mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().key_down.push(Rc::new(listener));
        self
    }

    fn on_mouse_down(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        let presses = &mut self.interactivity().presses;
        presses.push((button, Rc::new(listener)));
        self
    }

    /// Hear every move of a drag that carries a `T`, wherever the pointer is.
    fn on_drag_move<T: 'static>(
        mut self,
        listener: impl Fn(&DragMoveEvent<T>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().drag_move = Some((
            TypeId::of::<T>(),
            Rc::new(move |payload, bounds, position, window, cx| {
                let event = DragMoveEvent {
                    event: crate::MouseMoveEvent {
                        position,
                        ..Default::default()
                    },
                    bounds,
                    payload,
                    marker: PhantomData,
                };
                listener(&event, window, cx);
            }),
        ));
        self
    }

    /// Take files dropped on the window.
    fn on_drop(
        mut self,
        listener: impl Fn(&ExternalPaths, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().drop = Some(Rc::new(listener));
        self
    }

    /// Look different while files are dragged over the window.
    fn drag_over<T: Default>(
        mut self,
        f: impl FnOnce(StyleRefinement, &T, (), ()) -> StyleRefinement,
    ) -> Self {
        self.interactivity().files_over = Some(f(Style::default(), &T::default(), (), ()));
        self
    }

    /// Hide what is beneath it from the pointer, the scroll wheel included.
    fn occlude(mut self) -> Self {
        self.interactivity().occlude = true;
        self
    }

    /// Dragging it moves the window, and a double-click zooms it.
    fn window_drag_area(mut self) -> Self {
        self.interactivity().window_drag = true;
        self
    }

    fn debug_selector(self, _name: impl FnOnce() -> String) -> Self {
        self
    }
}

/// What needs an id: an element that is pressed, scrolled or described.
pub trait StatefulInteractiveElement: InteractiveElement {
    fn on_click(mut self, listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.interactivity().clicks.push(Rc::new(listener));
        self
    }

    fn on_hover(mut self, listener: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.interactivity().hovers.push(Rc::new(listener));
        self
    }

    /// Look different while the mouse button is down on it.
    fn active(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        self.interactivity().active = Some(f(Style::default()));
        self
    }

    /// Start a drag that carries `value`. Nothing is drawn under the pointer.
    fn on_drag<T: 'static, W: Render>(
        mut self,
        value: T,
        _ghost: impl Fn(&T, Point<Pixels>, &mut Window, &mut App) -> Entity<W> + 'static,
    ) -> Self {
        self.interactivity().drag = Some(Rc::new(value));
        self
    }

    /// The system's own tooltip.
    fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.interactivity().tooltip = Some(text.into());
        self
    }

    fn overflow_x_scroll(mut self) -> Self {
        self.interactivity().style.overflow_x = Some(Overflow::Scroll);
        self
    }

    fn overflow_y_scroll(mut self) -> Self {
        self.interactivity().style.overflow_y = Some(Overflow::Scroll);
        self
    }

    fn track_scroll(mut self, handle: &ScrollHandle) -> Self {
        self.interactivity().scroll = Some(handle.clone());
        self
    }

    fn role(mut self, role: Role) -> Self {
        self.interactivity().aria.role = Some(role);
        self
    }

    fn aria_label(self, label: impl Into<SharedString>) -> Self {
        self.aria_label_text(label.into())
    }

    fn aria_value(self, value: impl Into<SharedString>) -> Self {
        self.aria_value_text(value.into())
    }

    fn aria_description(self, description: impl Into<SharedString>) -> Self {
        self.aria_description_text(description.into())
    }

    fn aria_placeholder(self, placeholder: impl Into<SharedString>) -> Self {
        self.aria_placeholder_text(placeholder.into())
    }

    fn aria_keyshortcuts(self, keys: impl Into<SharedString>) -> Self {
        self.aria_keyshortcuts_text(keys.into())
    }

    aria! {
        #[doc(hidden)]
        aria_label_text(text: SharedString) => |n, t: &SharedString| n.set_label(t.to_string());
        #[doc(hidden)]
        aria_value_text(text: SharedString) => |n, t: &SharedString| n.set_value(t.to_string());
        #[doc(hidden)]
        aria_description_text(text: SharedString) =>
            |n, t: &SharedString| n.set_description(t.to_string());
        #[doc(hidden)]
        aria_placeholder_text(text: SharedString) =>
            |n, t: &SharedString| n.set_placeholder(t.to_string());
        #[doc(hidden)]
        aria_keyshortcuts_text(text: SharedString) =>
            |n, t: &SharedString| n.set_keyboard_shortcut(t.to_string());
        aria_selected(selected: bool) => |n, on: &bool| n.set_selected(*on);
        aria_expanded(expanded: bool) => |n, on: &bool| n.set_expanded(*on);
        aria_toggled(toggled: Toggled) => |n, on: &Toggled| n.set_toggled(*on);
        aria_level(level: usize) => |n, level: &usize| n.set_level(*level);
        aria_position_in_set(position: usize) => |n, at: &usize| n.set_position_in_set(*at);
        aria_size_of_set(size: usize) => |n, size: &usize| n.set_size_of_set(*size);
    }

    /// The screen reader's focus while an element around it has the keyboard.
    fn aria_active_descendant(mut self) -> Self {
        self.interactivity().aria.active_descendant = true;
        self
    }

    /// Fill in what has no method of its own. Only the last call counts.
    fn a11y_synthetic_children(
        mut self,
        f: impl FnOnce(&mut A11ySubtreeBuilder) + 'static,
    ) -> Self {
        self.interactivity().aria.extra = Some(Box::new(f));
        self
    }

    /// Nothing to do: Coffee presses an element for a screen reader by
    /// clicking it, which [`on_click`](Self::on_click) hears.
    fn on_a11y_action(
        self,
        _action: accesskit::Action,
        _listener: impl Fn(Option<&()>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self
    }
}

impl InteractiveElement for Div {
    fn interactivity(&mut self) -> &mut Interactivity {
        &mut self.interactivity
    }
}

impl<E: InteractiveElement> InteractiveElement for Stateful<E> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.0.interactivity()
    }
}

impl<E: InteractiveElement> StatefulInteractiveElement for Stateful<E> {}

impl Interactivity {
    fn write_a11y_info(&self, node: &mut Node) {
        for set in &self.aria.set {
            set(node);
        }
        if !self.clicks.is_empty() {
            node.add_action(accesskit::Action::Click);
        }
        if self.is_focusable() {
            node.add_action(accesskit::Action::Focus);
        }
    }

    fn is_focusable(&self) -> bool {
        self.focus.is_some() || self.tab_index.is_some()
    }

    fn build(
        mut self,
        children: Vec<AnyElement>,
        b: &mut Builder,
        window: &mut Window,
        cx: &mut App,
    ) -> Built {
        let mut id = self.id.as_ref().map(|id| b.child_id(id));
        let focus = self.resolve_focus(id.as_deref(), window, cx);
        let focus_id = focus.as_ref().map(FocusHandle::id);

        // Style.
        let mut style = std::mem::take(&mut self.style);
        if let Some((group, over)) = &self.group_hover {
            if window.hovered_group.as_deref() == Some(group) {
                style.refine(over);
            }
        }
        if let (Some(over), true) = (&self.files_over, window.files_over) {
            style.refine(over);
        }
        let focused = focus_id.is_some() && focus_id == window.focus_id();
        if let (Some(over), true) = (&self.focus_style, focused) {
            style.refine(over);
        }
        if let (Some(over), true, true) = (
            &self.focus_visible_style,
            focused,
            window.last_input_was_keyboard(),
        ) {
            style.refine(over);
        }
        let text = b.text.inherit(&style);

        // Keys.
        let takes_keys = focus.is_some()
            || self.context.is_some()
            || !self.actions.is_empty()
            || !self.key_down.is_empty();
        let key_node = takes_keys.then(|| {
            b.frame.nodes.push(KeyNode {
                parent: Some(b.key_parent),
                focus: focus_id,
                context: self.context.take(),
                actions: std::mem::take(&mut self.actions),
                key_down: std::mem::take(&mut self.key_down),
                clicks: self.clicks.clone(),
            });
            b.frame.nodes.len() - 1
        });
        if let Some(focus) = &focus {
            b.frame.focusables.push(focus.clone());
        }
        if let Some(listener) = self.drop.take() {
            b.frame.drop = Some(listener);
        }

        // Screen readers.
        let a11y = match (self.aria.role, &id) {
            (Some(role), Some(id)) => {
                let mut node = Node::new(role);
                self.write_a11y_info(&mut node);
                if let Some(extra) = self.aria.extra.take() {
                    extra(&mut A11ySubtreeBuilder(&mut node));
                }
                let index = b.describe(node, id.clone(), focus_id);
                let around = b.frame.path(b.key_parent);
                let focused = window.focus_id();
                if self.aria.active_descendant
                    && focused.is_some()
                    && around
                        .iter()
                        .any(|node| b.frame.nodes[*node].focus == focused)
                {
                    b.frame.active_descendant = Some(index);
                }
                Some(index)
            }
            _ => None,
        };
        if let Some(id) = &id {
            b.frame.live_ids.insert(id.clone());
        }

        // Children.
        let outer_text = std::mem::replace(&mut b.text, text.clone());
        let outer_key = b.key_parent;
        let outer_a11y = b.a11y_parent;
        b.key_parent = key_node.unwrap_or(outer_key);
        b.a11y_parent = a11y.or(outer_a11y);
        let outer_path = id.clone().map(|id| std::mem::replace(&mut b.path, id));
        let mut built_children: Vec<Built> = children
            .into_iter()
            .map(|child| child.0.build(b, window, cx))
            .collect();
        if let Some(path) = outer_path {
            b.path = path;
        }
        b.text = outer_text;
        b.key_parent = outer_key;
        b.a11y_parent = outer_a11y;

        // Scrolling.
        let scrolls = [style.overflow_x, style.overflow_y].contains(&Some(Overflow::Scroll));
        let scroll = match (&id, scrolls) {
            (Some(id), true) => {
                let handle = self.scroll.take().unwrap_or_else(|| {
                    let state = window.element_state.entry(format!("{id}#scroll"));
                    b.frame.live_ids.insert(format!("{id}#scroll"));
                    let handle = state.or_insert_with(|| Box::new(ScrollHandle::new()));
                    handle
                        .downcast_ref::<ScrollHandle>()
                        .cloned()
                        .unwrap_or_default()
                });
                let wanted = handle.0.borrow().wanted_child;
                if let Some((ix, child)) =
                    wanted.and_then(|ix| Some((ix, built_children.get_mut(ix)?)))
                {
                    let child = b.measure(child, || format!("{id}/@{ix}"));
                    handle.reveal(window.measured.get(&child), window.measured.get(id));
                    b.frame.measure.push(id.clone());
                }
                b.frame.scrolls.push((id.clone(), handle.clone()));
                Some(handle)
            }
            (None, true) => panic!("a scrolling element needs an id"),
            _ => None,
        };

        if self.drag_move.is_some() && id.is_none() {
            // Its place is looked up by id while something is dragged.
            id = Some(b.next_id("follows-drag"));
        }

        Built {
            kind: Kind::Box,
            style,
            text,
            hover: self.hover,
            active: self.active,
            children: built_children,
            clicks: self.clicks,
            presses: self.presses,
            hovers: self.hovers,
            group: self.group.map(|group| group.to_string()),
            focus,
            scroll,
            drag: self.drag,
            drag_move: self.drag_move,
            tooltip: self.tooltip,
            occlude: self.occlude,
            window_drag: self.window_drag,
            a11y,
            id,
        }
    }

    fn resolve_focus(
        &self,
        id: Option<&str>,
        window: &mut Window,
        cx: &App,
    ) -> Option<FocusHandle> {
        if let Some(handle) = &self.focus {
            return Some(handle.clone());
        }
        if !self.is_focusable() {
            return None;
        }
        let state = window
            .element_state
            .entry(id?.to_string())
            .or_insert_with(|| Box::new(cx.focus_handle()));
        let handle = state.downcast_ref::<FocusHandle>()?.clone();
        Some(
            handle
                .tab_index(self.tab_index.unwrap_or(0))
                .tab_stop(self.tab_stop.unwrap_or(true)),
        )
    }
}

impl Build for Div {
    fn build(self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        self.interactivity.build(self.children, b, window, cx)
    }
}

impl Build for Stateful<Div> {
    fn build(self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        Box::new(self.0).build(b, window, cx)
    }
}

impl Element for Stateful<Div> {
    fn a11y_role(&self) -> Option<Role> {
        self.0.interactivity.aria.role
    }

    fn write_a11y_info(&self, node: &mut Node) {
        self.0.interactivity.write_a11y_info(node);
    }
}

// ---------------------------------------------------------------------------
// Icons
// ---------------------------------------------------------------------------

/// An SVG drawn in the text colour.
pub struct Svg {
    path: &'static str,
    style: Style,
    transformation: Transformation,
}

pub fn svg() -> Svg {
    Svg {
        path: "",
        style: Style::default(),
        transformation: Transformation::rotate(crate::radians(0.0)),
    }
}

impl Svg {
    pub fn path(mut self, path: &'static str) -> Self {
        self.path = path;
        self
    }

    pub fn with_transformation(mut self, transformation: Transformation) -> Self {
        self.transformation = transformation;
        self
    }
}

impl Styled for Svg {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl Build for Svg {
    fn build(self: Box<Self>, b: &mut Builder, _: &mut Window, cx: &mut App) -> Built {
        let bytes = cx.assets.load(self.path).ok().flatten().unwrap_or_default();
        let text = b.text.inherit(&self.style);
        let mut built = Built::new(Kind::Icon(bytes, self.path, self.transformation), text);
        built.style = self.style;
        built
    }
}

// ---------------------------------------------------------------------------
// Text fields
// ---------------------------------------------------------------------------

/// What a one-line text field shows.
pub(crate) struct Field {
    pub value: SharedString,
    pub placeholder: SharedString,
    pub placeholder_color: crate::Hsla,
    pub caret: crate::Hsla,
    pub selection: crate::Hsla,
    pub on_change: TextListener,
}

/// Coffee's own text field, with the system's editing keys, input methods and
/// undo. The element around it tracks `focus`.
pub struct TextField {
    focus: FocusHandle,
    field: Field,
}

pub fn text_field(
    focus: &FocusHandle,
    value: impl Into<SharedString>,
    on_change: impl Fn(&str, &mut Window, &mut App) + 'static,
) -> TextField {
    TextField {
        focus: focus.clone(),
        field: Field {
            value: value.into(),
            placeholder: SharedString::default(),
            placeholder_color: crate::transparent_black(),
            caret: crate::transparent_black(),
            selection: crate::transparent_black(),
            on_change: Rc::new(on_change),
        },
    }
}

impl TextField {
    pub fn placeholder(mut self, text: impl Into<SharedString>, color: crate::Hsla) -> Self {
        self.field.placeholder = text.into();
        self.field.placeholder_color = color;
        self
    }

    pub fn caret(mut self, caret: crate::Hsla, selection: crate::Hsla) -> Self {
        self.field.caret = caret;
        self.field.selection = selection;
        self
    }
}

impl Build for TextField {
    fn build(self: Box<Self>, b: &mut Builder, _: &mut Window, _: &mut App) -> Built {
        let id = format!("{}/field-{}", b.path, self.focus.id());
        let field = Rc::new(self.field);
        b.frame.live_ids.insert(id.clone());
        b.frame
            .fields
            .push((self.focus.id(), id.clone(), field.clone()));
        let mut built = Built::new(Kind::Field(field), b.text.clone());
        built.id = Some(id);
        built.focus = Some(self.focus);
        built
    }
}

// ---------------------------------------------------------------------------
// Scrolling
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct ScrollState {
    /// How far the content has moved: 0 or less.
    pub offset: Point<Pixels>,
    /// How much does not fit.
    pub max_offset: Point<Pixels>,
    pub bounds: Bounds<Pixels>,
    /// Move there with the next frame.
    pub moved: bool,
    wanted_child: Option<usize>,
}

/// Reads and moves a scrolling element.
#[derive(Clone, Default)]
pub struct ScrollHandle(pub(crate) Rc<RefCell<ScrollState>>);

impl ScrollHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn offset(&self) -> Point<Pixels> {
        self.0.borrow().offset
    }

    pub fn max_offset(&self) -> Point<Pixels> {
        self.0.borrow().max_offset
    }

    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().bounds
    }

    pub fn set_offset(&self, offset: Point<Pixels>) {
        let mut state = self.0.borrow_mut();
        state.offset = offset;
        state.moved = true;
    }

    /// Scroll as little as needed to show child `ix`.
    pub fn scroll_to_item(&self, ix: usize) {
        self.0.borrow_mut().wanted_child = Some(ix);
    }

    /// Scroll to the wanted child, once it and the container have a place.
    fn reveal(&self, child: Option<&Bounds<Pixels>>, container: Option<&Bounds<Pixels>>) {
        let (Some(child), Some(container)) = (child, container) else {
            return;
        };
        let height = self.bounds().size.height;
        if height <= px(0.0) {
            return;
        }
        self.0.borrow_mut().wanted_child = None;
        let top = child.origin.y - container.origin.y;
        let bottom = top + child.size.height;
        let offset = self.offset();
        let shown = -offset.y;
        if top < shown {
            self.set_offset(point(offset.x, -top));
        } else if bottom > shown + height {
            self.set_offset(point(offset.x, height - bottom));
        }
    }
}

/// Where a list row goes when it is scrolled to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollStrategy {
    Top,
    Bottom,
}

#[derive(Default)]
pub struct UniformListScrollState {
    pub base_handle: ScrollHandle,
    /// The list's own size as last laid out, as `item`. The odd name is
    /// GPUI's.
    pub last_item_size: Option<ItemSize>,
    wanted: Option<(usize, ScrollStrategy)>,
    row_height: Option<f32>,
}

#[derive(Clone, Copy, Debug)]
pub struct ItemSize {
    pub item: Size<Pixels>,
}

/// Reads and moves a [`uniform_list`].
#[derive(Clone, Default)]
pub struct UniformListScrollHandle(pub Rc<RefCell<UniformListScrollState>>);

impl UniformListScrollHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Show row `ix`, if it is out of view.
    pub fn scroll_to_item(&self, ix: usize, strategy: ScrollStrategy) {
        self.0.borrow_mut().wanted = Some((ix, strategy));
    }
}

/// Rows built before the height of one is known.
const FIRST_ROWS: usize = 60;
/// Rows kept above and below the visible ones.
const OVERSCAN: usize = 2;

/// Which rows to build: the visible ones and a few around them.
fn visible_rows(
    count: usize,
    row_height: Option<f32>,
    scrolled: f32,
    viewport: f32,
) -> Range<usize> {
    let Some(height) = row_height.filter(|height| *height > 0.0 && viewport > 0.0) else {
        return 0..count.min(FIRST_ROWS);
    };
    let first = (scrolled.max(0.0) / height) as usize;
    let last = ((scrolled.max(0.0) + viewport) / height).ceil() as usize;
    first.saturating_sub(OVERSCAN).min(count)..(last + OVERSCAN).min(count)
}

/// The scroll position that shows row `ix` of `count`, or `None` if it is in
/// view. `viewport` is the height inside the list's padding.
fn position_for_row(
    (ix, count): (usize, usize),
    strategy: ScrollStrategy,
    height: f32,
    scrolled: f32,
    viewport: f32,
) -> Option<f32> {
    let top = ix as f32 * height;
    let bottom = top + height;
    if top >= scrolled && bottom <= scrolled + viewport {
        return None;
    }
    let most = (count as f32 * height - viewport).max(0.0);
    Some(match strategy {
        ScrollStrategy::Top => top.clamp(0.0, most),
        ScrollStrategy::Bottom => (bottom - viewport).clamp(0.0, most),
    })
}

type RowsFn = Box<dyn FnOnce(Range<usize>, &mut Window, &mut App) -> Vec<AnyElement>>;

/// A scrolling list of rows of one height. Only the visible ones are built.
pub struct UniformList {
    id: ElementId,
    count: usize,
    rows: RowsFn,
    style: Style,
    scroll: Option<UniformListScrollHandle>,
    presses: Vec<(MouseButton, PressListener)>,
}

pub fn uniform_list<R: IntoElement>(
    id: impl Into<ElementId>,
    count: usize,
    rows: impl Fn(Range<usize>, &mut Window, &mut App) -> Vec<R> + 'static,
) -> UniformList {
    UniformList {
        id: id.into(),
        count,
        rows: Box::new(move |range, window, cx| {
            let rows = rows(range, window, cx).into_iter();
            rows.map(IntoElement::into_any_element).collect()
        }),
        style: Style::default(),
        scroll: None,
        presses: Vec::new(),
    }
}

impl UniformList {
    pub fn on_mouse_down(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.presses.push((button, Rc::new(listener)));
        self
    }

    pub fn track_scroll(mut self, handle: &UniformListScrollHandle) -> Self {
        self.scroll = Some(handle.clone());
        self
    }
}

impl Styled for UniformList {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl Build for UniformList {
    fn build(mut self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        let id = b.child_id(&self.id);
        let handle = self.scroll.take().unwrap_or_default();
        let first_row = format!("{id}/#0");
        let mut state = handle.0.borrow_mut();
        if let Some(row) = window.measured.get(&first_row) {
            state.row_height = Some(row.size.height.0);
        }
        let base = state.base_handle.clone();
        let viewport = base.bounds().size.height.0;
        state.last_item_size = (viewport > 0.0).then(|| ItemSize {
            item: base.bounds().size,
        });
        let padding = self.style.pad_top.unwrap_or(0.0) + self.style.pad_bottom.unwrap_or(0.0);
        if let (Some((ix, strategy)), Some(height), true) =
            (state.wanted, state.row_height, viewport > 0.0)
        {
            state.wanted = None;
            let ix = ix.min(self.count.saturating_sub(1));
            let scrolled = -base.offset().y.0;
            let row = (ix, self.count);
            let inner = viewport - padding;
            if let Some(to) = position_for_row(row, strategy, height, scrolled, inner) {
                base.set_offset(point(base.offset().x, px(-to)));
            }
        }
        let row_height = state.row_height;
        drop(state);

        let range = visible_rows(self.count, row_height, -base.offset().y.0, viewport);
        let height = row_height.unwrap_or(0.0);
        let (above, below) = (range.start, self.count - range.end);
        let elements = (self.rows)(range.clone(), window, cx);
        let text = b.text.inherit(&self.style);
        let outer_text = std::mem::replace(&mut b.text, text.clone());
        let rows: Vec<Built> = b.enter(id.clone(), |b| {
            let rows = elements.into_iter().map(|row| row.0.build(b, window, cx));
            rows.collect()
        });
        b.text = outer_text;

        let spacer = |rows: usize| {
            let mut spacer = Built::new(Kind::Box, TextStyle::default());
            spacer.style = Style::default().h(px(rows as f32 * height)).flex_none();
            spacer
        };
        let mut children = vec![spacer(above)];
        for (offset, row) in rows.into_iter().enumerate() {
            let mut slot = Built::new(Kind::Box, text.clone());
            slot.style = Style::default().w_full().flex_none();
            slot.children.push(row);
            if range.start + offset == 0 {
                b.measure(&mut slot, || first_row.clone());
            }
            children.push(slot);
        }
        children.push(spacer(below));

        b.frame.live_ids.insert(id.clone());
        b.frame.scrolls.push((id.clone(), base.clone()));
        let mut built = Built::new(Kind::Box, text);
        built.style = self.style;
        built.style.overflow_y = Some(Overflow::Scroll);
        built.children = children;
        built.scroll = Some(base);
        built.presses = self.presses;
        built.id = Some(id);
        built
    }
}

// ---------------------------------------------------------------------------
// Overlays
// ---------------------------------------------------------------------------

/// Draws its child over everything else in the window.
pub struct Deferred {
    child: AnyElement,
    priority: usize,
}

pub fn deferred(child: impl IntoElement) -> Deferred {
    Deferred {
        child: child.into_any_element(),
        priority: 0,
    }
}

impl Deferred {
    /// Above other deferred elements with a lower priority.
    pub fn with_priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }
}

impl Build for Deferred {
    fn build(self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        let child = self.child.0.build(b, window, cx);
        b.deferred.push((self.priority, child));
        let mut nothing = Built::new(Kind::Box, TextStyle::default());
        nothing.style.absolute = Some(true);
        nothing
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    TopLeft,
}

/// Puts its child at a point of the window, moved as far as needed to fit in.
pub struct Anchored {
    child: Option<AnyElement>,
    position: Point<Pixels>,
    margin: Pixels,
}

pub fn anchored() -> Anchored {
    Anchored {
        child: None,
        position: Point::default(),
        margin: px(0.0),
    }
}

impl Anchored {
    pub fn position(mut self, position: Point<Pixels>) -> Self {
        self.position = position;
        self
    }

    /// The corner of the child that goes to the position.
    pub fn anchor(self, anchor: Anchor) -> Self {
        let Anchor::TopLeft = anchor;
        self
    }

    pub fn snap_to_window_with_margin(mut self, margin: Pixels) -> Self {
        self.margin = margin;
        self
    }
}

impl ParentElement for Anchored {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
        self.child = children.into_iter().last();
    }
}

/// Where a child of `length` starts so it ends inside `window`.
fn snap(at: f32, length: f32, window: f32, margin: f32) -> f32 {
    at.min(window - margin - length).max(margin)
}

impl Build for Anchored {
    fn build(mut self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        let id = b.next_id("anchored");
        let mut built = Built::new(Kind::Box, b.text.clone());
        if let Some(child) = self.child.take() {
            built.children.push(child.0.build(b, window, cx));
        }
        let size = window.measured.get(&id).map(|bounds| bounds.size);
        let fit = size.unwrap_or_default();
        let (view, margin) = (window.viewport, self.margin.0);
        built.style = Style::default()
            .absolute()
            .left(px(snap(
                self.position.x.0,
                fit.width.0,
                view.width.0,
                margin,
            )))
            .top(px(snap(
                self.position.y.0,
                fit.height.0,
                view.height.0,
                margin,
            )))
            // Not seen before its size is known: it may have to move.
            .opacity(if size.is_some() { 1.0 } else { 0.0 });
        b.measure(&mut built, || id);
        built
    }
}

// ---------------------------------------------------------------------------
// Animation
// ---------------------------------------------------------------------------

/// How long something moves, and how it speeds up and slows down.
pub struct Animation {
    pub duration: Duration,
    repeat: bool,
    easing: Rc<dyn Fn(f32) -> f32>,
}

impl Animation {
    pub fn new(duration: Duration) -> Self {
        Animation {
            duration,
            repeat: false,
            easing: Rc::new(|t| t),
        }
    }

    pub fn repeat(mut self) -> Self {
        self.repeat = true;
        self
    }

    pub fn with_easing(mut self, easing: impl Fn(f32) -> f32 + 'static) -> Self {
        self.easing = Rc::new(easing);
        self
    }

    /// How far along it is after `elapsed`, and whether it goes on.
    fn progress(&self, elapsed: Duration) -> (f32, bool) {
        let t = elapsed.as_secs_f32() / self.duration.as_secs_f32();
        match (self.repeat, t) {
            (true, t) if t.is_finite() => ((self.easing)(t.fract()), true),
            (false, t) if t < 1.0 => ((self.easing)(t), true),
            _ => ((self.easing)(1.0), false),
        }
    }
}

pub trait AnimationExt: Sized {
    /// Change the element with `animator` as the animation goes from 0 to 1.
    /// It starts when `id` first appears.
    fn with_animation(
        self,
        id: impl Into<ElementId>,
        animation: Animation,
        animator: impl Fn(Self, f32) -> Self + 'static,
    ) -> AnimationElement<Self> {
        AnimationElement {
            id: id.into(),
            element: self,
            animation,
            animator: Box::new(animator),
        }
    }
}

impl<E: IntoElement + 'static> AnimationExt for E {}

pub struct AnimationElement<E> {
    id: ElementId,
    element: E,
    animation: Animation,
    animator: Box<dyn Fn(E, f32) -> E>,
}

impl<E: IntoElement + 'static> Build for AnimationElement<E> {
    fn build(self: Box<Self>, b: &mut Builder, window: &mut Window, cx: &mut App) -> Built {
        let id = b.child_id(&self.id);
        b.frame.live_ids.insert(format!("{id}#start"));
        let started = window
            .element_state
            .entry(format!("{id}#start"))
            .or_insert_with(|| Box::new(Instant::now()));
        let elapsed = started
            .downcast_ref()
            .map_or(Duration::ZERO, Instant::elapsed);
        let (delta, goes_on) = self.animation.progress(elapsed);
        b.frame.animating |= goes_on;
        let element = (self.animator)(self.element, delta).into_any_element();
        b.enter(id, |b| element.0.build(b, window, cx))
    }
}

impl<E: IntoElement + 'static> IntoElement for AnimationElement<E> {
    fn into_any_element(self) -> AnyElement {
        AnyElement(Box::new(self))
    }
}

// ---------------------------------------------------------------------------
// Conditions
// ---------------------------------------------------------------------------

/// Conditions in a chain of methods.
pub trait FluentBuilder: Sized {
    fn when(self, condition: bool, then: impl FnOnce(Self) -> Self) -> Self {
        if condition {
            then(self)
        } else {
            self
        }
    }

    fn when_some<T>(self, option: Option<T>, then: impl FnOnce(Self, T) -> Self) -> Self {
        match option {
            Some(value) => then(self, value),
            None => self,
        }
    }

    fn map<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}

impl<E: IntoElement> FluentBuilder for E {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_builds_the_visible_rows_and_a_few_more() {
        assert_eq!(visible_rows(5000, None, 0.0, 600.0), 0..60);
        assert_eq!(visible_rows(5, None, 0.0, 600.0), 0..5);
        assert_eq!(visible_rows(5000, Some(50.0), 0.0, 600.0), 0..14);
        assert_eq!(visible_rows(5000, Some(50.0), 1025.0, 600.0), 18..35);
        // Bouncing past the top, and a list that just got shorter.
        assert_eq!(visible_rows(5000, Some(50.0), -40.0, 600.0), 0..14);
        assert_eq!(visible_rows(10, Some(50.0), 9000.0, 600.0), 10..10);
    }

    #[test]
    fn scrolling_to_a_row_moves_only_when_it_is_out_of_view() {
        let to = |ix, strategy| position_for_row((ix, 10), strategy, 50.0, 100.0, 200.0);
        assert_eq!(to(3, ScrollStrategy::Top), None);
        assert_eq!(to(1, ScrollStrategy::Top), Some(50.0));
        assert_eq!(to(9, ScrollStrategy::Bottom), Some(300.0));
        assert_eq!(to(6, ScrollStrategy::Top), Some(300.0));
        assert_eq!(to(9, ScrollStrategy::Top), Some(300.0), "not past the end");
    }

    #[test]
    fn a_menu_moves_into_the_window() {
        assert_eq!(snap(100.0, 200.0, 1000.0, 8.0), 100.0);
        assert_eq!(snap(900.0, 200.0, 1000.0, 8.0), 792.0);
        assert_eq!(
            snap(900.0, 2000.0, 1000.0, 8.0),
            8.0,
            "its start stays in view"
        );
    }

    #[test]
    fn a_oneshot_animation_ends_and_a_repeating_one_does_not() {
        let once = Animation::new(Duration::from_millis(100));
        assert_eq!(once.progress(Duration::from_millis(50)), (0.5, true));
        assert_eq!(once.progress(Duration::from_millis(100)), (1.0, false));
        let still = Animation::new(Duration::ZERO);
        assert_eq!(still.progress(Duration::ZERO), (1.0, false));
        let again = Animation::new(Duration::from_millis(100)).repeat();
        assert!(again.progress(Duration::from_millis(250)).1);
    }

    #[test]
    fn generated_ids_do_not_collide_for_siblings() {
        use crate::app::AppContext as _;
        struct DragTag;
        struct Siblings {
            f1: FocusHandle,
            f2: FocusHandle,
        }
        impl Render for Siblings {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .child(div().on_drag_move(|_: &DragMoveEvent<DragTag>, _, _| {}))
                    .child(div().on_drag_move(|_: &DragMoveEvent<DragTag>, _, _| {}))
                    .child(text_field(&self.f1, "", |_, _, _| {}))
                    .child(text_field(&self.f2, "", |_, _, _| {}))
                    .child(anchored().child(div()))
                    .child(anchored().child(div()))
            }
        }

        let app = App::new(Rc::new(()), true);
        let handle = app
            .borrow_mut()
            .open_window_now(crate::WindowOptions::default(), |_, cx| {
                let (f1, f2) = (cx.focus_handle(), cx.focus_handle());
                cx.new(|_| Siblings { f1, f2 })
            });
        let app_ref = app.borrow();
        let window = app_ref.windows.get(&handle.id).unwrap().as_ref().unwrap();
        let root = window.frame.root.as_ref().unwrap();
        let ids: Vec<&str> = root
            .children
            .iter()
            .map(|c| c.id.as_deref().expect("generated id"))
            .collect();
        let unique: HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "sibling ids collided: {ids:?}");
    }

    #[test]
    fn focus_visible_applies_without_focus_style_and_only_for_keyboard_focus() {
        use crate::app::AppContext as _;
        use crate::geometry::hsla;
        use crate::input::{KeyDownEvent, Keystroke};

        let ring = hsla(0.6, 0.8, 0.5, 1.0);
        let plain_focus = hsla(0.1, 0.8, 0.5, 1.0);

        struct View {
            only_visible: FocusHandle,
            both: FocusHandle,
            ring: crate::geometry::Hsla,
            plain_focus: crate::geometry::Hsla,
        }
        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let ring = self.ring;
                let plain = self.plain_focus;
                div()
                    // Child 0: only `focus_visible`, no `.focus(...)`.
                    .child(
                        div()
                            .id("only-visible")
                            .track_focus(&self.only_visible)
                            .focus_visible(move |s| s.border_color(ring).border_2()),
                    )
                    // Child 1: both `.focus(...)` and `.focus_visible(...)`.
                    .child(
                        div()
                            .id("both")
                            .track_focus(&self.both)
                            .focus(move |s| s.border_color(plain).border_1())
                            .focus_visible(move |s| s.border_color(ring).border_2()),
                    )
                    // Child 2: not focusable at all (must never match even when window focus is None).
                    .child(
                        div()
                            .id("unfocusable")
                            .focus_visible(move |s| s.border_color(ring).border_2()),
                    )
            }
        }

        let app = App::new(Rc::new(()), true);
        let mut only_visible_handle = None;
        let mut both_handle = None;
        let handle = app
            .borrow_mut()
            .open_window_now(crate::WindowOptions::default(), |_, cx| {
                let f1 = cx.focus_handle();
                let f2 = cx.focus_handle();
                only_visible_handle = Some(f1.clone());
                both_handle = Some(f2.clone());
                cx.new(|_| View {
                    only_visible: f1,
                    both: f2,
                    ring,
                    plain_focus,
                })
            });
        let only_visible = only_visible_handle.unwrap();
        let both = both_handle.unwrap();

        let border_color = |child_ix: usize| {
            let app_ref = app.borrow();
            let window = app_ref.windows.get(&handle.id).unwrap().as_ref().unwrap();
            window.frame.root.as_ref().unwrap().children[child_ix]
                .style
                .border_color
        };

        // Initially unfocused (window.focus_id() == None): nothing gets focus_visible,
        // even after a keyboard event flips `last_input_was_key` to true.
        app.borrow_mut().update_window(handle.id, |window, cx| {
            let event = KeyDownEvent {
                keystroke: Keystroke::parse("tab").unwrap(),
                is_held: false,
            };
            window.key_down(&event, cx);
            assert!(window.is_dirty(), "keyboard modality switch should refresh");
            window.draw(cx);
        });
        assert_eq!(border_color(0), None);
        assert_eq!(border_color(2), None);

        // Focus `only-visible` via keyboard -> focus_visible applies WITHOUT `.focus(...)`.
        app.borrow_mut().update_window(handle.id, |window, cx| {
            window.focus(&only_visible, cx);
            window.draw(cx);
        });
        assert_eq!(border_color(0), Some(ring));
        assert_eq!(border_color(1), None);

        // Mouse input clears `last_input_was_key` and marks the window dirty.
        app.borrow_mut().update_window(handle.id, |window, cx| {
            window.set_last_input_was_key(false);
            assert!(window.is_dirty(), "mouse modality switch should refresh");
            window.draw(cx);
        });
        assert_eq!(border_color(0), None);

        // Focus `both` with mouse modality -> `.focus(...)` applies, `.focus_visible(...)` does not.
        app.borrow_mut().update_window(handle.id, |window, cx| {
            window.focus(&both, cx);
            window.draw(cx);
        });
        assert_eq!(border_color(1), Some(plain_focus));

        // Keyboard input on `both` -> `.focus_visible(...)` overrides `.focus(...)`.
        app.borrow_mut().update_window(handle.id, |window, cx| {
            let event = KeyDownEvent {
                keystroke: Keystroke::parse("down").unwrap(),
                is_held: false,
            };
            window.key_down(&event, cx);
            assert!(window.is_dirty());
            window.draw(cx);
        });
        assert_eq!(border_color(1), Some(ring));
    }
}
