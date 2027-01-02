//! The macOS menu bar, and the app-wide actions only it needs. Every other
//! item runs an action that already has a button or a shortcut.
//!
//! gpui greys out an item when nothing on screen handles its action, so most
//! items turn off by themselves while no window is open. The global handlers
//! in [`init`] are the ones that must work without a window: they open it
//! first.

use gpui::{actions, App, KeyBinding, Menu, MenuItem, OsAction, PromptLevel, SystemMenuType};

use crate::app::{self, WtmApp};
use crate::{show_window, text_input, with_window};

actions!(
    wtm,
    [
        About,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        CloseWindow,
        Minimize,
        Zoom,
        ShowMainWindow,
        OpenInEditor,
        OpenDocumentation,
        OpenCommandLineHelp,
        ReportProblem,
    ]
);

const PROJECT_URL: &str = "https://github.com/codenameakshay/wtm-manager";

pub fn init(cx: &mut App) {
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("alt-cmd-h", HideOthers, None),
            KeyBinding::new("cmd-m", Minimize, None),
            KeyBinding::new("cmd-w", CloseWindow, None),
            // Bind Edit-menu shortcuts in the `TextInput` context before
            // `cx.set_menus` builds the macOS menu bar, so Edit shows ⌘X/⌘C/
            // ⌘V/⌘A and native panels (such as NSOpenPanel) keep standard
            // editing shortcuts even before any `TextInput` is constructed.
            // Scoped to `TextInput` so `WtmApp`'s `cmd-c` (Copy Path) stays
            // untouched on the worktree list.
            KeyBinding::new("cmd-x", text_input::Cut, Some("TextInput")),
            KeyBinding::new("cmd-c", text_input::Copy, Some("TextInput")),
            KeyBinding::new("cmd-v", text_input::Paste, Some("TextInput")),
            KeyBinding::new("cmd-a", text_input::SelectAll, Some("TextInput")),
        ]);
    }

    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &ShowMainWindow, cx| cx.defer(|cx| show_window(Vec::new(), cx)));
    cx.on_action(|_: &About, cx| {
        with_window(cx, |_, window, cx| {
            let version = format!("wtm {}", env!("CARGO_PKG_VERSION"));
            drop(window.prompt(
                PromptLevel::Info,
                &version,
                Some(env!("CARGO_PKG_DESCRIPTION")),
                &["OK"],
                cx,
            ));
        })
    });
    cx.on_action(|action: &app::OpenSettings, cx| {
        let action = action.clone();
        with_window(cx, move |app, window, cx| {
            app.on_open_settings(&action, window, cx)
        })
    });
    cx.on_action(|action: &app::AddRepository, cx| {
        let action = action.clone();
        with_window(cx, move |app, window, cx| {
            app.on_add_repository(&action, window, cx)
        })
    });
    cx.on_action(|_: &OpenDocumentation, cx| {
        cx.open_url(&format!("{PROJECT_URL}/blob/main/docs/app.md"))
    });
    cx.on_action(|_: &OpenCommandLineHelp, cx| open_command_line_help(cx));
    cx.on_action(|_: &ReportProblem, cx| cx.open_url(&report_problem_url()));

    cx.set_menus(menus());
}

/// The app and the terminal command are separate downloads.
pub fn open_command_line_help(cx: &App) {
    cx.open_url(&format!("{PROJECT_URL}#install"));
}

/// A new GitHub issue that already names the version and system, so a report
/// does not need a round trip to ask for them.
fn report_problem_url() -> String {
    let body = format!(
        "What happened:\n\n\nWhat you expected:\n\n\nwtm app {} on {} ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    let mut url = url::Url::parse(PROJECT_URL).expect("PROJECT_URL is a valid URL");
    url.path_segments_mut()
        .expect("PROJECT_URL has a path")
        .extend(["issues", "new"]);
    url.query_pairs_mut().append_pair("body", &body);
    url.into()
}

fn menus() -> Vec<Menu> {
    let menu = |name: &'static str, items| Menu::new(name).items(items);
    vec![
        menu(
            "wtm",
            vec![
                MenuItem::action("About wtm", About),
                MenuItem::separator(),
                MenuItem::action("Settings…", app::OpenSettings),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Hide wtm", Hide),
                MenuItem::action("Hide Others", HideOthers),
                MenuItem::action("Show All", ShowAll),
                MenuItem::separator(),
                MenuItem::action("Quit wtm", Quit),
            ],
        ),
        menu(
            "File",
            vec![
                MenuItem::action("New Worktree…", app::NewWorktree),
                MenuItem::action("Add Repository…", app::AddRepository),
                MenuItem::action("Add Host…", app::AddHost),
                MenuItem::separator(),
                MenuItem::action(
                    "Remove Missing from Sidebar",
                    app::RemoveMissingRepositories,
                ),
                MenuItem::separator(),
                MenuItem::action("Close Window", CloseWindow),
            ],
        ),
        menu(
            "Edit",
            vec![
                MenuItem::os_action("Cut", text_input::Cut, OsAction::Cut),
                MenuItem::os_action("Copy", text_input::Copy, OsAction::Copy),
                MenuItem::os_action("Paste", text_input::Paste, OsAction::Paste),
                MenuItem::os_action("Select All", text_input::SelectAll, OsAction::SelectAll),
                MenuItem::separator(),
                MenuItem::action("Filter Worktrees", app::FocusFilter),
            ],
        ),
        menu(
            "View",
            vec![
                MenuItem::action("Command Palette…", app::OpenPalette),
                MenuItem::separator(),
                MenuItem::action("Toggle Sidebar", app::ToggleSidebar),
                MenuItem::action("Toggle Worktree Page", app::ToggleDetailPanel),
                MenuItem::separator(),
                MenuItem::action("Overview", app::ShowDetailsTab),
                MenuItem::action("Files", app::ShowFilesTab),
                MenuItem::action("Changes", app::ShowChangesTab),
                MenuItem::separator(),
                MenuItem::action("Reload", app::Reload),
            ],
        ),
        menu(
            "Worktree",
            vec![
                // Uses a dedicated menu-only action rather than
                // `app::OpenSelected`: `OpenSelected` is bound to bare
                // `"enter"`, which gpui 0.2.2's `key_to_native` passes to
                // `NSMenuItem` verbatim as an unmodified `"enter"` key
                // equivalent.
                MenuItem::action("Open in Editor", OpenInEditor),
                MenuItem::action("Open in Terminal", app::OpenInTerminal),
                MenuItem::action(crate::ui::REVEAL_LABEL, app::RevealInFinder),
                MenuItem::action("Copy Path", app::CopyPath),
                MenuItem::action("Run Command…", app::RunCommand),
                MenuItem::action("Open on Remote…", app::OpenOnRemote),
                MenuItem::separator(),
                MenuItem::action("Fetch", app::FetchRemote),
                MenuItem::separator(),
                MenuItem::action("Remove Worktree…", app::RemoveSelected),
                MenuItem::action("Prune Worktrees…", app::PruneRepo),
            ],
        ),
        // gpui hands the menu with this exact name to macOS, which adds the
        // list of open windows.
        menu(
            "Window",
            vec![
                MenuItem::action("Minimize", Minimize),
                MenuItem::action("Zoom", Zoom),
                MenuItem::separator(),
                MenuItem::action("Show wtm Window", ShowMainWindow),
            ],
        ),
        menu(
            "Help",
            vec![
                MenuItem::action("wtm Documentation", OpenDocumentation),
                MenuItem::action("Install the Terminal Command", OpenCommandLineHelp),
                MenuItem::separator(),
                MenuItem::action("Report a Problem…", ReportProblem),
            ],
        ),
    ]
}

/// Close the window the way the red button does: gpui's `remove_window` skips
/// the should-close callback that saves the window's position.
pub fn close_window(app: &mut WtmApp, window: &mut gpui::Window) {
    crate::save_prefs_with_window_frame(app, window);
    window.remove_window();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_report_names_the_version_and_the_system() {
        let url = url::Url::parse(&report_problem_url()).unwrap();
        assert_eq!(url.path(), "/codenameakshay/wtm-manager/issues/new");
        let (key, body) = url.query_pairs().next().unwrap();
        assert_eq!(key, "body");
        assert!(body.contains(env!("CARGO_PKG_VERSION")));
        assert!(body.contains(std::env::consts::OS));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn macos_menus_register_edit_shortcuts_and_avoid_bare_key_equivalents(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::KeyContext;

        cx.update(|cx| {
            cx.bind_keys(crate::registered_key_bindings());
            init(cx);

            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            // Every Edit OsAction must already be in the keymap before
            // `set_menus` runs, scoped to TextInput so it does not steal
            // `cmd-c` from the worktree list.
            for action in [
                Box::new(text_input::Cut) as Box<dyn gpui::Action>,
                Box::new(text_input::Copy),
                Box::new(text_input::Paste),
                Box::new(text_input::SelectAll),
            ] {
                let mut bindings = keymap.bindings_for_action(action.as_ref());
                let binding = bindings.next().expect("Edit action must be bound for menu");
                assert!(binding.keystrokes()[0].modifiers().platform);
            }

            let mut list_ctx = KeyContext::new_with_defaults(gpui::OperatingSystem::Mac);
            list_ctx.add("WtmApp");
            let mut input_ctx = KeyContext::new_with_defaults(gpui::OperatingSystem::Mac);
            input_ctx.add("TextInput");
            let cmd_c = [gpui::Keystroke::parse("cmd-c").unwrap()];
            let (list_matches, _) = keymap.bindings_for_input(&cmd_c, &[list_ctx.clone()]);
            assert!(
                list_matches
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&app::CopyPath)),
                "cmd-c on the list must stay CopyPath"
            );
            let (input_matches, _) = keymap.bindings_for_input(&cmd_c, &[list_ctx, input_ctx]);
            assert!(
                input_matches
                    .first()
                    .is_some_and(|b| b.action().partial_eq(&text_input::Copy)),
                "cmd-c in a text field must stay text_input::Copy"
            );

            // No menu item should resolve to an unmodified keystroke or bare
            // `"enter"` (which gpui's `key_to_native` passes verbatim to AppKit).
            for menu in menus() {
                for item in menu.items {
                    if let MenuItem::Action { action, name, .. } = item {
                        if let Some(binding) = keymap.bindings_for_action(action.as_ref()).next() {
                            let stroke = &binding.keystrokes()[0];
                            let mods = stroke.modifiers();
                            assert!(
                                mods.platform || mods.control || mods.alt,
                                "menu item {name:?} has unmodified shortcut {:?}",
                                stroke.key()
                            );
                            assert_ne!(
                                stroke.key(),
                                "enter",
                                "menu item {name:?} must not use bare enter"
                            );
                        }
                    }
                }
            }
        });
    }
}
