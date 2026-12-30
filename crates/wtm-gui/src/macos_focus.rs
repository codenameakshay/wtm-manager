//! Tells VoiceOver which control has the keyboard, on macOS.
//!
//! gpui 0.3.0 connects AccessKit to the window's content view. macOS asks the
//! view inside it instead, `GPUIView`, which answers that the window has the
//! focus (<https://github.com/zed-industries/gpui/issues/201>). This passes its
//! two questions on. Remove this module once gpui answers them; until then
//! `class_addMethod` leaves a method that gpui already has alone.

use std::ptr;

use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, msg_send, sel};
use objc2_foundation::NSPoint;

/// The content view, or null.
unsafe fn content_view(view: &AnyObject) -> *mut AnyObject {
    msg_send![view, superview]
}

unsafe extern "C-unwind" fn focused_element(view: &AnyObject, _: Sel) -> *mut AnyObject {
    let found: *mut AnyObject = match content_view(view).as_ref() {
        Some(parent) => msg_send![parent, accessibilityFocusedUIElement],
        None => ptr::null_mut(),
    };
    if found.is_null() {
        msg_send![super(view, class!(NSView)), accessibilityFocusedUIElement]
    } else {
        found
    }
}

unsafe extern "C-unwind" fn element_at(view: &AnyObject, _: Sel, at: NSPoint) -> *mut AnyObject {
    let found: *mut AnyObject = match content_view(view).as_ref() {
        Some(parent) => msg_send![parent, accessibilityHitTest: at],
        None => ptr::null_mut(),
    };
    if found.is_null() {
        msg_send![super(view, class!(NSView)), accessibilityHitTest: at]
    } else {
        found
    }
}

/// Call once, before the first window opens.
pub fn install() {
    let Some(class) = AnyClass::get(c"GPUIView") else {
        return;
    };
    let class = ptr::from_ref(class).cast_mut();
    // SAFETY: the functions have the signatures of the methods they become, as
    // the type strings say: an object, and a point for the second.
    unsafe {
        let focused: Imp = std::mem::transmute(focused_element as *const ());
        class_addMethod(
            class,
            sel!(accessibilityFocusedUIElement),
            focused,
            c"@@:".as_ptr(),
        );
        let at: Imp = std::mem::transmute(element_at as *const ());
        class_addMethod(
            class,
            sel!(accessibilityHitTest:),
            at,
            c"@@:{CGPoint=dd}".as_ptr(),
        );
    }
}

/// Call once a window has opened, outside of any `App` update.
///
/// A new window gets the keyboard before gpui has connected AccessKit, which
/// then goes on to report no focus until the user leaves the app and comes
/// back. This gives gpui the message again.
pub fn window_opened() {
    // SAFETY: runs on the main thread, and gpui ignores the notification that
    // `windowDidBecomeKey:` usually comes with.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let window: *mut AnyObject = msg_send![app, keyWindow];
        let Some(window) = window.as_ref() else {
            return;
        };
        let responds: bool = msg_send![window, respondsToSelector: sel!(windowDidBecomeKey:)];
        if responds {
            let none: *mut AnyObject = ptr::null_mut();
            let _: () = msg_send![window, windowDidBecomeKey: none];
        }
    }
}
