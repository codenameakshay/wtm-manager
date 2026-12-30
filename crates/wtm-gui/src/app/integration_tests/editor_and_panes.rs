//! Open in Editor (asking, remembering, precedence) and the Files and Changes
//! tabs in a narrow window.

use gpui::{px, size};

use super::*;

/// An editor command that writes the path it is given to `out`.
fn recording_editor(out: &Path) -> String {
    let out = out.to_string_lossy().replace('\\', "/");
    format!("sh -c 'printf %s \"$0\" > \"{out}\"'")
}

fn clear_editor_variables() {
    // Safe to leave unset: every test that could read them holds the
    // fixture's environment lock.
    std::env::remove_var("VISUAL");
    std::env::remove_var("EDITOR");
}

/// Set `editor` in the config on disk, which a reload reads again.
fn set_config_editor(fx: &Fixture, command: &str) {
    let file = fx.root().join(".worktree.local.toml");
    std::fs::write(file, format!("editor = '''{command}'''\n")).unwrap();
}

#[gpui::test]
fn first_open_in_editor_asks_then_opens_and_remembers(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    clear_editor_variables();
    let out = tempfile::tempdir().unwrap();
    let opened = out.path().join("opened");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        let prompt = app.editor_prompt.as_ref().expect("nothing is set, so ask");
        assert_eq!(prompt.problem, None);
        assert!(app.overlay_open());
    });

    view.update_in(cx, |app, window, cx| {
        app.choose_editor(recording_editor(&opened), window, cx)
    });
    cx.run_until_parked();
    let path = std::fs::read_to_string(&opened).expect("the editor must have been started");
    assert_eq!(Path::new(&path), fx.root());
    assert_eq!(
        crate::prefs::load().editor,
        Some(recording_editor(&opened)),
        "the answer must be saved"
    );

    std::fs::remove_file(&opened).unwrap();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    view.read_with(cx, |app, _| assert!(app.editor_prompt.is_none()));
    assert!(opened.exists(), "the second press must open right away");
}

#[gpui::test]
fn typing_a_command_in_the_dialog_and_pressing_enter_opens(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    clear_editor_variables();
    let out = tempfile::tempdir().unwrap();
    let opened = out.path().join("opened");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        window.focus(&app.editor_input.focus_handle(cx), cx);
    });
    cx.simulate_input(&recording_editor(&opened));
    view.read_with(cx, |app, _| {
        assert_eq!(app.prefs.editor, None, "typing alone must store nothing");
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(opened.exists());
}

#[gpui::test]
fn escape_closes_the_editor_dialog_and_stores_nothing(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    clear_editor_variables();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |app, _| {
        assert!(!app.overlay_open());
        assert_eq!(app.prefs.editor, None);
    });
}

#[gpui::test]
fn the_app_setting_wins_over_the_config_and_can_be_cleared(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    clear_editor_variables();
    let out = tempfile::tempdir().unwrap();
    let (from_config, from_app) = (out.path().join("config"), out.path().join("app"));
    set_config_editor(&fx, &recording_editor(&from_config));
    let repo = fx.open();
    let prefs = Prefs {
        editor: Some(recording_editor(&from_app)),
        ..Prefs::default()
    };
    let (view, cx) = open_app_with_prefs(cx, Some(repo), prefs);
    cx.run_until_parked();

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(from_app.exists() && !from_config.exists());

    view.update_in(cx, |app, window, cx| app.set_editor(None, window, cx));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(from_config.exists());
}

#[gpui::test]
fn an_editor_that_cannot_start_leads_back_to_the_question(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    clear_editor_variables();
    set_config_editor(&fx, "definitely-not-a-real-wtm-editor");
    let repo = fx.open();
    let (view, cx) = open_app(cx, Some(repo));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        let prompt = app.editor_prompt.as_ref().expect("must ask");
        let problem = prompt.problem.as_deref().expect("must say why");
        assert!(
            problem.contains("definitely-not-a-real-wtm-editor"),
            "{problem}"
        );
    });
}

/// What is on screen: whether the sidebar shows, and the panel's width.
fn shown(view: &Entity<WtmApp>, cx: &mut VisualTestContext) -> (bool, Option<f32>) {
    view.update_in(cx, |app, window, _| {
        let panes = app.panes(window);
        (panes.sidebar, panes.detail)
    })
}

#[gpui::test]
fn files_and_changes_open_at_the_smallest_window(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.simulate_resize(size(px(820.0), px(520.0)));
    cx.run_until_parked();
    assert_eq!(shown(&view, cx), (true, None), "Details has no room at 820");

    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    cx.run_until_parked();
    assert_eq!(shown(&view, cx), (false, Some(528.0)));
    view.read_with(cx, |app, _| {
        assert!(matches!(app.changes, ChangesState::Loaded(_)));
        assert!(app.sidebar_visible, "the user's own choice must not change");
    });

    cx.simulate_resize(size(px(1000.0), px(520.0)));
    cx.simulate_keystrokes(&ui::keystroke("cmd-2"));
    assert_eq!(shown(&view, cx), (false, Some(640.0)));

    cx.simulate_resize(size(px(1180.0), px(520.0)));
    assert_eq!(shown(&view, cx), (true, Some(640.0)), "all three fit again");
}

#[gpui::test]
fn the_sidebar_shortcut_brings_the_sidebar_back_from_a_wide_tab(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.simulate_resize(size(px(1000.0), px(520.0)));
    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    assert_eq!(shown(&view, cx), (false, Some(640.0)));

    cx.simulate_keystrokes(&ui::keystroke("cmd-b"));
    assert_eq!(shown(&view, cx), (true, Some(320.0)));
    cx.simulate_keystrokes(&ui::keystroke("cmd-b"));
    assert_eq!(shown(&view, cx), (false, Some(320.0)));
}

#[gpui::test]
fn one_press_opens_and_closes_the_panel_in_a_narrow_window(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.simulate_resize(size(px(820.0), px(520.0)));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-i"));
    assert_eq!(shown(&view, cx), (true, Some(320.0)));
    cx.simulate_keystrokes(&ui::keystroke("cmd-2"));
    cx.simulate_keystrokes(&ui::keystroke("cmd-1"));
    assert_eq!(
        shown(&view, cx),
        (true, Some(320.0)),
        "going back to Details must not hide the panel"
    );
    cx.simulate_keystrokes(&ui::keystroke("cmd-i"));
    assert_eq!(shown(&view, cx), (true, None));
}

#[gpui::test]
fn failing_or_terminal_editor_chosen_in_dialog_is_not_saved(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    clear_editor_variables();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.choose_editor("definitely-not-a-real-wtm-editor".into(), window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, cx| {
        let prompt = app
            .editor_prompt
            .as_ref()
            .expect("must stay open on failure");
        assert!(prompt.problem.is_some());
        assert_eq!(app.prefs.editor, None, "failing choice must not be stored");
        assert_eq!(
            crate::prefs::load().editor,
            None,
            "failing choice must not be written to gui.json"
        );
        assert_eq!(
            app.editor_input.read(cx).value(),
            "definitely-not-a-real-wtm-editor",
            "the typed command stays in the field so the user can edit it"
        );
    });

    view.update_in(cx, |app, window, cx| {
        app.choose_editor("vim".into(), window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |app, cx| {
        let prompt = app.editor_prompt.as_ref().expect("vim must ask again");
        let problem = prompt.problem.as_deref().expect("must explain why");
        assert!(problem.contains("vim"), "{problem}");
        assert!(
            !problem.contains("Set in Settings"),
            "must not blame Settings for a command typed in the dialog: {problem}"
        );
        assert_eq!(app.prefs.editor, None);
        assert_eq!(crate::prefs::load().editor, None);
        assert_eq!(app.editor_input.read(cx).value(), "vim");
    });

    cx.simulate_keystrokes("escape");
    view.read_with(cx, |app, _| {
        assert!(!app.overlay_open());
        assert_eq!(app.prefs.editor, None);
        assert_eq!(crate::prefs::load().editor, None);
    });
}

#[gpui::test]
fn rapid_enter_presses_do_not_launch_editor_twice(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    clear_editor_variables();
    let out = tempfile::tempdir().unwrap();
    let log = out.path().join("launches");
    let log_str = log.to_string_lossy().replace('\\', "/");
    let prefs = Prefs {
        editor: Some(format!("sh -c 'printf x >> \"{log_str}\"'")),
        ..Prefs::default()
    };
    let (view, cx) = open_app_with_prefs(cx, Some(fx.open()), prefs);
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.on_open_selected(&OpenSelected, window, cx);
        app.on_open_selected(&OpenSelected, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        "x",
        "second press while an open is in flight must not launch twice"
    );

    // Another worktree is not held up by the first one.
    let other = fx.add_worktree("feature/other");
    std::fs::remove_file(&log).unwrap();
    view.update_in(cx, |app, window, cx| {
        app.on_open_selected(&OpenSelected, window, cx);
        app.open_path_in_editor(other, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "xx");
    std::fs::write(&log, "x").unwrap();

    // Once finished, pressing Enter again opens normally.
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "xx");
    view.read_with(cx, |app, _| assert!(app.opening_in_editor.is_empty()));
}

#[gpui::test]
fn sidebar_shortcut_opens_sidebar_in_one_press_when_hidden_behind_wide_tab(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let prefs = Prefs {
        sidebar_visible: false,
        ..Prefs::default()
    };
    let (view, cx) = open_app_with_prefs(cx, Some(fx.open()), prefs);
    cx.simulate_resize(size(px(1000.0), px(520.0)));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    assert_eq!(shown(&view, cx), (false, Some(640.0)));

    cx.simulate_keystrokes(&ui::keystroke("cmd-b"));
    assert_eq!(
        shown(&view, cx),
        (true, Some(320.0)),
        "first Cmd+B must show the sidebar by leaving the wide tab"
    );

    // When all three panes fit, Cmd+B brings back the sidebar without leaving Changes.
    cx.simulate_resize(size(px(1200.0), px(520.0)));
    cx.simulate_keystrokes(&ui::keystroke("cmd-b"));
    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    assert_eq!(shown(&view, cx), (false, Some(640.0)));
    cx.simulate_keystrokes(&ui::keystroke("cmd-b"));
    assert_eq!(shown(&view, cx), (true, Some(640.0)));
}

#[gpui::test]
fn hidden_detail_panel_and_host_view_keep_sidebar_visible(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.fake_ssh(LOCAL_SSH);
    let host = fx.host();
    let prefs = Prefs {
        detail_panel_visible: false,
        ..Prefs::default()
    };
    let (view, cx) = open_app_with_prefs(cx, Some(fx.open()), prefs);
    cx.simulate_resize(size(px(820.0), px(520.0)));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-2"));
    assert_eq!(shown(&view, cx), (true, None));
    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    assert_eq!(shown(&view, cx), (true, None));

    // Reopen at 1000px on Changes (hiding sidebar), then switch to Host view:
    // sidebar must come back because Host view has no detail panel.
    cx.simulate_resize(size(px(1000.0), px(520.0)));
    cx.simulate_keystrokes(&ui::keystroke("cmd-i"));
    assert_eq!(shown(&view, cx), (false, Some(640.0)));

    view.update_in(cx, |app, _window, cx| app.select_host(host, cx));
    cx.run_until_parked();
    assert_eq!(shown(&view, cx), (true, None));
}

#[gpui::test]
fn switching_projects_while_opening_editor_does_not_prompt_for_old_repo(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let second = fx.sibling_repo("second");
    let second_repo = data::open_repo(&second).unwrap();
    clear_editor_variables();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // Queue `open_with_editor` for the first repo, then switch active repo
    // before its background lookup returns.
    cx.simulate_keystrokes("enter");
    view.update_in(cx, |app, _window, cx| {
        app.begin_activate_repo(second_repo, cx)
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(app.active.as_ref().unwrap().path(), second);
        assert!(app.editor_prompt.is_none());
    });
}
