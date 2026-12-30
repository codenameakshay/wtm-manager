//! A repository whose config has mistakes, and handing wtm to a teammate.

use gpui::TestAppContext;

use super::integration_tests::{open_app, shown_host, Fixture, LOCAL_SSH};
use super::*;
use crate::ui;

const HIDES_PROTECTED: &str = "[prune]\nprotected_branch = [\"release\"]\n";

fn status(app: &WtmApp) -> &str {
    app.status.as_ref().map_or("", |s| s.text.as_str())
}

#[gpui::test]
fn a_config_typo_opens_the_repository_and_names_the_line(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let file = fx.root().join(".worktree.toml");
    std::fs::write(&file, "\neditor = \"vim\"\n").unwrap();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert_eq!(app.rows.len(), 2);
        assert_eq!(app.active.as_ref().unwrap().config.editor, None);
        assert!(
            status(app).contains(".worktree.toml line 2"),
            "{}",
            status(app)
        );
    });

    std::fs::write(&file, "").unwrap();
    cx.simulate_keystrokes(&ui::keystroke("cmd-r"));
    cx.run_until_parked();
    view.read_with(cx, |app, _| assert_eq!(status(app), ""));
}

#[gpui::test]
fn removing_stops_until_the_protected_branches_can_be_read(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let release = fx.add_worktree("release");
    let file = fx.root().join(".worktree.toml");
    std::fs::write(&file, HIDES_PROTECTED).unwrap();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        let row = app.rows.iter().find(|r| r.path == release).unwrap().clone();
        app.open_remove_dialog_for(row.clone(), window, cx);
        assert!(app.dialog.is_none());
        assert!(status(app).contains("nothing deleted"), "{}", status(app));
        app.on_prune_repo(&PruneRepo, window, cx);
        assert!(app.dialog.is_none());

        let repo = app.active.clone().unwrap();
        assert!(data::remove_worktree(&repo, &row, true, false).is_err());
        assert!(data::remove_worktree(&repo, &row, true, true).is_err());
        assert!(data::prune_candidates(&repo, &app.rows, true, true, true).is_empty());
        assert!(data::selection_candidates(&repo, vec![row]).is_empty());
    });
    assert!(release.is_dir() && fx.branch_exists("release"));

    std::fs::write(&file, "").unwrap();
    cx.simulate_keystrokes(&ui::keystroke("cmd-r"));
    cx.run_until_parked();
    view.update_in(cx, |app, window, cx| {
        app.on_prune_repo(&PruneRepo, window, cx);
        assert!(matches!(app.dialog, Some(Dialog::Prune(_))));
    });
}

#[gpui::test]
fn a_confirmed_removal_reads_the_config_again(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let release = fx.add_worktree("release");
    let file = fx.root().join(".worktree.toml");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, _window, _cx| {
        let row = app.rows.iter().find(|r| r.path == release).unwrap().clone();
        let repo = app.active.clone().unwrap();
        let confirmed = data::selection_candidates(&repo, vec![row.clone()]);
        assert_eq!(confirmed.len(), 1);

        std::fs::write(&file, HIDES_PROTECTED).unwrap();
        let report = data::run_prune(&repo, &confirmed, true, &|_| {});
        assert_eq!(report.removed, 0);
        assert!(report.failures[0].contains(".worktree.toml"));
        assert!(data::remove_worktree(&repo, &row, true, false).is_err());

        std::fs::write(&file, "[prune]\nprotected_branches = [\"release\"]\n").unwrap();
        assert_eq!(data::run_prune(&repo, &confirmed, true, &|_| {}).removed, 0);
        let error = data::remove_worktree(&repo, &row, true, true).unwrap_err();
        assert!(
            matches!(error, wtm::error::Error::ProtectedBranch(_)),
            "{error}"
        );
        assert!(release.is_dir());

        std::fs::write(&file, "").unwrap();
        assert_eq!(data::run_prune(&repo, &confirmed, true, &|_| {}).removed, 1);
    });
    assert!(!release.is_dir());
}

#[gpui::test]
fn a_host_repository_with_a_broken_config_is_listed_but_not_cleaned(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let release = fx.add_worktree("release");
    std::fs::write(fx.root().join(".worktree.toml"), HIDES_PROTECTED).unwrap();
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        let shown = shown_host(app);
        assert_eq!(shown.error, None);
        let path = shown.repos.as_ref().unwrap()[0].path.clone();
        app.open_host_cleanup(&path, window, cx);
        assert!(app.host_dialog.is_none());
        assert!(
            status(app).contains("nothing was deleted"),
            "{}",
            status(app)
        );
        app.toggle_host_selection(release.clone(), cx);
        app.open_host_remove(window, cx);
        assert!(app.host_dialog.is_none());
    });
}

#[gpui::test]
fn a_confirmed_host_removal_reads_the_config_again(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let release = fx.add_merged_worktree("release");
    let file = fx.root().join(".worktree.toml");
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _window, cx| app.select_host(fx.host(), cx));
    cx.run_until_parked();

    // Open Clean Up while config is valid, then break config before confirming.
    view.update_in(cx, |app, window, cx| {
        let path = shown_host(app).repos.as_ref().unwrap()[0].path.clone();
        app.open_host_cleanup(&path, window, cx);
        assert!(matches!(app.host_dialog, Some(HostDialog::Confirm(_))));
        std::fs::write(&file, HIDES_PROTECTED).unwrap();
        app.confirm_host_dialog(cx);
    });
    cx.run_until_parked();
    assert!(
        release.is_dir() && fx.branch_exists("release"),
        "a broken config must stop a confirmed host clean-up"
    );
    view.read_with(cx, |app, _| {
        assert!(
            status(app).contains("nothing was deleted"),
            "{}",
            status(app)
        );
    });

    // Restore config, rescan, open Remove Selected, then protect `release`
    // before confirming.
    std::fs::write(&file, "").unwrap();
    view.update_in(cx, |app, _window, cx| app.scan_host(cx));
    cx.run_until_parked();
    view.update_in(cx, |app, window, cx| {
        let wt_path = shown_host(app).repos.as_ref().unwrap()[0]
            .worktrees
            .iter()
            .find(|w| w.info.branch.as_deref() == Some("release"))
            .unwrap()
            .info
            .path
            .clone();
        app.toggle_host_selection(wt_path, cx);
        app.open_host_remove(window, cx);
        assert!(matches!(app.host_dialog, Some(HostDialog::Confirm(_))));
        std::fs::write(&file, "[prune]\nprotected_branches = [\"release\"]\n").unwrap();
        app.confirm_host_dialog(cx);
    });
    cx.run_until_parked();
    assert!(
        release.is_dir() && fx.branch_exists("release"),
        "a newly protected branch must be skipped on confirmed host removal"
    );
}

#[gpui::test]
fn reloading_updates_the_default_base_label(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    let file = fx.root().join(".worktree.toml");
    std::fs::write(&file, "default_base = \"main\"\n").unwrap();
    cx.simulate_keystrokes(&ui::keystroke("cmd-r"));
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert_eq!(app.active.as_ref().unwrap().default_base_label, "main");
    });
}

#[gpui::test]
fn the_palette_copies_a_setup_for_a_teammate(cx: &mut TestAppContext) {
    let _fx = Fixture::new();
    let (view, cx) = open_app(cx, None);
    cx.simulate_keystrokes(&ui::keystroke("cmd-k"));
    cx.simulate_input("teammate");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied, Some(wtm::commands::share::text()));
    view.read_with(cx, |app, _| assert!(status(app).contains("copied")));
}
