//! What lies on the desk around the open worktree: the sidebar with the
//! repositories and hosts, the toolbar, the worktree list and the line of text
//! at the bottom. The worktree's page is in [`super::page`], dialogs are in
//! [`super::dialog_forms`].
//!
//! It reads `WtmApp` state and wires clicks through `cx.listener` to methods
//! in `selection` and `commands`.

use super::*;

use gpui::{KeyboardButton, Toggled};

use crate::motion;
use crate::worktree_list::{RowView, MARK_SIZE};

/// How wide a list may get when it has the window to itself. Wider, and the
/// two ends of a row no longer read as one line.
const LIST_MAX_WIDTH: f32 = 1040.0;

impl WtmApp {
    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.chrome_theme(cx);
        let active_path = self.active.as_ref().map(|r| r.path().to_path_buf());
        let repositories = div()
            .id("repositories")
            .role(Role::ListBox)
            .aria_label("Repositories")
            .flex()
            .flex_col()
            .children(
                self.repos
                    .iter()
                    .map(|entry| self.render_repo_row(entry, active_path.as_deref(), &theme, cx)),
            )
            .when(self.repos.is_empty(), |this| {
                this.child(sidebar_hint("No repositories yet.", &theme))
            });
        let add = ui::icon_button_with_tooltip(
            "add-repository",
            icons::PLUS,
            "Add Repository · ⌘⇧O",
            &theme,
        )
        .on_press(cx.listener(|this, _, window, cx| {
            this.on_add_repository(&AddRepository, window, cx);
        }));

        let covered = self.overlay_open();
        let sidebar = ui::region(div(), "sidebar", Role::Navigation, "Sidebar", covered)
            .w(px(theme::SIDEBAR_WIDTH))
            .h_full()
            .flex()
            .flex_none()
            .flex_col()
            // The title bar is transparent, so the sidebar starts under the
            // traffic lights and has to leave room for them.
            .child(ui::drags_window(
                div().w_full().h(px(ui::TITLEBAR_HEIGHT)).flex_none(),
            ))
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
                    .gap(px(theme::SPACE_16))
                    .px(px(theme::SPACE_8))
                    .child(sidebar_section("Repositories", add, repositories, &theme))
                    .child(self.render_host_section(&theme, cx)),
            )
            .child(
                div().flex_none().p(px(theme::SPACE_8)).child(
                    ui::action_row("settings", icons::SETTINGS, "Settings", None, &theme)
                        .aria_keyshortcuts(ui::key_label("⌘,").into_owned())
                        .tooltip(ui::tooltip("Settings · ⌘,"))
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_open_settings(&OpenSettings, window, cx);
                        })),
                ),
            );
        // Slides in from its own edge of the window.
        motion::pane_in("sidebar-pane", sidebar, -8.0, cx)
    }

    fn render_repo_row(
        &self,
        entry: &RepoEntry,
        active_path: Option<&Path>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = active_path == Some(entry.path.as_path());
        let missing = self.missing_repos.contains(&entry.path);
        let path = entry.path.clone();
        let parent = ui::display_path(entry.path.parent().unwrap_or(&entry.path));
        let mut name = format!("{}, {parent}", entry.name);
        if missing {
            name.push_str(", folder not found");
        }
        let hint = if missing {
            "This repository's folder could not be found. \
             Right-click to remove it from the sidebar."
                .to_string()
        } else {
            entry.path.display().to_string()
        };
        // The name alone is enough, unless two repositories share it.
        let same_name = |other: &&RepoEntry| other.name == entry.name;
        let ambiguous = self.repos.iter().filter(same_name).count() > 1;

        sidebar_row(
            SharedString::from(entry.path.display().to_string()),
            name,
            is_active,
            if missing {
                icons::WARNING
            } else {
                icons::FOLDER
            },
            if missing {
                theme.warning
            } else {
                theme.text_muted
            },
            theme,
        )
        .child(
            div()
                .flex_none()
                .max_w(px(150.0))
                .truncate()
                .text_color(if missing {
                    theme.text_faint
                } else {
                    theme.text
                })
                .child(entry.name.clone()),
        )
        .when(ambiguous, |this| {
            this.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(ui::TEXT_XS))
                    .text_color(theme.text_faint)
                    .child(parent),
            )
        })
        .tooltip(ui::tooltip(hint))
        .on_press(cx.listener({
            let path = path.clone();
            move |this, _, _window, cx| this.select_repo(path.clone(), cx)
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

    /// The one toolbar: where you are on the left, what you can do with all of
    /// it on the right. What you can do with one worktree is on its page.
    ///
    /// The strip moves the window. On Linux, when the compositor leaves the
    /// decorations to the app, it also has the window controls.
    pub(super) fn render_toolbar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.chrome_theme(cx);
        let (title, place) = match (&self.host, &self.active) {
            (Some(view), _) => (view.host.name.clone(), view.host.destination.clone()),
            (None, Some(repo)) => (repo.name().to_string(), ui::display_path(repo.path())),
            (None, None) => ("wtm".to_string(), String::new()),
        };
        // An X11 window manager without decoration support keeps its own title
        // bar whatever `main.rs` asked for, and macOS always does.
        let csd = matches!(window.window_decorations(), Decorations::Client { .. });
        let has_repo = self.active.is_some() && self.host.is_none();

        ui::drags_window(div())
            .h(px(ui::TITLEBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(theme::SPACE_4))
            .px(px(theme::SPACE_8))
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
                    .overflow_hidden()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(theme::SPACE_8))
                    .px(px(theme::SPACE_4))
                    .child(
                        div()
                            .min_w_0()
                            .max_w(px(280.0))
                            .truncate()
                            .text_size(px(ui::TEXT_LG))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(ui::text(title)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(ui::TEXT_SM))
                            .text_color(theme.text_faint)
                            .child(place),
                    )
                    // Under CSD no native title bar is left to move the window
                    // by. The buttons are siblings, so a press on one of them
                    // never gets here.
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
                ui::icon_button_with_tooltip("search", icons::SEARCH, "Search · ⌘K", &theme)
                    .on_press(cx.listener(|this, _, window, cx| {
                        this.on_open_palette(&OpenPalette, window, cx);
                    })),
            )
            .when(has_repo, |this| {
                this.child(self.render_fetch_button(&theme, cx))
            })
            .child(self.render_reload_button(&theme, cx))
            // The page has this button while it is open.
            .when(has_repo && !self.shows_page(), |this| {
                this.child(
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
            })
            .when(has_repo, |this| {
                this.child(
                    div().flex_none().px(px(theme::SPACE_4)).child(
                        ui::toolbar_button(
                            "toolbar-new-worktree",
                            icons::PLUS,
                            "New Worktree",
                            ButtonVariant::Secondary,
                            &theme,
                        )
                        .aria_keyshortcuts(ui::key_label("⌘N").into_owned())
                        .tooltip(ui::tooltip("New Worktree · ⌘N"))
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_new_worktree(&NewWorktree, window, cx);
                        })),
                    ),
                )
            })
            .when(has_repo, |this| {
                this.child(
                    ui::icon_button_with_tooltip(
                        "toggle-detail-panel",
                        icons::PANEL_RIGHT,
                        "Toggle Worktree Page · ⌘I",
                        &theme,
                    )
                    .on_press(cx.listener(|this, _, window, cx| {
                        this.on_toggle_detail_panel(&ToggleDetailPanel, window, cx);
                    })),
                )
            })
            .when(csd, |this| this.child(render_window_controls(&theme, cx)))
    }

    /// Off while a fetch runs, so Tab skips it and a screen reader says so.
    fn render_fetch_button(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if self.fetching {
            let button =
                ui::icon_button_with_tooltip("toolbar-fetch", icons::FETCH, "Fetching…", theme);
            return ui::disabled(button.opacity(0.4)).into_any_element();
        }
        ui::icon_button_with_tooltip("toolbar-fetch", icons::FETCH, "Fetch · ⌘⇧F", theme)
            .on_press(cx.listener(|this, _, window, cx| {
                this.on_fetch_remote(&FetchRemote, window, cx);
            }))
            .into_any_element()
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

    /// The width of one row: the list without the space at its sides.
    pub(super) fn row_width(&self, window: &Window) -> f32 {
        let panes = self.panes(window);
        let sheet = if panes.detail.is_some() {
            panes.list
        } else {
            (panes.list - theme::SPACE_8 * 2.0).min(LIST_MAX_WIDTH)
        };
        sheet - theme::SPACE_8 * 2.0
    }

    /// Everything between the toolbar and the footer: the list and the open
    /// page, or one sheet with whatever else there is to show.
    pub(super) fn render_body(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.chrome_theme(cx);
        let panes = self.panes(window);
        if let Some(width) = panes.detail {
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(
                    div()
                        .w(px(panes.list))
                        .flex_none()
                        .h_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(self.render_list(window, cx)),
                )
                .child(self.render_page(width, cx))
                .into_any_element();
        }
        let content = if self.host.is_some() {
            self.render_host_pane(window, cx)
        } else {
            self.render_list(window, cx)
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .pr(px(layout::PAGE_MARGIN))
            .when(!panes.sidebar, |this| this.pl(px(layout::PAGE_MARGIN)))
            .child(
                ui::sheet(&theme)
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(LIST_MAX_WIDTH))
                            .min_w_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(content),
                    ),
            )
            .into_any_element()
    }

    /// The worktrees, or what to do while there are none to list.
    fn render_list(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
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
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(self.render_list_head(window, &theme, cx))
            .child(self.render_rows(&theme, cx))
            // At the foot, so that rows stay put under the pointer while it
            // goes from one checkbox to the next.
            .child(if self.multi_selected.len() > 1 {
                self.render_selection_bar(
                    self.multi_selected.len(),
                    if cfg!(windows) {
                        "Shift+click extends · Ctrl+click toggles · Esc clears"
                    } else {
                        "⇧-click extends · ⌘-click toggles · ⎋ clears"
                    },
                    &theme,
                    cx,
                )
                .into_any_element()
            } else {
                self.render_cleanup_bar(&theme, cx).into_any_element()
            })
            .into_any_element()
    }

    /// The filter, how many worktrees it leaves, and their order.
    fn render_list_head(
        &self,
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // The field stays mounted behind an open dialog and takes its Tab stop
        // from here, not from `theme.tab_stops` as everything else does.
        self.filter_input
            .update(cx, |input, cx| input.set_tab_stop(theme.tab_stops, cx));
        let has_filter = !self.filter_input.read(cx).value().trim().is_empty();
        // While the filter has the keyboard, it stays the focused control, so
        // the row that ↑/↓ and Enter act on is read out instead.
        let filtering = self.filter_input.focus_handle(cx).is_focused(window);
        let selected = self.selected_row().filter(|_| filtering);
        let selected = selected.map(|info| info.display_name().to_string());

        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_8))
            .px(px(theme::SPACE_8))
            .pb(px(theme::SPACE_8))
            .when(!self.shows_page(), |this| this.pt(px(theme::SPACE_12)))
            .child(
                ui::search_well(filtering, theme)
                    .child(div().flex_1().min_w_0().child(self.filter_input.clone()))
                    .when(has_filter, |this| {
                        this.child(
                            ui::glyph_button(
                                "clear-filter",
                                ui::icon(icons::CLOSE, 12.0, theme.text_muted),
                                "Clear Filter",
                                theme,
                            )
                            .size(px(20.0))
                            .on_press(
                                cx.listener(|this, _, window, cx| this.clear_filter(window, cx)),
                            ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(theme::SPACE_8))
                    .pl(px(theme::SPACE_8))
                    .child(worktree_list::render_header(
                        self.visible_rows.len(),
                        self.rows.len(),
                        filtering,
                        cx,
                    ))
                    .child(self.render_sort_control(theme, cx)),
            )
            .when_some(selected, |this, branch| {
                this.child(ui::announcement("filter-selected", branch))
            })
    }

    fn render_rows(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let handle = self.list_scroll.0.borrow().base_handle.clone();
        let shown = self.visible_rows.len();
        // The scrollbar is a sibling of the list that scrolls, or it would
        // scroll away with the rows.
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
                    cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                        let theme = this.chrome_theme(cx);
                        // Once per pass, as every row's age counts from it.
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        let width = this.row_width(window);
                        let list_focused =
                            !this.overlay_open() && this.focus_handle.is_focused(window);
                        range
                            .map(|ix| {
                                this.render_list_row(ix, now, width, list_focused, &theme, cx)
                            })
                            .collect()
                    }),
                )
                .track_scroll(&self.list_scroll)
                .flex_1()
                .px(px(theme::SPACE_8))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        this.open_empty_space_context_menu(event.position, cx);
                    }),
                ),
            )
            .child(ui::scrollbar("worktree-list-scrollbar", &handle))
            .when(shown == 0, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .child(ui::empty_hint("No worktree matches the filter.", theme)),
                )
            })
    }

    fn render_list_row(
        &self,
        display_ix: usize,
        now: i64,
        width: f32,
        list_focused: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ix = self.visible_rows[display_ix];
        let info = &self.rows[ix];
        let selected = self.is_row_selected(ix);
        let age = self.activity.get(&info.path);
        // A name of its own per row, or hovering one shows every checkbox.
        let group = SharedString::from(format!("wt-row-{ix}"));
        // `multi_selected` never holds just one row (`apply_selection_set`).
        let selecting = !self.multi_selected.is_empty();
        let view = RowView {
            selected,
            awaiting_status: self.awaiting_status,
            trailing: age.map(|&t| data::relative_age(t, now)),
            width,
            checkbox: selecting,
            group: group.clone(),
        };
        let on_desk = self.shows_page();
        let card = worktree_list::render_row(info, ix, view, theme)
            .map(|row| ui::list_index(row, display_ix))
            .when(selected && on_desk, |row| ui::on_sheet(row, theme))
            // The window's root has the keyboard, and ↑/↓/Enter act on this row.
            .when(list_focused && self.selected == Some(ix), |row| {
                row.aria_active_descendant()
            })
            .on_action(cx.listener(move |this, _: &ShowContextMenu, _, cx| {
                this.open_worktree_context_menu(ix, KEYBOARD_MENU_POSITION, cx);
            }))
            .on_press(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let modifiers = event.modifiers();
                if modifiers.shift {
                    this.extend_selection_range(ix, cx);
                } else if ui::primary_held(modifiers) {
                    this.toggle_row_selection(ix, cx);
                } else {
                    this.select(ix, cx);
                    // A double click opens it, as Enter does.
                    let enter = matches!(
                        event,
                        ClickEvent::Keyboard(key) if key.button == KeyboardButton::Enter
                    );
                    if enter || event.click_count() == 2 {
                        this.open_row_in_editor(ix, window, cx);
                    }
                }
            }));
        div()
            .relative()
            .pb(px(theme::LIST_ROW_PITCH - theme::LIST_ROW_HEIGHT))
            .group(group.clone())
            .child(card)
            .child(Self::render_row_checkbox(
                ix,
                info.display_name(),
                selected,
                selecting,
                group,
                theme,
                cx,
            ))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.open_worktree_context_menu(ix, event.position, cx);
                    cx.stop_propagation();
                }),
            )
            .into_any_element()
    }

    /// Name, Recent or Status. The selection stays on the same worktree.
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

    /// What a ⌘-click does, for the mouse alone: a checkbox that takes the
    /// place of the row's mark while the pointer is over the row, or on every
    /// row once several are selected.
    fn render_row_checkbox(
        row_ix: usize,
        branch: &str,
        checked: bool,
        selecting: bool,
        group: SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("row-checkbox", row_ix))
            .role(Role::CheckBox)
            .aria_label(format!("Select {branch}"))
            .aria_toggled(Toggled::from(checked))
            .map(|this| row_check(this, checked, theme))
            .cursor_default()
            .when(!selecting, |this| this.opacity(0.0))
            .group_hover(group, |style| style.opacity(1.0))
            .on_press(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                this.toggle_row_selection(row_ix, cx);
                cx.stop_propagation();
            }))
    }

    /// Shown once several rows are selected: how many, and what can be done
    /// with all of them.
    pub(super) fn render_selection_bar(
        &self,
        count: usize,
        hint: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_4))
            .px(px(theme::SPACE_16))
            .py(px(theme::SPACE_8))
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(theme::SPACE_8))
                    .child(
                        ui::announces(div(), "selected-count", format!("{count} selected"), false)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(ui::TEXT_BASE))
                            .text_color(theme.text)
                            .child(format!("{count} selected")),
                    )
                    .child(
                        // What Escape does: with nothing else open it ends the
                        // selection.
                        ui::button("selection-clear", "Clear", ButtonVariant::Ghost, theme)
                            .on_press(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                    )
                    .child(
                        ui::button(
                            "selection-remove",
                            "Remove…",
                            ButtonVariant::Secondary,
                            theme,
                        )
                        .aria_label("Remove Selected")
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_remove_selected(&RemoveSelected, window, cx);
                        })),
                    ),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(ui::TEXT_XS))
                    .text_color(theme.text_faint)
                    .child(hint),
            )
    }

    /// Prune, at the foot of the list it cleans up, with how many worktrees
    /// are done. It opens the dialog that asks first.
    fn render_cleanup_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let finished = self.cached_finished_count;
        let note = match finished {
            0 => String::new(),
            n => format!("{n} finished"),
        };
        let name = match finished {
            0 => "Prune…".to_string(),
            _ => format!("Prune…, {note}"),
        };
        div()
            .flex_none()
            .px(px(theme::SPACE_8))
            .py(px(theme::SPACE_4))
            .child(
                ui::quiet_button("toolbar-prune", name, theme)
                    .tooltip(ui::tooltip("Remove finished worktrees · ⌘⇧P"))
                    .child(
                        div()
                            .w(px(MARK_SIZE))
                            .flex_none()
                            .flex()
                            .justify_center()
                            .child(ui::icon(icons::TRASH, 14.0, theme.text_muted)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pl(px(theme::SPACE_4))
                            .text_size(px(ui::TEXT_BASE))
                            .text_color(theme.text)
                            .child("Prune…"),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(ui::TEXT_SM))
                            .text_color(theme.text_muted)
                            .child(note),
                    )
                    .on_press(cx.listener(|this, _, window, cx| {
                        this.open_prune_dialog(true, window, cx);
                    })),
            )
    }

    /// The line at the bottom: the last message, or the keys worth knowing.
    pub(super) fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.chrome_theme(cx);
        div()
            .id("footer")
            .min_h(px(theme::FOOTER_HEIGHT))
            .w_full()
            .flex()
            .flex_none()
            .items_center()
            .px(px(theme::SPACE_16))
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
                            .focus_visible(ui::focus_ring(&theme))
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
                                    theme.text_muted
                                })
                                .child(message.text.clone())
                                .into_any_element()
                        }
                        None if self.host.is_none() && self.active.is_none() => {
                            div().into_any_element()
                        }
                        None => render_footer_hints(self.host.is_some(), &theme),
                    }),
            )
    }
}

/// Put a checkbox's looks on `el`, over the mark of the row beside it.
pub(super) fn row_check(el: Stateful<Div>, checked: bool, theme: &Theme) -> Stateful<Div> {
    el.absolute()
        .left(px(theme::SPACE_8))
        .top(px((theme::LIST_ROW_HEIGHT - MARK_SIZE) / 2.0))
        .size(px(MARK_SIZE))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(theme::RADIUS_CHIP))
        .border_1()
        .border_color(if checked {
            theme.accent
        } else {
            theme.border_strong
        })
        .bg(if checked { theme.accent } else { theme.bg })
        .when(checked, |this| {
            this.child(ui::icon(icons::CHECK, 11.0, theme.on_accent))
        })
}

/// A heading with an add button, and the rows under it.
pub(super) fn sidebar_section(
    title: &'static str,
    add: impl IntoElement,
    rows: impl IntoElement,
    theme: &Theme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(theme::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .pl(px(theme::SPACE_8))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(ui::TEXT_SM))
                        .text_color(theme.text_muted)
                        .child(ui::text(title)),
                )
                .child(add),
        )
        .child(rows)
}

pub(super) fn sidebar_row(
    id: SharedString,
    name: String,
    selected: bool,
    icon: &'static str,
    icon_color: gpui::Hsla,
    theme: &Theme,
) -> Stateful<Div> {
    ui::row(id, name, selected, theme)
        .h(px(30.0))
        .flex()
        .items_center()
        .gap(px(theme::SPACE_8))
        .text_size(px(ui::TEXT_BASE))
        .child(ui::icon(icon, 14.0, icon_color))
}

pub(super) fn sidebar_hint(text: &'static str, theme: &Theme) -> Div {
    div()
        .px(px(theme::SPACE_8))
        .py(px(theme::SPACE_4))
        .text_size(px(ui::TEXT_SM))
        .text_color(theme.text_faint)
        .child(ui::text(text))
}

/// How many worktrees Prune could remove now without losing work: merged, gone
/// from the remote, or already missing.
pub(super) fn finished_count(repo: &OpenRepo, rows: &[WorktreeInfo]) -> usize {
    dialogs::going(
        &data::prune_candidates(repo, rows, true, true, false),
        false,
    )
}

/// The window controls Linux draws in its own title bar when the compositor
/// grants client-side decorations — minimize, maximize/restore, and close,
/// in the right-side order GNOME and KDE both use (`render_toolbar` places
/// this last, after every other title-bar button). macOS never renders
/// this: it always keeps `Decorations::Server` and its real traffic lights
/// instead — see `render_toolbar`'s `csd` guard.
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

fn render_footer_hints(host_shown: bool, theme: &Theme) -> AnyElement {
    const LIST_HINTS: [(&str, &str); 3] =
        [("↑↓", "select"), ("⏎", "open in editor"), ("⌘K", "search")];
    // A host's rows are selected by clicking; arrows and Enter do nothing.
    const HOST_HINTS: [(&str, &str); 3] = [("⌘⌫", "remove"), ("⌘R", "rescan"), ("⎋", "clear")];
    let hints = if host_shown { HOST_HINTS } else { LIST_HINTS };
    div()
        .flex()
        .items_center()
        .gap(px(theme::SPACE_16))
        .text_size(px(ui::TEXT_XS))
        .text_color(theme.text_faint)
        .children(hints.map(|(key, label)| {
            div()
                .flex()
                .items_center()
                .gap(px(theme::SPACE_6))
                .child(
                    div()
                        .font_family(theme.font_mono)
                        .child(ui::key_label(key).into_owned()),
                )
                .child(label)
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
    fn finished_count_is_zero_with_nothing_stale() {
        let repo = fake_repo(vec![]);
        let rows = vec![
            worktree("main", true, false, false),
            worktree("feature", false, false, false),
        ];
        assert_eq!(finished_count(&repo, &rows), 0);
    }

    #[test]
    fn finished_count_matches_missing_and_prunable_rows() {
        let repo = fake_repo(vec![]);
        let rows = vec![
            worktree("main", true, false, false),
            worktree("gone-dir", false, true, false),
            worktree("stale", false, false, true),
            worktree("fine", false, false, false),
        ];
        assert_eq!(finished_count(&repo, &rows), 2);
    }

    #[test]
    fn finished_count_never_counts_the_main_worktree() {
        // The main worktree can never be missing or prunable in practice,
        // but `candidates` itself refuses it unconditionally — assert that
        // guarantee holds through this free function too.
        let repo = fake_repo(vec![]);
        let rows = vec![worktree("main", true, true, true)];
        assert_eq!(finished_count(&repo, &rows), 0);
    }

    #[test]
    fn finished_count_skips_protected_branches() {
        let repo = fake_repo(vec!["release".to_string()]);
        let rows = vec![worktree("release", false, true, true)];
        assert_eq!(finished_count(&repo, &rows), 0);
    }

    #[test]
    fn finished_count_skips_locked_worktrees() {
        let repo = fake_repo(vec![]);
        let mut locked_missing = worktree("locked-missing", false, true, false);
        locked_missing.is_locked = true;
        let mut locked_merged = worktree("locked-merged", false, false, false);
        locked_merged.is_locked = true;
        locked_merged.status.as_mut().unwrap().merged = true;
        let mut locked_gone = worktree("locked-gone", false, false, false);
        locked_gone.is_locked = true;
        locked_gone.status.as_mut().unwrap().upstream_gone = true;
        locked_gone.status.as_mut().unwrap().unique_commits = Some(0);
        assert_eq!(
            finished_count(&repo, &[locked_missing, locked_merged, locked_gone]),
            0
        );
    }
}
