//! Single-pass parser for `<git_dir>/config` covering branch upstream
//! tracking, remote fetch refspecs, and repository format extensions.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::cache::{get_or_load_status_config, repo_config_cache, FileStamp, StatusConfigStamp};

/// Upstream tracking configuration for a single local branch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BranchTracking {
    pub(crate) remote: Option<String>,
    pub(crate) merge: Option<String>,
}

/// Outcome of mapping a branch's tracking config to its upstream refname.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpstreamConfig {
    /// No `branch.<name>.merge` configured.
    None,
    /// Configured upstream refname (e.g. `refs/remotes/origin/main` or
    /// `refs/heads/main` for local tracking).
    Ref(String),
    /// `branch.<name>.merge` is configured, but no remote/fetch refspec maps
    /// it to a local ref (upstream is gone).
    Unmapped,
}

/// Status-relevant Git configuration resolved across system/global/repo layers.
#[derive(Debug, Clone)]
pub(crate) struct StatusConfig {
    pub(crate) filemode: bool,
    pub(crate) symlinks: bool,
    pub(crate) ignorecase: bool,
    pub(crate) precomposeunicode: bool,
    pub(crate) sparse_checkout: bool,
    pub(crate) has_text_conv: bool,
    pub(crate) excludes_file: Option<PathBuf>,
    pub(crate) attributes_file: Option<PathBuf>,
}

impl Default for StatusConfig {
    fn default() -> Self {
        Self {
            filemode: true,
            symlinks: true,
            ignorecase: false,
            precomposeunicode: cfg!(target_os = "macos"),
            sparse_checkout: false,
            has_text_conv: false,
            excludes_file: None,
            attributes_file: None,
        }
    }
}

/// Subset of `<git_dir>/config` needed for fast worktree listing and status.
#[derive(Debug, Default)]
pub(crate) struct RepoConfig {
    pub(crate) has_includes: bool,
    pub(crate) worktree_config: bool,
    pub(crate) is_reftable: bool,
    pub(crate) is_sha256: bool,
    pub(crate) hooks_path: Option<String>,
    pub(crate) worktree_prune_expire: Option<String>,
    pub(crate) branches: HashMap<String, BranchTracking>,
    pub(crate) remote_fetches: HashMap<String, Vec<String>>,
    raw_status: RawStatusSettings,
}

#[derive(Debug, Default, Clone)]
struct RawStatusSettings {
    filemode: Option<bool>,
    symlinks: Option<bool>,
    ignorecase: Option<bool>,
    precomposeunicode: Option<bool>,
    sparse_checkout: Option<bool>,
    autocrlf: Option<String>,
    excludes_file: Option<String>,
    attributes_file: Option<String>,
}

impl RawStatusSettings {
    fn overlay(&mut self, higher: &Self) {
        if let Some(v) = higher.filemode {
            self.filemode = Some(v);
        }
        if let Some(v) = higher.symlinks {
            self.symlinks = Some(v);
        }
        if let Some(v) = higher.ignorecase {
            self.ignorecase = Some(v);
        }
        if let Some(v) = higher.precomposeunicode {
            self.precomposeunicode = Some(v);
        }
        if let Some(v) = higher.sparse_checkout {
            self.sparse_checkout = Some(v);
        }
        if let Some(v) = &higher.autocrlf {
            self.autocrlf = Some(v.clone());
        }
        if let Some(v) = &higher.excludes_file {
            self.excludes_file = Some(v.clone());
        }
        if let Some(v) = &higher.attributes_file {
            self.attributes_file = Some(v.clone());
        }
    }

    fn into_status_config(self) -> StatusConfig {
        let mut cfg = StatusConfig::default();
        if let Some(v) = self.filemode {
            cfg.filemode = v;
        }
        if let Some(v) = self.symlinks {
            cfg.symlinks = v;
        }
        if let Some(v) = self.ignorecase {
            cfg.ignorecase = v;
        }
        if let Some(v) = self.precomposeunicode {
            cfg.precomposeunicode = v;
        }
        if let Some(v) = self.sparse_checkout {
            cfg.sparse_checkout = v;
        }
        if let Some(v) = self.autocrlf {
            if !is_git_false(&v) {
                cfg.has_text_conv = true;
            }
        }
        cfg.excludes_file = self.excludes_file.and_then(|s| expand_git_path(&s));
        cfg.attributes_file = match self.attributes_file {
            Some(s) => expand_git_path(&s),
            None => default_global_attributes_path(),
        };
        cfg
    }
}

impl RepoConfig {
    /// Parse `<git_dir>/config` via the stat-validated in-process cache.
    /// Missing or unreadable config files return an empty config.
    pub(crate) fn load(git_dir: &Path) -> Arc<Self> {
        let path = git_dir.join("config");
        repo_config_cache().get_or_load(&path, |stamp| {
            if stamp.is_none() {
                return Arc::new(Self::default());
            }
            match fs::read_to_string(&path) {
                Ok(content) => Arc::new(Self::parse(&content)),
                Err(_) => Arc::new(Self::default()),
            }
        })
    }

    /// Whether the ref backend or object format requires falling back to `git2`.
    pub(crate) fn needs_git2_ref_fallback(&self) -> bool {
        self.is_reftable || self.is_sha256
    }

    /// Whether config evaluation requires falling back to `git2::Config`
    /// (conditional includes, worktree-local config, or non-standard format).
    pub(crate) fn needs_git2_config_fallback(&self) -> bool {
        self.has_includes || self.worktree_config || self.is_reftable || self.is_sha256
    }

    /// Resolve a local branch's upstream refname from parsed `branch.*` and
    /// `remote.*.fetch` settings.
    pub(crate) fn resolve_upstream_ref(&self, branch: &str) -> UpstreamConfig {
        let Some(tracking) = self.branches.get(branch) else {
            return UpstreamConfig::None;
        };
        let Some(merge) = tracking.merge.as_deref() else {
            return UpstreamConfig::None;
        };
        let Some(remote) = tracking.remote.as_deref() else {
            return UpstreamConfig::Unmapped;
        };

        let merge_ref = if merge.starts_with("refs/") {
            merge.to_string()
        } else {
            format!("refs/heads/{merge}")
        };

        if remote == "." {
            return UpstreamConfig::Ref(merge_ref);
        }

        if let Some(specs) = self.remote_fetches.get(remote) {
            for spec in specs {
                if let Some(mapped) = map_fetch_refspec(spec, &merge_ref) {
                    return UpstreamConfig::Ref(mapped);
                }
            }
        }

        UpstreamConfig::Unmapped
    }

    pub(crate) fn parse(content: &str) -> Self {
        let mut cfg = Self::default();
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);

        let mut section = String::new();
        let mut subsection: Option<String> = None;

        let mut lines = content.lines();
        while let Some(raw_line) = lines.next() {
            let trimmed = raw_line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }

            if trimmed.starts_with('[') {
                if let Some((sec, sub, rest)) = parse_section_header(trimmed) {
                    section = sec;
                    subsection = sub;
                    // Git allows a key=value on the same line after `]`.
                    let rest = rest.trim_start();
                    if !rest.is_empty() && !rest.starts_with('#') && !rest.starts_with(';') {
                        if let Some((key, val)) = parse_key_value(rest, &mut lines) {
                            cfg.apply(&section, subsection.as_deref(), &key, val);
                        }
                    }
                }
                continue;
            }

            if !section.is_empty() {
                if let Some((key, val)) = parse_key_value(trimmed, &mut lines) {
                    cfg.apply(&section, subsection.as_deref(), &key, val);
                }
            }
        }

        cfg
    }

    fn apply(&mut self, section: &str, subsection: Option<&str>, key: &str, value: String) {
        match section {
            "gc" if subsection.is_none() => {
                if key == "worktreepruneexpire" {
                    self.worktree_prune_expire = Some(value);
                }
            }
            "include" | "includeif" => {
                if key == "path" {
                    self.has_includes = true;
                }
            }
            "extensions" if subsection.is_none() => match key {
                "worktreeconfig" => self.worktree_config = is_git_true(&value),
                "refstorage" => self.is_reftable = value.eq_ignore_ascii_case("reftable"),
                "objectformat" => self.is_sha256 = value.eq_ignore_ascii_case("sha256"),
                _ => {}
            },
            "branch" => {
                if let Some(branch) = subsection {
                    match key {
                        "remote" => {
                            self.branches.entry(branch.to_string()).or_default().remote =
                                Some(value);
                        }
                        "merge" => {
                            let entry = self.branches.entry(branch.to_string()).or_default();
                            if entry.merge.is_none() {
                                entry.merge = Some(value);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "core" if subsection.is_none() => match key {
                "hookspath" => self.hooks_path = Some(value),
                "filemode" => self.raw_status.filemode = Some(is_git_true(&value)),
                "symlinks" => self.raw_status.symlinks = Some(is_git_true(&value)),
                "ignorecase" => self.raw_status.ignorecase = Some(is_git_true(&value)),
                "precomposeunicode" => {
                    self.raw_status.precomposeunicode = Some(is_git_true(&value));
                }
                "sparsecheckout" => self.raw_status.sparse_checkout = Some(is_git_true(&value)),
                "autocrlf" => self.raw_status.autocrlf = Some(value),
                "excludesfile" => self.raw_status.excludes_file = Some(value),
                "attributesfile" => self.raw_status.attributes_file = Some(value),
                _ => {}
            },
            "remote" => {
                if let Some(remote) = subsection {
                    if key == "fetch" {
                        let entry = self.remote_fetches.entry(remote.to_string()).or_default();
                        if value.is_empty() {
                            entry.clear();
                        } else {
                            entry.push(value);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    /// Resolve effective [`StatusConfig`] across system, global, and repo
    /// config layers (cached and validated against every config file's stat
    /// stamp + relevant environment variables). Falls back to `git2::Config`
    /// only when `[include]` / `[includeIf]` directives are present.
    pub(crate) fn resolve_status_config(&self, git_dir: &Path) -> Arc<StatusConfig> {
        let mut paths = global_config_paths();
        let repo_cfg_path = git_dir.join("config");
        let files: Vec<(PathBuf, Option<FileStamp>)> = paths
            .iter()
            .chain(std::iter::once(&repo_cfg_path))
            .map(|p| (p.clone(), FileStamp::of_path(p)))
            .collect();
        let env_sig = [
            std::env::var("GIT_CONFIG_NOSYSTEM").ok(),
            std::env::var("GIT_CONFIG_SYSTEM").ok(),
            std::env::var("GIT_CONFIG_GLOBAL").ok(),
            std::env::var("XDG_CONFIG_HOME").ok(),
            crate::platform::home_env().map(|h| h.to_string_lossy().into_owned()),
        ];
        let stamp = StatusConfigStamp { files, env_sig };

        get_or_load_status_config(git_dir, stamp, || {
            let mut combined = RawStatusSettings::default();
            let mut any_includes = self.has_includes;

            for path in paths.drain(..) {
                if let Ok(content) = fs::read_to_string(&path) {
                    let parsed = Self::parse(&content);
                    if parsed.has_includes {
                        any_includes = true;
                    }
                    combined.overlay(&parsed.raw_status);
                }
            }

            if any_includes {
                // Never cache `StatusConfig` when `[include]`/`[includeIf]` is
                // present so edits to included files are observed immediately.
                if let Some(cfg) = status_config_via_git2(git_dir) {
                    return (cfg, false);
                }
                combined.overlay(&self.raw_status);
                return (combined.into_status_config(), false);
            }

            combined.overlay(&self.raw_status);
            (combined.into_status_config(), true)
        })
    }
}

fn global_config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if std::env::var_os("GIT_CONFIG_NOSYSTEM").is_none() {
        let sys = std::env::var_os("GIT_CONFIG_SYSTEM")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/gitconfig"));
        paths.push(sys);
    }
    if let Some(global) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        if !global.is_empty() {
            paths.push(PathBuf::from(global));
        }
        return paths;
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("git").join("config"));
    } else if let Some(home) = crate::platform::home_env().filter(|v| !v.is_empty()) {
        paths.push(
            PathBuf::from(&home)
                .join(".config")
                .join("git")
                .join("config"),
        );
    }
    if let Some(home) = crate::platform::home_env().filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(home).join(".gitconfig"));
    }
    paths
}

fn status_config_via_git2(git_dir: &Path) -> Option<StatusConfig> {
    let repo = git2::Repository::open_bare(git_dir).ok()?;
    let cfg = repo.config().ok()?.snapshot().ok()?;
    let mut out = StatusConfig::default();
    if let Ok(v) = cfg.get_bool("core.filemode") {
        out.filemode = v;
    }
    if let Ok(v) = cfg.get_bool("core.symlinks") {
        out.symlinks = v;
    }
    if let Ok(v) = cfg.get_bool("core.ignorecase") {
        out.ignorecase = v;
    }
    if let Ok(v) = cfg.get_bool("core.precomposeunicode") {
        out.precomposeunicode = v;
    }
    if let Ok(v) = cfg.get_bool("core.sparsecheckout") {
        out.sparse_checkout = v;
    }
    if let Ok(v) = cfg.get_string("core.autocrlf") {
        if !is_git_false(&v) {
            out.has_text_conv = true;
        }
    }
    if let Ok(v) = cfg.get_path("core.excludesfile") {
        if !v.as_os_str().is_empty() {
            out.excludes_file = Some(v);
        }
    }
    match cfg.get_string("core.attributesfile") {
        Ok(v) => out.attributes_file = expand_git_path(&v),
        Err(_) => out.attributes_file = default_global_attributes_path(),
    }
    Some(out)
}

fn default_global_attributes_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("git").join("attributes"));
    }
    if let Some(home) = crate::platform::home_env().filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("git")
                .join("attributes"),
        );
    }
    None
}

pub(crate) fn expand_git_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = crate::platform::home_env()?;
        return Some(PathBuf::from(home).join(rest));
    }
    Some(PathBuf::from(trimmed))
}

fn is_git_true(v: &str) -> bool {
    v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
        || v.eq_ignore_ascii_case("on")
        || v == "1"
}

fn is_git_false(v: &str) -> bool {
    v.is_empty()
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no")
        || v.eq_ignore_ascii_case("off")
        || v == "0"
}

/// Map a remote `merge_ref` (e.g. `refs/heads/main`) through a Git fetch
/// refspec (e.g. `+refs/heads/*:refs/remotes/origin/*`).
fn map_fetch_refspec(spec: &str, merge_ref: &str) -> Option<String> {
    if spec.starts_with('^') {
        return None;
    }
    let spec = spec.strip_prefix('+').unwrap_or(spec);
    let (src, dst) = spec.split_once(':')?;
    if dst.is_empty() {
        return None;
    }

    if let (Some((src_pre, src_suf)), Some((dst_pre, dst_suf))) =
        (src.split_once('*'), dst.split_once('*'))
    {
        if merge_ref.starts_with(src_pre)
            && merge_ref.ends_with(src_suf)
            && merge_ref.len() >= src_pre.len() + src_suf.len()
        {
            let matched = &merge_ref[src_pre.len()..merge_ref.len() - src_suf.len()];
            return Some(format!("{dst_pre}{matched}{dst_suf}"));
        }
        None
    } else if src == merge_ref {
        Some(dst.to_string())
    } else {
        None
    }
}

/// Parse `[section]`, `[section "subsection"]`, or legacy `[section.subsection]`.
/// Returns `(lowercased_section, optional_subsection, remainder_after_bracket)`.
pub(crate) fn parse_section_header(line: &str) -> Option<(String, Option<String>, &str)> {
    let bytes = line.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut i = 1;
    let mut section = String::new();
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch == ']' {
            return Some((section.to_ascii_lowercase(), None, &line[i + 1..]));
        }
        if ch.is_ascii_whitespace() {
            break;
        }
        if ch == '.' {
            // Legacy `[section.subsection]` syntax: subsection is lowercased.
            let rest = &line[i + 1..];
            let close = rest.find(']')?;
            let sub = rest[..close].to_ascii_lowercase();
            return Some((section.to_ascii_lowercase(), Some(sub), &rest[close + 1..]));
        }
        section.push(ch);
        i += 1;
    }

    // Skip whitespace before quoted subsection.
    while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return None;
    }
    i += 1; // skip opening quote

    let mut sub = String::new();
    let mut chars = line[i..].char_indices();
    while let Some((off, ch)) = chars.next() {
        match ch {
            '\\' => {
                let (_, escaped) = chars.next()?;
                sub.push(escaped);
            }
            '"' => {
                let after_quote = &line[i + off + 1..];
                let after_ws = after_quote.trim_start();
                let rest = after_ws.strip_prefix(']')?;
                return Some((section.to_ascii_lowercase(), Some(sub), rest));
            }
            _ => sub.push(ch),
        }
    }
    None
}

/// Parse `key = value` (or bare `key`, treated as `"true"`), honoring Git's
/// quoting, escapes, inline comments, and trailing-backslash continuations.
fn parse_key_value<'a>(
    first_line: &'a str,
    lines: &mut std::str::Lines<'a>,
) -> Option<(String, String)> {
    let mut eq_idx = None;
    for (idx, ch) in first_line.char_indices() {
        if ch == '=' {
            eq_idx = Some(idx);
            break;
        }
        if ch == '#' || ch == ';' {
            break;
        }
    }

    let Some(eq) = eq_idx else {
        let key_part = first_line.split(['#', ';']).next().unwrap_or("").trim();
        if key_part.is_empty() {
            return None;
        }
        return Some((key_part.to_ascii_lowercase(), "true".to_string()));
    };

    let key = first_line[..eq].trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }

    let mut raw_val = first_line[eq + 1..].to_string();
    while ends_with_unescaped_backslash(&raw_val) {
        raw_val.pop();
        if let Some(next_line) = lines.next() {
            raw_val.push_str(next_line);
        } else {
            break;
        }
    }

    let val = unescape_config_value(&raw_val);
    Some((key, val))
}

pub(crate) fn ends_with_unescaped_backslash(s: &str) -> bool {
    let trimmed = s.trim_end_matches('\r');
    let backslashes = trimmed.bytes().rev().take_while(|&b| b == b'\\').count();
    backslashes % 2 == 1
}

fn unescape_config_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_quotes = false;
    let mut trailing_ws_start: Option<usize> = None;
    let mut chars = raw.trim_start().chars();

    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                trailing_ws_start = None;
            }
            '\\' => {
                trailing_ws_start = None;
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'b' => out.push('\u{0008}'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => out.push(other),
                    }
                }
            }
            '#' | ';' if !in_quotes => break,
            c if c.is_ascii_whitespace() && !in_quotes => {
                if trailing_ws_start.is_none() {
                    trailing_ws_start = Some(out.len());
                }
                out.push(c);
            }
            other => {
                trailing_ws_start = None;
                out.push(other);
            }
        }
    }

    if let Some(pos) = trailing_ws_start {
        out.truncate(pos);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_branch_tracking_remote_fetch_and_extensions() {
        let raw = r#"
[core]
    repositoryformatversion = 1
[extensions]
    refStorage = files
    objectFormat = sha1
[remote "origin"]
    url = git@github.com:org/repo.git
    fetch = +refs/heads/*:refs/remotes/origin/*
[branch "main"]
    remote = origin
    merge = refs/heads/main
[branch "feat/Sub\"Case"]
    remote = .
    merge = refs/heads/main # inline comment
[branch "orphan"]
    remote = removed
    merge = refs/heads/orphan
"#;
        let cfg = RepoConfig::parse(raw);
        assert!(!cfg.needs_git2_config_fallback());
        assert_eq!(
            cfg.resolve_upstream_ref("main"),
            UpstreamConfig::Ref("refs/remotes/origin/main".to_string())
        );
        assert_eq!(
            cfg.resolve_upstream_ref("feat/Sub\"Case"),
            UpstreamConfig::Ref("refs/heads/main".to_string())
        );
        assert_eq!(cfg.resolve_upstream_ref("orphan"), UpstreamConfig::Unmapped);
        assert_eq!(cfg.resolve_upstream_ref("untracked"), UpstreamConfig::None);
    }

    #[test]
    fn detects_includes_reftable_sha256_and_worktree_config() {
        let inc = RepoConfig::parse("[include]\n\tpath = ~/.gitconfig.extra\n");
        assert!(inc.has_includes);
        assert!(inc.needs_git2_config_fallback());

        let inc_if = RepoConfig::parse("[includeIf \"gitdir:~/work/\"]\n\tpath = work.cfg\n");
        assert!(inc_if.has_includes);
        assert!(inc_if.needs_git2_config_fallback());

        let rt = RepoConfig::parse("[extensions]\n\trefStorage = reftable\n");
        assert!(rt.is_reftable);
        assert!(rt.needs_git2_ref_fallback());

        let sha = RepoConfig::parse("[extensions]\n\tobjectFormat = sha256\n");
        assert!(sha.is_sha256);
        assert!(sha.needs_git2_ref_fallback());

        let wtc = RepoConfig::parse("[extensions]\n\tworktreeConfig = true\n");
        assert!(wtc.worktree_config);
        assert!(wtc.needs_git2_config_fallback());
    }

    #[test]
    fn multi_valued_branch_merge_keeps_first_value() {
        let raw = r#"
[remote "origin"]
    fetch = +refs/heads/*:refs/remotes/origin/*
[branch "main"]
    remote = origin
    merge = refs/heads/first
    merge = refs/heads/second
"#;
        let cfg = RepoConfig::parse(raw);
        assert_eq!(
            cfg.resolve_upstream_ref("main"),
            UpstreamConfig::Ref("refs/remotes/origin/first".to_string())
        );
    }

    #[test]
    fn status_config_does_not_cache_when_includes_are_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        crate::testgit::init_repo(&main);

        let inc_path = tmp.path().join("included.gitconfig");
        fs::write(&inc_path, "[core]\n\tfilemode = false\n").unwrap();
        crate::testgit::git(
            &main,
            &["config", "include.path", inc_path.to_str().unwrap()],
        );

        let git_dir = main.join(".git");
        let cfg1 = RepoConfig::load(&git_dir).resolve_status_config(&git_dir);
        assert!(!cfg1.filemode);

        // Mutate ONLY the included file without touching `.git/config`.
        fs::write(&inc_path, "[core]\n\tfilemode = true\n").unwrap();
        let cfg2 = RepoConfig::load(&git_dir).resolve_status_config(&git_dir);
        assert!(
            cfg2.filemode,
            "edits to included config files must be observed immediately"
        );
    }
}
