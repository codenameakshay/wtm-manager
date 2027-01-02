//! The page of the selected worktree: its name and actions, then a tab with
//! its state, its files or its changes. The wording and the plain parts are in
//! [`crate::detail_panel`]; this puts them together with what a click does.

use super::*;

use crate::detail_panel::NextStep;

const PAGE_PADDING: f32 = theme::SPACE_24;

/// From here on the facts go beside the changes and commits, not under them.
const TWO_COLUMNS: f32 = 640.0;

/// From here on the name and the actions fit on one line.
const ACTIONS_BESIDE_NAME: f32 = 480.0;

/// Changed files listed on the first tab. The Changes tab has them all.
const CHANGED_FILES_SHOWN: usize = 6;

impl WtmApp {
    /// Whether the page is open. Without a list to choose from there is none.
    pub(super) fn shows_page(&self) -> bool {
        self.detail_panel_visible
            && self.host.is_none()
            && self.active.is_some()
            && !self.rows.is_empty()
    }

    /// Which panes are on screen this frame, and how wide. Everything that
    /// draws or measures a pane asks here, so none of them can disagree.
    pub(super) fn panes(&self, window: &Window) -> layout::Panes {
        layout::panes(
            f32::from(window.viewport_size().width),
            self.sidebar_visible,
            self.shows_page().then_some(self.detail_tab),
        )
    }

    /// The Details/Files/Changes tab switch, invoked both by the tab bar's
    /// clicks below and by the `ShowDetailsTab`/`ShowFilesTab`/
    /// `ShowChangesTab` actions (`⌘1`/`⌘2`/`⌘3`) registered in
    /// `app::WtmApp`'s `Render` impl.
    pub(super) fn on_show_details_tab(
        &mut self,
        _: &ShowDetailsTab,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_detail_tab(DetailTab::Details, cx);
    }

    pub(super) fn on_show_files_tab(
        &mut self,
        _: &ShowFilesTab,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_detail_tab(DetailTab::Files, cx);
    }

    pub(super) fn on_show_changes_tab(
        &mut self,
        _: &ShowChangesTab,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_detail_tab(DetailTab::Changes, cx);
    }

    fn set_detail_tab(&mut self, tab: DetailTab, cx: &mut Context<Self>) {
        self.detail_tab = tab;
        self.ensure_visible_panel_loaded(cx);
        cx.notify();
    }

    /// The sheet with the page on it, `width` points wide.
    pub(super) fn render_page(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.chrome_theme(cx);
        let sheet = ui::sheet(&theme)
            .w(px(width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .min_w_0();
        let Some(info) = self.selected_row() else {
            return sheet
                .child(ui::empty_hint("Select a worktree to see it here.", &theme))
                .into_any_element();
        };

        let (key, content): (&'static str, AnyElement) = match self.detail_tab {
            DetailTab::Details => ("Overview", self.render_overview(info, width, &theme, cx)),
            DetailTab::Files => ("Files", self.render_files_tab(&info.path, &theme, cx)),
            DetailTab::Changes => ("Changes", self.render_changes_tab(&theme, cx)),
        };
        // Keyed by the tab, so each switch fades in and nothing else does.
        let content = motion::fade_quick(
            SharedString::from(format!("detail-tab-content-{key}")),
            div()
                .id("detail-tab-panel")
                .role(Role::TabPanel)
                .aria_label(key)
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .child(content),
            cx,
        );

        let covered = self.overlay_open();
        let page = ui::region(sheet, "details", Role::Complementary, "Details", covered)
            .child(self.render_page_header(info, width, &theme, cx))
            .child(self.render_tab_bar(&theme, cx))
            .child(content);
        motion::pane_in("detail-panel-pane", page, 8.0, cx).into_any_element()
    }

    /// The worktree's name and folder, and what you can do with it.
    fn render_page_header(
        &self,
        info: &WorktreeInfo,
        width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let full_path = info.path.display().to_string();
        let path_room = (width - 2.0 * PAGE_PADDING - 22.0 - theme::SPACE_4).max(120.0);
        let path_budget = (path_room / ui::CHAR_WIDTH_APPROX).max(16.0) as usize;
        let path = detail_panel::truncate_path_tail(&ui::display_path(&info.path), path_budget);
        let actions = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(theme::SPACE_8))
            .child(
                ui::toolbar_button(
                    "open-selected",
                    icons::OPEN_EXTERNAL,
                    "Open in Editor",
                    ButtonVariant::Primary,
                    theme,
                )
                .aria_keyshortcuts(ui::key_label("⏎").into_owned())
                .tooltip(ui::tooltip("Open in Editor · ⏎"))
                .on_press(cx.listener(|this, _, window, cx| {
                    this.on_open_selected(&OpenSelected, window, cx);
                })),
            )
            .child(
                ui::icon_button_with_tooltip(
                    "page-terminal",
                    icons::TERMINAL,
                    "Open in Terminal · ⌘⇧T",
                    theme,
                )
                .on_press(cx.listener(|this, _, window, cx| {
                    this.on_open_in_terminal(&OpenInTerminal, window, cx);
                })),
            )
            .child(
                ui::icon_button_with_tooltip("page-run", icons::PLAY, "Run Command… · ⌘E", theme)
                    .on_press(cx.listener(|this, _, window, cx| {
                        this.on_run_command(&RunCommand, window, cx);
                    })),
            )
            .child(
                ui::icon_button_with_tooltip("page-more", icons::MORE, "More Actions", theme)
                    .on_press(cx.listener(|this, event: &ClickEvent, _, cx| {
                        let at = match event {
                            ClickEvent::Mouse(click) => click.up.position,
                            _ => KEYBOARD_MENU_POSITION,
                        };
                        if let Some(ix) = this.selected {
                            this.open_worktree_context_menu(ix, at, cx);
                        }
                    })),
            );
        // In a small window the name needs a line of its own.
        let (beside, below) = if width >= ACTIONS_BESIDE_NAME {
            (Some(actions), None)
        } else {
            (None, Some(actions.pt(px(theme::SPACE_8))))
        };
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_4))
            .px(px(PAGE_PADDING))
            .pt(px(theme::SPACE_16))
            .child(
                div()
                    .w_full()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(theme::SPACE_16))
                    .child(detail_panel::render_title(info, theme))
                    .children(beside),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(theme::SPACE_4))
                    .child(
                        ui::reads_as(div(), "page-path", format!("Path: {full_path}"))
                            .min_w_0()
                            .truncate()
                            .font_family(theme.font_mono)
                            .text_size(px(ui::TEXT_SM))
                            .text_color(theme.text_muted)
                            .child(path)
                            .tooltip(ui::tooltip(full_path)),
                    )
                    .child(
                        ui::glyph_button(
                            "page-copy-path",
                            ui::icon(icons::COPY, 12.0, theme.text_faint),
                            "Copy Path · ⌘C",
                            theme,
                        )
                        .size(px(22.0))
                        .on_press(cx.listener(|this, _, window, cx| {
                            this.on_copy_path(&CopyPath, window, cx);
                        })),
                    ),
            )
            .children(below)
    }

    /// The label of the Changes tab, with how many files changed.
    pub(super) fn changes_tab_label(&self) -> SharedString {
        // Prefer the loaded details count; fall back to the row's status count
        // while details are loading or skipped on Files/Changes tabs. Details
        // kept during a refresh are older than the row.
        let loaded = self.details.as_ref().filter(|_| self.details_loaded);
        match loaded.map(|d| d.dirty_total) {
            Some(Some(n)) => format!("Changes ({n})").into(),
            Some(None) => "Changes (unavailable)".into(),
            None => match self
                .selected_row()
                .and_then(|row| row.status.as_ref().map(|s| s.dirty_count))
            {
                Some(n) => format!("Changes ({n})").into(),
                None => "Changes".into(),
            },
        }
    }

    fn render_tab_bar(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let changes = self.changes_tab_label();
        div()
            .id("detail-tabs")
            .role(Role::TabList)
            .aria_label("Worktree details")
            .flex_none()
            .flex()
            .items_center()
            .gap(px(theme::SPACE_4))
            .px(px(PAGE_PADDING - theme::SPACE_8))
            .pt(px(theme::SPACE_12))
            .border_b_1()
            .border_color(theme.border)
            .child(self.render_tab(DetailTab::Details, "Overview", "Overview".into(), theme, cx))
            .child(self.render_tab(DetailTab::Files, "Files", "Files".into(), theme, cx))
            .child(self.render_tab(DetailTab::Changes, "Changes", changes, theme, cx))
    }

    /// `id` stays the same when the label's count changes.
    fn render_tab(
        &self,
        tab: DetailTab,
        id: &'static str,
        label: SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.detail_tab == tab;
        let text = theme.text;
        div()
            .id(id)
            .role(Role::Tab)
            .aria_label(label.clone())
            .aria_selected(active)
            .tab_index(0)
            .tab_stop(theme.tab_stops)
            .focus_visible(ui::focus_ring(theme))
            .relative()
            .h(px(34.0))
            .px(px(theme::SPACE_8))
            .flex()
            .items_center()
            .rounded_t(px(theme::RADIUS_CONTROL))
            .cursor_default()
            .text_size(px(ui::TEXT_BASE))
            .text_color(if active { theme.text } else { theme.text_muted })
            .hover(move |style| style.text_color(text))
            .child(label)
            .when(active, |this| {
                this.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left(px(theme::SPACE_8))
                        .right(px(theme::SPACE_8))
                        .h(px(2.0))
                        .rounded_full()
                        .bg(theme.accent),
                )
            })
            .on_press(cx.listener(move |this, _, _, cx| this.set_detail_tab(tab, cx)))
    }

    /// The first tab: what state the worktree is in, what to do about it, and
    /// what happened in it last.
    fn render_overview(
        &self,
        info: &WorktreeInfo,
        width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let two_columns = width >= TWO_COLUMNS;
        let notes = detail_panel::notes(info, self.awaiting_status, theme);
        let notes = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_8))
            .children(notes.iter().enumerate().map(|(ix, note)| {
                div()
                    .w_full()
                    .min_w_0()
                    .min_h(px(theme::ICON_BUTTON_SIZE))
                    .flex()
                    .items_center()
                    .gap(px(theme::SPACE_12))
                    .child(detail_panel::render_note(ix, note, theme))
                    .children(note.next.map(|next| self.render_next_step(next, theme, cx)))
            }));

        let facts = div()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_12))
            .child(ui::section_title("Branch", theme))
            .children(detail_panel::render_track(info, theme))
            .child(detail_panel::render_facts(
                info,
                self.details.as_ref(),
                theme,
            ));
        let activity = div()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_24))
            .children(self.render_changed_files(theme, cx))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(theme::SPACE_8))
                    .child(ui::section_title("Recent commits", theme))
                    .child(detail_panel::render_commits(self.details.as_ref(), theme)),
            );
        let body = if two_columns {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .gap(px(theme::SPACE_32))
                .child(activity.flex_1())
                .child(facts.flex_none().w(px(248.0)))
        } else {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(theme::SPACE_24))
                .child(activity)
                .child(facts)
        };

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("overview-scroll")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.overview_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(theme::SPACE_20))
                    .px(px(PAGE_PADDING))
                    .py(px(theme::SPACE_16))
                    .child(notes)
                    .child(ui::divider(theme))
                    .child(body),
            )
            .child(ui::scrollbar("overview-scrollbar", &self.overview_scroll))
            .into_any_element()
    }

    /// The button for what a note suggests.
    fn render_next_step(
        &self,
        next: NextStep,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let button = |id, label| ui::button(id, label, ButtonVariant::Secondary, theme);
        match next {
            NextStep::ShowChanges => button("note-changes", "Show Changes").on_press(
                cx.listener(|this, _, _, cx| this.set_detail_tab(DetailTab::Changes, cx)),
            ),
            NextStep::Remove => {
                button("note-remove", "Remove…").on_press(cx.listener(|this, _, window, cx| {
                    if let Some(info) = this.selected_row().cloned() {
                        this.open_remove_dialog_for(info, window, cx);
                    }
                }))
            }
            NextStep::Prune => button("note-prune", "Prune…").on_press(
                cx.listener(|this, _, window, cx| this.on_prune_repo(&PruneRepo, window, cx)),
            ),
        }
        .into_any_element()
    }

    /// The first few changed files. Nothing while there are none.
    fn render_changed_files(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let details = self.details.as_ref()?;
        let files = &details.dirty_files;
        if files.is_empty() {
            return None;
        }
        let total = details.dirty_total.unwrap_or(files.len());
        let shown = files.len().min(CHANGED_FILES_SHOWN);
        let show = |this: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
            this.set_detail_tab(DetailTab::Changes, cx)
        };
        let rows = files[..shown].iter().enumerate().map(|(ix, file)| {
            ui::quiet_button(("changed-file", ix), file.clone(), theme)
                .child(ui::icon(icons::FILE, 12.0, theme.text_faint))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.font_mono)
                        .text_size(px(ui::TEXT_SM))
                        .text_color(theme.text)
                        .child(file.clone()),
                )
                .on_press(cx.listener(show))
        });
        let rows: Vec<_> = rows.collect();
        let more = (total > shown).then(|| {
            let label = format!("Show all {total} changes");
            ui::quiet_button("changed-files-all", label.clone(), theme)
                .child(
                    div()
                        .text_size(px(ui::TEXT_SM))
                        .text_color(theme.text_muted)
                        .child(label),
                )
                .on_press(cx.listener(show))
        });
        let list = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_8))
            .child(ui::section_title("Changed files", theme))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .children(rows)
                    .children(more),
            );
        Some(list.into_any_element())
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
                    .w(px(208.0))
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
                .p(px(theme::SPACE_8))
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
                .px(px(PAGE_PADDING))
                .py(px(theme::SPACE_16))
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
                .px(px(PAGE_PADDING))
                .py(px(theme::SPACE_16))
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
                this.child(ui::scroll_fade_top(theme.bg, theme::SPACE_24))
            })
            .when(edges.trailing, |this| {
                this.child(ui::scroll_fade_bottom(theme.bg, theme::SPACE_24))
            })
            .child(ui::scrollbar("changes-scrollbar", &changes_handle))
            .into_any_element()
    }
}
