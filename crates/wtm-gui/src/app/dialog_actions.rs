//! The lifecycle and background operations behind every modal overlay
//! except the context menu: opening and closing `self.dialog`'s three
//! variants (Create/Remove/Prune), streaming a create's progress,
//! confirming a remove or a prune, the command palette's state machine, and
//! bulk remove (`self.bulk_remove`).
//!
//! This is business logic, not rendering — the on-screen form for the
//! Create/Remove/Prune dialogs and for bulk remove lives in `dialog_forms`
//! instead. The command palette's renderer (`render_palette`) is the one
//! exception, kept here next to `PaletteState` the same way the original
//! `app.rs` kept it next to the palette's wiring rather than relegating it
//! to its "Dialog rendering" section.

use super::*;

impl BulkRemoveState {
    fn new(candidates: Vec<PruneCandidate>) -> Self {
        Self {
            candidates,
            force: false,
            busy: false,
            done: 0,
            error: None,
        }
    }
}

/// Progress of a prune or bulk remove running in the background.
enum PruneMsg {
    /// Candidates dealt with so far.
    Progress(usize),
    Done(PruneReport),
}

/// Which confirmation the running prune belongs to.
#[derive(Clone, Copy)]
enum PruneTarget {
    Dialog,
    BulkRemove,
}

impl WtmApp {
    // -------------------------------------------------------------
    // Dialog lifecycle
    // -------------------------------------------------------------

    pub(super) fn on_new_worktree(
        &mut self,
        _: &NewWorktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let Some(repo) = self.active.clone() else {
            self.set_error("open a repository first", cx);
            cx.notify();
            return;
        };

        self.create_load_id = self.create_load_id.wrapping_add(1);
        let state = CreateState::new(&repo, self.create_load_id, window, cx);
        let branch_focus = state.branch_input.focus_handle(cx);
        self.dialog = Some(Dialog::Create(state));
        self.focus_overlay(&branch_focus, window, cx);
        self.load_create_dialog_refs(cx);
        cx.notify();
    }

    /// Remove: one target's confirmation for the ordinary single-selection
    /// case, or the bulk-remove confirmation when a multi-selection is
    /// active — the same action either way, since `RemoveSelected` is what
    /// ⌘⌫, the palette's "Remove Worktree" command, and this handler all
    /// share.
    pub(super) fn on_remove_selected(
        &mut self,
        _: &RemoveSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host.is_some() {
            self.open_host_remove(window, cx);
            return;
        }
        let indices = self.selected_indices();
        if indices.len() > 1 {
            self.open_bulk_remove_dialog(indices, window, cx);
            return;
        }
        let Some(&ix) = indices.first() else {
            return;
        };
        let Some(info) = self.rows.get(ix).cloned() else {
            return;
        };
        self.open_remove_dialog_for(info, window, cx);
    }

    /// Open the remove-worktree confirmation for `info`. Shared by the ⌘⌫
    /// binding (which resolves `info` from `self.selected`) and a worktree
    /// row's context menu (which resolves it from the right-clicked path).
    ///
    /// This dialog has no text field, so focus lands on
    /// `self.dialog_safe_focus` (tracked by the Cancel button in
    /// `dialog_forms::render_remove_dialog`) — the safe action, never the
    /// destructive `Remove` button.
    pub(super) fn open_remove_dialog_for(
        &mut self,
        info: WorktreeInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let Some(repo) = self.active.as_ref() else {
            return;
        };
        if let Err(e) = repo.require_protected_branches() {
            self.set_error(e, cx);
            return;
        }
        let state = RemoveState::new(info, &repo.config.prune.protected_branches);
        self.dialog = Some(Dialog::Remove(state));
        self.focus_overlay(&self.dialog_safe_focus.clone(), window, cx);
        cx.notify();
    }

    /// This dialog has no text field either — see `open_remove_dialog_for`'s
    /// doc on why focus lands on `self.dialog_safe_focus` (Cancel) rather
    /// than the destructive `Prune` button.
    pub(super) fn on_prune_repo(
        &mut self,
        _: &PruneRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_prune_dialog(false, window, cx);
    }

    /// Open the Prune dialog. When `include_finished` is true (clicked from
    /// the list's `Prune…` button with its finished count), tick only the
    /// `merged` / `gone` categories that actually have finished worktrees
    /// (`kept_because().is_none()`), so unrelated dirty or unpushed worktrees
    /// are not pulled into the dialog.
    pub(super) fn open_prune_dialog(
        &mut self,
        include_finished: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let Some(repo) = self.active.clone() else {
            self.set_error("open a repository first", cx);
            cx.notify();
            return;
        };
        if let Err(e) = repo.require_protected_branches() {
            self.set_error(e, cx);
            return;
        }
        let mut state = PruneState::new();
        if include_finished && self.cached_finished_count > 0 {
            let candidates = data::prune_candidates(&repo, &self.rows, true, true, false);
            state.merged = candidates
                .iter()
                .any(|c| c.kept_because().is_none() && c.reasons.contains(&"merged"));
            state.gone = candidates
                .iter()
                .any(|c| c.kept_because().is_none() && c.reasons.contains(&"gone"));
        }
        state.recompute(&repo, &self.rows);
        self.dialog = Some(Dialog::Prune(state));
        self.focus_overlay(&self.dialog_safe_focus.clone(), window, cx);
        cx.notify();
    }

    /// Move the keyboard into an overlay that is opening. A keyboard or screen
    /// reader user gets back to the control they opened it from; after a mouse
    /// click the list gets the focus, so ↑/↓/Enter work on it right away.
    pub(super) fn focus_overlay(
        &mut self,
        target: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let returns = window.last_input_was_keyboard() || window.is_a11y_active();
        self.focus_before_overlay = window.focused(cx).filter(|_| returns);
        window.focus(target, cx);
    }

    /// Undo [`Self::focus_overlay`]. Moves focus back to the control that
    /// opened the overlay if it is still rendered; otherwise returns to the
    /// list. If that control unmounts on the next frame, `_focus_lost_sub`
    /// reclaims focus for the list.
    pub(super) fn restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self
            .focus_before_overlay
            .take()
            .filter(|handle| handle.is_rendered(window));
        window.focus(target.as_ref().unwrap_or(&self.focus_handle), cx);
    }

    pub(super) fn on_close_dialog(
        &mut self,
        _: &CloseDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.context_menu.is_open() {
            // The menu closes itself.
            cx.propagate();
            return;
        }
        self.close_dialog(window, cx);
    }

    /// Close whichever dialog is open, if any. Public within the crate
    /// because [`CreateState::new`] wires it up as the `TextInput` fields'
    /// `Cancel` reaction — Escape while a field is focused reaches the
    /// field's own binding first, never [`CloseDialog`] (see the module doc
    /// on why arrow keys need the same treatment).
    ///
    /// Explicitly moves the focus when a dialog actually closes, rather
    /// than counting on the reclaim check at the top of `render` to notice:
    /// that check is skipped outright while `self.dialog` is `Some` (see its
    /// comment), and by the time this runs `self.dialog` has already been
    /// cleared for this frame, but whatever had focus inside the dialog
    /// (a `TextInput`, most commonly) is about to be unmounted. Handing
    /// focus back here, deterministically, is what keeps ↑/↓/Enter working
    /// on the list the instant the dialog is gone.
    ///
    /// Also closes the settings sheet, the palette, and the bulk-remove
    /// confirmation — all three share the same Escape binding and the same
    /// "root must refocus explicitly" reasoning, since none of them has a
    /// dialog-shaped `Dialog` variant to hold a stale `TextInput` focus
    /// handle. All are mutually exclusive (see `overlay_open`), so at most
    /// one of these `take`s ever does anything.
    ///
    /// When nothing above was open, Escape falls through to one more,
    /// non-destructive thing: collapsing a multi-selection back to its
    /// anchor row, same as clicking a single row would, but without
    /// requiring the mouse. `on_close_dialog`'s own doc promises Escape
    /// never falls through to a destructive action — clearing a selection
    /// is not one.
    pub(crate) fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let closed_dialog = self.dialog.take().is_some();
        let closed_settings = self.settings_open;
        self.settings_open = false;
        if closed_settings {
            self.settings_config_paths = settings::ConfigPathsStatus::default();
            // The Terminal field's `Changed` handler only updates
            // `self.prefs` in memory (see `update_terminal_pref`) so typing
            // doesn't write `gui.json` on every keystroke — persist once
            // here instead, covering both Escape/Cancel and Submit (which
            // also routes through this method).
            self.save_prefs();
        }
        let closed_palette = self.palette.take().is_some();
        let closed_bulk_remove = self.bulk_remove.take().is_some();
        // Taking `run_command` here does not stop whatever command is still
        // running in the background — see `crate::run_panel`'s module doc
        // ("The child process outlives a closed dialog") for the full
        // explanation of what that means and why it's the same tradeoff the
        // create dialog already makes for its own setup commands.
        let closed_run_command = self.run_command.take().is_some();
        let closed_host_dialog = self.host_dialog.take().is_some();
        let closed_editor_prompt = self.editor_prompt.take().is_some();
        if closed_dialog
            || closed_settings
            || closed_palette
            || closed_bulk_remove
            || closed_run_command
            || closed_host_dialog
            || closed_editor_prompt
        {
            self.restore_focus(window, cx);
            cx.notify();
            return;
        }
        if !self.multi_selected.is_empty() {
            self.multi_selected.clear();
            cx.notify();
        }
        if let Some(view) = &mut self.host {
            if !view.selected.is_empty() {
                view.selected.clear();
                cx.notify();
            }
        }
    }

    // -------------------------------------------------------------
    // Create dialog
    // -------------------------------------------------------------

    /// Load both the branch picker and the base-ref picker in a single
    /// background branch walk, reusing the checked-out branch set already
    /// loaded in `self.rows`.
    /// Does nothing when the create dialog is closed.
    pub(super) fn load_create_dialog_refs(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.dialog, Some(Dialog::Create(_))) {
            return;
        }
        let Some(repo) = self.active.clone() else {
            return;
        };
        let checked_out: HashSet<String> = self
            .rows
            .iter()
            .filter_map(|row| row.branch.clone())
            .collect();
        let current_branch = self.selected_row().and_then(|row| row.branch.clone());
        let load_id = self.create_load_id;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    data::list_create_dialog_refs(&repo, &checked_out, current_branch.as_deref())
                })
                .await;
            this.update(cx, |this, cx| {
                this.apply_create_dialog_refs(load_id, result, cx);
            })
            .ok();
        })
        .detach();
    }

    fn apply_create_dialog_refs(
        &mut self,
        load_id: u64,
        result: Result<data::CreateDialogRefs, String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            if state.load_id != load_id {
                return;
            }
            state.branches_loading = false;
            state.base_refs_loading = false;
            match result {
                Ok(data::CreateDialogRefs {
                    branches,
                    base_refs,
                    default_base,
                    env_copy,
                }) => {
                    state.set_branches(branches);
                    state.set_base_refs(base_refs);
                    state.set_env_copy(env_copy);
                    let placeholder = format!("{} (default)", default_base.name);
                    state.base_input.update(cx, |input, cx| {
                        input.set_placeholder(placeholder.clone(), cx)
                    });
                    state.default_base = Some(default_base);
                    if let Some(active) = self.active.as_mut() {
                        if active.config.default_base.is_none() {
                            active.default_base_label = placeholder;
                        }
                    }
                }
                Err(e) => self.set_error(format!("could not list branches: {e}"), cx),
            }
        }
        cx.notify();
    }

    /// Apply a `list_branches` result only if it belongs to the create
    /// dialog currently on screen.
    #[cfg(test)]
    pub(super) fn apply_create_branches(
        &mut self,
        load_id: u64,
        result: Result<Vec<data::BranchInfo>, String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            if state.load_id != load_id {
                return;
            }
            state.branches_loading = false;
            match result {
                Ok(branches) => state.set_branches(branches),
                Err(e) => self.set_error(format!("could not list branches: {e}"), cx),
            }
        }
        cx.notify();
    }

    /// Fill the branch field from a picker click. Ignores the click if the
    /// dialog closed (or moved to the progress phase) in the meantime.
    pub(super) fn select_branch_in_create(
        &mut self,
        name: String,
        from_remote: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Create(state)) = &mut self.dialog else {
            return;
        };
        let input = state.branch_input.clone();
        let base_input = state.base_input.clone();
        input.update(cx, |input, cx| input.set_value(name, window, cx));
        // A remote-only picker row must also fill Base, otherwise create
        // makes a new branch from default_base / HEAD and the clicked tip
        // is ignored. Picking a LOCAL row after a remote one must clear
        // whatever that remote pick left behind — Base is meaningless for
        // an existing local branch.
        if let Some(remote) = from_remote {
            base_input.update(cx, |input, cx| input.set_value(remote, window, cx));
        } else {
            base_input.update(cx, |input, cx| input.set_value(String::new(), window, cx));
        }
    }

    #[cfg(test)]
    pub(super) fn apply_create_refs(
        &mut self,
        load_id: u64,
        result: Result<Vec<data::RefInfo>, String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            if state.load_id != load_id {
                return;
            }
            state.base_refs_loading = false;
            match result {
                Ok(refs) => state.set_base_refs(refs),
                Err(e) => self.set_error(format!("could not list refs: {e}"), cx),
            }
        }
        cx.notify();
    }

    /// Fill the Base field from a picker click or an Enter on the
    /// highlighted row, and close the picker — a pick is a complete answer,
    /// not something that leaves the dropdown open waiting for a second
    /// action. Ignores the pick if the dialog closed in the meantime, the
    /// same guard `select_branch_in_create` uses.
    pub(super) fn select_base_ref_in_create(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Create(state)) = &mut self.dialog else {
            return;
        };
        let input = state.base_input.clone();
        input.update(cx, |input, cx| input.set_value(name, window, cx));
        state.base_picker_open = false;
        cx.notify();
    }

    /// Show the Base field's ref picker — `CreateState::new`'s reaction to
    /// `base_input` gaining focus. A no-op once the dialog has moved past
    /// its form phase (or closed entirely), which a late-firing focus event
    /// can still deliver after the user has already submitted or cancelled.
    pub(crate) fn open_base_picker(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            state.base_picker_open = true;
            state.base_picker_highlight = 0;
        }
        cx.notify();
    }

    /// Hide the Base field's ref picker without touching focus or the
    /// field's typed value — used both by `base_input` losing focus (the
    /// user moved to another field) and, deliberately, by Escape (see
    /// `close_base_picker_or_dialog`), which must not also blur the field:
    /// the whole point of the picker doubling as free-text entry is that
    /// dismissing it with Escape leaves the user right where they were,
    /// mid-edit, not kicked out of the field.
    pub(crate) fn close_base_picker(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            state.base_picker_open = false;
        }
        cx.notify();
    }

    /// Mouse-hover reaction for a picker row, mirroring
    /// `palette_set_highlight` — hovering a row moves the keyboard highlight
    /// to it, so mouse and keyboard navigation never disagree about which
    /// row Enter would pick.
    pub(super) fn set_base_picker_highlight(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            if state.base_picker_highlight != ix {
                state.base_picker_highlight = ix;
                cx.notify();
            }
        }
    }

    /// The Base field's `Submit` reaction (Enter). While the picker is
    /// closed this is exactly `submit_create_dialog`, the same as the
    /// branch field's Enter — the common case of typing a ref by hand and
    /// hitting Enter to create the worktree. While the picker is *open*,
    /// Enter means something narrower: pick whatever's highlighted, if
    /// anything is (mirrors clicking a row). If nothing is highlighted —
    /// the filtered list is empty, e.g. a sha the picker has no matching row
    /// for — Enter instead just closes the picker, the explicit "use
    /// exactly what I typed" affordance: the field's raw text is left
    /// untouched, and a second Enter (picker now closed) submits it as the
    /// base, verbatim.
    pub(crate) fn submit_create_or_pick_base(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = {
            let Some(Dialog::Create(state)) = &mut self.dialog else {
                return;
            };
            if !state.base_picker_open {
                None
            } else {
                state.ensure_ref_cache(cx);
                let filtered = state.cached_ref_indices();
                let highlighted =
                    dialogs::clamp_highlight(state.base_picker_highlight, filtered.len());
                Some(
                    filtered
                        .get(highlighted)
                        .map(|&ref_ix| state.base_refs[ref_ix].name.clone()),
                )
            }
        };
        match picked {
            None => self.submit_create_dialog(window, cx),
            Some(Some(name)) => self.select_base_ref_in_create(name, window, cx),
            Some(None) => self.close_base_picker(cx),
        }
    }

    /// The Base field's `Cancel` reaction (Escape). While the picker is
    /// open, Escape closes *only* the picker — this is what keeps Escape
    /// from also closing the whole create dialog out from under someone who
    /// only meant to dismiss the suggestion list; see `close_base_picker`'s
    /// doc comment for why that also leaves focus and the typed value
    /// alone. Only once the picker is already closed does Escape fall
    /// through to the ordinary dialog-wide behavior every other field's
    /// Cancel already has.
    pub(crate) fn close_base_picker_or_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picker_open =
            matches!(&self.dialog, Some(Dialog::Create(state)) if state.base_picker_open);
        if picker_open {
            self.close_base_picker(cx);
        } else {
            self.close_dialog(window, cx);
        }
    }

    /// Raw key handler on the create dialog's card, catching Up/Down for the
    /// Base field's picker — like the palette's search field (see
    /// `crate::palette`'s module doc), `TextInput`'s own keymap binds
    /// neither, so nothing would move the highlight without this. A no-op
    /// whenever the picker isn't open, so it never interferes with the
    /// branch field or any other key handling in the dialog; no
    /// `stop_propagation()` needed either, for the same reason
    /// `on_palette_key_down` doesn't need one — `WtmApp`'s own `SelectNext`/
    /// `SelectPrev` (also bound to Up/Down, at the root) already no-op while
    /// `overlay_open()` is true, which it is for as long as this dialog is
    /// open.
    pub(crate) fn on_create_dialog_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = match event.keystroke.key.as_str() {
            "down" => 1,
            "up" => -1,
            _ => return,
        };
        let Some(Dialog::Create(state)) = &mut self.dialog else {
            return;
        };
        if !state.base_picker_open {
            return;
        }
        state.ensure_ref_cache(cx);
        let len = state.cached_ref_indices().len();
        state.base_picker_highlight =
            dialogs::move_highlight(state.base_picker_highlight, delta, len);
        cx.notify();
    }

    /// Show why a create or fetch failed inside the form, or clear that.
    pub(crate) fn set_create_error(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            state.error = error;
        }
        cx.notify();
    }

    /// Replace the typed branch name with the valid one the form suggests.
    pub(super) fn use_suggested_name(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            let input = state.branch_input.clone();
            input.update(cx, |input, cx| input.set_value(name, window, cx));
            window.focus(&input.focus_handle(cx), cx);
        }
        self.set_create_error(None, cx);
    }

    pub(super) fn toggle_copy_env(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            state.copy_env = !state.copy_env;
        }
        cx.notify();
    }

    pub(super) fn toggle_run_setup(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Create(state)) = &mut self.dialog {
            if state.setup_available {
                state.run_setup = !state.run_setup;
            }
        }
        cx.notify();
    }

    /// Submit the create form: switch to the progress phase and kick off
    /// the background create. Wired as both the Create button's click and
    /// the branch/base fields' `Submit` reaction (Enter).
    pub(crate) fn submit_create_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Create(state)) = &mut self.dialog else {
            return;
        };
        if !matches!(state.phase, CreatePhase::Form) {
            return;
        }
        let branch = state.branch_input.read(cx).value().trim().to_string();
        // The form already says what is wrong with a name git would refuse.
        if !wtm::commands::add::is_valid_branch_name(&branch) {
            return;
        }
        let Some(repo) = self.active.clone() else {
            return;
        };
        let base_text = state.base_input.read(cx).value().trim().to_string();
        let base = (!base_text.is_empty()).then_some(base_text);
        let copy_env = if state.copy_env && state.can_copy_env() {
            state.env_files.clone()
        } else {
            Vec::new()
        };
        let run_setup = state.run_setup || !copy_env.is_empty();
        let load_id = state.load_id;
        let repo_path = repo.path().to_path_buf();
        let branch_focus = state.branch_input.focus_handle(cx);
        let window_handle = window.window_handle();

        state.start_progress(branch.clone());
        // The form's branch/base fields are unmounted the moment the
        // progress view replaces them, taking whatever had focus (the
        // branch field, ordinarily) with them. The card keeps the focus in
        // the dialog, where Escape still closes it.
        window.focus(&self.dialog_focus, cx);
        cx.notify();

        // `create_worktree_streaming` is blocking and calls its sink from a
        // background thread, so the sink can never touch `this` directly.
        // Instead it posts onto an mpsc channel; a separate foreground task
        // below drains that channel and is the only thing that ever calls
        // back into the entity.
        let (tx, rx) = mpsc::channel::<StreamMsg>();
        let tx_done = tx.clone();
        cx.background_spawn({
            let repo = repo.clone();
            let branch = branch.clone();
            async move {
                let mut sink = move |event: SetupEvent| {
                    let _ = tx.send(StreamMsg::Event(event));
                };
                let result = data::create_worktree_streaming(
                    &repo,
                    &branch,
                    base.as_deref(),
                    run_setup,
                    &copy_env,
                    &mut sink,
                );
                let _ = tx_done.send(StreamMsg::Done(Box::new(result)));
            }
        })
        .detach();

        Self::drain_stream(
            cx,
            rx,
            |msg| matches!(msg, StreamMsg::Done(_)),
            move |this, batch, cx| {
                if this.apply_create_stream(load_id, &repo_path, batch, cx) {
                    // Back in the form, so typing goes to the name again.
                    let focus = branch_focus.clone();
                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_, window, cx| window.focus(&focus, cx));
                    });
                }
            },
        );
    }

    /// Drain an mpsc stream of background-thread messages onto the
    /// foreground entity, batching whatever has already queued up before
    /// each apply. Shared by the create dialog's progress stream and the
    /// run-command dialog's output stream — both need the same
    /// TestDispatcher-safe polling (a blocking std receiver would stall the
    /// cooperative test executor) and the same "batch until Done, apply,
    /// stop once the entity or the stream is gone" shape.
    fn drain_stream<M: Send + 'static>(
        cx: &mut Context<Self>,
        rx: mpsc::Receiver<M>,
        is_done: fn(&M) -> bool,
        apply: impl Fn(&mut WtmApp, Vec<M>, &mut Context<WtmApp>) + Send + 'static,
    ) {
        cx.spawn(async move |this, cx| {
            #[cfg(not(test))]
            let mut rx = rx;
            #[cfg(test)]
            let rx = rx;
            loop {
                #[cfg(test)]
                let first = loop {
                    match rx.try_recv() {
                        Ok(msg) => break Result::<M, mpsc::RecvError>::Ok(msg),
                        Err(mpsc::TryRecvError::Disconnected) => return,
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(16))
                        .await;
                };
                #[cfg(not(test))]
                let first = {
                    let (first, returned_rx) = cx
                        .background_spawn(async move {
                            let first = rx.recv();
                            (first, rx)
                        })
                        .await;
                    rx = returned_rx;
                    first
                };
                let Ok(first) = first else {
                    return;
                };
                let mut batch = vec![first];
                while let Ok(msg) = rx.try_recv() {
                    let done = is_done(&msg);
                    batch.push(msg);
                    if done {
                        break;
                    }
                }
                let finished = batch.iter().any(is_done);
                let alive = this.update(cx, |this, cx| apply(this, batch, cx)).is_ok();
                if !alive {
                    return;
                }
                if finished {
                    break;
                }
            }
        })
        .detach();
    }

    /// Apply a batch of streamed events to the progress log. A no-op on the
    /// dialog if it was closed, replaced, or belongs to a different repo —
    /// the background create itself is not cancelled by closing the dialog,
    /// and a stale stream must never overwrite a newer create dialog or
    /// reload another repository.
    ///
    /// Returns whether the create failed and the form is back on screen.
    pub(super) fn apply_create_stream(
        &mut self,
        load_id: u64,
        repo_path: &Path,
        batch: Vec<StreamMsg>,
        cx: &mut Context<Self>,
    ) -> bool {
        let same_repo = self
            .active
            .as_ref()
            .is_some_and(|active| active.path() == repo_path);
        let matches_dialog = matches!(
            &self.dialog,
            Some(Dialog::Create(state))
                if state.load_id == load_id && matches!(state.phase, CreatePhase::Progress(_))
        );
        if !matches_dialog {
            if same_repo {
                if let Some(branch) = batch.into_iter().find_map(|msg| match msg {
                    StreamMsg::Done(result) => result.ok().map(|created| created.name),
                    StreamMsg::Event(_) => None,
                }) {
                    self.pending_select = Some(branch);
                    self.reload(cx);
                }
            }
            return false;
        }

        let Some(Dialog::Create(state)) = &mut self.dialog else {
            return false;
        };
        let CreatePhase::Progress(progress) = &mut state.phase else {
            return false;
        };

        let mut select_branch = None;
        let mut error = None;
        for msg in batch {
            match msg {
                StreamMsg::Event(event) => progress.push_event(event),
                StreamMsg::Done(result) => match *result {
                    Ok(created) => {
                        select_branch = Some(created.name.clone());
                        progress.finish(created);
                    }
                    Err(e) => error = Some(e),
                },
            }
        }
        let failed = error.is_some();
        if failed {
            state.phase = CreatePhase::Form;
            state.error = error;
            // The lists may be what was out of date.
            self.load_create_dialog_refs(cx);
        }

        cx.notify();

        if same_repo {
            if let Some(branch) = select_branch {
                self.pending_select = Some(branch);
                self.reload(cx);
            }
        }
        failed
    }

    // -------------------------------------------------------------
    // Remove dialog
    // -------------------------------------------------------------

    pub(super) fn toggle_remove_force(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Remove(state)) = &mut self.dialog {
            state.force = !state.force;
        }
        cx.notify();
    }

    pub(super) fn toggle_remove_delete_branch(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Remove(state)) = &mut self.dialog {
            if state.branch_protected.is_none() && state.target.branch.is_some() {
                state.delete_branch = !state.delete_branch;
                state.loses_commits = false;
                state.error = None;
            }
        }
        cx.notify();
    }

    pub(super) fn confirm_remove_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Remove(state)) = &mut self.dialog else {
            return;
        };
        if !state.can_confirm() {
            return;
        }
        state.busy = true;
        state.error = None;
        let info = state.target.clone();
        let force = state.force;
        let delete_branch = state.delete_branch && info.branch.is_some();
        cx.notify();

        let Some(repo) = self.active.clone() else {
            return;
        };
        self.pause_watch_for_removal();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    data::remove_worktree(&repo, &info, force, delete_branch)
                })
                .await;
            this.update(cx, |this, cx| this.finish_remove_dialog(result, cx))
                .ok();
        })
        .detach();
    }

    /// Report both outcomes honestly: a worktree removed but a branch
    /// delete that failed is a real, partial result — not a failure to
    /// hide and not a success to overstate.
    fn finish_remove_dialog(
        &mut self,
        result: Result<Removed, wtm::error::Error>,
        cx: &mut Context<Self>,
    ) {
        self.resume_watch_after_removal(cx);
        match result {
            Ok(removed) => {
                self.dialog = None;
                match removed.branch {
                    None => self.set_info("worktree removed".to_string(), cx),
                    Some(Ok(branch)) => {
                        self.set_removal_status("worktree removed".into(), &[branch], false, cx)
                    }
                    Some(Err(e)) => self.set_error(e.to_string(), cx),
                }
                self.reload(cx);
            }
            Err(e) => {
                if let Some(Dialog::Remove(state)) = &mut self.dialog {
                    state.busy = false;
                    state.loses_commits |= matches!(e, wtm::error::Error::OnlyCopy { .. });
                    state.error = Some(e.to_string());
                }
            }
        }
        cx.notify();
    }

    // -------------------------------------------------------------
    // Prune dialog
    // -------------------------------------------------------------

    pub(super) fn toggle_prune_merged(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.active.clone() else {
            return;
        };
        if let Some(Dialog::Prune(state)) = &mut self.dialog {
            state.merged = !state.merged;
            state.recompute(&repo, &self.rows);
        }
        cx.notify();
    }

    pub(super) fn toggle_prune_gone(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.active.clone() else {
            return;
        };
        if let Some(Dialog::Prune(state)) = &mut self.dialog {
            state.gone = !state.gone;
            state.recompute(&repo, &self.rows);
        }
        cx.notify();
    }

    pub(super) fn toggle_prune_detached(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.active.clone() else {
            return;
        };
        if let Some(Dialog::Prune(state)) = &mut self.dialog {
            state.detached = !state.detached;
            state.recompute(&repo, &self.rows);
        }
        cx.notify();
    }

    pub(super) fn toggle_prune_force(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Prune(state)) = &mut self.dialog {
            state.force = !state.force;
        }
        cx.notify();
    }

    pub(super) fn confirm_prune_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Prune(state)) = &mut self.dialog else {
            return;
        };
        if state.busy || state.going() == 0 {
            return;
        }
        state.busy = true;
        state.done = 0;
        let candidates = state.candidates.clone();
        let force = state.force;
        self.start_prune(candidates, force, PruneTarget::Dialog, cx);
    }

    /// Run the prune in the background, streaming "n of N" progress back
    /// and reloading exactly once when it finishes (see `prune_in_flight`).
    fn start_prune(
        &mut self,
        candidates: Vec<PruneCandidate>,
        force: bool,
        target: PruneTarget,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        let Some(repo) = self.active.clone() else {
            return;
        };
        self.pause_watch_for_removal();
        self.prune_in_flight = true;
        let (tx, rx) = mpsc::channel::<PruneMsg>();
        cx.background_spawn(async move {
            let progress = |done| {
                let _ = tx.send(PruneMsg::Progress(done));
            };
            let report = data::run_prune(&repo, &candidates, force, &progress);
            let _ = tx.send(PruneMsg::Done(report));
        })
        .detach();
        Self::drain_stream(
            cx,
            rx,
            |msg| matches!(msg, PruneMsg::Done(_)),
            move |this, batch, cx| this.apply_prune_stream(batch, target, cx),
        );
    }

    fn apply_prune_stream(
        &mut self,
        batch: Vec<PruneMsg>,
        target: PruneTarget,
        cx: &mut Context<Self>,
    ) {
        for msg in batch {
            match msg {
                PruneMsg::Progress(done) => match target {
                    PruneTarget::Dialog => {
                        if let Some(Dialog::Prune(state)) = &mut self.dialog {
                            state.done = done;
                        }
                    }
                    PruneTarget::BulkRemove => {
                        if let Some(state) = &mut self.bulk_remove {
                            state.done = done;
                        }
                    }
                },
                PruneMsg::Done(report) => {
                    self.prune_in_flight = false;
                    match target {
                        PruneTarget::Dialog => self.finish_prune_dialog(report, cx),
                        PruneTarget::BulkRemove => self.finish_bulk_remove(report, cx),
                    }
                    self.resume_watch_after_removal(cx);
                }
            }
        }
        cx.notify();
    }

    fn finish_prune_dialog(&mut self, report: PruneReport, cx: &mut Context<Self>) {
        self.dialog = None;
        self.report_prune("pruned", report, cx);
    }

    /// Report a `PruneReport` honestly: never claim success when `failures`
    /// is non-empty, and name what was skipped for being dirty. Shared by
    /// the Prune dialog and bulk remove, which differ only in the verb.
    fn report_prune(&mut self, verb: &str, report: PruneReport, cx: &mut Context<Self>) {
        let mut parts = vec![format!(
            "{verb} {} worktree{}",
            report.removed,
            if report.removed == 1 { "" } else { "s" }
        )];
        if !report.skipped.is_empty() {
            parts.push(format!("skipped (dirty): {}", report.skipped.join(", ")));
        }
        for kept in &report.kept {
            parts.push(format!("kept {}: {}", kept.name, kept.reason));
        }
        let has_failures = !report.failures.is_empty();
        if has_failures {
            parts.push(format!("failed: {}", report.failures.join("; ")));
        }
        let message = parts.join(" · ");
        self.set_removal_status(message, &report.deleted_branches, has_failures, cx);
        self.reload(cx);
        cx.notify();
    }

    // -------------------------------------------------------------
    // Command palette
    // -------------------------------------------------------------

    pub(super) fn on_open_palette(
        &mut self,
        _: &OpenPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let state = PaletteState::new(window, cx);
        let input_focus = state.input.focus_handle(cx);
        self.palette = Some(state);
        self.focus_overlay(&input_focus, window, cx);
        cx.notify();
    }

    pub(crate) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.take().is_some() {
            self.restore_focus(window, cx);
            cx.notify();
        }
    }

    /// Reset the highlight to the top result — the palette's `Changed`
    /// reaction to every keystroke; see `PaletteState::new`.
    pub(crate) fn palette_reset_highlight(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.palette {
            state.highlighted = 0;
        }
        cx.notify();
    }

    pub(crate) fn palette_set_highlight(&mut self, entry_ix: usize, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.palette {
            if state.highlighted != entry_ix {
                state.highlighted = entry_ix;
                cx.notify();
            }
        }
    }

    /// Move the highlight by `delta` (±1), wrapping — the palette's own
    /// `on_key_down` reaction to Up/Down (see `on_palette_key_down`),
    /// since `TextInput` binds neither and `WtmApp`'s own `SelectNext`/
    /// `SelectPrev` are no-ops here (`overlay_open` is true while the
    /// palette is open).
    pub(crate) fn palette_move_highlight(&mut self, delta: i32, cx: &mut Context<Self>) {
        let Some(state) = &mut self.palette else {
            return;
        };
        state.ensure_results(self.rows_version, &self.rows, cx);
        let total = state.cached_results().len();
        if total == 0 {
            return;
        }
        let worktree_count = state.cached_worktree_count();
        let command_count = total - worktree_count;
        state.highlighted = dialogs::move_highlight(state.highlighted, delta, total);
        state.scroll_highlighted_into_view(worktree_count, command_count);
        cx.notify();
    }

    /// Activate whichever result is currently highlighted — plain Enter's
    /// reaction (see `PaletteState::new`'s `Submit` handling).
    pub(crate) fn palette_activate_highlighted(
        &mut self,
        open_in_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ix = self.palette.as_ref().map(|p| p.highlighted).unwrap_or(0);
        self.palette_activate(ix, open_in_editor, window, cx);
    }

    /// Activate the result at flat index `entry_ix` in the current query's
    /// results (worktrees then commands — see `palette::compute_results`).
    ///
    /// `open_in_editor` decides what a *worktree* result does: `false`
    /// (plain Enter, a plain click) selects the row and closes the palette
    /// only — jumping to a worktree is the common case, and the palette's
    /// whole point is to get there fast without giving up whatever else is
    /// on screen. `true` (⌘+Enter, a ⌘-click — see `on_palette_key_down`
    /// and `palette::render_entry`) additionally opens it in the editor,
    /// which is one keystroke away for the times that *is* what's wanted,
    /// but never the default: switching away to another app is a bigger,
    /// harder-to-undo interruption than a selection change, so it needs an
    /// explicit modifier rather than happening on the bare keystroke
    /// someone reaches for out of habit. Ignored entirely for a *command*
    /// result — running a command has no "jump vs. open" distinction.
    pub(crate) fn palette_activate(
        &mut self,
        entry_ix: usize,
        open_in_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = {
            let Some(state) = &mut self.palette else {
                return;
            };
            state.ensure_results(self.rows_version, &self.rows, cx);
            match state.cached_results().get(entry_ix) {
                Some(palette::PaletteEntry::Worktree { row_ix, .. }) => Ok(*row_ix),
                Some(palette::PaletteEntry::Command { spec, .. }) => Err(spec.id),
                None => return,
            }
        };
        self.close_palette(window, cx);
        match chosen {
            Ok(row_ix) => {
                self.select(row_ix, cx);
                if open_in_editor {
                    self.open_row_in_editor(row_ix, window, cx);
                }
            }
            Err(cmd_id) => {
                self.run_palette_command(cmd_id, window, cx);
            }
        }
    }

    /// Dispatch a palette command through the exact same `WtmApp::on_*`
    /// method its real keystroke or button already calls — the palette
    /// adds no new behavior of its own, only another way to reach it.
    fn run_palette_command(
        &mut self,
        id: palette::CommandId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match id {
            palette::CommandId::NewWorktree => self.on_new_worktree(&NewWorktree, window, cx),
            palette::CommandId::RemoveWorktree => {
                self.on_remove_selected(&RemoveSelected, window, cx)
            }
            palette::CommandId::Prune => self.on_prune_repo(&PruneRepo, window, cx),
            palette::CommandId::Reload => self.on_reload(&Reload, window, cx),
            palette::CommandId::OpenEditor => self.on_open_selected(&OpenSelected, window, cx),
            palette::CommandId::OpenTerminal => {
                self.on_open_in_terminal(&OpenInTerminal, window, cx)
            }
            palette::CommandId::RevealFinder => {
                self.on_reveal_in_finder(&RevealInFinder, window, cx)
            }
            palette::CommandId::CopyPath => self.on_copy_path(&CopyPath, window, cx),
            palette::CommandId::ToggleSidebar => self.on_toggle_sidebar(&ToggleSidebar, window, cx),
            palette::CommandId::ToggleDetailPanel => {
                self.on_toggle_detail_panel(&ToggleDetailPanel, window, cx)
            }
            palette::CommandId::Settings => self.on_open_settings(&OpenSettings, window, cx),
            palette::CommandId::FetchRemote => self.on_fetch_remote(&FetchRemote, window, cx),
            palette::CommandId::AddRepository => self.on_add_repository(&AddRepository, window, cx),
            palette::CommandId::AddHost => self.open_add_host_dialog(window, cx),
            palette::CommandId::RemoveMissingRepos => self.forget_missing_repos(cx),
            palette::CommandId::ShowDetailsTab => {
                self.on_show_details_tab(&ShowDetailsTab, window, cx)
            }
            palette::CommandId::ShowFilesTab => self.on_show_files_tab(&ShowFilesTab, window, cx),
            palette::CommandId::ShowChangesTab => {
                self.on_show_changes_tab(&ShowChangesTab, window, cx)
            }
            palette::CommandId::RunCommand => self.on_run_command(&RunCommand, window, cx),
            palette::CommandId::OpenRemote => self.open_remote_selected(window, cx),
            palette::CommandId::CopyTeammateSetup => {
                cx.write_to_clipboard(
                    gpui::ClipboardItem::new_string(wtm::commands::share::text()),
                );
                self.set_info("setup copied, paste it to a teammate", cx);
            }
        }
    }

    /// Raw key handler attached to the palette's card (see
    /// `palette::render`): catches Up/Down, which nothing else does while
    /// the palette's `TextInput` has focus (its own keymap binds neither),
    /// and ⌘+Enter, a keystroke distinct enough from plain Enter that
    /// `TextInput`'s "enter"→`Submit` binding never matches it at all — see
    /// the module doc on `crate::palette` for why this, rather than
    /// `stop_propagation`, is how `crate::context_menu` (and now this)
    /// keep a raw key listener from double-acting with the action-dispatch
    /// system: `WtmApp`'s own bindings already no-op while `overlay_open()`
    /// is true, so nothing needs to be suppressed, only implemented.
    pub(crate) fn on_palette_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_none() {
            return;
        }
        match event.keystroke.key.as_str() {
            "down" => self.palette_move_highlight(1, cx),
            "up" => self.palette_move_highlight(-1, cx),
            "enter" if ui::primary_held(event.keystroke.modifiers) => {
                self.palette_activate_highlighted(true, window, cx);
            }
            _ => {}
        }
    }

    pub(super) fn render_palette(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(state) = &mut self.palette else {
            return div().into_any_element();
        };
        palette::render(state, self.rows_version, &self.rows, theme, cx)
    }

    // -------------------------------------------------------------
    // Bulk remove
    // -------------------------------------------------------------

    /// Open the bulk-remove confirmation for `indices` (row indices into
    /// `self.rows`). `data::selection_candidates` already applies the same
    /// safety filter `wtm prune`'s own candidate selection does (never the
    /// main worktree, never a protected branch), so a selection made up
    /// entirely of those can legitimately produce nothing to confirm.
    ///
    /// No text field here either — see `open_remove_dialog_for`'s doc on
    /// why focus lands on `self.dialog_safe_focus` (Cancel).
    fn open_bulk_remove_dialog(
        &mut self,
        indices: Vec<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let Some(repo) = self.active.clone() else {
            return;
        };
        if let Err(e) = repo.require_protected_branches() {
            self.set_error(e, cx);
            return;
        }
        let rows: Vec<WorktreeInfo> = indices
            .into_iter()
            .filter_map(|ix| self.rows.get(ix).cloned())
            .collect();
        let candidates = data::selection_candidates(&repo, rows);
        if candidates.is_empty() {
            self.set_error(
                "nothing to remove — the selection is only the main worktree and/or protected branches",
                cx,
            );
            cx.notify();
            return;
        }
        self.bulk_remove = Some(BulkRemoveState::new(candidates));
        self.focus_overlay(&self.dialog_safe_focus.clone(), window, cx);
        cx.notify();
    }

    pub(super) fn toggle_bulk_remove_force(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.bulk_remove {
            state.force = !state.force;
        }
        cx.notify();
    }

    pub(super) fn confirm_bulk_remove(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.bulk_remove else {
            return;
        };
        if state.busy || state.candidates.is_empty() {
            return;
        }
        state.busy = true;
        state.error = None;
        state.done = 0;
        let candidates = state.candidates.clone();
        let force = state.force;
        self.start_prune(candidates, force, PruneTarget::BulkRemove, cx);
    }

    /// Always closes the confirmation — a partial result is reported via
    /// the status line, not by leaving a modal open the way the
    /// single-target Remove dialog does for its one-item `Result`.
    fn finish_bulk_remove(&mut self, report: PruneReport, cx: &mut Context<Self>) {
        self.bulk_remove = None;
        self.multi_selected.clear();
        self.report_prune("removed", report, cx);
    }

    // -------------------------------------------------------------
    // Run command dialog
    // -------------------------------------------------------------

    /// ⌘E: open the Run Command dialog for the selected worktree. A no-op
    /// with nothing selected, the same guard `on_copy_path`/
    /// `on_open_in_terminal` already use for a single-target action.
    pub(super) fn on_run_command(
        &mut self,
        _: &RunCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(info) = self.selected_row().cloned() else {
            return;
        };
        self.open_run_command_dialog(info, window, cx);
    }

    /// Open the Run Command dialog for `info`. Shared by `on_run_command`
    /// (which resolves `info` from `self.selected`) and a worktree row's
    /// context menu (which already has one) — the same split
    /// `open_remove_dialog_for` uses for the Remove dialog.
    pub(super) fn open_run_command_dialog(
        &mut self,
        info: WorktreeInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let state = RunCommandState::new(info, window, cx);
        let input_focus = state.command_input.focus_handle(cx);
        self.run_command = Some(state);
        self.focus_overlay(&input_focus, window, cx);
        cx.notify();
    }

    /// Fill the command field from a recent-command suggestion click.
    /// Ignores the click if the dialog closed (or moved to the running
    /// phase) in the meantime — the same guard `select_branch_in_create`
    /// uses.
    pub(crate) fn select_recent_command(
        &mut self,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &self.run_command else {
            return;
        };
        if !matches!(state.phase, run_panel::RunPhase::Form) {
            return;
        }
        let input = state.command_input.clone();
        input.update(cx, |input, cx| input.set_value(command, window, cx));
    }

    /// Submit the command form: switch to the running phase and kick off
    /// the background run. Wired as both the Run button's click and the
    /// command field's `Submit` reaction (Enter).
    ///
    /// Crosses the background/foreground boundary the same way
    /// `submit_create_dialog` does for the create dialog's own streaming
    /// progress view — see that method's doc comment (and
    /// `crate::run_panel`'s module doc) for why this uses an mpsc channel
    /// plus a foreground drain loop rather than calling back into `self`
    /// straight from `data::run_command_streaming`'s sink (which runs on a
    /// background thread and cannot touch `this`). The drain waits for each
    /// first message on a background executor and batches any messages already
    /// queued before applying them on the foreground.
    pub(crate) fn submit_run_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = &mut self.run_command else {
            return;
        };
        if !matches!(state.phase, run_panel::RunPhase::Form) {
            return;
        }
        let command = state.command_input.read(cx).value().trim().to_string();
        if command.is_empty() {
            return;
        }
        let worktree_path = state.target.path.clone();

        state.start_running(command.clone());
        // The form's command field is unmounted the moment the running
        // phase replaces it, taking its focus with it — the card takes it,
        // as in `submit_create_dialog`.
        window.focus(&self.dialog_focus, cx);
        cx.notify();

        if let Some(repo_key) = self.active.as_ref().map(|r| r.path().to_path_buf()) {
            let recent = self.prefs.recent_commands.entry(repo_key).or_default();
            run_panel::record_recent_command(recent, command.clone(), run_panel::MAX_RECENT_STORED);
            self.save_prefs();
        }

        let (tx, rx) = mpsc::channel::<run_panel::RunStreamMsg>();
        let tx_done = tx.clone();
        cx.background_spawn({
            let command = command.clone();
            async move {
                let mut sink = move |event: data::CommandEvent| {
                    let _ = tx.send(run_panel::RunStreamMsg::Event(event));
                };
                let result = data::run_command_streaming(&worktree_path, &command, &mut sink);
                let _ = tx_done.send(run_panel::RunStreamMsg::Done(result));
            }
        })
        .detach();

        Self::drain_stream(
            cx,
            rx,
            |msg| matches!(msg, run_panel::RunStreamMsg::Done(_)),
            |this, batch, cx| this.apply_run_command_stream(batch, cx),
        );
    }

    /// Apply a batch of streamed events to the running view. A no-op if the
    /// dialog was closed (or a new run started) since the batch was
    /// captured — the background command itself is not cancelled by closing
    /// the dialog, but nothing updates for it once no `Running` phase is
    /// there to receive it. See `crate::run_panel`'s module doc for what
    /// that means for the child process.
    fn apply_run_command_stream(
        &mut self,
        batch: Vec<run_panel::RunStreamMsg>,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &mut self.run_command else {
            return;
        };
        let run_panel::RunPhase::Running(progress) = &mut state.phase else {
            return;
        };

        for msg in batch {
            match msg {
                run_panel::RunStreamMsg::Event(data::CommandEvent::Started { .. }) => {}
                run_panel::RunStreamMsg::Event(data::CommandEvent::Output { line }) => {
                    progress.push_line(line);
                }
                run_panel::RunStreamMsg::Event(data::CommandEvent::Finished { success, code }) => {
                    progress.outcome = Some(run_panel::RunOutcome::Finished { success, code });
                }
                run_panel::RunStreamMsg::Done(Ok(())) => {}
                run_panel::RunStreamMsg::Done(Err(e)) => {
                    // Only reachable when the command could never be
                    // started at all (`data::run_command_streaming`'s one
                    // real `Err` case) — if `Finished` already landed, this
                    // `Done` is just the ordinary `Ok(())` tail, never an
                    // `Err`, so this branch cannot overwrite a real outcome.
                    if progress.outcome.is_none() {
                        progress.outcome = Some(run_panel::RunOutcome::StartFailed(e));
                    }
                }
            }
        }

        cx.notify();
    }

    pub(crate) fn run_command_progress(&self) -> Option<&run_panel::RunProgressState> {
        match &self.run_command.as_ref()?.phase {
            run_panel::RunPhase::Running(progress) => Some(progress),
            run_panel::RunPhase::Form => None,
        }
    }

    pub(super) fn render_run_command_dialog(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(state) = &self.run_command else {
            return div().into_any_element();
        };
        let recent: &[String] = self
            .active
            .as_ref()
            .and_then(|repo| self.prefs.recent_commands.get(repo.path()))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        run_panel::render(state, recent, &self.dialog_focus, theme, cx)
    }
}
