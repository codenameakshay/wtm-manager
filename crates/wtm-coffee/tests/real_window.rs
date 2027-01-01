//! The layer on a real Coffee window: layout, the pointer, the keyboard and
//! scrolling, which the app's own tests run without. The window is never on
//! screen and takes no focus.

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() {
    mac::main()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod mac {
    use std::cell::RefCell;
    use std::rc::Rc;

    use coffee::{pt, Cx, Driver};
    use wtm_coffee as gpui;

    use gpui::prelude::*;
    use gpui::{
        actions, anchored, application, deferred, div, hsla, point, px, size, text_field,
        uniform_list, App, Bounds, Context, DragMoveEvent, FocusHandle, KeyBinding, MouseButton,
        Role, ScrollHandle, UniformListScrollHandle, Window, WindowBounds, WindowOptions,
    };

    actions!(test, [Find, Accept]);

    type Log = Rc<RefCell<Vec<String>>>;

    struct Demo {
        log: Log,
        list_focus: FocusHandle,
        field: FocusHandle,
        text: String,
        outer: ScrollHandle,
        inner: ScrollHandle,
        rows: UniformListScrollHandle,
        menu: bool,
    }

    struct Thumb;
    struct Ghost;

    impl Render for Ghost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    impl Demo {
        fn note(&self, what: impl Into<String>) {
            self.log.borrow_mut().push(what.into());
        }
    }

    impl Render for Demo {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("root")
                .size_full()
                .flex()
                .flex_col()
                .track_focus(&self.list_focus)
                .on_action(cx.listener(|this, _: &Find, window, cx| {
                    window.focus(&this.field.clone(), cx);
                }))
                .on_action(cx.listener(|this, _: &Accept, _, _| {
                    this.note(format!("accept {}", this.text));
                }))
                // 0..40: a press in front of a press.
                .child(
                    div()
                        .id("row")
                        .role(Role::Button)
                        .aria_label("Row")
                        .h(px(40.0))
                        .flex()
                        .flex_none()
                        .on_click(cx.listener(|this, e: &gpui::ClickEvent, _, _| {
                            this.note(format!("row x{}", e.click_count()));
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, e: &gpui::MouseDownEvent, _, cx| {
                                let (x, y) = (e.position.x, e.position.y);
                                this.note(format!("menu {x:?} {y:?}"));
                                this.menu = true;
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .id("check")
                                .role(Role::CheckBox)
                                .aria_label("Check")
                                .w(px(40.0))
                                .h(px(40.0))
                                .on_click(cx.listener(|this, _, _, _| this.note("check"))),
                        ),
                )
                // 40..70: a text field.
                .child(
                    div()
                        .id("box")
                        .h(px(30.0))
                        .flex_none()
                        .key_context("Field")
                        .track_focus(&self.field)
                        .child(text_field(
                            &self.field,
                            self.text.clone(),
                            cx.listener(|this, text: &str, _, cx| {
                                this.text = text.to_string();
                                cx.notify();
                            }),
                        )),
                )
                // 70..170: a wide line in a column that scrolls down.
                .child(
                    div()
                        .id("outer")
                        .h(px(100.0))
                        .flex_none()
                        .overflow_y_scroll()
                        .track_scroll(&self.outer)
                        .child(
                            div()
                                .id("inner")
                                .h(px(400.0))
                                .overflow_x_scroll()
                                .track_scroll(&self.inner)
                                .child(div().w(px(2000.0)).h(px(400.0))),
                        ),
                )
                // 170..: a long list.
                .child(
                    uniform_list(
                        "rows",
                        1000,
                        cx.processor(|_, range: std::ops::Range<usize>, _, _| {
                            let row = |ix: usize| {
                                div()
                                    .id(ix)
                                    .role(Role::ListBoxOption)
                                    .aria_label(format!("Row {ix}"))
                                    .h(px(25.0))
                                    .child(format!("Row {ix}"))
                            };
                            range.map(row).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.rows)
                    .flex_1()
                    .min_h_0(),
                )
                // A thumb at the top right, and the track that follows it.
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .on_drag_move(cx.listener(|this, e: &DragMoveEvent<Thumb>, _, _| {
                            let at = e.event.position.y - e.bounds.origin.y;
                            this.note(format!("drag {at:?}"));
                        }))
                        .child(
                            div()
                                .id("thumb")
                                .absolute()
                                .top(px(0.0))
                                .right(px(0.0))
                                .w(px(10.0))
                                .h(px(30.0))
                                .bg(hsla(0.0, 1.0, 0.5, 1.0))
                                .on_drag(Thumb, |_, _, _, cx: &mut App| cx.new(|_| Ghost)),
                        ),
                )
                .when(self.menu, |this| {
                    let menu = div()
                        .id("menu")
                        .role(Role::Menu)
                        .aria_label("Menu")
                        .occlude()
                        .w(px(120.0))
                        .h(px(80.0))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.menu = false;
                                this.note("menu closed");
                                cx.notify();
                            }),
                        );
                    this.child(deferred(
                        div().absolute().inset_0().child(
                            anchored()
                                .position(point(px(395.0), px(20.0)))
                                .snap_to_window_with_margin(px(8.0))
                                .child(menu),
                        ),
                    ))
                })
        }
    }

    /// The line of the tree that has `needle`.
    fn line(d: &mut Driver, needle: &str) -> String {
        let tree = d.tree(None);
        let found = tree.lines().find(|line| line.contains(needle));
        found
            .unwrap_or_else(|| panic!("no {needle} in\n{tree}"))
            .to_string()
    }

    fn scenario(cx: &mut Cx, log: Log) {
        let window = cx.windows()[0];
        cx.activate_window(window);
        let mut d = cx.driver(window);
        d.settle();
        let take = || std::mem::take(&mut *log.borrow_mut());

        // The pointer.
        d.click(200.0, 20.0);
        assert_eq!(take(), ["row x1"], "through the passive layer on top");
        d.double_click(200.0, 20.0);
        assert_eq!(take().last().unwrap(), "row x2");
        d.click(20.0, 20.0);
        assert_eq!(take(), ["check"], "the innermost control takes the click");

        // A menu near the edge moves into the window, over what is there.
        d.right_click(200.0, 20.0);
        assert_eq!(take(), ["menu Pixels(200.0) Pixels(20.0)"]);
        d.settle();
        let menu = line(&mut d, "label \"Menu\"");
        assert!(menu.contains("120×80 at (272, 20)"), "{menu}");
        d.click(300.0, 30.0);
        assert_eq!(take(), ["menu closed"], "not the row under it");

        // The keyboard: an action focuses the field, text goes there, and a
        // key the field does not want reaches the app.
        d.key("cmd-f");
        d.type_text("héllo");
        d.key("backspace");
        d.key("enter");
        assert_eq!(take(), ["accept héll"]);

        // A vertical wheel over a horizontal scroller moves only the column.
        d.scroll(pt(100.0, 120.0), pt(0.0, -40.0), false);
        d.settle();
        assert!(line(&mut d, "#/view-0/root/outer ").contains("scroll 40/300"));
        let inner = line(&mut d, "#/view-0/root/outer/inner ");
        assert!(inner.contains("scroll 0/"), "{inner}");

        // A long list builds what is in view, wherever it is scrolled to.
        assert!(d.a11y().contains("\"Row 3\""));
        assert!(!d.a11y().contains("\"Row 70\""));
        d.scroll(pt(100.0, 250.0), pt(0.0, -5000.0), false);
        d.settle();
        let rows = d.a11y();
        assert!(rows.contains("\"Row 201\""), "{rows}");
        assert!(!rows.contains("\"Row 3\""), "rows out of view are gone");
        assert!(line(&mut d, "#/view-0/root/rows ").contains("scroll 5000/"));

        // A drag is followed outside the thumb it started on.
        d.drag(pt(395.0, 10.0), pt(300.0, 200.0), 4);
        assert_eq!(take().last().unwrap(), "drag Pixels(200.0)");

        // Nothing moves, so nothing is drawn.
        d.settle();
        let before = d.frames_drawn();
        d.settle();
        assert_eq!(d.frames_drawn(), before, "an idle window draws no frames");
        println!("real_window: ok");
    }

    pub fn main() {
        let log = Log::default();
        let seen = log.clone();
        let start = move |cx: &mut App| {
            cx.bind_keys([
                KeyBinding::new("cmd-f", Find, None),
                KeyBinding::new("enter", Accept, Some("Field")),
            ]);
            let bounds = Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(400.0), px(400.0)),
            };
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            };
            cx.open_window(options, move |_, cx| {
                cx.new(|cx| Demo {
                    log,
                    list_focus: cx.focus_handle(),
                    field: cx.focus_handle(),
                    text: String::new(),
                    outer: ScrollHandle::new(),
                    inner: ScrollHandle::new(),
                    rows: UniformListScrollHandle::new(),
                    menu: false,
                })
            })
            .detach();
        };
        application().run_test(start, |cx| scenario(cx, seen))
    }
}
