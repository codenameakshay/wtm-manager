//! The create form: what it says while typing, and what survives a failure.

use super::*;
use wtm::commands::add::DefaultBase;

/// Give the fixture a real `origin` that has `branch`, one commit ahead of
/// `main`, and return that commit.
fn push_remote_branch(fx: &Fixture, branch: &str) -> String {
    let bare = fx.base.join("origin.git");
    std::fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    git(
        fx.root(),
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    git(
        fx.root(),
        &["push", "origin", "main", &format!("develop:{branch}")],
    );
    git(fx.root(), &["rev-parse", "develop"])
}

fn open_form(cx: &mut VisualTestContext) {
    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    cx.run_until_parked();
}

fn submit(cx: &mut VisualTestContext) {
    cx.simulate_keystrokes(&ui::keystroke("enter"));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
}

fn with_form<R>(
    view: &Entity<WtmApp>,
    cx: &mut VisualTestContext,
    read: impl FnOnce(&CreateState, &App) -> R,
) -> R {
    view.read_with(cx, |app, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("create dialog must be open");
        };
        read(state, cx)
    })
}

#[gpui::test]
fn typing_a_remote_branch_and_pressing_enter_opens_that_branch(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let tip = push_remote_branch(&fx, "teammate");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    open_form(cx);
    cx.simulate_input("teammate");
    assert_eq!(
        with_form(&view, cx, |state, cx| state.name_note(cx)),
        NameNote::Start("Starts from origin/teammate and tracks it.".into())
    );
    submit(cx);

    let path = fx.worktree_path("teammate");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), tip);
    assert_eq!(
        git(&path, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/teammate"
    );
}

#[gpui::test]
fn a_bad_name_is_caught_while_typing_and_one_click_fixes_it(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    open_form(cx);
    cx.simulate_input("fix login page");
    assert_eq!(
        with_form(&view, cx, |state, cx| state.name_note(cx)),
        NameNote::Problem {
            why: "A branch name can't contain spaces.".into(),
            fix: Some("fix-login-page".into()),
        }
    );
    submit(cx);
    with_form(&view, cx, |state, cx| {
        assert!(matches!(state.phase, CreatePhase::Form));
        assert_eq!(state.branch_input.read(cx).value(), "fix login page");
    });

    view.update_in(cx, |app, window, cx| {
        app.use_suggested_name("fix-login-page".into(), window, cx)
    });
    submit(cx);
    assert!(fx.worktree_path("fix-login-page").is_dir());
}

#[gpui::test]
fn a_failed_create_keeps_the_form_and_a_second_try_works(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let in_the_way = fx.worktree_path("topic");
    std::fs::create_dir_all(&in_the_way).unwrap();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    open_form(cx);
    view.update_in(cx, |app, window, cx| {
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("create dialog must be open");
        };
        let base = state.base_input.clone();
        base.update(cx, |input, cx| input.set_value("develop", window, cx));
    });
    cx.simulate_input("topic");
    submit(cx);
    with_form(&view, cx, |state, cx| {
        assert!(matches!(state.phase, CreatePhase::Form));
        assert!(state.error.as_ref().unwrap().contains("already exists"));
        assert_eq!(state.branch_input.read(cx).value(), "topic");
        assert_eq!(state.base_input.read(cx).value(), "develop");
    });

    // Typing goes straight to the name again, and clears the error.
    cx.simulate_input("2");
    with_form(&view, cx, |state, cx| {
        assert_eq!(state.branch_input.read(cx).value(), "topic2");
        assert_eq!(state.error, None);
    });
    submit(cx);
    assert!(fx.worktree_path("topic2").is_dir());
}

#[gpui::test]
fn a_failed_setup_step_still_shows_the_new_worktree(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    std::fs::write(
        fx.root().join(".worktree.local.toml"),
        "[setup]\ncommands = [\"exit 3\"]\n",
    )
    .unwrap();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    open_form(cx);
    cx.simulate_input("half-ready");
    submit(cx);
    with_form(&view, cx, |state, _| {
        let CreatePhase::Progress(progress) = &state.phase else {
            panic!("the worktree exists, so there is no form to go back to");
        };
        assert!(progress.destination.is_some());
        assert!(progress.outcome.as_ref().unwrap().is_err());
    });
    view.read_with(cx, |app, _| {
        assert!(app.rows.iter().any(|r| r.display_name() == "half-ready"));
    });
}

#[gpui::test]
fn env_files_are_copied_only_when_the_offer_is_ticked(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    std::fs::write(fx.root().join(".gitignore"), ".env\n").unwrap();
    git(fx.root(), &["add", ".gitignore"]);
    git(fx.root(), &["commit", "-m", "ignore env"]);
    std::fs::write(fx.root().join(".env"), "SECRET=1\n").unwrap();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    open_form(cx);
    with_form(&view, cx, |state, _| {
        assert_eq!(state.env_files, [".env"]);
        assert!(!state.copy_env, "copying secrets is opt-in");
    });
    cx.simulate_input("without");
    submit(cx);
    assert!(!fx.worktree_path("without").join(".env").exists());

    view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
    open_form(cx);
    view.update_in(cx, |app, _, cx| app.toggle_copy_env(cx));
    cx.simulate_input("with");
    submit(cx);
    assert!(fx.worktree_path("with").join(".env").is_file());

    // Remembered: the next form has nothing to ask.
    view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
    open_form(cx);
    with_form(&view, cx, |state, _| {
        assert!(state.env_files.is_empty());
        assert!(state.setup_available && state.run_setup);
    });
}

#[gpui::test]
fn the_default_base_is_named_in_the_form_and_in_settings(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    open_form(cx);
    with_form(&view, cx, |state, _| {
        assert_eq!(state.default_base.as_ref().unwrap().name, "origin/main");
    });
    view.read_with(cx, |app, _| {
        let repo = app.active.as_ref().unwrap();
        assert_eq!(repo.default_base_label, "origin/main (default)");
    });
}

#[test]
fn the_name_note_covers_every_kind_of_branch() {
    let branch = |name: &str, remote: Option<&str>, open: bool| data::BranchInfo {
        name: name.into(),
        from_remote: remote.map(Into::into),
        is_checked_out: open,
        upstream_gone: false,
    };
    let branches = [
        branch("main", None, true),
        branch("old", None, false),
        branch("solo", Some("origin/solo"), false),
        branch("both", Some("fork/both"), false),
        branch("both", Some("origin/both"), false),
    ];
    let refs = [
        data::RefInfo {
            name: "origin/main".into(),
            kind: data::RefKind::Local,
            subject: None,
            short_id: None,
        },
        data::RefInfo {
            name: "origin/old".into(),
            kind: data::RefKind::Local,
            subject: None,
            short_id: None,
        },
        data::RefInfo {
            name: "origin/solo".into(),
            kind: data::RefKind::Local,
            subject: None,
            short_id: None,
        },
        data::RefInfo {
            name: "corp/origin/old".into(),
            kind: data::RefKind::Remote {
                remote: "corp/origin".into(),
            },
            subject: None,
            short_id: None,
        },
    ];
    let default = DefaultBase {
        name: "origin/main".into(),
        last_fetch: None,
    };
    let note = |typed, base| dialogs::describe_name(typed, base, &branches, &refs, Some(&default));
    let start = |text: &str| NameNote::Start(text.into());

    assert_eq!(note("  ", ""), NameNote::Empty);
    assert_eq!(note("new", ""), start("New branch from origin/main."));
    assert_eq!(note("new", "old"), start("New branch from old."));
    assert_eq!(note("old", ""), start("Opens your branch 'old'."));
    assert_eq!(
        note("old", "main"),
        start("Opens your branch 'old'. Base is not used.")
    );
    assert_eq!(note("origin/old", ""), start("Opens your branch 'old'."));
    assert_eq!(
        note("corp/origin/old", ""),
        start("Opens your branch 'old'.")
    );
    assert_eq!(
        note("-bad", ""),
        NameNote::Problem {
            why: "Git doesn't allow this branch name.".into(),
            fix: Some("bad".into()),
        }
    );
    assert_eq!(
        note("origin/solo", ""),
        start("Starts from origin/solo and tracks it.")
    );
    assert_eq!(
        note("solo", "origin/solo"),
        start("Starts from origin/solo and tracks it.")
    );
    assert_eq!(note("solo", "old"), start("New branch from old."));
    assert_eq!(
        note("both", ""),
        start("Exists as fork/both and origin/both. Pick one below.")
    );
    for name in ["main", "origin/main"] {
        assert_eq!(
            note(name, ""),
            NameNote::Problem {
                why: "'main' is already open in another worktree.".into(),
                fix: None
            }
        );
    }
}

#[gpui::test]
fn a_failed_create_does_not_save_copy_env_or_leave_base_picker_open(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    std::fs::write(fx.root().join(".gitignore"), ".env\n").unwrap();
    git(fx.root(), &["add", ".gitignore"]);
    git(fx.root(), &["commit", "-m", "ignore env"]);
    std::fs::write(fx.root().join(".env"), "SECRET=1\n").unwrap();
    std::fs::create_dir_all(fx.worktree_path("blocked")).unwrap();

    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    open_form(cx);
    view.update_in(cx, |app, _, cx| {
        app.toggle_copy_env(cx);
        app.open_base_picker(cx);
    });
    cx.simulate_input("blocked");
    view.update_in(cx, |app, window, cx| app.submit_create_dialog(window, cx));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();

    with_form(&view, cx, |state, _| {
        assert!(matches!(state.phase, CreatePhase::Form));
        assert!(state.error.is_some());
        assert!(!state.base_picker_open, "base picker must close on submit");
        assert_eq!(state.env_files, [".env"]);
        assert!(state.copy_env);
    });
    assert_eq!(
        wtm::setup::env_copy(&fx.open().ctx),
        wtm::setup::EnvCopy::Unanswered(vec![".env".to_string()]),
        "a failed create must not persist wtm.copyEnv"
    );
}

#[gpui::test]
fn stale_create_stream_and_fetch_results_do_not_corrupt_the_active_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    open_form(cx);

    let (active_path, load_id) = view.read_with(cx, |app, _| {
        let path = app.active.as_ref().unwrap().path().to_path_buf();
        let Some(Dialog::Create(state)) = &app.dialog else {
            panic!("create dialog must be open");
        };
        (path, state.load_id)
    });

    // Simulate a late failure from a previous create dialog (`load_id + 1`)
    // and a late fetch failure from a different repository.
    view.update_in(cx, |app, _, cx| {
        if let Some(Dialog::Create(state)) = &mut app.dialog {
            state.start_progress("current".into());
        }
        let returned_to_form = app.apply_create_stream(
            load_id.wrapping_add(1),
            &active_path,
            vec![StreamMsg::Done(Box::new(Err("stale create error".into())))],
            cx,
        );
        assert!(!returned_to_form);
        app.apply_fetch_result(
            std::path::Path::new("/nonexistent/other-repo"),
            Err("stale fetch error".into()),
            cx,
        );
    });

    with_form(&view, cx, |state, _| {
        assert!(matches!(state.phase, CreatePhase::Progress(_)));
        assert_eq!(state.error, None);
    });
}

#[gpui::test]
fn fetch_updates_the_default_base_label_when_origin_main_appears(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    // Fixture::new creates a fake `refs/remotes/origin/main`; remove it so
    // the repo starts without a remote default base.
    git(fx.root(), &["update-ref", "-d", "refs/remotes/origin/main"]);
    let bare = fx.base.join("origin.git");
    std::fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);
    git(
        fx.root(),
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    git(fx.root(), &["push", "origin", "main"]);
    git(fx.root(), &["update-ref", "-d", "refs/remotes/origin/main"]);

    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(
            app.active.as_ref().unwrap().default_base_label,
            "main (default)"
        );
    });

    view.update_in(cx, |app, _, cx| app.fetch_active(cx));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(
            app.active.as_ref().unwrap().default_base_label,
            "origin/main (default)"
        );
    });
}
