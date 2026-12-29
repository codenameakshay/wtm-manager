//! wtm — a fast, ergonomic Git worktree manager.
//!
//! All logic lives in this library; `src/main.rs` is a thin entrypoint.
//! Reads and safe worktree creation/removal/prune/branch-delete paths run
//! natively in `src/gitfast/` with automatic `git2`/`gitcmd` fallback; any
//! spawned `git` process remains strictly confined to `src/gitcmd.rs`.

#[cfg(not(any(unix, windows)))]
compile_error!("wtm supports macOS, Linux, and Windows only");

pub mod cdfile;
pub mod cli;
pub mod clipboard;
pub mod commands;
pub mod config;
pub mod error;
pub mod gitcmd;
pub(crate) mod gitfast;
pub(crate) mod landing;
pub mod model;
pub mod output;
pub mod platform;
pub mod registry;
pub mod remote;
pub mod repo;
pub mod setup;
pub mod shell_env;
pub mod template;
#[cfg(test)]
pub(crate) mod testgit;
pub mod tui;
pub mod update;
pub mod worktree;
