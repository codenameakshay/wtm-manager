//! Thin binary entrypoint: parse the CLI, dispatch, report errors.
//!
//! Usage errors are handled by clap itself (exit code 2); any command error
//! is printed as `error: ...` on stderr (red when appropriate) with exit 1.

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use clap::error::{ContextKind, ContextValue};
use clap::Parser;
use owo_colors::OwoColorize;

use wtm::cli::{Cli, Command, GlobalArgs, ListArgs, PathArgs, SwitchArgs};
use wtm::error::Error;
use wtm::output::{self, ColorMode};

enum FastPath {
    Version,
    Cli(Cli),
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    let cli = match try_parse_fast(&args) {
        Some(FastPath::Version) => {
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            let _ = out.write_all(concat!("wtm ", env!("CARGO_PKG_VERSION"), "\n").as_bytes());
            return;
        }
        Some(FastPath::Cli(cli)) => cli,
        None => Cli::try_parse_from(&args).unwrap_or_else(|err| without_delete_tips(err).exit()),
    };

    if let Err(err) = wtm::commands::dispatch(&cli) {
        if matches!(err, Error::Cancelled) {
            return;
        }
        let message = format!("error: {err}");
        let stderr_color = output::color_enabled(cli.global.color, std::io::stderr().is_terminal());
        if stderr_color {
            eprintln!("{}", message.red());
        } else {
            eprintln!("{message}");
        }
        if let Some(hint) = hint(&err, &cli) {
            eprintln!("hint: {hint}");
        }
        std::process::exit(1);
    }

    if !matches!(
        cli.command,
        Some(Command::Upgrade | Command::Init(_) | Command::Completions(_))
    ) {
        wtm::update::after_command(&args, cli.global.quiet);
    }
}

/// Drop the commands that delete worktrees from clap's "similar subcommand"
/// tips. Clap compares spelling only, so `wtm upgrade` would suggest `prune`.
fn without_delete_tips(mut err: clap::Error) -> clap::Error {
    const DELETES: [&str; 4] = ["remove", "rm", "prune", "clean"];
    let names = match err.remove(ContextKind::SuggestedSubcommand) {
        Some(ContextValue::String(name)) => vec![name],
        Some(ContextValue::Strings(names)) => names,
        _ => return err,
    };
    let names: Vec<String> = names
        .into_iter()
        .filter(|name| !DELETES.contains(&name.as_str()))
        .collect();
    if names.is_empty() {
        // Clap prints an empty line for this list even when nothing is in it.
        if matches!(err.get(ContextKind::Suggested), Some(ContextValue::StyledStrs(tips)) if tips.is_empty())
        {
            err.remove(ContextKind::Suggested);
        }
    } else {
        err.insert(
            ContextKind::SuggestedSubcommand,
            ContextValue::Strings(names),
        );
    }
    err
}

/// The next step to show under `err`, when there is a useful one.
fn hint(err: &Error, cli: &Cli) -> Option<String> {
    match err {
        Error::RepoNotFound(_) if cli.global.repo.is_some() => {
            Some("`-C` needs a folder inside a git repository, like `-C ~/code/my-app`".into())
        }
        Error::RepoNotFound(_) => {
            Some("go to a project first, like `cd ~/code/my-app`, then run `wtm` again".into())
        }
        Error::BranchWithoutWorktree(branch)
            if !matches!(cli.command, Some(Command::Remove(_))) =>
        {
            Some(format!("create its worktree with `wtm add {branch} --cd`"))
        }
        _ => None,
    }
}

/// Fast-path parser for the highest-frequency CLI invocations, bypassing
/// `clap`'s full command-tree construction.
///
/// Handles exact, unambiguous invocations of:
/// - `wtm --version` / `wtm -V`
/// - `wtm path [NAME]` (with optional `-C`/`--repo`)
/// - `wtm list|ls [--fast|--no-status] [--json]` (with optional `-C`/`--repo`)
/// - `wtm switch|cd|sw <NAME> [--print-path]` (with optional `-C`/`--repo`)
///
/// Falls back to `None` (full `Cli::parse_from`) on ANY unrecognized flag,
/// duplicate flag, `-h`/`--help`, `--`, dash-prefixed positional, or
/// unexpected argument so error messages and exit codes match clap byte-for-byte.
fn try_parse_fast(args: &[OsString]) -> Option<FastPath> {
    let rest = args.get(1..)?;
    if rest.is_empty() {
        return None;
    }

    if rest.len() == 1 && (rest[0] == "--version" || rest[0] == "-V") {
        return Some(FastPath::Version);
    }

    let mut repo: Option<PathBuf> = None;
    let mut i = 0;

    // Optional leading `-C <dir>` or `--repo <dir>` (at most once).
    if rest[i] == "-C" || rest[i] == "--repo" {
        repo = Some(take_repo_value(rest.get(i + 1)?)?);
        i += 2;
        if i >= rest.len() {
            return None;
        }
    }

    let subcmd = rest[i].to_str()?;
    i += 1;

    let command = match subcmd {
        "path" => {
            let mut name: Option<String> = None;
            while i < rest.len() {
                if rest[i] == "-C" || rest[i] == "--repo" {
                    if repo.is_some() {
                        return None;
                    }
                    repo = Some(take_repo_value(rest.get(i + 1)?)?);
                    i += 2;
                    continue;
                }
                let s = rest[i].to_str()?;
                if s.is_empty() || s.starts_with('-') || name.is_some() {
                    return None;
                }
                name = Some(s.to_owned());
                i += 1;
            }
            Command::Path(PathArgs { name })
        }
        "list" | "ls" => {
            let mut json = false;
            let mut no_status = false;
            while i < rest.len() {
                if rest[i] == "-C" || rest[i] == "--repo" {
                    if repo.is_some() {
                        return None;
                    }
                    repo = Some(take_repo_value(rest.get(i + 1)?)?);
                    i += 2;
                    continue;
                }
                match rest[i].to_str()? {
                    "--json" => {
                        if json {
                            return None;
                        }
                        json = true;
                    }
                    "--fast" | "--no-status" => {
                        if no_status {
                            return None;
                        }
                        no_status = true;
                    }
                    _ => return None,
                }
                i += 1;
            }
            Command::List(ListArgs { json, no_status })
        }
        "switch" | "cd" | "sw" => {
            let mut name: Option<String> = None;
            let mut print_path = false;
            while i < rest.len() {
                if rest[i] == "-C" || rest[i] == "--repo" {
                    if repo.is_some() {
                        return None;
                    }
                    repo = Some(take_repo_value(rest.get(i + 1)?)?);
                    i += 2;
                    continue;
                }
                let s = rest[i].to_str()?;
                if s == "--print-path" {
                    if print_path {
                        return None;
                    }
                    print_path = true;
                } else if s.is_empty() || s.starts_with('-') || name.is_some() {
                    return None;
                } else {
                    name = Some(s.to_owned());
                }
                i += 1;
            }
            // Only fast-path when a target name was supplied; bare `switch`
            // is interactive (or errors) and can go through clap.
            name.as_ref()?;
            Command::Switch(SwitchArgs { name, print_path })
        }
        _ => return None,
    };

    Some(FastPath::Cli(Cli {
        command: Some(command),
        global: GlobalArgs {
            repo,
            color: ColorMode::Auto,
            verbose: false,
            quiet: false,
        },
    }))
}

fn take_repo_value(arg: &OsString) -> Option<PathBuf> {
    let bytes = arg.as_encoded_bytes();
    if bytes.is_empty() || bytes[0] == b'-' {
        return None;
    }
    Some(PathBuf::from(arg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn assert_matches_clap(argv: &[&str]) {
        let args = os_args(argv);
        let Some(FastPath::Cli(fast)) = try_parse_fast(&args) else {
            panic!("expected fast path to match {argv:?}");
        };
        let clap = Cli::try_parse_from(&args).expect("clap must accept fast-path args");
        assert_eq!(
            format!("{fast:?}"),
            format!("{clap:?}"),
            "fast path must match clap exactly for {argv:?}"
        );
    }

    #[test]
    fn fast_path_matches_clap_for_hot_invocations() {
        assert_matches_clap(&["wtm", "path"]);
        assert_matches_clap(&["wtm", "path", "feat-auth"]);
        assert_matches_clap(&["wtm", "-C", "/tmp/repo", "path"]);
        assert_matches_clap(&["wtm", "--repo", "/tmp/repo", "path", "feat"]);
        assert_matches_clap(&["wtm", "path", "feat", "-C", "/tmp/repo"]);

        assert_matches_clap(&["wtm", "list"]);
        assert_matches_clap(&["wtm", "ls"]);
        assert_matches_clap(&["wtm", "list", "--fast"]);
        assert_matches_clap(&["wtm", "list", "--no-status"]);
        assert_matches_clap(&["wtm", "list", "--json"]);
        assert_matches_clap(&["wtm", "list", "--fast", "--json"]);
        assert_matches_clap(&["wtm", "list", "--json", "--fast"]);
        assert_matches_clap(&["wtm", "list", "--no-status", "--json"]);
        assert_matches_clap(&["wtm", "-C", "/tmp/repo", "list", "--fast", "--json"]);

        assert_matches_clap(&["wtm", "switch", "feat"]);
        assert_matches_clap(&["wtm", "switch", "feat", "--print-path"]);
        assert_matches_clap(&["wtm", "switch", "--print-path", "feat"]);
        assert_matches_clap(&["wtm", "cd", "feat", "--print-path"]);
        assert_matches_clap(&["wtm", "sw", "feat"]);
        assert_matches_clap(&["wtm", "-C", "/tmp/repo", "switch", "feat", "--print-path"]);
    }

    #[test]
    fn fast_path_handles_version_flags() {
        assert!(matches!(
            try_parse_fast(&os_args(&["wtm", "--version"])),
            Some(FastPath::Version)
        ));
        assert!(matches!(
            try_parse_fast(&os_args(&["wtm", "-V"])),
            Some(FastPath::Version)
        ));
    }

    #[test]
    fn fast_path_falls_back_to_clap_on_any_edge_case() {
        let fallbacks: &[&[&str]] = &[
            &["wtm"],
            &["wtm", "-h"],
            &["wtm", "--help"],
            &["wtm", "--version", "extra"],
            &["wtm", "list", "--help"],
            &["wtm", "list", "-h"],
            &["wtm", "list", "--version"],
            &["wtm", "list", "--unknown"],
            &["wtm", "list", "--json", "--json"],
            &["wtm", "list", "--fast", "--no-status"],
            &["wtm", "list", "extra"],
            &["wtm", "list", "--color", "never"],
            &["wtm", "list", "-v"],
            &["wtm", "path", "--", "-foo"],
            &["wtm", "path", "-foo"],
            &["wtm", "path", "a", "b"],
            &["wtm", "path", ""],
            &["wtm", "switch"],
            &["wtm", "switch", "--print-path"],
            &["wtm", "switch", "feat", "--print-path", "--print-path"],
            &["wtm", "switch", "feat", "extra"],
            &["wtm", "-C"],
            &["wtm", "-C", "-foo", "list"],
            &["wtm", "-C", "a", "-C", "b", "list"],
            &["wtm", "add", "feat"],
        ];
        for argv in fallbacks {
            assert!(
                try_parse_fast(&os_args(argv)).is_none(),
                "expected fallback to clap for {argv:?}"
            );
        }
    }
}
