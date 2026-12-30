//! Remove and Prune never delete the only copy of someone's work.

use gpui::TestAppContext;

use super::integration_tests::{git, open_app, run_until, Fixture};
use super::*;

fn select(app: &mut WtmApp, branch: &str) -> WorktreeInfo {
    let ix = app
        .rows
        .iter()
        .position(|r| r.display_name() == branch)
        .expect("row");
    app.rows[ix].clone()
}

fn commit(path: &Path, message: &str) -> String {
    std::fs::write(path.join("work.txt"), message).unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-m", message]);
    git(path, &["rev-parse", "HEAD"])
}

#[gpui::test]
fn removing_with_the_branch_asks_for_force_before_losing_commits(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let path = fx.add_worktree("wip");
    let tip = commit(&path, "only copy");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        let info = select(app, "wip");
        app.open_remove_dialog_for(info, window, cx);
        app.toggle_remove_delete_branch(cx);
        app.confirm_remove_dialog(cx);
    });
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        let Some(Dialog::Remove(state)) = &app.dialog else {
            panic!("a refused removal keeps the dialog open");
        };
        let error = state.error.as_deref().unwrap();
        assert!(error.contains("exist nowhere else"), "{error}");
        assert!(state.needs_force() && !state.can_confirm());
    });
    assert!(path.is_dir() && fx.branch_exists("wip"));

    view.update_in(cx, |app, _window, cx| {
        app.toggle_remove_force(cx);
        app.confirm_remove_dialog(cx);
    });
    run_until(cx, &view, |app: &WtmApp| app.status.is_some());
    view.read_with(cx, |app, _| {
        let text = &app.status.as_ref().unwrap().text;
        assert!(
            text.contains(&format!("git branch wip {}", &tip[..12])),
            "{text}"
        );
    });
    // The reload that follows must not take the restore command away.
    cx.run_until_parked();
    view.read_with(cx, |app, _| assert!(app.status.as_ref().unwrap().keep));
    assert!(!path.exists() && !fx.branch_exists("wip"));
}

#[gpui::test]
fn prune_offers_finished_work_only(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let new = fx.add_worktree("spike");
    let done = fx.add_merged_worktree("done");
    let gone = fx.add_worktree("gone-wip");
    commit(&gone, "never pushed");
    git(fx.root(), &["config", "remote.origin.url", "unused"]);
    git(
        fx.root(),
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    git(fx.root(), &["config", "branch.gone-wip.remote", "origin"]);
    git(
        fx.root(),
        &["config", "branch.gone-wip.merge", "refs/heads/gone-wip"],
    );
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        let status = select(app, "spike").status.unwrap();
        assert!(status.new && !status.merged);
        app.on_prune_repo(&PruneRepo, window, cx);
        app.toggle_prune_merged(cx);
        app.toggle_prune_gone(cx);
        let Some(Dialog::Prune(state)) = &app.dialog else {
            panic!("prune dialog must be open");
        };
        let names: Vec<_> = state
            .candidates
            .iter()
            .map(|c| (c.info.display_name(), c.kept_because().is_some()))
            .collect();
        assert_eq!(names, [("done", false), ("gone-wip", true)]);
        assert_eq!(state.going(), 1);
        app.confirm_prune_dialog(cx);
    });
    run_until(cx, &view, |app: &WtmApp| app.status.is_some());
    view.read_with(cx, |app, _| {
        let text = &app.status.as_ref().unwrap().text;
        assert!(
            text.contains("pruned 1") && text.contains("kept gone-wip"),
            "{text}"
        );
    });
    assert!(!done.exists());
    assert!(new.is_dir() && gone.is_dir());
    assert!(fx.branch_exists("spike") && fx.branch_exists("gone-wip"));
}
