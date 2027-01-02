//! The settings sheet: a modal, opened by the sidebar's gear button or ⌘,,
//! showing (and where honest, editing) everything the app remembers about
//! itself.
//!
//! Pure rendering plus one data table, in the spirit of [`crate::dialogs`]:
//! this module builds the sheet's content and wires the handful of clicks
//! that mutate [`crate::app::WtmApp`] state (appearance, dismissal); the
//! overlay's lifecycle (`self.settings_open`, mutual exclusion with
//! `self.dialog`, focus handling) lives in `crate::app`, the same split
//! every other overlay in this app uses.
//!
//! # What is and isn't editable here
//!
//! - **Appearance** is a real, persisted setting — a real `ui::segmented`
//!   control, writing straight through `WtmApp::set_appearance` to
//!   `gui.json` via `on_select`, which is exactly the shape `cx.listener`
//!   produces.
//! - **Reduce motion** sits right below Appearance. It drives
//!   `WtmApp::set_reduce_motion` (mirrors `set_appearance`'s shape exactly:
//!   write `prefs.reduce_motion`, persist, then push the value to
//!   `motion::set_reduced` so the same render pass's `motion::reduced`
//!   read-back can never disagree with what was just toggled) and is fully
//!   persisted — `main.rs` applies `prefs.reduce_motion` at startup the same
//!   place it applies `prefs.appearance`.
//! - **Open in Editor uses** lists the editors found on this machine and
//!   writes `Prefs::editor`. It is rendered by `crate::app::editor`, next to
//!   the dialog that asks the same question.
//! - **Terminal app** is a text field writing `Prefs::terminal`. Empty
//!   means `$WTM_TERMINAL`, then the platform default.
//! - **Effective repository configuration** is read-only by design: it is
//!   `wtm`'s own layered TOML config (see `wtm::config`), shared with the
//!   CLI and potentially checked into the repository. The app must never
//!   rewrite it, so the sheet only ever displays it, with a path and a
//!   "Reveal" button pointing at the real file. Both the global and repo
//!   config files are optional — plenty of installs have neither — so each
//!   path row checks `Path::exists` and says so plainly instead of implying
//!   a file is there to read; the sheet never offers to create one (`wtm
//!   config init` already does that for the repo config).
//! - **Keyboard shortcuts** are generated from [`crate::REGISTERED_BINDINGS`]
//!   (see `main.rs`'s `key_bindings!` macro) rather than hand-copied here,
//!   so this list cannot silently drift from what `cx.bind_keys` actually
//!   registers.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    div, px, AnyElement, Context, Div, Entity, FocusHandle, FontWeight, Role, ScrollHandle,
    SharedString,
};
use wtm::update::{self, Version};

use crate::app::WtmApp;
use crate::data::OpenRepo;
use crate::dialogs;
use crate::motion;
use crate::prefs::{Appearance, Prefs};
use crate::text_input::TextInput;
use crate::theme::{
    Theme, RADIUS_DIALOG, SPACE_12, SPACE_16, SPACE_2, SPACE_20, SPACE_4, SPACE_6, SPACE_8,
};
use crate::ui::{self, ButtonVariant, Press as _, TEXT_BASE, TEXT_LG, TEXT_SM, TEXT_XS};

const NAV_WIDTH: f32 = 184.0;

/// One keyboard shortcut as shown in the "Keyboard Shortcuts" section. Built
/// by `main.rs`'s `key_bindings!` macro from the same list that registers
/// the real bindings, so the sheet can never drift from them.
/// The pages of Settings, by what someone comes to change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsPage {
    #[default]
    General,
    Apps,
    Repository,
    Shortcuts,
}

impl SettingsPage {
    const ALL: [(Self, &'static str); 4] = [
        (Self::General, "General"),
        (Self::Apps, "Editor and Terminal"),
        (Self::Repository, "Repository"),
        (Self::Shortcuts, "Shortcuts"),
    ];

    fn title(self) -> &'static str {
        Self::ALL.iter().find(|(page, _)| *page == self).unwrap().1
    }
}

pub struct ShortcutMeta {
    /// Human-facing glyph, e.g. `"⌘R"`.
    pub display: &'static str,
    /// What the binding does, e.g. `"Reload"`.
    pub label: &'static str,
}

/// Snapshot of the optional config files' existence probed once when opening
/// the Settings sheet, so `settings::render` never calls `Path::exists()` on
/// every repaint/scroll/keystroke frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigPathsStatus {
    pub global: Option<(PathBuf, bool)>,
    pub repo: Option<(PathBuf, bool)>,
}

impl ConfigPathsStatus {
    /// Probe the global and (optional) repository config files once.
    pub fn probe(repo: Option<&OpenRepo>) -> Self {
        let global = wtm::config::global_config_path().map(|path| {
            let exists = path.exists();
            (path, exists)
        });
        let repo = repo.map(|r| {
            let path = r.ctx.main_root.join(".worktree.toml");
            let exists = path.exists();
            (path, exists)
        });
        Self { global, repo }
    }
}

/// Render the settings sheet: the scrim plus the card. Mirrors the treatment
/// `crate::app`'s dialog renderers give the create/remove/prune dialogs —
/// same backdrop, same card, same "click outside or Escape to dismiss".
#[allow(clippy::too_many_arguments)]
pub fn render(
    page: SettingsPage,
    prefs: &Prefs,
    repo: Option<&OpenRepo>,
    config_paths: &ConfigPathsStatus,
    newer_version: Option<Version>,
    editor_section: AnyElement,
    terminal_input: Entity<TextInput>,
    scroll: &ScrollHandle,
    focus: &FocusHandle,
    cx: &mut Context<WtmApp>,
) -> AnyElement {
    let theme = &Theme::of(cx);
    // SPACE_20 between sections: `better-layout`'s rule wants the gap
    // *between* groups at least 2x the gap *within* one (every section's
    // own internal gap below tops out at SPACE_12) — SPACE_20 clears that
    // floor. None of these sections carry their own eyebrow label, so a
    // hairline `ui::divider` sits in that SPACE_20 gap between each pair to
    // make the boundary itself visible, not just wide.
    //
    // `.relative()` wrapper, sibling of the scrolling div — same reasoning
    // as `app::chrome`'s scroll regions (`ui::scrollbar`'s own doc): the
    // overlay must never be a descendant of the div it scrolls with.
    let content = div().flex().flex_col().gap(px(SPACE_20));
    let content = match page {
        SettingsPage::General => content
            .child(render_appearance_section(prefs.appearance, theme, cx))
            .child(ui::divider(theme))
            .child(render_version_section(newer_version, theme)),
        SettingsPage::Apps => content
            .child(editor_section)
            .child(ui::divider(theme))
            .child(render_terminal_section(terminal_input, theme)),
        SettingsPage::Repository => {
            content.child(render_config_section(prefs, repo, config_paths, theme, cx))
        }
        SettingsPage::Shortcuts => content.child(render_shortcuts_section(theme)),
    };

    let nav = div()
        .id("settings-pages")
        .role(Role::TabList)
        .aria_label("Settings pages")
        .w(px(NAV_WIDTH))
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(SPACE_2))
        .p(px(SPACE_12))
        .bg(theme.surface)
        .rounded_tl(px(RADIUS_DIALOG))
        .rounded_bl(px(RADIUS_DIALOG))
        .border_r_1()
        .border_color(theme.border)
        .child(
            div()
                .px(px(SPACE_8))
                .pt(px(SPACE_4))
                .pb(px(SPACE_12))
                .text_size(px(TEXT_LG))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child("Settings"),
        )
        .children(SettingsPage::ALL.map(|(target, title)| {
            ui::row(title, title, target == page, theme)
                .role(Role::Tab)
                .text_size(px(TEXT_BASE))
                .text_color(theme.text)
                .child(title)
                .on_press(cx.listener(move |this, _, _, cx| this.show_settings_page(target, cx)))
        }));

    let body = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(SPACE_20))
                .pt(px(SPACE_16))
                .pb(px(SPACE_4))
                .child(
                    div()
                        .id("settings-page-title")
                        .role(Role::Heading)
                        .aria_label(page.title())
                        .text_size(px(TEXT_LG))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(page.title()),
                ),
        )
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("settings-body")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .px(px(SPACE_20))
                        .py(px(SPACE_12))
                        .child(content),
                )
                .child(ui::scrollbar("settings-scrollbar", scroll)),
        )
        .child(
            div().flex_none().px(px(SPACE_20)).pb(px(SPACE_16)).child(
                ui::modal_footer(theme).child(
                    ui::button("settings-done", "Done", ButtonVariant::Secondary, theme)
                        .on_press(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
                ),
            ),
        );

    let card = ui::modal_card("settings-card", "Settings", 680.0, theme)
        .track_focus(focus)
        .child(div().h(px(460.0)).flex().child(nav).child(body));

    crate::app::present_modal("settings-dialog", card, cx)
}

// ---------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------

fn render_version_section(newer: Option<Version>, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(SPACE_8))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(SPACE_2))
                .child(
                    div()
                        .text_size(px(TEXT_SM))
                        .text_color(theme.text)
                        .child(ui::text(format!("wtm {}", update::current()))),
                )
                .when_some(newer, |this, newer| {
                    this.child(
                        div()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.text_muted)
                            .child(ui::text(format!("New version available: {newer}"))),
                    )
                }),
        )
        .when(newer.is_some(), |this| {
            this.child(
                ui::button("get-new-version", "Get It", ButtonVariant::Secondary, theme)
                    .aria_label("Get the new version")
                    .on_press(|_, _, cx| cx.open_url(update::RELEASES_URL)),
            )
        })
}

// ---------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------

fn render_appearance_section(
    current: Appearance,
    theme: &Theme,
    cx: &mut Context<WtmApp>,
) -> AnyElement {
    let reduced = motion::reduced(cx);
    let options: [(Appearance, &str); 3] = [
        (Appearance::System, "System"),
        (Appearance::Light, "Light"),
        (Appearance::Dark, "Dark"),
    ];

    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_8))
        .child(ui::section_title("Appearance", theme))
        .child(div().flex().child(ui::segmented(
            "appearance",
            "Appearance",
            &options,
            &current,
            theme,
            cx.listener(|this, value: &Appearance, window, cx| {
                this.set_appearance(*value, window, cx);
            }),
        )))
        .child(
            dialogs::render_toggle(
                "settings-reduce-motion",
                "Reduce motion",
                reduced,
                false,
                theme,
            )
            .on_press(cx.listener(|this, _, _window, cx| {
                let next = !motion::reduced(cx);
                this.set_reduce_motion(next, cx);
            })),
        )
        .child(dim_note(
            "Skips overlay and dialog entrance animations.",
            theme,
        ))
        .into_any_element()
}

// ---------------------------------------------------------------------
// Terminal
// ---------------------------------------------------------------------

fn render_terminal_section(terminal_input: Entity<TextInput>, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_8))
        .child(ui::section_title("Terminal app", theme))
        .child(terminal_input)
        .child(dim_note(
            if cfg!(windows) {
                "Empty uses $WTM_TERMINAL, then the first of wt, pwsh, powershell and cmd found. Windows: a program name such as wezterm, or a full path."
            } else {
                "Empty uses $WTM_TERMINAL, then the platform default. macOS: an app name like iTerm. Linux: a binary on PATH."
            },
            theme,
        ))
}

// ---------------------------------------------------------------------
// Effective repository configuration
// ---------------------------------------------------------------------

fn render_config_section(
    prefs: &Prefs,
    repo: Option<&OpenRepo>,
    config_paths: &ConfigPathsStatus,
    theme: &Theme,
    cx: &mut Context<WtmApp>,
) -> impl IntoElement {
    // No eyebrow names this group, and unlike Appearance or Terminal App, a
    // bare table of paths and values doesn't say what it is on its own — so
    // this note leads the section, doing double duty as both the "why you
    // can't edit this" caveat and the label telling you you're looking at
    // wtm's own repo config in the first place.
    let mut section = div().flex().flex_col().gap(px(SPACE_8)).child(dim_note(
        "Read-only — this is wtm's own TOML config; the app never rewrites it.",
        theme,
    ));

    section = match repo {
        None => section.child(dim_note(
            "Open a repository to see its effective configuration.",
            theme,
        )),
        Some(repo) => section
            .children(
                repo.config
                    .problems
                    .iter()
                    .enumerate()
                    .map(|(ix, problem)| {
                        div()
                            .id(("config-problem", ix))
                            .child(ui::inline_error(problem.to_string(), theme))
                    }),
            )
            .child(config_row(
                "Path template",
                repo.config.path_template.clone(),
                theme,
            ))
            .child(config_row(
                "Default base",
                repo.default_base_label.clone(),
                theme,
            ))
            .child(config_row(
                "Editor",
                match (&repo.config.editor, &prefs.editor) {
                    (Some(editor), None) => editor.clone(),
                    (Some(editor), Some(_)) => format!("{editor} (not used, see above)"),
                    (None, _) => "not set".to_string(),
                },
                theme,
            ))
            .child(config_row(
                "Protected branches",
                if repo.config.prune.protected_branches.is_empty() {
                    "none".to_string()
                } else {
                    repo.config.prune.protected_branches.join(", ")
                },
                theme,
            ))
            .child(config_row(
                "Setup commands",
                if repo.config.setup.commands.is_empty() {
                    "none".to_string()
                } else {
                    repo.config.setup.commands.join("; ")
                },
                theme,
            ))
            .child(config_row(
                "Copy entries",
                if repo.config.setup.copy.is_empty() {
                    "none".to_string()
                } else {
                    repo.config
                        .setup
                        .copy
                        .iter()
                        .map(|entry| format!("{} ({:?})", entry.path, entry.mode))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
                theme,
            )),
    };

    section.child(render_config_paths(config_paths, theme, cx))
}

/// The config file(s) the values above were merged from, each with a
/// "Reveal" button so the note at the top of this section ("read-only...
/// the app never rewrites it") points at something concrete rather than
/// asking the user to take it on faith.
fn render_config_paths(
    config_paths: &ConfigPathsStatus,
    theme: &Theme,
    cx: &mut Context<WtmApp>,
) -> impl IntoElement {
    let mut rows = div().flex().flex_col().gap(px(SPACE_4));
    if let Some((global, exists)) = &config_paths.global {
        rows = rows.child(config_path_row(
            "global-config",
            "Global config",
            global.clone(),
            *exists,
            "Not created — wtm uses its built-in defaults.",
            theme,
            cx,
        ));
    }
    if let Some((repo_config, exists)) = &config_paths.repo {
        rows = rows.child(config_path_row(
            "repo-config",
            "Repo config",
            repo_config.clone(),
            *exists,
            "Not created — run `wtm config init` to add one.",
            theme,
            cx,
        ));
    }
    rows
}

/// Both config files are optional; on a fresh machine neither has to exist.
/// `reveal_in_finder` already handles a missing path by walking up to the
/// nearest existing ancestor, so this row only has to be honest about *this*
/// file's state: say plainly when it isn't there yet, and don't let "Reveal"
/// imply it opens a file that doesn't exist.
fn config_path_row(
    id: &'static str,
    label: &'static str,
    path: PathBuf,
    exists: bool,
    missing_note: &'static str,
    theme: &Theme,
    cx: &mut Context<WtmApp>,
) -> impl IntoElement {
    // Once the file is gone, "Reveal" would land on its containing folder
    // (via `reveal_in_finder`'s ancestor fallback) rather than the file
    // itself — say so instead of promising a file that isn't there.
    let button_label = if exists { "Reveal" } else { "Reveal Folder" };

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(SPACE_8))
        .child(
            // `flex_1` is load-bearing: without it this column has no flex
            // basis of its own, so the row's flex-shrink negotiation (this
            // column vs. the `flex_none` button) can squeeze it toward zero
            // width, leaving `.truncate()` nothing to render but "…" — which
            // was exactly the bug. `flex_1` gives it a guaranteed claim on
            // (row width − button width − gap) instead, the same pattern
            // `ui::action_row`'s label column already uses.
            ui::reads_as(
                div(),
                id,
                format!(
                    "{label}: {}{}",
                    path.display(),
                    if exists {
                        String::new()
                    } else {
                        format!(". {missing_note}")
                    }
                ),
            )
            .flex_1()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(SPACE_2))
            .child(
                div()
                    .text_size(px(TEXT_SM))
                    .text_color(theme.text_muted)
                    .child(label),
            )
            .child(
                // Shown for a missing file too, because this is where
                // to create it.
                div()
                    .min_w_0()
                    .font_family(ui::FONT_MONO)
                    .text_size(px(TEXT_SM))
                    .text_color(if exists { theme.text } else { theme.text_muted })
                    .child(crate::ui::display_path(&path)),
            )
            .when(!exists, |this| this.child(dim(theme).child(missing_note))),
        )
        .child(
            ui::button(
                SharedString::from(format!("reveal-{id}")),
                button_label,
                ButtonVariant::Ghost,
                theme,
            )
            .aria_label(format!("{button_label}: {label}"))
            .on_press(cx.listener(move |this, _, _window, cx| {
                this.reveal_path_in_finder(path.clone(), cx);
            })),
        )
}

// ---------------------------------------------------------------------
// Keyboard shortcuts
// ---------------------------------------------------------------------

fn render_shortcuts_section(theme: &Theme) -> impl IntoElement {
    div().flex().flex_col().gap(px(SPACE_6)).children(
        crate::REGISTERED_BINDINGS
            .iter()
            .map(|entry| shortcut_row(entry, theme)),
    )
}

fn shortcut_row(entry: &ShortcutMeta, theme: &Theme) -> impl IntoElement {
    ui::reads_as(
        div(),
        entry.display,
        format!("{}: {}", entry.label, ui::key_label(entry.display)),
    )
    .flex()
    .items_center()
    .justify_between()
    .gap(px(SPACE_8))
    .child(
        div()
            .text_size(px(TEXT_SM))
            .text_color(theme.text)
            .child(entry.label),
    )
    .child(ui::kbd(entry.display, theme))
}

// ---------------------------------------------------------------------
// Small shared pieces
// ---------------------------------------------------------------------

fn dim_note(text: &'static str, theme: &Theme) -> impl IntoElement {
    dim(theme).child(ui::text(text))
}

fn dim(theme: &Theme) -> Div {
    div().text_size(px(TEXT_XS)).text_color(theme.text_ghost)
}

/// The detail panel's fact-list treatment (a fixed label column, `text_muted`
/// at `TEXT_SM`, full-strength `text` for the value), reused here since every
/// row this renders
/// (a path template, a ref name, a joined list of shell commands) is exactly
/// that same shape. Every value is config-file content, so it takes
/// [`ui::FONT_MONO`] across the board rather than picking case by case which
/// of these reads as a "path" or a "ref".
fn config_row(
    label: &'static str,
    value: impl Into<SharedString>,
    theme: &Theme,
) -> impl IntoElement {
    let value = value.into();
    ui::reads_as(div(), label, format!("{label}: {value}"))
        .flex()
        .items_baseline()
        .gap(px(SPACE_8))
        .child(
            div()
                .flex_none()
                .w(px(130.0))
                .text_size(px(TEXT_SM))
                .text_color(theme.text_muted)
                .child(label),
        )
        .child(
            // `flex_1` (not just `min_w_0`) so a long value — a joined list
            // of setup commands or copy entries — reliably claims the row's
            // full remaining width to wrap into, instead of a size the flex
            // shrink negotiation happens to leave it. Same collapsed-column
            // mistake as `config_path_row` had, just without `.truncate()`
            // to make the symptom as visible.
            div()
                .flex_1()
                .min_w_0()
                .font_family(ui::FONT_MONO)
                .text_size(px(TEXT_SM))
                .text_color(theme.text)
                .child(value),
        )
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_registered_binding_has_a_display_and_label() {
        assert!(
            !crate::REGISTERED_BINDINGS.is_empty(),
            "the shortcuts list should not be empty"
        );
        for entry in crate::REGISTERED_BINDINGS {
            assert!(!entry.display.is_empty());
            assert!(!entry.label.is_empty());
        }
    }

    #[test]
    fn registered_bindings_match_what_main_rs_actually_binds() {
        // `key_bindings!` (in `main.rs`) generates `registered_key_bindings`
        // (the real `Vec<KeyBinding>` handed to `cx.bind_keys`) and
        // `REGISTERED_BINDINGS` (this display metadata) from one macro
        // invocation, so they cannot drift in content — but this still
        // guards the shape of that macro expansion itself.
        assert_eq!(
            crate::registered_key_bindings().len(),
            crate::REGISTERED_BINDINGS.len(),
            "every registered KeyBinding should have exactly one metadata entry"
        );
    }
}
