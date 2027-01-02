//! What a screen reader gets from each screen: the accessibility tree gpui
//! builds, reached with the keyboard the way its user does.
//!
//! `ui::Press::on_press` already refuses a control without a role and a name.
//! These tests cover what it cannot see: that Tab reaches the controls, that
//! states are right, and where the focus goes.

use std::collections::BTreeMap;

use gpui::{TestAppContext, VisualTestContext};
use serde_json::Value;

use super::integration_tests::{git, open_app, run_until, Fixture, LOCAL_SSH};
use super::*;

/// Roles a Tab stop may have. Anything else is a container or plain text,
/// which a user can do nothing with.
const CONTROLS: [&str; 9] = [
    "Button",
    "CheckBox",
    "ListBoxOption",
    "MenuItem",
    "RadioButton",
    "SearchInput",
    "Tab",
    "TextInput",
    "TreeItem",
];

struct Tree {
    nodes: BTreeMap<String, Value>,
    /// The node a screen reader treats as focused.
    focus: Option<String>,
    tab_stops: usize,
}

impl Tree {
    fn read(cx: &mut VisualTestContext) -> Self {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let json = cx
            .update(|window, _| window.debug_a11y_tree_json())
            .unwrap();
        let json: Value = serde_json::from_str(&json).unwrap();
        let id = |key: &str| json[key].as_str().map(str::to_string);
        Self {
            focus: id("active_descendant_focus").or_else(|| id("gpui_focus")),
            tab_stops: json["frame"]["tab_stop_count"].as_u64().unwrap() as usize,
            nodes: json["nodes"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(id, node)| (id.clone(), node.clone()))
                .collect(),
        }
    }

    /// Role, name (or text) and state of a node: `Tab "Files" selected`.
    fn describe(&self, id: &str) -> String {
        let aria = &self.nodes[id]["aria"];
        let name = aria["label"].as_str().or(aria["value"].as_str());
        // `ui::expandable` adds this on macOS.
        let name = name.map(|name| {
            let name = name.strip_suffix(", expanded").unwrap_or(name);
            name.strip_suffix(", collapsed").unwrap_or(name)
        });
        let mut text = format!(
            "{} {:?}",
            aria["role"].as_str().unwrap(),
            name.unwrap_or("")
        );
        if aria["selected"] == true {
            text.push_str(" selected");
        }
        match &aria["toggled"] {
            Value::String(on) if on == "True" => text.push_str(" on"),
            Value::String(_) => text.push_str(" off"),
            _ => {}
        }
        match &aria["expanded"] {
            Value::Bool(true) => text.push_str(" expanded"),
            Value::Bool(false) => text.push_str(" collapsed"),
            _ => {}
        }
        text
    }

    fn focused(&self) -> String {
        self.describe(self.focus.as_ref().expect("the focus has no node"))
    }

    fn all(&self) -> Vec<String> {
        self.nodes.keys().map(|id| self.describe(id)).collect()
    }

    #[track_caller]
    fn assert_has(&self, wanted: &str) {
        let all = self.all();
        assert!(
            all.iter().any(|node| node == wanted),
            "no {wanted} in {all:#?}"
        );
    }

    fn can_press(&self, wanted: &str) -> bool {
        let (_, node) = self
            .nodes
            .iter()
            .find(|(id, _)| self.describe(id) == wanted)
            .unwrap_or_else(|| panic!("no {wanted}"));
        let actions = node["aria"]["on_action"].as_array();
        actions.is_some_and(|actions| actions.iter().any(|a| a == "Click"))
    }

    /// Whether the focus is on `ancestor` or something in it.
    fn focus_is_in(&self, ancestor: &str) -> bool {
        let Some(focus) = &self.focus else {
            return false;
        };
        let mut open: Vec<&str> = self
            .nodes
            .keys()
            .filter(|id| self.describe(id) == ancestor)
            .map(String::as_str)
            .collect();
        while let Some(id) = open.pop() {
            if id == focus {
                return true;
            }
            let children = self.nodes[id]["children"].as_array();
            open.extend(children.into_iter().flatten().filter_map(Value::as_str));
        }
        false
    }
}

/// Press Tab once per Tab stop. Every stop must be a named control that a
/// screen reader sees, and no stop may be reached twice.
#[track_caller]
fn walk(cx: &mut VisualTestContext) -> Vec<String> {
    let stops = Tree::read(cx).tab_stops;
    let mut seen = Vec::new();
    let mut ids = BTreeSet::new();
    for _ in 0..stops {
        cx.simulate_keystrokes("tab");
        let tree = Tree::read(cx);
        let focus = tree.focused();
        let id = tree.focus.as_ref().unwrap();
        let node = &tree.nodes[id];
        let role = node["aria"]["role"].as_str().unwrap();
        assert!(CONTROLS.contains(&role), "{focus} is a Tab stop");
        assert!(
            node["aria"]["label"]
                .as_str()
                .is_some_and(|l| !l.is_empty()),
            "{focus} has no name"
        );
        ids.insert(node["accesskit_id"].as_str().unwrap().to_string());
        seen.push(focus);
    }
    assert_eq!(ids.len(), stops, "Tab missed a control: {seen:#?}");
    seen
}

/// Press Tab until the focus is on a control whose description starts with
/// `wanted`.
#[track_caller]
fn tab_to(cx: &mut VisualTestContext, wanted: &str) {
    for _ in 0..=Tree::read(cx).tab_stops {
        if Tree::read(cx).focused().starts_with(wanted) {
            return;
        }
        cx.simulate_keystrokes("tab");
    }
    panic!("Tab does not reach {wanted}: {:#?}", walk(cx));
}

/// A key press with its release, which is what clicks a focused control.
fn press(cx: &mut VisualTestContext, key: &'static str) {
    cx.simulate_keystrokes(key);
    let keystroke = gpui::Keystroke::parse(key).unwrap();
    cx.simulate_event(gpui::KeyUpEvent { keystroke });
}

#[track_caller]
fn assert_stops(stops: &[String], wanted: &[&str]) {
    for name in wanted {
        assert!(stops.iter().any(|s| s == name), "no {name} in {stops:#?}");
    }
}

/// Tab follows the order on screen.
#[track_caller]
fn assert_order(stops: &[String], wanted: &[&str]) {
    let at: Vec<Option<usize>> = wanted
        .iter()
        .map(|name| stops.iter().position(|stop| stop.starts_with(name)))
        .collect();
    assert!(
        at.iter().all(Option::is_some) && at.is_sorted(),
        "{stops:#?}"
    );
}

fn select(view: &Entity<WtmApp>, cx: &mut VisualTestContext, branch: &str) {
    view.update_in(cx, |app, _, cx| {
        let ix = app.rows.iter().position(|r| r.display_name() == branch);
        app.select(ix.unwrap(), cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
fn the_main_window_names_every_control(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.add_worktree("locked-one");
    git(
        fx.root(),
        &[
            "worktree",
            "lock",
            fx.worktree_path("locked-one").to_str().unwrap(),
        ],
    );
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");

    let tree = Tree::read(cx);
    for region in [
        "Navigation \"Sidebar\"",
        "ListBox \"Repositories\"",
        "Main \"Worktrees\"",
        "ListBox \"Worktrees\"",
        "Complementary \"Details\"",
        "TabList \"Worktree details\"",
        "RadioGroup \"Sort by\"",
        "Label \"3 worktrees\"",
        "Heading \"feature-x\"",
        "Label \"1 file has changes that are not committed.\"",
        "Label \"New. It has no commits of its own yet.\"",
        "CheckBox \"Select feature-x\" on",
        "CheckBox \"Select main\" off",
    ] {
        tree.assert_has(region);
    }
    let rows: Vec<String> = tree
        .all()
        .into_iter()
        .filter(|n| n.starts_with("ListBoxOption"))
        .collect();
    let row = |start: &str| {
        let start = format!("ListBoxOption \"{start}");
        rows.iter().find(|r| r.starts_with(&start)).unwrap()
    };
    let feature = row("feature-x, 1 changed, new, ");
    let folder = Path::new("repo-worktrees").join("feature-x");
    // `describe` prints a Windows `\\` escaped.
    let folder = format!("{:?}", folder.display().to_string());
    assert!(feature.contains(folder.trim_matches('"')), "{feature}");
    assert!(feature.ends_with(" selected"), "{feature}");
    assert!(row("main, main worktree, clean, ").contains("repo"));
    row("locked-one, locked, new, ");

    let stops = walk(cx);
    assert_stops(
        &stops,
        &[
            "Button \"New Worktree\"",
            "Button \"Search\"",
            "Button \"Add Repository\"",
            "Button \"Add Host…\"",
            "Button \"Settings\"",
            "Button \"Toggle Sidebar\"",
            "Button \"Open in Editor\"",
            "Button \"Reload\"",
            "Button \"Toggle Worktree Page\"",
            "Button \"Fetch\"",
            "Button \"Prune…\"",
            "RadioButton \"Name\" on",
            "RadioButton \"Recent\" off",
            "TextInput \"Filter worktrees\"",
            "Button \"Open in Terminal\"",
            "Button \"Run Command…\"",
            "Button \"More Actions\"",
            "Button \"Copy Path\"",
            "Button \"Show Changes\"",
            "Tab \"Overview\" selected",
            "Tab \"Files\"",
            "Tab \"Changes (1)\"",
        ],
    );
    assert_order(
        &stops,
        &[
            "Button \"Add Repository\"",
            "ListBoxOption \"repo, ",
            "Button \"Settings\"",
            "Button \"Toggle Sidebar\"",
            "Button \"Search\"",
            "Button \"Fetch\"",
            "Button \"New Worktree\"",
            "TextInput \"Filter worktrees\"",
            "RadioButton \"Name\"",
            "RadioButton \"Status\"",
            "ListBoxOption \"feature-x, ",
            "Button \"Prune…\"",
            "Button \"Open in Editor\"",
            "Tab \"Overview\"",
        ],
    );
}

#[gpui::test]
fn the_selected_row_is_the_focused_one(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "main");
    let focused = |cx: &mut VisualTestContext| Tree::read(cx).focused();
    assert!(focused(cx).starts_with("ListBoxOption \"main, "));

    cx.simulate_keystrokes("down");
    assert!(focused(cx).starts_with("ListBoxOption \"feature-x, "));

    // From a button, the arrow keys go back to the list.
    cx.simulate_keystrokes("tab");
    assert_eq!(focused(cx), "Button \"Add Repository\"");
    cx.simulate_keystrokes("up");
    assert!(focused(cx).starts_with("ListBoxOption \"main, "));

    // The filter keeps the keyboard, and the row is read out instead.
    cx.simulate_keystrokes(&ui::keystroke("cmd-f"));
    cx.simulate_input("feat");
    let tree = Tree::read(cx);
    assert_eq!(tree.focused(), "TextInput \"Filter worktrees\"");
    tree.assert_has("Label \"1 of 2 worktrees\"");
    tree.assert_has("Label \"feature-x\"");
}

/// Opens each overlay from the keyboard. The focus goes into it, Tab stays in
/// it, the window behind it is hidden, and Escape goes back to where the
/// keyboard was.
#[gpui::test]
fn dialogs_keep_the_focus_and_return_it(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");
    // Wherever the keyboard is, here on a button.
    tab_to(cx, "Button \"Search\"");
    let before = Tree::read(cx).focused();
    assert_eq!(before, "Button \"Search\"");

    type Case = (
        &'static str,
        &'static str,
        &'static str,
        &'static [&'static str],
    );
    let cases: [Case; 6] = [
        (
            "cmd-n",
            "Dialog \"New Worktree\"",
            "TextInput \"Branch\"",
            &[
                "TextInput \"Base\"",
                "ListBoxOption \"develop\"",
                "Button \"Cancel\"",
            ],
        ),
        (
            "cmd-backspace",
            "AlertDialog \"Remove Worktree\"",
            "Button \"Cancel\"",
            &[
                "CheckBox \"Force (discard uncommitted changes)\" off",
                "CheckBox \"Also delete the branch\" off",
            ],
        ),
        (
            "cmd-shift-p",
            "AlertDialog \"Prune Worktrees\"",
            "Button \"Cancel\"",
            &[
                "CheckBox \"Merged branches\" off",
                "CheckBox \"Upstream gone\" off",
                "CheckBox \"Detached HEAD\" off",
            ],
        ),
        (
            "cmd-,",
            "Dialog \"Settings\"",
            "Dialog \"Settings\"",
            &[
                "Tab \"General\" selected",
                "Tab \"Shortcuts\"",
                "RadioButton \"System\" on",
                "RadioButton \"Dark\" off",
                "CheckBox \"Reduce motion\" off",
                "Button \"Done\"",
            ],
        ),
        (
            "cmd-k",
            "Dialog \"Command Palette\"",
            "TextInput \"Search worktrees and commands\"",
            &["ListBoxOption \"main\" selected"],
        ),
        (
            "cmd-e",
            "Dialog \"Run Command\"",
            "TextInput \"Command\"",
            &["Button \"Cancel\""],
        ),
    ];
    for (keys, dialog, first, stops) in cases {
        cx.simulate_keystrokes(&ui::keystroke(keys));
        cx.run_until_parked();
        let tree = Tree::read(cx);
        tree.assert_has(dialog);
        assert_eq!(tree.focused(), first, "{dialog}");
        assert_order(&walk(cx), stops);
        assert!(Tree::read(cx).focus_is_in(dialog), "Tab left {dialog}");

        // The first Escape in the form can close the list under Base.
        for _ in 0..2 {
            if view.read_with(cx, |app, _| app.overlay_open()) {
                cx.simulate_keystrokes("escape");
                cx.run_until_parked();
            }
        }
        assert_eq!(Tree::read(cx).focused(), before, "after {dialog}");
    }
}

#[gpui::test]
fn every_settings_page_is_reached_from_the_keyboard(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (_view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    cx.simulate_keystrokes(&ui::keystroke("cmd-,"));
    cx.run_until_parked();
    let mut open = |page: &str| {
        tab_to(cx, &format!("Tab \"{page}\""));
        press(cx, "enter");
        let tree = Tree::read(cx);
        tree.assert_has(&format!("Heading \"{page}\""));
        let stops = walk(cx);
        assert!(stops.contains(&"Button \"Done\"".to_string()), "{stops:#?}");
        (tree.all(), stops)
    };
    let (_, stops) = open("Editor and Terminal");
    assert_order(
        &stops,
        &["TextInput \"Editor command\"", "TextInput \"Terminal app\""],
    );
    let (all, stops) = open("Repository");
    assert!(all.iter().any(|n| n.starts_with("Label \"Path template: ")));
    assert!(
        all.iter()
            .any(|n| n == "Label \"Default base: origin/main (default)\""),
        "{all:#?}"
    );
    assert!(stops
        .iter()
        .any(|s| s.contains("Reveal Folder: Repo config")));
    let (all, _) = open("Shortcuts");
    for entry in crate::REGISTERED_BINDINGS {
        let line = format!("Label \"{}: ", entry.label);
        assert!(all.iter().any(|n| n.starts_with(&line)), "no {line}");
    }
    open("General");
}

/// Without a screen reader, a dialog opened with the mouse gives the keyboard
/// to the list when it closes, so ↑/↓/Enter work there.
#[gpui::test]
fn after_the_mouse_the_list_gets_the_focus(cx: &mut TestAppContext) {
    cx.disable_accessibility();
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    cx.simulate_keystrokes(&ui::keystroke("cmd-f"));
    cx.simulate_mouse_move(gpui::point(px(5.), px(5.)), None, gpui::Modifiers::none());
    view.update_in(cx, |app, window, cx| {
        app.on_open_settings(&OpenSettings, window, cx);
        app.close_dialog(window, cx);
    });
    cx.run_until_parked();
    let on_list = view.update_in(cx, |app, window, _| app.focus_handle.is_focused(window));
    assert!(on_list);
}

#[gpui::test]
fn toggles_and_disabled_controls_say_their_state(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");
    cx.simulate_keystrokes(&ui::keystroke("cmd-backspace"));
    let tree = Tree::read(cx);
    tree.assert_has("Label \"This worktree has uncommitted changes.\"");
    assert!(!tree.can_press("Button \"Remove\""), "Force is off");

    // Force is the first control in the dialog.
    cx.simulate_keystrokes("shift-tab shift-tab");
    press(cx, "space");
    let tree = Tree::read(cx);
    assert_eq!(
        tree.focused(),
        "CheckBox \"Force (discard uncommitted changes)\" on"
    );
    assert!(tree.can_press("Button \"Remove\""));
}

#[gpui::test]
fn the_other_dialogs_name_their_controls(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.add_merged_worktree("done");
    let code = fx.non_repo_dir("code");
    fx.sibling_repo("code/alpha");
    fx.sibling_repo("code/beta");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // Several worktrees at once.
    view.update_in(cx, |app, window, cx| {
        app.multi_selected = app.visible_rows.iter().copied().collect();
        app.on_remove_selected(&RemoveSelected, window, cx);
    });
    let tree = Tree::read(cx);
    assert!(tree.focus_is_in("AlertDialog \"Remove Worktrees\""));
    tree.assert_has("Label \"2 worktrees will be removed:\"");
    tree.assert_has("Label \"This will remove 1 worktree.\"");
    assert_stops(
        &walk(cx),
        &[
            "CheckBox \"Force (lose uncommitted changes and unpushed commits)\" off",
            "Button \"Remove\"",
        ],
    );
    cx.simulate_keystrokes("escape");

    view.update_in(cx, |app, window, cx| app.open_add_host_dialog(window, cx));
    assert_eq!(Tree::read(cx).focused(), "TextInput \"Name\"");
    assert_stops(
        &walk(cx),
        &[
            "TextInput \"SSH destination\"",
            "TextInput \"Roots (comma-separated, optional)\"",
            "Button \"Add Host\"",
        ],
    );
    cx.simulate_keystrokes("escape");

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![code], window, cx)
    });
    cx.run_until_parked();
    assert_stops(
        &walk(cx),
        &[
            "CheckBox \"alpha\" on",
            "CheckBox \"beta\" on",
            "Button \"Select None\"",
            "Button \"Add 2 Repositories\"",
        ],
    );
    cx.simulate_keystrokes("escape");

    view.update_in(cx, |app, window, cx| {
        app.editors = vec![Editor {
            name: "Zed",
            command: "zed".to_string(),
        }];
        app.prefs.editor = None;
        let path = app.rows[0].path.clone();
        app.ask_for_editor(path, None, None, window, cx);
    });
    let tree = Tree::read(cx);
    assert_eq!(tree.focused(), "Dialog \"Choose your editor\"");
    assert_stops(
        &walk(cx),
        &["ListBoxOption \"Zed\"", "TextInput \"Editor command\""],
    );
}

#[gpui::test]
fn the_palette_reads_out_the_highlighted_result(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (_view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    cx.simulate_keystrokes(&ui::keystroke("cmd-k"));
    Tree::read(cx).assert_has("ListBoxOption \"main\" selected");
    cx.simulate_keystrokes("down");
    Tree::read(cx).assert_has("ListBoxOption \"feature-x\" selected");
    cx.simulate_input("new work");
    let tree = Tree::read(cx);
    tree.assert_has("Label \"New Worktree, 1 of 1\"");
    tree.assert_has("ListBoxOption \"New Worktree\" selected");
    cx.simulate_input("zzz");
    Tree::read(cx).assert_has("Label \"No matches\"");
}

#[gpui::test]
fn context_menus_open_and_read_from_the_keyboard(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");
    cx.simulate_keystrokes("shift-f10");
    assert_eq!(Tree::read(cx).focused(), "Menu \"Context menu\"");
    cx.simulate_keystrokes("down");
    let first = Tree::read(cx).focused();
    assert!(first.starts_with("MenuItem \"Open"), "{first}");
    cx.simulate_keystrokes("escape");
    assert!(Tree::read(cx)
        .focused()
        .starts_with("ListBoxOption \"feature-x, "));

    // On a focused sidebar row it is that row's menu.
    tab_to(cx, "ListBoxOption \"repo, ");
    cx.simulate_keystrokes("shift-f10");
    Tree::read(cx).assert_has("MenuItem \"Remove from Sidebar\"");
}

/// Enter presses the focused control. On the list it opens the selected
/// worktree, wherever the selection came from.
#[gpui::test]
fn enter_goes_to_the_focused_control(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    tab_to(cx, "Button \"New Worktree\"");
    press(cx, "enter");
    assert_eq!(Tree::read(cx).focused(), "TextInput \"Branch\"");
    view.read_with(cx, |app, _| assert!(app.opening_in_editor.is_empty()));

    // The Base list follows the arrow keys and is read out.
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    let reads = |cx: &mut VisualTestContext, position: &str| {
        let all = Tree::read(cx).all();
        all.iter().any(|node| node.contains(position))
    };
    assert!(reads(cx, ", 1 of "));
    cx.simulate_keystrokes("down");
    assert!(reads(cx, ", 2 of "));
}

#[gpui::test]
fn files_and_changes_read_as_a_tree_and_lines(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let worktree = fx.worktree_path("feature-x");
    std::fs::create_dir_all(worktree.join("docs")).unwrap();
    fx.write_untracked(&worktree.join("docs"), "guide.md", "hello\n");
    std::fs::write(worktree.join("README.md"), "changed\n").unwrap();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");

    cx.simulate_keystrokes(&ui::keystroke("cmd-2"));
    cx.run_until_parked();
    let tree = Tree::read(cx);
    tree.assert_has("Tree \"Files\"");
    tree.assert_has("TreeItem \"docs, untracked\" collapsed");
    tree.assert_has("TreeItem \"README.md, modified\"");
    view.update_in(cx, |app, _, cx| app.toggle_file_dir("docs".into(), cx));
    cx.run_until_parked();
    Tree::read(cx).assert_has("TreeItem \"docs, untracked\" expanded");
    walk(cx);

    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    cx.run_until_parked();
    let tree = Tree::read(cx);
    tree.assert_has("Button \"README.md, modified\" expanded");
    tree.assert_has("Label \"removed 1: seed\"");
    tree.assert_has("Label \"added 1: changed\"");
    walk(cx);
}

#[gpui::test]
fn messages_that_appear_on_their_own_are_text(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    view.update_in(cx, |app, _, cx| app.set_error("could not fetch", cx));
    Tree::read(cx).assert_has("Label \"could not fetch\"");

    // One that stays can be dismissed from the keyboard.
    view.update_in(cx, |app, _, cx| {
        app.set_error("Deleted branch x", cx);
        app.status.as_mut().unwrap().keep = true;
        cx.notify();
    });
    assert_stops(&walk(cx), &["Button \"Dismiss message\""]);

    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    cx.simulate_input("bad name");
    let tree = Tree::read(cx);
    tree.assert_has("Label \"A branch name can't contain spaces.\"");
    tree.assert_has("Button \"Use bad-name\"");
}

#[gpui::test]
fn running_a_command_keeps_the_focus_in_the_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");
    cx.simulate_keystrokes(&ui::keystroke("cmd-e"));
    cx.simulate_input("echo hello");
    cx.simulate_keystrokes("enter");
    assert_eq!(Tree::read(cx).focused(), "Dialog \"Run Command\"");
    run_until(cx, &view, |app| {
        app.run_command_progress()
            .is_some_and(|progress| progress.outcome.is_some())
    });
    let tree = Tree::read(cx);
    tree.assert_has("Log \"Output\"");
    tree.assert_has("Label \"hello\"");
    tree.assert_has("Label \"Exited 0\"");
}

#[gpui::test]
fn an_empty_window_says_what_to_do(cx: &mut TestAppContext) {
    let _fx = Fixture::new();
    let (_view, cx) = open_app(cx, None);
    cx.run_until_parked();
    let tree = Tree::read(cx);
    assert_eq!(tree.focused(), "Application \"wtm\"");
    tree.assert_has("Label \"No repository open\"");
    assert_stops(&walk(cx), &["Button \"Choose Folder…\""]);
}

#[gpui::test]
fn a_hosts_worktrees_are_named(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _, cx| {
        app.hosts = vec![fx.host()];
        app.select_host(fx.host(), cx);
    });
    run_until(cx, &view, |app| {
        app.host.as_ref().is_some_and(|h| h.sized && !h.scanning)
    });
    let tree = Tree::read(cx);
    tree.assert_has("ListBox \"Worktrees on this host\"");
    tree.assert_has("ListBoxOption \"box, box-alias\" selected");
    assert!(!tree
        .all()
        .iter()
        .any(|n| n.starts_with("Heading") && n.contains("\"\"")));
    assert_stops(
        &walk(cx),
        &["Button \"Rescan\"", "Button \"Clean Up repo\""],
    );
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "a control needs a name")]
fn a_control_without_a_name_is_refused() {
    let _ = div().id("x").role(Role::Button).on_press(|_, _, _| {});
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "a control needs a role")]
fn a_control_without_a_role_is_refused() {
    let _ = div().id("x").on_press(|_, _, _| {});
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "a disabled control must not be pressable")]
fn a_disabled_control_cannot_be_pressable() {
    let _ = ui::disabled(
        div()
            .id("x")
            .role(Role::Button)
            .aria_label("Save")
            .on_press(|_, _, _| {}),
    );
}

#[gpui::test]
fn add_repositories_confirm_leaves_tab_order_when_none_selected(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let code = fx.non_repo_dir("code");
    fx.sibling_repo("code/alpha");
    fx.sibling_repo("code/beta");
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, window, cx| {
        app.open_folders(vec![code], window, cx)
    });
    cx.run_until_parked();

    // Unselect every repository via the "Select None" button so the confirm
    // button becomes disabled.
    tab_to(cx, "Button \"Select None\"");
    press(cx, "space");
    let tree = Tree::read(cx);
    assert!(!tree.can_press("Button \"Add 0 Repositories\""));
    let stops = walk(cx);
    assert!(
        !stops.iter().any(|s| s == "Button \"Add 0 Repositories\""),
        "disabled confirm button must not stay in Tab order: {stops:#?}"
    );
}

#[gpui::test]
fn host_list_is_a_listbox_and_main_host_worktree_is_disabled(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    fx.fake_ssh(LOCAL_SSH);
    let (view, cx) = open_app(cx, None);
    view.update_in(cx, |app, _, cx| {
        app.hosts = vec![fx.host()];
        app.select_host(fx.host(), cx);
    });
    run_until(cx, &view, |app| {
        app.host.as_ref().is_some_and(|h| h.sized && !h.scanning)
    });

    let tree = Tree::read(cx);
    tree.assert_has("ListBox \"Hosts\"");
    let main_row = tree
        .all()
        .into_iter()
        .find(|n| n.starts_with("ListBoxOption \"main, main worktree,"))
        .expect("main worktree row on host");
    assert!(
        !tree.can_press(&main_row),
        "main host worktree row must not be pressable"
    );
    let stops = walk(cx);
    assert!(
        !stops.contains(&main_row),
        "disabled main host worktree row must not be a Tab stop: {stops:#?}"
    );
}

#[gpui::test]
fn toolbar_fetch_is_disabled_while_fetching(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    view.update_in(cx, |app, _, cx| {
        app.fetching = true;
        cx.notify();
    });
    let tree = Tree::read(cx);
    assert!(!tree.can_press("Button \"Fetching…\""));
    let stops = walk(cx);
    assert!(
        !stops.iter().any(|s| s == "Button \"Fetching…\""),
        "Fetching… button must not be a Tab stop while disabled: {stops:#?}"
    );
}

#[gpui::test]
fn duplicate_diff_notes_do_not_collide(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let worktree = fx.worktree_path("feature-x");
    std::fs::write(worktree.join("a.bin"), b"\x00\x01\x02").unwrap();
    std::fs::write(worktree.join("b.bin"), b"\x00\x03\x04").unwrap();
    git(&worktree, &["add", "a.bin", "b.bin"]);
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");

    cx.simulate_keystrokes(&ui::keystroke("cmd-3"));
    cx.run_until_parked();
    let tree = Tree::read(cx);
    let binary_notes = tree
        .all()
        .into_iter()
        .filter(|n| n == "Label \"Binary file, no preview\"")
        .count();
    assert_eq!(binary_notes, 2);
}

#[gpui::test]
fn duplicate_a11y_ids_in_commits_refs_errors_candidates_and_recent_commands(
    cx: &mut TestAppContext,
) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // 1. Two commits with the same short id in Details.
    view.update_in(cx, |app, _, cx| {
        app.details = Some(wtm::worktree::WorktreeDetails {
            upstream: None,
            dirty_files: Vec::new(),
            dirty_total: Some(0),
            commits: vec![
                wtm::worktree::CommitLine {
                    id: "abc1234".into(),
                    summary: "first".into(),
                },
                wtm::worktree::CommitLine {
                    id: "abc1234".into(),
                    summary: "second".into(),
                },
            ],
        });
        app.details_loaded = true;
        cx.notify();
    });
    let tree = Tree::read(cx);
    tree.assert_has("Label \"Commit abc1234: first\"");
    tree.assert_has("Label \"Commit abc1234: second\"");

    // 2. Duplicate ref names in the Create base picker + equal name-note & submit error.
    cx.simulate_keystrokes(&ui::keystroke("cmd-n"));
    cx.simulate_input("bad name");
    view.update_in(cx, |app, _, cx| {
        if let Some(Dialog::Create(state)) = app.dialog.as_mut() {
            state.base_refs = vec![
                data::RefInfo {
                    name: "origin/main".into(),
                    kind: data::RefKind::Local,
                    subject: Some("local".into()),
                    short_id: Some("1111111".into()),
                },
                data::RefInfo {
                    name: "origin/main".into(),
                    kind: data::RefKind::Remote {
                        remote: "origin".into(),
                    },
                    subject: Some("remote".into()),
                    short_id: Some("2222222".into()),
                },
            ];
            state.base_picker_open = true;
            state.error = Some("A branch name can't contain spaces.".into());
            cx.notify();
        }
    });
    let tree = Tree::read(cx);
    let same_refs = tree
        .all()
        .into_iter()
        .filter(|n| n.starts_with("ListBoxOption \"origin/main"))
        .count();
    assert_eq!(same_refs, 2);
    cx.simulate_keystrokes("escape escape");

    // 3. Duplicate candidate paths in Prune.
    view.update_in(cx, |app, window, cx| {
        let mut state = dialogs::PruneState::new();
        let dup = wtm::commands::prune::PruneCandidate {
            info: app.rows[0].clone(),
            reasons: vec!["merged"],
            delete_branch: false,
        };
        state.candidates = vec![dup.clone(), dup];
        app.dialog = Some(Dialog::Prune(state));
        app.focus_overlay(&app.dialog_safe_focus.clone(), window, cx);
        cx.notify();
    });
    let _ = Tree::read(cx);
    cx.simulate_keystrokes("escape");

    // 4. Duplicate recent commands loaded from prefs in Run Command.
    view.update_in(cx, |app, _, cx| {
        let key = app.active.as_ref().unwrap().path().to_path_buf();
        app.prefs
            .recent_commands
            .insert(key, vec!["cargo test".into(), "cargo test".into()]);
        cx.notify();
    });
    cx.simulate_keystrokes(&ui::keystroke("cmd-e"));
    let tree = Tree::read(cx);
    let recents = tree
        .all()
        .into_iter()
        .filter(|n| n == "ListBoxOption \"cargo test\"")
        .count();
    assert_eq!(recents, 2);
    cx.simulate_keystrokes("escape");

    // 5. Duplicate repo paths and candidate paths in Host confirm dialog.
    view.update_in(cx, |app, window, cx| {
        let dup = wtm::commands::prune::PruneCandidate {
            info: app.rows[0].clone(),
            reasons: vec!["merged"],
            delete_branch: false,
        };
        let repo_path = fx.root().to_path_buf();
        app.hosts = vec![fx.host()];
        app.select_host(fx.host(), cx);
        app.host_dialog = Some(hosts::HostDialog::Confirm(hosts::HostConfirmState {
            kind: hosts::ConfirmKind::CleanUp,
            groups: vec![
                (
                    repo_path.clone(),
                    vec![(dup.clone(), None), (dup.clone(), None)],
                ),
                (repo_path, vec![(dup, None)]),
            ],
            force: false,
        }));
        app.focus_overlay(&app.dialog_safe_focus.clone(), window, cx);
        cx.notify();
    });
    let _ = Tree::read(cx);
}

#[gpui::test]
fn choosing_editor_and_async_dialog_completion_restore_focus(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // Move keyboard focus to a toolbar button.
    tab_to(cx, "Button \"Search\"");
    let before = Tree::read(cx).focused();
    assert_eq!(before, "Button \"Search\"");

    // Choosing an editor restores focus back to that control.
    view.update_in(cx, |app, window, cx| {
        app.editors = vec![Editor {
            name: "True",
            command: "true".into(),
        }];
        app.prefs.editor = None;
        let path = app.rows[0].path.clone();
        app.ask_for_editor(path, None, None, window, cx);
    });
    assert_eq!(Tree::read(cx).focused(), "Dialog \"Choose your editor\"");
    view.update_in(cx, |app, window, cx| {
        app.choose_editor("true".into(), window, cx);
    });
    cx.run_until_parked();
    assert_eq!(Tree::read(cx).focused(), before);

    // Async dialog close (no `&mut Window`) restores focus on the next render.
    cx.simulate_keystrokes(&ui::keystroke("cmd-shift-p"));
    assert_eq!(Tree::read(cx).focused(), "Button \"Cancel\"");
    view.update_in(cx, |app, _, cx| {
        app.dialog = None;
        cx.notify();
    });
    assert_eq!(Tree::read(cx).focused(), before);
}

#[gpui::test]
fn vanished_focused_control_returns_focus_to_the_list(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");

    // 1. Dismissing a kept status banner while its Dismiss button has focus.
    view.update_in(cx, |app, _, cx| {
        app.set_error("Deleted branch x", cx);
        app.status.as_mut().unwrap().keep = true;
        cx.notify();
    });
    tab_to(cx, "Button \"Dismiss message\"");
    press(cx, "space");
    cx.run_until_parked();
    assert!(
        Tree::read(cx)
            .focused()
            .starts_with("ListBoxOption \"feature-x, "),
        "focus must return to the list after Dismiss vanishes"
    );

    // 2. Hiding the sidebar while a sidebar control has focus.
    tab_to(cx, "Button \"Settings\"");
    cx.simulate_keystrokes(&ui::keystroke("cmd-b"));
    cx.run_until_parked();
    assert!(
        Tree::read(cx)
            .focused()
            .starts_with("ListBoxOption \"feature-x, "),
        "focus must return to the list after the sidebar hides"
    );

    // 3. Hiding the detail panel while a detail-panel tab has focus.
    tab_to(cx, "Tab \"Overview\" selected");
    cx.simulate_keystrokes(&ui::keystroke("cmd-i"));
    cx.run_until_parked();
    assert!(
        Tree::read(cx)
            .focused()
            .starts_with("ListBoxOption \"feature-x, "),
        "focus must return to the list after the detail panel hides"
    );
}

#[gpui::test]
fn shift_f10_does_not_open_context_menu_over_a_dialog(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-,"));
    assert_eq!(Tree::read(cx).focused(), "Dialog \"Settings\"");

    cx.simulate_keystrokes("shift-f10");
    cx.run_until_parked();
    view.read_with(cx, |app, _| {
        assert!(!app.context_menu.is_open());
    });
    assert_eq!(Tree::read(cx).focused(), "Dialog \"Settings\"");

    // Direct openers are also ignored while an overlay is open.
    view.update_in(cx, |app, _, cx| {
        app.open_worktree_context_menu(0, KEYBOARD_MENU_POSITION, cx);
        app.open_repo_context_menu(fx.root().to_path_buf(), KEYBOARD_MENU_POSITION, cx);
    });
    view.read_with(cx, |app, _| {
        assert!(!app.context_menu.is_open());
    });
}

#[gpui::test]
fn page_note_remove_opens_single_remove_even_with_multi_selection(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    // Mark feature-x clean & merged, and multi-select both rows with feature-x as anchor.
    view.update_in(cx, |app, _, cx| {
        let feat_ix = app
            .rows
            .iter()
            .position(|r| r.display_name() == "feature-x")
            .unwrap();
        let main_ix = app.rows.iter().position(|r| r.is_main).unwrap();
        if let Some(status) = app.rows[feat_ix].status.as_mut() {
            status.dirty = false;
            status.dirty_count = 0;
            status.merged = true;
            status.new = false;
            status.unique_commits = Some(0);
        }
        app.selected = Some(feat_ix);
        app.multi_selected = [main_ix, feat_ix].into_iter().collect();
        cx.notify();
    });

    tab_to(cx, "Button \"Remove…\"");
    press(cx, "space");
    cx.run_until_parked();

    view.read_with(cx, |app, _| {
        assert!(
            app.bulk_remove.is_none(),
            "the page's Remove… button must act on the page's worktree, not bulk-remove"
        );
        match &app.dialog {
            Some(Dialog::Remove(state)) => {
                assert_eq!(state.target.display_name(), "feature-x");
            }
            _ => panic!("expected single-worktree Remove dialog for feature-x"),
        }
    });
}

#[gpui::test]
fn focus_filter_shortcut_is_ignored_without_visible_list(cx: &mut TestAppContext) {
    // 1. No repository open.
    let (view, cx) = open_app(cx, None);
    cx.run_until_parked();
    cx.simulate_keystrokes(&ui::keystroke("cmd-f"));
    view.update_in(cx, |app, window, cx| {
        assert!(
            !app.filter_input.focus_handle(cx).is_focused(window),
            "Cmd+F must not focus hidden filter_input with no repository open"
        );
    });

    // 2. Repository open with empty rows.
    let fx = Fixture::new();
    view.update_in(cx, |app, _, cx| {
        app.active = Some(fx.open());
        app.rows.clear();
        app.on_rows_changed(cx);
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_keystrokes(&ui::keystroke("cmd-f"));
    view.update_in(cx, |app, window, cx| {
        assert!(
            !app.filter_input.focus_handle(cx).is_focused(window),
            "Cmd+F must not focus hidden filter_input when repo has no rows"
        );
    });

    // 3. Host view active.
    fx.fake_ssh(LOCAL_SSH);
    view.update_in(cx, |app, _, cx| {
        app.hosts = vec![fx.host()];
        app.select_host(fx.host(), cx);
    });
    run_until(cx, &view, |app| {
        app.host.as_ref().is_some_and(|h| h.sized && !h.scanning)
    });
    cx.simulate_keystrokes(&ui::keystroke("cmd-f"));
    view.update_in(cx, |app, window, cx| {
        assert!(
            !app.filter_input.focus_handle(cx).is_focused(window),
            "Cmd+F must not focus hidden filter_input while viewing a host"
        );
    });
}

#[gpui::test]
fn duplicate_changed_files_and_multiple_notes_have_distinct_a11y_ids(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();
    select(&view, cx, "feature-x");

    view.update_in(cx, |app, _, cx| {
        let feat_ix = app.selected.unwrap();
        app.rows[feat_ix].is_locked = true;
        if let Some(status) = app.rows[feat_ix].status.as_mut() {
            status.dirty = true;
            status.dirty_count = 2;
            status.ahead = Some(3);
            status.behind = Some(1);
        }
        app.details = Some(wtm::worktree::WorktreeDetails {
            upstream: Some("origin/feature-x".into()),
            dirty_files: vec!["dup.rs".into(), "dup.rs".into()],
            dirty_total: Some(2),
            commits: Vec::new(),
        });
        app.details_loaded = true;
        cx.notify();
    });

    let tree = Tree::read(cx);
    let dup_files = tree
        .all()
        .into_iter()
        .filter(|n| n == "Button \"dup.rs\"")
        .count();
    assert_eq!(
        dup_files, 2,
        "two identically named changed files must not collide"
    );
    tree.assert_has("Label \"Locked, so Git keeps it.\"");
    tree.assert_has("Label \"2 files have changes that are not committed.\"");
    tree.assert_has("Label \"3 commits to push.\"");
    tree.assert_has("Label \"1 commit to pull.\"");
}

#[gpui::test]
fn focus_stays_inside_overlay_when_focused_control_disappears(cx: &mut TestAppContext) {
    let fx = Fixture::new();
    let (view, cx) = open_app(cx, Some(fx.open()));
    cx.run_until_parked();

    cx.simulate_keystrokes(&ui::keystroke("cmd-,"));
    tab_to(cx, "Button \"Auto\"");
    assert_eq!(Tree::read(cx).focused(), "Button \"Auto\"");

    // Switching pages unmounts "Auto" while it holds focus; focus must stay on
    // the Settings dialog instead of being stranded on an unmounted handle.
    view.update_in(cx, |app, _, cx| {
        app.show_settings_page(settings::SettingsPage::Shortcuts, cx);
    });
    cx.run_until_parked();
    assert_eq!(Tree::read(cx).focused(), "Dialog \"Settings\"");
}
