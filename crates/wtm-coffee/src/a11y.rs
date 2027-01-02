//! What a screen reader gets: roles and states for Coffee's elements, and the
//! two things Coffee leaves out. It reports the keyboard only for text fields,
//! and it has no live regions.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::CStr;

use accesskit::{Live, Node, Role, Toggled};
use objc2::ffi::{class_getInstanceMethod, method_setImplementation};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, msg_send, sel};
use objc2_foundation::{NSArray, NSString};

use crate::element::Frame;

/// Coffee's role for `role`, and the macOS subrole that narrows it.
fn coffee_role(role: Role) -> (coffee::Role, Option<&'static str>) {
    use coffee::Role as C;
    match role {
        Role::Button => (C::Button, None),
        Role::CheckBox => (C::Checkbox, None),
        Role::RadioButton => (C::Radio, None),
        Role::RadioGroup => (C::Other("AXRadioGroup"), None),
        Role::Tab => (C::Radio, Some("AXTabButton")),
        Role::TabList => (C::TabGroup, None),
        Role::ListBox => (C::List, None),
        Role::ListBoxOption => (C::Row, None),
        Role::Tree => (C::Outline, None),
        Role::TreeItem => (C::Row, Some("AXOutlineRow")),
        Role::Heading => (C::Other("AXHeading"), None),
        Role::Label => (C::StaticText, None),
        Role::Menu => (C::Other("AXMenu"), None),
        Role::MenuItem => (C::Other("AXMenuItem"), None),
        Role::Dialog => (C::Group, Some("AXApplicationDialog")),
        Role::AlertDialog => (C::Group, Some("AXApplicationAlertDialog")),
        Role::Log => (C::Group, Some("AXApplicationLog")),
        Role::Navigation => (C::Group, Some("AXLandmarkNavigation")),
        Role::Main => (C::Group, Some("AXLandmarkMain")),
        Role::Complementary => (C::Group, Some("AXLandmarkComplementary")),
        _ => (C::Group, None),
    }
}

/// Describe `to` as `node` says.
pub(crate) fn describe(mut to: coffee::Node, node: &Node, id: &str) -> coffee::Node {
    if node.is_hidden() {
        return to.ax_hidden();
    }
    let (role, subrole) = coffee_role(node.role());
    to = to.ax(role).ax_id(id);
    if let Some(subrole) = subrole {
        to = to.ax_subrole(subrole);
    }
    match (node.label(), node.description()) {
        (Some(label), Some(more)) => to = to.label(format!("{label}, {more}")),
        (Some(label), None) => to = to.label(label),
        _ => {}
    }
    if let Some(value) = node.value() {
        to = to.ax_value(value);
    }
    if let Some(toggled) = node.toggled() {
        to = to.ax_value(u8::from(toggled == Toggled::True));
    }
    if let Some(selected) = node.is_selected() {
        to = to.ax_selected(selected);
        if node.role() == Role::Tab {
            to = to.ax_value(u8::from(selected));
        }
    }
    if let Some(level) = node.level() {
        to = to.ax_level(level.saturating_sub(1) as _);
    }
    if node.is_disabled() {
        to = to.ax_enabled(false);
    }
    to
}

// ---------------------------------------------------------------------------
// Announcements
// ---------------------------------------------------------------------------

/// Elements a screen reader skips, because they or something around them is
/// hidden.
fn hidden(frame: &Frame) -> Vec<bool> {
    let mut hidden = vec![false; frame.a11y.len()];
    // An element comes after the one it is in.
    for (index, entry) in frame.a11y.iter().enumerate() {
        hidden[index] |= entry.node.is_hidden();
        if hidden[index] {
            for child in &entry.children {
                hidden[*child] = true;
            }
        }
    }
    hidden
}

/// Text a screen reader should say now: live elements that are new or say
/// something else than before. What changes behind a dialog is said when the
/// dialog closes.
pub(crate) fn announcements(
    frame: &Frame,
    spoken: &mut HashMap<String, String>,
) -> Vec<(String, bool)> {
    let mut now = HashMap::new();
    let mut say = Vec::new();
    for (entry, hidden) in frame.a11y.iter().zip(hidden(frame)) {
        let Some(live) = entry.node.live().filter(|live| *live != Live::Off) else {
            continue;
        };
        if hidden {
            if let Some(before) = spoken.remove(&entry.id) {
                now.insert(entry.id.clone(), before);
            }
            continue;
        }
        let text = entry.node.value().or(entry.node.label()).unwrap_or("");
        if !text.is_empty() && spoken.get(&entry.id).is_none_or(|before| before != text) {
            say.push((text.to_string(), live == Live::Assertive));
        }
        now.insert(entry.id.clone(), text.to_string());
    }
    *spoken = now;
    say
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSAccessibilityAnnouncementRequestedNotification: *const NSString;
    static NSAccessibilityFocusedUIElementChangedNotification: *const NSString;
    static NSAccessibilityAnnouncementKey: *const NSString;
    static NSAccessibilityPriorityKey: *const NSString;
    fn NSAccessibilityPostNotification(element: *const AnyObject, name: *const NSString);
    fn NSAccessibilityPostNotificationWithUserInfo(
        element: *const AnyObject,
        name: *const NSString,
        info: *const AnyObject,
    );
}

/// Have the screen reader say `text`, interrupting it when `urgent`.
///
/// # Safety
///
/// `window` is a live `NSWindow`, on the main thread.
pub(crate) unsafe fn announce(window: *const AnyObject, text: &str, urgent: bool) {
    const MEDIUM: isize = 50;
    const HIGH: isize = 90;
    let text = NSString::from_str(text);
    let priority = if urgent { HIGH } else { MEDIUM };
    let priority: *const AnyObject = msg_send![class!(NSNumber), numberWithInteger: priority];
    let values = [std::ptr::from_ref(&*text).cast::<AnyObject>(), priority];
    let keys = [NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey];
    let info: *const AnyObject = msg_send![
        class!(NSDictionary),
        dictionaryWithObjects: values.as_ptr(),
        forKeys: keys.as_ptr(),
        count: 2usize,
    ];
    NSAccessibilityPostNotificationWithUserInfo(
        window,
        NSAccessibilityAnnouncementRequestedNotification,
        info,
    );
}

thread_local! {
    /// What a test says instead of the system.
    static PRETEND: Cell<Option<bool>> = const { Cell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn pretend_screen_reader(running: bool) {
    PRETEND.set(Some(running));
}

/// Whether VoiceOver is on.
pub(crate) fn is_screen_reader_running() -> bool {
    if let Some(pretend) = PRETEND.get() {
        return pretend;
    }
    // SAFETY: a documented property of a shared object, on the main thread.
    unsafe {
        let workspace: *const AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![workspace, isVoiceOverEnabled]
    }
}

// ---------------------------------------------------------------------------
// Keyboard focus
// ---------------------------------------------------------------------------

struct TrackedFocus {
    id: String,
    notified: bool,
}

thread_local! {
    /// Per-view id of the element to report as focused, unless a text field is.
    static FOCUSED: RefCell<HashMap<usize, TrackedFocus>> = RefCell::default();
    static COFFEE_ANSWER: Cell<Option<Imp>> = const { Cell::new(None) };
}

/// The accessibility element with the identifier `id` under `element`.
unsafe fn find(element: &AnyObject, id: &str) -> Option<Retained<AnyObject>> {
    let children: Option<Retained<NSArray<AnyObject>>> = msg_send![element, accessibilityChildren];
    for child in children.iter().flat_map(|children| children.to_vec()) {
        let has_id: bool = msg_send![&*child, respondsToSelector: sel!(accessibilityIdentifier)];
        if has_id {
            let found: Option<Retained<NSString>> = msg_send![&*child, accessibilityIdentifier];
            if found.is_some_and(|found| found.to_string() == id) {
                return Some(child);
            }
        }
        if let Some(found) = find(&child, id) {
            return Some(found);
        }
    }
    None
}

unsafe extern "C-unwind" fn focused_element(view: &AnyObject, name: Sel) -> *mut AnyObject {
    let key = std::ptr::from_ref(view) as usize;
    let id = FOCUSED.with_borrow(|map| map.get(&key).map(|entry| entry.id.clone()));
    if let Some(found) = id.and_then(|id| find(view, &id)) {
        return Retained::autorelease_return(found);
    }
    let Some(answer) = COFFEE_ANSWER.get() else {
        return std::ptr::null_mut();
    };
    let answer: unsafe extern "C-unwind" fn(&AnyObject, Sel) -> *mut AnyObject =
        std::mem::transmute(answer);
    answer(view, name)
}

/// Have Coffee's view answer with [`FOCUSED`] first. Does nothing when a later
/// Coffee names its view or the method differently.
pub(crate) fn install() {
    const VIEW: &CStr = c"CoffeeView";
    let Some(class) = AnyClass::get(VIEW) else {
        return;
    };
    // SAFETY: the new function has the signature of the method it replaces.
    unsafe {
        let method = class_getInstanceMethod(class, sel!(accessibilityFocusedUIElement));
        if method.is_null() || COFFEE_ANSWER.get().is_some() {
            return;
        }
        let ours: Imp = std::mem::transmute(focused_element as *const ());
        COFFEE_ANSWER.set(method_setImplementation(method.cast_mut(), ours));
    }
}

/// Forget the focus tracked for a closed view so a reopened window at the same
/// address starts fresh.
pub(crate) fn window_closed(view: *const AnyObject) {
    if !view.is_null() {
        FOCUSED.with_borrow_mut(|map| map.remove(&(view as usize)));
    }
}

/// Say that the element with identifier `id` has the keyboard, or that Coffee
/// knows better.
///
/// # Safety
///
/// `view` is Coffee's live view, on the main thread.
pub(crate) unsafe fn focus_moved(view: *const AnyObject, id: Option<&str>) {
    let Some(view_ref) = view.as_ref() else {
        return;
    };
    let key = view as usize;
    let before = FOCUSED.with_borrow(|map| {
        map.get(&key)
            .map(|entry| (entry.id.clone(), entry.notified))
    });
    if before.as_ref().map(|(before, _)| before.as_str()) == id
        && (id.is_none() || before.as_ref().is_some_and(|(_, notified)| *notified))
    {
        return;
    }
    let mark = |id: &str, on: bool| {
        let element = find(view_ref, id)?;
        let can: bool = msg_send![&*element, respondsToSelector: sel!(setAccessibilityFocused:)];
        if can {
            let _: () = msg_send![&*element, setAccessibilityFocused: on];
        }
        Some(element)
    };
    if let Some((before_id, _)) = before {
        if Some(before_id.as_str()) != id {
            mark(&before_id, false);
        }
    }
    match id {
        Some(target) => {
            let element = mark(target, true);
            let notified = element.is_some();
            if let Some(element) = element {
                NSAccessibilityPostNotification(
                    &*element,
                    NSAccessibilityFocusedUIElementChangedNotification,
                );
            }
            FOCUSED.with_borrow_mut(|map| {
                map.insert(
                    key,
                    TrackedFocus {
                        id: target.to_string(),
                        notified,
                    },
                );
            });
        }
        None => {
            FOCUSED.with_borrow_mut(|map| map.remove(&key));
        }
    }
}

// ---------------------------------------------------------------------------
// For tests
// ---------------------------------------------------------------------------

/// The tree in the shape of GPUI's `debug_a11y_tree_json`, for the tests that
/// read it.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn tree_json(frame: &Frame, tab_stops: usize) -> String {
    use serde_json::{json, Map, Value};

    let key = |index: usize| format!("n{index:04}");
    let mut nodes = Map::new();
    for (index, entry) in frame.a11y.iter().enumerate() {
        let node = &entry.node;
        let mut aria = Map::new();
        aria.insert("role".into(), json!(format!("{:?}", node.role())));
        let actions: Vec<String> = [accesskit::Action::Click, accesskit::Action::Focus]
            .into_iter()
            .filter(|action| node.supports_action(*action))
            .map(|action| format!("{action:?}"))
            .collect();
        for (name, value) in [
            ("label", node.label().map(Value::from)),
            ("description", node.description().map(Value::from)),
            ("value", node.value().map(Value::from)),
            (
                "keyboard_shortcut",
                node.keyboard_shortcut().map(Value::from),
            ),
            ("placeholder", node.placeholder().map(Value::from)),
            ("selected", node.is_selected().map(Value::from)),
            ("expanded", node.is_expanded().map(Value::from)),
            ("toggled", node.toggled().map(|t| json!(format!("{t:?}")))),
            ("level", node.level().map(Value::from)),
            ("position_in_set", node.position_in_set().map(Value::from)),
            ("size_of_set", node.size_of_set().map(Value::from)),
            ("on_action", (!actions.is_empty()).then(|| json!(actions))),
        ] {
            if let Some(value) = value {
                aria.insert(name.into(), value);
            }
        }
        let children: Vec<String> = entry.children.iter().copied().map(key).collect();
        nodes.insert(
            key(index),
            json!({
                "accesskit_id": crate::element::node_id(&entry.id).to_string(),
                "element_id": entry.id,
                "children": children,
                "aria": aria,
            }),
        );
    }
    let focus = frame.focused.and_then(|focused| {
        let at = frame.a11y.iter().position(|n| n.focus == Some(focused));
        at.map(key)
    });
    json!({
        "root": (!frame.a11y.is_empty()).then(|| key(0)),
        "gpui_focus": focus,
        "active_descendant_focus": frame.active_descendant.map(key),
        "frame": { "tab_stop_count": tab_stops },
        "nodes": nodes,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element::A11yNode;

    fn frame(covered: bool, text: &str) -> Frame {
        let mut pane = Node::new(Role::Main);
        if covered {
            pane.set_hidden();
        }
        let mut status = Node::new(Role::Label);
        status.set_value(text);
        status.set_live(Live::Polite);
        let node = |node, id: &str, children| A11yNode {
            node,
            id: id.to_string(),
            children,
            focus: None,
        };
        Frame {
            a11y: vec![node(pane, "pane", vec![1]), node(status, "status", vec![])],
            ..Frame::default()
        }
    }

    #[test]
    fn live_text_is_said_once_and_not_behind_a_dialog() {
        let mut spoken = HashMap::new();
        let mut say = |covered, text: &str| {
            let said = announcements(&frame(covered, text), &mut spoken);
            said.into_iter().map(|(text, _)| text).collect::<Vec<_>>()
        };
        assert_eq!(say(false, "3 worktrees"), ["3 worktrees"]);
        assert!(say(false, "3 worktrees").is_empty(), "nothing changed");
        assert!(say(true, "2 worktrees").is_empty(), "a dialog covers it");
        assert_eq!(say(false, "2 worktrees"), ["2 worktrees"]);
        assert!(say(true, "2 worktrees").is_empty());
        assert!(
            say(false, "2 worktrees").is_empty(),
            "said before the dialog"
        );
    }

    #[test]
    fn focus_moved_is_per_view_and_retries_when_element_appears_later() {
        unsafe fn make_element(id: &str) -> Retained<AnyObject> {
            let el: *mut AnyObject = msg_send![class!(NSAccessibilityElement), alloc];
            let el: Retained<AnyObject> =
                Retained::from_raw(msg_send![el, init]).expect("NSAccessibilityElement");
            let ident = NSString::from_str(id);
            let _: () = msg_send![&*el, setAccessibilityIdentifier: &*ident];
            el
        }

        unsafe fn set_children(parent: &AnyObject, children: &[&AnyObject]) {
            let ptrs: Vec<*const AnyObject> =
                children.iter().map(|c| std::ptr::from_ref(*c)).collect();
            let array: Retained<AnyObject> = msg_send![
                class!(NSArray),
                arrayWithObjects: ptrs.as_ptr(),
                count: ptrs.len(),
            ];
            let _: () = msg_send![parent, setAccessibilityChildren: &*array];
        }

        unsafe fn is_focused(el: &AnyObject) -> bool {
            msg_send![el, isAccessibilityFocused]
        }

        unsafe {
            let view1 = make_element("view1");
            let child1 = make_element("same-id");
            set_children(&view1, &[&child1]);

            let view2 = make_element("view2");
            let child2 = make_element("same-id");
            set_children(&view2, &[&child2]);

            // Focus same-id in view1, then in view2 (reopened or second window).
            focus_moved(&*view1, Some("same-id"));
            assert!(is_focused(&child1));
            focus_moved(&*view2, Some("same-id"));
            assert!(
                is_focused(&child2),
                "a second or reopened view must still focus its own element with the same id"
            );

            // Focus an id before its element exists in the view, then after it appears.
            focus_moved(&*view1, Some("late-id"));
            let late = make_element("late-id");
            set_children(&view1, &[&child1, &late]);
            focus_moved(&*view1, Some("late-id"));
            assert!(
                is_focused(&late),
                "focus_moved must retry once the element appears in the view"
            );

            // Closing a view forgets its tracked focus so a new element with
            // the same id is focused again after reopen.
            window_closed(&*view1);
            let reopened = make_element("late-id");
            set_children(&view1, &[&reopened]);
            focus_moved(&*view1, Some("late-id"));
            assert!(
                is_focused(&reopened),
                "window_closed must clear tracked focus for a view"
            );
            window_closed(&*view1);
            window_closed(&*view2);
        }
    }
}
