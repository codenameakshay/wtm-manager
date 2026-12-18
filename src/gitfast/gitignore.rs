//! 4-layer Git ignore compiler and `wildmatch`-compatible matcher:
//! global excludes -> `<git_dir>/info/exclude` -> root `.gitignore` ->
//! nested `.gitignore` stacked parent-to-child with `!negation`.

use std::fs;
use std::path::{Path, PathBuf};

/// One compiled `.gitignore` / exclude file anchored at `base_dir` (empty for
/// global, repo-info, and worktree-root ignores; `"a/b"` for `a/b/.gitignore`).
#[derive(Debug, Clone)]
pub(crate) struct IgnoreFile {
    base_dir: Vec<u8>,
    rules: Vec<IgnoreRule>,
}

#[derive(Debug, Clone)]
struct IgnoreRule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    matcher: PatternMatcher,
}

#[derive(Debug, Clone)]
enum PatternMatcher {
    Literal(Vec<u8>),
    Suffix(Vec<u8>),
    Prefix(Vec<u8>),
    Glob(Vec<u8>),
}

impl IgnoreFile {
    /// Parse a `.gitignore` / exclude file rooted at `base_dir` (worktree-relative
    /// without leading or trailing slash).
    pub(crate) fn parse(base_dir: Vec<u8>, content: &str) -> Self {
        let mut rules = Vec::new();
        for raw_line in content.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if let Some(rule) = parse_ignore_line(line) {
                rules.push(rule);
            }
        }
        Self { base_dir, rules }
    }

    pub(crate) fn load(base_dir: Vec<u8>, path: &Path) -> Option<Self> {
        let content = fs::read_to_string(path).ok()?;
        let parsed = Self::parse(base_dir, &content);
        if parsed.rules.is_empty() {
            None
        } else {
            Some(parsed)
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Evaluate this ignore file from last rule to first rule. Returns
    /// `Some(true)` if ignored, `Some(false)` if explicitly un-ignored by `!`,
    /// or `None` if no rule in this file matched.
    fn match_path(&self, rel_path: &[u8], is_dir: bool) -> Option<bool> {
        let sub_path = if self.base_dir.is_empty() {
            rel_path
        } else if rel_path.starts_with(&self.base_dir)
            && rel_path.get(self.base_dir.len()) == Some(&b'/')
        {
            &rel_path[self.base_dir.len() + 1..]
        } else {
            return None;
        };

        let basename = match sub_path.iter().rposition(|&b| b == b'/') {
            Some(idx) => &sub_path[idx + 1..],
            None => sub_path,
        };

        for rule in self.rules.iter().rev() {
            if rule.dir_only && !is_dir {
                continue;
            }
            let target = if rule.anchored { sub_path } else { basename };
            if rule.matcher.matches(target) {
                return Some(!rule.negated);
            }
        }
        None
    }
}

/// Shared base ignore layers loaded ONCE per `worktree::list` call (global
/// excludes + `<git_dir>/info/exclude`).
#[derive(Debug, Default, Clone)]
pub(crate) struct BaseIgnores {
    layers: Vec<IgnoreFile>,
}

impl BaseIgnores {
    pub(crate) fn load(git_dir: &Path, configured_excludes: Option<&Path>) -> Self {
        let mut layers = Vec::with_capacity(2);
        if let Some(global_path) = resolve_global_excludes_path(configured_excludes) {
            if let Some(file) = IgnoreFile::load(Vec::new(), &global_path) {
                layers.push(file);
            }
        }
        if let Some(file) = IgnoreFile::load(Vec::new(), &git_dir.join("info").join("exclude")) {
            layers.push(file);
        }
        Self { layers }
    }
}

fn resolve_global_excludes_path(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured {
        return Some(p.to_path_buf());
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("git").join("ignore"));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("git")
            .join("ignore"),
    )
}

/// Scoped stack of active ignore files during a top-down directory walk.
pub(crate) struct IgnoreStack<'a> {
    base: &'a BaseIgnores,
    scoped: Vec<IgnoreFile>,
}

impl<'a> IgnoreStack<'a> {
    pub(crate) fn new(base: &'a BaseIgnores) -> Self {
        Self {
            base,
            scoped: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, file: IgnoreFile) {
        if !file.is_empty() {
            self.scoped.push(file);
        }
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.scoped.truncate(len);
    }

    pub(crate) fn len(&self) -> usize {
        self.scoped.len()
    }

    /// Evaluate all active layers (deepest `.gitignore` -> root `.gitignore` ->
    /// `info/exclude` -> global excludes). Last matching rule wins.
    pub(crate) fn is_ignored(&self, rel_path: &[u8], is_dir: bool) -> bool {
        for layer in self.scoped.iter().rev() {
            if let Some(matched) = layer.match_path(rel_path, is_dir) {
                return matched;
            }
        }
        for layer in self.base.layers.iter().rev() {
            if let Some(matched) = layer.match_path(rel_path, is_dir) {
                return matched;
            }
        }
        false
    }
}

fn parse_ignore_line(line: &str) -> Option<IgnoreRule> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    // Strip unescaped trailing spaces (Git preserves `\ `).
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut bs = 0usize;
        let mut j = end - 1;
        while j > 0 && bytes[j - 1] == b'\\' {
            bs += 1;
            j -= 1;
        }
        if bs % 2 == 1 {
            break;
        }
        end -= 1;
    }
    let slice = &bytes[..end];
    if slice.is_empty() || slice[0] == b'#' {
        return None;
    }

    let (negated, mut pat) = if slice[0] == b'!' {
        (true, &slice[1..])
    } else {
        (false, slice)
    };
    if pat.is_empty() {
        return None;
    }

    let dir_only = if pat.ends_with(b"/") {
        pat = &pat[..pat.len() - 1];
        true
    } else {
        false
    };
    if pat.is_empty() {
        return None;
    }

    let anchored = if let Some(stripped) = pat.strip_prefix(b"/") {
        pat = stripped;
        true
    } else {
        pat.contains(&b'/')
    };
    if pat.is_empty() {
        return None;
    }

    let matcher = compile_pattern(pat);
    Some(IgnoreRule {
        negated,
        dir_only,
        anchored,
        matcher,
    })
}

fn compile_pattern(pat: &[u8]) -> PatternMatcher {
    let has_meta = |s: &[u8]| s.iter().any(|&b| matches!(b, b'*' | b'?' | b'[' | b'\\'));
    if !has_meta(pat) {
        return PatternMatcher::Literal(pat.to_vec());
    }
    if let Some(rest) = pat.strip_prefix(b"*") {
        if !rest.is_empty() && !has_meta(rest) && !rest.contains(&b'/') {
            return PatternMatcher::Suffix(rest.to_vec());
        }
    }
    if let Some(head) = pat.strip_suffix(b"*") {
        if !head.is_empty() && !has_meta(head) && !head.contains(&b'/') {
            return PatternMatcher::Prefix(head.to_vec());
        }
    }
    PatternMatcher::Glob(pat.to_vec())
}

impl PatternMatcher {
    #[inline]
    fn matches(&self, target: &[u8]) -> bool {
        match self {
            Self::Literal(lit) => target == lit.as_slice(),
            Self::Suffix(suf) => !target.contains(&b'/') && target.ends_with(suf.as_slice()),
            Self::Prefix(pre) => !target.contains(&b'/') && target.starts_with(pre.as_slice()),
            Self::Glob(pat) => wildmatch(pat, target),
        }
    }
}

/// Git `wildmatch(WM_PATHNAME)` matcher supporting `*` (non-`/`), `?` (non-`/`),
/// `**` (including `**/`, `/**`, `/**/`), `[...]` character classes (`!` / `^`
/// negation, `a-z` ranges), and `\` escapes.
pub(crate) fn wildmatch(pat: &[u8], text: &[u8]) -> bool {
    wildmatch_rec(pat, text)
}

fn wildmatch_rec(pat: &[u8], text: &[u8]) -> bool {
    let mut p = 0usize;
    let mut t = 0usize;

    while p < pat.len() {
        match pat[p] {
            b'*' => {
                // Check for `**` (globstar).
                if p + 1 < pat.len() && pat[p + 1] == b'*' {
                    let at_start = p == 0 || pat[p - 1] == b'/';
                    let mut after = p + 2;
                    while after < pat.len() && pat[after] == b'*' {
                        after += 1;
                    }
                    let at_end = after == pat.len();
                    let followed_by_slash = after < pat.len() && pat[after] == b'/';

                    if at_start && at_end {
                        return true;
                    }
                    if at_start && followed_by_slash {
                        let rest_pat = &pat[after + 1..];
                        // Match zero directories (skip `**/`) or any prefix ending in `/`.
                        if wildmatch_rec(rest_pat, &text[t..]) {
                            return true;
                        }
                        for i in t..text.len() {
                            if text[i] == b'/' && wildmatch_rec(rest_pat, &text[i + 1..]) {
                                return true;
                            }
                        }
                        return false;
                    }
                }

                // Single `*` (or non-globstar `*`): matches zero or more non-`/` bytes.
                while p < pat.len() && pat[p] == b'*' {
                    p += 1;
                }
                if p == pat.len() {
                    return !text[t..].contains(&b'/');
                }
                let mut cur = t;
                loop {
                    if wildmatch_rec(&pat[p..], &text[cur..]) {
                        return true;
                    }
                    if cur >= text.len() || text[cur] == b'/' {
                        return false;
                    }
                    cur += 1;
                }
            }
            b'?' => {
                if t >= text.len() || text[t] == b'/' {
                    return false;
                }
                p += 1;
                t += 1;
            }
            b'\\' => {
                p += 1;
                if p >= pat.len() || t >= text.len() || pat[p] != text[t] {
                    return false;
                }
                p += 1;
                t += 1;
            }
            b'[' => {
                if t >= text.len() || text[t] == b'/' {
                    return false;
                }
                let Some((matched, next_p)) = match_char_class(pat, p + 1, text[t]) else {
                    // Malformed `[`: treat literally.
                    if text[t] != b'[' {
                        return false;
                    }
                    p += 1;
                    t += 1;
                    continue;
                };
                if !matched {
                    return false;
                }
                p = next_p;
                t += 1;
            }
            b => {
                if t >= text.len() || text[t] != b {
                    return false;
                }
                p += 1;
                t += 1;
            }
        }
    }

    t == text.len()
}

fn match_char_class(pat: &[u8], mut i: usize, ch: u8) -> Option<(bool, usize)> {
    if i >= pat.len() {
        return None;
    }
    let negate = pat[i] == b'!' || pat[i] == b'^';
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;

    while i < pat.len() {
        if pat[i] == b']' && !first {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        first = false;

        let start_ch = if pat[i] == b'\\' && i + 1 < pat.len() {
            i += 1;
            let c = pat[i];
            i += 1;
            c
        } else {
            let c = pat[i];
            i += 1;
            c
        };

        if i + 1 < pat.len() && pat[i] == b'-' && pat[i + 1] != b']' {
            i += 1; // skip '-'
            let end_ch = if pat[i] == b'\\' && i + 1 < pat.len() {
                i += 1;
                let c = pat[i];
                i += 1;
                c
            } else {
                let c = pat[i];
                i += 1;
                c
            };
            if ch >= start_ch && ch <= end_ch {
                matched = true;
            }
        } else if ch == start_ch {
            matched = true;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitignore_rules_negation_anchoring_and_globstar() {
        let base = BaseIgnores::default();
        let mut stack = IgnoreStack::new(&base);
        stack.push(IgnoreFile::parse(
            Vec::new(),
            "*.log\n!important.log\n/root-only.txt\ndir-only/\na/**/b.txt\n[a-c].tmp\n",
        ));

        assert!(stack.is_ignored(b"debug.log", false));
        assert!(stack.is_ignored(b"sub/debug.log", false));
        assert!(!stack.is_ignored(b"important.log", false));
        assert!(!stack.is_ignored(b"sub/important.log", false));

        assert!(stack.is_ignored(b"root-only.txt", false));
        assert!(!stack.is_ignored(b"sub/root-only.txt", false));

        assert!(stack.is_ignored(b"dir-only", true));
        assert!(!stack.is_ignored(b"dir-only", false));

        assert!(stack.is_ignored(b"a/b.txt", false));
        assert!(stack.is_ignored(b"a/x/y/b.txt", false));
        assert!(!stack.is_ignored(b"z/a/b.txt", false));

        assert!(stack.is_ignored(b"b.tmp", false));
        assert!(!stack.is_ignored(b"d.tmp", false));

        // Nested .gitignore overrides root .gitignore.
        stack.push(IgnoreFile::parse(
            b"sub".to_vec(),
            "important.log\n!keep.log\n",
        ));
        assert!(stack.is_ignored(b"sub/important.log", false));
        assert!(!stack.is_ignored(b"sub/keep.log", false));
    }
}
