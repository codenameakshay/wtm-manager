//! Command implementations. One module per subcommand, plus shared helpers
//! for repository/config resolution and the interactive picker.

pub mod add;
pub mod app;
pub mod completions;
pub mod config_cmd;
pub mod fetch;
pub mod host;
pub mod hydrate;
pub mod init;
pub mod list;
pub mod open;
pub mod path;
pub mod prune;
pub mod remove;
pub mod share;
pub mod sweep;
pub mod switch;
pub mod upgrade;

use std::io::{IsTerminal, Write};

use crate::cli::{Cli, Command, GlobalArgs};
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::model::WorktreeInfo;
use crate::repo::{self, RepoContext};
use crate::worktree::{self, LightWorktree, ListOptions};

/// Dispatch a parsed CLI invocation to its command implementation.
pub fn dispatch(cli: &Cli) -> Result<()> {
    let Some(command) = &cli.command else {
        return bare(&cli.global);
    };
    match command {
        Command::Add(args) => add::run(args, &cli.global),
        Command::List(args) => list::run(args, &cli.global),
        Command::Remove(args) => remove::run(args, &cli.global),
        Command::Switch(args) => switch::run(args, &cli.global),
        Command::Prune(args) => prune::run(args, &cli.global),
        Command::Sweep(args) => sweep::run(args, &cli.global),
        Command::Hydrate(args) => hydrate::run(args, &cli.global),
        Command::Fetch(args) => fetch::run(args, &cli.global),
        Command::Open(args) => open::run(args, &cli.global),
        Command::Path(args) => path::run(args, &cli.global),
        Command::App => launch_app(&cli.global),
        Command::Tui => crate::tui::run(&cli.global),
        Command::Init(args) => init::run(args, &cli.global),
        Command::Completions(args) => completions::run(args, &cli.global),
        Command::Upgrade => upgrade::run(&cli.global),
        Command::Share => share::run(&cli.global),
        Command::Config(args) => config_cmd::run(args, &cli.global),
        Command::Host(args) => host::run(args, &cli.global),
    }
}

/// Bare `wtm`: on a terminal, open the desktop app — falling back to the TUI
/// when the app is not installed. In a pipe/agent/CI context, print help and
/// exit 0: those callers must never get a full-screen UI, and opening a window
/// out of a script would be just as surprising.
fn bare(global: &GlobalArgs) -> Result<()> {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        use clap::CommandFactory;
        Cli::command().print_help()?;
        return Ok(());
    }

    match app::try_launch(global) {
        Ok(true) => Ok(()),
        // No app installed: the TUI is the interactive fallback.
        Ok(false) => crate::tui::run(global),
        // The app exists but would not start. Say so, then still give the
        // user something usable rather than nothing.
        Err(e) => {
            eprintln!("warning: could not launch the wtm app: {e}");
            crate::tui::run(global)
        }
    }
}

/// `wtm app`: explicitly open the desktop app, whatever the terminal context.
fn launch_app(global: &GlobalArgs) -> Result<()> {
    if app::try_launch(global)? {
        return Ok(());
    }
    // macOS and Linux install the app in different places, so each gets its own message.
    let message = if cfg!(target_os = "macos") {
        "the wtm desktop app is not installed (expected WTM.app in /Applications or \
         ~/Applications, or a `wtm-gui` binary next to `wtm` or on PATH); run `wtm tui` \
         for the terminal UI"
    } else if cfg!(windows) {
        "the wtm desktop app is not installed (expected `wtm-gui.exe` next to `wtm.exe`, in \
         %LOCALAPPDATA%\\Programs\\wtm, or on PATH); run `wtm tui` for the terminal UI"
    } else {
        "the wtm desktop app is not installed (expected a `wtm-gui` binary next to `wtm`, \
         in ~/.local/bin, /usr/local/bin, /usr/bin, or on PATH); run `wtm tui` for the \
         terminal UI"
    };
    Err(Error::Other(message.to_string()))
}

/// Resolve the repository context (honoring `-C/--repo`) and load the layered
/// configuration for it, warning about entries that were skipped. Shared by
/// every command that needs both.
pub(crate) fn prepare(global: &GlobalArgs) -> Result<(RepoContext, Config)> {
    prepare_checked(global, |_| Ok(()))
}

/// [`prepare`] for a command that must stop when `check` says a setting it
/// depends on was skipped.
pub(crate) fn prepare_checked(
    global: &GlobalArgs,
    check: impl Fn(&Config) -> Result<()>,
) -> Result<(RepoContext, Config)> {
    let ctx = repo::discover(global.repo.as_deref())?;
    let config = config::load(&ctx);
    check(&config)?;
    if !global.quiet {
        for problem in &config.problems {
            eprintln!("warning: {problem}");
        }
    }
    Ok((ctx, config))
}

/// Resolve a worktree from an optional name: exact/branch/substring match via
/// [`worktree::find_light`] when a name was given, otherwise the interactive
/// picker (TTY-gated). `command` names the invoking subcommand for error
/// messages.
pub(crate) fn resolve_target(
    ctx: &RepoContext,
    name: Option<&str>,
    command: &str,
) -> Result<LightWorktree> {
    match name {
        Some(n) => worktree::find_light(ctx, n),
        None => {
            let mut items = worktree::list(ctx, &ListOptions::default())?;
            worktree::sort_by_recent(&mut items);
            Ok(LightWorktree::from(pick(&items, command)?))
        }
    }
}

/// Whether a person is there to answer a question. Agents and CI can run wtm
/// in a real terminal too, and would wait for an answer forever.
fn can_ask() -> bool {
    const UNATTENDED: &[&str] = &[
        "CI",
        "AGENT",
        "AI_AGENT",
        "CLAUDECODE",
        "CODEX_THREAD_ID",
        "CODEX_SANDBOX",
        "CURSOR_AGENT",
        "GEMINI_CLI",
        "OPENCODE",
    ];
    std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
        && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
        && UNATTENDED
            .iter()
            .all(|name| std::env::var_os(name).is_none_or(|value| value.is_empty()))
}

/// Ask a yes/no question on stderr; Enter means no.
fn confirm(question: &str) -> Result<()> {
    let answer = {
        let _guard = StdoutToStderrGuard::new()?;
        inquire::Confirm::new(question).with_default(false).prompt()
    };
    match answer {
        Ok(true) => Ok(()),
        Ok(false)
        | Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => {
            eprintln!("nothing was removed");
            Err(Error::Cancelled)
        }
        Err(e) => Err(Error::Other(format!("could not ask: {e}"))),
    }
}

/// Interactive picker over worktree display names.
///
/// Allowed only when BOTH stdin and stderr are terminals; stdout is
/// deliberately not required to be one (the shell wrapper captures stdout).
/// While the prompt runs, fd 1 is swapped to fd 2 via an RAII guard so any
/// output inquire writes to stdout lands on stderr and captured stdout stays
/// clean.
pub(crate) fn pick(items: &[WorktreeInfo], command: &str) -> Result<WorktreeInfo> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(Error::NotATty(command.to_string()));
    }
    if items.is_empty() {
        return Err(Error::Other("no worktrees found".to_string()));
    }

    let names: Vec<String> = items.iter().map(|i| i.display_name().to_string()).collect();

    let selection = {
        let _guard = StdoutToStderrGuard::new()?;
        inquire::Select::new(&format!("Select a worktree to {command}:"), names).raw_prompt()
    };

    match selection {
        Ok(choice) => Ok(items[choice.index].clone()),
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => Err(Error::Cancelled),
        Err(e) => Err(Error::Other(format!("selection failed: {e}"))),
    }
}

/// RAII guard that points this process's stdout handle at stderr for its
/// lifetime. Rust looks the handle up on every write, so swapping it is enough.
#[cfg(windows)]
struct StdoutToStderrGuard {
    saved_stdout: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl StdoutToStderrGuard {
    fn new() -> Result<Self> {
        use windows_sys::Win32::System::Console::{
            GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        };
        let _ = std::io::stdout().flush();
        // SAFETY: only swaps which existing handle stdout refers to.
        unsafe {
            let saved_stdout = GetStdHandle(STD_OUTPUT_HANDLE);
            if SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE)) == 0 {
                return Err(Error::Io(std::io::Error::last_os_error()));
            }
            Ok(Self { saved_stdout })
        }
    }
}

#[cfg(windows)]
impl Drop for StdoutToStderrGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::{SetStdHandle, STD_OUTPUT_HANDLE};
        let _ = std::io::stdout().flush();
        // SAFETY: restores the handle saved in `new`.
        unsafe { SetStdHandle(STD_OUTPUT_HANDLE, self.saved_stdout) };
    }
}

/// RAII guard that redirects fd 1 (stdout) to fd 2 (stderr) for its lifetime.
///
/// `dup(1)` saves the real stdout, `dup2(2, 1)` points fd 1 at stderr, and
/// `Drop` restores + closes the saved descriptor — including on early return
/// or error, which is the point of doing this via RAII.
#[cfg(unix)]
struct StdoutToStderrGuard {
    saved_stdout: libc::c_int,
}

#[cfg(unix)]
impl StdoutToStderrGuard {
    fn new() -> Result<Self> {
        // Flush Rust-level buffers before touching the underlying fd.
        let _ = std::io::stdout().flush();
        // SAFETY: plain fd duplication; we check the return values.
        let saved_stdout = unsafe { libc::dup(1) };
        if saved_stdout < 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        if unsafe { libc::dup2(2, 1) } < 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(saved_stdout) };
            return Err(Error::Io(err));
        }
        Ok(Self { saved_stdout })
    }
}

#[cfg(unix)]
impl Drop for StdoutToStderrGuard {
    fn drop(&mut self) {
        // Flush anything the prompt buffered for "stdout" (now stderr).
        let _ = std::io::stdout().flush();
        // SAFETY: restoring the descriptor we saved in `new`.
        unsafe {
            libc::dup2(self.saved_stdout, 1);
            libc::close(self.saved_stdout);
        }
    }
}
