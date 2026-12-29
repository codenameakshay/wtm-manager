//! Open in Editor: opening a worktree, asking for an editor when none can be
//! used, and storing the choice. The editors themselves are in
//! [`crate::editors`].

use super::*;

use wtm::commands::open;

use crate::detail_panel::truncate_tail;
use crate::editors::{self, Choice, Editor};

/// The "choose an editor" dialog, mutually exclusive with the other overlays.
pub(super) struct EditorPrompt {
    /// The worktree to open once an editor is chosen.
    path: PathBuf,
    /// Why the editor that is set was not used.
    pub(super) problem: Option<String>,
}

impl WtmApp {
    /// Open `path` in the user's editor, or ask which one that is. Shared by
    /// every Open in Editor button, menu item and shortcut.
    pub(super) fn open_path_in_editor(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.opening_editor {
            return;
        }
        let Some(repo) = self.active.clone() else {
            return;
        };
        self.opening_editor = true;
        let setting = self.prefs.editor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let target = path.clone();
            let (choice, installed) = cx
                .background_spawn(async move {
                    // `$VISUAL` and `$EDITOR` are usually set by the shell.
                    let _ = wtm::shell_env::wait();
                    let configured = open::configured_editor(&repo.config);
                    let mut choice = editors::choose(setting.as_deref(), configured);
                    if let Choice::Open(command) = &choice {
                        if let Err(e) = wtm::platform::ensure_local(&target) {
                            return (Err(e.to_string()), None);
                        }
                        if let Err(e) = editors::launch(command, &target) {
                            choice = Choice::Ask(Some(e));
                        }
                    }
                    (Ok(choice), Some(editors::installed()))
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.opening_editor = false;
                if let Some(installed) = installed {
                    this.editors = installed;
                }
                match choice {
                    Ok(Choice::Open(command)) => {
                        let editor = editors::label(&command, &this.editors).to_string();
                        this.set_info(format!("opened {} in {editor}", path.display()), cx);
                    }
                    Ok(Choice::Ask(problem)) => {
                        this.ask_for_editor(path, problem, None, window, cx)
                    }
                    Err(e) => this.set_error(format!("open failed: {e}"), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    fn ask_for_editor(
        &mut self,
        path: PathBuf,
        problem: Option<String>,
        attempted: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A second press before the dialog was up.
        if self.editor_prompt.is_some() {
            return;
        }
        // Something else opened while the editor was being looked up.
        if self.overlay_open() {
            let problem = problem.unwrap_or_else(|| "no editor is set".to_string());
            self.set_error(format!("open failed: {problem}"), cx);
            return;
        }
        let field_command = attempted.or_else(|| self.prefs.editor.clone());
        self.show_editor_in_field(field_command.as_deref(), window, cx);
        self.editor_prompt = Some(EditorPrompt { path, problem });
        // On the root, not on a button: the Enter key that opened this dialog
        // may still be down, and releasing it would press the button.
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Look for installed editors, for the Settings sheet.
    pub(super) fn refresh_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_stored_editor(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let installed = cx
                .background_spawn(async {
                    let _ = wtm::shell_env::wait();
                    editors::installed()
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.editors = installed;
                // Not over what the user is typing.
                if !this.editor_input.focus_handle(cx).is_focused(window) {
                    this.show_stored_editor(window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Show the stored command in the custom field, unless it is one of the
    /// listed editors.
    fn show_stored_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stored = self.prefs.editor.clone();
        self.show_editor_in_field(stored.as_deref(), window, cx);
    }

    fn show_editor_in_field(
        &mut self,
        command: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let custom = command
            .filter(|command| !self.editors.iter().any(|e| e.command == *command))
            .unwrap_or_default()
            .to_string();
        self.editor_input
            .update(cx, |input, cx| input.set_value(custom, window, cx));
    }

    /// Store the app's editor. `None` goes back to the shared setting.
    pub(crate) fn set_editor(
        &mut self,
        command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prefs.editor = command;
        self.save_prefs();
        self.show_stored_editor(window, cx);
        cx.notify();
    }

    pub(super) fn on_editor_input(
        &mut self,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            // Like the Terminal field: in memory while typing, saved when
            // the sheet closes. The dialog only stores what is confirmed.
            InputEvent::Changed if self.settings_open => {
                self.prefs.editor = self.typed_editor(cx);
                cx.notify();
            }
            InputEvent::Changed => cx.notify(),
            InputEvent::Submit if self.editor_prompt.is_some() => {
                if let Some(command) = self.typed_editor(cx) {
                    self.choose_editor(command, window, cx);
                }
            }
            InputEvent::Submit | InputEvent::Cancel => self.close_dialog(window, cx),
        }
    }

    fn typed_editor(&self, cx: &App) -> Option<String> {
        let typed = self.editor_input.read(cx).value().trim();
        (!typed.is_empty()).then(|| typed.to_string())
    }

    /// The dialog's answer: launch it first, and remember it only once it starts.
    pub(super) fn choose_editor(
        &mut self,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.editor_prompt.take() else {
            return;
        };
        window.focus(&self.focus_handle);
        if let Some(reason) = editors::terminal_only(&command) {
            self.ask_for_editor(prompt.path, Some(reason), Some(command), window, cx);
            return;
        }
        if self.opening_editor {
            return;
        }
        self.opening_editor = true;
        cx.spawn_in(window, async move |this, cx| {
            let target = prompt.path.clone();
            let launch_cmd = command.clone();
            enum Outcome {
                Opened(Vec<Editor>),
                Failed(String),
                NonLocal(String),
            }
            let outcome = cx
                .background_spawn(async move {
                    let _ = wtm::shell_env::wait();
                    if let Err(e) = wtm::platform::ensure_local(&target) {
                        return Outcome::NonLocal(e.to_string());
                    }
                    if let Err(e) = editors::launch(&launch_cmd, &target) {
                        return Outcome::Failed(e);
                    }
                    Outcome::Opened(editors::installed())
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.opening_editor = false;
                match outcome {
                    Outcome::Opened(installed) => {
                        this.editors = installed;
                        this.set_editor(Some(command.clone()), window, cx);
                        let editor = editors::label(&command, &this.editors).to_string();
                        this.set_info(format!("opened {} in {editor}", prompt.path.display()), cx);
                    }
                    Outcome::Failed(problem) => {
                        this.ask_for_editor(prompt.path, Some(problem), Some(command), window, cx);
                    }
                    Outcome::NonLocal(e) => this.set_error(format!("open failed: {e}"), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Tell the user once when their shell could not be read, because then a
    /// command can fail here that works in their terminal.
    pub(crate) fn report_shell_env(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async { wtm::shell_env::wait() }).await;
            if let Err(e) = result {
                this.update(cx, |this, cx| {
                    this.set_error(
                        format!(
                            "could not read your shell's settings ({e}); \
                             commands may not find your tools"
                        ),
                        cx,
                    )
                })
                .ok();
            }
        })
        .detach();
    }

    pub(super) fn render_editor_prompt(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(prompt) = &self.editor_prompt else {
            return div().into_any_element();
        };
        let typed = self.typed_editor(cx);
        let open = ui::button("editor-prompt-open", "Open", ButtonVariant::Primary, theme);
        let open = match typed {
            Some(command) => open
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.choose_editor(command.clone(), window, cx);
                }))
                .into_any_element(),
            None => ui::disabled(open.opacity(0.4)).into_any_element(),
        };

        let body = div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_12))
            .px(px(theme::SPACE_16))
            .py(px(theme::SPACE_12))
            .when_some(prompt.problem.clone(), |this, problem| {
                this.child(ui::inline_error(problem, theme))
            })
            .child(
                div()
                    .id("editor-prompt-list")
                    .flex()
                    .flex_col()
                    .gap(px(theme::SPACE_2))
                    .max_h(px(240.0))
                    .overflow_y_scroll()
                    .children(self.editors.iter().map(|editor| {
                        let command = editor.command.clone();
                        editor_row(editor.name, editor.name.into(), false, theme).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.choose_editor(command.clone(), window, cx);
                            }),
                        )
                    }))
                    .when(self.editors.is_empty(), |this| {
                        this.child(note("No known editor found on this computer.", theme))
                    }),
            )
            .child(self.render_editor_field(theme));

        let card = ui::modal_card(440.0, theme)
            .id("editor-prompt-card")
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(ui::modal_header(
                "Choose your editor",
                Some("wtm opens worktrees in it from now on. Change it in Settings."),
                theme,
            ))
            .child(body)
            .child(
                ui::modal_footer(theme)
                    .child(
                        ui::button(
                            "editor-prompt-cancel",
                            "Cancel",
                            ButtonVariant::Secondary,
                            theme,
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
                    )
                    .child(open),
            );
        present_modal("editor-prompt", card, cx)
    }

    fn render_editor_field(&self, theme: &Theme) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_4))
            .child(
                div()
                    .text_size(px(ui::TEXT_SM))
                    .text_color(theme.text_muted)
                    .child("Or a command"),
            )
            .child(self.editor_input.clone())
            .child(note(
                "The worktree's folder is added at the end, as in your terminal.",
                theme,
            ))
    }

    /// The Settings section. The first row is the shared setting, so what the
    /// app uses, and what it would use otherwise, are both on screen.
    pub(super) fn render_editor_setting(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let setting = self.prefs.editor.as_deref();
        let default_config = wtm::config::Config::default();
        let config = self.active.as_ref().map_or(&default_config, |r| &r.config);
        let configured = open::configured_editor(config);
        let source = configured.as_ref().map_or("", |(_, source)| *source);
        let shared = match editors::choose(None, configured) {
            Choice::Open(command) => {
                format!("{} from {source}", truncate_tail(&command, 28))
            }
            Choice::Ask(Some(_)) => "asks, because yours needs a terminal".to_string(),
            Choice::Ask(None) => "not set, so wtm asks".to_string(),
        };

        div()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE_8))
            .child(
                div()
                    .text_size(px(ui::TEXT_SM))
                    .text_color(theme.text_muted)
                    .child("Open in Editor uses"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(theme::SPACE_2))
                    .child(
                        editor_row(
                            "editor-shared",
                            format!("wtm config or $EDITOR ({shared})").into(),
                            setting.is_none(),
                            theme,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_editor(None, window, cx);
                        })),
                    )
                    .children(self.editors.iter().map(|Editor { name, command }| {
                        let picked = command.clone();
                        editor_row(
                            name,
                            (*name).into(),
                            setting == Some(command.as_str()),
                            theme,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.set_editor(Some(picked.clone()), window, cx);
                            },
                        ))
                    })),
            )
            .child(self.render_editor_field(theme))
            .child(note(
                "A choice here wins over the wtm config, $VISUAL and $EDITOR, in this app only.",
                theme,
            ))
            .into_any_element()
    }
}

fn editor_row(
    id: &'static str,
    label: SharedString,
    selected: bool,
    theme: &Theme,
) -> Stateful<Div> {
    ui::row(id, selected, theme)
        .flex()
        .items_center()
        .gap(px(theme::SPACE_8))
        .text_size(px(ui::TEXT_BASE))
        .text_color(theme.text)
        // `flex_1` gives the text a width to wrap into. Without it gpui
        // measures the label at zero and breaks it after every letter.
        .child(div().flex_1().min_w_0().child(label))
        .when(selected, |this| {
            this.child(ui::icon(icons::CHECK, 12.0, theme.text))
        })
}

fn note(text: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .text_size(px(ui::TEXT_XS))
        .text_color(theme.text_ghost)
        .child(text)
}
