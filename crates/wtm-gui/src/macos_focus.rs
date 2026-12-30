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
use objc2::{class, msg_send, sel, MainThreadMarker};
use objc2_foundation::NSPoint;

fn is_accesskit_subclass(object: &AnyObject) -> bool {
    object
        .class()
        .name()
        .to_bytes()
        .starts_with(b"AccessKitSubclassOf")
}

/// The content view, only while AccessKit's subclass is attached to it.
///
/// Forwarding to a plain `NSView` would bounce back to `GPUIView` and overflow
/// the stack, and checking the subclass also leaves this a no-op once a future
/// gpui attaches AccessKit elsewhere.
unsafe fn accesskit_content_view(view: &AnyObject) -> Option<&AnyObject> {
    let parent: *mut AnyObject = msg_send![view, superview];
    let parent = parent.as_ref()?;
    is_accesskit_subclass(parent).then_some(parent)
}

unsafe extern "C-unwind" fn focused_element(view: &AnyObject, _: Sel) -> *mut AnyObject {
    let found: *mut AnyObject = match accesskit_content_view(view) {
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
    let found: *mut AnyObject = match accesskit_content_view(view) {
        Some(parent) => msg_send![parent, accessibilityHitTest: at],
        None => ptr::null_mut(),
    };
    if found.is_null() {
        msg_send![super(view, class!(NSView)), accessibilityHitTest: at]
    } else {
        found
    }
}

fn install_on_class(class: &AnyClass) {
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

/// Call once, before the first window opens.
pub fn install() {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let Some(class) = AnyClass::get(c"GPUIView") else {
        return;
    };
    install_on_class(class);
}

fn is_gpui_window(window: &AnyObject) -> bool {
    [c"GPUIWindow", c"GPUIPanel"].into_iter().any(|name| {
        let Some(cls) = AnyClass::get(name) else {
            return false;
        };
        // SAFETY: `window` is a valid Objective-C object and `cls` is a live class.
        unsafe { msg_send![window, isKindOfClass: cls] }
    })
}

/// Call once a window has opened, outside of any `App` update.
///
/// A new window gets the keyboard before gpui has connected AccessKit, which
/// then goes on to report no focus until the user leaves the app and comes
/// back. This gives gpui the message again.
pub fn window_opened() {
    if MainThreadMarker::new().is_none() {
        return;
    }
    // SAFETY: verified on the main thread above, checked to be a gpui window
    // whose content view still uses AccessKit's subclass, and gpui ignores the
    // notification that `windowDidBecomeKey:` usually comes with.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let Some(app) = app.as_ref() else {
            return;
        };
        let window: *mut AnyObject = msg_send![app, keyWindow];
        let Some(window) = window.as_ref() else {
            return;
        };
        if !is_gpui_window(window) {
            return;
        }
        let content_view: *mut AnyObject = msg_send![window, contentView];
        let Some(content_view) = content_view.as_ref() else {
            return;
        };
        if !is_accesskit_subclass(content_view) {
            return;
        }
        let responds: bool = msg_send![window, respondsToSelector: sel!(windowDidBecomeKey:)];
        if responds {
            let none: *mut AnyObject = ptr::null_mut();
            let _: () = msg_send![window, windowDidBecomeKey: none];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::runtime::ClassBuilder;
    use objc2_foundation::{NSRect, NSSize};

    #[test]
    fn forwarding_to_plain_nsview_does_not_recurse() {
        let builder = ClassBuilder::new(c"WtmTestPlainForwardView", class!(NSView))
            .expect("unique test class");
        let cls = builder.register();
        install_on_class(cls);

        unsafe {
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 100.0));
            let parent: *mut AnyObject = msg_send![class!(NSView), alloc];
            let parent: *mut AnyObject = msg_send![parent, initWithFrame: frame];
            let child: *mut AnyObject = msg_send![cls, alloc];
            let child: *mut AnyObject = msg_send![child, initWithFrame: frame];
            let _: () = msg_send![parent, addSubview: child];

            // Plain `NSView` superview is not an AccessKit subclass, so
            // forwarding must be skipped instead of bouncing back and
            // overflowing the stack.
            assert!(accesskit_content_view(&*child).is_none());
            let _: *mut AnyObject = msg_send![child, accessibilityFocusedUIElement];
            let _: *mut AnyObject =
                msg_send![child, accessibilityHitTest: NSPoint::new(10.0, 10.0)];

            let _: () = msg_send![child, removeFromSuperview];
            let _: () = msg_send![child, release];
            let _: () = msg_send![parent, release];
        }
    }

    #[test]
    fn install_does_not_overwrite_existing_method() {
        unsafe extern "C-unwind" fn sentinel(view: &AnyObject, _: Sel) -> *mut AnyObject {
            ptr::from_ref(view).cast_mut()
        }

        let builder = ClassBuilder::new(c"WtmTestExistingMethodView", class!(NSView))
            .expect("unique test class");
        let cls = builder.register();
        unsafe {
            let existing: Imp = std::mem::transmute(sentinel as *const ());
            class_addMethod(
                ptr::from_ref(cls).cast_mut(),
                sel!(accessibilityFocusedUIElement),
                existing,
                c"@@:".as_ptr(),
            );
        }
        install_on_class(cls);

        unsafe {
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(10.0, 10.0));
            let view: *mut AnyObject = msg_send![cls, alloc];
            let view: *mut AnyObject = msg_send![view, initWithFrame: frame];
            let got: *mut AnyObject = msg_send![view, accessibilityFocusedUIElement];
            assert_eq!(got, view, "existing implementation must stay in place");
            let _: () = msg_send![view, release];
        }
    }

    #[test]
    fn window_opened_is_safe_off_main_thread_and_without_gpui_window() {
        std::thread::spawn(window_opened).join().unwrap();
        window_opened();
    }
}
