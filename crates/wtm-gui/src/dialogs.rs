//! State and pure logic for the three modal dialogs: create, remove, and
//! prune. At most one is ever open, which is why [`Dialog`] is an enum
//! rather than three independent `Option`s — the alternative lets two
//! dialogs exist "open" at once in state even though the UI could only ever
//! show one, which is exactly the kind of representable-but-impossible state
//! this module exists to rule out.
//!
//! What lives here is the model: what each dialog knows, and the logic that
//! doesn't need a window to run (branch filtering, the remove
//! confirm-button predicate, prune candidate recomputation). Rendering with
//! click handlers, background spawns, and everything else that needs
//! `Context<WtmApp>` stays in [`crate::app`], the same split
//! [`crate::worktree_list`] uses for the main list: this module hands back
//! plain data and presentational pieces, `app` wires them to actions.
//!
//! [`CreateState`] is the one exception that reaches into `app`: its
//! [`CreateState::new`] wires up [`crate::text_input::TextInput`]
//! subscriptions, which only make sense in terms of the view that owns
//! them.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    div, px, App, Context, Div, Entity, Focusable, Hsla, Role, ScrollStrategy, SharedString,
    Stateful, Subscription, Toggled, UniformListScrollHandle,
};

use wtm::commands::add::{self, Created, DefaultBase};
use wtm::commands::prune::PruneCandidate;
use wtm::model::WorktreeInfo;
use wtm::setup::{EnvCopy, SetupEvent};

use crate::app::WtmApp;
use crate::data::{BranchInfo, OpenRepo, RefInfo, RefKind};
use crate::text_input::{InputEvent, TextInput};
use crate::theme::{Theme, RADIUS_CHIP, RADIUS_ROW, SPACE_12, SPACE_2, SPACE_4, SPACE_6, SPACE_8};
use crate::ui::{self, TEXT_BASE, TEXT_XS};

/// The one dialog that may be open at a time.
pub enum Dialog {
    Create(CreateState),
    Remove(RemoveState),
    Prune(PruneState),
    AddRepositories(crate::app::AddRepositoriesState),
}

// ---------------------------------------------------------------------
// Create
// ---------------------------------------------------------------------

/// State for the create-worktree dialog: the form fields, the branch picker
/// beneath them, and (once submitted) the streaming progress view.
pub struct CreateState {
    pub branch_input: Entity<TextInput>,
    pub base_input: Entity<TextInput>,
    // Held only to keep the subscriptions alive — see the module doc on
    // [`InputEvent`]: an unheld `Subscription` is dropped immediately and
    // stops firing.
    _branch_sub: Subscription,
    _base_sub: Subscription,
    // Opens/closes the base-ref picker as `base_input` gains/loses focus —
    // see `CreateState::new`'s doc comment on why focus, not a dedicated
    // button, drives it.
    _base_focus_sub: Subscription,
    _base_blur_sub: Subscription,
    /// Branches loaded from `list_branches`, for the filtered picker below
    /// the branch field. Empty until the background load finishes.
    ///
    /// Deliberately still `list_branches`, not `list_refs`: this field names
    /// a *new* branch, so a local branch already checked out elsewhere needs
    /// exactly the disabled "checked out" treatment `list_branches`/
    /// `render_branch_row` already give it (`wtm add` would refuse it) — and
    /// this field has no use for `list_refs`' remote-tracking entries or its
    /// `Current`/`Default` synthetic rows, none of which name something you
    /// could create a *new* branch called.
    pub branches: Vec<BranchInfo>,
    pub branches_loading: bool,
    /// Refs offered by the Base field's picker: local branches, remote-
    /// tracking branches, and the synthetic `Current`/`Default` entries —
    /// see `crate::data::list_refs`. Unlike `branches` above, a branch
    /// checked out in another worktree is a perfectly good *base* to branch
    /// from (only the *new* branch name can't collide with one already
    /// checked out), so nothing here is ever disabled. Empty until the
    /// background load finishes.
    pub base_refs: Vec<RefInfo>,
    pub base_refs_loading: bool,
    /// Whether the Base field's floating ref picker is currently shown.
    /// Opened by focusing `base_input` (click or Tab), closed by Escape, by
    /// picking a row, or by the field losing focus — see
    /// `WtmApp::open_base_picker`/`close_base_picker`.
    pub base_picker_open: bool,
    /// Keyboard highlight into the picker's *filtered* ref list. Not kept in
    /// range on every keystroke — `clamp_highlight` resolves it against the
    /// current filtered length wherever it's read, the same convention
    /// `PaletteState::highlighted` uses for the same reason (the filtered
    /// list, and therefore what counts as "in range", changes on every
    /// keystroke).
    pub base_picker_highlight: usize,
    pub run_setup: bool,
    /// Whether the repo has any setup commands or copy entries at all — the
    /// toggle is disabled and explained rather than hidden when this is
    /// false, so the user learns *why* nothing runs instead of wondering
    /// where the option went.
    pub setup_available: bool,
    /// Env files nobody was asked about yet; the form offers to copy them.
    pub env_files: Vec<String>,
    /// The person ticked that offer.
    pub copy_env: bool,
    /// Where a new branch starts when Base is empty. `None` while loading.
    pub default_base: Option<DefaultBase>,
    /// Why the last create or fetch failed, shown in the form until an edit.
    pub error: Option<String>,
    pub phase: CreatePhase,
    /// Identifies this dialog instance so a background `list_branches` /
    /// `list_refs` result from a previous create dialog cannot fill this
    /// one after a fast repo switch and reopen.
    pub load_id: u64,
    /// Boxed filter caches so `Dialog::Create(CreateState)` stays compact
    /// while avoiding per-frame re-filtering of `branches` and `base_refs`
    /// on mouse hover, ↑/↓ navigation, or unrelated repaints.
    filter_cache: Box<CreateFilterCache>,
}

#[derive(Default)]
struct CreateFilterCache {
    branches_version: u64,
    cached_branch_version: u64,
    cached_branch_query: SharedString,
    cached_branch_indices: Vec<usize>,
    branch_cache_valid: bool,
    base_refs_version: u64,
    cached_ref_version: u64,
    cached_ref_query: SharedString,
    cached_ref_indices: Vec<usize>,
    ref_cache_valid: bool,
}

/// The create dialog has exactly two phases: filling out the form, and
/// watching it run. A create that fails before the worktree exists goes back
/// to the form with everything still filled in.
pub enum CreatePhase {
    Form,
    Progress(ProgressState),
}

/// Fixed height of every line in the create-progress virtualized setup log.
pub const LOG_ROW_HEIGHT: f32 = 16.0;

/// Progress view state: the streamed setup log, plus the outcome once the
/// background create finishes (`None` while still running).
pub struct ProgressState {
    pub title: String,
    /// Filled in once the worktree exists.
    pub destination: Option<PathBuf>,
    pub log: Vec<LogEntry>,
    pub scroll: UniformListScrollHandle,
    /// `Err` when the worktree exists but a setup step failed.
    pub outcome: Option<Result<PathBuf, String>>,
}

impl ProgressState {
    fn new(branch: String) -> Self {
        Self {
            title: format!("Creating '{branch}'…"),
            destination: None,
            log: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            outcome: None,
        }
    }

    /// Turn one streamed setup step into a log line. Command output and
    /// copy bookkeeping read as quiet, secondary text; a failed command is
    /// the one line that needs to stand out, since it's the one line that
    /// explains why the worktree is left half set up.
    pub fn push_event(&mut self, event: SetupEvent) {
        match event {
            SetupEvent::CopyStarted { path } => self.push(LogKind::Info, format!("copying {path}")),
            SetupEvent::CopyFinished { path } => self.push(LogKind::Info, format!("copied {path}")),
            SetupEvent::CommandStarted { command } => {
                self.push(LogKind::Info, format!("$ {command}"))
            }
            SetupEvent::CommandOutput { line } => self.push(LogKind::Output, line),
            SetupEvent::CommandFinished { command, success } => {
                if !success {
                    self.push(LogKind::Error, format!("`{command}` failed"));
                }
            }
        }
    }

    pub fn finish(&mut self, created: Created) {
        self.title = match &created.base {
            Some(base) => format!("Created '{}' from {base}", created.name),
            None => format!("Created '{}'", created.name),
        };
        self.destination = Some(created.path.clone());
        self.outcome = Some(match created.failed_step {
            None => Ok(created.path),
            Some(failed) => {
                let message = failed.error.to_string();
                self.push(LogKind::Error, message.clone());
                Err(message)
            }
        });
    }

    fn push(&mut self, kind: LogKind, text: String) {
        self.log.push(LogEntry { kind, text });
        self.scroll
            .scroll_to_item(self.log.len().saturating_sub(1), ScrollStrategy::Bottom);
    }
}

pub struct LogEntry {
    pub kind: LogKind,
    pub text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Info,
    Output,
    Error,
}

/// What crosses from the background create task to the foreground drain
/// loop. Bundling the terminal result into the same channel as the setup
/// events means the drain loop only has to watch one thing to know both
/// "what happened" and "are we done" — see `WtmApp::submit_create_dialog`
/// for why a second, separate "are we done" signal would risk the drain
/// loop never noticing completion.
pub enum StreamMsg {
    Event(SetupEvent),
    Done(Box<Result<Created, String>>),
}

/// What the create form says under the branch name.
#[derive(Debug, PartialEq, Eq)]
pub enum NameNote {
    /// Nothing typed, or nothing to say yet.
    Empty,
    /// What Create will do.
    Start(String),
    /// Create would fail. `fix` is a name that would work.
    Problem { why: String, fix: Option<String> },
}

/// Describe what creating `typed` from `base` would do. The shared create
/// core decides for real; this reads the lists the form already loaded.
pub fn describe_name(
    typed: &str,
    base: &str,
    branches: &[BranchInfo],
    base_refs: &[RefInfo],
    default_base: Option<&DefaultBase>,
) -> NameNote {
    let (typed, base) = (typed.trim(), base.trim());
    if typed.is_empty() {
        return NameNote::Empty;
    }
    if !add::is_valid_branch_name(typed) {
        let why = if typed.contains(char::is_whitespace) {
            "A branch name can't contain spaces."
        } else {
            "Git doesn't allow this branch name."
        };
        return NameNote::Problem {
            why: why.to_string(),
            fix: add::suggest_branch_name(typed),
        };
    }

    // `origin/fix` (or `corp/origin/fix`) means the local branch `fix` once
    // there is one.
    let local_name = if branches.iter().any(|b| b.name == typed) {
        typed
    } else if let Some(remote_ref) = base_refs.iter().find(|r| r.name == typed) {
        match &remote_ref.kind {
            RefKind::Remote { remote } => typed
                .strip_prefix(remote.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(typed),
            _ => {
                let mut known_remotes: Vec<&str> = base_refs
                    .iter()
                    .filter_map(|r| match &r.kind {
                        RefKind::Remote { remote } => Some(remote.as_str()),
                        _ => None,
                    })
                    .collect();
                known_remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
                known_remotes
                    .into_iter()
                    .find_map(|r| typed.strip_prefix(r)?.strip_prefix('/'))
                    .or_else(|| typed.split_once('/').map(|(_, rest)| rest))
                    .unwrap_or(typed)
            }
        }
    } else {
        typed
    };
    let local = branches
        .iter()
        .find(|b| b.name == local_name && b.from_remote.is_none());
    if let Some(local) = local {
        if local.is_checked_out {
            return NameNote::Problem {
                why: format!("'{local_name}' is already open in another worktree."),
                fix: None,
            };
        }
        let unused = if base.is_empty() {
            ""
        } else {
            " Base is not used."
        };
        return NameNote::Start(format!("Opens your branch '{local_name}'.{unused}"));
    }

    let remotes: Vec<&str> = branches
        .iter()
        .filter(|b| b.name == typed || b.from_remote.as_deref() == Some(typed))
        .filter_map(|b| b.from_remote.as_deref())
        .collect();
    let start = if base.is_empty() { None } else { Some(base) };
    match (start, remotes.as_slice()) {
        (None, [remote]) => NameNote::Start(format!("Starts from {remote} and tracks it.")),
        (None, [_, _, ..]) => NameNote::Start(format!(
            "Exists as {}. Pick one below.",
            remotes.join(" and ")
        )),
        (Some(base), remotes) if remotes.contains(&base) => {
            NameNote::Start(format!("Starts from {base} and tracks it."))
        }
        (Some(base), _) => NameNote::Start(format!("New branch from {base}.")),
        (None, []) => match default_base {
            None => NameNote::Empty,
            Some(DefaultBase { name, last_fetch }) => NameNote::Start(match last_fetch {
                Some(time) => format!("New branch from {name}. Last fetch: {}.", add::ago(*time)),
                None => format!("New branch from {name}."),
            }),
        },
    }
}

impl CreateState {
    /// Build the dialog's two text fields and wire their `Submit`/`Cancel`/
    /// `Changed` events straight to the owning `WtmApp` — this is the one
    /// place in this module that needs `Context<WtmApp>` rather than plain
    /// data, because a `Subscription` is only meaningful in terms of the
    /// entity that outlives it.
    pub fn new(
        repo: &OpenRepo,
        load_id: u64,
        window: &mut gpui::Window,
        cx: &mut Context<WtmApp>,
    ) -> Self {
        let branch_input = cx.new(|cx| TextInput::new("Branch", "branch name", window, cx));
        let base_input =
            cx.new(|cx| TextInput::new("Base", repo.default_base_label.clone(), window, cx));

        // `subscribe_in` rather than `subscribe`: closing the dialog or
        // submitting the form both need to hand focus back to the root
        // explicitly (see `WtmApp::close_dialog`/`submit_create_dialog`),
        // which takes a `&mut Window` that plain `subscribe`'s callback
        // never receives.
        let branch_sub = cx.subscribe_in(
            &branch_input,
            window,
            |app: &mut WtmApp, _input, event, window, cx| match event {
                InputEvent::Submit => app.submit_create_dialog(window, cx),
                InputEvent::Cancel => app.close_dialog(window, cx),
                // The branch field's value drives the filtered picker below
                // it, which is computed at render time — so a keystroke has
                // to force a repaint or the list would only ever update on
                // some unrelated event.
                InputEvent::Changed => app.set_create_error(None, cx),
            },
        );
        // Unlike `branch_sub`, `InputEvent::Submit`/`Cancel` here route
        // through the picker first (`submit_create_or_pick_base`/
        // `close_base_picker_or_dialog`) rather than straight to
        // `submit_create_dialog`/`close_dialog` — see those methods' doc
        // comments for why Enter/Escape mean something different while the
        // picker is open. `Changed` still just repaints: a keystroke
        // re-filters whichever of the picker's list or the "no matches"
        // hint is showing, computed fresh at render time from `base_refs`.
        let base_sub = cx.subscribe_in(
            &base_input,
            window,
            |app: &mut WtmApp, _input, event, window, cx| match event {
                InputEvent::Submit => app.submit_create_or_pick_base(window, cx),
                InputEvent::Cancel => app.close_base_picker_or_dialog(window, cx),
                InputEvent::Changed => app.set_create_error(None, cx),
            },
        );

        // The picker opens and closes with `base_input`'s own focus — a
        // click or Tab into the field shows suggestions, moving focus
        // elsewhere (to the branch field, say) hides them again — rather
        // than a dedicated toggle button: every dialog field here already
        // grabs focus on click for free via `TextInput`'s `track_focus`,
        // so focus is the one signal already flowing through this exact
        // field with no new wiring needed. Escape
        // (`close_base_picker_or_dialog` above) closes the picker
        // *without* blurring the field, so typing can continue right
        // after — see that method's doc comment.
        let base_focus_handle = base_input.focus_handle(cx);
        let base_focus_sub = cx.on_focus(
            &base_focus_handle,
            window,
            |app: &mut WtmApp, _window, cx| {
                app.open_base_picker(cx);
            },
        );
        let base_blur_sub = cx.on_blur(
            &base_focus_handle,
            window,
            |app: &mut WtmApp, _window, cx| {
                app.close_base_picker(cx);
            },
        );

        let setup_available =
            !repo.config.setup.commands.is_empty() || !repo.config.setup.copy.is_empty();

        Self {
            branch_input,
            base_input,
            _branch_sub: branch_sub,
            _base_sub: base_sub,
            _base_focus_sub: base_focus_sub,
            _base_blur_sub: base_blur_sub,
            branches: Vec::new(),
            branches_loading: true,
            base_refs: Vec::new(),
            base_refs_loading: true,
            base_picker_open: false,
            base_picker_highlight: 0,
            run_setup: setup_available,
            setup_available,
            env_files: Vec::new(),
            copy_env: false,
            default_base: None,
            error: None,
            phase: CreatePhase::Form,
            load_id,
            filter_cache: Box::default(),
        }
    }

    /// Replace the loaded branches and invalidate the filtered-branch cache.
    pub fn set_branches(&mut self, branches: Vec<BranchInfo>) {
        self.branches = branches;
        self.filter_cache.branches_version = self.filter_cache.branches_version.wrapping_add(1);
        self.filter_cache.branch_cache_valid = false;
    }

    /// Replace the loaded base refs and invalidate the filtered-ref cache.
    pub fn set_base_refs(&mut self, refs: Vec<RefInfo>) {
        self.base_refs = refs;
        self.filter_cache.base_refs_version = self.filter_cache.base_refs_version.wrapping_add(1);
        self.filter_cache.ref_cache_valid = false;
    }

    /// Recompute cached branch indices only when `branches` or the branch
    /// field's text has changed.
    pub fn ensure_branch_cache(&mut self, cx: &App) {
        let query = self.branch_input.read(cx).value();
        let cache = &mut *self.filter_cache;
        if cache.branch_cache_valid
            && cache.cached_branch_version == cache.branches_version
            && cache.cached_branch_query.as_ref() == query
        {
            return;
        }
        filter_branch_indices_into(&self.branches, query, &mut cache.cached_branch_indices);
        cache.cached_branch_version = cache.branches_version;
        cache.cached_branch_query = SharedString::from(query.to_string());
        cache.branch_cache_valid = true;
    }

    pub fn cached_branch_indices(&self) -> &[usize] {
        &self.filter_cache.cached_branch_indices
    }

    /// Recompute cached base-ref indices only when `base_refs` or the base
    /// field's text has changed.
    pub fn ensure_ref_cache(&mut self, cx: &App) {
        let query = self.base_input.read(cx).value();
        let cache = &mut *self.filter_cache;
        if cache.ref_cache_valid
            && cache.cached_ref_version == cache.base_refs_version
            && cache.cached_ref_query.as_ref() == query
        {
            return;
        }
        filter_ref_indices_into(&self.base_refs, query, &mut cache.cached_ref_indices);
        cache.cached_ref_version = cache.base_refs_version;
        cache.cached_ref_query = SharedString::from(query.to_string());
        cache.ref_cache_valid = true;
    }

    pub fn cached_ref_indices(&self) -> &[usize] {
        &self.filter_cache.cached_ref_indices
    }

    /// What the form says under the branch name right now.
    pub fn name_note(&self, cx: &App) -> NameNote {
        describe_name(
            self.branch_input.read(cx).value(),
            self.base_input.read(cx).value(),
            &self.branches,
            &self.base_refs,
            self.default_base.as_ref(),
        )
    }

    /// Whether the env-file offer applies: it runs as part of setup.
    pub fn can_copy_env(&self) -> bool {
        self.run_setup || !self.setup_available
    }

    /// Take in what git says about env files: offer to copy them, or count
    /// an earlier yes as setup this repository has.
    pub fn set_env_copy(&mut self, env_copy: EnvCopy) {
        self.env_files.clear();
        match env_copy {
            EnvCopy::Unanswered(files) => self.env_files = files,
            EnvCopy::Files(_) if !self.setup_available => {
                self.setup_available = true;
                self.run_setup = true;
            }
            EnvCopy::Files(_) => {}
            EnvCopy::None => self.copy_env = false,
        }
    }

    /// Enter the progress phase for `branch`.
    pub fn start_progress(&mut self, branch: String) {
        self.error = None;
        self.base_picker_open = false;
        self.phase = CreatePhase::Progress(ProgressState::new(branch));
    }
}

/// Case-insensitive substring filter shared by the create dialog's branch
/// picker and the run-command dialog's recent-command list. An empty (or
/// all-whitespace) query matches everything, preserving `items`' own order
/// — the picker shows the full list until the user starts narrowing it,
/// rather than an empty list waiting for input.
///
/// Branch and command names are ASCII in every real case, so this matches
/// byte-for-byte ignoring ASCII case rather than lowercasing each item —
/// `query` is trimmed once up front instead of on every comparison.
pub(crate) fn substring_filter<'a, T>(
    items: &'a [T],
    query: &str,
    key: impl Fn(&T) -> &str,
) -> Vec<&'a T> {
    let query = query.trim();
    if query.is_empty() {
        return items.iter().collect();
    }
    let query = query.as_bytes();
    items
        .iter()
        .filter(|item| {
            key(item)
                .as_bytes()
                .windows(query.len())
                .any(|w| w.eq_ignore_ascii_case(query))
        })
        .collect()
}

/// Populate `out` with indices of branches matching `query` as a
/// case-insensitive ASCII substring of the branch name.
fn filter_branch_indices_into(branches: &[BranchInfo], query: &str, out: &mut Vec<usize>) {
    out.clear();
    let trimmed = query.trim();
    if trimmed.is_empty() {
        out.extend(0..branches.len());
        return;
    }
    let needle = trimmed.as_bytes();
    out.extend(
        branches
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                b.name
                    .as_bytes()
                    .windows(needle.len())
                    .any(|w| w.eq_ignore_ascii_case(needle))
            })
            .map(|(ix, _)| ix),
    );
}

/// Branches matching `query` as a case-insensitive substring of the branch
/// name — delegates to [`filter_branch_indices_into`] so unit tests exercise
/// the exact production branch-picker filter.
#[cfg(test)]
pub fn filter_branches<'a>(branches: &'a [BranchInfo], query: &str) -> Vec<&'a BranchInfo> {
    let mut indices = Vec::new();
    filter_branch_indices_into(branches, query, &mut indices);
    indices.into_iter().map(|ix| &branches[ix]).collect()
}

/// Element id for a branch-picker row. Local rows are already unique by
/// name; remote-only rows are keyed on the full tracking ref, not just the
/// short name, since two remotes (`origin`, `upstream`, ...) can track a
/// branch with the same short name.
fn branch_row_id(branch: &BranchInfo) -> String {
    match &branch.from_remote {
        Some(from_remote) => format!("branch-remote-{from_remote}"),
        None => format!("branch-local-{}", branch.name),
    }
}

/// The remote name shown in a remote-only row's pill: the part of
/// `from_remote` before the first `/` (`origin/foo` -> `origin`).
fn remote_pill_name(from_remote: &str) -> &str {
    from_remote
        .split_once('/')
        .map_or(from_remote, |(remote, _)| remote)
}

/// One row in the branch picker: name, plus a "checked out" hint (disabled,
/// per `wtm add`'s `BranchInUse` refusal), a pill naming the remote for a
/// tracking ref with no local branch (`origin`, `upstream`, ... — two
/// remotes tracking the same branch name otherwise render as identical
/// rows), or a "gone" pill for a local branch whose upstream disappeared.
/// Purely presentational — the caller decides whether to attach a click
/// handler based on `branch.is_checked_out`.
pub fn render_branch_row(branch: &BranchInfo, theme: &Theme) -> Stateful<Div> {
    let disabled = branch.is_checked_out;
    let remote_name = branch.from_remote.as_deref().map(|from_remote| {
        from_remote
            .strip_suffix(&branch.name)
            .and_then(|prefix| prefix.strip_suffix('/'))
            .unwrap_or_else(|| remote_pill_name(from_remote))
    });

    let mut name = branch.name.clone();
    if disabled {
        name.push_str(", checked out");
    } else {
        if let Some(remote) = remote_name {
            name.push_str(&format!(", on {remote}"));
        }
        if branch.upstream_gone {
            name.push_str(", upstream gone");
        }
    }

    ui::row(
        SharedString::from(branch_row_id(branch)),
        name,
        false,
        theme,
    )
    .flex()
    .items_center()
    .justify_between()
    .gap(px(SPACE_8))
    .child(
        div()
            .min_w_0()
            .truncate()
            .text_size(px(TEXT_BASE))
            .text_color(if disabled {
                theme.text_ghost
            } else {
                theme.text
            })
            .child(branch.name.clone()),
    )
    .when(disabled, |this| {
        this.child(
            div()
                .flex_none()
                .text_size(px(TEXT_XS))
                .text_color(theme.text_ghost)
                .child("checked out"),
        )
    })
    .when_some(remote_name.filter(|_| !disabled), |this, remote_name| {
        this.child(ui::pill(remote_name.to_string(), theme.info))
    })
    .when(!disabled && branch.upstream_gone, |this| {
        this.child(ui::pill("gone", theme.danger))
    })
}

/// A log line, tinted by what kind of setup step it reports: quiet info for
/// bookkeeping (copy/command start), quieter still for the command's own
/// output, and `theme.danger` for the one line that means setup didn't
/// finish clean. Every line takes [`ui::mono_font`] regardless of kind — the
/// whole log reads as one console, not a mix of proportional and monospace
/// text.
pub fn render_log_entry(ix: usize, entry: &LogEntry, theme: &Theme) -> impl IntoElement {
    let color = match entry.kind {
        LogKind::Info => theme.text_faint,
        LogKind::Output => theme.text_ghost,
        LogKind::Error => theme.danger,
    };
    ui::reads_as(div(), ("log-line", ix), entry.text.clone())
        .h(px(LOG_ROW_HEIGHT))
        .w_full()
        .overflow_hidden()
        .whitespace_nowrap()
        .font(ui::mono_font())
        .text_size(px(TEXT_XS))
        .line_height(px(LOG_ROW_HEIGHT))
        .text_color(color)
        .child(ui::non_empty_or_space(&entry.text).to_string())
}

/// A labeled toggle row: a checkbox glyph plus its label, dimmed and
/// non-interactive-looking when `disabled`. Shared by every toggle across
/// all three dialogs (run setup, force, delete branch, merged, gone) and
/// the settings sheet's "Reduce motion" toggle, so they read as one
/// control, not five reinvented ones.
pub fn render_toggle(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    disabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let label = label.into();
    let toggle = div()
        .id(id.into())
        .role(Role::CheckBox)
        .aria_label(label.clone())
        .aria_toggled(Toggled::from(checked))
        .flex()
        .items_center()
        .gap(px(SPACE_8))
        .py(px(SPACE_4))
        .cursor_default()
        .rounded(px(RADIUS_CHIP))
        .tab_index(0)
        .focus(ui::focus_ring(theme))
        .child(
            div()
                .w(px(14.0))
                .h(px(14.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(RADIUS_CHIP))
                .border_1()
                .border_color(if disabled {
                    theme.border
                } else if checked {
                    theme.accent
                } else {
                    theme.border_strong
                })
                .bg(if checked && !disabled {
                    theme.accent
                } else {
                    gpui::transparent_black()
                })
                .when(checked, |this| {
                    this.child(ui::icon(
                        crate::assets::icons::CHECK,
                        10.0,
                        if disabled {
                            theme.text_ghost
                        } else {
                            // The checkmark sits on an `accent`-filled plate
                            // — `on_accent` is the token built for exactly
                            // that, never `theme.text`/`bg` on a colored
                            // plate.
                            theme.on_accent
                        },
                    ))
                }),
        )
        .child(
            div()
                .text_size(px(TEXT_BASE))
                .text_color(if disabled {
                    theme.text_ghost
                } else {
                    theme.text
                })
                .child(label),
        );
    if disabled {
        ui::disabled(toggle)
    } else {
        toggle
    }
}

// ---------------------------------------------------------------------
// Base-ref picker (Base field, create dialog)
// ---------------------------------------------------------------------

/// Populate `out` with indices of refs matching `query`, ranked by
/// `crate::palette::fuzzy_match`'s score (best first, stably sorted so an
/// empty query preserves `refs`' own ordering).
fn filter_ref_indices_into(refs: &[RefInfo], query: &str, out: &mut Vec<usize>) {
    let mut scored: Vec<(i64, usize)> = refs
        .iter()
        .enumerate()
        .filter_map(|(ix, r)| {
            let m = crate::palette::fuzzy_match(query, &r.name)?;
            Some((m.score, ix))
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    out.clear();
    out.extend(scored.into_iter().map(|(_, ix)| ix));
}

/// Refs matching `query`, ranked by `crate::palette::fuzzy_match`'s score
/// (best first) — delegates to [`filter_ref_indices_into`] so unit tests
/// exercise the exact production base-ref filter.
#[cfg(test)]
pub fn filter_refs<'a>(refs: &'a [RefInfo], query: &str) -> Vec<&'a RefInfo> {
    let mut indices = Vec::new();
    filter_ref_indices_into(refs, query, &mut indices);
    indices.into_iter().map(|ix| &refs[ix]).collect()
}

/// Resolve a stored highlight index against the *current* result count:
/// `0` when there is nothing to highlight, otherwise clamped to the last
/// valid index. Used both to decide which row paints as highlighted and,
/// when Enter is pressed, which ref it actually picks — sharing this one
/// function is what keeps those two agreeing after a keystroke shrinks the
/// filtered list out from under a highlight that pointed further down.
pub fn clamp_highlight(highlighted: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        highlighted.min(len - 1)
    }
}

/// Move the picker's highlight by `delta` (`1` for Down, `-1` for Up),
/// wrapping at either end — the same wraparound
/// `WtmApp::palette_move_highlight` already uses for the command palette,
/// so every fuzzy list in this app agrees on what Up from the top (or Down
/// from the bottom) does. `0` when there is nothing to highlight.
pub(crate) fn move_highlight(highlighted: usize, delta: i32, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let clamped = clamp_highlight(highlighted, len) as i32;
    (clamped + delta).rem_euclid(len as i32) as usize
}

/// The muted tag shown at a ref row's right edge, naming what the ref is —
/// `None` for a plain local branch, which is the common, unremarkable case
/// and reads better with no badge at all than with a "local" label on every
/// single row.
fn ref_kind_label(kind: &RefKind) -> Option<&'static str> {
    match kind {
        RefKind::Current => Some("current"),
        RefKind::Default => Some("default"),
        RefKind::Worktree => Some("worktree"),
        RefKind::Local => None,
        RefKind::Remote { .. } => Some("remote"),
    }
}

/// What a screen reader says for `r`: everything its row shows.
pub fn ref_name(r: &RefInfo) -> String {
    [
        Some(r.name.as_str()),
        ref_kind_label(&r.kind),
        r.subject.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ")
}

/// One row in the base-ref picker: the ref's name, its kind tag if any (see
/// [`ref_kind_label`]), and — when cheap to get — a second, muted line with
/// its short sha and commit subject, which is what makes "which `main` did
/// I mean" answerable at a glance. `highlighted` paints the same selected
/// wash [`ui::row`] gives a keyboard-highlighted palette entry; the caller
/// attaches `.on_click(...)`, the same split [`render_branch_row`] uses.
///
/// Deliberately has no disabled state, unlike `render_branch_row`: a
/// `RefKind::Worktree` entry is checked out elsewhere, which only matters
/// for the *branch name* field (`wtm add` would refuse to reuse that name)
/// — as a *base* to branch from, it's exactly as valid as any other ref.
pub fn render_ref_row(ix: usize, r: &RefInfo, highlighted: bool, theme: &Theme) -> Stateful<Div> {
    let tag = ref_kind_label(&r.kind);
    let has_meta = r.subject.is_some() || r.short_id.is_some();

    ui::row(("ref", ix), ref_name(r), highlighted, theme)
        .flex()
        .flex_col()
        .gap(px(SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(SPACE_8))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(TEXT_BASE))
                        .text_color(theme.text)
                        .child(r.name.clone()),
                )
                .when_some(tag, |this, tag| {
                    this.child(
                        div()
                            .flex_none()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.text_faint)
                            .child(tag),
                    )
                }),
        )
        .when(has_meta, |this| {
            this.child(
                div()
                    .flex()
                    .min_w_0()
                    .items_baseline()
                    .gap(px(SPACE_6))
                    .text_size(px(TEXT_XS))
                    // The short id is a sha, so it takes the bundled mono face,
                    // never the proportional one, so a column of them actually
                    // lines up. The subject stays proportional and a step
                    // quieter (`text_ghost`), since it's the "what" and the sha
                    // is the more scannable "which one".
                    .when_some(r.short_id.clone(), |this, id| {
                        this.child(
                            div()
                                .flex_none()
                                .font_family(ui::FONT_MONO)
                                .text_color(theme.text_ghost)
                                .child(id),
                        )
                    })
                    .when_some(r.subject.clone(), |this, subject| {
                        this.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(theme.text_faint)
                                .child(subject),
                        )
                    }),
            )
        })
}

// ---------------------------------------------------------------------
// Remove
// ---------------------------------------------------------------------

/// State for the remove-worktree confirmation.
pub struct RemoveState {
    /// Snapshot of the worktree at the moment the dialog opened. A clone
    /// rather than an index into `WtmApp::rows`: the list can reload out
    /// from under an open dialog (a background refresh, a filesystem
    /// watcher tick), and the dialog should keep describing the worktree
    /// the user actually asked to remove rather than silently retargeting.
    pub target: WorktreeInfo,
    pub force: bool,
    pub delete_branch: bool,
    /// `Some(reason)` when the checked-out branch is in
    /// `prune.protected_branches` — the "delete branch" toggle is disabled
    /// and shows this instead of silently refusing later.
    pub branch_protected: Option<String>,
    pub busy: bool,
    /// Set when a remove attempt fails; shown inline and cleared on retry.
    pub error: Option<String>,
    /// An attempt was refused because commits would be lost, so the Force
    /// toggle is offered.
    pub loses_commits: bool,
}

impl RemoveState {
    pub fn new(target: WorktreeInfo, protected_branches: &[String]) -> Self {
        let branch_protected = target.branch.as_deref().and_then(|branch| {
            protected_branches
                .iter()
                .any(|p| p == branch)
                .then(|| format!("'{branch}' is a protected branch"))
        });

        Self {
            target,
            force: false,
            delete_branch: false,
            branch_protected,
            busy: false,
            error: None,
            loses_commits: false,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.target.status.as_ref().is_some_and(|s| s.dirty)
    }

    /// Removing would lose uncommitted changes, or commits that exist nowhere
    /// else.
    pub fn needs_force(&self) -> bool {
        self.is_dirty() || self.loses_commits
    }

    /// Whether the destructive button may fire: never for the main
    /// worktree (removing it would leave the repository without one), and
    /// a dirty worktree needs the explicit Force toggle first so
    /// uncommitted changes are never discarded by a stray click.
    pub fn can_confirm(&self) -> bool {
        !self.target.is_main && !self.busy && (!self.needs_force() || self.force)
    }
}

// ---------------------------------------------------------------------
// Prune
// ---------------------------------------------------------------------

/// State for the prune dialog: the two selection toggles (mirroring `wtm
/// prune --merged --gone`), the force toggle, and the candidate list they
/// produce.
pub struct PruneState {
    pub merged: bool,
    pub gone: bool,
    pub detached: bool,
    pub force: bool,
    pub candidates: Vec<PruneCandidate>,
    pub busy: bool,
    /// Candidates dealt with so far while `busy`, for the "n of N" line.
    pub done: usize,
}

impl PruneState {
    pub fn new() -> Self {
        Self {
            merged: false,
            gone: false,
            detached: false,
            force: false,
            candidates: Vec::new(),
            busy: false,
            done: 0,
        }
    }

    /// How many candidates would really go with the current Force setting.
    pub fn going(&self) -> usize {
        going(&self.candidates, self.force)
    }

    /// Recompute `candidates` from the current listing. Candidate selection
    /// is pure and cheap (see `wtm::commands::prune::candidates`), so this
    /// runs directly on every toggle change instead of round-tripping
    /// through the background executor.
    pub fn recompute(&mut self, repo: &OpenRepo, rows: &[WorktreeInfo]) {
        self.candidates =
            crate::data::prune_candidates(repo, rows, self.merged, self.gone, self.detached);
    }
}

impl Default for PruneState {
    fn default() -> Self {
        Self::new()
    }
}

/// How many of `candidates` a removal takes; the others would lose work and are
/// kept unless `force`.
pub fn going(candidates: &[PruneCandidate], force: bool) -> usize {
    candidates
        .iter()
        .filter(|c| force || c.kept_because().is_none())
        .count()
}

/// Color a prune reason by what it means: `missing`/`gone` are the reasons
/// that mean "this is unreachable now", `merged` is a calmer "already
/// landed", and anything else (currently just `prunable`) stays neutral.
fn reason_color(reason: &str, theme: &Theme) -> Hsla {
    match reason {
        "missing" | "gone" => theme.danger,
        "merged" => theme.success,
        "detached" => theme.warning,
        _ => theme.text_faint,
    }
}

/// One prune candidate: its name, why it was selected, and whether its
/// branch goes with it. Rendered as a proud `surface_raised` plate rather
/// than a plain wash — the affected worktree gets real room, so each row
/// reads as a real, weighty item about to be destroyed, not a throwaway
/// list line.
///
/// Without `force`, a candidate whose work would be lost stays, and the row
/// says why instead.
pub fn render_candidate_row(
    id: impl Into<gpui::ElementId>,
    candidate: &PruneCandidate,
    force: bool,
    theme: &Theme,
) -> impl IntoElement {
    let kept = candidate.kept_because();
    let note = kept.map(|reason| {
        if force {
            format!("will be lost: {reason}")
        } else {
            format!("kept: {reason}")
        }
    });
    let is_kept = note.is_some() && !force;
    let mut name = format!(
        "{}, {}",
        candidate.info.display_name(),
        candidate.reasons.join(", ")
    );
    if let Some(note) = &note {
        name.push_str(&format!(", {note}"));
    }
    if candidate.delete_branch && !is_kept {
        name.push_str(", branch is deleted too");
    }
    ui::reads_as(div(), id, name)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(SPACE_8))
        .px(px(SPACE_12))
        .py(px(SPACE_8))
        .rounded(px(RADIUS_ROW))
        .bg(theme.surface_raised)
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(TEXT_BASE))
                .text_color(if is_kept {
                    theme.text_faint
                } else {
                    theme.text
                })
                .child(candidate.info.display_name().to_string())
                .when_some(note, |this, note| {
                    this.child(
                        div()
                            .truncate()
                            .text_size(px(TEXT_XS))
                            .text_color(if is_kept {
                                theme.text_faint
                            } else {
                                theme.danger
                            })
                            .child(note),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(SPACE_6))
                .children(
                    candidate
                        .reasons
                        .iter()
                        .map(|reason| ui::pill(*reason, reason_color(reason, theme))),
                )
                .when(candidate.delete_branch && !is_kept, |this| {
                    this.child(
                        div()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.text_ghost)
                            .child("+ branch"),
                    )
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wtm::config::Config;
    use wtm::model::WorktreeStatus;
    use wtm::repo::RepoContext;

    fn branch(name: &str, checked_out: bool) -> BranchInfo {
        BranchInfo {
            name: name.to_string(),
            from_remote: None,
            is_checked_out: checked_out,
            upstream_gone: false,
        }
    }

    fn ref_info(name: &str, kind: RefKind) -> RefInfo {
        RefInfo {
            name: name.to_string(),
            kind,
            subject: None,
            short_id: None,
        }
    }

    // ---------------- Base-ref picker ----------------

    #[test]
    fn filter_refs_empty_query_returns_all_in_list_order() {
        let refs = vec![
            ref_info("main", RefKind::Current),
            ref_info("HEAD", RefKind::Default),
            ref_info("feature", RefKind::Local),
            ref_info(
                "origin/main",
                RefKind::Remote {
                    remote: "origin".to_string(),
                },
            ),
        ];
        let filtered = filter_refs(&refs, "");
        let names: Vec<&str> = filtered.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["main", "HEAD", "feature", "origin/main"]);
    }

    #[test]
    fn filter_refs_matches_fuzzy_subsequence_and_excludes_non_matches() {
        let refs = vec![
            ref_info("feature-login", RefKind::Local),
            ref_info("main", RefKind::Current),
            ref_info(
                "origin/feature-logout",
                RefKind::Remote {
                    remote: "origin".to_string(),
                },
            ),
        ];
        let filtered = filter_refs(&refs, "flogin");
        let names: Vec<&str> = filtered.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["feature-login"]);
    }

    #[test]
    fn filter_refs_ranks_better_matches_first() {
        // "main" matches "main" as a whole-word prefix (all boundary
        // characters) and should outrank "domain", where the same letters
        // are buried mid-word.
        let refs = vec![
            ref_info("domain", RefKind::Local),
            ref_info("main", RefKind::Local),
        ];
        let filtered = filter_refs(&refs, "main");
        let names: Vec<&str> = filtered.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["main", "domain"]);
    }

    #[test]
    fn clamp_highlight_handles_empty_and_out_of_range() {
        assert_eq!(clamp_highlight(0, 0), 0);
        assert_eq!(clamp_highlight(5, 0), 0);
        assert_eq!(clamp_highlight(5, 3), 2);
        assert_eq!(clamp_highlight(1, 3), 1);
    }

    #[test]
    fn move_highlight_steps_within_bounds() {
        assert_eq!(move_highlight(0, 1, 3), 1);
        assert_eq!(move_highlight(1, 1, 3), 2);
        assert_eq!(move_highlight(2, -1, 3), 1);
    }

    #[test]
    fn move_highlight_wraps_at_both_ends() {
        // Down from the last row wraps to the first.
        assert_eq!(move_highlight(2, 1, 3), 0);
        // Up from the first row wraps to the last.
        assert_eq!(move_highlight(0, -1, 3), 2);
    }

    #[test]
    fn move_highlight_with_nothing_to_highlight_stays_zero() {
        assert_eq!(move_highlight(0, 1, 0), 0);
        assert_eq!(move_highlight(4, -1, 0), 0);
    }

    #[test]
    fn move_highlight_clamps_a_stale_index_before_stepping() {
        // A highlight that pointed past the end of a list that just shrank
        // (a keystroke narrowed the results) is clamped, not carried
        // out-of-bounds, before delta is applied.
        assert_eq!(move_highlight(10, 1, 3), 0);
        assert_eq!(move_highlight(10, -1, 3), 1);
    }

    #[test]
    fn ref_kind_label_maps_every_kind() {
        assert_eq!(ref_kind_label(&RefKind::Current), Some("current"));
        assert_eq!(ref_kind_label(&RefKind::Default), Some("default"));
        assert_eq!(ref_kind_label(&RefKind::Worktree), Some("worktree"));
        assert_eq!(ref_kind_label(&RefKind::Local), None);
        assert_eq!(
            ref_kind_label(&RefKind::Remote {
                remote: "origin".to_string()
            }),
            Some("remote")
        );
        // The tag names the *kind*, not which remote — an "upstream" remote
        // reads the same as "origin".
        assert_eq!(
            ref_kind_label(&RefKind::Remote {
                remote: "upstream".to_string()
            }),
            Some("remote")
        );
    }

    #[test]
    fn filter_branches_empty_query_returns_all_in_order() {
        let branches = vec![branch("main", false), branch("feature-x", false)];
        let filtered = filter_branches(&branches, "");
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name, "main");
        assert_eq!(filtered[1].name, "feature-x");

        // All-whitespace is the same as empty.
        assert_eq!(filter_branches(&branches, "   ").len(), 2);
    }

    #[test]
    fn filter_branches_matches_case_insensitive_substring() {
        let branches = vec![
            branch("feature-Login", false),
            branch("bugfix/LOGIN-crash", false),
            branch("main", false),
        ];
        let filtered = filter_branches(&branches, "login");
        let names: Vec<&str> = filtered.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["feature-Login", "bugfix/LOGIN-crash"]);
    }

    #[test]
    fn branch_row_id_disambiguates_remotes_tracking_the_same_short_name() {
        let mut origin_foo = branch("foo", false);
        origin_foo.from_remote = Some("origin/foo".to_string());
        let mut upstream_foo = branch("foo", false);
        upstream_foo.from_remote = Some("upstream/foo".to_string());

        assert_eq!(branch_row_id(&origin_foo), "branch-remote-origin/foo");
        assert_eq!(branch_row_id(&upstream_foo), "branch-remote-upstream/foo");
        assert_ne!(branch_row_id(&origin_foo), branch_row_id(&upstream_foo));
        assert_eq!(branch_row_id(&branch("foo", false)), "branch-local-foo");
    }

    #[test]
    fn remote_pill_name_is_the_part_before_the_first_slash() {
        assert_eq!(remote_pill_name("origin/foo"), "origin");
        assert_eq!(remote_pill_name("upstream/feature/x"), "upstream");
        // No slash at all shouldn't happen in practice, but degrade to the
        // whole string rather than panicking.
        assert_eq!(remote_pill_name("origin"), "origin");
    }

    #[test]
    fn filter_branches_no_match_is_empty() {
        let branches = vec![branch("main", false)];
        assert!(filter_branches(&branches, "nonexistent").is_empty());
    }

    fn worktree(name: &str, is_main: bool, dirty: bool) -> WorktreeInfo {
        WorktreeInfo {
            name: name.to_string(),
            path: PathBuf::from(format!("/tmp/{name}")),
            branch: Some(name.to_string()),
            head: None,
            is_main,
            is_missing: false,
            is_locked: false,
            lock_reason: None,
            head_time: None,
            is_prunable: false,
            status: Some(WorktreeStatus {
                dirty,
                dirty_count: usize::from(dirty),
                ahead: None,
                behind: None,
                upstream_gone: false,
                merged: false,
                new: false,
                unique_commits: None,
            }),
        }
    }

    #[test]
    fn remove_can_confirm_allows_clean_worktree() {
        let state = RemoveState::new(worktree("feature", false, false), &[]);
        assert!(state.can_confirm());
    }

    #[test]
    fn remove_can_confirm_requires_force_when_dirty() {
        let mut state = RemoveState::new(worktree("feature", false, true), &[]);
        assert!(!state.can_confirm(), "dirty without force must not confirm");
        state.force = true;
        assert!(state.can_confirm(), "dirty with force must confirm");
    }

    #[test]
    fn remove_can_confirm_never_allows_main_worktree() {
        let mut state = RemoveState::new(worktree("main", true, false), &[]);
        assert!(!state.can_confirm());
        state.force = true;
        assert!(
            !state.can_confirm(),
            "force must not unlock the main worktree either"
        );
    }

    #[test]
    fn remove_can_confirm_false_while_busy() {
        let mut state = RemoveState::new(worktree("feature", false, false), &[]);
        state.busy = true;
        assert!(!state.can_confirm());
    }

    fn fake_repo(protected_branches: Vec<String>) -> OpenRepo {
        OpenRepo {
            ctx: RepoContext {
                main_root: PathBuf::from("/tmp/repo"),
                git_dir: PathBuf::from("/tmp/repo/.git"),
                repo_name: "repo".to_string(),
            },
            config: Config {
                prune: wtm::config::PruneConfig { protected_branches },
                ..Config::default()
            },
            default_base: None,
            default_base_label: String::new(),
            remote_urls: crate::data::RemoteUrlCache::default(),
        }
    }

    #[test]
    fn prune_recompute_starts_empty_with_both_toggles_off() {
        let repo = fake_repo(vec![]);
        let rows = vec![worktree("feature", false, false)];
        let mut state = PruneState::new();
        state.recompute(&repo, &rows);
        assert!(
            state.candidates.is_empty(),
            "neither merged nor gone selected, and nothing missing/prunable"
        );
    }

    #[test]
    fn prune_recompute_reacts_to_merged_toggle() {
        let repo = fake_repo(vec![]);
        let mut merged_row = worktree("feature", false, false);
        merged_row.status = Some(WorktreeStatus {
            dirty: false,
            dirty_count: 0,
            ahead: None,
            behind: None,
            upstream_gone: false,
            merged: true,
            new: false,
            unique_commits: None,
        });
        let rows = vec![merged_row];

        let mut state = PruneState::new();
        state.recompute(&repo, &rows);
        assert!(state.candidates.is_empty());

        state.merged = true;
        state.recompute(&repo, &rows);
        assert_eq!(state.candidates.len(), 1);
        assert!(state.candidates[0].reasons.contains(&"merged"));
        assert!(state.candidates[0].delete_branch);
    }

    #[test]
    fn prune_recompute_never_includes_main_or_protected() {
        let repo = fake_repo(vec!["release".to_string()]);
        let mut main_row = worktree("main", true, false);
        main_row.status = Some(WorktreeStatus {
            dirty: false,
            dirty_count: 0,
            ahead: None,
            behind: None,
            upstream_gone: true,
            merged: true,
            new: false,
            unique_commits: None,
        });
        let mut protected_row = worktree("release", false, false);
        protected_row.status = main_row.status.clone();
        let rows = vec![main_row, protected_row];

        let mut state = PruneState::new();
        state.merged = true;
        state.gone = true;
        state.recompute(&repo, &rows);
        assert!(state.candidates.is_empty());
    }

    #[test]
    fn prune_recompute_reacts_to_detached_toggle() {
        let repo = fake_repo(vec![]);
        let mut detached = worktree("leftover", false, false);
        detached.branch = None;
        let rows = vec![detached];

        let mut state = PruneState::new();
        state.recompute(&repo, &rows);
        assert!(state.candidates.is_empty());

        state.detached = true;
        state.recompute(&repo, &rows);
        assert_eq!(state.candidates.len(), 1);
        assert!(state.candidates[0].reasons.contains(&"detached"));
        assert!(!state.candidates[0].delete_branch);
    }
}
