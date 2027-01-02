//! Full-screen TUI: a thin presentation layer over the shared command cores.
//!
//! Design constraints:
//! - NO git or business logic here: create/remove/prune dispatch to the
//!   shared `pub(crate)` cores in `crate::commands`, and all reads go
//!   through `crate::worktree`. The TUI only renders state and routes input.
//! - Rendering happens on **stderr** (alternate screen) so stdout and the
//!   cd file are never polluted; the cd-on-exit path print stays clean.
//! - The first paint never blocks on status: the fast (no-status) listing
//!   renders immediately, while a background thread computes the full
//!   listing and delivers it over an mpsc channel drained each tick.
//! - The module is a pure state machine (`app::App::update`) plus this
//!   runtime, which executes `app::Effect`s and owns the terminal.

mod app;
mod view;

use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crossterm::event::{self, Event};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::cdfile;
use crate::cli::GlobalArgs;
use crate::commands::{add, fetch, open, prune, remove};
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::repo::{self, RepoContext};
use crate::worktree::{self, ListOptions};

use app::{App, Effect, Msg};

type Tui = Terminal<CrosstermBackend<io::Stderr>>;

/// Poll timeout while background work (status list, detail load, fetch) is in
/// flight (~60 FPS latency while avoiding high-rate wakeups on a slow network
/// fetch).
const POLL_ACTIVE: Duration = Duration::from_millis(16);
/// Poll timeout when no background work is running (fewer idle wakeups).
const POLL_IDLE: Duration = Duration::from_millis(250);

fn poll_timeout(in_flight: usize) -> Duration {
    if in_flight > 0 {
        POLL_ACTIVE
    } else {
        POLL_IDLE
    }
}

/// RAII counter guard for background TUI tasks. Acquired on the event-loop
/// thread before spawning and moved into the worker so it drops (with
/// `Release` ordering) only after the worker has sent its result or unwound.
struct InFlightGuard(Arc<AtomicUsize>);

impl InFlightGuard {
    fn acquire(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Launch the interactive TUI. Returns after the terminal is fully restored;
/// when the user picked a worktree to switch to, the cd file is written (or
/// the path printed to stdout with a `wtm init` hint when no wrapper is
/// active).
pub fn run(global: &GlobalArgs) -> Result<()> {
    if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        return Err(Error::Other(
            "wtm tui requires an interactive terminal".to_string(),
        ));
    }

    let ctx = repo::discover(global.repo.as_deref())?;
    let config = config::load(&ctx);
    for problem in &config.problems {
        eprintln!("warning: {problem}");
    }

    // Fast first paint: list without status before the terminal is even
    // entered, then kick off the full-status load in the background.
    let rows = worktree::list(
        &ctx,
        &ListOptions {
            with_status: false,
            base: None,
        },
    )?;
    let mut app = App::new(
        add::default_base(&ctx, &config),
        config.prune.protected_branches.clone(),
    );
    app.current = std::env::current_dir()
        .ok()
        .and_then(|cwd| worktree::containing_light(&ctx, &cwd).ok().flatten())
        .map(|worktree| worktree.path);
    app.delete_blocked = config
        .require_protected_branches()
        .err()
        .map(|e| e.to_string());
    app.message = config.problems.first().map(|problem| app::Message {
        text: problem.to_string(),
        error: true,
    });
    let mut pending = app.update(Msg::RowsLoaded {
        generation: 0,
        rows,
        with_status: false,
    });
    pending.push(app.request_rows(true));

    install_panic_hook();
    let guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr()))?;
    let result = event_loop(&mut app, &mut terminal, &ctx, &config, pending);
    drop(terminal);
    drop(guard);
    // Printed here, where the text can still be read and copied later.
    for branch in &app.deleted_branches {
        eprintln!("Deleted branch {branch}");
    }

    // Terminal is restored; now the switch target (if any) can be handled.
    if let Some(path) = result? {
        if !cdfile::request(&path)? {
            println!("{}", path.display());
            eprintln!("{}", crate::commands::init::NO_WRAPPER_HINT);
        }
    }
    Ok(())
}

/// The runtime loop: drain effects and background messages, draw only when
/// the model changed, then poll input. Returns the switch target, if any.
///
/// Idle frames draw only when a key or a terminal resize changed something;
/// polling adapts between 16ms while background tasks are in flight (~60 FPS
/// result latency) and 250ms when completely idle (to minimize wakeups).
fn event_loop(
    app: &mut App,
    terminal: &mut Tui,
    ctx: &RepoContext,
    config: &Config,
    pending: Vec<Effect>,
) -> Result<Option<PathBuf>> {
    let (tx, rx) = mpsc::channel::<Msg>();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let mut effects: VecDeque<Effect> = pending.into();
    let mut needs_draw = true;

    loop {
        // Execute queued effects; immediate outcomes feed straight back into
        // the model and may enqueue more effects.
        while let Some(effect) = effects.pop_front() {
            match effect {
                Effect::Quit => return Ok(None),
                Effect::Switch { path } => return Ok(Some(path)),
                other => {
                    if let Some(msg) = run_effect(other, terminal, ctx, config, &tx, &in_flight)? {
                        effects.extend(app.update(msg));
                    }
                    needs_draw = true;
                }
            }
        }

        // Drain background results (status listings, detail loads).
        while let Ok(msg) = rx.try_recv() {
            // Fetch reports back here; the create form shows its age.
            if matches!(msg, Msg::ActionOutcome { .. }) {
                app.default_base = add::default_base(ctx, config);
            }
            effects.extend(app.update(msg));
            needs_draw = true;
        }
        if !effects.is_empty() {
            continue;
        }

        if needs_draw {
            terminal.draw(|f| view::draw(f, app))?;
            needs_draw = false;
        }

        let active = in_flight.load(Ordering::Acquire);
        if active == 0 {
            // Workers send on `tx` before dropping their `InFlightGuard`
            // (Release). If the last worker finished between the drain above
            // and this Acquire load, its result is already queued in `rx` —
            // pick it up immediately instead of sleeping for `POLL_IDLE`.
            if let Ok(msg) = rx.try_recv() {
                if matches!(msg, Msg::ActionOutcome { .. }) {
                    app.default_base = add::default_base(ctx, config);
                }
                effects.extend(app.update(msg));
                needs_draw = true;
                continue;
            }
        }

        if event::poll(poll_timeout(active))? {
            match event::read()? {
                Event::Key(key) => {
                    effects.extend(app.update(Msg::Key(key)));
                    needs_draw = true;
                }
                _ => needs_draw = true,
            }
        }
    }
}

/// Execute one non-terminal effect. Background loads return `None` (their
/// result arrives over the channel); synchronous actions return the outcome
/// message to feed back into the model.
fn run_effect(
    effect: Effect,
    terminal: &mut Tui,
    ctx: &RepoContext,
    config: &Config,
    tx: &mpsc::Sender<Msg>,
    in_flight: &Arc<AtomicUsize>,
) -> Result<Option<Msg>> {
    match effect {
        Effect::Quit | Effect::Switch { .. } => unreachable!("handled by the loop"),
        Effect::LoadRows {
            generation,
            with_status,
        } => {
            let ctx = ctx.clone();
            let configured = config.default_base.clone();
            let tx = tx.clone();
            let guard = InFlightGuard::acquire(in_flight);
            std::thread::spawn(move || {
                let _guard = guard;
                let base = match worktree::listing_base(&ctx, configured.as_deref()) {
                    Ok(base) => base,
                    Err(e) => {
                        let _ = tx.send(Msg::RowsFailed {
                            generation,
                            with_status,
                            text: format!("list failed: {e}"),
                        });
                        return;
                    }
                };
                let msg = match worktree::list(&ctx, &ListOptions { with_status, base }) {
                    Ok(rows) => Msg::RowsLoaded {
                        generation,
                        rows,
                        with_status,
                    },
                    Err(e) => Msg::RowsFailed {
                        generation,
                        with_status,
                        text: format!("list failed: {e}"),
                    },
                };
                let _ = tx.send(msg);
            });
            Ok(None)
        }
        Effect::LoadDetails { generation, path } => {
            let tx = tx.clone();
            let guard = InFlightGuard::acquire(in_flight);
            std::thread::spawn(move || {
                let _guard = guard;
                let details = worktree::details(&path);
                let _ = tx.send(Msg::Details {
                    generation,
                    path,
                    details,
                });
            });
            Ok(None)
        }
        Effect::Create { branch, base } => {
            // git streams "Preparing worktree" and setup commands inherit
            // stdio, so the alternate screen must be left first.
            let outcome = suspended(terminal, || {
                let request = add::CreateRequest {
                    branch: &branch,
                    unique: false,
                    detach: false,
                    base_override: base.as_deref(),
                    path_override: None,
                    cd: false,
                    run_setup: true,
                    hydrate: false,
                    ask_env_copy: add::can_prompt(),
                    announce: false,
                    quiet: false,
                    verbose: false,
                };
                add::create(ctx, config, &request)
            })?;
            Ok(Some(match outcome {
                Ok(created) => {
                    let mut text = format!(
                        "created worktree '{}' at {}",
                        created.name,
                        created.path.display()
                    );
                    if let Some(base) = &created.base {
                        text.push_str(&format!(" from {base}"));
                    }
                    if let Some(failed) = &created.failed_step {
                        text.push_str(&format!("; {}", failed.error));
                    }
                    Msg::ActionOutcome {
                        text,
                        error: created.failed_step.is_some(),
                        refresh: true,
                    }
                }
                Err(e) => Msg::ActionOutcome {
                    text: format!("create failed: {e}"),
                    error: true,
                    refresh: true,
                },
            }))
        }
        Effect::Remove { info, force } => {
            let inside = remove::contains_cwd(&info.path);
            let msg = if inside && crate::cdfile::cd_file().is_none() {
                Msg::ActionOutcome {
                    text: format!(
                        "refusing to remove '{}': it contains the current directory (cd elsewhere first)",
                        info.display_name()
                    ),
                    error: true,
                    refresh: false,
                }
            } else {
                let removed = config::load(ctx)
                    .require_protected_branches()
                    .and_then(|()| remove::remove_worktree(ctx, &info, force, true))
                    .and_then(|()| {
                        // The shell setup moves the user to the main worktree
                        // when the TUI exits.
                        if inside {
                            std::env::set_current_dir(&ctx.main_root)?;
                            crate::cdfile::request(&ctx.main_root)?;
                        }
                        Ok(())
                    });
                match removed {
                    Ok(()) => Msg::ActionOutcome {
                        text: format!("removed worktree '{}'", info.display_name()),
                        error: false,
                        refresh: true,
                    },
                    Err(e) => Msg::ActionOutcome {
                        text: format!("remove failed: {e}"),
                        error: true,
                        refresh: false,
                    },
                }
            };
            Ok(Some(msg))
        }
        Effect::Prune { candidates, force } => {
            let candidates = match prune::still_allowed(&config::load(ctx), candidates) {
                Ok(candidates) => candidates,
                Err(e) => {
                    return Ok(Some(Msg::ActionOutcome {
                        text: e.to_string(),
                        error: true,
                        refresh: false,
                    }))
                }
            };
            let report = prune::execute(ctx, &candidates, force, false, &|_| {});
            Ok(Some(Msg::Pruned(report)))
        }
        Effect::OpenEditor { path } => {
            let msg = match open::spawn_editor(config, &path) {
                Ok(()) => Msg::ActionOutcome {
                    text: format!("opened {} in your editor", path.display()),
                    error: false,
                    refresh: false,
                },
                Err(e) => Msg::ActionOutcome {
                    text: format!("open failed: {e}"),
                    error: true,
                    refresh: false,
                },
            };
            Ok(Some(msg))
        }
        Effect::RunCommand { path, command } => {
            let status = suspended_wait_key(terminal, || {
                crate::platform::shell()
                    .arg("-c")
                    .arg(&command)
                    .current_dir(&path)
                    .status()
            })?;
            let msg = match status {
                Ok(s) if s.success() => Msg::ActionOutcome {
                    text: format!("`{command}` finished"),
                    error: false,
                    refresh: true,
                },
                Ok(s) => Msg::ActionOutcome {
                    text: format!("`{command}` failed with {s}"),
                    error: true,
                    refresh: true,
                },
                Err(e) => Msg::ActionOutcome {
                    text: format!("`{command}` could not be started: {e}"),
                    error: true,
                    refresh: false,
                },
            };
            Ok(Some(msg))
        }
        Effect::CopyPath { path } => {
            let msg = match copy_to_clipboard(&path) {
                Ok(how) => Msg::ActionOutcome {
                    text: format!("copied {} ({how})", path.display()),
                    error: false,
                    refresh: false,
                },
                Err(e) => Msg::ActionOutcome {
                    text: format!("copy failed: {e}"),
                    error: true,
                    refresh: false,
                },
            };
            Ok(Some(msg))
        }
        Effect::Fetch => {
            // Network round trip: run off the event loop thread exactly like
            // `Effect::LoadRows`, so the UI keeps redrawing (the footer
            // already shows "fetching…", set by `App::on_key`) instead of
            // freezing until git returns.
            let ctx = ctx.clone();
            let tx = tx.clone();
            let guard = InFlightGuard::acquire(in_flight);
            std::thread::spawn(move || {
                let _guard = guard;
                let msg = match fetch::fetch(&ctx, None) {
                    Ok(outcome) => Msg::ActionOutcome {
                        text: if outcome.updated_refs == 0 {
                            format!("fetched {} (no refs updated)", outcome.remote)
                        } else {
                            format!(
                                "fetched {} ({} ref{})",
                                outcome.remote,
                                outcome.updated_refs,
                                if outcome.updated_refs == 1 { "" } else { "s" }
                            )
                        },
                        error: false,
                        refresh: true,
                    },
                    Err(e) => Msg::ActionOutcome {
                        text: format!("fetch failed: {e}"),
                        error: true,
                        refresh: false,
                    },
                };
                let _ = tx.send(msg);
            });
            Ok(None)
        }
    }
}

/// Run `f` with the terminal fully released (cooked mode, main screen), then
/// re-enter the alternate screen and force a redraw.
fn suspended<T>(terminal: &mut Tui, f: impl FnOnce() -> T) -> Result<T> {
    disable_raw_mode()?;
    crossterm::execute!(io::stderr(), LeaveAlternateScreen)?;
    let out = f();
    enable_raw_mode()?;
    crossterm::execute!(io::stderr(), EnterAlternateScreen)?;
    terminal.clear()?;
    Ok(out)
}

/// Like [`suspended`], but waits for a keypress before returning to the
/// alternate screen so the user can read the command's output.
fn suspended_wait_key<T>(terminal: &mut Tui, f: impl FnOnce() -> T) -> Result<T> {
    disable_raw_mode()?;
    crossterm::execute!(io::stderr(), LeaveAlternateScreen)?;
    let out = f();
    eprintln!();
    eprint!("[wtm] press any key to return");
    let _ = io::stderr().flush();
    enable_raw_mode()?;
    loop {
        if let Event::Key(key) = event::read()? {
            if key.kind == event::KeyEventKind::Press {
                break;
            }
        }
    }
    crossterm::execute!(io::stderr(), EnterAlternateScreen)?;
    terminal.clear()?;
    Ok(out)
}

/// Copy `path` to the system clipboard via `crate::clipboard::copy`,
/// falling back to an OSC 52 escape sequence written to the terminal when no
/// clipboard tool is available.
fn copy_to_clipboard(path: &Path) -> Result<&'static str> {
    let text = path.display().to_string();
    if let Ok(tool) = crate::clipboard::copy(&text) {
        return Ok(tool);
    }

    // OSC 52: ask the terminal emulator itself to set the clipboard.
    let mut stderr = io::stderr();
    write!(stderr, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
    stderr.flush()?;
    Ok("OSC 52")
}

/// Standard base64 with padding — enough for OSC 52 without a dependency.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// RAII ownership of raw mode + the alternate screen on stderr. `Drop`
/// restores the terminal on every exit path, including `?` early returns.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        if let Err(e) = crossterm::execute!(io::stderr(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e.into());
        }
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(io::stderr(), LeaveAlternateScreen);
    }
}

/// Panic hook that restores the terminal before the default hook prints the
/// panic message — without it the message would be lost to the alternate
/// screen (and, with `panic = "abort"`, `Drop` never runs). Installed once.
fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = crossterm::execute!(io::stderr(), LeaveAlternateScreen);
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_timeout_adapts_to_in_flight_work() {
        assert_eq!(POLL_ACTIVE, Duration::from_millis(16));
        assert_eq!(poll_timeout(0), POLL_IDLE);
        assert_eq!(poll_timeout(1), POLL_ACTIVE);
        assert_eq!(poll_timeout(4), POLL_ACTIVE);
    }

    #[test]
    fn in_flight_guard_tracks_lifetime_and_panics() {
        let counter = Arc::new(AtomicUsize::new(0));
        {
            let _g1 = InFlightGuard::acquire(&counter);
            let _g2 = InFlightGuard::acquire(&counter);
            assert_eq!(counter.load(Ordering::Acquire), 2);
        }
        assert_eq!(counter.load(Ordering::Acquire), 0);

        let guard = InFlightGuard::acquire(&counter);
        let handle = std::thread::spawn(move || {
            let _guard = guard;
            panic!("simulated worker panic");
        });
        assert!(handle.join().is_err());
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }
}
