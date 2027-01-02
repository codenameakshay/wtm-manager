//! The window's chrome: the sidebar (repository list), the title bar, the
//! worktree list itself, and the footer status line. Also the detail
//! panel's `show`/`render` pair, since both are one-line, view-only
//! predicates over `self.details`.
//!
//! This is pure-ish rendering — it reads `WtmApp` state and produces
//! elements, wiring clicks back through `cx.listener` to methods defined
//! in `selection` and `commands`. Dialog-specific rendering (the modal
//! forms) is deliberately not here; see `dialog_forms`.

use super::*;

use gpui::{KeyboardButton, Toggled};

use crate::motion;

/// The worktree list's own content-column cap (`render_list`'s "a bounded
/// content column: on a wide window, full-width rows strand the status
/// pills a screen away from the branch they describe"). Named so
/// [`WtmApp::worktree_row_card_width`] can reuse the exact number
/// `render_list`'s `max_w(px(..))` paints, instead of a second literal that
/// could silently drift from it.
pub(super) const LIST_MAX_WIDTH: f32 = 1040.0;

/// [`WtmApp::render_row_checkbox`]'s own fixed square size, named so
/// [`WtmApp::worktree_row_card_width`] can reserve the exact same width
/// instead of a second, independently-typed `15.0`.
pub(super) const ROW_CHECKBOX_SIZE: f32 = 15.0;

impl WtmApp {
    /// The sidebar: window controls clearance, actions, then the repo list.
    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.chrome_theme(cx);
        let active_path = self.active.as_ref().map(|r| r.path().to_path_buf());

        // Wrapped in `motion::pane_in` below — see that helper's doc for why
        // this animates opacity + a slide rather than the `w(px(..))` set
        // here, which stays instant so every layout budget that reads
        // `theme::SIDEBAR_WIDTH` (`app::layout::content_column_width`,
        // `worktree_row_card_width`) is correct from frame one.
        let covered = self.overlay_open();
        let sidebar = ui::region(div(), "sidebar", Role::Navigation, "Sidebar", covered)
            .w(px(theme::SIDEBAR_WIDTH))
            .h_full()
            .flex()
            .flex_none()
            .flex_col()
            // The chrome plane, translucent over the window's blurred
            // backing on macOS (opaque elsewhere).
            .bg(theme.glass())
            .border_r_1()
            .border_color(theme.border)
            // The title bar is transparent, so the sidebar starts under the
            // traffic lights and has to leave room for them.
            .child(ui::drags_window(
                div().w_full().h(px(ui::TITLEBAR_HEIGHT)).flex_none(),
            ))
            .child(
                div()
                    .px(px(theme::SPACE_8))
                    .flex()
                    .flex_col()
                    .child(
                        ui::action_row(
                            "new-worktree",
                            icons::PLUS,
                            "New Worktree",
                            Some("⌘N"),
                            &theme,
                        )
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_new_worktree(&NewWorktree, window, cx);
                        })),
                    )
                    .child(
                        ui::action_row("search", icons::SEARCH, "Search", Some("⌘K"), &theme)
                            .on_press(cx.listener(|this, _, window, cx| {
                                this.on_open_palette(&OpenPalette, window, cx);
                            })),
                    )
                    // "Add Repository" is a third `action_row` alongside
                    // "New Worktree" and "Search" rather than a header-less
                    // floating `+` button — the sidebar already speaks this
                    // vocabulary (icon, label, shortcut chip).
                    .child(
                        ui::action_row(
                            "add-repository",
                            icons::PLUS,
                            "Add Repository",
                            Some("⌘⇧O"),
                            &theme,
                        )
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_add_repository(&AddRepository, window, cx);
                        })),
                    ),
            )
            .child(div().h(px(theme::SPACE_12)).flex_none())
            .child(
                // Scrolls so the hosts below a long repository list stay
                // reachable.
                div()
                    .id("sidebar-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .px(px(theme::SPACE_8))
                    .child(
                        div()
                            .id("repositories")
                            .role(Role::ListBox)
                            .aria_label("Repositories")
                            .flex()
                            .flex_col()
                            .gap(px(theme::SPACE_2))
                            .children(self.repos.iter().map(|entry| {
                                self.render_repo_row(entry, active_path.as_deref(), &theme, cx)
                            }))
                            .when(self.repos.is_empty(), |this| {
                                // The action row above (always visible, not
                                // scoped to the empty case) already covers
                                // "Add Repository", so the empty state here
                                // is just the message, not a second control.
                                this.child(
                                    div()
                                        .px(px(theme::SPACE_8))
                                        .py(px(theme::SPACE_6))
                                        .text_size(px(ui::TEXT_SM))
                                        .text_color(theme.text_ghost)
                                        .child(ui::text("No repositories yet.")),
                                )
                            }),
                    )
                    .child(self.render_host_section(&theme, cx)),
            )
            .child(
                // Height is left to derive from the button plus this
                // padding rather than a fixed density number, so it doesn't
                // need its own token.
                div()
                    .flex_none()
                    .py(px(theme::SPACE_8))
                    .px(px(theme::SPACE_8))
                    .flex()
                    .items_center()
                    .child(
                        ui::icon_button_with_tooltip(
                            "settings",
                            icons::SETTINGS,
                            "Settings · ⌘,",
                            &theme,
                        )
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_open_settings(&OpenSettings, window, cx);
                        })),
                    ),
            );

        // Enters from further off the window's left edge than its resting
        // position (`start_offset_px` negative — see `motion::pane_in`'s
        // doc), so it slides in from its own home edge.
        motion::pane_in("sidebar-pane", sidebar, -8.0, cx)
    }

    fn render_repo_row(
        &self,
        entry: &RepoEntry,
        active_path: Option<&std::path::Path>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = active_path == Some(entry.path.as_path());
        let missing = self.missing_repos.contains(&entry.path);
        let path = entry.path.clone();
        let parent = entry.path.parent().unwrap_or(&entry.path);
        let mut name = format!("{}, {}", entry.name, ui::display_path(parent));
        if missing {
            name.push_str(", folder not found");
        }

        ui::row(
            SharedString::from(entry.path.display().to_string()),
            name,
            is_active,
            theme,
        )
        .flex()
        .flex_col()
        .gap(px(theme::SPACE_4))
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(px(theme::SPACE_6))
                .line_height(px(18.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(ui::TEXT_BASE))
                        .text_color(if missing {
                            theme.text_faint
                        } else {
                            theme.text
                        })
                        .child(entry.name.clone()),
                )
                .when(missing, |this| {
                    // A missing worktree directory's warning icon carries a
                    // tooltip explaining what it means — an icon alone has
                    // no accessible name. `.tooltip(..)` is only on
                    // `StatefulInteractiveElement` (gpui-0.2.2's
                    // `elements/div.rs`), so this needs an `.id(..)` to
                    // become `Stateful<Div>` before it's callable.
                    this.child(
                        div()
                            .id(SharedString::from(format!(
                                "repo-missing-{}",
                                entry.path.display()
                            )))
                            .child(ui::icon(icons::WARNING, 12.0, theme.warning))
                            .tooltip(ui::tooltip(
                                // Names the problem and the recovery
                                // (`better-writing`) — right-click already
                                // offers "Remove from Sidebar" for exactly
                                // this case (`open_repo_context_menu`).
                                "This repository's folder could not be found. \
                                 Right-click to remove it from the sidebar.",
                            )),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .child(ui::meta_in_control(
                    icons::FOLDER,
                    parent_label(&entry.path),
                    theme,
                )),
        )
        .on_press(cx.listener({
            let path = path.clone();
            move |this, _, _window, cx| {
                this.select_repo(path.clone(), cx);
            }
        }))
        .on_action(cx.listener({
            let path = path.clone();
            move |this, _: &ShowContextMenu, _, cx| {
                this.open_repo_context_menu(path.clone(), KEYBOARD_MENU_POSITION, cx);
            }
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                this.open_repo_context_menu(path.clone(), event.position, cx);
            }),
        )
    }

    /// The title bar strip: traffic-light clearance, sidebar toggle, the
    /// active repository, and the actions that apply to it. On Linux, when
    /// the compositor has handed the app client-side decorations, this also
    /// grows a drag-to-move/double-click-to-zoom region and the window
    /// controls macOS gets from the real traffic lights instead — see
    /// `render_window_controls`.
    pub(super) fn render_titlebar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.chrome_theme(cx);
        let title = match (&self.host, &self.active) {
            (Some(view), _) => view.host.name.clone(),
            (None, Some(repo)) => repo.name().to_string(),
            (None, None) => "wtm".to_string(),
        };
        // Whether *this* window currently has client-side decorations —
        // not simply "is this Linux": an X11 window manager without
        // decoration support keeps `Decorations::Server` regardless of what
        // `main.rs` requested, and in that case the compositor's own title
        // bar already has close/minimize/maximize and its own dragging, so
        // adding ours here would be redundant. macOS never takes this
        // branch at all (see `window_frame`'s module doc), which is what
        // keeps it on real traffic lights without needing a `#[cfg]` here.
        let csd = matches!(window.window_decorations(), Decorations::Client { .. });

        ui::drags_window(div())
            .h(px(ui::TITLEBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(theme::SPACE_8))
            .px(px(theme::SPACE_8))
            // Only the collapsed sidebar leaves the traffic lights over this
            // strip; when the sidebar is open they sit above it instead.
            // macOS only — on Linux this space belongs to content, whether
            // or not client-side decorations are in play (a title bar with
            // no OS-drawn buttons needs no clearance for any; the buttons
            // this strip draws itself under CSD are sized and placed by
            // `render_window_controls`, not by reserving space up front).
            .when(
                cfg!(target_os = "macos") && !self.panes(window).sidebar,
                |this| this.pl(px(ui::TRAFFIC_LIGHT_CLEARANCE)),
            )
            .child(
                ui::icon_button_with_tooltip(
                    "toggle-sidebar",
                    icons::PANEL_LEFT,
                    "Toggle Sidebar · ⌘B",
                    &theme,
                )
                .on_press(cx.listener(|this, _, window, cx| {
                    this.on_toggle_sidebar(&ToggleSidebar, window, cx);
                })),
            )
            .child(
                div()
                    .id("title")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(theme::SPACE_6))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(ui::TEXT_BASE))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(ui::text(title)),
                    )
                    .when_some(self.selected_branch(), |this, branch| {
                        this.child(
                            div()
                                .flex()
                                .min_w_0()
                                .items_center()
                                .gap(px(theme::SPACE_6))
                                .text_size(px(ui::TEXT_SM))
                                .child(div().text_color(theme.text_ghost).child("/"))
                                .child(ui::meta(icons::GIT_BRANCH, branch, &theme)),
                        )
                    })
                    // Under CSD there is no native title bar left to drag by,
                    // so this — the flexible middle of the strip, which has
                    // no click handler of its own today — takes over that
                    // job: a first press starts moving the window, a second
                    // (`click_count` from the platform's own double-click
                    // detection, the same field `worktree_list`'s row
                    // double-click already reads off `ClickEvent`) zooms it
                    // instead, matching how a real title bar behaves. Scoped
                    // to this label area rather than the whole strip on
                    // purpose: every button on either side of it (including
                    // `render_window_controls`) is this element's *sibling*,
                    // not its descendant, so none of their presses ever
                    // bubble through here — nothing needs to guard against a
                    // move starting underneath a button click.
                    .when(csd, |this| {
                        this.on_mouse_down(MouseButton::Left, |event, window, _cx| {
                            if event.click_count >= 2 {
                                window.zoom_window();
                            } else {
                                window.start_window_move();
                            }
                        })
                    }),
            )
            .child(
                ui::icon_button_with_tooltip(
                    "open-selected",
                    icons::OPEN_EXTERNAL,
                    "Open in Editor · ⏎",
                    &theme,
                )
                .on_press(cx.listener(|this, _, window, cx| {
                    this.on_open_selected(&OpenSelected, window, cx);
                })),
            )
            .child(self.render_reload_button(&theme, cx))
            .child(
                // `panel-right` now exists in `assets.rs` — the sidebar's own
                // `panel-left` glyph was only ever a stand-in reused because
                // no dedicated icon existed yet (see git history); this uses
                // the real one.
                ui::icon_button_with_tooltip(
                    "toggle-detail-panel",
                    icons::PANEL_RIGHT,
                    "Toggle Detail Panel · ⌘I",
                    &theme,
                )
                .on_press(cx.listener(|this, _, window, cx| {
                    this.on_toggle_detail_panel(&ToggleDetailPanel, window, cx);
                })),
            )
            .when(csd, |this| this.child(render_window_controls(&theme, cx)))
    }

    /// The titlebar's reload button. Unlike every other titlebar icon (built
    /// through [`ui::icon_button_with_tooltip`]), this one swaps its glyph
    /// for a spinning one while `self.loading` is true and stops the instant
    /// it lands, so the spinner only ever shows for a reload actually in
    /// flight. `self.loading` is set at the start of every `reload_impl`
    /// (manual ⌘R, a repo switch, the filesystem watcher) and cleared once
    /// the status-bearing pass lands — see `loading.rs`.
    fn render_reload_button(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let spinning = self.loading || self.host.as_ref().is_some_and(|view| view.scanning);
        let glyph: AnyElement = if spinning {
            let icon_svg = gpui::svg()
                .path(icons::REFRESH)
                .size(px(14.0))
                .flex_none()
                .text_color(theme.text_muted);
            motion::spin("reload-spin", icon_svg, cx)
        } else {
            ui::icon(icons::REFRESH, 14.0, theme.text_muted).into_any_element()
        };

        ui::glyph_button("reload", glyph, "Reload · ⌘R", theme)
            .on_press(cx.listener(|this, _, window, cx| {
                this.on_reload(&Reload, window, cx);
            }))
            .into_any_element()
    }

    fn selected_branch(&self) -> Option<String> {
        let info = self.rows.get(self.selected?)?;
        Some(info.display_name().to_string())
    }

    /// The content column's width this frame: the window's real drawable
    /// width minus whichever side panels are actually showing — the one
    /// signal `worktree_row_card_width` and `render_footer` both derive
    /// their own subtractions from, so neither can drift out of sync with
    /// the detail-panel auto-collapse.
    fn content_column(&self, window: &Window) -> f32 {
        let panes = self.panes(window);
        layout::content_column_width(
            f32::from(window.viewport_size().width),
            panes.sidebar,
            panes.detail,
        )
    }

    /// The live pixel width `worktree_list::render_row` actually gets for
    /// one row's card, this frame — recomputed once per `uniform_list`
    /// render pass (nothing in this formula varies row to row) from
    /// [`content_column`](Self::content_column), capped at
    /// [`LIST_MAX_WIDTH`], minus every fixed-size wrapper between the
    /// content column and the row card itself: the list's own `SPACE_8`
    /// inset, the per-row wrapper's own `SPACE_8` inset, and the selection
    /// checkbox ([`ROW_CHECKBOX_SIZE`]) plus its `SPACE_6` gap to the card
    /// — see `render_list`'s own `uniform_list` child for each of those in
    /// context.
    ///
    /// `worktree_list::render_row` turns this into per-row budgets (branch
    /// name / path / sha / age) using the same char-width approximation
    /// `diff_view::GUTTER_CHAR_WIDTH`/`detail_panel::FACT_VALUE_MAX_CHARS`
    /// already use — see its own doc for why an approximation is the only
    /// option (gpui has no API to measure real shaped text outside of an
    /// actual layout pass).
    pub(super) fn worktree_row_card_width(&self, window: &Window) -> f32 {
        let content_column = self.content_column(window).min(LIST_MAX_WIDTH);
        content_column
            - theme::SPACE_8 * 2.0 // the list's own `.px(px(theme::SPACE_8))`
            - theme::SPACE_8 * 2.0 // the per-row wrapper's own `.px(px(theme::SPACE_8))`
            - ROW_CHECKBOX_SIZE
            - theme::SPACE_6 // the row wrapper's `.gap(px(theme::SPACE_6))` to the card
    }

    pub(super) fn render_list(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Right-clicking the list's own background — not a row — is a
        // standard place users look for "do something here"; wiring it up
        // is worth doing even in the three empty/loading states below,
        // where "Add Repository…" (or, once a repo is open, "New
        // Worktree") is often exactly what a user reaching for a right
        // click here wants.
        let empty_space_menu = cx.listener(|this, event: &MouseDownEvent, _window, cx| {
            this.open_empty_space_context_menu(event.position, cx);
        });

        if self.active.is_none() {
            let theme = self.chrome_theme(cx);
            let choose = ui::button(
                "empty-add-repository",
                "Choose Folder…",
                ButtonVariant::Primary,
                &theme,
            )
            .on_press(cx.listener(|this, _, window, cx| {
                this.on_add_repository(&AddRepository, window, cx);
            }));
            let install = ui::button(
                "empty-install-command",
                "Install the Terminal Command",
                ButtonVariant::Ghost,
                &theme,
            )
            .on_press(|_, _, cx| menus::open_command_line_help(cx));
            let action = div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(theme::SPACE_8))
                .child(choose)
                .child(install)
                .into_any_element();
            return div()
                .flex_1()
                .flex()
                .child(worktree_list::render_no_repo(action, cx))
                .on_mouse_down(MouseButton::Right, empty_space_menu)
                .into_any_element();
        }
        if self.rows.is_empty() {
            let theme = self.chrome_theme(cx);
            if self.loading {
                // Reachable only when `seed_initial_rows` fell back to
                // `reload` at startup (a broken repo — see its doc comment)
                // or briefly during a repo switch, before the fast pass has
                // landed. The worktree count is genuinely unknown at this
                // instant, so both `render_header`'s "0 worktrees" (built
                // for a confirmed empty count) and `render_empty`'s "No
                // worktrees yet" would be claiming something false.
                return div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(MouseButton::Right, empty_space_menu)
                    .child(
                        div()
                            .text_size(px(ui::TEXT_BASE))
                            .text_color(theme.text_muted)
                            .child(ui::text("Listing worktrees…")),
                    )
                    .into_any_element();
            }
            let action = ui::button(
                "empty-new-worktree",
                "New Worktree",
                ButtonVariant::Primary,
                &theme,
            )
            .on_press(cx.listener(|this, _, window, cx| {
                this.on_new_worktree(&NewWorktree, window, cx);
            }))
            .into_any_element();
            return div()
                .flex_1()
                .flex()
                .child(worktree_list::render_empty(action, cx))
                .on_mouse_down(MouseButton::Right, empty_space_menu)
                .into_any_element();
        }

        let theme = self.chrome_theme(cx);
        // The filter field stays mounted (and painted) behind an open
        // dialog/palette/context menu, exactly like every `ui.rs` row and
        // button on this surface — see `TextInput::set_tab_stop`'s doc for
        // why it needs its own per-render toggle rather than picking this
        // up from `theme.tab_stops` automatically the way those do.
        self.filter_input
            .update(cx, |input, cx| input.set_tab_stop(theme.tab_stops, cx));
        let shown = self.visible_rows.len();
        let total = self.rows.len();
        let filter_active = !self.filter_input.read(cx).value().trim().is_empty();
        // The same baseline `dialogs::PruneState::new()` starts with
        // (`merged`/`gone` both off), cached on `WtmApp` whenever `rows` or
        // `active` changes rather than recomputed on every frame.
        let prunable = self.cached_prunable_count;
        let prune_label = if prunable > 0 {
            format!("Prune… ({prunable})")
        } else {
            "Prune…".to_string()
        };
        let multi_count = self.multi_selected.len();
        // While the filter has the keyboard, it stays the focused control, so
        // the row that ↑/↓ and Enter act on is read out instead.
        let filtering = self.filter_input.focus_handle(cx).is_focused(window);
        let filter_selected = self.selected_branch().filter(|_| filtering);

        // A bounded content column: on a wide window, full-width rows strand
        // the status pills a screen away from the branch they describe.
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(LIST_MAX_WIDTH))
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        // Wraps rather than priority-collapsing: the count
                        // shrinks first, then the actions group drops to its
                        // own line (and its own `flex_wrap()` below lets
                        // individual controls spill onto a third).
                        div()
                            .flex()
                            .flex_wrap()
                            .min_w_0()
                            .items_center()
                            .justify_between()
                            .gap(px(theme::SPACE_16))
                            .px(px(theme::SPACE_16))
                            .pb(px(theme::SPACE_8))
                            .child(div().flex_1().min_w_0().child(worktree_list::render_header(
                                shown,
                                total,
                                self.loading,
                                filtering,
                                cx,
                            )))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .min_w_0()
                                    .items_center()
                                    .gap(px(theme::SPACE_8))
                                    .child(
                                        // The view's one filled control.
                                        ui::toolbar_button(
                                            "toolbar-new-worktree",
                                            icons::PLUS,
                                            "New Worktree",
                                            ButtonVariant::Primary,
                                            &theme,
                                        )
                                        .on_press(
                                            cx.listener(|this, _, window, cx| {
                                                this.on_new_worktree(&NewWorktree, window, cx);
                                            }),
                                        ),
                                    )
                                    .child({
                                        // Disabled while a fetch is running so
                                        // Tab skips it and screen readers announce
                                        // it as unavailable, matching the Create
                                        // dialog's own Fetch button.
                                        let fetch = ui::toolbar_button(
                                            "toolbar-fetch",
                                            icons::REFRESH,
                                            if self.fetching {
                                                "Fetching…"
                                            } else {
                                                "Fetch"
                                            },
                                            ButtonVariant::Secondary,
                                            &theme,
                                        );
                                        if self.fetching {
                                            ui::disabled(fetch.opacity(0.6)).into_any_element()
                                        } else {
                                            fetch
                                                .on_press(cx.listener(|this, _, window, cx| {
                                                    this.on_fetch_remote(&FetchRemote, window, cx);
                                                }))
                                                .into_any_element()
                                        }
                                    })
                                    .child(
                                        // Opens the same confirm-with-toggles dialog
                                        // as the shortcut/menu path always has —
                                        // pruning without a confirmation step would
                                        // be destructive, so this button is a
                                        // discoverable door to that dialog, not a
                                        // way around it. The count in the label is
                                        // what lets a user see there is something to
                                        // clean without opening anything. Secondary,
                                        // never filled.
                                        ui::toolbar_button(
                                            "toolbar-prune",
                                            icons::TRASH,
                                            prune_label,
                                            ButtonVariant::Secondary,
                                            &theme,
                                        )
                                        .on_press(
                                            cx.listener(|this, _, window, cx| {
                                                this.on_prune_repo(&PruneRepo, window, cx);
                                            }),
                                        ),
                                    )
                                    .child(self.render_sort_control(&theme, cx))
                                    .child(
                                        // `200.0` is a deliberate field width,
                                        // not a spacing/radius/text value, so
                                        // it has no `SPACE_*` token to draw
                                        // from — left as-is; see the redesign
                                        // report.
                                        div()
                                            .w(px(200.0))
                                            .flex_none()
                                            .child(self.filter_input.clone()),
                                    )
                                    .when(filter_active, |this| {
                                        this.child(
                                            ui::icon_button_with_tooltip(
                                                "clear-filter",
                                                icons::CLOSE,
                                                "Clear Filter",
                                                &theme,
                                            )
                                            .on_press(
                                                cx.listener(|this, _, window, cx| {
                                                    this.clear_filter(window, cx)
                                                }),
                                            ),
                                        )
                                    }),
                            ),
                    )
                    .when(multi_count > 1, |this| {
                        this.child(self.render_selection_bar(
                            multi_count,
                            if cfg!(windows) {
                                "Shift+click extends · Ctrl+click toggles · Esc clears"
                            } else {
                                "⇧-click extends · ⌘-click toggles · ⎋ clears"
                            },
                            &theme,
                            cx,
                        ))
                    })
                    .child({
                        // `.relative()` wrapper, sibling (not ancestor) of
                        // the scrolling `uniform_list` itself — the
                        // scrollbar/fade overlays below must never be
                        // descendants of the div that actually scrolls, or
                        // they would scroll away with the very content
                        // they're annotating (`ui::scrollbar`'s own doc).
                        let list_handle = self.list_scroll.0.borrow().base_handle.clone();
                        let edges = ui::scroll_edges(
                            f32::from(list_handle.offset().y),
                            f32::from(list_handle.max_offset().y),
                        );
                        div()
                            .id("worktree-list")
                            .role(Role::ListBox)
                            .aria_label("Worktrees")
                            .aria_size_of_set(shown)
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                uniform_list(
                                    "worktrees",
                                    shown,
                                    cx.processor(
                                        |this, range: std::ops::Range<usize>, window, cx| {
                                            let theme = this.chrome_theme(cx);
                                            // Computed once per visible range rather
                                            // than once per row: every row's age is
                                            // relative to the same "now", and a fresh
                                            // syscall per row would be pure waste.
                                            let now = std::time::SystemTime::now()
                                                .duration_since(std::time::UNIX_EPOCH)
                                                .map(|d| d.as_secs() as i64)
                                                .unwrap_or(0);
                                            // "Whenever any multi-selection is active" —
                                            // `multi_selected` is never exactly one
                                            // element (see `apply_selection_set`), so
                                            // this is the same "is this a real,
                                            // 2-or-more multi-selection" test the footer
                                            // chip and the selection bar above use.
                                            let force_checkbox_visible =
                                                !this.multi_selected.is_empty();
                                            // Nothing in this formula varies row to row
                                            // (Task 1) — computed once per visible range,
                                            // like `now` above, not once per row.
                                            let card_width = this.worktree_row_card_width(window);
                                            let list_focused = !this.overlay_open()
                                                && this.focus_handle.is_focused(window);
                                            range
                                                .map(|display_ix| {
                                                    let ix = this.visible_rows[display_ix];
                                                    let selected = this.is_row_selected(ix);
                                                    let age = this
                                                        .activity
                                                        .get(&this.rows[ix].path)
                                                        .map(|&t| data::relative_age(t, now));
                                                    // Unique per row rather than one
                                                    // shared name: `uniform_list`
                                                    // recycles element identities across
                                                    // scroll positions, and a shared
                                                    // group name would make every row's
                                                    // checkbox reveal together the
                                                    // moment any one of them is hovered.
                                                    let group_name =
                                                        SharedString::from(format!("wt-row-{ix}"));
                                                    div()
                                            .px(px(theme::SPACE_8))
                                            .pb(px(theme::LIST_ROW_PITCH - theme::LIST_ROW_HEIGHT))
                                            .flex()
                                            .items_center()
                                            .gap(px(theme::SPACE_6))
                                            .group(group_name.clone())
                                            .child(Self::render_row_checkbox(
                                                ix,
                                                this.rows[ix].display_name(),
                                                selected,
                                                force_checkbox_visible,
                                                group_name,
                                                &theme,
                                                cx,
                                            ))
                                            .child(
                                                worktree_list::render_row(
                                                    &this.rows[ix],
                                                    ix,
                                                    selected,
                                                    this.awaiting_status,
                                                    age,
                                                    card_width,
                                                    &theme,
                                                    cx,
                                                )
                                                .map(|row| ui::list_index(row, display_ix))
                                                // The window's root has the keyboard, and
                                                // ↑/↓/Enter act on this row.
                                                .when(
                                                    list_focused && this.selected == Some(ix),
                                                    |row| row.aria_active_descendant(),
                                                )
                                                .on_action(cx.listener(
                                                    move |this, _: &ShowContextMenu, _, cx| {
                                                        this.open_worktree_context_menu(
                                                            ix,
                                                            KEYBOARD_MENU_POSITION,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .flex_1()
                                                .min_w_0()
                                                .on_press(cx.listener(
                                                    move |this, event: &ClickEvent, window, cx| {
                                                        let modifiers = event.modifiers();
                                                        if modifiers.shift {
                                                            this.extend_selection_range(ix, cx);
                                                        } else if ui::primary_held(modifiers) {
                                                            this.toggle_row_selection(ix, cx);
                                                        } else {
                                                            this.select(ix, cx);
                                                            // Double click activates,
                                                            // matching Enter: open it
                                                            // in the editor. Only for
                                                            // a plain click — shift/⌘
                                                            // build a selection, they
                                                            // never open anything.
                                                            let enter = matches!(
                                                                event,
                                                                ClickEvent::Keyboard(key)
                                                                    if key.button == KeyboardButton::Enter
                                                            );
                                                            if enter || event.click_count() == 2 {
                                                                this.open_row_in_editor(ix, window, cx);
                                                            }
                                                        }
                                                    },
                                                )),
                                            )
                                            // On the row's full width (the
                                            // checkbox gutter included), not
                                            // just the card, so right-clicking
                                            // anywhere on the row opens this
                                            // menu rather than occasionally
                                            // falling through to the list
                                            // background's own right-click
                                            // handler below.
                                            .on_mouse_down(
                                                MouseButton::Right,
                                                cx.listener(
                                                    move |this, event: &MouseDownEvent, _, cx| {
                                                        this.open_worktree_context_menu(
                                                            ix,
                                                            event.position,
                                                            cx,
                                                        );
                                                        cx.stop_propagation();
                                                    },
                                                ),
                                            )
                                                })
                                                .collect()
                                        },
                                    ),
                                )
                                .track_scroll(&self.list_scroll)
                                .flex_1()
                                .px(px(theme::SPACE_8))
                                .on_mouse_down(MouseButton::Right, empty_space_menu),
                            )
                            .when(edges.leading, |this| {
                                this.child(ui::scroll_fade_top(theme.bg, theme::SPACE_24))
                            })
                            .when(edges.trailing, |this| {
                                this.child(ui::scroll_fade_bottom(theme.bg, theme::SPACE_24))
                            })
                            .child(ui::scrollbar("worktree-list-scrollbar", &list_handle))
                    })
                    .when_some(filter_selected, |this, branch| {
                        this.child(ui::announcement("filter-selected", branch))
                    }),
            )
            .into_any_element()
    }

    /// The list toolbar's sort-mode switch: a compact three-way segmented
    /// control (Name / Recent / Status). Clicking a segment goes through
    /// `selection::set_sort_mode`, which re-sorts immediately and keeps the
    /// current selection on the same worktree — this control itself has
    /// nothing to do about that, or about the main worktree staying pinned
    /// first (both are `worktree_list::sort_rows`'s own guarantees).
    ///
    /// Built on `ui::segmented`: its generic `on_select` closure is exactly
    /// the shape `cx.listener` produces (`impl Fn(&E, &mut Window, &mut
    /// App)`), so wiring the real `set_sort_mode` click through it needs no
    /// signature change to `ui.rs`.
    fn render_sort_control(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let options: Vec<(SortMode, &str)> = SortMode::ALL
            .into_iter()
            .map(|mode| (mode, worktree_list::sort_mode_label(mode)))
            .collect();
        ui::segmented(
            "sort-mode",
            "Sort by",
            &options,
            &self.sort_mode,
            theme,
            cx.listener(|this, mode: &SortMode, _window, cx| {
                this.set_sort_mode(*mode, cx);
            }),
        )
        .into_any_element()
    }

    /// The mouse-discoverable equivalent of a ⌘-click: a small checkbox at
    /// the left edge of each row that toggles that row's membership in the
    /// multi-selection (`selection::toggle_row_selection`) without
    /// disturbing the rest of it. Hidden at rest — `group_name` ties its
    /// visibility to hovering anywhere on the row it belongs to, via
    /// `group_hover` — except when `force_visible` (a real multi-selection
    /// is already active), in which case every row's checkbox stays on
    /// screen so the whole selection reads at a glance without having to
    /// hover each row in turn.
    fn render_row_checkbox(
        row_ix: usize,
        branch: &str,
        checked: bool,
        force_visible: bool,
        group_name: SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("row-checkbox", row_ix))
            .role(Role::CheckBox)
            .aria_label(format!("Select {branch}"))
            .aria_toggled(Toggled::from(checked))
            .flex_none()
            .w(px(ROW_CHECKBOX_SIZE))
            .h(px(ROW_CHECKBOX_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.0))
            .cursor_default()
            .border_1()
            // The accent marks identity/focus, never a structural fill — a
            // checked checkbox is a selection state, already carried by the
            // row's own wash. So the plate stays neutral (`element_active`,
            // the same wash every other selected state uses) and only the
            // border and the check glyph carry the accent.
            .border_color(if checked {
                theme.accent
            } else {
                theme.border_strong
            })
            .bg(if checked {
                theme.element_active
            } else {
                gpui::transparent_black()
            })
            .when(!checked && !force_visible, |this| this.opacity(0.0))
            .group_hover(group_name, |style| style.opacity(1.0))
            .when(checked, |this| {
                this.child(ui::icon(icons::CHECK, 10.0, theme.accent))
            })
            .on_press(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                this.toggle_row_selection(row_ix, cx);
                // The checkbox's whole point is toggling *this* row without
                // otherwise touching the click — it must not also reach the
                // card's own `on_click` (a plain-click select) were one ever
                // added as an ancestor of this element.
                cx.stop_propagation();
            }))
    }

    /// Shown between the toolbar and the list once a real multi-selection
    /// (2+ rows, by `apply_selection_set`'s own invariant) exists: how many
    /// rows are selected, and the two things you can do with the whole
    /// batch at once — the discoverable surface for what a shift/⌘-click,
    /// or the new row checkboxes, just built. The bulk-remove path itself
    /// already exists (`RemoveSelected` already branches on a multi-row
    /// selection); this only wires a visible button to it.
    pub(super) fn render_selection_bar(
        &self,
        count: usize,
        hint: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(theme::SPACE_8))
            .px(px(theme::SPACE_16))
            .pb(px(theme::SPACE_8))
            .child(
                ui::announces(div(), "selected-count", format!("{count} selected"), false).child(
                    ui::meta_in_control(icons::CHECK, format!("{count} selected"), theme),
                ),
            )
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(theme::SPACE_8))
                    .child(
                        // Lowest-priority text in this row — the reminder
                        // shrinks and clips before either button does
                        // (`ui::button` is already `flex_none`).
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(ui::TEXT_XS))
                            .text_color(theme.text_ghost)
                            .child(hint),
                    )
                    .child(
                        ui::button("selection-clear", "Clear", ButtonVariant::Secondary, theme)
                            // `close_dialog`'s own fallback — nothing else is
                            // open, so this reaches straight through to
                            // "collapse the multi-selection", the same thing
                            // Escape already does; reusing it here keeps
                            // that behavior defined in exactly one place.
                            .on_press(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                    )
                    .child(
                        ui::button(
                            "selection-remove",
                            "Remove Selected",
                            ButtonVariant::Danger,
                            theme,
                        )
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_remove_selected(&RemoveSelected, window, cx);
                        })),
                    ),
            )
    }

    /// The footer: the current message on the left, context chips on the
    /// right — ambient information, never louder than the list above it.
    pub(super) fn render_footer(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.chrome_theme(cx);
        // The footer spans the same content column the list/titlebar above
        // it do (`app/mod.rs`'s root layout puts all three in one
        // `flex_1` child), so the hint row degrades by the same width
        // signal the detail-panel collapse uses.
        let content_column = self.content_column(window);

        div()
            .id("footer")
            .min_h(px(theme::FOOTER_HEIGHT))
            .w_full()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(px(theme::SPACE_12))
            .px(px(theme::SPACE_16))
            // Chrome, like the sidebar/titlebar, sits on `surface` rather
            // than the content plane's `bg`, so it reads as a distinct
            // plane from the list above it rather than flattening onto it.
            .bg(theme.surface)
            .border_t_1()
            .border_color(theme.border)
            .text_size(px(ui::TEXT_SM))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(match &self.status {
                        Some(message) if message.keep => div()
                            .id("kept-status")
                            .role(Role::Button)
                            .aria_label("Dismiss message")
                            .tab_index(0)
                            .tab_stop(theme.tab_stops)
                            .focus(ui::focus_ring(&theme))
                            .flex()
                            .flex_col()
                            .py(px(theme::SPACE_6))
                            .max_h(px(160.0))
                            .overflow_y_scroll()
                            .text_color(if message.error {
                                theme.danger
                            } else {
                                theme.text_muted
                            })
                            .child(
                                ui::announces(div(), "status", message.text.clone(), message.error)
                                    .children(message.text.lines().map(str::to_string)),
                            )
                            .child(div().text_color(theme.text_ghost).child("Click to dismiss"))
                            .on_press(cx.listener(|this, _, _window, cx| {
                                this.status = None;
                                cx.notify();
                            }))
                            .into_any_element(),
                        Some(message) => {
                            ui::announces(div(), "status", message.text.clone(), message.error)
                                .min_w_0()
                                .truncate()
                                .text_color(if message.error {
                                    theme.danger
                                } else {
                                    theme.text_faint
                                })
                                .child(message.text.clone())
                                .into_any_element()
                        }
                        None => render_footer_hints(self.host.is_some(), &theme, content_column),
                    }),
            )
            .when_some(self.active.as_ref(), |this, repo| {
                this.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(theme::SPACE_12))
                        // "N selected" only when a real multi-selection is
                        // active (`multi_selected` is never exactly one
                        // element — see `apply_selection_set`), so a plain
                        // single-row selection keeps showing just the
                        // repo/branch chips it always has.
                        .when(self.multi_selected.len() > 1, |this| {
                            this.child(ui::meta(
                                icons::CHECK,
                                format!("{} selected", self.multi_selected.len()),
                                &theme,
                            ))
                        })
                        .child(ui::meta(icons::FOLDER, repo.name().to_string(), &theme))
                        .when_some(self.selected_branch(), |this, branch| {
                            this.child(ui::meta(icons::GIT_BRANCH, branch, &theme))
                        }),
                )
            })
    }

    // -------------------------------------------------------------
    // Detail panel
    // -------------------------------------------------------------

    /// Whether the detail panel column should be shown this frame: visible
    /// per its own toggle (folded together with the width-driven
    /// auto-collapse — see `layout::detail_panel_should_show`), and only
    /// meaningful when a row is actually selected.
    pub(super) fn show_detail_panel(&self, window: &Window) -> bool {
        self.selected.is_some()
            && layout::detail_panel_should_show(
                f32::from(window.viewport_size().width),
                self.detail_tab,
                self.detail_panel_visible,
                self.detail_panel_narrow_override,
            )
    }

    /// Which panes are on screen this frame, and how wide. Everything that
    /// draws or measures a pane asks here, so none of them can disagree.
    pub(super) fn panes(&self, window: &Window) -> layout::Panes {
        layout::panes(
            f32::from(window.viewport_size().width),
            self.sidebar_visible,
            self.show_detail_panel(window).then_some(self.detail_tab),
        )
    }

    /// The Details/Files/Changes tab switch, invoked both by the tab bar's
    /// clicks below and by the `ShowDetailsTab`/`ShowFilesTab`/
    /// `ShowChangesTab` actions (`⌘1`/`⌘2`/`⌘3`) registered in
    /// `app::WtmApp`'s `Render` impl.
    pub(super) fn on_show_details_tab(
        &mut self,
        _: &ShowDetailsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_detail_tab(DetailTab::Details, window, cx);
    }

    pub(super) fn on_show_files_tab(
        &mut self,
        _: &ShowFilesTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_detail_tab(DetailTab::Files, window, cx);
    }

    pub(super) fn on_show_changes_tab(
        &mut self,
        _: &ShowChangesTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_detail_tab(DetailTab::Changes, window, cx);
    }

    fn set_detail_tab(&mut self, tab: DetailTab, window: &Window, cx: &mut Context<Self>) {
        self.detail_tab = tab;
        // Going back to Details must not hide the panel under the click.
        self.detail_panel_narrow_override = tab == DetailTab::Details
            && self.detail_panel_visible
            && f32::from(window.viewport_size().width) < layout::DETAIL_PANEL_BREAKPOINT;
        self.ensure_visible_panel_loaded(cx);
        cx.notify();
    }

    /// The detail panel: a persistent header (branch/main badge/lock),
    /// then the tab bar, then whichever tab's content is active. The outer
    /// frame's width comes from [`panes`](Self::panes).
    pub(super) fn render_detail_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(width) = self.panes(window).detail else {
            return div().into_any_element();
        };
        let Some(info) = self.selected_row() else {
            return div().into_any_element();
        };
        let theme = self.chrome_theme(cx);
        let worktree_path = info.path.clone();

        let content: AnyElement = match self.detail_tab {
            DetailTab::Details => {
                detail_panel::render_details(info, self.details.as_ref(), &theme).into_any_element()
            }
            DetailTab::Files => self.render_files_tab(&worktree_path, &theme, cx),
            DetailTab::Changes => self.render_changes_tab(&theme, cx),
        };
        // `motion::fade_quick` keyed by the tab itself (not a fixed id) is
        // what makes this replay on every switch rather than only once — a
        // fixed id would stay mounted
        // continuously as the *panel's* content slot across every switch,
        // so gpui would never see it as newly appeared and the animation
        // state would never restart. Keying by tab means the outgoing
        // tab's content goes untouched (and gets pruned) the instant a
        // different one is selected, so switching back to it later is
        // always a fresh, real fade-in again — the correct behavior for a
        // deliberate navigation action, unlike the status-pill fade in
        // `worktree_list::render_status_pills`, which must NOT replay on
        // every unrelated re-render.
        let tab_key = match self.detail_tab {
            DetailTab::Details => "Details",
            DetailTab::Files => "Files",
            DetailTab::Changes => "Changes",
        };
        let content_id = SharedString::from(format!("detail-tab-content-{tab_key}"));
        let content = motion::fade_quick(
            content_id,
            div()
                .id("detail-tab-panel")
                .role(Role::TabPanel)
                .aria_label(tab_key)
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .child(content),
            cx,
        )
        .into_any_element();

        // Same treatment as `render_sidebar`'s `sidebar` binding:
        // `w(px(width))` stays instant (every layout budget that reads
        // `panes` is correct from frame one), only opacity and
        // a slide animate.
        let covered = self.overlay_open();
        let panel = ui::region(div(), "details", Role::Complementary, "Details", covered)
            .w(px(width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            // A fixed `w(px(width))` plus `flex_none()` guarantees this
            // container's own box never grows or shrinks — it does *not*
            // guarantee its children stop there. Without
            // `min_w_0()` here, `content` (Details/Files/Changes) was still
            // free to stretch past `width` following its own widest,
            // unshrunk descendant (a long commit subject, in practice), and
            // `overflow_hidden()` is what actually clips that back down to
            // the pane's real edge — the `min_w_0()` a level down in
            // `detail_panel::render_details` narrows the *available* width
            // this container hands down, but only this container's own
            // overflow behavior stops content from bleeding past it when
            // something is still wider than that. Every `content` variant
            // below already carries its own `min_w_0()`/scroll handling
            // internally; this is the pane boundary that makes those
            // guarantees actually bite.
            .min_w_0()
            .overflow_hidden()
            // A chrome pane like the sidebar, not a plate proud of one —
            // `surface_raised` is for opaque pills/chips proud of a panel,
            // not for a whole panel's own background, so this reads as
            // `surface`, the same chrome tone titlebar/sidebar/footer use.
            .bg(theme.surface)
            .border_l_1()
            .border_color(theme.border)
            .child(detail_panel::render_header(info, &theme))
            .child(self.render_detail_tab_bar(&theme, cx))
            .child(content);

        // Enters from further off the window's right edge than its resting
        // position (`start_offset_px` positive — see `motion::pane_in`'s
        // doc), mirroring the sidebar's own leading-edge slide.
        motion::pane_in("detail-panel-pane", panel, 8.0, cx).into_any_element()
    }

    /// The Details/Files/Changes switch, as a segmented control rather than
    /// three plain text buttons.
    fn render_detail_tab_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        // TUI parity (`tui::view`'s `"changes ({})"`): the Changes tab wears
        // the same exact-count convention once `self.details` has loaded —
        // zero extra cost, `dirty_total` is already computed for the
        // selected worktree's detail panel. Plain "Changes" while it's
        // still loading, same as every other detail-panel field that
        // degrades to its bare label until `details` arrives.
        let changes_label: SharedString = match &self.details {
            Some(details) => match details.dirty_total {
                Some(n) => format!("Changes ({n})").into(),
                None => "Changes (unavailable)".into(),
            },
            None => "Changes".into(),
        };
        div()
            .id("detail-tabs")
            .role(Role::TabList)
            .aria_label("Worktree details")
            .flex_none()
            .flex()
            .items_center()
            .gap(px(theme::SPACE_4))
            .px(px(theme::SPACE_12))
            .py(px(theme::SPACE_8))
            .border_b_1()
            .border_color(theme.border)
            .child(self.render_detail_tab(
                DetailTab::Details,
                "Details",
                "Details".into(),
                theme,
                cx,
            ))
            .child(self.render_detail_tab(DetailTab::Files, "Files", "Files".into(), theme, cx))
            .child(self.render_detail_tab(DetailTab::Changes, "Changes", changes_label, theme, cx))
    }

    /// One tab segment: the selected tab carries the wash plus a 2px accent
    /// underline (unselected are `text_muted`) — a wash alone would read
    /// the same as `render_sort_control`'s segments, so the underline is
    /// what tells a tab apart from a sort option at a glance, while
    /// keeping the accent off the fill (identity/focus only, never
    /// structural).
    fn render_detail_tab(
        &self,
        tab: DetailTab,
        id_label: &'static str,
        display_label: SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.detail_tab == tab;
        let styled = div()
            // `.id(..)` stays keyed on the tab's static label — never the
            // dynamic `"Changes (N)"` display text — so this element's
            // identity (and gpui's per-frame diffing of it) doesn't change
            // shape every time the dirty count does.
            .id(id_label)
            .role(Role::Tab)
            .aria_label(display_label.clone())
            .aria_selected(active)
            .tab_index(0)
            .tab_stop(theme.tab_stops)
            .focus(ui::focus_ring(theme))
            .relative()
            .px(px(theme::SPACE_12))
            .py(px(theme::SPACE_6))
            .rounded(px(theme::RADIUS_CONTROL))
            .cursor_default()
            .text_size(px(ui::TEXT_SM))
            .when(active, |d| {
                d.bg(theme.element_active).text_color(theme.text)
            })
            .when(!active, |d| {
                d.text_color(theme.text_muted)
                    .hover(|s| s.bg(theme.element_hover))
            })
            .child(display_label)
            .when(active, |d| {
                d.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left(px(theme::SPACE_12))
                        .right(px(theme::SPACE_12))
                        .h(px(2.0))
                        .bg(theme.accent),
                )
            });
        styled
            .on_press(cx.listener(move |this, _, window, cx| {
                this.set_detail_tab(tab, window, cx);
            }))
            .into_any_element()
    }

    /// The Files tab: a fixed-width, independently scrolling virtualized tree
    /// column, then the selected file's virtualized diff filling the rest of
    /// the panel.
    fn render_files_tab(
        &self,
        worktree_path: &Path,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tree_panel = self.render_file_tree(worktree_path, theme, cx);
        let diff_panel = self.render_selected_file_diff(theme, cx);
        let tree_handle = self.files_tree_scroll.0.borrow().base_handle.clone();
        let diff_handle = self.files_diff_scroll.0.borrow().base_handle.clone();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .child(
                // `.relative()` wrapper, sibling of the scrolling list — see
                // `render_changes_tab`'s identical reasoning.
                div()
                    .id("file-tree")
                    .role(Role::Tree)
                    .aria_label("Files")
                    .relative()
                    .w(px(220.0))
                    .flex_none()
                    .h_full()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(theme.border)
                    .child(tree_panel)
                    .child(ui::scrollbar("file-tree-scrollbar", &tree_handle)),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(diff_panel)
                    .child(ui::scrollbar("file-diff-scrollbar", &diff_handle)),
            )
            .into_any_element()
    }

    /// The tree column's content: a loading/error/empty state for the root
    /// listing, or a virtualized `uniform_list` over the cached flattened tree
    /// (`FileBrowserState::flat_rows`) with click handling wired here.
    fn render_file_tree(
        &self,
        worktree_path: &Path,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(tree) = self.file_trees.get(worktree_path) else {
            return ui::empty_hint("Loading files…", theme).into_any_element();
        };
        match tree.dir_state(Path::new("")) {
            None | Some(file_browser::DirState::Loading) => {
                ui::empty_hint("Loading files…", theme).into_any_element()
            }
            Some(file_browser::DirState::Error(e)) => {
                ui::empty_hint_error(format!("Could not list files: {e}"), theme).into_any_element()
            }
            Some(file_browser::DirState::Loaded(entries)) if entries.is_empty() => {
                ui::empty_hint("This worktree has no files.", theme).into_any_element()
            }
            Some(file_browser::DirState::Loaded(_)) => {
                let row_count = tree.flat_rows().len();
                let wt_path = worktree_path.to_path_buf();
                uniform_list(
                    "file-tree-scroll",
                    row_count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                        let Some(tree) = this.file_trees.get(&wt_path) else {
                            return Vec::new();
                        };
                        let theme = this.chrome_theme(cx);
                        let selected = tree.selected_file();
                        let rows = tree.flat_rows();
                        range
                            .filter_map(|ix| {
                                let row = rows.get(ix)?;
                                let rel_path = row.rel_path.clone();
                                let is_dir = row.is_dir;
                                Some(
                                    file_browser::render_flat_row(row, selected, &theme, cx)
                                        .on_press(cx.listener(move |this, _, _window, cx| {
                                            if is_dir {
                                                this.toggle_file_dir(rel_path.clone(), cx);
                                            } else {
                                                this.select_tree_file(rel_path.clone(), cx);
                                            }
                                        })),
                                )
                            })
                            .collect()
                    }),
                )
                .track_scroll(&self.files_tree_scroll)
                .flex_1()
                .py(px(6.0))
                .into_any_element()
            }
        }
    }

    fn render_selected_file_diff(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        match &self.selected_file_diff {
            SelectedFileDiff::Unselected => {
                ui::empty_hint("Select a file to see its changes.", theme).into_any_element()
            }
            SelectedFileDiff::Loading => ui::empty_hint("Loading diff…", theme).into_any_element(),
            SelectedFileDiff::NoChanges => {
                ui::empty_hint("This file has no uncommitted changes.", theme).into_any_element()
            }
            SelectedFileDiff::Error(e) => {
                ui::empty_hint_error(format!("Could not load diff: {e}"), theme).into_any_element()
            }
            SelectedFileDiff::Changed(rows) => {
                let row_count = rows.len();
                uniform_list(
                    "file-diff-scroll",
                    row_count,
                    cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                        let SelectedFileDiff::Changed(rows) = &this.selected_file_diff else {
                            return Vec::new();
                        };
                        let theme = this.chrome_theme(cx);
                        range
                            .filter_map(|ix| {
                                let row = rows.get(ix)?;
                                Some(diff_view::render_display_row(ix, row, &theme))
                            })
                            .collect()
                    }),
                )
                .track_scroll(&self.files_diff_scroll)
                .flex_1()
                .p(px(14.0))
                .into_any_element()
            }
        }
    }

    /// The Changes tab: every uncommitted file's diff for the selected
    /// worktree, virtualized over `self.changes_rows`.
    fn render_changes_tab(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let changes_handle = self.changes_scroll.0.borrow().base_handle.clone();
        let body: AnyElement = match &self.changes {
            ChangesState::Loading => ui::empty_hint("Computing changes…", theme).into_any_element(),
            ChangesState::Error(e) => {
                ui::empty_hint_error(format!("Could not compute changes: {e}"), theme)
                    .into_any_element()
            }
            ChangesState::Loaded(diffs) if diffs.is_empty() => {
                diff_view::empty_note("No uncommitted changes", theme)
            }
            ChangesState::Loaded(_) => {
                let row_count = self.changes_rows.len();
                uniform_list(
                    "changes-scroll",
                    row_count,
                    cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                        let theme = this.chrome_theme(cx);
                        range
                            .filter_map(|ix| {
                                let row = this.changes_rows.get(ix)?;
                                match row {
                                    diff_view::DiffDisplayRow::FileHeader {
                                        path,
                                        status,
                                        collapsed,
                                        collapsible: true,
                                    } => {
                                        let toggle_path = path.to_string();
                                        Some(
                                            diff_view::render_file_header(
                                                ix, path, *status, *collapsed, true, &theme,
                                            )
                                            .on_press(cx.listener(move |this, _, _window, cx| {
                                                this.toggle_diff_collapsed(toggle_path.clone(), cx);
                                            }))
                                            .into_any_element(),
                                        )
                                    }
                                    _ => Some(diff_view::render_display_row(ix, row, &theme)),
                                }
                            })
                            .collect()
                    }),
                )
                .track_scroll(&self.changes_scroll)
                .flex_1()
                .p(px(14.0))
                .into_any_element()
            }
        };
        let edges = ui::scroll_edges(
            f32::from(changes_handle.offset().y),
            f32::from(changes_handle.max_offset().y),
        );
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body)
            .when(edges.leading, |this| {
                this.child(ui::scroll_fade_top(theme.surface, theme::SPACE_24))
            })
            .when(edges.trailing, |this| {
                this.child(ui::scroll_fade_bottom(theme.surface, theme::SPACE_24))
            })
            .child(ui::scrollbar("changes-scrollbar", &changes_handle))
            .into_any_element()
    }
}

/// Character budget for a sidebar repo row's path — see
/// `worktree_list::ROW_PATH_MAX_CHARS`'s doc for why this is an
/// approximate, always-fits-the-narrow-case budget rather than exact pixel
/// arithmetic, and `detail_panel::LABEL_WIDTH`'s doc for why any of this is
/// necessary instead of gpui's own `.truncate()`. `SIDEBAR_WIDTH` (248) is
/// fixed, so in principle this could be exact the way the detail panel's
/// fact values are — left approximate anyway since the icon glyph beside
/// it isn't a clean constant the way `LABEL_WIDTH`/`COMMIT_SHA_WIDTH` are,
/// and an approximate budget already comfortably fits this narrower,
/// simpler row.
pub(super) const SIDEBAR_PATH_MAX_CHARS: usize = 28;

/// Where a repository lives, home-relative and without the repo's own
/// directory name — the sidebar already shows that on the line above, and
/// what disambiguates two repos with the same name is the folder holding
/// them. Capped at [`SIDEBAR_PATH_MAX_CHARS`] with a leading ellipsis (the
/// tail — the folder actually holding the repo — is what disambiguates, so
/// it's what has to survive), via the same `truncate_path_tail` mechanism
/// `detail_panel`/`worktree_list` use for their own paths.
fn parent_label(path: &std::path::Path) -> String {
    let parent = path.parent().unwrap_or(path);
    detail_panel::truncate_path_tail(&ui::display_path(parent), SIDEBAR_PATH_MAX_CHARS)
}

/// Missing/prunable worktrees the active repository has right now, using the
/// same baseline `dialogs::PruneState::new()` starts with (`merged`/`gone`
/// both off) — see `render_list`'s use of this next to the toolbar's Prune…
/// button. A free function over `(repo, rows)` rather than a `&self` method
/// so it is directly testable against a synthetic repo/rows, the same shape
/// `crate::dialogs`'s own prune tests already use, rather than only
/// reachable through a live `WtmApp`.
pub(super) fn prunable_count(repo: &OpenRepo, rows: &[WorktreeInfo]) -> usize {
    data::prune_candidates(repo, rows, false, false, false).len()
}

/// The window controls Linux draws in its own title bar when the compositor
/// grants client-side decorations — minimize, maximize/restore, and close,
/// in the right-side order GNOME and KDE both use (`render_titlebar` places
/// this last, after every other title-bar button). macOS never renders
/// this: it always keeps `Decorations::Server` and its real traffic lights
/// instead — see `render_titlebar`'s `csd` guard.
fn render_window_controls(theme: &Theme, cx: &mut Context<WtmApp>) -> impl IntoElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(2.0))
        .child(
            window_control_button("win-minimize", "Minimize", theme)
                // A single horizontal line, the shape every desktop
                // environment uses for minimize.
                .child(div().w(px(10.0)).h(px(1.0)).bg(theme.text_faint))
                .on_press(|_, window, _cx| window.minimize_window()),
        )
        .child(
            window_control_button("win-maximize", "Maximize", theme)
                // A small square outline for maximize/restore.
                .child(
                    div()
                        .w(px(9.0))
                        .h(px(9.0))
                        .border_1()
                        .border_color(theme.text_faint),
                )
                .on_press(|_, window, _cx| window.zoom_window()),
        )
        .child(
            window_control_button("win-close", "Close", theme)
                .child(ui::icon(icons::CLOSE, 12.0, theme.text_faint))
                .on_press(cx.listener(|this, _, window, _| menus::close_window(this, window))),
        )
}

/// The base of a Linux window-control button: the same hover square
/// `ui::icon_button` uses (`theme::ICON_BUTTON_SIZE`), but built here
/// directly rather than through it, since minimize/maximize need a
/// caller-supplied glyph in place of an svg icon.
fn window_control_button(id: &'static str, name: &'static str, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(name)
        .w(px(theme::ICON_BUTTON_SIZE))
        .h(px(theme::ICON_BUTTON_SIZE))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(px(theme::RADIUS_CONTROL))
        .cursor_default()
        .hover(|this| this.bg(theme.element_hover))
}

/// The footer's default (no active status message) hint line: the highest-
/// value keybindings as [`ui::kbd`] chips rather than plain text, so a
/// shortcut named in the footer looks like the same shortcut everywhere
/// else in the app instead of a bare string.
fn render_footer_hints(host_shown: bool, theme: &Theme, content_column: f32) -> AnyElement {
    // Every hint here is a short, fixed, known-at-compile-time string, so
    // rather than shrinking/truncating one to fit (gpui 0.2.2's
    // text-measurement caching bug makes that collapse to 2-3 characters
    // with no ellipsis — see `detail_panel::LABEL_WIDTH`), this drops
    // whole hints by priority (`layout::FooterHints`) once the live
    // content column reports there isn't room for all of them.
    const LIST_HINTS: [(&str, &str); 3] =
        [("↑↓", "select"), ("⏎", "open in editor"), ("⌘R", "reload")];
    // A host's rows are selected by clicking; arrows and Enter do nothing.
    const HOST_HINTS: [(&str, &str); 3] = [("⌘⌫", "remove"), ("⌘R", "rescan"), ("⎋", "clear")];
    use layout::FooterHints;
    let shown = match FooterHints::for_content_column(content_column) {
        FooterHints::All => 3,
        FooterHints::Core => 2,
        FooterHints::Minimal => 1,
        FooterHints::None => return div().into_any_element(),
    };
    let hints = if host_shown { &HOST_HINTS } else { &LIST_HINTS };
    div()
        .flex()
        .items_center()
        .gap(px(theme::SPACE_6))
        .text_color(theme.text_ghost)
        .children(hints[..shown].iter().flat_map(|&(key, label)| {
            [
                ui::kbd(key, theme).into_any_element(),
                label.into_any_element(),
            ]
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use wtm::config::Config;
    use wtm::model::WorktreeStatus;
    use wtm::repo::RepoContext;

    use super::*;

    fn fake_repo(protected_branches: Vec<String>) -> OpenRepo {
        OpenRepo {
            ctx: RepoContext {
                main_root: PathBuf::from("/tmp/repo"),
                git_dir: PathBuf::from("/tmp/repo/.git"),
                repo_name: "repo".to_string(),
            },
            config: Config {
                prune: wtm::config::PruneConfig { protected_branches },
                ..Config::default()
            },
            default_base: None,
            default_base_label: String::new(),
            remote_urls: data::RemoteUrlCache::default(),
        }
    }

    fn worktree(name: &str, is_main: bool, missing: bool, prunable: bool) -> WorktreeInfo {
        WorktreeInfo {
            name: name.to_string(),
            path: PathBuf::from(format!("/tmp/{name}")),
            branch: Some(name.to_string()),
            head: None,
            is_main,
            is_missing: missing,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: prunable,
            status: Some(WorktreeStatus {
                dirty: false,
                dirty_count: 0,
                ahead: None,
                behind: None,
                upstream_gone: false,
                merged: false,
                new: false,
                unique_commits: None,
            }),
        }
    }

    #[test]
    fn prunable_count_is_zero_with_nothing_stale() {
        let repo = fake_repo(vec![]);
        let rows = vec![
            worktree("main", true, false, false),
            worktree("feature", false, false, false),
        ];
        assert_eq!(prunable_count(&repo, &rows), 0);
    }

    #[test]
    fn prunable_count_matches_missing_and_prunable_rows() {
        let repo = fake_repo(vec![]);
        let rows = vec![
            worktree("main", true, false, false),
            worktree("gone-dir", false, true, false),
            worktree("stale", false, false, true),
            worktree("fine", false, false, false),
        ];
        assert_eq!(prunable_count(&repo, &rows), 2);
    }

    #[test]
    fn prunable_count_never_counts_the_main_worktree() {
        // The main worktree can never be missing or prunable in practice,
        // but `candidates` itself refuses it unconditionally — assert that
        // guarantee holds through this free function too.
        let repo = fake_repo(vec![]);
        let rows = vec![worktree("main", true, true, true)];
        assert_eq!(prunable_count(&repo, &rows), 0);
    }

    #[test]
    fn prunable_count_skips_protected_branches() {
        let repo = fake_repo(vec!["release".to_string()]);
        let rows = vec![worktree("release", false, true, true)];
        assert_eq!(prunable_count(&repo, &rows), 0);
    }
}
