//! Headless integration tests for the whole app, driven through gpui's
//! `test-support` harness (`TestAppContext`/`#[gpui::test]`).
//!
//! Declared as a child of `app` (`app/mod.rs`'s `#[cfg(test)] mod
//! integration_tests;`) rather than a top-level `tests/` crate, so it can
//! see `WtmApp`'s private fields (`rows`, `selected`, `dialog`, …) directly
//! and drive its real `pub(super)`/`pub(crate)` handler methods instead of
//! reconstructing state from rendered output.
//!
//! Opening a repository always starts a real filesystem watcher
//! (`WtmApp::apply_rows` -> `sync_watcher`), whose consumer task blocks on
//! `rx.recv()` forever under `TestDispatcher`'s single-threaded,
//! cooperative model — hanging `run_until_parked`. Every test here calls
//! `disable_watcher_for_tests()` before opening a window.
//!
//! `run_until_parked` drains everything currently ready, including a
//! completed action's own follow-up `reload` — whose with-status pass
//! clears a non-error status message the instant it lands. Asserting on
//! such a status after a full `run_until_parked` races that reload and
//! loses. `run_until` (below) stops the instant a predicate is satisfied
//! instead, before the follow-up reload gets a chance to run.

use std::time::Duration;

use gpui::{TestAppContext, VisualTestContext};
use tempfile::TempDir;

use super::*;

mod create_form;
mod editor_and_panes;

// ---------------------------------------------------------------------
// Fixture plumbing
// ---------------------------------------------------------------------

/// RAII guard: sets `WTM_CONFIG_DIR` under `crate::prefs::ENV_LOCK`,
/// restores it (and `WTM_SSH`, which [`Fixture::fake_ssh`] sets) on drop.
/// See this module's doc comment on why the lock is shared with `prefs`'s
/// own tests rather than a second, independent one.
struct EnvGuard {
    previous: Option<std::ffi::OsString>,
    previous_ssh: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn set(dir: &Path) -> Self {
        let lock = prefs::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("WTM_CONFIG_DIR");
        let previous_ssh = std::env::var_os("WTM_SSH");
        std::env::set_var("WTM_CONFIG_DIR", dir);
        // Opening Settings must not reach the network from a test.
        std::env::set_var("WTM_NO_UPDATE_CHECK", "1");
        EnvGuard {
            previous,
            previous_ssh,
            _lock: lock,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in [
            ("WTM_CONFIG_DIR", &self.previous),
            ("WTM_SSH", &self.previous_ssh),
        ] {
            match previous {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Run a fixture-setup git command hermetically (fixed identity, no
/// signing, no host global config), panicking on failure. Mirrors the `git`
/// test helper `crate::data`'s own tests already use for the same purpose.
pub(super) fn git(dir: &Path, args: &[&str]) -> String {
    let out = wtm::platform::command("git")
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "wtm-gui test")
        .env("GIT_AUTHOR_EMAIL", "wtm-gui@example.invalid")
        .env("GIT_COMMITTER_NAME", "wtm-gui test")
        .env("GIT_COMMITTER_EMAIL", "wtm-gui@example.invalid")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Run a fixture-setup git command with an explicit author/committer date,
/// otherwise identical to `git` above. Used only where a test needs a
/// *known, controlled* commit time (`worktree_activity`/`Recent`-sort
/// tests) — an ordinary commit's real wall-clock time is fine everywhere
/// else, but two commits made microseconds apart in a fast test run can
/// land in the same second, which would make an ordering assertion flaky.
fn git_with_date(dir: &Path, args: &[&str], epoch_secs: i64) -> String {
    let date = format!("{epoch_secs} +0000");
    let out = wtm::platform::command("git")
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "wtm-gui test")
        .env("GIT_AUTHOR_EMAIL", "wtm-gui@example.invalid")
        .env("GIT_COMMITTER_NAME", "wtm-gui test")
        .env("GIT_COMMITTER_EMAIL", "wtm-gui@example.invalid")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A real, throwaway git repository plus an isolated `WTM_CONFIG_DIR`, torn
/// down together when dropped. Never touches a developer's real
/// repositories or `~/.config/wtm` — see this module's doc comment.
///
/// Baseline layout, built once by [`Fixture::new`]:
/// - `main`, one seed commit.
/// - `develop`, a second local branch advanced one commit *beyond* `main`
///   via a scratch worktree that is then removed — so it is a real,
///   resolvable, distinct base for the create dialog's base-ref picker,
///   without ever being checked out anywhere lasting.
/// - a fake remote-tracking `refs/remotes/origin/main` (same trick
///   `crate::data`'s own `list_refs_end_to_end_against_a_real_repo` test
///   uses — no real remote is needed to exercise that code path).
/// - one linked worktree on branch `feature-x`, with an uncommitted,
///   untracked file (dirty).
///
/// [`Fixture::add_worktree`] grows additional linked worktrees (each new,
/// without commits of its own) for tests that need more than this baseline.
pub(super) struct Fixture {
    _tmp: TempDir,
    _env: EnvGuard,
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        // Canonicalize up front so every derived path compares equal on
        // macOS (/tmp vs /private/tmp) — same reasoning as the root crate's
        // `tests/common/mod.rs`.
        let base = wtm::platform::canonicalize(tmp.path()).expect("canonicalize tempdir");
        let wtm_config = base.join("wtm-config");
        std::fs::create_dir_all(&wtm_config).expect("create wtm-config dir");
        let env = EnvGuard::set(&wtm_config);

        let root = base.join("repo");
        std::fs::create_dir_all(&root).expect("create repo dir");
        git(&root, &["init", "-b", "main"]);
        std::fs::write(root.join("README.md"), "seed\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-m", "seed"]);

        let fx = Fixture {
            _tmp: tmp,
            _env: env,
            base,
            root,
        };

        git(&fx.root, &["branch", "develop"]);
        fx.advance_branch("develop", "develop.txt", "develop work\n");
        git(
            &fx.root,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );

        let feature_x = fx.add_worktree("feature-x");
        fx.write_untracked(&feature_x, "scratch.txt", "uncommitted\n");

        fx
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// Where [`add_worktree`](Self::add_worktree) puts a worktree for
    /// `branch` — usable even after the directory has been deleted (e.g. to
    /// simulate a `rm -rf`'d worktree), unlike a path recovered via
    /// `canonicalize`.
    pub(super) fn worktree_path(&self, branch: &str) -> PathBuf {
        self.base.join("repo-worktrees").join(branch)
    }

    /// Add a linked worktree on a brand new branch, from `main`'s current
    /// tip, clean until the caller writes something into it.
    pub(super) fn add_worktree(&self, branch: &str) -> PathBuf {
        let path = self.worktree_path(branch);
        git(
            &self.root,
            &["worktree", "add", path.to_str().unwrap(), "-b", branch],
        );
        path
    }

    /// [`Self::add_worktree`] with a commit of its own that is merged into
    /// `main`, so that Prune offers it.
    pub(super) fn add_merged_worktree(&self, branch: &str) -> PathBuf {
        let path = self.add_worktree(branch);
        std::fs::write(path.join(format!("{branch}.txt")), "done\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-m", branch]);
        git(&self.root, &["merge", "--no-ff", "-m", "merge", branch]);
        git(
            &self.root,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        path
    }

    /// Advance `branch` by one commit without leaving a lasting worktree on
    /// it: a scratch worktree is created, committed into, then removed —
    /// `branch` survives as a plain, unattached local branch with a tip
    /// distinct from `main`'s. Returns the new tip's full sha.
    fn advance_branch(&self, branch: &str, filename: &str, contents: &str) {
        let scratch = self.base.join(format!("scratch-{branch}"));
        git(
            &self.root,
            &["worktree", "add", scratch.to_str().unwrap(), branch],
        );
        std::fs::write(scratch.join(filename), contents).unwrap();
        git(&scratch, &["add", "."]);
        git(&scratch, &["commit", "-m", &format!("advance {branch}")]);
        git(
            &self.root,
            &["worktree", "remove", "--force", scratch.to_str().unwrap()],
        );
    }

    pub(super) fn write_untracked(&self, dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).expect("write untracked file");
    }

    /// Add a linked worktree on a new branch whose one commit (beyond the
    /// shared tip every fresh worktree otherwise starts at) is stamped at
    /// `epoch_secs` via [`git_with_date`] — for `Recent`-sort tests, which
    /// need a *known* ordering of commit times, not just "whichever commit
    /// happened to run first." Clean until the caller writes something
    /// else into it.
    fn add_worktree_with_commit_at(&self, branch: &str, epoch_secs: i64) -> PathBuf {
        let path = self.worktree_path(branch);
        git(
            &self.root,
            &["worktree", "add", path.to_str().unwrap(), "-b", branch],
        );
        std::fs::write(path.join(format!("{branch}.txt")), "content\n").unwrap();
        git(&path, &["add", "."]);
        git_with_date(
            &path,
            &["commit", "-m", &format!("advance {branch}")],
            epoch_secs,
        );
        path
    }

    pub(super) fn branch_exists(&self, name: &str) -> bool {
        !git(&self.root, &["branch", "--list", name]).is_empty()
    }

    /// The library's own worktree listing (not the app's `rows`) — for
    /// asserting against the real repository, independent of anything the
    /// app might have gotten wrong.
    fn list_worktrees(&self) -> Vec<WorktreeInfo> {
        let ctx = wtm::repo::discover(Some(&self.root)).expect("discover repo");
        wtm::worktree::list(
            &ctx,
            &wtm::worktree::ListOptions {
                with_status: true,
                base: None,
            },
        )
        .expect("list worktrees")
    }

    /// Open this fixture's repository the same way `main.rs`/the sidebar
    /// does.
    pub(super) fn open(&self) -> OpenRepo {
        data::open_repo(&self.root).expect("open fixture repo")
    }

    /// Build a second, independent repository under this fixture's own
    /// scratch space — for the Add Repository flow, which needs more than
    /// one repository to exist. Deliberately does not touch
    /// `WTM_CONFIG_DIR` itself: the owning `Fixture` already holds that for
    /// the whole test, and `EnvGuard::set`'s lock is not reentrant.
    pub(super) fn sibling_repo(&self, name: &str) -> PathBuf {
        let root = self.base.join(name);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-b", "main"]);
        std::fs::write(root.join("README.md"), "seed\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-m", "seed"]);
        root
    }

    /// A plain directory that is not a git repository at all.
    pub(super) fn non_repo_dir(&self, name: &str) -> PathBuf {
        let dir = self.base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Point `$WTM_SSH` at a new script running `body`. `ssh` pipes the
    /// remote script on stdin, so [`LOCAL_SSH`] makes this fixture's scratch
    /// space the "host". `_env` restores the variable; its lock is already
    /// held and not reentrant.
    pub(super) fn fake_ssh(&self, body: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // A fresh file per call, never one a finished scan just executed.
        static SCRIPTS: AtomicUsize = AtomicUsize::new(0);
        let path = self.base.join(format!(
            "fake-ssh-{}",
            SCRIPTS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake ssh");
        #[cfg(unix)]
        let path = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make fake ssh executable");
            path
        };
        // Windows cannot run a `#!` script, so a `.cmd` wrapper hands the same
        // file to the POSIX `sh` that `wtm` uses for setup commands.
        #[cfg(windows)]
        let path = {
            let sh = wtm::platform::shell().get_program().to_os_string();
            let wrapper = path.with_extension("cmd");
            std::fs::write(
                &wrapper,
                format!(
                    "@\"{}\" \"{}\" %*\r\n",
                    sh.to_string_lossy(),
                    path.display()
                ),
            )
            .expect("write fake ssh wrapper");
            wrapper
        };
        std::env::set_var("WTM_SSH", &path);
        path
    }

    /// A saved-host value whose only root is this fixture's scratch space,
    /// never the real home directory.
    pub(super) fn host(&self) -> Host {
        Host::new(
            "box",
            "box-alias",
            vec![self.base.to_string_lossy().into_owned()],
        )
        .expect("valid host")
    }
}

/// [`open_app_with_prefs`] with `Prefs::default()` — every test that
/// doesn't care what preferences the app starts with (nearly all of them)
/// uses this instead.
pub(super) fn open_app(
    cx: &mut TestAppContext,
    initial: Option<OpenRepo>,
) -> (Entity<WtmApp>, &mut VisualTestContext) {
    open_app_with_prefs(cx, initial, Prefs::default())
}

/// Bind the app's real keymap (the same `key_bindings!` table `main.rs`
/// installs) and open a window on `initial` with `prefs` as the starting
/// preferences, running the harness to a parked state the same way the
/// real window's first paint would settle. Shadowing the returned `cx` at
/// the call site (`let (view, cx) = open_app_with_prefs(cx, ...)`) is the
/// standard gpui pattern — see `TestAppContext::add_window_view`'s own doc
/// comment.
fn open_app_with_prefs(
    cx: &mut TestAppContext,
    initial: Option<OpenRepo>,
    prefs: Prefs,
) -> (Entity<WtmApp>, &mut VisualTestContext) {
    disable_watcher_for_tests();
    cx.update(|cx| {
        theme::init(cx);
        cx.bind_keys(crate::registered_key_bindings());
    });
    let (view, cx) = cx.add_window_view(|window, cx| WtmApp::new(initial, prefs, window, cx));
    // Mirrors `main.rs`'s own `window.activate_window()` call, made right
    // after opening the real window. Without it, gpui's window-level
    // `window_active` flag stays false for the lifetime of the test, and
    // `Window::draw` unconditionally reports an *empty* current-focus path
    // to every `cx.on_focus`/`cx.on_blur` listener whenever the window
    // isn't active (see `window.rs`'s frame-diffing in `draw`) — regardless
    // of what `window.focus(..)` actually set. `CreateState`'s base-ref
    // picker (`open_base_picker`/`close_base_picker`) is wired entirely
    // through such a listener, so without this call it would never open in
    // a test no matter how focus is driven, while working perfectly for a
    // real user, whose window is always active by the time they can click
    // anything. This is a test-harness gap, not an app bug: verified by
    // reading gpui 0.2.2's own `Window::draw` (the `window_active` gate)
    // and confirming `main.rs` already performs the equivalent activation
    // at real startup, before any user interaction is possible.
    cx.update(|window, _| window.activate_window());
    // As if a screen reader were running. In debug builds gpui then panics on
    // two elements with the same id and on focus it cannot report, so every
    // test in this crate checks for those.
    cx.simulate_accessibility_activation();
    (view, cx)
}

/// Tick the dispatcher one ready task at a time until `predicate` holds on
/// `view`'s state, then stop — deliberately *not* `cx.run_until_parked()`,
/// which always drains everything currently ready. A `finish_prune_dialog`/
/// `finish_bulk_remove`-style handler sets a status message and then
/// immediately calls `WtmApp::reload` in the same synchronous step; a full
/// `run_until_parked` therefore also drains that reload's own with-status
/// pass, which — by design (see `WtmApp::apply_rows`) — clears a purely
/// informational (non-error) status the moment it lands, since nothing
/// stops it from being superseded by a normal refresh. Asserting on the
/// status text after a full `run_until_parked` races against, and reliably
/// loses to, the very refresh the operation itself triggers. This stops the
/// instant `predicate` is satisfied, before that follow-up reload gets a
/// chance to run. Panics (with a clear message, not a hang) if the
/// dispatcher fully parks without ever satisfying `predicate`.
pub(super) fn run_until<T: 'static>(
    cx: &mut VisualTestContext,
    view: &Entity<T>,
    mut predicate: impl FnMut(&T) -> bool,
) {
    // Tick one task at a time so the predicate is checked between tasks
    // (a full drain would let the follow-up reload clear the status). When
    // the dispatcher parks it may only be waiting on a timer — the
    // drain-stream loop polls its channel every 16ms under `cfg(test)` — so
    // move the virtual clock to the next timer instead of failing; a state
    // that never arrives still fails with a message, not a hang.
    let executor = cx.executor().clone();
    let dispatcher = executor.dispatcher().as_test().unwrap();
    let mut nudges = 0;
    while !view.read_with(cx, |v, _| predicate(v)) {
        if !executor.tick() {
            nudges += 1;
            assert!(
                nudges < 100_000 && dispatcher.advance_clock_to_next_timer(),
                "dispatcher fully parked before the expected state was ever reached"
            );
        }
    }
}

/// See `crate::watcher::DISABLED_FOR_TESTS`'s doc comment: a real
/// `RepoWatcher` hangs `run_until_parked` forever inside
/// `TestAppContext`'s single-threaded dispatcher, and opening a repository
/// always starts one (`WtmApp::apply_rows` -> `sync_watcher`,
/// unconditionally). Every test in this module that opens a window must
/// call this first. Idempotent, so it is safe to call once per test with no
/// matching "re-enable" — no other test module ever constructs a `WtmApp`.
pub(super) fn disable_watcher_for_tests() {
    crate::watcher::DISABLED_FOR_TESTS.store(true, std::sync::atomic::Ordering::Relaxed);
}

// ---------------------------------------------------------------------
// 1. Startup
// ---------------------------------------------------------------------

#[gpui::test]
fn startup_seeds_rows_synchronously_then_settles_status(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();

    disable_watcher_for_tests();
    cx.update(|cx| {
        theme::init(cx);
        cx.bind_keys(crate::registered_key_bindings());
    });
    // The lower-level `add_window` (unlike `add_window_view`) does not
    // itself run the executor, so reading state immediately afterward
    // really does inspect the state from before any background task has
    // ever had a chance to run — exactly the "the first render already has
    // rows" claim `WtmApp::seed_initial_rows` makes.
    let window = cx.add_window(|window, cx| WtmApp::new(Some(repo), Prefs::default(), window, cx));

    let seeded = window
        .update(cx, |app, _window, _cx| app.rows.len())
        .unwrap();
    assert_eq!(
        seeded, 2,
        "the synchronous seed must already list every worktree (main + feature-x)"
    );

    cx.run_until_parked();

    let view = window.root(cx).unwrap();
    view.read_with(cx, |app, _| {
        assert!(!app.loading, "loading must resolve to false");
        assert!(
            !app.awaiting_status,
            "the with-status pass must have landed"
        );
        assert_eq!(app.rows.len(), 2);
        assert!(app.rows.iter().any(|r| r.is_main));
        let feature = app
            .rows
            .iter()
            .find(|r| r.display_name() == "feature-x")
            .expect("feature-x row");
        assert!(
            feature.status.as_ref().unwrap().dirty,
            "feature-x has an uncommitted file"
        );
    });

    assert_eq!(fx.list_worktrees().len(), 2, "matches the real repository");
}

// ---------------------------------------------------------------------
// 2. Create worktree
// ---------------------------------------------------------------------

#[gpui::test]
fn create_worktree_via_shortcut_creates_on_disk_and_grows_rows(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let before = view.read_with(cx, |app, _| app.rows.len());

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    view.read_with(cx, |app, _| {
        assert!(
            matches!(app.dialog, Some(Dialog::Create(_))),
            "cmd-n opens the create dialog"
        );
    });

    cx.simulate_input("brand-new-feature");
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));

    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog should still be open, showing the progress phase");
        };
        let CreatePhase::Progress(progress) = &state.phase else {
            panic!("expected the progress phase after submitting");
        };
        match progress
            .outcome
            .as_ref()
            .expect("create should have finished")
        {
            Ok(_) => {}
            Err(e) => panic!("create failed: {e}"),
        }
    });

    let after = view.read_with(cx, |app, _| app.rows.len());
    assert_eq!(after, before + 1, "the row set must have grown by one");

    let path = fx.worktree_path("brand-new-feature");
    assert!(path.is_dir(), "the worktree must exist on disk");
    assert!(
        fx.list_worktrees()
            .iter()
            .any(|w| w.branch.as_deref() == Some("brand-new-feature")),
        "git's own registry must list it"
    );

    view.read_with(cx, |app, _| {
        let selected = app.selected.and_then(|ix| app.rows.get(ix));
        assert_eq!(
            selected.map(|r| r.display_name()),
            Some("brand-new-feature"),
            "the just-created worktree must end up selected"
        );
    });
}

// ---------------------------------------------------------------------
// 3. Create validation
// ---------------------------------------------------------------------

#[gpui::test]
fn create_rejects_branch_checked_out_elsewhere(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let before_rows = view.read_with(cx, |app, _| app.rows.len());
    let before_worktrees = fx.list_worktrees().len();

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let feature = state
            .branches
            .iter()
            .find(|b| b.name == "feature-x")
            .expect("the branch picker must list feature-x");
        assert!(
            feature.is_checked_out,
            "feature-x is checked out in the fixture's linked worktree"
        );
    });

    // Typed by hand rather than picked from the (disabled) row, so this
    // reaches the `BranchInUse` refusal the shared `wtm add` core enforces.
    cx.simulate_input("feature-x");
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));

    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog should still be open, showing the failure");
        };
        assert!(
            matches!(state.phase, CreatePhase::Form),
            "a refused create goes back to the form"
        );
        assert!(
            state.error.is_some(),
            "a branch already checked out elsewhere must be refused"
        );
    });

    assert_eq!(
        view.read_with(cx, |app, _| app.rows.len()),
        before_rows,
        "nothing must be added to the row set"
    );
    assert_eq!(
        fx.list_worktrees().len(),
        before_worktrees,
        "nothing must be created on disk"
    );
}

#[gpui::test]
fn stale_create_branch_list_does_not_fill_a_newer_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    let first_id = view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("create dialog must be open");
        };
        state.load_id
    });
    view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    view.update_in(cx, |app, _window, cx| {
        app.apply_create_branches(
            first_id,
            Ok(vec![data::BranchInfo {
                name: "stale-from-other-repo".into(),
                from_remote: None,
                is_checked_out: false,
                upstream_gone: false,
            }]),
            cx,
        );
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("create dialog must be open");
        };
        assert_ne!(state.load_id, first_id);
        assert!(
            !state
                .branches
                .iter()
                .any(|b| b.name == "stale-from-other-repo"),
            "a list_branches result from the previous dialog must not fill this one"
        );
    });
}

/// The same stale-guard as the test above, for `apply_create_refs` (the
/// Base field's picker) instead of `apply_create_branches` (the Branch
/// field's).
#[gpui::test]
fn stale_create_refs_list_does_not_fill_a_newer_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    let first_id = view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("create dialog must be open");
        };
        state.load_id
    });
    view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    view.update_in(cx, |app, _window, cx| {
        app.apply_create_refs(
            first_id,
            Ok(vec![data::RefInfo {
                name: "stale-ref-from-other-repo".into(),
                kind: data::RefKind::Local,
                subject: None,
                short_id: None,
            }]),
            cx,
        );
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("create dialog must be open");
        };
        assert_ne!(state.load_id, first_id);
        assert!(
            !state
                .base_refs
                .iter()
                .any(|r| r.name == "stale-ref-from-other-repo"),
            "a list_refs result from the previous dialog must not fill this one"
        );
    });
}

#[gpui::test]
fn picking_a_remote_only_branch_creates_from_that_tracking_ref(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let remote_sha = git(fx.root(), &["rev-parse", "develop"]);
    git(
        fx.root(),
        &["update-ref", "refs/remotes/origin/only-remote", &remote_sha],
    );
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let remote = state
            .branches
            .iter()
            .find(|b| b.name == "only-remote")
            .cloned()
            .expect("remote-only branch must be in the picker");
        assert_eq!(remote.from_remote.as_deref(), Some("origin/only-remote"));
        app.select_branch_in_create(remote.name, remote.from_remote, window, cx);
    });

    view.read_with(cx, |app, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must still be open");
        };
        assert_eq!(state.branch_input.read(cx).value(), "only-remote");
        assert_eq!(
            state.base_input.read(cx).value(),
            "origin/only-remote",
            "the base must be the tracking ref, not an empty/default field"
        );
    });

    view.update_in(cx, |app, window, cx| {
        app.submit_create_dialog(window, cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));

    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let CreatePhase::Progress(progress) = &state.phase else {
            panic!("expected the progress phase");
        };
        progress
            .outcome
            .as_ref()
            .expect("create should have finished")
            .as_ref()
            .expect("create from a remote-only picker row must succeed");
    });

    let new_path = fx.worktree_path("only-remote");
    assert!(new_path.is_dir());
    let tip = git(&new_path, &["rev-parse", "HEAD"]);
    assert_eq!(
        tip, remote_sha,
        "the worktree must be branched from origin/only-remote, not main"
    );
}

/// Picking a remote-only branch fills Base with its tracking ref (see the
/// test above) — picking a LOCAL branch right after must clear that back
/// out, or Base would silently keep pointing at the previous pick's remote
/// instead of the create dialog's own default.
#[gpui::test]
fn picking_a_local_branch_after_a_remote_one_clears_the_base_field(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let remote_sha = git(fx.root(), &["rev-parse", "develop"]);
    git(
        fx.root(),
        &["update-ref", "refs/remotes/origin/only-remote", &remote_sha],
    );
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let remote = state
            .branches
            .iter()
            .find(|b| b.name == "only-remote")
            .cloned()
            .expect("remote-only branch must be in the picker");
        app.select_branch_in_create(remote.name, remote.from_remote, window, cx);
    });
    view.read_with(cx, |app, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must still be open");
        };
        assert_eq!(
            state.base_input.read(cx).value(),
            "origin/only-remote",
            "setup: the remote pick must have filled Base first"
        );
    });

    view.update_in(cx, |app, window, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let local = state
            .branches
            .iter()
            .find(|b| b.name == "develop")
            .cloned()
            .expect("the local develop branch must be in the picker");
        assert!(local.from_remote.is_none(), "develop must be a LOCAL row");
        app.select_branch_in_create(local.name, local.from_remote, window, cx);
    });

    view.read_with(cx, |app, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must still be open");
        };
        assert_eq!(state.branch_input.read(cx).value(), "develop");
        assert_eq!(
            state.base_input.read(cx).value(),
            "",
            "a LOCAL pick must clear whatever the previous remote pick left in Base"
        );
    });
}

// ---------------------------------------------------------------------
// 4. Base ref picker
// ---------------------------------------------------------------------

#[gpui::test]
fn base_ref_picker_lists_filters_and_chosen_base_is_honored(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let develop_sha = git(fx.root(), &["rev-parse", "develop"]);
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    cx.simulate_input("from-develop");

    // Focusing the Base field is what opens its picker in the real app —
    // see `CreateState::new`'s `on_focus` subscription — so this is the
    // same trigger a click or Tab would use, not a shortcut around it.
    view.update_in(cx, |app, window, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let handle = state.base_input.focus_handle(cx);
        window.focus(&handle, cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        assert!(
            state.base_picker_open,
            "focusing the base field opens the picker"
        );
        assert!(
            state
                .base_refs
                .iter()
                .any(|r| r.name == "origin/main" && r.kind == data::RefKind::Default),
            "the picker must mark the remote branch new branches start from: {:?}",
            state.base_refs.iter().map(|r| &r.name).collect::<Vec<_>>()
        );
        assert!(state.base_refs.iter().any(|r| r.name == "develop"));
    });

    cx.simulate_input("develop");
    cx.simulate_keystrokes(&ui::keystroke("enter")); // picker open -> picks the sole highlighted match

    view.read_with(cx, |app, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        assert!(
            !state.base_picker_open,
            "choosing an entry closes the picker"
        );
        assert_eq!(
            state.base_input.read(cx).value(),
            "develop",
            "choosing an entry sets the base"
        );
    });

    cx.simulate_keystrokes(&ui::keystroke("enter")); // picker now closed -> submits the form
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));

    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let CreatePhase::Progress(progress) = &state.phase else {
            panic!("expected the progress phase");
        };
        progress
            .outcome
            .as_ref()
            .expect("create should have finished")
            .as_ref()
            .expect("create with an explicit base must succeed");
    });

    let new_path = fx.worktree_path("from-develop");
    assert!(new_path.is_dir());
    // `git worktree add -b <new> <base>` points the new branch directly at
    // `<base>`'s own commit -- it does not create a new commit on top, so
    // the new worktree's HEAD (not HEAD^, its *parent*) is what must match
    // the chosen base's tip.
    let tip = git(&new_path, &["rev-parse", "HEAD"]);
    assert_eq!(
        tip, develop_sha,
        "the worktree must be branched from the chosen base, not the default"
    );
}

// ---------------------------------------------------------------------
// 5. Remove
// ---------------------------------------------------------------------

#[gpui::test]
fn remove_deletes_clean_worktree_from_disk(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let clean_path = fx.add_worktree("clean-feature");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let info = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .find(|r| r.display_name() == "clean-feature")
            .cloned()
            .unwrap()
    });

    view.update_in(cx, |app, window, cx| {
        app.open_remove_dialog_for(info, window, cx)
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Remove(state)) = &app.dialog else {
            panic!("remove dialog must be open");
        };
        assert!(
            state.can_confirm(),
            "a clean, non-main worktree may be removed without force"
        );
    });

    view.update_in(cx, |app, _window, cx| app.confirm_remove_dialog(cx));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.dialog.is_none(), "the dialog closes on success");
    });
    assert!(!clean_path.exists(), "the directory must be gone from disk");
    assert!(
        !fx.list_worktrees()
            .iter()
            .any(|w| w.display_name() == "clean-feature"),
        "git's own worktree registry must not list it"
    );
    view.read_with(cx, |app, _| {
        assert!(
            !app.rows.iter().any(|r| r.display_name() == "clean-feature"),
            "the app's own row set must have dropped it too"
        );
    });
}

#[gpui::test]
fn remove_dirty_worktree_requires_force(cx: &mut TestAppContext) {
    let fx = Fixture::new(); // feature-x is dirty by construction
    let feature_path = fx.worktree_path("feature-x");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let info = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .find(|r| r.display_name() == "feature-x")
            .cloned()
            .unwrap()
    });
    assert!(info.status.as_ref().unwrap().dirty);

    view.update_in(cx, |app, window, cx| {
        app.open_remove_dialog_for(info, window, cx)
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Remove(state)) = &app.dialog else {
            panic!("remove dialog must be open");
        };
        assert!(
            !state.can_confirm(),
            "a dirty worktree must not confirm without force"
        );
    });

    // Confirming without force must be a no-op.
    view.update_in(cx, |app, _window, cx| app.confirm_remove_dialog(cx));
    cx.run_until_parked();
    assert!(feature_path.is_dir(), "must survive the guarded confirm");
    view.read_with(cx, |app, _| {
        assert!(
            matches!(app.dialog, Some(Dialog::Remove(_))),
            "the guarded confirm must be a no-op, not close the dialog"
        );
    });

    view.update_in(cx, |app, _window, cx| app.toggle_remove_force(cx));
    view.read_with(cx, |app, _| {
        let Some(Dialog::Remove(state)) = &app.dialog else {
            panic!("remove dialog must be open");
        };
        assert!(state.force);
        assert!(state.can_confirm(), "force unlocks a dirty worktree");
    });

    view.update_in(cx, |app, _window, cx| app.confirm_remove_dialog(cx));
    cx.run_until_parked();

    view.read_with(cx, |app, _| assert!(app.dialog.is_none()));
    assert!(
        !feature_path.exists(),
        "--force must remove the dirty worktree"
    );
}

// ---------------------------------------------------------------------
// 6. Prune
// ---------------------------------------------------------------------

#[gpui::test]
fn prune_computes_candidates_and_reports_removed_and_skipped_honestly(cx: &mut TestAppContext) {
    let fx = Fixture::new();

    let missing_path = fx.add_worktree("missing-branch");
    std::fs::remove_dir_all(&missing_path).unwrap();

    let merged_dirty_path = fx.add_merged_worktree("merged-dirty");
    fx.write_untracked(&merged_dirty_path, "wip.txt", "not committed\n");

    let merged_clean_path = fx.add_merged_worktree("merged-clean");

    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-shift-p"));
    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must be open");
        };
        let names: Vec<String> = state
            .candidates
            .iter()
            .map(|c| c.info.display_name().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["missing-branch"],
            "only missing/prunable shows before the merged/gone toggles"
        );
    });

    view.update_in(cx, |app, _window, cx| app.toggle_prune_merged(cx));
    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must be open");
        };
        let mut names: Vec<String> = state
            .candidates
            .iter()
            .map(|c| c.info.display_name().to_string())
            .collect();
        names.sort();
        // `feature-x` has no commits of its own (see `Fixture::new`): it is
        // new, not merged, and never offered.
        assert_eq!(
            names,
            vec!["merged-clean", "merged-dirty", "missing-branch"],
            "the merged toggle adds every merged candidate, and nothing new"
        );
    });

    view.update_in(cx, |app, _window, cx| app.confirm_prune_dialog(cx));
    // See `run_until`'s doc comment: `finish_prune_dialog` sets `status`
    // and then immediately reloads, whose own with-status pass would clear
    // a purely informational status again if this let it fully settle
    // first.
    run_until(cx, &view, |app: &WtmApp| app.status.is_some());

    view.read_with(cx, |app, _| {
        assert!(app.dialog.is_none());
        let status = app
            .status
            .as_ref()
            .expect("a status message must report the outcome");
        // Removed: `missing-branch` (always force-removed) and
        // `merged-clean`. Skipped (dirty, no force): `merged-dirty`.
        assert!(status.text.contains("pruned 2"), "{}", status.text);
        assert!(
            status.text.contains("merged-dirty"),
            "the dirty candidate must be named as skipped: {}",
            status.text
        );
        assert!(
            !status.error,
            "a partial success (an honest dirty skip) is not itself a failure"
        );
    });
    cx.run_until_parked();

    assert!(
        !merged_clean_path.exists(),
        "the clean merged candidate is removed"
    );
    assert!(
        !fx.branch_exists("merged-clean"),
        "a merged candidate's branch is deleted too"
    );
    assert!(
        merged_dirty_path.is_dir(),
        "the dirty candidate must survive an unforced prune"
    );
    assert!(fx.branch_exists("merged-dirty"));
    assert!(
        fx.worktree_path("feature-x").is_dir(),
        "feature-x is new and must survive"
    );
    assert!(fx.branch_exists("feature-x"));
    assert!(
        !fx.list_worktrees()
            .iter()
            .any(|w| w.display_name() == "missing-branch"),
        "the stale registry entry for the missing worktree must be cleaned up"
    );
}

#[gpui::test]
fn prune_dialog_recomputes_merged_candidates_when_status_lands(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let _merged = fx.add_merged_worktree("merged-clean");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        for row in &mut app.rows {
            row.status = None;
        }
        app.awaiting_status = true;
        app.on_prune_repo(&PruneRepo, window, cx);
        app.toggle_prune_merged(cx);
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must be open");
        };
        assert!(state.merged);
        let names: Vec<&str> = state
            .candidates
            .iter()
            .map(|c| c.info.display_name())
            .collect();
        assert!(
            !names.contains(&"merged-clean"),
            "merged detection needs status: {names:?}"
        );
    });

    view.update_in(cx, |app, _window, cx| app.reload(cx));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must still be open");
        };
        let names: Vec<&str> = state
            .candidates
            .iter()
            .map(|c| c.info.display_name())
            .collect();
        assert!(
            names.contains(&"merged-clean"),
            "a status reload must recompute the open prune dialog: {names:?}"
        );
    });
}

/// The inverse of the test above: a *fast* (no-status) pass landing at the
/// current generation — every row's `status` is `None` on that pass — must
/// leave an open, already-populated Prune dialog alone rather than
/// recomputing it against status-less rows and emptying it until the
/// status pass lands right behind it.
#[gpui::test]
fn fast_pass_does_not_clear_an_open_prune_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let _merged = fx.add_merged_worktree("merged-clean");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.on_prune_repo(&PruneRepo, window, cx);
        app.toggle_prune_merged(cx);
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must be open");
        };
        let names: Vec<&str> = state
            .candidates
            .iter()
            .map(|c| c.info.display_name())
            .collect();
        assert!(
            names.contains(&"merged-clean"),
            "setup: merged-clean must start out as a candidate: {names:?}"
        );
    });

    let (generation, fast_rows) = view.read_with(cx, |app, _| {
        let mut rows = app.rows.clone();
        for row in &mut rows {
            row.status = None;
        }
        (app.generation, rows)
    });
    view.update_in(cx, |app, _window, cx| {
        app.apply_rows(generation, Ok(fast_rows), false, cx);
    });

    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must still be open");
        };
        let names: Vec<&str> = state
            .candidates
            .iter()
            .map(|c| c.info.display_name())
            .collect();
        assert!(
            names.contains(&"merged-clean"),
            "a fast (status-less) pass must not clear the open prune dialog's \
             candidates: {names:?}"
        );
    });
}

/// A watcher notification that lands while a prune is running in the
/// background must only mark the repository stale, not start a reload
/// itself — `on_watcher_change` guards on `prune_in_flight` exactly like it
/// guards on `loading`. The prune's own completion (`report_prune`) must be
/// the one reload that actually runs.
#[gpui::test]
fn watcher_changes_during_a_prune_only_mark_stale_and_reload_once_at_the_end(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let merged_a = fx.add_merged_worktree("merged-a");
    let merged_b = fx.add_merged_worktree("merged-b");

    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-shift-p"));
    view.update_in(cx, |app, _window, cx| app.toggle_prune_merged(cx));
    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must be open");
        };
        assert!(
            !state.candidates.is_empty(),
            "the merged toggle must surface merged-a/merged-b as candidates"
        );
    });

    view.update_in(cx, |app, _window, cx| app.confirm_prune_dialog(cx));
    // Record the generation right after confirming, before letting the
    // dispatcher drive the background prune forward at all.
    let gen0 = view.read_with(cx, |app, _| app.generation);

    view.update_in(cx, |app, _window, cx| {
        app.on_watcher_change(cx);
        app.on_watcher_change(cx);
        app.on_watcher_change(cx);
    });
    view.read_with(cx, |app, _| {
        assert!(app.prune_in_flight, "the prune must still be running");
        assert!(
            app.repository_stale,
            "each watcher event must still record the stale bit"
        );
        assert_eq!(
            app.generation, gen0,
            "no reload may start while a prune is in flight"
        );
    });

    // Now let the background prune actually finish. Like the run-command
    // dialog's own streaming test, the drain loop waits for channel events
    // on the background executor via a polling timer, so the cooperative
    // dispatcher needs its clock advanced to make that timer fire
    // deterministically instead of parking forever.
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));

    view.read_with(cx, |app, _| {
        assert!(!app.prune_in_flight, "the prune must have finished");
        assert!(app.dialog.is_none());
        assert!(
            !app.repository_stale,
            "the completion's own reload must consume the stale bit"
        );
        assert!(
            app.generation > gen0,
            "exactly the prune's own completion reload must have run"
        );
    });
    assert!(!merged_a.is_dir(), "merged-a must have been pruned");
    assert!(!merged_b.is_dir(), "merged-b must have been pruned");
    assert!(
        fx.worktree_path("feature-x").is_dir(),
        "feature-x is new, so a prune must leave it"
    );
}

// ---------------------------------------------------------------------
// 7. Multi-select
// ---------------------------------------------------------------------

#[gpui::test]
fn multi_select_toggle_and_shift_range(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.add_worktree("clean-a");
    fx.add_worktree("clean-b");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let main_ix = view.read_with(cx, |app, _| {
        app.rows.iter().position(|r| r.is_main).unwrap()
    });
    let a_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "clean-a")
            .unwrap()
    });
    let b_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "clean-b")
            .unwrap()
    });

    // ⌘-click twice toggles two different rows on; a third ⌘-click on the
    // first toggles it back off, exactly what a checkbox click or an
    // actual ⌘-click's `on_click` handler in `chrome.rs` invokes.
    view.update_in(cx, |app, _window, cx| app.toggle_row_selection(main_ix, cx));
    view.update_in(cx, |app, _window, cx| app.toggle_row_selection(a_ix, cx));
    view.read_with(cx, |app, _| {
        assert_eq!(app.multi_selected, BTreeSet::from([main_ix, a_ix]));
        assert_eq!(
            app.selected,
            Some(a_ix),
            "the last-toggled row becomes the anchor"
        );
    });
    view.update_in(cx, |app, _window, cx| app.toggle_row_selection(main_ix, cx));
    view.read_with(cx, |app, _| {
        assert!(
            app.multi_selected.is_empty(),
            "a set that shrinks to one row collapses back to plain selection"
        );
        assert_eq!(app.selected, Some(a_ix));
    });

    // Shift-click: select every visible row between the anchor and the target.
    view.update_in(cx, |app, _window, cx| app.select(main_ix, cx));
    view.update_in(cx, |app, _window, cx| app.extend_selection_range(b_ix, cx));
    view.read_with(cx, |app, _| {
        // Default Name sort with main pinned first puts the fixture's rows
        // in order main, clean-a, clean-b, feature-x, so a range from main
        // to clean-b covers exactly these three.
        assert_eq!(app.multi_selected, BTreeSet::from([main_ix, a_ix, b_ix]));
    });
}

#[gpui::test]
fn bulk_remove_applies_to_selection_and_protects_main(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let a_path = fx.add_worktree("clean-a");
    let b_path = fx.add_worktree("clean-b");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let a_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "clean-a")
            .unwrap()
    });
    let b_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "clean-b")
            .unwrap()
    });

    view.update_in(cx, |app, _window, cx| app.toggle_row_selection(a_ix, cx));
    view.update_in(cx, |app, _window, cx| app.toggle_row_selection(b_ix, cx));

    // ⌘⌫ with a multi-selection opens the bulk-remove confirmation instead
    // of the single-target Remove dialog — see `on_remove_selected`.
    cx.simulate_keystrokes(&ui::keystroke("cmd-backspace"));
    view.read_with(cx, |app, _| {
        let state = app
            .bulk_remove
            .as_ref()
            .expect("bulk remove confirmation must be open");
        let names: BTreeSet<String> = state
            .candidates
            .iter()
            .map(|c| c.info.display_name().to_string())
            .collect();
        assert_eq!(
            names,
            BTreeSet::from(["clean-a".to_string(), "clean-b".to_string()])
        );
    });

    view.update_in(cx, |app, _window, cx| app.confirm_bulk_remove(cx));
    // See `run_until`'s doc comment: `finish_bulk_remove` sets `status` and
    // then immediately reloads, whose own with-status pass would otherwise
    // clear this purely informational status before a full
    // `run_until_parked` returned.
    run_until(cx, &view, |app: &WtmApp| app.status.is_some());

    view.read_with(cx, |app, _| {
        assert!(app.bulk_remove.is_none());
        assert!(app.multi_selected.is_empty());
        let status = app.status.as_ref().unwrap();
        assert!(status.text.contains("removed 2"), "{}", status.text);
    });
    cx.run_until_parked();
    assert!(!a_path.exists());
    assert!(!b_path.exists());

    // A selection that mixes in the main worktree still only ever offers
    // the real candidate -- main is excluded outright, never even shown
    // as something to skip.
    let main_ix = view.read_with(cx, |app, _| {
        app.rows.iter().position(|r| r.is_main).unwrap()
    });
    let feature_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap()
    });
    // `select` first (not another `toggle_row_selection`) to force a known
    // baseline: `toggle_row_selection` *toggles* membership, and only two
    // rows are left after the removal above, so whichever one `apply_rows`
    // left as the plain single selection would otherwise make the very
    // next toggle a no-op round trip (or, worse, a removal) instead of the
    // intended "add" -- see `bulk_remove_applies_to_selection_and_protects_main`'s
    // original failure, which hit exactly this.
    view.update_in(cx, |app, _window, cx| app.select(main_ix, cx));
    view.update_in(cx, |app, _window, cx| {
        app.toggle_row_selection(feature_ix, cx)
    });
    cx.simulate_keystrokes(&ui::keystroke("cmd-backspace"));
    view.read_with(cx, |app, _| {
        let state = app
            .bulk_remove
            .as_ref()
            .expect("bulk remove confirmation must be open");
        assert_eq!(
            state.candidates.len(),
            1,
            "main is never offered, even when selected"
        );
        assert_eq!(state.candidates[0].info.display_name(), "feature-x");
    });
}

// ---------------------------------------------------------------------
// 8. Filter
// ---------------------------------------------------------------------

#[gpui::test]
fn filter_narrows_rows_and_escape_clears_it(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.add_worktree("other-thing");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let total = view.read_with(cx, |app, _| app.rows.len());
    assert_eq!(total, 3, "main, feature-x, other-thing");

    cx.simulate_keystrokes(&ui::keystroke("cmd-f"));
    cx.simulate_input("feat");

    view.read_with(cx, |app, cx| {
        let visible = app.visible_row_indices(cx);
        assert!(
            !visible.is_empty() && visible.len() < total,
            "the filter must narrow the row set, not clear or ignore it: {visible:?}"
        );
        for &ix in &visible {
            assert!(
                palette::fuzzy_match("feat", app.rows[ix].display_name()).is_some(),
                "every visible row must actually match the query"
            );
        }
        assert!(
            app.selected.is_some_and(|ix| visible.contains(&ix)),
            "the selection must never point at a hidden row"
        );
    });

    cx.simulate_keystrokes(&ui::keystroke("escape"));
    view.read_with(cx, |app, cx| {
        assert_eq!(app.filter_input.read(cx).value(), "");
        assert_eq!(
            app.visible_row_indices(cx).len(),
            total,
            "escape clears the filter"
        );
    });
}

// ---------------------------------------------------------------------
// 9. Command palette
// ---------------------------------------------------------------------

#[gpui::test]
fn command_palette_filters_and_enter_selects_worktree(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-k"));
    view.read_with(cx, |app, _| {
        assert!(app.palette.is_some(), "cmd-k opens the palette")
    });

    cx.simulate_input("feature-x");
    cx.simulate_keystrokes(&ui::keystroke("enter"));

    view.read_with(cx, |app, _| {
        assert!(
            app.palette.is_none(),
            "Enter selects and closes the palette"
        );
        let selected = app.selected.and_then(|ix| app.rows.get(ix));
        assert_eq!(selected.map(|r| r.display_name()), Some("feature-x"));
    });
}

// ---------------------------------------------------------------------
// 10. Detail panel tabs
// ---------------------------------------------------------------------

#[gpui::test]
fn detail_panel_tabs_load_real_files_and_changes(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let feature_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap()
    });
    view.update_in(cx, |app, _window, cx| app.select(feature_ix, cx));
    cx.run_until_parked();

    let feature_path = view.read_with(cx, |app, _| app.rows[feature_ix].path.clone());

    // Tab-gated lazy loading: while on Details tab, Details is loaded, and
    // Files / Changes are NOT eagerly scanned yet.
    view.read_with(cx, |app, _| {
        assert_eq!(app.detail_tab, DetailTab::Details);
        assert!(app.details.is_some(), "Details tab must load on selection");
        assert!(
            !app.file_trees.contains_key(&feature_path),
            "Files tab must stay lazy until opened"
        );
        assert!(
            app.changes_path.is_none(),
            "Changes tab must stay lazy until opened"
        );
    });

    // Switching to Files triggers the root directory load immediately.
    cx.simulate_keystrokes(&ui::keystroke("cmd-2"));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.detail_tab, DetailTab::Files);
        let tree = app
            .file_trees
            .get(&feature_path)
            .expect("the root directory must load when switching to Files tab");
        match tree.dir_state(Path::new("")) {
            Some(file_browser::DirState::Loaded(entries)) => {
                assert!(
                    entries.iter().any(|e| e.name == "scratch.txt"),
                    "{entries:?}"
                );
            }
            other => panic!("expected the root listing to be loaded, got {other:?}"),
        }
    });

    // Switching to Changes triggers the worktree diff load immediately.
    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.detail_tab, DetailTab::Changes);
        match &app.changes {
            ChangesState::Loaded(diffs) => {
                assert!(diffs.iter().any(|d| d.path == "scratch.txt"));
            }
            ChangesState::Loading => panic!("the Changes tab's diff never finished loading"),
            ChangesState::Error(e) => panic!("the Changes tab failed to load: {e}"),
        }
    });

    cx.simulate_keystrokes(&ui::keystroke("cmd-1"));
    assert_eq!(
        view.read_with(cx, |app, _| app.detail_tab),
        DetailTab::Details
    );
}

/// A with-status reload must refresh the detail panel even when the
/// selection itself hasn't changed — `load_details_for_selection` is
/// normally a no-op in that case (see its doc), which is right for the two
/// passes of a single `reload` but wrong for a *second*, later reload where
/// the selected worktree just became dirty: the dirty count shown must
/// reflect the new status, not the one loaded before the selection was
/// last (re)loaded.
#[gpui::test]
fn with_status_reload_refreshes_dirty_count_for_an_unchanged_selection(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let clean = fx.add_worktree("clean-for-dirty-count");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "clean-for-dirty-count")
            .unwrap()
    });
    view.update_in(cx, |app, _window, cx| app.select(ix, cx));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.details.as_ref().and_then(|d| d.dirty_total),
            Some(0),
            "the worktree starts clean"
        );
    });

    fx.write_untracked(&clean, "scratch.txt", "uncommitted\n");
    view.update_in(cx, |app, _window, cx| app.reload(cx));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.rows[ix].display_name(),
            "clean-for-dirty-count",
            "the selection must still be the same worktree"
        );
        assert_eq!(
            app.details.as_ref().and_then(|d| d.dirty_total),
            Some(1),
            "a with-status reload must refresh the detail panel's dirty count \
             even though the selected worktree itself never changed"
        );
    });
}

// ---------------------------------------------------------------------
// 11. Add repository
//
// See this module's doc comment ("What could not be driven headlessly at
// all") for why these call `open_folders` directly rather than
// `on_add_repository` + `cx.simulate_new_path_selection`: gpui 0.2.2's
// `TestPlatform::prompt_for_paths` (the "choose a directory" picker
// `AddRepository` calls) is `unimplemented!()`, unlike `prompt_for_new_path`
// (a *save* dialog), which is the one `simulate_new_path_selection` drives.
// ---------------------------------------------------------------------

#[gpui::test]
fn add_repository_resolves_and_activates_chosen_directory(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let second = fx.sibling_repo("second-repo");
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![second.clone()], window, cx)
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let active = app.active.as_ref().expect("a repository must be active");
        assert_eq!(active.path(), second.as_path());
        assert!(
            app.repos.iter().any(|r| r.path == second),
            "the sidebar registry must include it"
        );
        assert!(
            app.rows.iter().any(|r| r.is_main),
            "the new repo's worktrees must have loaded"
        );
    });
}

#[gpui::test]
fn add_repository_rejects_non_repository_directory_with_a_message(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let not_a_repo = fx.non_repo_dir("not-a-repo");
    let (view, cx) = open_app(cx, Some(repo.clone()));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![not_a_repo.clone()], window, cx)
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.active.as_ref().unwrap().path(),
            repo.path(),
            "the active repository must not change"
        );
        assert!(!app.repos.iter().any(|r| r.path == not_a_repo));
        let status = app
            .status
            .as_ref()
            .expect("a rejection message must be shown");
        assert!(status.error);
    });
}

/// `Registry::entries()` sorts most-recently-opened first, and selecting a
/// repository calls `registry::remember`, which bumps `last_opened` — so if
/// the sidebar rendered that order directly, the repo you just clicked
/// would jump to the top and the whole list would reshuffle under your
/// cursor. `app.repos` must stay in its own stable (alphabetical) order
/// regardless of which repo was most recently selected.
#[gpui::test]
fn selecting_a_repo_does_not_reorder_the_sidebar(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let alpha = fx.sibling_repo("alpha-repo");
    let zulu = fx.sibling_repo("zulu-repo");
    // `fx.root()` is named "repo" — alphabetically between the two above.
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // Add both siblings; each `open_folders` call activates (and
    // so `remember`s) the repo it adds, leaving `zulu-repo` the most
    // recently opened of the three.
    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![alpha.clone()], window, cx)
    });
    cx.run_until_parked();
    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![zulu.clone()], window, cx)
    });
    cx.run_until_parked();

    let order_before: Vec<PathBuf> = view.read_with(cx, |app, _| {
        app.repos.iter().map(|r| r.path.clone()).collect()
    });
    assert_eq!(
        order_before,
        vec![alpha.clone(), fx.root().to_path_buf(), zulu.clone()],
        "the sidebar must start alphabetical by name, not most-recently-opened"
    );

    // Select the repo furthest from the top of the most-recently-opened
    // order (the fixture's own root, opened first of the three) — this is
    // exactly the click the bug report described.
    view.update_in(cx, |app, _window, cx| {
        app.select_repo(fx.root().to_path_buf(), cx)
    });
    cx.run_until_parked();

    let order_after: Vec<PathBuf> = view.read_with(cx, |app, _| {
        app.repos.iter().map(|r| r.path.clone()).collect()
    });
    assert_eq!(
        order_before, order_after,
        "selecting a repo must not reorder the sidebar"
    );
}

// ---------------------------------------------------------------------
// 12. Escape layering
// ---------------------------------------------------------------------

#[gpui::test]
fn escape_closes_picker_then_dialog_then_is_a_noop(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    view.update_in(cx, |app, window, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        let handle = state.base_input.focus_handle(cx);
        window.focus(&handle, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("dialog must be open");
        };
        assert!(state.base_picker_open, "the picker must be open first");
    });

    // First Escape: closes the picker only, leaving the dialog (and
    // whatever was typed) alone.
    cx.simulate_keystrokes(&ui::keystroke("escape"));
    view.read_with(cx, |app, _| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("the dialog itself must survive the first Escape");
        };
        assert!(!state.base_picker_open);
    });

    // Second Escape: the picker is already gone, so this one closes the
    // dialog itself.
    cx.simulate_keystrokes(&ui::keystroke("escape"));
    view.read_with(cx, |app, _| assert!(app.dialog.is_none()));

    // Third Escape: nothing left to close -- a no-op, never destructive.
    let rows_before = view.read_with(cx, |app, _| app.rows.len());
    cx.simulate_keystrokes(&ui::keystroke("escape"));
    view.read_with(cx, |app, _| {
        assert!(app.dialog.is_none());
        assert_eq!(app.rows.len(), rows_before);
    });
}

#[gpui::test]
fn escape_clears_multi_selection_without_closing_anything(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let main_ix = view.read_with(cx, |app, _| {
        app.rows.iter().position(|r| r.is_main).unwrap()
    });
    let feature_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap()
    });
    // `select` then `toggle` (not two toggles) for a deterministic
    // baseline regardless of which row happened to be selected by default
    // -- see the same pattern's comment in
    // `bulk_remove_applies_to_selection_and_protects_main`.
    view.update_in(cx, |app, _window, cx| app.select(main_ix, cx));
    view.update_in(cx, |app, _window, cx| {
        app.toggle_row_selection(feature_ix, cx)
    });
    view.read_with(cx, |app, _| assert_eq!(app.multi_selected.len(), 2));

    cx.simulate_keystrokes(&ui::keystroke("escape"));

    view.read_with(cx, |app, _| {
        assert!(
            app.multi_selected.is_empty(),
            "escape collapses a multi-selection instead of leaving it"
        );
        assert!(app.dialog.is_none());
        assert_eq!(app.rows.len(), 2, "nothing must be removed by an Escape");
    });
}

// ---------------------------------------------------------------------
// 18. Sorting
// ---------------------------------------------------------------------

/// Read every row's display name, in listing order — the shape every
/// sort-order assertion below checks.
fn row_names(app: &WtmApp) -> Vec<String> {
    app.rows
        .iter()
        .map(|r| r.display_name().to_string())
        .collect()
}

#[gpui::test]
fn sort_modes_order_rows_correctly_with_main_always_pinned_first(cx: &mut TestAppContext) {
    let fx = Fixture::new(); // main (clean) + feature-x (dirty, same tip/time as main)

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // `clean-one` shares main's tip (no advance) -- same commit, same time,
    // clean. `old`/`newest` get their own commits stamped far enough from
    // "now" (and from each other) that ordinary test-run jitter can never
    // put them out of the intended order.
    fx.add_worktree("clean-one");
    fx.add_worktree_with_commit_at("old", now - 50_000);
    fx.add_worktree_with_commit_at("newest", now + 50_000);

    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.activity.len(),
            5, // main, feature-x, clean-one, old, newest
            "every row's HEAD commit time must have loaded in the background"
        );
        assert_eq!(app.sort_mode, SortMode::Name);
    });

    // Exact per-mode ordering is `worktree_list::sort_rows`'s own unit
    // tests' job; this only needs to know a mode switch actually re-sorts
    // the live list, with main still pinned first.
    let name_order = view.read_with(cx, |app, _| row_names(app));
    view.update_in(cx, |app, _window, cx| {
        app.set_sort_mode(SortMode::Recent, cx)
    });
    view.read_with(cx, |app, _| {
        assert_eq!(app.sort_mode, SortMode::Recent);
        assert_ne!(
            row_names(app),
            name_order,
            "switching sort modes re-sorts the list"
        );
        assert_eq!(row_names(app)[0], "main", "main stays pinned first");
    });
}

#[gpui::test]
fn selection_survives_a_sort_mode_change_by_path_not_index(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    fx.add_worktree_with_commit_at("old", now - 50_000);
    fx.add_worktree_with_commit_at("newest", now + 50_000);
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    // Rows are (Name mode, the default): main, feature-x, newest, old --
    // "newest" sorts third alphabetically among the three non-main rows.
    // Under Recent mode it sorts second (right after main, being the most
    // recent commit of all) -- a different index, which is exactly the
    // case this test needs.
    let (old_ix, old_path) = view.read_with(cx, |app, _| {
        let ix = app
            .rows
            .iter()
            .position(|r| r.display_name() == "old")
            .unwrap();
        (ix, app.rows[ix].path.clone())
    });
    let (newest_ix, newest_path) = view.read_with(cx, |app, _| {
        let ix = app
            .rows
            .iter()
            .position(|r| r.display_name() == "newest")
            .unwrap();
        (ix, app.rows[ix].path.clone())
    });

    // `select` then `toggle` for a deterministic multi-selection baseline
    // regardless of which row happened to be selected by default.
    view.update_in(cx, |app, _window, cx| app.select(old_ix, cx));
    view.update_in(cx, |app, _window, cx| {
        app.toggle_row_selection(newest_ix, cx)
    });
    view.read_with(cx, |app, _| {
        assert_eq!(app.multi_selected.len(), 2);
        assert_eq!(
            app.selected,
            Some(newest_ix),
            "the last-toggled row becomes the anchor"
        );
    });

    // Re-sort to Recent: "newest" moves toward the front of the list (right
    // behind the pinned main worktree), so indices necessarily change. Both
    // the anchor selection and the multi-selection must survive by path,
    // not by index.
    view.update_in(cx, |app, _window, cx| {
        app.set_sort_mode(SortMode::Recent, cx)
    });

    view.read_with(cx, |app, _| {
        let new_ix = app
            .selected
            .expect("still something selected after the re-sort");
        assert_ne!(
            new_ix, newest_ix,
            "the index changing is the whole point of this test"
        );
        assert_eq!(
            app.rows[new_ix].path, newest_path,
            "the SAME worktree, by path, must still be selected"
        );

        let selected_paths: BTreeSet<PathBuf> = app
            .multi_selected
            .iter()
            .map(|&ix| app.rows[ix].path.clone())
            .collect();
        assert_eq!(
            selected_paths,
            BTreeSet::from([old_path.clone(), newest_path.clone()]),
            "both originally-selected worktrees must still be selected, by path, \
             even though the re-sort moved them to different indices"
        );
    });
}

/// A background `RepoWatcher` tick (modeled here by calling
/// `WtmApp::reload` directly — the same path the watcher's
/// `on_watcher_change` and the manual ⌘R both take) that lands while a
/// *different* worktree's status changed can reorder rows under
/// `SortMode::Status` without the user touching the selected row at all.
/// `apply_rows` must track the selection by path, not by raw index, so a
/// reorder like this can never silently re-point `selected` at whatever
/// row happened to shift into that same slot.
#[gpui::test]
fn selection_survives_a_reload_that_reorders_rows_by_path_not_index(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.add_worktree("clean-one");
    let other = fx.add_worktree("other");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| {
        app.set_sort_mode(SortMode::Status, cx)
    });
    cx.run_until_parked();

    // Status mode: main, feature-x (dirty, from the fixture's own setup),
    // then the clean rows alphabetically — clean-one, other.
    let (clean_ix_before, clean_path) = view.read_with(cx, |app, _| {
        let ix = app
            .rows
            .iter()
            .position(|r| r.display_name() == "clean-one")
            .unwrap();
        (ix, app.rows[ix].path.clone())
    });
    view.update_in(cx, |app, _window, cx| app.select(clean_ix_before, cx));

    // Dirty a DIFFERENT worktree that currently sorts *after* clean-one —
    // under Status mode it jumps ahead of clean-one the moment it's dirty,
    // so clean-one's index necessarily shifts once the list re-sorts.
    fx.write_untracked(&other, "scratch.txt", "uncommitted\n");

    view.update_in(cx, |app, _window, cx| app.reload(cx));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let new_ix = app
            .selected
            .expect("still something selected after the reload");
        assert_ne!(
            new_ix, clean_ix_before,
            "the index changing is the whole point of this test"
        );
        assert_eq!(
            app.rows[new_ix].path, clean_path,
            "the SAME worktree, by path, must still be selected — not whichever \
             row shifted into its old slot"
        );
    });
}

/// Nested working-tree edits do not fire the (non-recursive) worktree
/// watcher. Returning to the window must still rescan dirty status.
#[gpui::test]
fn activation_rescans_dirty_status_without_a_watcher_event(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let clean = fx.add_worktree("clean-for-focus");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let row = app
            .rows
            .iter()
            .find(|r| r.display_name() == "clean-for-focus")
            .expect("clean-for-focus row");
        assert_eq!(
            row.status.as_ref().map(|s| s.dirty),
            Some(false),
            "the new worktree starts clean"
        );
    });

    cx.deactivate_window();
    std::fs::create_dir_all(clean.join("src")).unwrap();
    std::fs::write(clean.join("src").join("lib.rs"), "fn x() {}\n").unwrap();
    view.read_with(cx, |app, _| {
        assert!(!app.window_active);
        assert!(
            !app.repository_stale,
            "a nested edit must not be a watcher event"
        );
    });

    // Advance past the 2s activation cooldown so a real return to the window
    // rescans nested edits that the non-recursive watcher cannot see.
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.window_active);
        let row = app
            .rows
            .iter()
            .find(|r| r.display_name() == "clean-for-focus")
            .expect("clean-for-focus row");
        assert_eq!(
            row.status.as_ref().map(|s| s.dirty),
            Some(true),
            "activation must rescan dirty status even when the watcher saw nothing"
        );
    });
}

/// `on_window_activation` must guard on `loading` exactly like
/// `on_watcher_change` does: an activation while a load is already in
/// flight must not start a second, concurrent one — the in-flight pass's
/// own with-status `apply_rows` call already reloads again if
/// `repository_stale` got set in the meantime.
#[gpui::test]
fn activation_does_not_reload_while_a_load_is_in_flight(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.deactivate_window();
    let generation_before = view.update_in(cx, |app, _window, _cx| {
        app.loading = true;
        app.generation
    });

    // Advance past the 2s activation cooldown so a real return to the window
    // rescans nested edits that the non-recursive watcher cannot see.
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.window_active);
        assert_eq!(
            app.generation, generation_before,
            "activation while `loading` is true must not start a second reload"
        );
    });
}

/// Same guard, for `prune_in_flight` — mirrors
/// `watcher_changes_during_a_prune_only_mark_stale_and_reload_once_at_the_end`,
/// but for the activation path instead of the watcher.
#[gpui::test]
fn activation_does_not_reload_while_a_prune_is_in_flight(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.deactivate_window();
    let generation_before = view.update_in(cx, |app, _window, _cx| {
        app.prune_in_flight = true;
        app.generation
    });

    // Advance past the 2s activation cooldown so a real return to the window
    // rescans nested edits that the non-recursive watcher cannot see.
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.window_active);
        assert_eq!(
            app.generation, generation_before,
            "activation while a prune is in flight must not start a reload — the \
             prune's own completion reload already handles it"
        );
    });
}

/// Filesystem notifications must not launch a full status walk while the
/// window is inactive. Multiple notifications are represented by one stale
/// bit and produce exactly one refresh when the window becomes active again.
#[gpui::test]
fn watcher_changes_are_coalesced_while_window_is_inactive(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let generation_before = view.read_with(cx, |app, _| {
        assert!(app.window_active);
        app.generation
    });
    cx.deactivate_window();

    view.update_in(cx, |app, _window, cx| {
        app.on_watcher_change(cx);
        app.on_watcher_change(cx);
    });
    view.read_with(cx, |app, _| {
        assert!(!app.window_active);
        assert!(app.repository_stale);
        assert_eq!(app.generation, generation_before);
    });

    // Advance past the 2s activation cooldown so a real return to the window
    // rescans nested edits that the non-recursive watcher cannot see.
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(app.window_active);
        assert!(!app.repository_stale);
        assert_eq!(
            app.generation,
            generation_before + 1,
            "activation must issue one coalesced refresh"
        );
    });
}

/// An active watcher event that arrives during a reload must not be dropped:
/// it schedules one follow-up generation after the in-flight status pass.
#[gpui::test]
fn watcher_change_during_reload_gets_one_follow_up_refresh(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let generation_before = view.read_with(cx, |app, _| {
        assert!(app.window_active);
        app.generation
    });
    view.update_in(cx, |app, _window, cx| {
        app.reload(cx);
        app.on_watcher_change(cx);
    });
    view.read_with(cx, |app, _| {
        assert!(app.loading);
        assert!(app.repository_stale);
        assert_eq!(app.generation, generation_before + 1);
    });

    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(!app.loading);
        assert!(!app.repository_stale);
        assert_eq!(
            app.generation,
            generation_before + 2,
            "the in-flight event must cause one follow-up refresh"
        );
    });
}

/// If the window is deactivated while a reload is in flight, its completion
/// must not start background work. The stale event waits for activation.
#[gpui::test]
fn watcher_change_during_reload_waits_for_reactivation(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let generation_before = view.read_with(cx, |app, _| app.generation);
    view.update_in(cx, |app, _window, cx| app.reload(cx));
    cx.deactivate_window();
    view.update_in(cx, |app, _window, cx| app.on_watcher_change(cx));

    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(!app.window_active);
        assert!(app.repository_stale);
        assert_eq!(
            app.generation,
            generation_before + 1,
            "an inactive completion must not launch a follow-up refresh"
        );
    });

    // Advance past the 2s activation cooldown so a real return to the window
    // rescans nested edits that the non-recursive watcher cannot see.
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(app.window_active);
        assert!(!app.repository_stale);
        assert_eq!(app.generation, generation_before + 2);
    });
}

// ---------------------------------------------------------------------
// 19. Fetch
// ---------------------------------------------------------------------

#[gpui::test]
fn fetch_keybinding_dispatches_and_reports_failure_offline(cx: &mut TestAppContext) {
    // No test fixture in this file ever runs `git remote add` -- every
    // repository `Fixture` builds has zero configured remotes. That makes
    // `wtm::commands::fetch`'s `default_remote_name` fail *before* it ever
    // constructs a `git fetch` command (see `commands/fetch.rs`), so dispatching the
    // real ⌘⇧F binding here exercises the real production path end to end
    // — action dispatch, the background spawn, `apply_fetch_result` —
    // without the test ever touching the network, deterministically.
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(!app.fetching);
        assert!(app.status.is_none());
    });

    cx.simulate_keystrokes(&ui::keystroke("cmd-shift-f"));

    view.read_with(cx, |app, _| {
        assert!(!app.fetching, "the guard clears once the fetch settles");
        let status = app
            .status
            .as_ref()
            .expect("⌘⇧F must report an outcome in the status line");
        assert!(status.error, "no configured remote is a real failure");
        assert!(status.text.contains("fetch failed"), "{}", status.text);
    });
}

#[gpui::test]
fn fetch_in_flight_guard_blocks_a_second_concurrent_trigger(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    // Call the handler directly, twice, back to back, with nothing
    // draining the background executor in between. `cx.simulate_keystrokes`
    // always runs the executor to a full park before returning (see
    // `TestAppContext::simulate_keystrokes`), which would let the first
    // (offline, fast-failing) fetch finish before a second trigger could
    // ever observe it in flight. `Entity::update_in` runs only the
    // synchronous body of the closure, so this reliably captures the
    // "first fetch's background task hasn't run yet" window a second
    // trigger during a real, slow `git fetch` would land in — no timing
    // race, and (see the previous test's doc comment) no network involved
    // either way.
    view.update_in(cx, |app, window, cx| {
        app.on_fetch_remote(&FetchRemote, window, cx)
    });
    view.read_with(cx, |app, _| {
        assert!(
            app.fetching,
            "the first trigger must flip the guard synchronously, before its background task runs"
        );
    });

    view.update_in(cx, |app, window, cx| {
        app.on_fetch_remote(&FetchRemote, window, cx)
    });
    view.read_with(cx, |app, _| {
        assert!(
            app.fetching,
            "still in flight -- a second trigger must be a no-op, not start a second fetch"
        );
    });
}

// ---------------------------------------------------------------------
// Run command
// ---------------------------------------------------------------------

#[gpui::test]
fn run_command_that_succeeds_reaches_finished_state_with_expected_output(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-e"));
    view.read_with(cx, |app, _| {
        assert!(
            matches!(
                app.run_command.as_ref().map(|s| &s.phase),
                Some(run_panel::RunPhase::Form)
            ),
            "cmd-e opens the Run Command dialog on the selected worktree"
        );
    });

    cx.simulate_input("echo hello");
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    cx.run_until_parked();
    // The drain loop waits for streamed channel events on the background
    // executor. Advance the cooperative dispatcher so the subprocess and its
    // UI batches finish deterministically.
    cx.executor().advance_clock(Duration::from_secs(2));

    view.read_with(cx, |app, _| {
        let state = app
            .run_command
            .as_ref()
            .expect("dialog should still be open, showing the running phase");
        let run_panel::RunPhase::Running(progress) = &state.phase else {
            panic!("expected the running phase after submitting");
        };
        match progress
            .outcome
            .as_ref()
            .expect("the run should have finished")
        {
            run_panel::RunOutcome::Finished { success, code } => {
                assert!(*success, "`echo` must succeed");
                assert_eq!(*code, Some(0));
            }
            run_panel::RunOutcome::StartFailed(e) => panic!("could not start `sh`: {e}"),
        }
        assert!(
            progress.log.iter().any(|line| line.contains("hello")),
            "the streamed output must contain the echoed text, got {:?}",
            progress.log
        );
    });
}

#[gpui::test]
fn run_command_that_fails_is_presented_as_a_completed_run_not_an_error(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-e"));
    cx.simulate_input("exit 3");
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));

    view.read_with(cx, |app, _| {
        let state = app
            .run_command
            .as_ref()
            .expect("dialog should still be open, showing the running phase");
        let run_panel::RunPhase::Running(progress) = &state.phase else {
            panic!("expected the running phase after submitting");
        };
        match progress
            .outcome
            .as_ref()
            .expect("the run should have finished")
        {
            run_panel::RunOutcome::Finished { success, code } => {
                assert!(!success, "a non-zero exit is not a success");
                assert_eq!(
                    *code,
                    Some(3),
                    "the real exit code must be reported, not just pass/fail"
                );
            }
            run_panel::RunOutcome::StartFailed(e) => {
                panic!("a non-zero exit must never be presented as a start failure: {e}")
            }
        }
    });
}

#[gpui::test]
fn recent_command_survives_closing_the_run_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-e"));
    cx.simulate_input("echo one");
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));

    // Close the finished run — the suggestion list is read from
    // `WtmApp::prefs.recent_commands`, which outlives the dialog itself
    // (session state, not dialog state), so this must still show up after
    // reopening.
    cx.simulate_keystrokes(&ui::keystroke("escape"));
    view.read_with(cx, |app, _| {
        assert!(app.run_command.is_none(), "escape closes the dialog");
    });

    let repo_path = fx.root().to_path_buf();
    view.read_with(cx, |app, _| {
        assert_eq!(
            app.prefs.recent_commands.get(&repo_path),
            Some(&vec!["echo one".to_string()]),
            "the repository must have a recent-commands entry after one run"
        );
    });
}

#[gpui::test]
fn set_terminal_persists_and_empty_clears(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    // The real flow: the settings sheet's Terminal field only updates
    // `prefs.terminal` in memory as the user types (`update_terminal_pref`,
    // wired to the field's `Changed` event) — `close_dialog` is what
    // persists it, once, when the sheet closes.
    view.update_in(cx, |app, window, cx| {
        app.on_open_settings(&OpenSettings, window, cx);
        app.update_terminal_pref("iTerm".into(), cx);
        app.close_dialog(window, cx);
    });
    view.read_with(cx, |app, _| {
        assert_eq!(app.prefs.terminal.as_deref(), Some("iTerm"));
    });
    assert_eq!(crate::prefs::load().terminal.as_deref(), Some("iTerm"));

    view.update_in(cx, |app, window, cx| {
        app.on_open_settings(&OpenSettings, window, cx);
        app.update_terminal_pref("   ".into(), cx);
        app.close_dialog(window, cx);
    });
    view.read_with(cx, |app, _| {
        assert_eq!(app.prefs.terminal, None);
    });
    assert_eq!(crate::prefs::load().terminal, None);
}

/// The Terminal field's own keyboard behavior, driven through real
/// keystrokes rather than calling `update_terminal_pref`/`close_dialog`
/// directly (see the test above): typing updates `prefs.terminal` live,
/// and Escape closes the settings sheet like every other `TextInput` in
/// the app — see `close_dialog`'s doc on why nothing here treats Escape as
/// destructive.
#[gpui::test]
fn settings_terminal_field_escape_closes_and_typing_updates_prefs(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.on_open_settings(&OpenSettings, window, cx);
        app.show_settings_page(settings::SettingsPage::Apps, cx);
        let handle = app.terminal_input.focus_handle(cx);
        window.focus(&handle, cx);
    });
    view.read_with(cx, |app, _| {
        assert!(app.settings_open, "settings must be open")
    });

    cx.simulate_input("iTerm");
    view.read_with(cx, |app, _| {
        assert_eq!(
            app.prefs.terminal.as_deref(),
            Some("iTerm"),
            "typing into the field must update prefs.terminal live"
        );
        assert!(app.settings_open, "typing must not itself close the sheet");
    });

    cx.simulate_keystrokes(&ui::keystroke("escape"));
    view.read_with(cx, |app, _| {
        assert!(
            !app.settings_open,
            "Escape while the field is focused must close the settings sheet"
        );
    });
    assert_eq!(
        crate::prefs::load().terminal.as_deref(),
        Some("iTerm"),
        "closing via Escape must persist the typed value"
    );
}

/// `WtmApp::new` seeds its live state from whatever `Prefs` it's handed —
/// `main.rs` always hands it `prefs::load()`'s result, but this drives that
/// same path directly (`open_app_with_prefs`) rather than round-tripping
/// through the real config file, so the test controls exactly what was
/// "on disk" without needing its own `EnvGuard` dance.
#[gpui::test]
fn app_restores_sort_mode_and_recent_commands_from_prefs(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let repo_path = fx.root().to_path_buf();
    let prefs = Prefs {
        sort_mode: SortMode::Recent,
        recent_commands: HashMap::from([(repo_path.clone(), vec!["cargo test".to_string()])]),
        ..Default::default()
    };
    let (view, cx) = open_app_with_prefs(cx, Some(repo), prefs);
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(app.sort_mode, SortMode::Recent);
        assert_eq!(
            app.prefs.recent_commands.get(&repo_path),
            Some(&vec!["cargo test".to_string()]),
            "the recent-commands list for this repository must be restored from prefs"
        );
    });
}

/// The write side of the test above: `set_sort_mode` must persist to
/// `prefs.sort_mode` immediately, and a fresh `prefs::load()` (reading
/// back from the same on-disk `gui.json` `EnvGuard` pointed the process
/// at) must see it.
#[gpui::test]
fn set_sort_mode_persists_to_prefs_and_disk(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| {
        app.set_sort_mode(SortMode::Recent, cx);
    });

    view.read_with(cx, |app, _| {
        assert_eq!(app.prefs.sort_mode, SortMode::Recent);
    });
    assert_eq!(crate::prefs::load().sort_mode, SortMode::Recent);
}

#[gpui::test]
fn forget_missing_repos_drops_only_gone_sidebar_entries(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let missing = PathBuf::from("/tmp/wtm-forget-missing-does-not-exist");
    wtm::registry::remember(&missing, "gone").unwrap();
    let present = fx.root().to_path_buf();
    wtm::registry::remember(&present, "worktree-manager").unwrap();

    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(
            app.repos.iter().any(|r| r.path == missing),
            "the missing entry must be in the sidebar before cleanup"
        );
    });

    view.update_in(cx, |app, _window, cx| app.forget_missing_repos(cx));

    view.read_with(cx, |app, _| {
        assert!(
            !app.repos.iter().any(|r| r.path == missing),
            "the missing entry must be gone"
        );
        assert!(
            app.repos.iter().any(|r| r.path == present),
            "existing repositories must stay"
        );
    });
}

/// The palette's "Remove Missing from Sidebar" command must reach the same
/// `forget_missing_repos` real users trigger from the empty-space context
/// menu — driven here through the palette's real search-and-Enter flow
/// (not the method directly), and the resulting status message must name
/// the repository that was removed rather than just counting it.
#[gpui::test]
fn remove_missing_repos_via_palette_names_and_removes_the_entry(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let missing = PathBuf::from("/tmp/wtm-forget-missing-via-palette-does-not-exist");
    wtm::registry::remember(&missing, "gone-via-palette").unwrap();

    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(
            app.repos.iter().any(|r| r.path == missing),
            "the missing entry must be in the sidebar before cleanup"
        );
    });

    cx.simulate_keystrokes(&ui::keystroke("cmd-k"));
    cx.simulate_input("Missing");
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(
            app.palette.is_none(),
            "Enter selects the command and closes the palette"
        );
        assert!(
            !app.repos.iter().any(|r| r.path == missing),
            "the missing entry must be gone"
        );
        let status = app.status.as_ref().expect("a status message must be set");
        assert!(
            status.text.contains("gone-via-palette"),
            "the message must name the removed repository, not just count it: {}",
            status.text
        );
    });
}

// ---------------------------------------------------------------------
// 20. Remote hosts
// ---------------------------------------------------------------------

/// Stands in for `ssh <host> sh -s`: runs the piped script locally, with the
/// same hermetic git config as `git` above.
pub(super) const LOCAL_SSH: &str =
    "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
                         GIT_CONFIG_NOSYSTEM=1\nexec sh -s";

pub(super) fn shown_host(app: &WtmApp) -> &HostView {
    app.host.as_ref().expect("a host must be shown")
}

fn host_worktree<'a>(app: &'a WtmApp, name: &str) -> Option<&'a wtm::remote::RemoteWorktree> {
    shown_host(app)
        .repos
        .as_ref()?
        .iter()
        .flat_map(|repo| &repo.worktrees)
        .find(|w| w.info.display_name() == name)
}

fn confirm_names(app: &WtmApp) -> BTreeSet<String> {
    let Some(HostDialog::Confirm(state)) = &app.host_dialog else {
        panic!("the host confirmation must be open");
    };
    state
        .groups
        .iter()
        .flat_map(|(_, entries)| entries)
        .map(|(c, _)| c.info.display_name().to_string())
        .collect()
}

#[gpui::test]
fn add_host_persists_and_selecting_it_scans_with_sizes(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.fake_ssh(LOCAL_SSH);
    let roots = fx.base.to_string_lossy().into_owned();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| app.open_add_host_dialog(window, cx));
    cx.simulate_input("vps");
    view.update_in(cx, |app, window, cx| {
        let Some(HostDialog::Add(state)) = &app.host_dialog else {
            panic!("the Add Host form must be open");
        };
        state
            .destination
            .update(cx, |input, cx| input.set_value("vps-alias", window, cx));
        state
            .roots
            .update(cx, |input, cx| input.set_value(roots.clone(), window, cx));
    });
    cx.simulate_keystrokes(&ui::keystroke("enter"));

    assert_eq!(
        remote::load_hosts(),
        [Host::new("vps", "vps-alias", vec![roots.clone()]).unwrap()]
    );
    view.read_with(cx, |app, _| {
        assert!(app.host_dialog.is_none(), "submitting closes the form");
        assert!(app.active.is_none(), "the repository is closed");
        assert!(app.rows.is_empty());
        assert_eq!(app.hosts.len(), 1);
        assert_eq!(shown_host(app).host.name, "vps");
    });

    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let shown = shown_host(app);
        assert!(!shown.scanning && shown.sized);
        assert_eq!(shown.error, None);
        let repos = shown.repos.as_ref().expect("the scan landed");
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].name, "repo");
        assert_eq!(repos[0].path, fx.root);
        assert!(repos[0].worktrees[0].info.is_main, "main is listed first");
        let feature = host_worktree(app, "feature-x").expect("feature-x is listed");
        assert_eq!(feature.info.status.as_ref().unwrap().dirty_count, 1);
        assert!(
            repos[0].worktrees.iter().all(|w| w.size_bytes.is_some()),
            "{:?}",
            repos[0].worktrees
        );
    });
}

#[gpui::test]
fn add_host_invalid_input_keeps_dialog_open(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-k"));
    cx.simulate_input("Add Host");
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    view.read_with(cx, |app, _| {
        assert!(
            matches!(app.host_dialog, Some(HostDialog::Add(_))),
            "the palette command opens the Add Host form"
        );
    });

    cx.simulate_input("vps");
    view.update_in(cx, |app, window, cx| {
        let Some(HostDialog::Add(state)) = &app.host_dialog else {
            panic!("the Add Host form must be open");
        };
        state
            .destination
            .update(cx, |input, cx| input.set_value("-x", window, cx));
    });
    cx.simulate_keystrokes(&ui::keystroke("enter"));

    view.read_with(cx, |app, cx| {
        let Some(HostDialog::Add(state)) = &app.host_dialog else {
            panic!("an invalid host must keep the form open");
        };
        assert_eq!(state.name.read(cx).value(), "vps");
        assert_eq!(
            state.error.as_deref(),
            Some(
                "invalid ssh destination '-x' (use an ssh alias, user@host, or \
                 ssh://user@host:port)"
            )
        );
        assert!(app.host.is_none());
        assert!(app.active.is_some(), "the repository stays open");
    });
    assert!(remote::load_hosts().is_empty(), "nothing is saved");
}

#[gpui::test]
fn switching_between_host_and_repo_discards_stale_results(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let other = fx.sibling_repo("other");
    fx.fake_ssh(LOCAL_SSH);
    let host = fx.host();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| {
        app.select_host(host.clone(), cx);
        app.select_repo(fx.root().to_path_buf(), cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.host.is_none(), "the scan must not bring the host back");
        assert_eq!(app.active.as_ref().unwrap().path(), fx.root());
        assert!(app.rows.iter().any(|r| r.display_name() == "feature-x"));
        assert!(!app.loading);
    });

    view.update_in(cx, |app, _window, cx| {
        app.select_repo(other.clone(), cx);
        app.select_host(host.clone(), cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.active.is_none());
        assert!(
            app.rows.is_empty(),
            "the listing for `other` must be dropped"
        );
        assert!(
            !app.loading,
            "the dropped listing must not leave the spinner on"
        );
        let shown = shown_host(app);
        assert_eq!(shown.host, host);
        let names: Vec<&str> = shown
            .repos
            .iter()
            .flatten()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names.len(), 2);
        assert!(
            names.contains(&"repo") && names.contains(&"other"),
            "{names:?}"
        );
    });
}

#[gpui::test]
fn host_remove_selected_deletes_and_rescans(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let a = fx.add_worktree("clean-a");
    let b = fx.add_worktree("clean-b");
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    let main = fx.root().to_path_buf();
    view.update_in(cx, |app, _window, cx| {
        app.toggle_host_selection(a.clone(), cx);
        app.toggle_host_selection(b.clone(), cx);
        // Rows never select main; even if it were selected it is not offered.
        app.host.as_mut().unwrap().selected.insert(main.clone());
    });
    cx.simulate_keystrokes(&ui::keystroke("cmd-backspace"));

    view.read_with(cx, |app, _| {
        assert_eq!(
            confirm_names(app),
            BTreeSet::from(["clean-a".to_string(), "clean-b".to_string()])
        );
        let Some(HostDialog::Confirm(state)) = &app.host_dialog else {
            unreachable!();
        };
        assert_eq!(state.kind, hosts::ConfirmKind::Remove);
        assert!(state
            .groups
            .iter()
            .flat_map(|(_, entries)| entries)
            .all(|(c, size)| !c.delete_branch && size.is_some()));
    });

    view.update_in(cx, |app, _window, cx| app.confirm_host_dialog(cx));
    cx.run_until_parked();

    assert!(!a.exists());
    assert!(!b.exists());
    assert!(
        fx.branch_exists("clean-a") && fx.branch_exists("clean-b"),
        "Remove never deletes branches"
    );
    view.read_with(cx, |app, _| {
        assert!(app.host_dialog.is_none());
        assert!(app.removing_hosts.is_empty());
        let shown = shown_host(app);
        assert!(!shown.scanning);
        assert_eq!(shown.selected, BTreeSet::from([main.clone()]));
        assert!(host_worktree(app, "clean-a").is_none());
        assert!(host_worktree(app, "clean-b").is_none());
        assert!(host_worktree(app, "feature-x").is_some());
        let status = app.status.as_ref().unwrap();
        assert!(!status.error, "{}", status.text);
        assert!(
            status
                .text
                .starts_with("removed 2 worktrees on box · freed ~"),
            "{}",
            status.text
        );
    });
}

#[gpui::test]
fn host_cleanup_removes_merged_and_skips_dirty_without_force(cx: &mut TestAppContext) {
    let fx = Fixture::new(); // feature-x is new, so it is never offered
    let done = fx.add_merged_worktree("done");
    let dirty = fx.add_merged_worktree("done-dirty");
    fx.write_untracked(&dirty, "scratch.txt", "uncommitted\n");
    let solo = fx.sibling_repo("solo");
    // Detached from `main`'s tip, then committed into: its HEAD is now a
    // descendant of `origin/main`, not merged into it. Clean Up must leave
    // it alone — removing it would strand that commit unreachable.
    let detached = fx.worktree_path("detached-unmerged");
    git(
        fx.root(),
        &["worktree", "add", "--detach", detached.to_str().unwrap()],
    );
    std::fs::write(detached.join("extra.txt"), "extra\n").unwrap();
    git(&detached, &["add", "."]);
    git(&detached, &["commit", "-m", "diverge"]);
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.open_host_cleanup(&solo, window, cx)
    });
    view.read_with(cx, |app, _| {
        assert!(app.host_dialog.is_none());
        let status = app.status.as_ref().unwrap();
        assert_eq!(status.text, "nothing to clean up in solo");
        assert!(!status.error);
    });

    view.update_in(cx, |app, window, cx| {
        app.open_host_cleanup(fx.root(), window, cx)
    });
    view.read_with(cx, |app, _| {
        let names = confirm_names(app);
        assert_eq!(
            names,
            BTreeSet::from(["done".to_string(), "done-dirty".to_string()]),
            "the unmerged detached worktree must not be a candidate: {names:?}"
        );
    });

    view.update_in(cx, |app, _window, cx| app.confirm_host_dialog(cx));
    cx.run_until_parked();

    assert!(!done.exists());
    assert!(
        !fx.branch_exists("done"),
        "Clean Up deletes merged branches"
    );
    assert!(dirty.is_dir(), "a dirty worktree survives without force");
    assert!(fx.branch_exists("done-dirty"));
    assert!(
        detached.is_dir(),
        "an unmerged detached worktree survives Clean Up"
    );
    view.read_with(cx, |app, _| {
        assert!(app.host_dialog.is_none());
        let status = app.status.as_ref().unwrap();
        assert!(status.error, "{}", status.text);
        assert!(
            status.text.starts_with("removed 1 worktree on box"),
            "{}",
            status.text
        );
        assert!(
            status.text.contains("failed: done-dirty: "),
            "{}",
            status.text
        );
        assert!(host_worktree(app, "done").is_none());
        assert!(host_worktree(app, "done-dirty").is_some());
    });
}

#[gpui::test]
fn host_view_keys_inert_and_ssh_failure_shown(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("enter down cmd-e cmd-c"));
    view.read_with(cx, |app, _| {
        assert!(!app.overlay_open(), "no dialog may open");
        assert!(app.selected.is_none() && app.rows.is_empty());
        assert!(app.status.is_none());
        assert!(app.host.is_some());
    });

    let before = view.read_with(cx, |app, _| app.generation);
    cx.simulate_keystrokes(&ui::keystroke("cmd-r"));
    assert_eq!(view.read_with(cx, |app, _| app.generation), before + 1);
    cx.run_until_parked();

    let before = view.read_with(cx, |app, _| app.generation);
    view.update_in(cx, |app, window, cx| {
        app.window_active = false;
        app.on_window_activation(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |app, _| app.generation),
        before,
        "focusing the window never starts a scan"
    );

    let feature = fx.worktree_path("feature-x");
    view.update_in(cx, |app, _window, cx| {
        app.toggle_host_selection(feature.clone(), cx)
    });
    cx.simulate_keystrokes(&ui::keystroke("escape"));
    view.read_with(cx, |app, _| {
        assert!(
            shown_host(app).selected.is_empty(),
            "Escape clears the selection"
        );
    });

    fx.fake_ssh("echo 'Permission denied (publickey).' >&2\nexit 255");
    cx.simulate_keystrokes(&ui::keystroke("cmd-r"));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        let shown = shown_host(app);
        assert!(!shown.scanning);
        let error = shown.error.as_deref().expect("the ssh failure is shown");
        assert!(
            error.starts_with("box: Permission denied (publickey).\nNext step: ")
                && error.contains("ssh-copy-id box-alias"),
            "{error}"
        );
        assert_eq!(
            shown.repos.as_ref().map(Vec::len),
            Some(1),
            "the last listing stays"
        );
    });

    fx.fake_ssh(LOCAL_SSH);
    view.update_in(cx, |app, _window, cx| app.scan_host(cx));
    cx.run_until_parked();
    view.read_with(cx, |app, _| assert_eq!(shown_host(app).error, None));
}

#[gpui::test]
fn host_remove_respects_repo_protected_branches(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    std::fs::write(
        fx.root().join(".worktree.toml"),
        "[prune]\nprotected_branches = [\"main\", \"keep\"]\n",
    )
    .unwrap();
    let keep = fx.add_worktree("keep");
    let other = fx.add_worktree("other");
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| {
        app.toggle_host_selection(keep.clone(), cx);
        app.toggle_host_selection(other.clone(), cx);
    });
    cx.simulate_keystrokes(&ui::keystroke("cmd-backspace"));

    view.read_with(cx, |app, _| {
        assert_eq!(
            confirm_names(app),
            BTreeSet::from(["other".to_string()]),
            "the repository's own .worktree.toml protects 'keep', overriding the built-in default list"
        );
    });
}

/// Regression test for a race where a host removal's own `busy` flag lived
/// on `HostView`: leaving the host for a repository and coming back rebuilds
/// `HostView` from scratch, so a fresh `busy = false` let a second removal
/// start while the first was still running on the host. The fix moves the
/// flag to `WtmApp::removing_hosts`, keyed by host name, which survives the
/// `HostView` being dropped and recreated.
///
/// Deliberately does not use a sleeping fake ssh to create the race: a
/// `cx.spawn` future's `this.update(...)` continuation cannot run until the
/// test dispatcher is driven (`run_until_parked`/keystrokes that pump it),
/// regardless of how fast the real ssh subprocess finishes on its own
/// thread. Simply never parking between starting the removal and probing
/// `removing_hosts` is enough to observe it "still running", deterministically.
#[gpui::test]
fn host_removal_stays_busy_after_leaving_and_returning(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let a = fx.add_worktree("clean-a");
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| {
        app.toggle_host_selection(a.clone(), cx);
    });
    cx.simulate_keystrokes(&ui::keystroke("cmd-backspace"));
    view.read_with(cx, |app, _| {
        assert!(matches!(app.host_dialog, Some(HostDialog::Confirm(_))));
    });

    // Start the removal, but never park: its completion callback cannot run
    // until the executor is driven, so the app stays exactly as
    // `confirm_host_dialog` leaves it synchronously.
    view.update_in(cx, |app, _window, cx| app.confirm_host_dialog(cx));
    view.read_with(cx, |app, _| {
        assert!(app.removing_hosts.contains("box"));
    });

    // Leave the host for the repository — this drops the `HostView` that
    // used to carry `busy` — and come back to a brand new one.
    view.update_in(cx, |app, _window, cx| {
        app.select_repo(fx.root().to_path_buf(), cx);
        app.select_host(fx.host(), cx);
        app.toggle_host_selection(a.clone(), cx);
    });

    view.update_in(cx, |app, window, cx| app.open_host_remove(window, cx));
    view.read_with(cx, |app, _| {
        assert!(
            app.host_dialog.is_none(),
            "a second removal must be refused while the host is still in removing_hosts"
        );
        assert!(app.removing_hosts.contains("box"));
    });

    // Now let the first removal actually finish.
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(
            app.removing_hosts.is_empty(),
            "the finished removal must clear its name from the set"
        );
    });
}

// ---------------------------------------------------------------------
// 15. Virtualized views (diff view, file browser, logs, remote hosts)
// ---------------------------------------------------------------------

#[gpui::test]
fn virtualized_changes_tab_renders_10000_line_diff_and_toggles_collapse(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let diffs: Vec<data::FileDiff> = (0..10)
        .map(|f| {
            let lines: Vec<data::DiffLine> = (1..=1000u32)
                .map(|n| data::DiffLine {
                    kind: if n % 2 == 0 {
                        data::DiffLineKind::Added
                    } else {
                        data::DiffLineKind::Context
                    },
                    text: format!("    let line_{n} = {f} + {n};"),
                    old_lineno: Some(n),
                    new_lineno: Some(n),
                })
                .collect();
            data::FileDiff {
                path: format!("src/big_{f}.rs"),
                status: data::FileStatus::Modified,
                hunks: vec![data::DiffHunk {
                    header: format!("@@ -1,1000 +1,1000 @@ mod big_{f}"),
                    lines,
                }],
                binary: false,
                truncated: false,
            }
        })
        .collect();

    view.update_in(cx, |app, _window, cx| {
        app.detail_tab = DetailTab::Changes;
        app.changes_rows = diff_view::flatten_diffs(&diffs, &app.collapsed_diffs);
        app.changes = ChangesState::Loaded(diffs);
        cx.notify();
    });

    // Paint the window with 10,029 flattened diff rows in `uniform_list`.
    let start = std::time::Instant::now();
    cx.run_until_parked();
    let render_elapsed = start.elapsed();

    view.read_with(cx, |app, _| {
        assert_eq!(app.changes_rows.len(), 10_029);
    });
    assert!(
        render_elapsed < Duration::from_secs(2),
        "virtualized 10k-line diff paint should stay fast, took {render_elapsed:?}"
    );

    // Collapsing one 1,000-line file drops its hunk header + 1,000 lines (1,001 rows).
    view.update_in(cx, |app, _window, cx| {
        app.toggle_diff_collapsed("src/big_0.rs".to_string(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.changes_rows.len(), 10_029 - 1_001);
        assert!(app.collapsed_diffs.contains("src/big_0.rs"));
    });

    // Expanding it restores all 10,029 rows.
    view.update_in(cx, |app, _window, cx| {
        app.toggle_diff_collapsed("src/big_0.rs".to_string(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.changes_rows.len(), 10_029);
        assert!(!app.collapsed_diffs.contains("src/big_0.rs"));
    });
}

// ---------------------------------------------------------------------
// 21. Performance & caching regressions (PR G3)
// ---------------------------------------------------------------------

#[gpui::test]
fn targeted_watcher_event_refreshes_single_worktree_without_full_reload(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let clean = fx.add_worktree("clean-target");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let gen_before = view.read_with(cx, |app, _| {
        let row = app
            .rows
            .iter()
            .find(|r| r.path == clean)
            .expect("clean-target row");
        assert_eq!(row.status.as_ref().map(|s| s.dirty_count), Some(0));
        app.generation
    });

    // Select clean-target so we verify its detail panel refreshes too.
    let clean_ix = view.read_with(cx, |app, _| {
        app.rows.iter().position(|r| r.path == clean).unwrap()
    });
    view.update_in(cx, |app, _window, cx| app.select(clean_ix, cx));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.details.as_ref().and_then(|d| d.dirty_total), Some(0));
    });

    // Dirty only `clean-target` and fire a targeted WatchEvent::WorktreeDirty.
    fx.write_untracked(&clean, "edited.txt", "dirty\n");
    view.update_in(cx, |app, _window, cx| {
        app.on_watcher_event(WatchEvent::WorktreeDirty(clean.clone()), cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.generation, gen_before,
            "targeted single-worktree refresh must NOT trigger a full N-worktree reload"
        );
        let row = app
            .rows
            .iter()
            .find(|r| r.path == clean)
            .expect("clean-target row");
        assert_eq!(row.status.as_ref().map(|s| s.dirty_count), Some(1));
        assert_eq!(
            app.details.as_ref().and_then(|d| d.dirty_total),
            Some(1),
            "selected worktree's detail panel must reflect the updated dirty count"
        );
    });
}

#[gpui::test]
fn detail_panel_hidden_skips_loads_and_lru_cache_restores_synchronously(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let prefs = Prefs {
        detail_panel_visible: false,
        ..Default::default()
    };
    let (view, cx) = open_app_with_prefs(cx, Some(repo), prefs);
    cx.run_until_parked();

    // Hidden panel: nothing should have loaded.
    view.read_with(cx, |app, _| {
        assert!(!app.detail_panel_visible);
        assert!(app.details.is_none());
        assert!(app.changes_path.is_none());
        assert!(app.file_trees.is_empty());
    });

    // Reopen panel -> Details loads immediately.
    view.update_in(cx, |app, window, cx| {
        app.on_toggle_detail_panel(&ToggleDetailPanel, window, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(app.detail_panel_visible);
        assert!(app.details.is_some());
        assert_eq!(app.detail_cache.len(), 1);
    });

    // Switch to Changes tab on feature-x -> loads Changes and caches it.
    let feature_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap()
    });
    let main_ix = view.read_with(cx, |app, _| {
        app.rows.iter().position(|r| r.is_main).unwrap()
    });
    view.update_in(cx, |app, _window, cx| app.select(feature_ix, cx));
    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(matches!(app.changes, ChangesState::Loaded(_)));
        assert!(!app.changes_rows.is_empty());
        assert_eq!(app.detail_cache.len(), 2);
    });

    // Switch away to main, then back to feature-x WITHOUT parking: LRU cache
    // must restore Details, Changes, and flattened `changes_rows` synchronously in 0ms.
    view.update_in(cx, |app, _window, cx| {
        app.select(main_ix, cx);
        app.select(feature_ix, cx);
    });
    view.read_with(cx, |app, _| {
        assert!(
            app.details.is_some(),
            "LRU cache must restore details synchronously on switch back"
        );
        assert!(
            matches!(app.changes, ChangesState::Loaded(ref d) if d.iter().any(|f| f.path == "scratch.txt")),
            "LRU cache must restore changes synchronously on switch back"
        );
        assert!(
            !app.changes_rows.is_empty(),
            "LRU cache hit must rebuild flattened virtualized changes_rows synchronously"
        );
    });
}

#[gpui::test]
fn file_browser_reuses_cached_status_map_across_expanded_directories(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let feature = fx.worktree_path("feature-x");
    std::fs::create_dir_all(feature.join("src")).unwrap();
    std::fs::write(feature.join("src/lib.rs"), "pub fn hi() {}\n").unwrap();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let feature_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap()
    });
    view.update_in(cx, |app, _window, cx| app.select(feature_ix, cx));
    cx.simulate_keystrokes(&ui::keystroke("cmd-2"));
    cx.run_until_parked();

    let ptr_before = view.read_with(cx, |app, _| {
        let tree = app.file_trees.get(&feature).expect("file tree");
        Arc::as_ptr(&tree.status_by_path().expect("cached status map"))
    });

    // Expanding a subdirectory reuses the exact same cached Arc status map.
    view.update_in(cx, |app, _window, cx| {
        app.toggle_file_dir(PathBuf::from("src"), cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let tree = app.file_trees.get(&feature).expect("file tree");
        let ptr_after = Arc::as_ptr(&tree.status_by_path().expect("cached status map"));
        assert_eq!(
            ptr_before, ptr_after,
            "expanding a subdirectory must reuse the cached status_by_path Arc"
        );
        assert!(matches!(
            tree.dir_state(Path::new("src")),
            Some(file_browser::DirState::Loaded(entries)) if entries.iter().any(|e| e.name == "lib.rs")
        ));
    });
}

#[gpui::test]
fn activation_within_cooldown_skips_reload_unless_stale(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let gen_before = view.read_with(cx, |app, _| app.generation);
    cx.deactivate_window();
    // Only 500ms elapsed (< 2s cooldown) and not stale -> must NOT reload.
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.generation, gen_before,
            "quick alt-tab within 2s cooldown must not trigger a full reload"
        );
    });

    // Marking stale while inactive overrides the cooldown immediately.
    cx.deactivate_window();
    view.update_in(cx, |app, _window, cx| app.on_watcher_change(cx));
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.generation,
            gen_before + 1,
            "stale repo must still reload immediately on activation"
        );
    });
}

#[gpui::test]
fn cached_host_view_reuses_scan_instantly_on_switch_back(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let extra_wt = fx.add_worktree("wt-external-cli");
    let ssh_counter = fx.base.join("ssh-count");
    fx.fake_ssh(&format!(
        "echo 1 >> '{}'\n{}",
        ssh_counter.display(),
        LOCAL_SSH
    ));
    let host = fx.host();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // First visit scans the host (Pass 1 + Pass 2 sizes-only = 2 SSH calls).
    view.update_in(cx, |app, _window, cx| app.select_host(host.clone(), cx));
    cx.run_until_parked();
    let calls_after_first = std::fs::read_to_string(&ssh_counter)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(calls_after_first, 2, "Pass 1 + Pass 2 sizes-only = 2 calls");

    // Switch back to local repo, then remove a worktree externally via CLI.
    view.update_in(cx, |app, _window, cx| {
        app.select_repo(fx.root().to_path_buf(), cx);
    });
    cx.run_until_parked();
    git(
        fx.root(),
        &["worktree", "remove", "--force", extra_wt.to_str().unwrap()],
    );

    // Returning to the host restores cached rows/sizes synchronously (0ms)
    // AND kicks off a background stale-while-revalidate refresh.
    view.update_in(cx, |app, _window, cx| app.select_host(host.clone(), cx));
    view.read_with(cx, |app, _| {
        let shown = shown_host(app);
        assert!(
            shown.scanning && shown.sized,
            "returning to a cached host must display cached sizes immediately while refreshing in the background"
        );
        assert!(shown.repos.as_ref().is_some_and(|r| !r.is_empty()));
        assert!(
            !shown.display_rows.is_empty(),
            "returning to a cached host must populate virtualized display_rows immediately"
        );
    });
    cx.run_until_parked();

    // After the background refresh finishes, the external CLI removal is reflected.
    view.read_with(cx, |app, _| {
        let shown = shown_host(app);
        assert!(!shown.scanning && shown.sized);
        let still_listed = shown
            .repos
            .as_ref()
            .unwrap()
            .iter()
            .flat_map(|r| &r.worktrees)
            .any(|w| w.info.path == extra_wt);
        assert!(
            !still_listed,
            "stale-while-revalidate refresh must pick up external CLI worktree removals"
        );
    });
}

#[gpui::test]
fn host_remove_batches_multiple_repos_into_single_ssh_call(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second_repo = fx.sibling_repo("second");
    let wt_a = fx.add_worktree("wt-a");
    let wt_b = fx.base.join("second-worktrees").join("wt-b");
    git(
        &second_repo,
        &["worktree", "add", wt_b.to_str().unwrap(), "-b", "wt-b"],
    );

    let ssh_counter = fx.base.join("ssh-batch-count");
    fx.fake_ssh(&format!(
        "echo 1 >> '{}'\n{}",
        ssh_counter.display(),
        LOCAL_SSH
    ));
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| {
        app.toggle_host_selection(wt_a.clone(), cx);
        app.toggle_host_selection(wt_b.clone(), cx);
    });
    cx.simulate_keystrokes(&ui::keystroke("cmd-backspace"));

    // Reset counter right before confirming the multi-repo removal.
    let _ = std::fs::remove_file(&ssh_counter);
    view.update_in(cx, |app, _window, cx| app.confirm_host_dialog(cx));
    cx.run_until_parked();

    assert!(!wt_a.exists());
    assert!(!wt_b.exists());
    let total_calls = std::fs::read_to_string(&ssh_counter)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        total_calls, 4,
        "2-repo removal must use 1 call to read the protected branches again and 1 batched removal (+ 2 for follow-up Pass 1/2), not separate calls per repo"
    );
}

#[gpui::test]
fn rapid_keyboard_navigation_debounces_and_cancels_intermediate_detail_loads(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    fx.add_worktree("wt-alpha");
    fx.add_worktree("wt-beta");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    // Press Down twice rapidly without letting the 60ms debounce elapse.
    view.update_in(cx, |app, window, cx| {
        app.on_select_next(&SelectNext, window, cx);
        app.on_select_next(&SelectNext, window, cx);
    });
    cx.run_until_parked();

    // Before the 60ms debounce timer elapses, details have NOT started loading
    // for the uncached destination row.
    view.read_with(cx, |app, _| {
        assert!(
            app.details.is_none(),
            "debounced keyboard navigation must wait ~60ms before launching git2 detail loads"
        );
    });

    // Advance past the 60ms debounce -> ONLY the final selected row loads.
    cx.executor().advance_clock(Duration::from_millis(80));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(
            app.details.is_some(),
            "details must load once the 60ms debounce settles"
        );
        // Initial main + final row = 2 cache entries (intermediate skipped!).
        assert_eq!(
            app.detail_cache.len(),
            2,
            "intermediate row passed over during rapid ↓ must never have loaded into cache"
        );
    });
}

#[gpui::test]
fn selecting_file_in_files_tab_slices_synchronously_from_loaded_changes(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    let feature_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap()
    });
    view.update_in(cx, |app, _window, cx| app.select(feature_ix, cx));
    // Load Changes first.
    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    cx.run_until_parked();

    // Switch to Files and select `scratch.txt` WITHOUT parking: must slice
    // synchronously in 0ms from `ChangesState::Loaded` and flatten rows.
    view.update_in(cx, |app, _window, cx| {
        app.select_tree_file(PathBuf::from("scratch.txt"), cx);
    });
    view.read_with(cx, |app, _| {
        assert!(
            matches!(
                &app.selected_file_diff,
                SelectedFileDiff::Changed(rows)
                    if matches!(
                        rows.first(),
                        Some(diff_view::DiffDisplayRow::FileHeader { path, .. })
                            if path.as_ref() == "scratch.txt"
                    )
            ),
            "selecting a changed file must slice synchronously from already-loaded Changes"
        );
        assert!(
            app.file_diff_task.is_none(),
            "no background diff task should be spawned on a cache/Changes hit"
        );
    });
}

#[gpui::test]
fn rapid_selection_on_files_tab_does_not_leave_cancelled_worktree_stuck_loading(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let wt_b = fx.add_worktree("wt-b");
    fx.add_worktree("wt-c");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    // Open Files tab on worktree A (main) and let A finish loading.
    cx.simulate_keystrokes(&ui::keystroke("cmd-2"));
    cx.run_until_parked();

    let (ix_b, ix_c) = view.read_with(cx, |app, _| {
        let b = app
            .rows
            .iter()
            .position(|r| r.display_name() == "wt-b")
            .unwrap();
        let c = app
            .rows
            .iter()
            .position(|r| r.display_name() == "wt-c")
            .unwrap();
        (b, c)
    });

    // Rapid A -> B -> C without letting B's dir load complete: cancelling B's
    // tasks must clear B's `DirState::Loading` entry so B is not wedged.
    view.update_in(cx, |app, _window, cx| {
        app.select(ix_b, cx);
        app.select(ix_c, cx);
    });
    view.read_with(cx, |app, _| {
        if let Some(tree) = app.file_trees.get(&wt_b) {
            assert!(
                !matches!(
                    tree.dir_state(Path::new("")),
                    Some(crate::file_browser::DirState::Loading)
                ),
                "cancelling B's dir load on switch to C must clear DirState::Loading"
            );
        }
    });
    cx.run_until_parked();

    // Now select B again and let it settle: B must load cleanly instead of
    // remaining stuck in "Loading files…".
    view.update_in(cx, |app, _window, cx| {
        app.select(ix_b, cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let tree = app
            .file_trees
            .get(&wt_b)
            .expect("B must have a file tree entry");
        assert!(
            matches!(
                tree.dir_state(Path::new("")),
                Some(crate::file_browser::DirState::Loaded(_))
            ),
            "re-selecting B after a cancelled load must finish loading root entries"
        );
        assert!(
            !tree.flat_rows().is_empty(),
            "B's loaded file tree must expose visible rows"
        );
    });
}

#[gpui::test]
fn failed_open_repo_does_not_orphan_inflight_listing_and_reload_does_not_drop_repo_click(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let other = fx.sibling_repo("other");
    let missing = fx.base.join("does-not-exist-repo");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // 1. Start a reload on the active repo, then click a missing sidebar repo
    // while that listing is in flight. `select_repo` uses `open_generation`,
    // not `generation`, so the active listing finishes cleanly instead of
    // leaving `loading`/`awaiting_status` wedged forever.
    view.update_in(cx, |app, _window, cx| {
        app.reload(cx);
        assert!(app.loading);
        app.select_repo(missing.clone(), cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(
            !app.loading,
            "in-flight listing must not stay wedged loading"
        );
        assert!(
            !app.awaiting_status,
            "in-flight listing must not stay wedged awaiting_status"
        );
        assert_eq!(app.active.as_ref().unwrap().path(), fx.root());
        assert!(
            app.status.as_ref().is_some_and(|s| s.error),
            "failed open must report an error status"
        );
    });

    // 2. Click a valid sidebar repo while a watcher/⌘R reload fires in the
    // same turn: `reload` bumps `generation`, not `open_generation`, so the
    // user's repo click still activates `other`.
    view.update_in(cx, |app, _window, cx| {
        app.select_repo(other.clone(), cx);
        app.reload(cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.active.as_ref().unwrap().path(),
            other.as_path(),
            "a concurrent reload must not silently drop a pending select_repo"
        );
        assert!(!app.loading);
    });
}

#[gpui::test]
fn full_reload_refreshes_cached_remote_urls_after_external_git_remote_change(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(
            app.active
                .as_ref()
                .unwrap()
                .remote_branch_url("main")
                .is_none(),
            "fixture starts with no origin remote"
        );
    });

    // Simulate an external CLI `git remote add origin ...` followed by a
    // watcher RefsChanged / full reload.
    git(
        fx.root(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/wtm-demo.git",
        ],
    );
    view.update_in(cx, |app, _window, cx| {
        app.on_watcher_event(WatchEvent::RefsChanged, cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.active
                .as_ref()
                .unwrap()
                .remote_branch_url("main")
                .as_deref(),
            Some("https://github.com/example/wtm-demo/tree/main"),
            "full reload must refresh cached remote_urls on OpenRepo"
        );
    });
}

#[cfg(windows)]
#[gpui::test]
fn watcher_stays_paused_until_every_overlapping_removal_ends(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, cx| {
        app.pause_watch_for_removal();
        app.pause_watch_for_removal();
        app.resume_watch_after_removal(cx);
        assert_eq!(app.watch_pauses, 1, "one removal is still running");
        app.resume_watch_after_removal(cx);
        assert_eq!(app.watch_pauses, 0);
        app.resume_watch_after_removal(cx);
        assert_eq!(app.watch_pauses, 0, "an unpaired resume must not underflow");
    });
}

#[gpui::test]
fn open_prune_dialog_include_finished_ticks_only_categories_with_finished_worktrees(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    let make_row =
        |name: &str, missing: bool, merged: bool, gone: bool, dirty: bool| WorktreeInfo {
            name: name.into(),
            path: fx.root().join(name),
            branch: Some(name.into()),
            head: Some("1234567".into()),
            is_main: false,
            is_missing: missing,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status: Some(wtm::model::WorktreeStatus {
                dirty,
                dirty_count: usize::from(dirty),
                merged,
                upstream_gone: gone,
                unique_commits: Some(0),
                ..Default::default()
            }),
        };

    // Case 1: 1 missing worktree + 1 dirty gone worktree (not finished).
    // `include_finished` must leave both `merged` and `gone` unchecked.
    view.update_in(cx, |app, window, cx| {
        app.rows = vec![
            make_row("missing-wt", true, false, false, false),
            make_row("dirty-gone", false, false, true, true),
        ];
        app.on_rows_changed(cx);
        assert_eq!(app.cached_finished_count, 1);
        app.open_prune_dialog(true, window, cx);
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("expected Prune dialog");
        };
        assert!(!state.merged, "no finished merged worktree exists");
        assert!(!state.gone, "dirty gone worktree is not finished");
        assert_eq!(state.candidates.len(), 1);
        assert_eq!(state.candidates[0].info.name, "missing-wt");
    });

    // Case 2: 1 finished merged worktree + 1 dirty gone worktree (not finished).
    // `include_finished` must tick `merged` only, not `gone`.
    view.update_in(cx, |app, window, cx| {
        app.dialog = None;
        app.rows = vec![
            make_row("done-merged", false, true, false, false),
            make_row("dirty-gone", false, false, true, true),
        ];
        app.on_rows_changed(cx);
        assert_eq!(app.cached_finished_count, 1);
        app.open_prune_dialog(true, window, cx);
    });
    view.read_with(cx, |app, _| {
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("expected Prune dialog");
        };
        assert!(state.merged, "finished merged worktree should tick merged");
        assert!(!state.gone, "dirty gone worktree must not tick gone");
        assert_eq!(state.candidates.len(), 1);
        assert_eq!(state.candidates[0].info.name, "done-merged");
    });
}

#[gpui::test]
fn overview_scroll_resets_on_selection_change_and_stays_on_in_place_reload(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    for ix in 0..8 {
        let name = format!("changed-{ix}.txt");
        fx.write_untracked(&fx.worktree_path("feature-x"), &name, "changed\n");
    }
    let (view, cx) = open_app(cx, Some(fx.open()));
    // Small enough that the page has something to scroll.
    cx.simulate_resize(gpui::size(px(820.0), px(520.0)));
    cx.run_until_parked();

    let (main_ix, feature_ix) = view.read_with(cx, |app, _| {
        (
            app.rows.iter().position(|r| r.is_main).unwrap(),
            app.rows
                .iter()
                .position(|r| r.display_name() == "feature-x")
                .unwrap(),
        )
    });
    view.update_in(cx, |app, _window, cx| app.select(feature_ix, cx));
    cx.run_until_parked();
    // The bottom of the page, where any loss of height moves it. Coffee has no
    // layout in tests and reports no overflow, so there it is just 120.
    let scrolled = view.update_in(cx, |app, _window, cx| {
        let overflow = f32::from(app.overview_scroll.max_offset().y);
        let scrolled = px(-overflow.max(120.0));
        app.overview_scroll
            .set_offset(gpui::point(px(0.0), scrolled));
        cx.notify();
        scrolled
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.overview_scroll.offset().y, scrolled);
    });

    // In-place reload of the same worktree keeps the scroll position.
    view.update_in(cx, |app, _window, cx| app.reload(cx));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.overview_scroll.offset().y, scrolled);
    });

    // Selecting a different worktree resets Overview scroll back to the top.
    view.update_in(cx, |app, _window, cx| app.select(main_ix, cx));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.overview_scroll.offset().y, px(0.0));
    });
}

/// The Overview keeps its old contents while a refresh loads the new ones, but
/// the tab's count must agree with the row and the notes, which are new already.
#[gpui::test]
fn changes_tab_counts_the_new_status_while_a_refresh_loads(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let clean = fx.add_worktree("clean-target");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    view.update_in(cx, |app, _window, cx| {
        let ix = app.rows.iter().position(|r| r.path == clean).unwrap();
        app.select(ix, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.changes_tab_label(), "Changes (0)");
    });

    fx.write_untracked(&clean, "edited.txt", "dirty\n");
    view.update_in(cx, |app, _window, cx| {
        app.on_watcher_event(WatchEvent::WorktreeDirty(clean.clone()), cx);
    });
    run_until(cx, &view, |app: &WtmApp| {
        let status = app.selected_row().and_then(|row| row.status.as_ref());
        status.is_some_and(|s| s.dirty_count == 1)
    });
    view.read_with(cx, |app, _| {
        assert!(!app.details_loaded && app.details.is_some());
        assert_eq!(app.changes_tab_label(), "Changes (1)");
    });

    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(app.details_loaded);
        assert_eq!(app.changes_tab_label(), "Changes (1)");
    });
}

/// A folder can get another branch, or another worktree, between two reloads.
/// The commits and the upstream of the old one must not show under the new name.
#[gpui::test]
fn reload_drops_details_of_the_branch_that_was_in_the_same_folder(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let path = fx.add_worktree("old-branch");
    git(&path, &["commit", "--allow-empty", "-m", "old work"]);
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    view.update_in(cx, |app, _window, cx| {
        let ix = app.rows.iter().position(|r| r.path == path).unwrap();
        app.select(ix, cx);
    });
    cx.run_until_parked();
    let newest_commit = |app: &WtmApp| {
        let details = app.details.as_ref()?;
        Some(details.commits.first()?.summary.clone())
    };
    view.read_with(cx, |app, _| {
        assert_eq!(newest_commit(app).as_deref(), Some("old work"));
    });

    let folder = path.to_str().unwrap();
    git(fx.root(), &["worktree", "remove", folder]);
    git(
        fx.root(),
        &["worktree", "add", folder, "-b", "new-branch", "main"],
    );
    view.update_in(cx, |app, _window, cx| app.reload(cx));
    run_until(cx, &view, |app: &WtmApp| {
        let row = app.selected_row();
        row.is_some_and(|row| row.display_name() == "new-branch")
    });
    view.read_with(cx, |app, _| {
        assert!(!app.details_loaded);
        assert_eq!(newest_commit(app), None);
    });

    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(app.details_loaded);
        let newest = newest_commit(app);
        assert!(newest.is_some_and(|summary| summary != "old work"));
    });
}

#[gpui::test]
fn settings_scroll_resets_when_reopening_settings(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.on_open_settings(&OpenSettings, window, cx);
        // The one page that is longer than the sheet.
        app.show_settings_page(settings::SettingsPage::Shortcuts, cx);
        app.settings_scroll
            .set_offset(gpui::point(px(0.0), px(-180.0)));
    });
    view.read_with(cx, |app, _| {
        assert!(app.settings_open);
        assert_eq!(app.settings_scroll.offset().y, px(-180.0));
    });

    view.update_in(cx, |app, window, cx| {
        app.settings_open = false;
        app.on_open_settings(&OpenSettings, window, cx);
        // Before the next frame: GPUI would also move a short page to the top.
        assert_eq!(app.settings_scroll.offset().y, px(0.0));
    });
    view.read_with(cx, |app, _| {
        assert!(app.settings_open);
        assert_eq!(app.settings_scroll.offset().y, px(0.0));
    });
}

#[gpui::test]
fn switching_worktrees_on_changes_or_files_tab_skips_details_load_and_loads_on_return(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    let feature_ix = view.read_with(cx, |app, _| {
        app.rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap()
    });

    // Switch to Changes tab while on main, then select uncached feature-x.
    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    cx.run_until_parked();
    view.update_in(cx, |app, _window, cx| app.select(feature_ix, cx));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(app.detail_tab, DetailTab::Changes);
        assert!(matches!(app.changes, ChangesState::Loaded(_)));
        assert!(
            !app.details_loaded && app.details.is_none(),
            "selecting a worktree on the Changes tab must not redundantly load Overview details"
        );
    });

    // Returning to Overview loads details immediately.
    cx.simulate_keystrokes(&ui::keystroke("cmd-1"));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.detail_tab, DetailTab::Details);
        assert!(app.details_loaded && app.details.is_some());
    });
}

#[gpui::test]
fn apply_rows_with_status_clears_stale_details_when_selection_becomes_empty(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.details.is_some(), "initial worktree details loaded");
    });

    view.update_in(cx, |app, _window, cx| {
        let gen = app.generation;
        app.apply_rows(gen, Ok(Vec::new()), true, cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(app.selected.is_none());
        assert!(app.details_path.is_none());
        assert!(
            app.details.is_none(),
            "stale details must be cleared when a with-status reload leaves no selection"
        );
    });
}
