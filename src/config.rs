//! Layered configuration: built-in defaults < global config < repo config <
//! repo-local config, merged field-by-field so a layer that only sets one
//! key never clobbers keys set by an earlier layer.
//!
//! Loading never fails. An entry wtm can't use is skipped and recorded in
//! [`Config::problems`], so one bad line in a shared file can't stop a whole
//! team from listing worktrees. Callers that would do harm with a missing
//! setting ask first: [`Config::require_protected_branches`] before deleting,
//! [`Config::require_creation_settings`] before creating.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::de::{DeTable, DeValue, ValueDeserializer};
use toml::Spanned;

use crate::error::{Error, Result};
use crate::gitfast::index::{load_index_with_hint, IndexLoad};
use crate::repo::RepoContext;

pub(crate) const REPO_CONFIG_FILENAME: &str = ".worktree.toml";
pub(crate) const LOCAL_CONFIG_FILENAME: &str = ".worktree.local.toml";

/// The settings one file (global, repo, or repo-local) contributes. `None`
/// means "inherit from an earlier layer", not "reset to the default".
#[derive(Debug, Clone, Default, PartialEq)]
struct Layer {
    path_template: Option<String>,
    default_base: Option<String>,
    editor: Option<String>,
    update_check: Option<bool>,
    setup_commands: Option<Vec<String>>,
    setup_copy: Option<Vec<CopyEntry>>,
    protected_branches: Option<Vec<String>>,
    auto_hydrate: Option<bool>,
    sweep_js: Option<bool>,
}

/// Who controls a file, which decides what it may set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The user's own file for every repository.
    Global,
    /// `.worktree.toml`: whoever can push to the repository.
    Shared,
    /// `.worktree.local.toml`, written on this machine.
    Local,
    /// `.worktree.local.toml` that git tracks, so it is as shared as
    /// `.worktree.toml` whatever its name says.
    CommittedLocal,
}

impl Scope {
    fn may_run_code(self) -> bool {
        matches!(self, Scope::Global | Scope::Local)
    }
}

/// A config entry wtm skipped, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    file: PathBuf,
    /// 1-based. `None` when the file could not be read at all.
    line: Option<usize>,
    /// Dotted name such as `setup.commands`. `None`: the whole file.
    key: Option<String>,
    cause: Cause,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Cause {
    /// Would run a program, from a file other people control.
    RunsCode {
        committed_local: bool,
    },
    /// Only has a meaning in the global config.
    GlobalOnly,
    /// Holds the names that do work in that place.
    Unknown(&'static str),
    Invalid(String),
}

impl Problem {
    /// Where to look, short enough for a status line: `.worktree.toml line 3`.
    pub fn place(&self) -> String {
        let name = self.file.file_name().unwrap_or_default().to_string_lossy();
        match self.line {
            Some(line) => format!("{name} line {line}"),
            None => name.into_owned(),
        }
    }

    /// Could this entry have held the protected branches? An unknown name
    /// counts: it may be a misspelled `protected_branches`.
    fn may_hide_protected_branches(&self) -> bool {
        match (&self.cause, self.key.as_deref()) {
            (Cause::Unknown(_), _) | (Cause::Invalid(_), None) => true,
            (Cause::Invalid(_), Some(key)) => key == "prune" || key.starts_with("prune."),
            (Cause::RunsCode { .. } | Cause::GlobalOnly, _) => false,
        }
    }

    /// Does this entry leave wtm guessing where a new worktree goes, what it
    /// starts from, or how it is set up?
    fn affects_creation(&self) -> bool {
        match (&self.cause, self.key.as_deref()) {
            (Cause::Invalid(_), None) => true,
            (Cause::Invalid(_), Some(key)) => {
                key == "path_template"
                    || key == "default_base"
                    || key == "setup"
                    || key.starts_with("setup.")
            }
            _ => false,
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.file.display())?;
        if let Some(line) = self.line {
            write!(f, " line {line}")?;
        }
        match &self.key {
            Some(key) => write!(f, ": ignored `{}`: ", printable(key))?,
            None => write!(f, ": ignored the whole file: ")?,
        }
        match &self.cause {
            Cause::RunsCode {
                committed_local: false,
            } => write!(
                f,
                "a shared file can't choose what runs on your machine; move it to {LOCAL_CONFIG_FILENAME} or the global config"
            ),
            Cause::RunsCode {
                committed_local: true,
            } => write!(
                f,
                "this file is committed to git, so it can't choose what runs on your machine; if it is yours, run `git rm --cached {LOCAL_CONFIG_FILENAME}`"
            ),
            Cause::GlobalOnly => write!(f, "it only works in the global config"),
            Cause::Unknown(known) => write!(f, "not a wtm setting; known here: {known}"),
            Cause::Invalid(reason) => write!(f, "{}", printable(reason)),
        }
    }
}

/// Text from a shared file must not reach the terminal with control codes.
fn printable(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// Fully resolved configuration after merging every layer.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Path template for new worktrees. Default `"../{repo}-worktrees/{branch}"`.
    pub path_template: String,
    /// Base ref for new branches / merged detection. `None` means "use HEAD".
    pub default_base: Option<String>,
    /// Editor override. Resolution order at use site: config > $VISUAL > $EDITOR.
    pub editor: Option<String>,
    pub setup: SetupConfig,
    pub prune: PruneConfig,
    /// Run `wtm hydrate` on every worktree wtm creates.
    pub auto_hydrate: bool,
    /// Let `wtm sweep` delete JavaScript caches (`node_modules` and others) too.
    pub sweep_js: bool,
    /// Look for a new wtm version once a day. Global config only.
    pub update_check: bool,
    /// Every entry that was skipped, in the order the files were read.
    pub problems: Vec<Problem>,
}

impl Config {
    /// Errors when a skipped entry may have held `prune.protected_branches`.
    /// Call it before selecting anything to delete by branch.
    pub fn require_protected_branches(&self) -> Result<()> {
        self.require(
            Problem::may_hide_protected_branches,
            "can't tell which branches are protected, so nothing was deleted",
        )
    }

    /// Errors when a skipped entry decides where or how a worktree is made.
    pub fn require_creation_settings(&self) -> Result<()> {
        self.require(
            Problem::affects_creation,
            "can't tell how to create a worktree here, so nothing was created",
        )
    }

    /// The entry that makes [`Self::require_protected_branches`] fail.
    pub fn hides_protected_branches(&self) -> Option<&Problem> {
        self.problems
            .iter()
            .find(|p| p.may_hide_protected_branches())
    }

    fn require(&self, blocks: fn(&Problem) -> bool, outcome: &str) -> Result<()> {
        let blocking: Vec<String> = self
            .problems
            .iter()
            .filter(|p| blocks(p))
            .map(|p| format!("\n  {p}"))
            .collect();
        if blocking.is_empty() {
            return Ok(());
        }
        Err(Error::Config(format!(
            "{outcome}. Fix this first:{}",
            blocking.concat()
        )))
    }
}

/// Post-create automation configuration.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetupConfig {
    pub commands: Vec<String>,
    pub copy: Vec<CopyEntry>,
}

/// A single file/directory to copy or symlink into every new worktree.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct CopyEntry {
    pub path: String,
    #[serde(default)]
    pub mode: CopyMode,
}

/// How a [`CopyEntry`] is materialized in the new worktree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CopyMode {
    #[default]
    Copy,
    Symlink,
}

/// `wtm prune` safety configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct PruneConfig {
    pub protected_branches: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            path_template: "../{repo}-worktrees/{branch}".to_string(),
            default_base: None,
            editor: None,
            setup: SetupConfig::default(),
            prune: PruneConfig::default(),
            auto_hydrate: false,
            sweep_js: false,
            update_check: true,
            problems: Vec::new(),
        }
    }
}

impl Default for PruneConfig {
    fn default() -> Self {
        PruneConfig {
            protected_branches: vec![
                "main".to_string(),
                "master".to_string(),
                "develop".to_string(),
            ],
        }
    }
}

/// Layered load: built-in defaults < global config
/// (`$WTM_CONFIG_DIR`/config.toml, falling back to
/// `$XDG_CONFIG_HOME/wtm/config.toml`, falling back to
/// `~/.config/wtm/config.toml`) < `<main_root>/.worktree.toml` <
/// `<main_root>/.worktree.local.toml`. Later layers override earlier ones
/// field-by-field; missing files are silently skipped, and anything unusable
/// ends up in [`Config::problems`].
///
/// A `.worktree.local.toml` is also added to `.git/info/exclude`, so git
/// never offers to commit it.
pub fn load(ctx: &RepoContext) -> Config {
    let local_path = ctx.main_root.join(LOCAL_CONFIG_FILENAME);
    let mut local_scope = Scope::Local;
    if local_path.symlink_metadata().is_ok() {
        let _ = exclude_local_config(ctx);
        if local_config_is_committed(ctx) {
            local_scope = Scope::CommittedLocal;
        }
    }

    let mut cfg = load_global();
    cfg.read_file(&ctx.main_root.join(REPO_CONFIG_FILENAME), Scope::Shared);
    cfg.read_file(&local_path, local_scope);
    cfg
}

/// [`load`] for a repository whose `.worktree.toml` and
/// `.worktree.local.toml` contents were read elsewhere, such as on a remote
/// host. `repo_root` only names the files in [`Config::problems`]. Neither
/// file may set anything that runs code.
pub fn load_with_repo_files(repo_root: &Path, repo: Option<&str>, local: Option<&str>) -> Config {
    let mut cfg = load_global();
    if let Some(contents) = repo {
        cfg.read_text(
            contents,
            &repo_root.join(REPO_CONFIG_FILENAME),
            Scope::Shared,
        );
    }
    if let Some(contents) = local {
        cfg.read_text(
            contents,
            &repo_root.join(LOCAL_CONFIG_FILENAME),
            Scope::CommittedLocal,
        );
    }
    cfg
}

/// Built-in defaults merged with the global config file only, for callers
/// with no local repository (such as remote hosts).
pub fn load_global() -> Config {
    let mut cfg = Config::default();
    if let Some(path) = global_config_path() {
        cfg.read_file(&path, Scope::Global);
        // An unreadable file may say `update_check = false`.
        if cfg
            .problems
            .iter()
            .any(|p| p.key.as_deref().is_none_or(|key| key == "update_check"))
        {
            cfg.update_check = false;
        }
    }
    cfg
}

impl Config {
    fn read_file(&mut self, path: &Path, scope: Scope) {
        match std::fs::read_to_string(path) {
            Ok(contents) => self.read_text(&contents, path, scope),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => self.problems.push(Problem {
                file: path.to_path_buf(),
                line: None,
                key: None,
                cause: Cause::Invalid(e.to_string()),
            }),
        }
    }

    fn read_text(&mut self, contents: &str, path: &Path, scope: Scope) {
        let first = self.problems.len();
        let mut reader = LayerReader {
            contents,
            path,
            scope,
            problems: &mut self.problems,
        };
        let layer = reader.read();
        // The parsed table is sorted by name; people read from the top.
        self.problems[first..].sort_by_key(|p| p.line);
        self.merge(layer);
    }

    /// Merge a parsed file layer over `self`, field-by-field.
    /// `setup.commands`, `setup.copy`, and `prune.protected_branches` REPLACE
    /// the earlier value when present (they never append).
    fn merge(&mut self, layer: Layer) {
        fn set<T>(target: &mut T, value: Option<T>) {
            if let Some(value) = value {
                *target = value;
            }
        }
        set(&mut self.path_template, layer.path_template);
        set(&mut self.update_check, layer.update_check);
        set(&mut self.auto_hydrate, layer.auto_hydrate);
        set(&mut self.sweep_js, layer.sweep_js);
        set(&mut self.setup.commands, layer.setup_commands);
        set(&mut self.setup.copy, layer.setup_copy);
        set(&mut self.prune.protected_branches, layer.protected_branches);
        self.default_base = layer.default_base.or(self.default_base.take());
        self.editor = layer.editor.or(self.editor.take());
    }
}

/// Reads one file key by key, so a bad entry costs that entry only.
struct LayerReader<'a> {
    contents: &'a str,
    path: &'a Path,
    scope: Scope,
    problems: &'a mut Vec<Problem>,
}

impl<'a> LayerReader<'a> {
    fn read(&mut self) -> Layer {
        let mut layer = Layer::default();
        let table = match DeTable::parse(self.contents) {
            Ok(table) => table.into_inner(),
            Err(e) => {
                let at = e.span().map(|span| span.start);
                self.report(None, at, Cause::Invalid(e.message().to_string()));
                return layer;
            }
        };
        for (key, value) in table {
            let at = key.span().start;
            match key.get_ref().as_ref() {
                "path_template" => layer.path_template = self.value("path_template", at, value),
                "default_base" => layer.default_base = self.value("default_base", at, value),
                "editor" => layer.editor = self.code("editor", at, value),
                "auto_hydrate" => layer.auto_hydrate = self.value("auto_hydrate", at, value),
                "update_check" if self.scope == Scope::Global => {
                    layer.update_check = self.value("update_check", at, value);
                }
                "update_check" => self.report(Some("update_check"), Some(at), Cause::GlobalOnly),
                "setup" => {
                    for (key, value) in self.table("setup", at, value) {
                        let at = key.span().start;
                        match key.get_ref().as_ref() {
                            "commands" => {
                                layer.setup_commands = self.code("setup.commands", at, value);
                            }
                            "copy" => layer.setup_copy = self.value("setup.copy", at, value),
                            other => self.unknown(&format!("setup.{other}"), at, "commands, copy"),
                        }
                    }
                }
                "prune" => {
                    for (key, value) in self.table("prune", at, value) {
                        let at = key.span().start;
                        match key.get_ref().as_ref() {
                            "protected_branches" => {
                                layer.protected_branches =
                                    self.value("prune.protected_branches", at, value);
                            }
                            other => {
                                self.unknown(&format!("prune.{other}"), at, "protected_branches")
                            }
                        }
                    }
                }
                "sweep" => {
                    for (key, value) in self.table("sweep", at, value) {
                        let at = key.span().start;
                        match key.get_ref().as_ref() {
                            "js" => layer.sweep_js = self.value("sweep.js", at, value),
                            other => self.unknown(&format!("sweep.{other}"), at, "js"),
                        }
                    }
                }
                other => self.unknown(
                    other,
                    at,
                    "path_template, default_base, editor, auto_hydrate, update_check, [setup], [prune], [sweep]",
                ),
            }
        }
        layer
    }

    fn value<T: DeserializeOwned>(
        &mut self,
        key: &str,
        at: usize,
        value: Spanned<DeValue<'a>>,
    ) -> Option<T> {
        match T::deserialize(ValueDeserializer::from(value)) {
            Ok(value) => Some(value),
            Err(e) => {
                let at = e.span().map_or(at, |span| span.start);
                self.report(Some(key), Some(at), Cause::Invalid(e.message().to_string()));
                None
            }
        }
    }

    /// [`Self::value`] for a setting that wtm runs as a program.
    fn code<T: DeserializeOwned>(
        &mut self,
        key: &str,
        at: usize,
        value: Spanned<DeValue<'a>>,
    ) -> Option<T> {
        if self.scope.may_run_code() {
            return self.value(key, at, value);
        }
        let committed_local = self.scope == Scope::CommittedLocal;
        self.report(Some(key), Some(at), Cause::RunsCode { committed_local });
        None
    }

    fn table(&mut self, key: &str, at: usize, value: Spanned<DeValue<'a>>) -> DeTable<'a> {
        match value.into_inner() {
            DeValue::Table(table) => table,
            _ => {
                let reason = format!("expected a [{key}] section");
                self.report(Some(key), Some(at), Cause::Invalid(reason));
                DeTable::new()
            }
        }
    }

    fn unknown(&mut self, key: &str, at: usize, known: &'static str) {
        self.report(Some(key), Some(at), Cause::Unknown(known));
    }

    fn report(&mut self, key: Option<&str>, at: Option<usize>, cause: Cause) {
        let line = at.map(|at| {
            let before = &self.contents.as_bytes()[..at.min(self.contents.len())];
            before.iter().filter(|b| **b == b'\n').count() + 1
        });
        self.problems.push(Problem {
            file: self.path.to_path_buf(),
            line,
            key: key.map(str::to_string),
            cause,
        });
    }
}

/// Does git track `.worktree.local.toml` in the main worktree? Someone who
/// can push could otherwise commit one and run commands on every machine that
/// uses the repository. Letter case is ignored, because the file system may
/// ignore it too. An index that can't be read counts as "yes".
fn local_config_is_committed(ctx: &RepoContext) -> bool {
    match load_index_with_hint(&ctx.git_dir.join("index"), None) {
        IndexLoad::Missing => false,
        IndexLoad::Parsed(index) => index.entries.iter().any(|e| names_local_config(&e.path)),
        // libgit2 can't read every index git writes (a split one, for one).
        IndexLoad::Fallback => ctx
            .open_main()
            .and_then(|repo| Ok(repo.index()?.iter().any(|e| names_local_config(&e.path))))
            .or_else(|_| {
                tracked_dotfiles(ctx).map(|names| names.iter().any(|n| names_local_config(n)))
            })
            .unwrap_or(true),
    }
}

/// Would the file system open `.worktree.local.toml` for this tracked path?
/// Letter case is ignored, and so are the characters HFS+ ignores in a name.
fn names_local_config(path: &[u8]) -> bool {
    let hfs_ignores = |c: char| matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    String::from_utf8_lossy(path)
        .to_lowercase()
        .replace(hfs_ignores, "")
        == LOCAL_CONFIG_FILENAME
}

/// Every tracked path in the main worktree's top folder that starts with a
/// dot, as git itself lists them.
fn tracked_dotfiles(ctx: &RepoContext) -> Result<Vec<Vec<u8>>> {
    let listed = crate::gitcmd::run_capture(
        &ctx.main_root,
        &["ls-files", "-z", "--cached", "--", ":(top,glob).*"],
    )?;
    if !listed.status.success() {
        return Err(Error::Config("git ls-files failed".to_string()));
    }
    Ok(listed
        .stdout
        .split(|b| *b == 0)
        .map(<[u8]>::to_vec)
        .collect())
}

/// List `.worktree.local.toml` in the repository's own `info/exclude`, which
/// is never committed and covers every linked worktree. Does nothing when the
/// line is already there.
pub fn exclude_local_config(ctx: &RepoContext) -> Result<()> {
    let path = ctx.git_dir.join("info").join("exclude");
    // A rename would replace a symlinked file instead of writing through it.
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let mut contents = match std::fs::read(&path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let listed = contents.split(|b| *b == b'\n').any(|line| {
        let line = line.trim_ascii_end();
        line.strip_prefix(b"/").unwrap_or(line) == LOCAL_CONFIG_FILENAME.as_bytes()
    });
    if listed {
        return Ok(());
    }
    if !contents.is_empty() && !contents.ends_with(b"\n") {
        contents.push(b'\n');
    }
    contents.extend_from_slice(format!("/{LOCAL_CONFIG_FILENAME}\n").as_bytes());

    // Replace the file in one step: two wtm processes doing this at once both
    // write the same bytes, so the line can't end up in it twice.
    let dir = path.parent().unwrap_or(&ctx.git_dir);
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("exclude.wtm-{}", std::process::id()));
    let written = std::fs::write(&tmp, &contents)
        .and_then(|()| match std::fs::metadata(&path) {
            Ok(meta) => std::fs::set_permissions(&tmp, meta.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// Directory holding wtm's user-level state, honoring the `$WTM_CONFIG_DIR`
/// override, falling back to `$XDG_CONFIG_HOME/wtm`, falling back to
/// `~/.config/wtm`. `None` only when no override is set and the home
/// directory cannot be resolved.
///
/// `config.toml` lives here, and so does the GUI's repository registry
/// (see [`crate::registry`]).
pub fn global_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("WTM_CONFIG_DIR") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("wtm"));
        }
    }
    let base_dirs = directories::BaseDirs::new()?;
    Some(base_dirs.home_dir().join(".config").join("wtm"))
}

/// Path of the global config file, honoring the `$WTM_CONFIG_DIR` override
/// (`$WTM_CONFIG_DIR/config.toml`), falling back to
/// `$XDG_CONFIG_HOME/wtm/config.toml`, falling back to
/// `~/.config/wtm/config.toml`. `None` only when no override is set and the
/// home directory cannot be resolved.
pub fn global_config_path() -> Option<PathBuf> {
    Some(global_config_dir()?.join("config.toml"))
}

/// Write a fully commented sample `.worktree.toml` at `repo_root`. Errors if
/// the file already exists. Returns the path written.
pub fn scaffold_repo_config(repo_root: &Path) -> Result<PathBuf> {
    let path = repo_root.join(REPO_CONFIG_FILENAME);
    if path.exists() {
        return Err(Error::Config(format!("{} already exists", path.display())));
    }
    std::fs::write(&path, SAMPLE_CONFIG)?;
    Ok(path)
}

const SAMPLE_CONFIG: &str = r#"# wtm repository configuration.
#
# Uncomment and edit the settings you want to override. Any key left out
# falls back to the global config (~/.config/wtm/config.toml) or wtm's
# built-in defaults. Keep `.worktree.toml` in version control for
# team-shared settings; use `.worktree.local.toml` for machine-local
# overrides — it takes precedence over this file, and wtm keeps it out of git
# by listing it in .git/info/exclude.

# Template used to compute the filesystem path of a NEW worktree.
# Placeholders: {repo} {branch} {slug} {home} {repo_dir}
# path_template = "../{repo}-worktrees/{branch}"

# Base ref used when creating new branches and when computing "merged"
# status, e.g. "origin/main". When unset, wtm tries origin/HEAD,
# origin/main, origin/master, then HEAD. It does not fetch.
# default_base = "origin/main"

# Run `wtm hydrate` on every worktree wtm creates: reuse the main worktree's
# Dart package config and compiled caches when pubspec.lock is the same.
# auto_hydrate = true

# Executable values are intentionally excluded from shared repository config.
# Put `editor` and [setup].commands in `.worktree.local.toml` or the global
# config instead.

# Files/directories copied (or symlinked) from the main worktree into every
# new worktree, e.g. untracked local env files. Existing destination files
# are never overwritten.
# [[setup.copy]]
# path = ".env"
# mode = "copy" # or "symlink"; default "copy"

# [prune]
# Branches `wtm prune` will never touch, even with --merged/--gone.
# protected_branches = ["main", "master", "develop"]

# [sweep]
# Let `wtm sweep` delete node_modules, .turbo and .next as well.
# js = true
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};
    use std::ffi::OsStr;
    use std::sync::Mutex;

    /// Serializes tests that mutate `WTM_CONFIG_DIR` so they don't race.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// RAII guard: takes `ENV_LOCK` and sets one or more env vars, restoring
    /// their previous values (or removing them) on drop.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
            Self::set_many(&[(key, value.as_ref())])
        }

        fn set2(
            key1: &'static str,
            value1: impl AsRef<OsStr>,
            key2: &'static str,
            value2: impl AsRef<OsStr>,
        ) -> Self {
            Self::set_many(&[(key1, value1.as_ref()), (key2, value2.as_ref())])
        }

        fn set_many(vars: &[(&'static str, &OsStr)]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = vars
                .iter()
                .map(|(key, value)| {
                    let previous = std::env::var_os(key);
                    std::env::set_var(key, value);
                    (*key, previous)
                })
                .collect();
            EnvGuard { saved, _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, previous) in &self.saved {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn no_global_config() -> (tempfile::TempDir, EnvGuard) {
        let dir = tempfile::tempdir().unwrap();
        let guard = EnvGuard::set("WTM_CONFIG_DIR", dir.path());
        (dir, guard)
    }

    fn global_config(contents: &str) -> (tempfile::TempDir, EnvGuard) {
        let (dir, guard) = no_global_config();
        std::fs::write(dir.path().join("config.toml"), contents).unwrap();
        (dir, guard)
    }

    fn repo() -> (tempfile::TempDir, RepoContext) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("app");
        init_repo(&root);
        let ctx = crate::repo::discover(Some(&root)).unwrap();
        (tmp, ctx)
    }

    fn write(ctx: &RepoContext, name: &str, contents: &str) {
        std::fs::write(ctx.main_root.join(name), contents).unwrap();
    }

    fn shared(contents: &str) -> Config {
        load_with_repo_files(Path::new("/srv/app"), Some(contents), None)
    }

    fn problems(cfg: &Config) -> Vec<String> {
        cfg.problems.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn default_config_matches_spec() {
        let cfg = Config::default();
        assert_eq!(cfg.path_template, "../{repo}-worktrees/{branch}");
        assert_eq!(
            cfg.prune.protected_branches,
            ["main", "master", "develop"].map(String::from)
        );
        assert!(cfg.update_check);
    }

    #[test]
    fn every_setting_is_read_from_a_trusted_file() {
        let (_dir, _guard) = global_config(
            r#"
path_template = "../x/{branch}"
default_base  = "origin/main"
editor        = "cursor"
update_check  = false
auto_hydrate  = true
[setup]
commands = ["mise install", "npm install"]
[[setup.copy]]
path = ".env"
[prune]
protected_branches = ["main", "release"]
[sweep]
js = true
"#,
        );
        let cfg = load_global();
        assert_eq!(problems(&cfg), [""; 0]);
        assert!(cfg.sweep_js);
        assert_eq!(cfg.path_template, "../x/{branch}");
        assert_eq!(cfg.default_base.as_deref(), Some("origin/main"));
        assert_eq!(cfg.editor.as_deref(), Some("cursor"));
        assert!(!cfg.update_check);
        assert!(cfg.auto_hydrate);
        assert_eq!(cfg.setup.commands, ["mise install", "npm install"]);
        assert_eq!(
            cfg.setup.copy,
            [CopyEntry {
                path: ".env".to_string(),
                mode: CopyMode::Copy
            }]
        );
        assert_eq!(cfg.prune.protected_branches, ["main", "release"]);
    }

    #[test]
    fn later_layers_override_field_by_field_and_replace_lists() {
        let (_dir, _guard) = global_config(
            "editor = \"nano\"\n[setup]\ncommands = [\"from-global\"]\n[prune]\nprotected_branches = [\"main\"]\n",
        );
        let (_tmp, ctx) = repo();
        write(
            &ctx,
            REPO_CONFIG_FILENAME,
            "path_template = \"repo/{branch}\"\n[prune]\nprotected_branches = [\"trunk\"]\n",
        );
        write(
            &ctx,
            LOCAL_CONFIG_FILENAME,
            "editor = \"vim\"\n[setup]\ncommands = [\"from-local\"]\n",
        );

        let cfg = load(&ctx);
        assert_eq!(problems(&cfg), [""; 0]);
        assert_eq!(cfg.editor.as_deref(), Some("vim"));
        assert_eq!(cfg.path_template, "repo/{branch}");
        assert_eq!(cfg.setup.commands, ["from-local"]);
        assert_eq!(cfg.prune.protected_branches, ["trunk"]);
    }

    #[test]
    fn missing_files_leave_the_defaults() {
        let (_dir, _guard) = no_global_config();
        let (_tmp, ctx) = repo();
        assert_eq!(load(&ctx), Config::default());
    }

    #[test]
    fn a_bad_entry_costs_only_itself_and_names_its_line() {
        let (_dir, _guard) = no_global_config();
        let cfg = shared(
            "path_templat = \"x\"\ndefault_base = 7\n\n[prune]\nprotected_branches = [\"trunk\"]\n",
        );
        assert_eq!(cfg.prune.protected_branches, ["trunk"]);
        assert_eq!(cfg.default_base, None);
        let problems = problems(&cfg);
        assert_eq!(problems.len(), 2, "{problems:?}");
        let file = Path::new("/srv/app").join(REPO_CONFIG_FILENAME);
        assert!(
            problems[0].starts_with(&format!(
                "{} line 1: ignored `path_templat`",
                file.display()
            )),
            "{problems:?}"
        );
        assert!(problems[0].contains("path_template"), "{problems:?}");
        assert!(
            problems[1].contains("line 2: ignored `default_base`"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_syntax_error_drops_that_file_only() {
        let (_dir, _guard) = global_config("default_base = \"origin/main\"\n");
        let cfg = shared("path_template = \"x\"\nnot toml [[[\n");
        assert_eq!(cfg.default_base.as_deref(), Some("origin/main"));
        assert_eq!(cfg.path_template, Config::default().path_template);
        assert!(
            problems(&cfg)[0].contains("line 2: ignored the whole file"),
            "{:?}",
            problems(&cfg)
        );
        assert!(cfg.require_protected_branches().is_err());
        assert!(cfg.require_creation_settings().is_err());
    }

    #[test]
    fn a_file_that_is_not_text_is_a_problem_not_a_failure() {
        let (_dir, _guard) = no_global_config();
        let (_tmp, ctx) = repo();
        std::fs::write(ctx.main_root.join(REPO_CONFIG_FILENAME), [0xff, 0xfe]).unwrap();
        let cfg = load(&ctx);
        assert_eq!(cfg.problems.len(), 1);
        assert!(cfg.require_protected_branches().is_err());
    }

    #[test]
    fn deleting_stops_whenever_the_protected_list_may_be_lost() {
        let (_dir, _guard) = no_global_config();
        for contents in [
            "prune = 3",
            "[prune]\nprotected_branches = \"main\"",
            "[prune]\nprotected_branches = [\"main\", 3]",
            "[prune]\nprotected_branch = [\"release\"]",
            "[prun]\nprotected_branches = [\"release\"]",
            "protected_branches = [\"release\"]",
            "[setup]\nprotected_branches = [\"release\"]",
            "[prune\nprotected_branches = [\"release\"]",
        ] {
            let cfg = shared(contents);
            let error = cfg.require_protected_branches().unwrap_err().to_string();
            assert!(error.contains(REPO_CONFIG_FILENAME), "{contents}: {error}");
        }
        for contents in [
            "",
            "editor = \"vim\"",
            "path_template = 3",
            "update_check = false",
            "[setup]\ncommands = [\"x\"]\ncopy = 3",
            "[prune]\nprotected_branches = []",
        ] {
            shared(contents)
                .require_protected_branches()
                .unwrap_or_else(|e| panic!("{contents}: {e}"));
        }
    }

    #[test]
    fn creating_stops_only_for_settings_it_uses() {
        let (_dir, _guard) = no_global_config();
        for contents in [
            "path_template = 3",
            "default_base = []",
            "setup = 1",
            "[setup]\ncopy = [{ path = 3 }]",
        ] {
            assert!(
                shared(contents).require_creation_settings().is_err(),
                "{contents}"
            );
        }
        for contents in [
            "editor = \"vim\"",
            "[setup]\ncommands = [\"x\"]",
            "colour = \"red\"",
            "[prune]\nprotected_branches = 3",
        ] {
            shared(contents)
                .require_creation_settings()
                .unwrap_or_else(|e| panic!("{contents}: {e}"));
        }
    }

    #[test]
    fn a_shared_file_can_never_set_what_runs() {
        let (_dir, _guard) = global_config("editor = \"nano\"\n[setup]\ncommands = [\"mine\"]\n");
        for contents in [
            "editor = \"evil\"\n[setup]\ncommands = [\"evil\"]\n",
            "editor = \"evil\"\nsetup.commands = [\"evil\"]\n",
            "\"editor\" = \"evil\"\nsetup = { \"commands\" = [\"evil\"] }\n",
            "\"\\u0065ditor\" = \"evil\"\n[setup]\n\"\\u0063ommands\" = [\"evil\"]\n",
        ] {
            for cfg in [
                shared(contents),
                load_with_repo_files(Path::new("/srv/app"), None, Some(contents)),
            ] {
                assert_eq!(cfg.editor.as_deref(), Some("nano"), "{contents}");
                assert_eq!(cfg.setup.commands, ["mine"], "{contents}");
                assert_eq!(cfg.problems.len(), 2, "{contents}");
            }
        }
        let told = problems(&shared("editor = \"evil\"\n"));
        assert!(told[0].contains(LOCAL_CONFIG_FILENAME), "{told:?}");
    }

    #[test]
    fn a_committed_local_config_can_not_set_what_runs() {
        let (_dir, _guard) = no_global_config();
        let (_tmp, ctx) = repo();
        let contents =
            "default_base = \"trunk\"\neditor = \"evil\"\n[setup]\ncommands = [\"evil\"]\n";
        write(&ctx, LOCAL_CONFIG_FILENAME, contents);
        assert_eq!(load(&ctx).setup.commands, ["evil"]);

        git(&ctx.main_root, &["add", "-f", LOCAL_CONFIG_FILENAME]);
        let cfg = load(&ctx);
        assert_eq!(cfg.editor, None);
        assert!(cfg.setup.commands.is_empty());
        assert_eq!(cfg.default_base.as_deref(), Some("trunk"));
        assert!(
            problems(&cfg)[0].contains("git rm --cached"),
            "{:?}",
            problems(&cfg)
        );

        git(
            &ctx.main_root,
            &["rm", "-q", "--cached", LOCAL_CONFIG_FILENAME],
        );
        assert_eq!(load(&ctx).setup.commands, ["evil"]);
    }

    #[test]
    fn a_committed_local_config_is_recognized_in_any_letter_case_and_index_form() {
        let (_dir, _guard) = no_global_config();
        let (_tmp, ctx) = repo();
        write(&ctx, "blob", "x");
        let blob = git(&ctx.main_root, &["hash-object", "-w", "blob"]);
        for name in [
            ".WorkTree.Local.TOML",
            ".wor\u{212a}tree.local.toml",
            ".worktree\u{200c}.local.toml\u{feff}",
        ] {
            let entry = format!("100644,{blob},{name}");
            git(
                &ctx.main_root,
                &["update-index", "--add", "--cacheinfo", &entry],
            );
            assert!(local_config_is_committed(&ctx), "{name}");
            // Flags the native index reader hands over to libgit2.
            git(&ctx.main_root, &["update-index", "--skip-worktree", name]);
            assert!(local_config_is_committed(&ctx), "{name} skip-worktree");
            git(&ctx.main_root, &["update-index", "--force-remove", name]);
            assert!(!local_config_is_committed(&ctx), "{name} removed");
        }

        std::fs::write(ctx.git_dir.join("index"), "garbage").unwrap();
        assert!(local_config_is_committed(&ctx), "unreadable index");
    }

    #[test]
    fn a_split_index_still_tells_whether_the_local_config_is_committed() {
        let (_tmp, ctx) = repo();
        write(&ctx, LOCAL_CONFIG_FILENAME, "");
        git(&ctx.main_root, &["add", "-f", LOCAL_CONFIG_FILENAME]);
        git(&ctx.main_root, &["commit", "-q", "-m", "local"]);
        git(&ctx.main_root, &["update-index", "--split-index"]);
        assert!(local_config_is_committed(&ctx), "tracked");

        git(
            &ctx.main_root,
            &["rm", "-q", "--cached", LOCAL_CONFIG_FILENAME],
        );
        assert!(!local_config_is_committed(&ctx), "your own file");
    }

    #[test]
    fn update_check_is_global_only_and_off_when_unreadable() {
        {
            let (_dir, _guard) = no_global_config();
            let cfg = shared("update_check = false\n");
            assert!(cfg.update_check);
            assert!(problems(&cfg)[0].contains("global config"));
        }
        for contents in ["update_check = \"no\"\n", "update_check = false\n[[["] {
            let (_dir, _guard) = global_config(contents);
            assert!(!load_global().update_check, "{contents}");
        }
    }

    #[test]
    fn problems_never_carry_control_codes() {
        let (_dir, _guard) = no_global_config();
        let cfg =
            shared("\"a\\u001b[31m\" = 1\n[[setup.copy]]\npath = \"x\"\nmode = \"\\u001b[2J\"\n");
        assert_eq!(cfg.problems.len(), 2);
        for problem in problems(&cfg) {
            assert!(!problem.contains(char::is_control), "{problem:?}");
        }
    }

    #[test]
    fn a_local_config_is_excluded_from_git_once() {
        let (_dir, _guard) = no_global_config();
        let (tmp, ctx) = repo();
        let exclude = ctx.git_dir.join("info").join("exclude");
        std::fs::write(&exclude, "*.log").unwrap();
        write(&ctx, LOCAL_CONFIG_FILENAME, "editor = \"vim\"\n");

        let linked = tmp.path().join("linked");
        git(
            &ctx.main_root,
            &["worktree", "add", "-q", linked.to_str().unwrap()],
        );
        load(&crate::repo::discover(Some(&linked)).unwrap());
        load(&ctx);
        exclude_local_config(&ctx).unwrap();

        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            "*.log\n/.worktree.local.toml\n"
        );
        assert_eq!(git(&ctx.main_root, &["status", "--porcelain"]), "");
        std::fs::write(linked.join(LOCAL_CONFIG_FILENAME), "").unwrap();
        assert_eq!(git(&linked, &["status", "--porcelain"]), "");
    }

    #[test]
    fn an_existing_exclude_line_is_kept_as_it_is() {
        let (_tmp, ctx) = repo();
        let exclude = ctx.git_dir.join("info").join("exclude");
        for contents in [".worktree.local.toml", "a\r\n/.worktree.local.toml\r\n"] {
            std::fs::write(&exclude, contents).unwrap();
            exclude_local_config(&ctx).unwrap();
            assert_eq!(std::fs::read_to_string(&exclude).unwrap(), contents);
        }
        std::fs::remove_dir_all(ctx.git_dir.join("info")).unwrap();
        exclude_local_config(&ctx).unwrap();
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            "/.worktree.local.toml\n"
        );
    }

    #[test]
    fn a_repository_without_a_local_config_is_not_written_to() {
        let (_dir, _guard) = no_global_config();
        let (_tmp, ctx) = repo();
        let exclude = ctx.git_dir.join("info").join("exclude");
        let before = std::fs::read(&exclude).ok();
        load(&ctx);
        assert_eq!(std::fs::read(&exclude).ok(), before);
    }

    #[test]
    fn global_config_path_honors_wtm_config_dir_override() {
        let (dir, _guard) = no_global_config();
        assert_eq!(
            global_config_path().unwrap(),
            dir.path().join("config.toml")
        );
    }

    #[test]
    fn empty_wtm_config_dir_falls_back_to_xdg_config_home() {
        let xdg = tempfile::tempdir().unwrap();
        let _guard = EnvGuard::set2("WTM_CONFIG_DIR", "", "XDG_CONFIG_HOME", xdg.path());

        assert_eq!(
            global_config_path().unwrap(),
            xdg.path().join("wtm").join("config.toml")
        );
    }

    #[test]
    fn scaffold_repo_config_writes_a_file_with_nothing_set() {
        let (_dir, _guard) = no_global_config();
        let repo_root = tempfile::tempdir().unwrap();
        let path = scaffold_repo_config(repo_root.path()).unwrap();
        assert_eq!(path, repo_root.path().join(REPO_CONFIG_FILENAME));

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(shared(&contents), Config::default());
    }

    /// A key below a `[section]` belongs to it, so the order matters.
    #[test]
    fn every_setting_in_the_sample_works_when_uncommented() {
        let (_dir, _guard) = no_global_config();
        let is_setting = |line: &str| {
            let key = line.split(" = ").next().unwrap_or(line);
            line.starts_with('[')
                || (key != line && key.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        };
        let uncommented: String = SAMPLE_CONFIG
            .lines()
            .filter_map(|line| line.strip_prefix("# ").filter(|line| is_setting(line)))
            .flat_map(|line| [line, "\n"])
            .collect();
        let cfg = shared(&uncommented);
        assert_eq!(problems(&cfg), [""; 0], "{uncommented}");
        assert!(cfg.auto_hydrate && cfg.sweep_js, "{uncommented}");
        assert_eq!(cfg.setup.copy.len(), 1);
        assert_eq!(cfg.default_base.as_deref(), Some("origin/main"));
    }

    #[test]
    fn scaffold_repo_config_errors_if_exists() {
        let repo_root = tempfile::tempdir().unwrap();
        scaffold_repo_config(repo_root.path()).unwrap();
        let err = scaffold_repo_config(repo_root.path()).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
    }
}
