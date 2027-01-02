//! Rendering for the Create, Remove, and Prune dialogs, plus the
//! bulk-remove confirmation: the "Dialog rendering" section the original
//! `app.rs` already kept separate from those dialogs' lifecycle logic
//! (which lives in `dialog_actions`). Split into its own file, rather than
//! folded into `chrome`, purely to keep both files a reasonable size —
//! see `chrome`'s own doc comment for the rest of that reasoning.
//!
//! Nothing here mutates `WtmApp` state directly except through the
//! `cx.listener` callbacks wired to `dialog_actions`' methods.

use super::*;
use crate::theme::{RADIUS_CONTROL, SPACE_12, SPACE_16, SPACE_2, SPACE_4, SPACE_6, SPACE_8};
use crate::ui::{TEXT_BASE, TEXT_SM, TEXT_XS};

impl WtmApp {
    // -------------------------------------------------------------
    // Dialog rendering
    // -------------------------------------------------------------

    pub(super) fn render_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::of(cx);
        if matches!(self.dialog, Some(Dialog::Create(_))) && self.active.is_none() {
            // No repo to render the Create form against — close it instead
            // of returning `None` and leaving a phantom dialog blocking
            // every list action.
            self.dialog = None;
            return None;
        }
        match self.dialog.as_mut()? {
            Dialog::Create(state) => {
                let repo_name = self.active.as_ref()?.name().to_string();
                Some(Self::render_create_dialog(
                    state,
                    &repo_name,
                    self.fetching,
                    &self.dialog_focus,
                    &theme,
                    cx,
                ))
            }
            Dialog::Remove(state) => Some(Self::render_remove_dialog(
                state,
                &self.dialog_safe_focus,
                &theme,
                cx,
            )),
            Dialog::Prune(state) => Some(Self::render_prune_dialog(
                state,
                &self.dialog_safe_focus,
                &theme,
                cx,
            )),
            Dialog::AddRepositories(state) => Some(Self::render_add_repositories_dialog(
                state,
                &self.dialog_safe_focus,
                &theme,
                cx,
            )),
        }
    }

    fn render_create_dialog(
        state: &mut CreateState,
        repo_name: &str,
        fetching: bool,
        dialog_focus: &FocusHandle,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let progress = matches!(state.phase, CreatePhase::Progress(_));
        let body: AnyElement = match &state.phase {
            CreatePhase::Form => {
                Self::render_create_form(state, fetching, theme, cx).into_any_element()
            }
            CreatePhase::Progress(progress) => {
                Self::render_create_progress(progress, theme, cx).into_any_element()
            }
        };

        let card = ui::modal_card("create-dialog-card", "New Worktree", 480.0, theme)
            .when(progress, |this| this.track_focus(dialog_focus))
            // Catches Up/Down for the Base field's ref picker — see
            // `WtmApp::on_create_dialog_key_down`'s doc comment for
            // why this lives here rather than on `TextInput`'s own
            // keymap.
            .on_key_down(cx.listener(WtmApp::on_create_dialog_key_down))
            .child(ui::modal_header(
                "New Worktree",
                Some(&format!("in {repo_name}")),
                theme,
            ))
            .child(body);

        present_modal("create-dialog", card, cx)
    }

    /// The line under the branch name: what Create will do, or what is wrong
    /// with the name and a click to fix it.
    fn render_name_note(
        state: &CreateState,
        fetching: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(SPACE_8))
            .text_size(px(TEXT_SM));
        match state.name_note(cx) {
            NameNote::Empty => None,
            NameNote::Problem { why, fix } => Some(
                row.id("create-name-note")
                    .child(ui::inline_error(why, theme))
                    .when_some(fix, |this, name| {
                        this.child(
                            ui::button(
                                "create-use-suggestion",
                                format!("Use {name}"),
                                ButtonVariant::Secondary,
                                theme,
                            )
                            .on_press(cx.listener(
                                move |this, _, window, cx| {
                                    this.use_suggested_name(name.clone(), window, cx)
                                },
                            )),
                        )
                    })
                    .into_any_element(),
            ),
            NameNote::Start(text) => {
                let fetch = state
                    .default_base
                    .as_ref()
                    .is_some_and(|base| base.last_fetch.is_some())
                    .then(|| {
                        let label = if fetching { "Fetching…" } else { "Fetch now" };
                        let button = ui::button("create-fetch", label, ButtonVariant::Ghost, theme);
                        if fetching {
                            ui::disabled(button).into_any_element()
                        } else {
                            button
                                .on_press(cx.listener(|this, _, _, cx| this.fetch_active(cx)))
                                .into_any_element()
                        }
                    });
                Some(
                    row.text_color(theme.text_muted)
                        .child(div().flex_1().min_w_0().child(ui::text(text)))
                        .children(fetch)
                        .into_any_element(),
                )
            }
        }
    }

    fn render_create_form(
        state: &mut CreateState,
        fetching: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        state.ensure_branch_cache(cx);
        let can_submit =
            wtm::commands::add::is_valid_branch_name(state.branch_input.read(cx).value().trim());
        let name_note = Self::render_name_note(state, fetching, theme, cx);
        let base_field = Self::render_base_field(state, theme, cx);
        let filtered = state.cached_branch_indices();

        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_12))
            .px(px(SPACE_16))
            .py(px(SPACE_12))
            .child(labeled_field("Branch", state.branch_input.clone(), theme).children(name_note))
            .child(base_field)
            .child(ui::section_title("Or use an existing branch", theme))
            .child(
                div()
                    .id("create-branch-list")
                    .role(Role::ListBox)
                    .aria_label("Branches")
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_2))
                    .max_h(px(160.0))
                    .overflow_y_scroll()
                    .children(if state.branches_loading {
                        vec![dialog_hint("loading branches…", theme).into_any_element()]
                    } else if filtered.is_empty() {
                        vec![dialog_hint("no matching branches", theme).into_any_element()]
                    } else {
                        filtered
                            .iter()
                            .map(|&ix| {
                                let branch = &state.branches[ix];
                                let row = dialogs::render_branch_row(branch, theme);
                                if branch.is_checked_out {
                                    ui::disabled(row).into_any_element()
                                } else {
                                    let name = branch.name.clone();
                                    let from_remote = branch.from_remote.clone();
                                    row.on_press(cx.listener(move |this, _, window, cx| {
                                        this.select_branch_in_create(
                                            name.clone(),
                                            from_remote.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .into_any_element()
                                }
                            })
                            .collect()
                    }),
            )
            .child({
                let toggle = dialogs::render_toggle(
                    "create-run-setup",
                    "Run setup commands",
                    state.run_setup,
                    !state.setup_available,
                    theme,
                );
                if state.setup_available {
                    toggle
                        .on_press(cx.listener(|this, _, _window, cx| this.toggle_run_setup(cx)))
                        .into_any_element()
                } else {
                    toggle.into_any_element()
                }
            })
            .when(!state.env_files.is_empty(), |this| {
                let enabled = state.can_copy_env();
                let toggle = dialogs::render_toggle(
                    "create-copy-env",
                    format!("Copy {} into new worktrees", state.env_files.join(", ")),
                    state.copy_env && enabled,
                    !enabled,
                    theme,
                );
                this.child(if enabled {
                    toggle
                        .on_press(cx.listener(|this, _, _window, cx| this.toggle_copy_env(cx)))
                        .into_any_element()
                } else {
                    toggle.into_any_element()
                })
            })
            .when_some(state.error.clone(), |this, error| {
                this.child(ui::inline_error(error, theme))
            })
            .when(
                !state.setup_available && state.env_files.is_empty(),
                |this| {
                    this.child(
                        div()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.text_ghost)
                            .child(ui::text(
                                "This repo configures no setup commands or files to copy.",
                            )),
                    )
                },
            )
            .child(
                ui::modal_footer(theme)
                    .child(
                        ui::button("create-cancel", "Cancel", ButtonVariant::Secondary, theme)
                            .on_press(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                    )
                    .child({
                        let button =
                            ui::button("create-confirm", "Create", ButtonVariant::Primary, theme);
                        if can_submit {
                            button
                                .on_press(cx.listener(|this, _, window, cx| {
                                    this.submit_create_dialog(window, cx)
                                }))
                                .into_any_element()
                        } else {
                            ui::disabled(button.opacity(0.4)).into_any_element()
                        }
                    }),
            )
    }

    /// The Base field: its label, the `TextInput` itself (doubling as the
    /// picker's search field — see `dialogs::CreateState`'s doc comment on
    /// why this dialog uses one field for both free-text entry and
    /// filtering rather than a second, dedicated search box), and, while
    /// `state.base_picker_open` is true, the floating ref picker directly
    /// beneath it.
    fn render_base_field(
        state: &mut CreateState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let picker = state
            .base_picker_open
            .then(|| Self::render_base_picker(state, theme, cx));
        let filtered = state.cached_ref_indices();
        let highlighted = dialogs::clamp_highlight(state.base_picker_highlight, filtered.len());
        let announced = filtered
            .get(highlighted)
            .filter(|_| state.base_picker_open && !state.base_refs_loading)
            .map(|&ix| {
                format!(
                    "{}, {} of {}",
                    dialogs::ref_name(&state.base_refs[ix]),
                    highlighted + 1,
                    filtered.len()
                )
            });
        labeled_field("Base", state.base_input.clone(), theme)
            .when_some(picker, |this, picker| this.child(picker))
            .when_some(announced, |this, text| {
                this.child(ui::announcement("base-highlighted", text))
            })
    }

    /// The Base field's ref picker itself: `ui::popover` — the same
    /// `surface_overlay` + `shadow_popover` treatment the command palette
    /// and context menu use for "this sits above the rest of the dialog",
    /// via the theme's `shadow_*` + `border`/`border_strong` rather than
    /// gpui's built-in `shadow_lg()` ramp — so it reads as a floating result
    /// list even though (see the module doc below) it's laid out in
    /// ordinary flow directly under the field rather than absolutely
    /// positioned over what comes after it.
    ///
    /// Rendered inline, in the dialog's normal flex column, rather than via
    /// `gpui::deferred`/`.absolute()` the way the palette and context menu
    /// float over the *whole window*: those both escape their own view
    /// entirely, which is exactly what an in-dialog dropdown must NOT do
    /// here — it needs to stay clipped to, and scroll with, this same
    /// modal card. Absolutely positioning it over the branch list/setup
    /// toggle/footer that follow would need a pixel-accurate anchor this
    /// module has no cheap way to compute (no bounds query is available at
    /// render time), so this pushes that later content down instead — a
    /// deliberate compromise over the reference design's true floating
    /// overlay, traded for a z-order bug this dialog cannot end up with.
    fn render_base_picker(
        state: &mut CreateState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        state.ensure_ref_cache(cx);
        let filtered = state.cached_ref_indices();
        let highlighted = dialogs::clamp_highlight(state.base_picker_highlight, filtered.len());

        ui::popover(theme)
            .id("base-ref-picker")
            .role(Role::ListBox)
            .aria_label("Base")
            .mt(px(SPACE_4))
            .gap(px(SPACE_2))
            .max_h(px(220.0))
            .overflow_y_scroll()
            .p(px(SPACE_4))
            .children(if state.base_refs_loading {
                vec![dialog_hint("loading refs…", theme).into_any_element()]
            } else if filtered.is_empty() {
                vec![dialog_hint(
                    "no matching refs — press Enter to use what you typed",
                    theme,
                )
                .into_any_element()]
            } else {
                filtered
                    .iter()
                    .enumerate()
                    .map(|(ix, &ref_ix)| {
                        let r = &state.base_refs[ref_ix];
                        let name = r.name.clone();
                        dialogs::render_ref_row(ref_ix, r, ix == highlighted, theme)
                            // Not a Tab stop: this list is arrow-key
                            // navigated (`on_create_dialog_key_down`'s
                            // Up/Down) and mouse-clickable, the same
                            // contract `context_menu.rs`'s items have — and
                            // it *must* stay out of the Tab order, not just
                            // skip it by convention. The picker closes the
                            // instant `base_input` blurs (`dialogs.rs`'s
                            // `cx.on_blur`), so if Tab from Base ever
                            // landed here, the just-focused row would
                            // unmount on the very next frame (this `when`
                            // is gated on `state.base_picker_open`,
                            // already false by then), stranding focus on a
                            // handle nothing paints anymore — found by
                            // walking this dialog with the keyboard after
                            // giving `TextInput` real Tab stops (harden-
                            // pass follow-up, see `ui::disabled`'s doc for
                            // the mechanism this reuses).
                            .tab_stop(false)
                            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                                if *hovered {
                                    this.set_base_picker_highlight(ix, cx);
                                }
                            }))
                            .on_press(cx.listener(move |this, _, window, cx| {
                                this.select_base_ref_in_create(name.clone(), window, cx);
                            }))
                            .into_any_element()
                    })
                    .collect()
            })
    }

    fn render_create_progress(
        progress: &ProgressState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(SPACE_12))
            .px(px(SPACE_16))
            .py(px(SPACE_12))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_2))
                    .child(
                        ui::announces(div(), "create-progress", progress.title.clone(), false)
                            .text_size(px(TEXT_BASE))
                            .text_color(theme.text)
                            .child(progress.title.clone()),
                    )
                    .when_some(progress.destination.as_ref(), |this, dest| {
                        this.child(ui::meta(icons::FOLDER, ui::display_path(dest), theme))
                    }),
            )
            .child({
                // Virtualized mono setup log on `surface_inset`, newest line
                // pinned in view via `ProgressState::push`.
                let log_len = progress.log.len();
                let log_handle = progress.scroll.0.borrow().base_handle.clone();
                div()
                    .id("create-output")
                    .role(Role::Log)
                    .aria_label("Setup output")
                    .relative()
                    .h(px(200.0))
                    .rounded(px(RADIUS_CONTROL))
                    .bg(theme.surface_inset)
                    .flex()
                    .flex_col()
                    .child(
                        uniform_list(
                            "create-log",
                            log_len,
                            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                                let Some(Dialog::Create(state)) = &this.dialog else {
                                    return Vec::new();
                                };
                                let CreatePhase::Progress(progress) = &state.phase else {
                                    return Vec::new();
                                };
                                let theme = Theme::of(cx);
                                range
                                    .filter_map(|ix| {
                                        progress.log.get(ix).map(|entry| {
                                            dialogs::render_log_entry(ix, entry, &theme)
                                        })
                                    })
                                    .collect()
                            }),
                        )
                        .track_scroll(&progress.scroll)
                        .flex_1()
                        .px(px(SPACE_8))
                        .py(px(SPACE_8)),
                    )
                    .child(ui::scrollbar("create-log-scrollbar", &log_handle))
            })
            .when_some(progress.outcome.as_ref(), |this, outcome| match outcome {
                Ok(_) => this,
                Err(e) => this.child(ui::inline_error(
                    format!("The worktree is ready, but its setup did not finish: {e}"),
                    theme,
                )),
            })
            .child(Self::render_create_progress_footer(progress, theme, cx))
    }

    fn render_create_progress_footer(
        progress: &ProgressState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let footer = ui::modal_footer(theme);
        match &progress.outcome {
            None => footer.child(
                div()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_ghost)
                    .child(ui::text("Working…")),
            ),
            Some(_) => {
                let path = progress.destination.clone().unwrap_or_default();
                footer
                    .child(
                        ui::button("create-close", "Close", ButtonVariant::Secondary, theme)
                            .on_press(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                    )
                    .child(
                        ui::button(
                            "create-open-editor",
                            "Open in Editor",
                            ButtonVariant::Primary,
                            theme,
                        )
                        .on_press(cx.listener(
                            move |this, _, window, cx| {
                                this.close_dialog(window, cx);
                                this.open_path_in_editor(path.clone(), window, cx);
                            },
                        )),
                    )
            }
        }
    }

    fn render_remove_dialog(
        state: &RemoveState,
        dialog_safe_focus: &FocusHandle,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dirty = state.is_dirty();
        let is_main = state.target.is_main;

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(SPACE_12))
            .px(px(SPACE_16))
            .py(px(SPACE_12))
            .child(ui::meta(
                icons::FOLDER,
                ui::display_path(&state.target.path),
                theme,
            ));

        if is_main {
            // Wrapped in `inline_error` so the refusal is icon-plus-text,
            // not color alone.
            body = body.child(ui::inline_error(
                "The main worktree can't be removed — it's the repository itself.",
                theme,
            ));
        } else {
            if dirty {
                body = body.child(uncommitted_changes_warning(
                    "This worktree has uncommitted changes.",
                    theme,
                ));
            }
            if state.needs_force() {
                let label = if state.loses_commits {
                    "Force (delete commits that exist nowhere else)"
                } else {
                    "Force (discard uncommitted changes)"
                };
                body = body.child(
                    dialogs::render_toggle("remove-force", label, state.force, false, theme)
                        .on_press(cx.listener(|this, _, _window, cx| this.toggle_remove_force(cx))),
                );
            }

            let branch_toggle_disabled =
                state.branch_protected.is_some() || state.target.branch.is_none();
            let delete_branch_row = dialogs::render_toggle(
                "remove-delete-branch",
                "Also delete the branch",
                state.delete_branch,
                branch_toggle_disabled,
                theme,
            );
            body = body.child(if branch_toggle_disabled {
                delete_branch_row.into_any_element()
            } else {
                delete_branch_row
                    .on_press(
                        cx.listener(|this, _, _window, cx| this.toggle_remove_delete_branch(cx)),
                    )
                    .into_any_element()
            });
            if let Some(reason) = &state.branch_protected {
                body = body.child(
                    div()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.text_ghost)
                        .child(ui::text(reason.clone())),
                );
            }

            if let Some(error) = &state.error {
                body = body.child(ui::inline_error(format!("Remove failed: {error}"), theme));
            }
        }

        // Destructive dialog: never a filled `Primary` here — `Cancel` stays
        // `Secondary`, the commit action is `Danger`, and that's the only
        // fill in the view.
        let mut footer = ui::modal_footer(theme).child(
            // `.track_focus` — not the internal auto-tab_index handle
            // `ui::button` gives it — so `open_remove_dialog_for` can
            // `window.focus(&self.dialog_safe_focus)` on open: this dialog
            // has no text field, so Cancel (never the destructive Remove
            // button) is where focus lands.
            ui::button("remove-cancel", "Cancel", ButtonVariant::Secondary, theme)
                .track_focus(dialog_safe_focus)
                .on_press(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
        );
        if !is_main {
            let confirm = ui::button("remove-confirm", "Remove", ButtonVariant::Danger, theme);
            let confirm = if state.can_confirm() {
                confirm
                    .on_press(cx.listener(|this, _, _window, cx| this.confirm_remove_dialog(cx)))
                    .into_any_element()
            } else {
                ui::disabled(confirm.opacity(0.4)).into_any_element()
            };
            footer = footer.child(confirm);
        }
        body = body.child(footer);

        let card = ui::modal_card("remove-dialog-card", "Remove Worktree", 400.0, theme)
            .role(gpui::Role::AlertDialog)
            .child(ui::modal_header(
                "Remove Worktree",
                Some(state.target.display_name()),
                theme,
            ))
            .child(body);
        present_modal("remove-dialog", card, cx)
    }

    fn render_prune_dialog(
        state: &PruneState,
        dialog_safe_focus: &FocusHandle,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = div()
            .flex()
            .flex_col()
            .gap(px(SPACE_12))
            .px(px(SPACE_16))
            .py(px(SPACE_12))
            .child(
                dialogs::render_toggle(
                    "prune-merged",
                    "Merged branches",
                    state.merged,
                    false,
                    theme,
                )
                .on_press(cx.listener(|this, _, _window, cx| this.toggle_prune_merged(cx))),
            )
            .child(
                dialogs::render_toggle("prune-gone", "Upstream gone", state.gone, false, theme)
                    .on_press(cx.listener(|this, _, _window, cx| this.toggle_prune_gone(cx))),
            )
            .child(
                dialogs::render_toggle(
                    "prune-detached",
                    "Detached HEAD",
                    state.detached,
                    false,
                    theme,
                )
                .on_press(cx.listener(|this, _, _window, cx| this.toggle_prune_detached(cx))),
            )
            .child(
                dialogs::render_toggle(
                    "prune-force",
                    "Force (lose uncommitted changes and unpushed commits)",
                    state.force,
                    false,
                    theme,
                )
                .on_press(cx.listener(|this, _, _window, cx| this.toggle_prune_force(cx))),
            )
            .child(
                // The affected list gets real room — a proud
                // `surface_raised` plate per row (see
                // `dialogs::render_candidate_row`), not a bare wash.
                div()
                    .id("prune-candidates")
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_4))
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .children(if state.candidates.is_empty() {
                        vec![prune_empty_hint(state, theme).into_any_element()]
                    } else {
                        state
                            .candidates
                            .iter()
                            .enumerate()
                            .map(|(ix, c)| {
                                dialogs::render_candidate_row(
                                    ("prune-candidate", ix),
                                    c,
                                    state.force,
                                    theme,
                                )
                                .into_any_element()
                            })
                            .collect()
                    }),
            )
            .when(!state.candidates.is_empty(), |this| {
                this.child(destructive_count_line(state.going(), "prune", theme))
            })
            .when(state.busy, |this| {
                this.child(progress_line(state.done, state.candidates.len(), theme))
            })
            .child({
                let footer = ui::modal_footer(theme).child(
                    // Same `track_focus`/`dialog_safe_focus` pairing as
                    // the Remove dialog's own Cancel button — see its
                    // comment.
                    ui::button("prune-cancel", "Cancel", ButtonVariant::Secondary, theme)
                        .track_focus(dialog_safe_focus)
                        .on_press(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
                );
                let confirm = ui::button("prune-confirm", "Prune", ButtonVariant::Danger, theme);
                let confirm = if state.going() > 0 && !state.busy {
                    confirm
                        .on_press(cx.listener(|this, _, _window, cx| this.confirm_prune_dialog(cx)))
                        .into_any_element()
                } else {
                    ui::disabled(confirm.opacity(0.4)).into_any_element()
                };
                footer.child(confirm)
            });

        let card = ui::modal_card("prune-dialog-card", "Prune Worktrees", 420.0, theme)
            .role(gpui::Role::AlertDialog)
            .child(ui::modal_header(
                "Prune Worktrees",
                Some("Sweeps missing and already-prunable worktrees; the toggles below add more"),
                theme,
            ))
            .child(body);
        present_modal("prune-dialog", card, cx)
    }

    // -------------------------------------------------------------
    // Bulk remove
    // -------------------------------------------------------------

    /// Mirrors `render_remove_dialog`'s shape (folder icon, dirty warning,
    /// force toggle, error line, Cancel/destructive-confirm footer) but for
    /// N candidates instead of one — see `BulkRemoveState`'s doc for why
    /// this cannot just be another `Dialog` variant.
    pub(super) fn render_bulk_remove_dialog(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(state) = &self.bulk_remove else {
            return div().into_any_element();
        };
        let count = state.candidates.len();
        let going = dialogs::going(&state.candidates, state.force);
        let any_at_risk = state.candidates.iter().any(|c| c.kept_because().is_some());

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(SPACE_12))
            .px(px(SPACE_16))
            .py(px(SPACE_12))
            .child(
                div()
                    .text_size(px(TEXT_BASE))
                    .text_color(theme.text_muted)
                    .child(ui::text(format!(
                        "{count} worktree{} will be removed:",
                        if count == 1 { "" } else { "s" }
                    ))),
            );

        if any_at_risk {
            body = body
                .child(uncommitted_changes_warning(
                    "Some selected worktrees have work that would be lost.",
                    theme,
                ))
                .child(
                    dialogs::render_toggle(
                        "bulk-remove-force",
                        "Force (lose uncommitted changes and unpushed commits)",
                        state.force,
                        false,
                        theme,
                    )
                    .on_press(
                        cx.listener(|this, _, _window, cx| this.toggle_bulk_remove_force(cx)),
                    ),
                );
        }

        // Real room for the affected list — a proud `surface_raised` plate
        // per row, same as the Prune dialog's own candidate list.
        body = body.child(
            div()
                .id("bulk-remove-list")
                .flex()
                .flex_col()
                .gap(px(SPACE_4))
                .max_h(px(220.0))
                .overflow_y_scroll()
                .children(state.candidates.iter().enumerate().map(|(ix, c)| {
                    dialogs::render_candidate_row(
                        ("bulk-remove-candidate", ix),
                        c,
                        state.force,
                        theme,
                    )
                    .into_any_element()
                })),
        );

        if let Some(error) = &state.error {
            body = body.child(ui::inline_error(format!("Remove failed: {error}"), theme));
        }

        // The count restated in words directly above the action bar — the
        // last thing seen before committing to the destructive action, not
        // just the intro line above the list.
        body = body.child(destructive_count_line(going, "remove", theme));
        if state.busy {
            body = body.child(progress_line(state.done, count, theme));
        }

        let footer = ui::modal_footer(theme).child(
            // Same `track_focus`/`dialog_safe_focus` pairing as the Remove
            // dialog's own Cancel button — see its comment.
            ui::button(
                "bulk-remove-cancel",
                "Cancel",
                ButtonVariant::Secondary,
                theme,
            )
            .track_focus(&self.dialog_safe_focus)
            .on_press(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
        );
        let confirm = ui::button(
            "bulk-remove-confirm",
            "Remove",
            ButtonVariant::Danger,
            theme,
        );
        let confirm = if !state.busy {
            confirm
                .on_press(cx.listener(|this, _, _window, cx| this.confirm_bulk_remove(cx)))
                .into_any_element()
        } else {
            ui::disabled(confirm.opacity(0.4)).into_any_element()
        };
        body = body.child(footer.child(confirm));

        let card = ui::modal_card("bulk-remove-dialog-card", "Remove Worktrees", 420.0, theme)
            .role(gpui::Role::AlertDialog)
            .child(ui::modal_header(
                "Remove Worktrees",
                Some(&format!("{count} selected")),
                theme,
            ))
            .child(body);
        present_modal("bulk-remove-dialog", card, cx)
    }
}

/// A labeled `TextInput` field: a small muted label above the field itself
/// — the well at `RADIUS_CONTROL` is `TextInput`'s own paint
/// (`crate::text_input`). Returns a concrete `Div`, not `impl IntoElement`,
/// so callers with a conditional trailing child (the Base field's floating
/// ref picker) can keep chaining `.when(..)`/`.child(..)` on the result.
pub(super) fn labeled_field(label: &str, input: Entity<TextInput>, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_4))
        .child(
            div()
                .text_size(px(TEXT_SM))
                .text_color(theme.text_muted)
                .child(label.to_string()),
        )
        .child(input)
}

/// A warning-colored icon-plus-text line for a dialog body — used by both
/// the single-target and bulk Remove dialogs to flag uncommitted changes.
pub(super) fn uncommitted_changes_warning(text: &'static str, theme: &Theme) -> impl IntoElement {
    ui::announces(div(), "work-at-risk", text, false)
        .flex()
        .items_center()
        .gap(px(SPACE_6))
        .child(ui::icon(icons::WARNING, 12.0, theme.warning))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(TEXT_SM))
                .text_color(theme.warning)
                .child(text),
        )
}

/// Small muted placeholder text for a dialog's list area (loading, no
/// matches) — the same shape as [`ui::empty_hint`] but without that
/// helper's `flex_1`, which would fight the fixed `max_h` scroll areas
/// dialogs use it inside.
fn dialog_hint(text: &str, theme: &Theme) -> impl IntoElement {
    div()
        .py(px(SPACE_6))
        .text_size(px(TEXT_XS))
        .text_color(theme.text_ghost)
        .child(ui::text(text.to_string()))
}

fn prune_empty_hint(state: &PruneState, theme: &Theme) -> impl IntoElement {
    let text = if state.merged || state.gone || state.detached {
        "Nothing matches the current filters."
    } else {
        "Only missing or already-prunable worktrees are swept by default — turn on \
         Merged, Upstream gone, or Detached HEAD to include more."
    };
    div()
        .py(px(SPACE_8))
        .text_size(px(TEXT_SM))
        .text_color(theme.text_faint)
        .child(ui::text(text))
}

/// States, in words, how many worktrees a destructive action affects.
/// `verb` is the plain infinitive ("prune", "remove"). Shared by the Prune
/// and bulk-remove confirmations, the two dialogs that can ever act on more
/// than one worktree at once; the single-target Remove dialog already names
/// its one worktree in the modal header, so it has no need of this.
/// "Removing n of N…" while a prune or bulk remove runs, so a long one
/// visibly makes progress instead of looking hung.
fn progress_line(done: usize, total: usize, theme: &Theme) -> impl IntoElement {
    let text = format!("Removing {done} of {total}…");
    ui::announces(div(), "removing", text.clone(), false)
        .text_size(px(TEXT_SM))
        .text_color(theme.text_muted)
        .child(text)
}

pub(super) fn destructive_count_line(count: usize, verb: &str, theme: &Theme) -> impl IntoElement {
    let text = format!(
        "This will {verb} {count} worktree{}.",
        if count == 1 { "" } else { "s" }
    );
    ui::announces(div(), "destructive-count", text.clone(), false)
        .text_size(px(TEXT_SM))
        .text_color(theme.text_muted)
        .child(text)
}
