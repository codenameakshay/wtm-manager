//! Live filesystem watching for the active repository.
//!
//! `wtm`'s state (worktree list, branch, dirty/ahead/behind) can change
//! entirely outside the app — a commit in a terminal, a branch switch in an
//! editor, another tool creating a worktree. [`RepoWatcher`] notices that on
//! its own instead of waiting for the user to press ⌘R.
//!
//! # Zero-crawl watching and typed events
//!
//! - Uses `notify_debouncer_full::new_debouncer_opt` with [`NoCache`], which
//!   never crawls or `stat()`s `.git/objects/` on startup or repository switch.
//! - Watcher setup/retargeting runs on GPUI's `background_spawn`, so FSEvents
//!   / inotify descriptor registration never blocks the UI thread.
//! - Events are classified into [`WatchEvent`] so an edit in one worktree
//!   (or a write to its `index`) emits [`WatchEvent::WorktreeDirty`] and
//!   refreshes only that worktree in O(1) instead of rescanning all N.
//!
//! # Constraints this module works under
//!
//! - gpui is single-threaded on the UI side: an `Entity` may not be touched
//!   from another OS thread. The debouncer's background thread only ever
//!   sends typed [`WatchEvent`] values down a [`std::sync::mpsc`] channel; a
//!   gpui foreground task drains it and is the only thing that calls back
//!   into the view.
//! - Watching can fail (missing directory, permissions, platform
//!   watch-descriptor limits). None of that may panic — manual ⌘R refresh
//!   has to keep working regardless — so every failure degrades to "watch
//!   less" rather than propagating an error.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{AsyncApp, Context, Task, WeakEntity};
use notify_debouncer_full::notify::event::{AccessKind, AccessMode, EventKind};
use notify_debouncer_full::notify::{self, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{new_debouncer_opt, DebounceEventResult, Debouncer, NoCache};

/// The interval within which a burst of filesystem events collapses into a
/// single notification. A `git commit` or `git worktree add` touches many
/// files as one logical operation; without debouncing, each of those writes
/// would trigger its own refresh.
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(400);

/// Test-only switch: when `true`, `WtmApp::sync_watcher` starts no
/// [`RepoWatcher`], leaving the app in the same manual-reload-only mode a
/// failed watch produces.
#[cfg(test)]
pub(crate) static DISABLED_FOR_TESTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// What the watcher observed — allows the app to refresh a single dirty
/// worktree in O(1) instead of running a full N-worktree reload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// Working tree or index of one known worktree changed.
    WorktreeDirty(PathBuf),
    /// A ref, `HEAD`, or `packed-refs` changed.
    RefsChanged,
    /// Worktree metadata under `.git/worktrees/` or a linked `.git` pointer
    /// changed (worktree added, removed, locked, or pruned).
    WorktreesChanged,
    /// Multiple worktrees changed, an unclassified git-dir file changed, or
    /// the OS event queue overflowed — perform a full resync.
    FullResync,
}

/// What a [`RepoWatcher`] watches for one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchTarget {
    pub git_dir: PathBuf,
    pub main_root: PathBuf,
    /// Sorted `(registry_name, worktree_path)` pairs.
    pub worktrees: Vec<(String, PathBuf)>,
}

/// Canonicalized view of [`WatchTarget`] used by the watcher callback so
/// macOS FSEvents paths (`/private/var/...`) match worktree paths reliably,
/// while still reporting the app's original worktree `PathBuf` in
/// [`WatchEvent::WorktreeDirty`].
struct ResolvedTarget {
    orig_git_dir: PathBuf,
    canon_git_dir: PathBuf,
    orig_main_root: PathBuf,
    /// `(registry_name, canon_path, orig_path)` sorted longest-path-first so
    /// linked worktrees nested inside `main_root` (e.g. `.claude/worktrees/x`)
    /// match before `main_root`.
    worktrees: Vec<(String, PathBuf, PathBuf)>,
}

impl ResolvedTarget {
    fn from_target(target: &WatchTarget) -> Self {
        // `platform::canonicalize` drops the `\\?\` prefix on Windows, so these
        // paths compare equal to the ones notify reports.
        let canon = |p: &Path| wtm::platform::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let canon_git_dir = canon(&target.git_dir);
        let mut worktrees: Vec<(String, PathBuf, PathBuf)> = target
            .worktrees
            .iter()
            .map(|(name, path)| (name.clone(), canon(path), path.clone()))
            .collect();
        // Longest path first so nested worktrees win prefix matching over
        // their parent worktree.
        worktrees.sort_by(|a, b| {
            b.1.components()
                .count()
                .cmp(&a.1.components().count())
                .then_with(|| a.2.cmp(&b.2))
        });
        Self {
            orig_git_dir: target.git_dir.clone(),
            canon_git_dir,
            orig_main_root: target.main_root.clone(),
            worktrees,
        }
    }
}

/// Watches a repository's git directory and worktrees asynchronously,
/// invoking a callback on the gpui foreground whenever the repository changes.
///
/// Dropping a `RepoWatcher` cancels its foreground task, which drops the
/// owned debouncer, closes its channel sender, and lets any in-flight
/// `rx.recv()` exit cleanly.
pub struct RepoWatcher {
    task: Option<Task<()>>,
}

impl RepoWatcher {
    /// Start watching `target` on a background thread (never blocking the UI
    /// thread on FSEvents/inotify setup). Calls `on_event` on the foreground
    /// for each coalesced [`WatchEvent`], or `on_failed` if nothing could be
    /// watched at all.
    pub fn spawn<T: 'static>(
        target: WatchTarget,
        cx: &mut Context<T>,
        on_event: impl Fn(&mut T, WatchEvent, &mut Context<T>) + 'static,
        on_failed: impl FnOnce(&mut T, &mut Context<T>) + 'static,
    ) -> Self {
        let task = cx.spawn(async move |handle: WeakEntity<T>, cx: &mut AsyncApp| {
            let started = cx
                .background_spawn(async move { start_watching(&target) })
                .await;

            let Some((_debouncer, mut rx)) = started else {
                let _ = handle.update(cx, |view, cx| on_failed(view, cx));
                return;
            };

            // Keep `_debouncer` alive for as long as this task runs. When the
            // task is cancelled/dropped, `_debouncer` drops with it, closing
            // the channel sender and waking any background `rx.recv()`.
            loop {
                let (item, returned_rx) = cx
                    .background_spawn(async move {
                        let item = rx.recv();
                        (item, rx)
                    })
                    .await;
                rx = returned_rx;

                let Ok(first) = item else {
                    break;
                };

                let event = drain_pending(first, &rx);
                if handle
                    .update(cx, |view, cx| on_event(view, event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        Self { task: Some(task) }
    }
}

impl Drop for RepoWatcher {
    fn drop(&mut self) {
        self.task = None;
    }
}

/// Wire up the zero-crawl debounced watch (`NoCache`) and start forwarding
/// classified [`WatchEvent`]s on the returned channel. Returns `None` when
/// the debouncer itself couldn't be created, or when not a single path ended
/// up watched.
fn start_watching(
    target: &WatchTarget,
) -> Option<(
    Debouncer<RecommendedWatcher, NoCache>,
    mpsc::Receiver<WatchEvent>,
)> {
    let (tx, rx) = mpsc::channel();
    let resolved = ResolvedTarget::from_target(target);

    let mut debouncer: Debouncer<RecommendedWatcher, NoCache> = new_debouncer_opt(
        DEBOUNCE_WINDOW,
        None,
        move |result: DebounceEventResult| {
            let event = match &result {
                Ok(events) => classify_events(events.iter().map(|e| &e.event), &resolved),
                // A watch error (e.g. the OS event queue overflowed) means
                // events may have been missed; resync everything.
                Err(_) => Some(WatchEvent::FullResync),
            };
            if let Some(event) = event {
                let _ = tx.send(event);
            }
        },
        NoCache,
        notify::Config::default(),
    )
    .ok()?;

    let mut watched_anything =
        watch_path(&mut debouncer, &target.git_dir, RecursiveMode::Recursive);
    for (_, worktree) in &target.worktrees {
        watched_anything |= watch_worktree(&mut debouncer, &target.git_dir, worktree);
    }

    watched_anything.then_some((debouncer, rx))
}

/// Drain any events already queued behind `first`, merging them into a single
/// [`WatchEvent`] so a burst of debounced batches collapses into one refresh.
fn drain_pending(mut event: WatchEvent, rx: &mpsc::Receiver<WatchEvent>) -> WatchEvent {
    while let Ok(next) = rx.try_recv() {
        event = merge_watch_events(event, next);
    }
    event
}

/// Combine two [`WatchEvent`]s into the narrowest event that covers both.
pub(crate) fn merge_watch_events(a: WatchEvent, b: WatchEvent) -> WatchEvent {
    match (a, b) {
        (WatchEvent::WorktreeDirty(p1), WatchEvent::WorktreeDirty(p2)) if p1 == p2 => {
            WatchEvent::WorktreeDirty(p1)
        }
        (WatchEvent::RefsChanged, WatchEvent::RefsChanged) => WatchEvent::RefsChanged,
        (WatchEvent::WorktreesChanged, WatchEvent::WorktreesChanged) => {
            WatchEvent::WorktreesChanged
        }
        _ => WatchEvent::FullResync,
    }
}

/// Watch one worktree's root directory non-recursively, plus its own `.git`
/// entry (a file for a linked worktree, a directory for the main one).
fn watch_worktree(
    debouncer: &mut Debouncer<RecommendedWatcher, NoCache>,
    git_dir: &Path,
    root: &Path,
) -> bool {
    let mut watched = watch_path(debouncer, root, RecursiveMode::NonRecursive);

    let dot_git = root.join(".git");
    if dot_git.as_path() != git_dir && dot_git.exists() {
        watched |= watch_path(debouncer, &dot_git, RecursiveMode::NonRecursive);
    }

    watched
}

/// Attempt to watch one path, degrading to `false` instead of propagating an
/// error.
fn watch_path(
    debouncer: &mut Debouncer<RecommendedWatcher, NoCache>,
    path: &Path,
    mode: RecursiveMode,
) -> bool {
    match debouncer.watch(path, mode) {
        Ok(()) => true,
        Err(err) => {
            eprintln!("wtm: could not watch {}: {err}", path.display());
            false
        }
    }
}

/// Whether a `notify::EventKind` represents an actual filesystem mutation (or
/// imprecise backend fallback) rather than a read-only open/read/close.
///
/// Linux `inotify` emits `EventKind::Access(AccessKind::Open(_))` and
/// `EventKind::Access(AccessKind::Close(AccessMode::Read))` whenever any
/// process — including `notify` itself walking subdirectories to add recursive
/// watches, or `wtm-gui` opening a `git2::Repository` — reads a watched path.
/// Dropping non-mutating access events prevents spurious `RefsChanged`/
/// `FullResync` refreshes on Linux.
fn is_mutating_event_kind(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Any
            | EventKind::Create(_)
            | EventKind::Modify(_)
            | EventKind::Remove(_)
            | EventKind::Access(AccessKind::Close(AccessMode::Write))
    )
}

/// Classify and merge a batch of `notify::Event`s into at most one
/// [`WatchEvent`]. Pure so Linux `inotify` access-event filtering is directly
/// unit-testable on every OS.
fn classify_events<'a>(
    events: impl IntoIterator<Item = &'a notify::Event>,
    target: &ResolvedTarget,
) -> Option<WatchEvent> {
    let mut merged: Option<WatchEvent> = None;
    for ev in events {
        if ev.need_rescan() {
            return Some(WatchEvent::FullResync);
        }
        if !is_mutating_event_kind(ev.kind) {
            continue;
        }
        for path in &ev.paths {
            if let Some(classified) = classify_change_resolved(path, target) {
                merged = Some(match merged {
                    None => classified,
                    Some(prev) => merge_watch_events(prev, classified),
                });
            }
        }
    }
    merged
}

/// Classify a filesystem path against a [`WatchTarget`]. Pure helper for unit
/// tests and [`classify_change_resolved`].
#[cfg(test)]
fn classify_change(path: &Path, target: &WatchTarget) -> Option<WatchEvent> {
    let resolved = ResolvedTarget::from_target(target);
    classify_change_resolved(path, &resolved)
}

fn classify_change_resolved(path: &Path, target: &ResolvedTarget) -> Option<WatchEvent> {
    if is_lock_file(path) {
        return None;
    }

    if let Some(rel) = path
        .strip_prefix(&target.canon_git_dir)
        .ok()
        .or_else(|| path.strip_prefix(&target.orig_git_dir).ok())
    {
        return classify_git_dir_rel(rel, target);
    }

    // Fallback noise filter for relative or non-canonicalized paths under `.git`.
    if !is_relevant_change(path) {
        return None;
    }

    // Match against known worktrees (longest prefix first so nested worktrees
    // take precedence over their parent worktree).
    for (_, canon_wt, orig_wt) in &target.worktrees {
        if let Some(rel) = path
            .strip_prefix(canon_wt)
            .ok()
            .or_else(|| path.strip_prefix(orig_wt).ok())
        {
            if rel == Path::new(".git") {
                return Some(WatchEvent::WorktreesChanged);
            }
            return Some(WatchEvent::WorktreeDirty(orig_wt.clone()));
        }
    }

    Some(WatchEvent::FullResync)
}

fn classify_git_dir_rel(rel: &Path, target: &ResolvedTarget) -> Option<WatchEvent> {
    let mut comps = rel.components().filter_map(|c| c.as_os_str().to_str());
    let first = comps.next()?;
    match first {
        "objects" | "logs" => None,
        "index" => Some(WatchEvent::WorktreeDirty(target.orig_main_root.clone())),
        "refs" | "packed-refs" | "HEAD" | "FETCH_HEAD" | "ORIG_HEAD" | "MERGE_HEAD"
        | "REBASE_HEAD" | "CHERRY_PICK_HEAD" => Some(WatchEvent::RefsChanged),
        "worktrees" => {
            let Some(wt_name) = comps.next() else {
                return Some(WatchEvent::WorktreesChanged);
            };
            match comps.next() {
                Some("index") => {
                    if let Some((_, _, orig_wt)) =
                        target.worktrees.iter().find(|(name, _, _)| name == wt_name)
                    {
                        Some(WatchEvent::WorktreeDirty(orig_wt.clone()))
                    } else {
                        Some(WatchEvent::WorktreesChanged)
                    }
                }
                Some("HEAD") => Some(WatchEvent::RefsChanged),
                Some("logs") => None,
                _ => Some(WatchEvent::WorktreesChanged),
            }
        }
        _ => Some(WatchEvent::FullResync),
    }
}

fn is_lock_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".lock"))
}

/// Whether a changed path is signal the app should react to, as opposed to
/// `.git/objects/**`, `.git/logs/**`, or `.lock` noise.
fn is_relevant_change(path: &Path) -> bool {
    if is_lock_file(path) {
        return false;
    }

    let mut components = path.components().filter_map(|c| c.as_os_str().to_str());
    let mut prev = components.next();
    for curr in components {
        if prev == Some(".git") && (curr == "objects" || curr == "logs") {
            return false;
        }
        prev = Some(curr);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::mpsc::RecvTimeoutError;

    // -- is_relevant_change: pure, no filesystem or watching involved --

    #[test]
    fn accepts_a_ref_update() {
        assert!(is_relevant_change(Path::new("refs/heads/main")));
        assert!(is_relevant_change(Path::new(
            "/repo/.git/refs/heads/feature"
        )));
    }

    #[test]
    fn accepts_head_and_worktrees_dir() {
        assert!(is_relevant_change(Path::new("/repo/.git/HEAD")));
        assert!(is_relevant_change(Path::new(
            "/repo/.git/worktrees/feature/HEAD"
        )));
        assert!(is_relevant_change(Path::new("/repo/.git/index")));
    }

    #[test]
    fn rejects_object_database_writes() {
        assert!(!is_relevant_change(Path::new(
            "/repo/.git/objects/ab/cdef0123456789"
        )));
    }

    #[test]
    fn rejects_lock_files() {
        assert!(!is_relevant_change(Path::new("/repo/.git/index.lock")));
        assert!(!is_relevant_change(Path::new("index.lock")));
        assert!(!is_relevant_change(Path::new(
            "/repo/.git/refs/heads/main.lock"
        )));
    }

    #[test]
    fn rejects_reflog_writes() {
        assert!(!is_relevant_change(Path::new("/repo/.git/logs/HEAD")));
        assert!(!is_relevant_change(Path::new(
            "/repo/.git/logs/refs/heads/main"
        )));
    }

    // -- classify_change & merge_watch_events --

    fn sample_target() -> WatchTarget {
        WatchTarget {
            git_dir: PathBuf::from("/repo/.git"),
            main_root: PathBuf::from("/repo"),
            worktrees: vec![
                ("main".to_string(), PathBuf::from("/repo")),
                ("feat".to_string(), PathBuf::from("/wts/feat")),
                (
                    "nested".to_string(),
                    PathBuf::from("/repo/.claude/worktrees/nested"),
                ),
            ],
        }
    }

    #[test]
    fn classifies_index_and_worktree_edits_as_targeted_dirty() {
        let target = sample_target();
        assert_eq!(
            classify_change(Path::new("/repo/.git/index"), &target),
            Some(WatchEvent::WorktreeDirty(PathBuf::from("/repo")))
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/worktrees/feat/index"), &target),
            Some(WatchEvent::WorktreeDirty(PathBuf::from("/wts/feat")))
        );
        assert_eq!(
            classify_change(Path::new("/wts/feat/README.md"), &target),
            Some(WatchEvent::WorktreeDirty(PathBuf::from("/wts/feat")))
        );
        // Nested worktree wins over main_root.
        assert_eq!(
            classify_change(Path::new("/repo/.claude/worktrees/nested/file.rs"), &target),
            Some(WatchEvent::WorktreeDirty(PathBuf::from(
                "/repo/.claude/worktrees/nested"
            )))
        );
    }

    #[test]
    fn classifies_refs_worktrees_and_noise() {
        let target = sample_target();
        assert_eq!(
            classify_change(Path::new("/repo/.git/refs/heads/main"), &target),
            Some(WatchEvent::RefsChanged)
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/HEAD"), &target),
            Some(WatchEvent::RefsChanged)
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/worktrees/feat/HEAD"), &target),
            Some(WatchEvent::RefsChanged)
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/worktrees/new-wt/gitdir"), &target),
            Some(WatchEvent::WorktreesChanged)
        );
        assert_eq!(
            classify_change(Path::new("/wts/feat/.git"), &target),
            Some(WatchEvent::WorktreesChanged)
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/objects/ab/1234"), &target),
            None
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/logs/HEAD"), &target),
            None
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/worktrees/feat/logs/HEAD"), &target),
            None
        );
        assert_eq!(
            classify_change(Path::new("/repo/.git/index.lock"), &target),
            None
        );
    }

    #[test]
    fn merge_watch_events_preserves_single_worktree_and_escalates_mixed() {
        let a = PathBuf::from("/wts/a");
        let b = PathBuf::from("/wts/b");
        assert_eq!(
            merge_watch_events(
                WatchEvent::WorktreeDirty(a.clone()),
                WatchEvent::WorktreeDirty(a.clone())
            ),
            WatchEvent::WorktreeDirty(a.clone())
        );
        assert_eq!(
            merge_watch_events(
                WatchEvent::WorktreeDirty(a.clone()),
                WatchEvent::WorktreeDirty(b)
            ),
            WatchEvent::FullResync
        );
        assert_eq!(
            merge_watch_events(WatchEvent::WorktreeDirty(a), WatchEvent::RefsChanged),
            WatchEvent::FullResync
        );
        assert_eq!(
            merge_watch_events(WatchEvent::RefsChanged, WatchEvent::RefsChanged),
            WatchEvent::RefsChanged
        );
    }

    // -- drain_pending: pure channel logic, no watching involved --

    #[test]
    fn drain_pending_collapses_queued_notifications() {
        let (tx, rx) = mpsc::channel();
        let p = PathBuf::from("/wts/feat");
        tx.send(WatchEvent::WorktreeDirty(p.clone())).unwrap();
        tx.send(WatchEvent::WorktreeDirty(p.clone())).unwrap();
        tx.send(WatchEvent::WorktreeDirty(p.clone())).unwrap();

        let first = rx.try_recv().unwrap();
        let merged = drain_pending(first, &rx);
        assert_eq!(merged, WatchEvent::WorktreeDirty(p));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    // -- start_watching: real files, real notify/notify-debouncer-full with NoCache --

    /// macOS FSEvents can deliver recent setup events (directory creation /
    /// `.git` file writes performed just before `start_watching`) once the
    /// first debounce window elapses. Wait out two debounce windows and drain
    /// any startup noise before performing the mutation under test.
    fn drain_startup_events(rx: &mpsc::Receiver<WatchEvent>) {
        std::thread::sleep(DEBOUNCE_WINDOW * 2);
        while rx.try_recv().is_ok() {}
    }

    fn wait_for_event(
        rx: &mpsc::Receiver<WatchEvent>,
        expected: &WatchEvent,
        timeout: Duration,
    ) -> Result<(), Vec<WatchEvent>> {
        let deadline = std::time::Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err(seen);
            };
            if remaining.is_zero() {
                return Err(seen);
            }
            match rx.recv_timeout(remaining) {
                Ok(ev) if &ev == expected => return Ok(()),
                Ok(ev) => seen.push(ev),
                Err(_) => return Err(seen),
            }
        }
    }

    #[test]
    fn watching_git_dir_reports_a_relevant_change() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git_dir = tmp.path().join(".git");
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        fs::create_dir_all(git_dir.join("objects")).unwrap();

        let target = WatchTarget {
            git_dir: git_dir.clone(),
            main_root: tmp.path().to_path_buf(),
            worktrees: Vec::new(),
        };
        let (_debouncer, rx) = start_watching(&target).expect("watch should succeed");
        drain_startup_events(&rx);

        fs::write(git_dir.join("refs/heads/main"), b"deadbeef\n").unwrap();

        wait_for_event(&rx, &WatchEvent::RefsChanged, Duration::from_secs(5))
            .expect("a relevant change under refs/ should produce RefsChanged");
    }

    #[test]
    fn ignores_read_only_inotify_access_events_while_keeping_mutations() {
        use notify_debouncer_full::notify::event::{CreateKind, DataChange, ModifyKind};
        use notify_debouncer_full::notify::Event;

        let target = sample_target();
        let resolved = ResolvedTarget::from_target(&target);

        // Reproduce Linux inotify: walking `.git/refs` emits Open + Close(Read)
        // in the same debounce window as a real write inside `/wts/feat`.
        let events = [
            Event::new(EventKind::Access(AccessKind::Open(AccessMode::Any)))
                .add_path(PathBuf::from("/repo/.git/refs")),
            Event::new(EventKind::Access(AccessKind::Close(AccessMode::Read)))
                .add_path(PathBuf::from("/repo/.git/refs/heads")),
            Event::new(EventKind::Create(CreateKind::File))
                .add_path(PathBuf::from("/wts/feat/touched.txt")),
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .add_path(PathBuf::from("/wts/feat/touched.txt")),
            Event::new(EventKind::Access(AccessKind::Close(AccessMode::Write)))
                .add_path(PathBuf::from("/wts/feat/touched.txt")),
        ];

        assert_eq!(
            classify_events(events.iter(), &resolved),
            Some(WatchEvent::WorktreeDirty(PathBuf::from("/wts/feat")))
        );

        // A rescan flag must still escalate to FullResync even with EventKind::Other.
        let rescan = [Event::new(EventKind::Other)
            .set_flag(notify_debouncer_full::notify::event::Flag::Rescan)];
        assert_eq!(
            classify_events(rescan.iter(), &resolved),
            Some(WatchEvent::FullResync)
        );
    }

    #[test]
    fn watching_worktree_reports_targeted_dirty_event() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        let git_dir = main.join(".git");
        let wt = tmp.path().join("feat");
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), b"gitdir: ../main/.git/worktrees/feat\n").unwrap();

        let target = WatchTarget {
            git_dir,
            main_root: main.clone(),
            worktrees: vec![("main".to_string(), main), ("feat".to_string(), wt.clone())],
        };
        let (_debouncer, rx) = start_watching(&target).expect("watch should succeed");
        drain_startup_events(&rx);

        fs::write(wt.join("touched.txt"), b"hello\n").unwrap();

        let expected = WatchEvent::WorktreeDirty(wt);
        wait_for_event(&rx, &expected, Duration::from_secs(5))
            .unwrap_or_else(|seen| panic!("expected {expected:?}, received {seen:?}"));
    }

    #[test]
    fn watching_git_dir_ignores_object_writes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git_dir = tmp.path().join(".git");
        fs::create_dir_all(git_dir.join("objects/ab")).unwrap();

        let target = WatchTarget {
            git_dir: git_dir.clone(),
            main_root: tmp.path().to_path_buf(),
            worktrees: Vec::new(),
        };
        let (_debouncer, rx) = start_watching(&target).expect("watch should succeed");
        drain_startup_events(&rx);

        fs::write(git_dir.join("objects/ab/cdef0123456789"), b"blob").unwrap();

        let result = rx.recv_timeout(Duration::from_millis(1500));
        assert_eq!(result, Err(RecvTimeoutError::Timeout));
    }

    #[test]
    fn missing_directory_degrades_to_none_instead_of_failing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist").join(".git");
        let target = WatchTarget {
            git_dir: missing,
            main_root: tmp.path().join("does-not-exist"),
            worktrees: Vec::new(),
        };

        assert!(start_watching(&target).is_none());
    }
}
