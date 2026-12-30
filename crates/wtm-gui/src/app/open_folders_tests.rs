//! Opening folders: from a later launch, the picker, or a drop. The picker
//! and the drop themselves cannot be driven headlessly, so these start at
//! `open_folders`, where every source meets.

use gpui::TestAppContext;

use super::integration_tests::{open_app, Fixture};
use super::*;

fn paths(app: &WtmApp) -> Vec<PathBuf> {
    app.repos.iter().map(|entry| entry.path.clone()).collect()
}

#[gpui::test]
fn a_folder_with_several_repositories_offers_them_together(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let code = fx.non_repo_dir("code");
    let alpha = fx.sibling_repo("code/alpha");
    let beta = fx.sibling_repo("code/clients/beta");
    fx.sibling_repo("code/node_modules/vendored");
    fx.sibling_repo("code/alpha/nested");
    fx.sibling_repo("code/a/b/c/d/too-deep");
    let (view, cx) = open_app(cx, None);

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![code], window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(matches!(app.dialog, Some(Dialog::AddRepositories(_))));
        assert!(
            app.repos.is_empty(),
            "nothing is added before the user agrees"
        );
    });

    view.update_in(cx, |app, window, cx| {
        app.confirm_add_repositories(window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(paths(app), vec![alpha.clone(), beta.clone()]);
        assert_eq!(app.active.as_ref().unwrap().path(), alpha);
        assert!(app.dialog.is_none());
    });
    let saved: BTreeSet<PathBuf> = registry::load()
        .entries()
        .into_iter()
        .map(|e| e.path)
        .collect();
    assert_eq!(saved, BTreeSet::from([alpha, beta]));
}

#[gpui::test]
fn a_folder_with_one_repository_opens_it(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let code = fx.non_repo_dir("code");
    let only = fx.sibling_repo("code/only");
    let (view, cx) = open_app(cx, Some(fx.open()));

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![code], window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.active.as_ref().unwrap().path(), only);
        assert!(app.dialog.is_none());
    });
}

#[gpui::test]
fn several_chosen_repositories_are_added_without_asking_again(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let alpha = fx.sibling_repo("alpha");
    let beta = fx.sibling_repo("beta");
    let (view, cx) = open_app(cx, Some(fx.open()));

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![alpha.clone(), beta.clone()], window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(app.dialog.is_none());
        assert_eq!(paths(app), vec![alpha, beta, fx.root().to_path_buf()]);
        assert_eq!(app.active.as_ref().unwrap().path(), fx.root());
    });
}

#[gpui::test]
fn folders_inside_a_repository_open_that_repository(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let project = fx.sibling_repo("project");
    let inside = fx.non_repo_dir("project/src/deep");
    let (view, cx) = open_app(cx, Some(fx.open()));

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![inside], window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.active.as_ref().unwrap().path(), project);
    });

    let linked = fx.worktree_path("feature-x");
    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![linked], window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.active.as_ref().unwrap().path(), fx.root());
    });
}

/// `wtm` run in another project while a dialog is open: the dialog belongs to
/// the old project, so it must not stay on top of the new one.
#[gpui::test]
fn switching_project_from_outside_closes_the_old_projects_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second = fx.sibling_repo("second");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    view.update_in(cx, |app, window, cx| {
        app.on_open_settings(&OpenSettings, window, cx)
    });

    let current = fx.root().to_path_buf();
    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![current], window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(
            app.settings_open,
            "the project already shown changes nothing"
        )
    });

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![second.clone()], window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(!app.settings_open);
        assert_eq!(app.active.as_ref().unwrap().path(), second);
    });
}

/// The app keeps running on a Mac after its last window closes. A second
/// window must open on the same project, and hold the app's only state.
#[gpui::test]
fn a_closed_window_opens_again_on_the_last_project(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second = fx.sibling_repo("second");
    super::integration_tests::disable_watcher_for_tests();
    cx.update(|cx| {
        theme::init(cx);
        crate::show_window(vec![fx.root().to_path_buf()], cx);
    });
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);

    let window = cx.windows()[0].downcast::<WtmApp>().unwrap();
    let closed = window.root(cx).unwrap().downgrade();
    window
        .update(cx, |app, window, _| menus::close_window(app, window))
        .unwrap();
    cx.run_until_parked();
    assert!(cx.windows().is_empty());
    assert!(
        closed.upgrade().is_none(),
        "the closed window's state is gone"
    );

    cx.update(|cx| crate::show_window(Vec::new(), cx));
    cx.run_until_parked();
    let window = cx.windows()[0].downcast::<WtmApp>().unwrap();
    window
        .read_with(cx, |app, _| {
            assert_eq!(app.active.as_ref().unwrap().path(), fx.root())
        })
        .unwrap();

    cx.update(|cx| crate::show_window(vec![second.clone()], cx));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1, "a running window is reused");
    window
        .read_with(cx, |app, _| {
            assert_eq!(app.active.as_ref().unwrap().path(), second)
        })
        .unwrap();
}

/// Switching to another repository — whether via `open_folders` or via
/// `select_repo` / `begin_activate_repo` — must close every dialog or overlay
/// prepared for the previous repository so an operation prepared for project A
/// can never run against project B.
#[gpui::test]
fn switching_project_closes_every_overlay_and_resets_repo_state(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second = fx.sibling_repo("second");
    let third = fx.sibling_repo("third");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // Create dialog -> switched away via `open_folders`.
    view.update_in(cx, |app, window, cx| {
        app.on_new_worktree(&NewWorktree, window, cx);
        assert!(matches!(app.dialog, Some(Dialog::Create(_))));
        app.open_folders(vec![second.clone()], window, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(!app.overlay_open());
        assert_eq!(app.active.as_ref().unwrap().path(), second);
    });

    // Run Command + multi-select + pending_select -> switched away via `select_repo`.
    view.update_in(cx, |app, window, cx| {
        app.on_run_command(&RunCommand, window, cx);
        assert!(app.run_command.is_some());
        app.multi_selected.insert(0);
        app.pending_select = Some("stale-branch".to_string());
        app.select_repo(third.clone(), cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(app.run_command.is_none());
        assert!(app.multi_selected.is_empty());
        assert!(app.pending_select.is_none());
        assert_eq!(app.active.as_ref().unwrap().path(), third);
    });

    // BulkRemove, Palette, ContextMenu, and HostDialog must all close on `begin_activate_repo`.
    let repo_a = fx.open();
    view.update_in(cx, |app, window, cx| {
        app.bulk_remove = Some(BulkRemoveState {
            candidates: Vec::new(),
            force: false,
            busy: false,
            done: 0,
            error: None,
        });
        app.open_empty_space_context_menu(gpui::Point::default(), cx);
        app.begin_activate_repo(repo_a.clone(), cx);
        assert!(app.bulk_remove.is_none());
        assert!(!app.context_menu.is_open());

        app.on_open_palette(&OpenPalette, window, cx);
        assert!(app.palette.is_some());
        app.begin_activate_repo(data::open_repo(&second).unwrap(), cx);
        assert!(app.palette.is_none());

        app.open_add_host_dialog(window, cx);
        assert!(app.host_dialog.is_some());
        app.begin_activate_repo(repo_a.clone(), cx);
        assert!(app.host_dialog.is_none());

        app.editor_prompt = Some(editor::EditorPrompt {
            path: fx.root().to_path_buf(),
            problem: None,
        });
        assert!(app.overlay_open());
        app.begin_activate_repo(data::open_repo(&second).unwrap(), cx);
        assert!(app.editor_prompt.is_none());
        assert!(!app.overlay_open());
    });
}

/// Runs tasks only until the window is open, so what it queued is still waiting.
fn opened_window(cx: &mut TestAppContext) -> gpui::WindowHandle<WtmApp> {
    while cx.windows().is_empty() {
        assert!(cx.executor().tick(), "the window never opened");
    }
    cx.windows()[0].downcast::<WtmApp>().unwrap()
}

/// gpui opens a window on a later turn. A second launch or a menu action that
/// arrives before that uses the window that is opening.
#[gpui::test]
fn requests_while_the_window_opens_reach_it(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second = fx.sibling_repo("second");
    super::integration_tests::disable_watcher_for_tests();

    cx.update(|cx| {
        theme::init(cx);
        crate::show_window(vec![fx.root().to_path_buf()], cx);
        crate::show_window(vec![second.clone()], cx);
        crate::with_window(cx, |app, _, _| app.detail_tab = DetailTab::Changes);
    });
    cx.run_until_parked();

    assert_eq!(cx.windows().len(), 1);
    let window = cx.windows()[0].downcast::<WtmApp>().unwrap();
    window
        .read_with(cx, |app, _| {
            assert_eq!(app.active.as_ref().unwrap().path(), second);
            assert_eq!(app.detail_tab, DetailTab::Changes);
        })
        .unwrap();
}

/// Closing a window saves its frame and invalidates any earlier background
/// `prefs::save` from `begin_activate_repo`, and a closed window's stale save
/// can never overwrite a reopened window's newer preferences.
#[gpui::test]
fn closed_window_cannot_overwrite_newer_preferences(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second = fx.sibling_repo("second");
    super::integration_tests::disable_watcher_for_tests();

    cx.update(|cx| {
        theme::init(cx);
        crate::show_window(vec![fx.root().to_path_buf()], cx);
    });
    // Close BEFORE parking background tasks so Window 1's `begin_activate_repo`
    // background save is still queued when `close_window` saves the frame.
    let window1 = opened_window(cx);
    window1
        .update(cx, |app, window, _| menus::close_window(app, window))
        .unwrap();

    // Immediately reopen Window 2 on `second` and change appearance to Dark.
    cx.update(|cx| crate::show_window(vec![second.clone()], cx));
    let window2 = opened_window(cx);
    window2
        .update(cx, |app, window, cx| {
            app.set_appearance(Appearance::Dark, window, cx);
        })
        .unwrap();
    cx.run_until_parked();

    let saved = prefs::load();
    assert_eq!(saved.appearance, Appearance::Dark);
    assert_eq!(saved.last_repo.as_deref(), Some(second.as_path()));
    assert!(
        saved.window.is_some(),
        "window frame saved on close must survive"
    );
}

/// Global menu actions (`OpenSettings`, `ShowMainWindow`) must open the window
/// when none is open, and reuse it without re-entrancy failure when one is.
#[gpui::test]
fn menu_actions_work_with_and_without_an_open_window(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    super::integration_tests::disable_watcher_for_tests();

    cx.update(|cx| {
        theme::init(cx);
        cx.bind_keys(crate::registered_key_bindings());
        menus::init(cx);
    });

    // No window open: Settings opens the window and shows Settings.
    cx.update(|cx| cx.dispatch_action(&OpenSettings));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    let window = cx.windows()[0].downcast::<WtmApp>().unwrap();
    window
        .read_with(cx, |app, _| assert!(app.settings_open))
        .unwrap();

    // Close the window (clearing TestPlatform's active_window just as AppKit's
    // `NSWindow::close` clears `mainWindow`), then bring it back via ShowMainWindow.
    gpui::VisualTestContext::from_window(window.into(), cx).deactivate_window();
    window
        .update(cx, |app, window, _| menus::close_window(app, window))
        .unwrap();
    cx.run_until_parked();
    assert!(cx.windows().is_empty());

    cx.update(|cx| cx.dispatch_action(&menus::ShowMainWindow));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);

    // Window already open: ShowMainWindow reuses it rather than opening a second.
    cx.update(|cx| cx.dispatch_action(&menus::ShowMainWindow));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    let _ = fx;
}

/// Empty folder lists and re-opening the already-active repository must not
/// wipe an existing error status.
#[gpui::test]
fn empty_or_already_active_open_folders_preserves_error_status(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    let current = fx.root().to_path_buf();
    view.update_in(cx, |app, window, cx| {
        app.set_error("previous error", cx);
        app.open_folders(Vec::new(), window, cx);
        app.open_folders(vec![current], window, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        let status = app.status.as_ref().expect("error status should remain");
        assert!(status.error);
        assert_eq!(status.text, "previous error");
    });
}

/// Two launches close together: the last one decides what is shown, also when
/// it names the project that is already open.
#[gpui::test]
fn the_latest_request_wins(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second = fx.sibling_repo("second");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    let current = fx.root().to_path_buf();
    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![second], window, cx);
        app.open_folders(vec![current.clone()], window, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.active.as_ref().unwrap().path(), current);
        assert!(app.status.is_none(), "no search is left on screen");
    });
}
