//! Repository activation and data loading: opening/switching repositories,
//! worktree reload (two-pass when empty, single-pass in-place when populated),
//! zero-crawl filesystem watching with O(1) targeted single-worktree refresh,
//! and lazy, debounced, cancellable, LRU-cached detail panel loading.
//!
//! This module owns the `generation`/`details_generation` staleness guards
//! and is the only place that calls `data::list_worktrees` and
//! `data::worktree_details_with_known_dirty`.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;

/// Debounce window for rapid ↑/↓ selection moves before kicking off
/// background git2 detail/files/changes work.
const SELECTION_DEBOUNCE: Duration = Duration::from_millis(60);

/// Cooldown before an un-stale window reactivation triggers a full rescan,
/// preventing redundant work on quick alt-tabs.
const ACTIVATION_RELOAD_COOLDOWN: Duration = Duration::from_secs(2);

/// Maximum number of recently inspected worktrees held in [`DetailLruCache`].
const DETAIL_CACHE_CAP: usize = 8;

/// Cache identity for a worktree's detail panel data. Invalidated on reload
/// or targeted watcher refresh so in-place edits never serve stale content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DetailCacheKey {
    pub(super) path: PathBuf,
    pub(super) head: Option<String>,
    pub(super) dirty_count: Option<usize>,
}

/// Cached Details and Changes payloads for one worktree snapshot.
#[derive(Clone, Default)]
pub(super) struct CachedWorktreePanel {
    pub(super) details: Option<WorktreeDetails>,
    pub(super) changes: Option<(Vec<data::FileDiff>, bool)>,
}

/// Small 8-entry LRU cache of per-worktree Details & Changes payloads so
/// toggling back to a recently viewed worktree is instant (0ms).
#[derive(Default)]
pub(super) struct DetailLruCache {
    entries: Vec<(DetailCacheKey, CachedWorktreePanel)>,
}

impl DetailLruCache {
    pub(super) fn get_mut(&mut self, key: &DetailCacheKey) -> Option<&mut CachedWorktreePanel> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let last = self.entries.len() - 1;
        if pos != last {
            let item = self.entries.remove(pos);
            self.entries.push(item);
        }
        self.entries.last_mut().map(|(_, v)| v)
    }

    fn entry_mut(&mut self, key: DetailCacheKey) -> &mut CachedWorktreePanel {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            let last = self.entries.len() - 1;
            if pos != last {
                let item = self.entries.remove(pos);
                self.entries.push(item);
            }
            return &mut self.entries.last_mut().unwrap().1;
        }
        if self.entries.len() >= DETAIL_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((key, CachedWorktreePanel::default()));
        &mut self.entries.last_mut().unwrap().1
    }

    pub(super) fn insert_details(&mut self, key: DetailCacheKey, details: WorktreeDetails) {
        self.entry_mut(key).details = Some(details);
    }

    pub(super) fn insert_changes(
        &mut self,
        key: DetailCacheKey,
        diffs: Vec<data::FileDiff>,
        truncated_files: bool,
    ) {
        self.entry_mut(key).changes = Some((diffs, truncated_files));
    }

    pub(super) fn invalidate_path(&mut self, path: &Path) {
        self.entries.retain(|(k, _)| k.path != path);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

impl WtmApp {
    /// Show a repository: record it in the registry, then load its worktrees
    /// entirely in the background.
    pub(super) fn activate_repo(&mut self, repo: OpenRepo, cx: &mut Context<Self>) {
        self.begin_activate_repo(repo, cx);
        self.reload(cx);
    }

    /// Drop every modal overlay (except the context menu, which callers
    /// manage directly) so switching repositories or hosts never leaves a
    /// dialog prepared for the previous project on top of the new one.
    pub(super) fn clear_overlays(&mut self) {
        self.dialog = None;
        self.bulk_remove = None;
        self.run_command = None;
        self.palette = None;
        self.host_dialog = None;
        self.editor_prompt = None;
        self.focus_before_overlay = None;
        if self.settings_open {
            self.settings_open = false;
            self.settings_config_paths = settings::ConfigPathsStatus::default();
            self.save_prefs();
        }
    }

    /// The bookkeeping every activation needs regardless of how its listing
    /// gets loaded: record the repo in the registry, drop state that
    /// referenced the previous one, and reset the row set.
    pub(super) fn begin_activate_repo(&mut self, repo: OpenRepo, cx: &mut Context<Self>) {
        self.clear_overlays();
        // Preserve a sidebar right-click menu opened for the very repository
        // being activated asynchronously (see `commands::open_repo_context_menu`).
        let keep_repo_menu = matches!(
            &self.context_menu_target,
            Some(MenuTarget::Repo(p)) if p == repo.path()
        );
        if !keep_repo_menu {
            self.context_menu.close();
            self.context_menu_target = None;
        }
        self.host = None;
        // Update the sidebar list and `last_repo` synchronously in memory so
        // frame 1 (and tests) see the new repository immediately without
        // blocking the UI thread on two atomic JSON temp-write+renames and
        // extra `repos.json` reloads; persist both files in the background.
        let repo_path = repo.path().to_path_buf();
        let repo_name = repo.name().to_string();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(existing) = self.repos.iter_mut().find(|r| r.path == repo_path) {
            existing.name = repo_name.clone();
            existing.last_opened = now;
        } else {
            self.repos.push(RepoEntry {
                path: repo_path.clone(),
                name: repo_name.clone(),
                last_opened: now,
            });
        }
        self.repos = sidebar_sorted(std::mem::take(&mut self.repos));
        self.missing_repos.remove(&repo_path);
        self.prefs.last_repo = Some(repo_path.clone());
        if !repo.config.problems.is_empty() {
            self.show_config_problems(&repo);
        }

        let forgotten_gen = forgotten_gen_for(&repo_path);
        let save_gen = PREFS_SAVE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        let prefs_snapshot = self.prefs.clone();
        cx.spawn(async move |this, cx| {
            let (reg_res, prefs_res) = cx
                .background_spawn(async move {
                    let _guard = PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    let reg_res = if forgotten_gen_for(&repo_path) == forgotten_gen {
                        registry::remember(&repo_path, &repo_name).map_err(|e| e.to_string())
                    } else {
                        Ok(())
                    };
                    let prefs_res = if PREFS_SAVE_GEN.load(Ordering::Acquire) == save_gen {
                        prefs::save(&prefs_snapshot)
                    } else {
                        Ok(())
                    };
                    (reg_res, prefs_res)
                })
                .await;
            if reg_res.is_err() || prefs_res.is_err() {
                this.update(cx, |this, cx| {
                    if let Err(e) = reg_res {
                        // A registry that cannot be written is a papercut, not
                        // a failure: the session still works, so say so and
                        // carry on.
                        this.set_error(format!("could not save the repo list: {e}"), cx);
                    } else if let Err(e) = prefs_res {
                        this.set_error(format!("could not save preferences: {e}"), cx);
                    }
                })
                .ok();
            }
        })
        .detach();

        self.active = Some(repo);
        self.rows.clear();
        self.activity.clear();
        self.on_rows_changed(cx);
        self.selected = None;
        self.multi_selected.clear();
        self.pending_select = None;
        self.last_reload_at = None;
        self.single_refresh_tasks.clear();
        self.detail_cache.clear();
        self.file_trees.clear();
        self.load_details_for_selection(cx);
    }

    /// Close the active repository: its rows, selection, and detail data no
    /// longer describe anything on screen.
    pub(super) fn clear_active_repo(&mut self, cx: &mut Context<Self>) {
        self.clear_overlays();
        self.context_menu.close();
        self.context_menu_target = None;
        self.active = None;
        self.rows.clear();
        self.activity.clear();
        self.on_rows_changed(cx);
        self.selected = None;
        self.multi_selected.clear();
        self.last_reload_at = None;
        self.single_refresh_tasks.clear();
        self.detail_cache.clear();
        self.file_trees.clear();
        self.pending_select = None;
        self.sync_watcher(cx);
        self.load_details_for_selection(cx);
    }

    /// Startup only, called once from `new`: try the fast (no-status)
    /// listing synchronously so the very first frame has real rows even if
    /// the window opens behind another app, then kick off the background
    /// with-status pass.
    pub(super) fn seed_initial_rows(&mut self, repo: OpenRepo, cx: &mut Context<Self>) {
        match data::list_worktrees(&repo, false) {
            Ok(rows) => {
                let generation = self.generation;
                self.apply_rows(generation, Ok(rows), false, cx);
                self.reload_impl(false, cx);
            }
            Err(_) => self.reload(cx),
        }
    }

    /// Say which config entry is being skipped, or clear that message once
    /// the file is fixed.
    fn show_config_problems(&mut self, repo: &OpenRepo) {
        match repo.config.problems.first() {
            Some(problem) => self.set_status(
                format!(
                    "ignored a setting in {} (details in Settings)",
                    problem.place()
                ),
                true,
            ),
            None => self.status = None,
        }
    }

    /// Reload the active repository's worktrees.
    ///
    /// When `self.rows` is empty (repo switch / initial fallback), runs the
    /// two-pass fast-then-status split so rows paint immediately. When
    /// `self.rows` is already populated for the active repo (`⌘R`, watcher,
    /// window activation), keeps existing rows and status pills visible and
    /// runs only the single with-status pass (no flicker, half the work).
    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        self.repository_stale = false;
        let include_fast_pass = self.rows.is_empty();
        self.reload_impl(include_fast_pass, cx);
    }

    fn reload_impl(&mut self, include_fast_pass: bool, cx: &mut Context<Self>) {
        let Some(repo) = self.active.clone() else {
            return;
        };

        self.generation += 1;
        self.loading = true;
        if include_fast_pass || self.rows.iter().all(|r| r.status.is_none()) {
            self.awaiting_status = true;
        }
        self.single_refresh_tasks.clear();
        let generation = self.generation;

        let fast_repo = repo.clone();
        cx.spawn(async move |this, cx| {
            if include_fast_pass {
                let fast = cx
                    .background_spawn(async move { data::list_worktrees(&fast_repo, false) })
                    .await;
                this.update(cx, |this, cx| this.apply_rows(generation, fast, false, cx))
                    .ok();
            }

            let repo_path = repo.path().to_path_buf();
            let (config, default_base_label, (full, (default_base, remote_urls))) = cx
                .background_spawn(async move {
                    let repo = repo.reread_config();
                    let label = data::default_base_label(&repo.ctx, &repo.config);
                    let listing = data::list_worktrees_refreshing_metadata(&repo);
                    (repo.config, label, listing)
                })
                .await;
            this.update(cx, |this, cx| {
                if generation == this.generation {
                    let mut reworded = None;
                    if let Some(active) = this.active.as_mut() {
                        if active.path() == repo_path {
                            active.default_base = default_base;
                            active.default_base_label = default_base_label;
                            active.remote_urls = remote_urls;
                            let changed = active.config.problems != config.problems;
                            active.config = config;
                            reworded = changed.then(|| active.clone());
                        }
                    }
                    if let Some(repo) = reworded {
                        this.show_config_problems(&repo);
                    }
                }
                this.apply_rows(generation, full, true, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Apply a finished listing, ignoring results from a superseded load.
    pub(super) fn apply_rows(
        &mut self,
        generation: u64,
        result: Result<Vec<WorktreeInfo>, String>,
        with_status: bool,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        if with_status {
            self.loading = false;
            self.awaiting_status = false;
            self.last_reload_at = Some(cx.background_executor().now());
        }

        let completed_status_pass = with_status && result.is_ok();
        match result {
            Ok(rows) => {
                let (anchor_path, multi_paths) = self.selection_paths();
                let previous_selected = self.selected;

                self.rows = rows;
                // Populate activity timestamps directly from `WorktreeInfo.head_time`
                // (already computed inside `wtm::worktree::list`), eliminating the
                // separate 2N `git2::Repository::open` activity pass and making
                // `SortMode::Recent` accurate on frame 1.
                self.activity = self
                    .rows
                    .iter()
                    .filter_map(|row| row.head_time.map(|t| (row.path.clone(), t)))
                    .collect();

                worktree_list::sort_rows(&mut self.rows, self.sort_mode, &self.activity);
                self.on_rows_changed(cx);
                let pending = self
                    .pending_select
                    .take()
                    .and_then(|branch| self.rows.iter().position(|r| r.display_name() == branch));
                self.restore_selection_by_path(anchor_path.as_deref(), &multi_paths);
                self.selected = pending
                    .or(self.selected)
                    .or_else(|| match previous_selected {
                        _ if self.rows.is_empty() => None,
                        Some(ix) if ix < self.rows.len() => Some(ix),
                        Some(_) => Some(self.rows.len() - 1),
                        None => Some(0),
                    });

                self.clamp_selection_to_filter_only(cx);

                if with_status {
                    if let Some(Dialog::Prune(state)) = &mut self.dialog {
                        if !state.busy {
                            if let Some(repo) = self.active.clone() {
                                state.recompute(&repo, &self.rows);
                            }
                        }
                    }
                    // A full status reload invalidates cached panel payloads
                    // and file-tree statuses so the visible panel reflects
                    // fresh dirty counts, files, and diffs.
                    self.detail_cache.clear();
                    for tree in self.file_trees.values_mut() {
                        tree.invalidate();
                    }
                    self.details_loaded = false;
                    self.changes_path = None;
                    self.changes_truncated = false;
                }
                self.sync_watcher(cx);
                self.load_details_for_selection_impl(false, with_status, cx);

                if let Some(MenuTarget::Worktree(path)) = &self.context_menu_target {
                    if !self.rows.iter().any(|row| &row.path == path) {
                        self.context_menu.close();
                        self.context_menu_target = None;
                    }
                }
                if with_status && self.status.as_ref().is_some_and(|s| !s.error && !s.keep) {
                    self.status = None;
                }
            }
            Err(e) => {
                self.loading = false;
                self.set_error(format!("could not list worktrees: {e}"), cx);
            }
        }

        if completed_status_pass
            && self.window_active
            && self.repository_stale
            && !self.prune_in_flight
        {
            self.reload(cx);
        }
        cx.notify();
    }

    // -------------------------------------------------------------
    // Live refresh (zero-crawl filesystem watcher + O(1) targeted refresh)
    // -------------------------------------------------------------

    /// Keep filesystem notifications cheap while the window is hidden.
    /// Becoming active always reloads immediately when `repository_stale` is
    /// set; when not stale, enforces a short 2s cooldown so quick alt-tabs
    /// don't trigger redundant full rescans.
    pub(super) fn on_window_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let was_active = self.window_active;
        self.window_active = window.is_window_active();
        if !self.window_active {
            return;
        }
        if !was_active {
            self.refresh_missing_repos(cx);
        }
        if self.loading || self.prune_in_flight {
            return;
        }
        if self.repository_stale {
            self.reload(cx);
        } else if !was_active {
            let now = cx.background_executor().now();
            let cooled_down = self.last_reload_at.is_none_or(|last| {
                now.saturating_duration_since(last) >= ACTIVATION_RELOAD_COOLDOWN
            });
            if cooled_down {
                self.reload(cx);
            }
        }
    }

    /// Probe which sidebar repository paths are missing on disk asynchronously
    /// so `render_repo_row` never executes `stat()` syscalls on the UI thread.
    pub(super) fn refresh_missing_repos(&mut self, cx: &mut Context<Self>) {
        self.missing_repos_generation = self.missing_repos_generation.wrapping_add(1);
        let generation = self.missing_repos_generation;
        let paths: Vec<PathBuf> = self.repos.iter().map(|entry| entry.path.clone()).collect();
        if paths.is_empty() {
            if !self.missing_repos.is_empty() {
                self.missing_repos.clear();
                cx.notify();
            }
            return;
        }
        cx.spawn(async move |this, cx| {
            let missing: HashSet<PathBuf> = cx
                .background_spawn(async move {
                    paths.into_iter().filter(|path| !path.is_dir()).collect()
                })
                .await;
            this.update(cx, |this, cx| {
                if generation != this.missing_repos_generation {
                    return;
                }
                if this.missing_repos != missing {
                    this.missing_repos = missing;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Stop the watcher before a worktree is removed. Only Windows needs it:
    /// a directory watch there blocks deleting that directory, so `wtm` could
    /// not remove a worktree the app was watching. Other platforms do nothing.
    /// Pair with [`Self::resume_watch_after_removal`] when the removal ends.
    pub(super) fn pause_watch_for_removal(&mut self) {
        if !cfg!(windows) {
            return;
        }
        self.watch_pauses += 1;
        self.watcher = None;
        self.watched = None;
    }

    /// Re-arm the watcher on the worktrees that are left, once every removal
    /// that paused it has finished. A single remove can end while a bulk
    /// remove is still deleting.
    pub(super) fn resume_watch_after_removal(&mut self, cx: &mut Context<Self>) {
        if !cfg!(windows) {
            return;
        }
        self.watch_pauses = self.watch_pauses.saturating_sub(1);
        if self.watch_pauses == 0 {
            self.sync_watcher(cx);
        }
    }

    /// (Re)target the zero-crawl watcher on a background thread whenever the
    /// active repository or its worktree set changes.
    fn sync_watcher(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.active.as_ref() else {
            self.watcher = None;
            self.watched = None;
            return;
        };

        if self.watch_pauses > 0 {
            self.watcher = None;
            self.watched = None;
            return;
        }

        #[cfg(test)]
        if crate::watcher::DISABLED_FOR_TESTS.load(Ordering::Relaxed) {
            self.watcher = None;
            self.watched = None;
            return;
        }

        let mut worktrees: Vec<(String, PathBuf)> = self
            .rows
            .iter()
            .filter(|row| wtm::platform::ensure_local(&row.path).is_ok())
            .map(|row| (row.name.clone(), row.path.clone()))
            .collect();
        worktrees.sort();
        let target = WatchTarget {
            git_dir: repo.ctx.git_dir.clone(),
            main_root: repo.ctx.main_root.clone(),
            worktrees,
        };
        if self.watched.as_ref() == Some(&target) {
            return;
        }

        // Release old watcher before starting the new one on background_spawn.
        self.watcher = None;
        self.watched = Some(target.clone());
        let expected_target = target.clone();
        self.watcher = Some(RepoWatcher::spawn(
            target,
            cx,
            Self::on_watcher_event,
            move |app, _cx| {
                if app.watched.as_ref() == Some(&expected_target) {
                    app.watched = None;
                    app.watcher = None;
                }
            },
        ));
    }

    /// Legacy coarse entrypoint kept for tests that trigger a full watcher
    /// notification directly.
    #[cfg(test)]
    pub(super) fn on_watcher_change(&mut self, cx: &mut Context<Self>) {
        self.on_watcher_event(WatchEvent::FullResync, cx);
    }

    /// React to a classified [`WatchEvent`] on the foreground.
    ///
    /// A single-worktree dirty event (`WatchEvent::WorktreeDirty`) refreshes
    /// ONLY that one worktree in O(1); ref/worktree-set/overflow events run
    /// the single-pass in-place reload.
    pub(super) fn on_watcher_event(&mut self, event: WatchEvent, cx: &mut Context<Self>) {
        if !self.window_active || self.loading || self.prune_in_flight {
            self.repository_stale = true;
            return;
        }
        match event {
            WatchEvent::WorktreeDirty(path) => {
                if self.rows.iter().any(|r| r.path == path && !r.is_missing) {
                    self.refresh_single_worktree(path, cx);
                } else {
                    self.reload(cx);
                }
            }
            WatchEvent::RefsChanged | WatchEvent::WorktreesChanged | WatchEvent::FullResync => {
                self.reload(cx);
            }
        }
    }

    /// Refresh status for one worktree in O(1) without touching the other N-1
    /// worktrees.
    fn refresh_single_worktree(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(repo) = self.active.clone() else {
            return;
        };
        let Some(row) = self.rows.iter().find(|r| r.path == path).cloned() else {
            return;
        };
        let generation = self.generation;
        let key_path = path.clone();
        let task = cx.spawn(async move |this, cx| {
            let status = cx
                .background_spawn(async move { data::refresh_worktree_status(&repo, &row) })
                .await;
            this.update(cx, |this, cx| {
                this.apply_single_worktree_status(generation, path, status, cx);
            })
            .ok();
        });
        self.single_refresh_tasks.insert(key_path, task);
    }

    fn apply_single_worktree_status(
        &mut self,
        generation: u64,
        path: PathBuf,
        status: Option<wtm::model::WorktreeStatus>,
        cx: &mut Context<Self>,
    ) {
        self.single_refresh_tasks.remove(&path);
        if generation != self.generation {
            return;
        }
        let Some(status) = status else {
            // Preserve the previous `row.status` on a transient refresh
            // failure instead of wiping the row's pills back to `None`.
            return;
        };
        let Some(row) = self.rows.iter_mut().find(|r| r.path == path) else {
            return;
        };
        row.status = Some(status);

        if self.sort_mode == SortMode::Status {
            self.resort_preserving_selection(cx);
        } else {
            self.on_rows_changed(cx);
        }

        if let Some(Dialog::Prune(state)) = &mut self.dialog {
            if !state.busy {
                if let Some(repo) = self.active.clone() {
                    state.recompute(&repo, &self.rows);
                }
            }
        }

        // Invalidate caches ONLY for the dirty worktree.
        self.detail_cache.invalidate_path(&path);
        if let Some(tree) = self.file_trees.get_mut(&path) {
            tree.invalidate();
        }

        // Refresh detail/files/changes ONLY if the dirty worktree is currently selected.
        if self.selected_worktree_path().as_deref() == Some(path.as_path()) {
            self.details_loaded = false;
            self.changes_path = None;
            self.changes_truncated = false;
            self.load_details_for_selection_impl(false, true, cx);
        }

        cx.notify();
    }

    // -------------------------------------------------------------
    // Detail panel (lazy, debounced, cancellable, LRU-cached)
    // -------------------------------------------------------------

    /// Whichever worktree row is currently selected, if any.
    pub(super) fn selected_row(&self) -> Option<&WorktreeInfo> {
        self.selected.and_then(|ix| self.rows.get(ix))
    }

    /// The path of whichever worktree row is currently selected, if any.
    pub(super) fn selected_worktree_path(&self) -> Option<PathBuf> {
        self.selected_row().map(|row| row.path.clone())
    }

    fn selected_cache_key(&self) -> Option<DetailCacheKey> {
        let row = self.selected_row()?;
        Some(DetailCacheKey {
            path: row.path.clone(),
            head: row.head.clone(),
            dirty_count: row.status.as_ref().map(|s| s.dirty_count),
        })
    }

    fn cancel_detail_tasks(&mut self) {
        self.details_task = None;
        self.changes_task = None;
        self.file_diff_task = None;
        self.dir_load_tasks.clear();
        for tree in self.file_trees.values_mut() {
            tree.forget_pending_loads();
        }
        self.details_cancel_gen.fetch_add(1, Ordering::AcqRel);
        self.file_diff_cancel_gen.fetch_add(1, Ordering::AcqRel);
    }

    /// Load detail panel data immediately for the current selection (used on
    /// click, initial load, reload, and programmatic selection).
    pub(super) fn load_details_for_selection(&mut self, cx: &mut Context<Self>) {
        self.load_details_for_selection_impl(false, false, cx);
    }

    /// Debounced variant (~60ms) used by rapid keyboard ↑/↓ navigation so
    /// holding an arrow key cancels intermediate git2 loads before they start.
    pub(super) fn load_details_for_selection_debounced(&mut self, cx: &mut Context<Self>) {
        self.load_details_for_selection_impl(true, false, cx);
    }

    /// Trigger loading immediately for whichever tab is visible after
    /// `set_detail_tab` or reopening the panel via `on_toggle_detail_panel`.
    pub(super) fn ensure_visible_panel_loaded(&mut self, cx: &mut Context<Self>) {
        if !self.detail_panel_visible {
            return;
        }
        let Some(path) = self.selected_worktree_path() else {
            return;
        };
        if self.details_path.as_ref() != Some(&path) {
            self.load_details_for_selection_impl(false, false, cx);
            return;
        }

        let generation = self.details_generation;
        if self.detail_tab == DetailTab::Details
            && !self.details_loaded
            && self.details_task.is_none()
        {
            let cache_hit = self.selected_cache_key().and_then(|key| {
                self.detail_cache
                    .get_mut(&key)
                    .and_then(|c| c.details.clone())
            });
            if let Some(details) = cache_hit {
                self.details = Some(details);
                self.details_loaded = true;
            } else {
                self.spawn_details_load(path.clone(), generation, false, cx);
            }
        }

        match self.detail_tab {
            DetailTab::Details => {}
            DetailTab::Files => self.ensure_files_tab_loaded(path, generation, false, cx),
            DetailTab::Changes => self.ensure_changes_tab_loaded(path, generation, false, cx),
        }
        cx.notify();
    }

    fn load_details_for_selection_impl(
        &mut self,
        debounce: bool,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let path = self.selected_worktree_path();
        let path_changed = self.details_path != path;
        if !force && !path_changed {
            return;
        }

        self.details_generation += 1;
        let generation = self.details_generation;
        self.cancel_detail_tasks();
        // A refresh of the page being read keeps its contents until the new
        // ones arrive. Without them the page is shorter for a moment, and GPUI
        // then moves the scroll position up to fit. Another branch in the same
        // folder has other commits, so its page starts empty.
        let branch = self.selected_row().and_then(|row| row.branch.clone());
        let refreshes_shown_page = !path_changed
            && self.details_branch == branch
            && self.detail_panel_visible
            && self.detail_tab == DetailTab::Details;
        if !refreshes_shown_page {
            self.details = None;
        }
        self.details_loaded = false;
        self.details_path = path.clone();
        self.details_branch = branch;
        if path_changed {
            self.overview_scroll
                .set_offset(gpui::point(px(0.0), px(0.0)));
        }
        self.selected_file_diff = SelectedFileDiff::Unselected;
        self.selected_file_diff_key = None;
        self.changes = ChangesState::Loading;
        self.changes_rows.clear();
        self.collapsed_diffs.clear();
        self.changes_path = None;
        self.changes_truncated = false;
        cx.notify();

        let Some(path) = path else {
            return;
        };

        // Visibility gate: when the detail panel is hidden, do ZERO background
        // git2 work until the user opens it.
        if !self.detail_panel_visible {
            return;
        }

        // Check LRU cache first — hits apply synchronously in 0ms even during
        // debounced keyboard navigation.
        if let Some(key) = self.selected_cache_key() {
            if let Some(cached) = self.detail_cache.get_mut(&key) {
                if let Some(details) = cached.details.clone() {
                    self.details = Some(details);
                    self.details_loaded = true;
                }
                if self.detail_tab == DetailTab::Changes {
                    if let Some((diffs, truncated)) = cached.changes.clone() {
                        self.changes_rows = diff_view::flatten_diffs(&diffs, &self.collapsed_diffs);
                        self.changes = ChangesState::Loaded(diffs);
                        self.changes_path = Some(path.clone());
                        self.changes_truncated = truncated;
                    }
                }
            }
        }

        // Tab gate: only load Overview details (which re-reads status for dirty
        // worktrees) when the Overview tab is visible, only load Files on Files,
        // and only load Changes on Changes.
        match self.detail_tab {
            DetailTab::Details => {
                if !self.details_loaded {
                    self.spawn_details_load(path, generation, debounce, cx);
                }
            }
            DetailTab::Files => self.ensure_files_tab_loaded(path, generation, debounce, cx),
            DetailTab::Changes => self.ensure_changes_tab_loaded(path, generation, debounce, cx),
        }
    }

    fn spawn_details_load(
        &mut self,
        path: PathBuf,
        generation: u64,
        debounce: bool,
        cx: &mut Context<Self>,
    ) {
        let known_dirty_count = self
            .selected_row()
            .and_then(|row| row.status.as_ref().map(|s| s.dirty_count));
        let cancel_token = self.details_cancel_gen.clone();
        let cancel_expected = cancel_token.load(Ordering::Acquire);
        let cache_key = self.selected_cache_key();

        let task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(SELECTION_DEBOUNCE).await;
            }
            let details = cx
                .background_spawn(async move {
                    // The page lists the changed files, so only a clean
                    // worktree can skip reading its status again.
                    let known_clean = known_dirty_count.filter(|n| *n == 0);
                    data::worktree_details_with_known_dirty_cancellable(
                        &path,
                        known_clean,
                        Some((&cancel_token, cancel_expected)),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                this.apply_details(generation, cache_key, details, cx)
            })
            .ok();
        });
        self.details_task = Some(task);
    }

    fn apply_details(
        &mut self,
        generation: u64,
        cache_key: Option<DetailCacheKey>,
        details: Option<WorktreeDetails>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.details_generation {
            return;
        }
        self.details_task = None;
        self.details_loaded = true;
        if let (Some(key), Some(d)) = (cache_key, details.clone()) {
            self.detail_cache.insert_details(key, d);
        }
        self.details = details;
        cx.notify();
    }

    // -------------------------------------------------------------
    // Detail panel: Files / Changes tabs
    // -------------------------------------------------------------

    fn ensure_files_tab_loaded(
        &mut self,
        path: PathBuf,
        generation: u64,
        debounce: bool,
        cx: &mut Context<Self>,
    ) {
        let tree = self.file_trees.entry(path.clone()).or_default();
        let dirs_to_load = tree.dirs_needing_load();
        let cached_statuses = tree.status_by_path();
        for rel_dir in &dirs_to_load {
            tree.set_loading(rel_dir.clone());
        }
        let selected_file = tree.selected_file().map(Path::to_path_buf);

        if !dirs_to_load.is_empty() {
            self.spawn_dirs_batch_load(
                path.clone(),
                dirs_to_load,
                cached_statuses,
                generation,
                debounce,
                cx,
            );
        }

        match selected_file {
            Some(rel) => {
                let key = (path.clone(), rel.clone());
                if self.selected_file_diff_key.as_ref() != Some(&key) {
                    self.spawn_file_diff_load(path, rel, generation, debounce, cx);
                }
            }
            None => {
                self.selected_file_diff = SelectedFileDiff::Unselected;
                self.selected_file_diff_key = None;
            }
        }
    }

    fn ensure_changes_tab_loaded(
        &mut self,
        path: PathBuf,
        generation: u64,
        debounce: bool,
        cx: &mut Context<Self>,
    ) {
        if self.changes_path.as_ref() == Some(&path) {
            return;
        }
        if let Some(key) = self.selected_cache_key() {
            if let Some((diffs, truncated)) = self
                .detail_cache
                .get_mut(&key)
                .and_then(|c| c.changes.clone())
            {
                self.collapsed_diffs
                    .retain(|p| diffs.iter().any(|d| &d.path == p));
                self.changes_rows = diff_view::flatten_diffs(&diffs, &self.collapsed_diffs);
                self.changes = ChangesState::Loaded(diffs);
                self.changes_path = Some(path);
                self.changes_truncated = truncated;
                return;
            }
        }
        self.changes = ChangesState::Loading;
        self.changes_rows.clear();
        self.changes_path = Some(path.clone());
        self.changes_truncated = false;
        self.spawn_changes_load(path, generation, debounce, cx);
    }

    fn spawn_dirs_batch_load(
        &mut self,
        worktree: PathBuf,
        rel_dirs: Vec<PathBuf>,
        cached_statuses: Option<Arc<HashMap<String, data::FileStatus>>>,
        generation: u64,
        debounce: bool,
        cx: &mut Context<Self>,
    ) {
        let task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(SELECTION_DEBOUNCE).await;
            }
            let wt = worktree.clone();
            let dirs_for_bg = rel_dirs.clone();
            let result = cx
                .background_spawn(async move {
                    data::list_dirs_batch(&wt, &dirs_for_bg, cached_statuses)
                })
                .await;
            this.update(cx, |this, cx| {
                this.apply_dirs_batch_loaded(worktree, rel_dirs, generation, result, cx)
            })
            .ok();
        });
        self.dir_load_tasks.push(task);
    }

    fn apply_dirs_batch_loaded(
        &mut self,
        worktree: PathBuf,
        requested_dirs: Vec<PathBuf>,
        generation: u64,
        result: Result<data::DirBatchResult, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.details_generation {
            return;
        }
        if let Some(tree) = self.file_trees.get_mut(&worktree) {
            match result {
                Ok(data::DirBatchResult { statuses, listings }) => {
                    tree.set_status_by_path(statuses);
                    for (rel_dir, dir_res) in listings {
                        match dir_res {
                            Ok(entries) => tree.set_loaded(rel_dir, entries),
                            Err(e) => tree.set_error(rel_dir, e),
                        }
                    }
                }
                Err(e) => {
                    for rel_dir in requested_dirs {
                        tree.set_error(rel_dir, e.clone());
                    }
                }
            }
        }
        cx.notify();
    }

    fn spawn_single_dir_load(
        &mut self,
        worktree: PathBuf,
        rel_dir: PathBuf,
        cached_statuses: Option<Arc<HashMap<String, data::FileStatus>>>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        self.spawn_dirs_batch_load(
            worktree,
            vec![rel_dir],
            cached_statuses,
            generation,
            false,
            cx,
        );
    }

    /// Try to satisfy a single-file diff synchronously in 0ms by slicing from
    /// already-loaded `ChangesState::Loaded` (or the LRU cache).
    fn try_slice_loaded_file_diff(
        &mut self,
        worktree: &Path,
        rel_path: &Path,
    ) -> Option<SelectedFileDiff> {
        let rel_str = rel_path.to_string_lossy();
        if self.changes_path.as_deref() == Some(worktree) {
            if let ChangesState::Loaded(diffs) = &self.changes {
                if let Some(diff) = diffs.iter().find(|d| d.path == rel_str.as_ref()) {
                    return Some(SelectedFileDiff::Changed(diff_view::flatten_diff(diff)));
                }
                if !self.changes_truncated {
                    return Some(SelectedFileDiff::NoChanges);
                }
            }
        }
        if let Some(key) = self.selected_cache_key() {
            if key.path == worktree {
                if let Some((diffs, truncated)) = self
                    .detail_cache
                    .get_mut(&key)
                    .and_then(|c| c.changes.as_ref())
                {
                    if let Some(diff) = diffs.iter().find(|d| d.path == rel_str.as_ref()) {
                        return Some(SelectedFileDiff::Changed(diff_view::flatten_diff(diff)));
                    }
                    if !truncated {
                        return Some(SelectedFileDiff::NoChanges);
                    }
                }
            }
        }
        None
    }

    fn spawn_file_diff_load(
        &mut self,
        worktree: PathBuf,
        rel_path: PathBuf,
        generation: u64,
        debounce: bool,
        cx: &mut Context<Self>,
    ) {
        self.file_diff_task = None;
        let cancel_expected = self.file_diff_cancel_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let key = (worktree.clone(), rel_path.clone());
        self.selected_file_diff_key = Some(key.clone());

        // Fast 0ms path: slice from already-loaded Changes when available.
        if let Some(sliced) = self.try_slice_loaded_file_diff(&worktree, &rel_path) {
            self.selected_file_diff = sliced;
            return;
        }

        self.selected_file_diff = SelectedFileDiff::Loading;
        let cancel_token = self.file_diff_cancel_gen.clone();
        let task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(SELECTION_DEBOUNCE).await;
            }
            let wt = worktree.clone();
            let rel = rel_path.clone();
            let result = cx
                .background_spawn(async move {
                    data::file_diff_cancellable(&wt, &rel, Some((&cancel_token, cancel_expected)))
                })
                .await;
            this.update(cx, |this, cx| {
                this.apply_file_diff(key, generation, result, cx)
            })
            .ok();
        });
        self.file_diff_task = Some(task);
    }

    fn apply_file_diff(
        &mut self,
        key: (PathBuf, PathBuf),
        generation: u64,
        result: Result<Option<data::FileDiff>, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.details_generation {
            return;
        }
        if self.selected_file_diff_key.as_ref() != Some(&key) {
            return;
        }
        self.file_diff_task = None;
        self.selected_file_diff = match result {
            Ok(Some(diff)) => SelectedFileDiff::Changed(diff_view::flatten_diff(&diff)),
            Ok(None) => SelectedFileDiff::NoChanges,
            Err(e) => SelectedFileDiff::Error(e),
        };
        cx.notify();
    }

    fn spawn_changes_load(
        &mut self,
        worktree: PathBuf,
        generation: u64,
        debounce: bool,
        cx: &mut Context<Self>,
    ) {
        let cancel_token = self.details_cancel_gen.clone();
        let cancel_expected = cancel_token.load(Ordering::Acquire);
        let cache_key = self.selected_cache_key();

        let task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(SELECTION_DEBOUNCE).await;
            }
            let wt = worktree.clone();
            let result = cx
                .background_spawn(async move {
                    data::worktree_diff_cancellable(&wt, Some((&cancel_token, cancel_expected)))
                })
                .await;
            this.update(cx, |this, cx| {
                this.apply_changes(worktree, generation, cache_key, result, cx)
            })
            .ok();
        });
        self.changes_task = Some(task);
    }

    fn apply_changes(
        &mut self,
        worktree: PathBuf,
        generation: u64,
        cache_key: Option<DetailCacheKey>,
        result: Result<data::WorktreeDiffResult, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.details_generation {
            return;
        }
        if self.changes_path.as_ref() != Some(&worktree) {
            return;
        }
        self.changes_task = None;
        match result {
            Ok(res) => {
                self.changes_truncated = res.truncated_files;
                self.collapsed_diffs
                    .retain(|path| res.diffs.iter().any(|d| &d.path == path));
                self.changes_rows = diff_view::flatten_diffs(&res.diffs, &self.collapsed_diffs);
                if let Some(key) = cache_key {
                    self.detail_cache
                        .insert_changes(key, res.diffs.clone(), res.truncated_files);
                }
                self.changes = ChangesState::Loaded(res.diffs);
            }
            Err(e) => {
                self.changes_rows.clear();
                self.changes_truncated = false;
                self.changes = ChangesState::Error(e);
            }
        }
        cx.notify();
    }

    /// Collapse or expand a file's hunks in the Changes tab and rebuild the
    /// flattened virtualized row list.
    pub(super) fn toggle_diff_collapsed(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.collapsed_diffs.remove(&path) {
            self.collapsed_diffs.insert(path);
        }
        if let ChangesState::Loaded(diffs) = &self.changes {
            self.changes_rows = diff_view::flatten_diffs(diffs, &self.collapsed_diffs);
        }
        cx.notify();
    }

    // -------------------------------------------------------------
    // Detail panel: Files tab interactions
    // -------------------------------------------------------------

    /// Toggle a directory row's expansion in the currently selected
    /// worktree's tree, reusing the worktree's cached `status_by_path` map so
    /// expanding N directories performs 1 status scan total instead of N.
    pub(super) fn toggle_file_dir(&mut self, rel_dir: PathBuf, cx: &mut Context<Self>) {
        let Some(path) = self.selected_worktree_path() else {
            return;
        };
        let generation = self.details_generation;
        let tree = self.file_trees.entry(path.clone()).or_default();
        let now_expanded = tree.toggle_expanded(rel_dir.clone());
        let cached_statuses = tree.status_by_path();
        if now_expanded && tree.dir_state(&rel_dir).is_none() {
            tree.set_loading(rel_dir.clone());
            self.spawn_single_dir_load(path, rel_dir, cached_statuses, generation, cx);
        }
        cx.notify();
    }

    /// Select a file in the currently selected worktree's tree, slicing its
    /// diff from loaded Changes if available or loading in the background.
    pub(super) fn select_tree_file(&mut self, rel_path: PathBuf, cx: &mut Context<Self>) {
        let Some(path) = self.selected_worktree_path() else {
            return;
        };
        let generation = self.details_generation;
        let tree = self.file_trees.entry(path.clone()).or_default();
        tree.select_file(rel_path.clone());
        self.spawn_file_diff_load(path, rel_path, generation, false, cx);
        cx.notify();
    }
}
