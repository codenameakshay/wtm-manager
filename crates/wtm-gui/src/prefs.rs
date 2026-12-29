//! GUI-local preferences: appearance, window placement, and the last
//! repository opened — everything that belongs to *this app*, not to the
//! worktree behavior `wtm` enforces from the command line.
//!
//! Deliberately separate from `wtm::config`: the CLI's TOML config
//! (`.worktree.toml`, `~/.config/wtm/config.toml`) is shared with the CLI and
//! may be checked into a repository, so the GUI must never rewrite it. This
//! module keeps its own file, `gui.json`, in the same directory
//! ([`wtm::config::global_config_dir`]) — same neighborhood, disjoint
//! ownership.
//!
//! The persistence pattern mirrors [`wtm::registry`] exactly: an atomic write
//! (temp file in the same directory, then rename) and a schema version that
//! degrades a missing, unreadable, corrupt, or newer-than-known file to
//! defaults rather than erroring. A broken preferences file is a papercut,
//! never a reason the app fails to open.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use wtm::config;

use crate::worktree_list::SortMode;

/// Current on-disk schema version. Bumped only for incompatible changes; a
/// file written by a newer version of the app is ignored rather than
/// partially trusted, so an older build can never misinterpret a shape it
/// doesn't understand.
///
/// Do not bump this for a new optional field — that discards the *whole*
/// file for every older build that opens it once, not just the new field.
/// A new field rides on `#[serde(default)]` (like every field on [`Prefs`]
/// already does) so older builds silently ignore it and newer ones fill it
/// in on load.
const SCHEMA_VERSION: u32 = 1;

const PREFS_FILENAME: &str = "gui.json";

/// System appearance follow mode, independent of the OS's live light/dark
/// switch that [`crate::theme::refresh`] already reacts to — this is the
/// user's override of that default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

/// The window's last frame in screen coordinates, so the app reopens where
/// it was left instead of re-centering every launch.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowFrame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// The GUI's persisted preferences. `#[serde(default)]` so a `gui.json`
/// missing any one field (e.g. one saved by an older build) still loads
/// with defaults filled in, rather than failing to parse the whole file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// system | light | dark
    pub appearance: Appearance,
    /// Terminal app to open worktrees in (macOS app name), `None` = Terminal.
    pub terminal: Option<String>,
    /// Command that opens a worktree in the editor chosen in this app. Wins
    /// over the shared setting; `None` uses that one. See [`crate::editors`].
    pub editor: Option<String>,
    pub sidebar_visible: bool,
    pub detail_panel_visible: bool,
    /// Last window frame, so the app reopens where it was left.
    pub window: Option<WindowFrame>,
    /// Path of the repository that was open last.
    pub last_repo: Option<PathBuf>,
    /// `motion::reduced`'s persisted backing — mirrors `motion.rs`'s own
    /// global at startup and on every toggle; see `WtmApp::set_reduce_motion`.
    pub reduce_motion: bool,
    /// Worktree-list sort mode. Missing key (older `gui.json`) is Name.
    pub sort_mode: SortMode,
    /// Recent Run Command strings, keyed by repository main-worktree path.
    /// Capped in memory by `run_panel::MAX_RECENT_STORED` before save.
    pub recent_commands: HashMap<PathBuf, Vec<String>>,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            appearance: Appearance::System,
            terminal: None,
            editor: None,
            sidebar_visible: true,
            detail_panel_visible: true,
            window: None,
            last_repo: None,
            reduce_motion: false,
            sort_mode: SortMode::default(),
            recent_commands: HashMap::new(),
        }
    }
}

/// The on-disk envelope: a schema version alongside the preferences
/// themselves, kept separate from [`Prefs`] so the version never leaks into
/// the app's in-memory API (nothing outside `load`/`save` needs to know it
/// exists).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrefsFile {
    #[serde(default)]
    version: u32,
    #[serde(flatten)]
    prefs: Prefs,
}

/// Path of the preferences file, or `None` when no config directory can be
/// resolved (mirrors [`wtm::registry::registry_path`]).
fn prefs_path() -> Option<PathBuf> {
    Some(config::global_config_dir()?.join(PREFS_FILENAME))
}

/// Load preferences, degrading to [`Prefs::default`] when the file is
/// absent, unreadable, corrupt, or written by a schema version newer than
/// this build understands. This never fails: a broken preferences file must
/// not stop the app from opening.
pub fn load() -> Prefs {
    let Some(path) = prefs_path() else {
        return Prefs::default();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Prefs::default();
    };
    match serde_json::from_str::<PrefsFile>(&raw) {
        Ok(file) if file.version <= SCHEMA_VERSION => file.prefs,
        _ => Prefs::default(),
    }
}

/// Persist preferences, creating the config directory when needed. The write
/// goes to a temp file in the same directory and is renamed into place, so a
/// crash mid-write can never truncate the existing file.
pub fn save(prefs: &Prefs) -> Result<(), String> {
    let Some(path) = prefs_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }

    let file = PrefsFile {
        version: SCHEMA_VERSION,
        prefs: prefs.clone(),
    };
    let json = serde_json::to_string_pretty(&file)
        .map_err(|e| format!("could not serialize preferences: {e}"))?;

    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("could not save {}: {e}", path.display()))?;
    Ok(())
}

/// Serializes tests (in this module and elsewhere in the crate — see
/// `crate::app::integration_tests`) that mutate `WTM_CONFIG_DIR`. Env vars
/// are process-global, so two tests racing on the same var under `cargo
/// test`'s default parallelism would flake without this — the same pattern
/// `wtm::config`'s own tests use for the same reason. Declared here rather
/// than nested in `mod tests` below so the integration test module (a
/// sibling of this one, not a descendant) can share the exact same lock
/// instead of racing an unrelated one of its own.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// RAII guard: sets `WTM_CONFIG_DIR` under the lock, restores on drop.
    struct EnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(dir: &std::path::Path) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var("WTM_CONFIG_DIR", dir);
            EnvGuard { _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var("WTM_CONFIG_DIR");
        }
    }

    #[test]
    fn non_default_values_round_trip_too() {
        let prefs = Prefs {
            appearance: Appearance::Dark,
            terminal: Some("iTerm".to_string()),
            editor: Some("open -b dev.zed.Zed".to_string()),
            sidebar_visible: false,
            detail_panel_visible: false,
            window: Some(WindowFrame {
                x: 10.0,
                y: 20.0,
                width: 1200.0,
                height: 800.0,
            }),
            last_repo: Some(PathBuf::from("/tmp/some-repo")),
            reduce_motion: true,
            sort_mode: SortMode::Recent,
            recent_commands: HashMap::from([(
                PathBuf::from("/tmp/some-repo"),
                vec!["cargo test".into()],
            )]),
        };
        let file = PrefsFile {
            version: SCHEMA_VERSION,
            prefs: prefs.clone(),
        };
        let json = serde_json::to_string(&file).unwrap();
        let parsed: PrefsFile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.prefs, prefs);
    }

    #[test]
    fn load_returns_defaults_when_the_file_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(tmp.path());
        assert_eq!(load(), Prefs::default());
    }

    #[test]
    fn load_returns_defaults_when_the_file_is_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(tmp.path());
        std::fs::write(tmp.path().join(PREFS_FILENAME), "{ not json").unwrap();
        assert_eq!(load(), Prefs::default());
    }

    #[test]
    fn load_ignores_a_future_schema_version() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(tmp.path());
        std::fs::write(
            tmp.path().join(PREFS_FILENAME),
            r#"{"version":999,"appearance":"dark","terminal":null,"sidebar_visible":false,"detail_panel_visible":false,"window":null,"last_repo":null,"reduce_motion":true}"#,
        )
        .unwrap();

        // A file from a future wtm-gui is ignored wholesale rather than
        // partially trusted, matching wtm::registry's rule.
        assert_eq!(load(), Prefs::default());
    }

    #[test]
    fn load_of_an_older_file_without_reduce_motion_still_loads_the_rest() {
        // A `gui.json` written before `reduce_motion` existed has no such
        // key at all. `#[serde(default)]` on `Prefs` fills it in with
        // `false` rather than failing to parse the whole file — every other
        // saved value must survive intact.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(tmp.path());
        std::fs::write(
            tmp.path().join(PREFS_FILENAME),
            r#"{"version":1,"appearance":"dark","terminal":"iTerm","sidebar_visible":false,"detail_panel_visible":false,"window":null,"last_repo":null}"#,
        )
        .unwrap();

        let loaded = load();
        assert!(!loaded.reduce_motion, "missing key defaults to false");
        assert_eq!(loaded.appearance, Appearance::Dark);
        assert_eq!(loaded.terminal, Some("iTerm".to_string()));
        assert!(!loaded.sidebar_visible);
        assert!(!loaded.detail_panel_visible);
        assert_eq!(loaded.sort_mode, SortMode::Name);
        assert!(loaded.recent_commands.is_empty());
    }

    #[test]
    fn save_then_load_round_trips_through_the_real_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(tmp.path());

        let prefs = Prefs {
            appearance: Appearance::Light,
            terminal: Some("Alacritty".to_string()),
            editor: Some("code --wait".to_string()),
            sidebar_visible: false,
            detail_panel_visible: true,
            window: Some(WindowFrame {
                x: 0.0,
                y: 0.0,
                width: 1024.0,
                height: 768.0,
            }),
            last_repo: Some(tmp.path().join("repo")),
            reduce_motion: true,
            sort_mode: SortMode::Status,
            recent_commands: HashMap::new(),
        };

        save(&prefs).unwrap();
        assert_eq!(load(), prefs);
        assert!(tmp.path().join(PREFS_FILENAME).exists());
        // The atomic-write temp file never survives a successful save.
        assert!(!tmp.path().join("gui.json.tmp").exists());
    }

    #[test]
    fn load_ignores_an_unknown_top_level_key_from_a_newer_build() {
        // A `gui.json` written by a *newer* wtm-gui that added a field this
        // build doesn't know about yet, but didn't bump SCHEMA_VERSION for
        // it (per the comment on that const). serde ignores the unknown
        // key by default (no `deny_unknown_fields`), so every known field
        // must still come through intact rather than the whole file
        // degrading to defaults.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(tmp.path());
        std::fs::write(
            tmp.path().join(PREFS_FILENAME),
            r#"{"version":1,"appearance":"dark","terminal":"iTerm","sidebar_visible":false,"detail_panel_visible":false,"window":null,"last_repo":null,"reduce_motion":true,"some_future_field":{"nested":true}}"#,
        )
        .unwrap();

        let loaded = load();
        assert_eq!(loaded.appearance, Appearance::Dark);
        assert_eq!(loaded.terminal, Some("iTerm".to_string()));
        assert!(!loaded.sidebar_visible);
        assert!(!loaded.detail_panel_visible);
        assert!(loaded.reduce_motion);
    }

    #[test]
    fn recent_commands_round_trip_per_repo_path() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set(tmp.path());

        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let mut prefs = Prefs::default();
        prefs.recent_commands.insert(
            repo_a.clone(),
            vec!["cargo test".to_string(), "cargo build".to_string()],
        );
        prefs
            .recent_commands
            .insert(repo_b.clone(), vec!["ls".to_string()]);

        save(&prefs).unwrap();
        let loaded = load();
        assert_eq!(
            loaded.recent_commands.get(&repo_a),
            Some(&vec!["cargo test".to_string(), "cargo build".to_string()])
        );
        assert_eq!(
            loaded.recent_commands.get(&repo_b),
            Some(&vec!["ls".to_string()])
        );
    }

    #[test]
    fn save_creates_the_config_directory_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("nested").join("config");
        let _guard = EnvGuard::set(&nested);

        save(&Prefs::default()).unwrap();
        assert!(nested.join(PREFS_FILENAME).exists());
    }
}
