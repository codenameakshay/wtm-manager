//! 4-layer Git ignore compiler and `wildmatch`-compatible matcher:
//! global excludes -> `<git_dir>/info/exclude` -> root `.gitignore` ->
//! nested `.gitignore` stacked parent-to-child with `!negation`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::cache::{get_or_load_ignore, CachedIgnore};

/// Result of loading a `.gitignore` / exclude file.
#[derive(Debug, Clone)]
pub(crate) enum IgnoreLoad {
    Loaded(IgnoreFile),
    Empty,
    /// Unreadable (other than `NotFound`), non-UTF-8, or contains a pattern
    /// feature that requires falling back to `git2`.
    Fallback,
}

/// One compiled `.gitignore` / exclude file anchored at `base_dir` (empty for
/// global, repo-info, and worktree-root ignores; `"a/b"` for `a/b/.gitignore`).
#[derive(Debug, Clone)]
pub(crate) struct IgnoreFile {
    base_dir: Vec<u8>,
    rules: Vec<IgnoreRule>,
    has_non_ascii: bool,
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
    /// without leading or trailing slash). Returns `None` if any rule uses a
    /// pattern construct requiring `git2` fallback (POSIX character classes,
    /// unclosed `[`, or >= 3 wildcard `*` runs).
    pub(crate) fn parse(base_dir: Vec<u8>, content: &str) -> Option<Self> {
        let mut rules = Vec::new();
        let mut has_non_ascii = base_dir.iter().any(|&b| b >= 0x80);
        for raw_line in content.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            match parse_ignore_line(line) {
                ParsedLine::Ignore => {}
                ParsedLine::Rule(rule, non_ascii) => {
                    has_non_ascii |= non_ascii;
                    rules.push(rule);
                }
                ParsedLine::Fallback => return None,
            }
        }
        Some(Self {
            base_dir,
            rules,
            has_non_ascii,
        })
    }

    pub(crate) fn load(base_dir: Vec<u8>, path: &Path) -> IgnoreLoad {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return IgnoreLoad::Empty,
            Err(_) => return IgnoreLoad::Fallback,
        };
        let Ok(content) = std::str::from_utf8(&bytes) else {
            return IgnoreLoad::Fallback;
        };
        let Some(parsed) = Self::parse(base_dir, content) else {
            return IgnoreLoad::Fallback;
        };
        if parsed.rules.is_empty() {
            IgnoreLoad::Empty
        } else {
            IgnoreLoad::Loaded(parsed)
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub(crate) fn has_non_ascii(&self) -> bool {
        self.has_non_ascii
    }

    /// Evaluate this ignore file from last rule to first rule. Returns
    /// `Some(true)` if ignored, `Some(false)` if explicitly un-ignored by `!`,
    /// or `None` if no rule in this file matched.
    fn match_path(&self, rel_path: &[u8], is_dir: bool, ignorecase: bool) -> Option<bool> {
        let sub_path = if self.base_dir.is_empty() {
            rel_path
        } else if rel_path.len() > self.base_dir.len()
            && rel_path[self.base_dir.len()] == b'/'
            && bytes_eq(&rel_path[..self.base_dir.len()], &self.base_dir, ignorecase)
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
            if rule.matcher.matches(target, ignorecase) {
                return Some(!rule.negated);
            }
        }
        None
    }
}

/// Shared base ignore layers loaded ONCE per `worktree::list` call (global
/// excludes + `<git_dir>/info/exclude`), backed by the stat-validated cache.
#[derive(Debug, Default, Clone)]
pub(crate) struct BaseIgnores {
    layers: Vec<Arc<IgnoreFile>>,
    pub(crate) needs_fallback: bool,
}

impl BaseIgnores {
    pub(crate) fn load(
        git_dir: &Path,
        configured_excludes: Option<&Path>,
        ignorecase: bool,
    ) -> Self {
        let mut layers = Vec::with_capacity(2);
        let mut needs_fallback = false;
        if let Some(global_path) = resolve_global_excludes_path(configured_excludes) {
            match get_or_load_ignore(&global_path, &[]) {
                CachedIgnore::Loaded(file) => {
                    if ignorecase && file.has_non_ascii() {
                        needs_fallback = true;
                    }
                    layers.push(file);
                }
                CachedIgnore::Empty => {}
                CachedIgnore::Fallback => needs_fallback = true,
            }
        }
        match get_or_load_ignore(&git_dir.join("info").join("exclude"), &[]) {
            CachedIgnore::Loaded(file) => {
                if ignorecase && file.has_non_ascii() {
                    needs_fallback = true;
                }
                layers.push(file);
            }
            CachedIgnore::Empty => {}
            CachedIgnore::Fallback => needs_fallback = true,
        }
        Self {
            layers,
            needs_fallback,
        }
    }
}

fn resolve_global_excludes_path(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured {
        return Some(p.to_path_buf());
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("git").join("ignore"));
    }
    let home = crate::platform::home_env().filter(|v| !v.is_empty())?;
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
    scoped: Vec<Arc<IgnoreFile>>,
    ignorecase: bool,
}

impl<'a> IgnoreStack<'a> {
    pub(crate) fn new(base: &'a BaseIgnores, ignorecase: bool) -> Self {
        Self {
            base,
            scoped: Vec::new(),
            ignorecase,
        }
    }

    pub(crate) fn push(&mut self, file: Arc<IgnoreFile>) {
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
            if let Some(matched) = layer.match_path(rel_path, is_dir, self.ignorecase) {
                return matched;
            }
        }
        for layer in self.base.layers.iter().rev() {
            if let Some(matched) = layer.match_path(rel_path, is_dir, self.ignorecase) {
                return matched;
            }
        }
        false
    }
}

enum ParsedLine {
    Ignore,
    Rule(IgnoreRule, bool),
    Fallback,
}

fn parse_ignore_line(line: &str) -> ParsedLine {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return ParsedLine::Ignore;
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
        return ParsedLine::Ignore;
    }

    let (negated, mut pat) = if slice[0] == b'!' {
        (true, &slice[1..])
    } else {
        (false, slice)
    };
    if pat.is_empty() {
        return ParsedLine::Ignore;
    }

    let dir_only = if pat.ends_with(b"/") {
        pat = &pat[..pat.len() - 1];
        true
    } else {
        false
    };
    if pat.is_empty() {
        return ParsedLine::Ignore;
    }

    let anchored = if let Some(stripped) = pat.strip_prefix(b"/") {
        pat = stripped;
        true
    } else {
        pat.contains(&b'/')
    };
    if pat.is_empty() {
        return ParsedLine::Ignore;
    }

    let non_ascii = pat.iter().any(|&b| b >= 0x80);
    let Some(matcher) = compile_pattern(pat) else {
        return ParsedLine::Fallback;
    };
    ParsedLine::Rule(
        IgnoreRule {
            negated,
            dir_only,
            anchored,
            matcher,
        },
        non_ascii,
    )
}

fn compile_pattern(pat: &[u8]) -> Option<PatternMatcher> {
    let has_meta = |s: &[u8]| s.iter().any(|&b| matches!(b, b'*' | b'?' | b'[' | b'\\'));
    if !has_meta(pat) {
        return Some(PatternMatcher::Literal(pat.to_vec()));
    }
    if let Some(rest) = pat.strip_prefix(b"*") {
        if !rest.is_empty() && !has_meta(rest) && !rest.contains(&b'/') {
            return Some(PatternMatcher::Suffix(rest.to_vec()));
        }
    }
    if let Some(head) = pat.strip_suffix(b"*") {
        if !head.is_empty() && !has_meta(head) && !head.contains(&b'/') {
            return Some(PatternMatcher::Prefix(head.to_vec()));
        }
    }
    if !is_safe_wildmatch_pattern(pat) {
        return None;
    }
    Some(PatternMatcher::Glob(pat.to_vec()))
}

/// Reject patterns that could diverge from Git's `wildmatch` or cause
/// exponential backtracking: POSIX character classes (`[:`), unclosed `[`,
/// or `>= 3` wildcard `*` runs.
fn is_safe_wildmatch_pattern(pat: &[u8]) -> bool {
    let mut i = 0usize;
    let mut star_runs = 0usize;
    while i < pat.len() {
        match pat[i] {
            b'\\' => {
                i += 2;
            }
            b'*' => {
                star_runs += 1;
                if star_runs >= 3 {
                    return false;
                }
                while i < pat.len() && pat[i] == b'*' {
                    i += 1;
                }
            }
            b'[' => {
                i += 1;
                if i < pat.len() && (pat[i] == b'!' || pat[i] == b'^') {
                    i += 1;
                }
                let mut first = true;
                let mut closed = false;
                while i < pat.len() {
                    if pat[i] == b']' && !first {
                        i += 1;
                        closed = true;
                        break;
                    }
                    first = false;
                    if pat[i] == b'[' && i + 1 < pat.len() && pat[i + 1] == b':' {
                        return false;
                    }
                    if pat[i] == b'\\' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return false;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    true
}

#[inline]
fn byte_eq(a: u8, b: u8, ignorecase: bool) -> bool {
    if ignorecase {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

#[inline]
fn bytes_eq(a: &[u8], b: &[u8], ignorecase: bool) -> bool {
    if ignorecase {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

impl PatternMatcher {
    #[inline]
    fn matches(&self, target: &[u8], ignorecase: bool) -> bool {
        match self {
            Self::Literal(lit) => bytes_eq(target, lit.as_slice(), ignorecase),
            Self::Suffix(suf) => {
                !target.contains(&b'/')
                    && target.len() >= suf.len()
                    && bytes_eq(
                        &target[target.len() - suf.len()..],
                        suf.as_slice(),
                        ignorecase,
                    )
            }
            Self::Prefix(pre) => {
                !target.contains(&b'/')
                    && target.len() >= pre.len()
                    && bytes_eq(&target[..pre.len()], pre.as_slice(), ignorecase)
            }
            Self::Glob(pat) => wildmatch_case(pat, target, ignorecase),
        }
    }
}

/// Git `wildmatch(WM_PATHNAME)` matcher supporting `*` (non-`/`), `?` (non-`/`),
/// `**` (including `**/`, `/**`, `/**/`), `[...]` character classes (`!` / `^`
/// negation, `a-z` ranges), and `\` escapes.
#[allow(dead_code)]
pub(crate) fn wildmatch(pat: &[u8], text: &[u8]) -> bool {
    wildmatch_rec(pat, text, false)
}

pub(crate) fn wildmatch_case(pat: &[u8], text: &[u8], ignorecase: bool) -> bool {
    wildmatch_rec(pat, text, ignorecase)
}

fn wildmatch_rec(pat: &[u8], text: &[u8], ignorecase: bool) -> bool {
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
                        if wildmatch_rec(rest_pat, &text[t..], ignorecase) {
                            return true;
                        }
                        for i in t..text.len() {
                            if text[i] == b'/'
                                && wildmatch_rec(rest_pat, &text[i + 1..], ignorecase)
                            {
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
                    if wildmatch_rec(&pat[p..], &text[cur..], ignorecase) {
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
                if p >= pat.len() || t >= text.len() || !byte_eq(pat[p], text[t], ignorecase) {
                    return false;
                }
                p += 1;
                t += 1;
            }
            b'[' => {
                if t >= text.len() || text[t] == b'/' {
                    return false;
                }
                let Some((matched, next_p)) = match_char_class(pat, p + 1, text[t], ignorecase)
                else {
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
                if t >= text.len() || !byte_eq(b, text[t], ignorecase) {
                    return false;
                }
                p += 1;
                t += 1;
            }
        }
    }

    t == text.len()
}

fn match_char_class(pat: &[u8], mut i: usize, ch: u8, ignorecase: bool) -> Option<(bool, usize)> {
    if i >= pat.len() {
        return None;
    }
    let negate = pat[i] == b'!' || pat[i] == b'^';
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    let folded_ch = if ignorecase {
        ch.to_ascii_lowercase()
    } else {
        ch
    };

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
            let (lo, hi) = if ignorecase {
                (start_ch.to_ascii_lowercase(), end_ch.to_ascii_lowercase())
            } else {
                (start_ch, end_ch)
            };
            if folded_ch >= lo && folded_ch <= hi {
                matched = true;
            }
        } else if byte_eq(ch, start_ch, ignorecase) {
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
        let mut stack = IgnoreStack::new(&base, false);
        stack.push(Arc::new(
            IgnoreFile::parse(
                Vec::new(),
                "*.log\n!important.log\n/root-only.txt\ndir-only/\na/**/b.txt\n[a-c].tmp\n",
            )
            .unwrap(),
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
        stack.push(Arc::new(
            IgnoreFile::parse(b"sub".to_vec(), "important.log\n!keep.log\n").unwrap(),
        ));
        assert!(stack.is_ignored(b"sub/important.log", false));
        assert!(!stack.is_ignored(b"sub/keep.log", false));
    }

    #[test]
    fn gitignore_ignorecase_and_wildmatch_fallback_guards() {
        let base = BaseIgnores::default();
        let mut stack = IgnoreStack::new(&base, true);
        stack.push(Arc::new(
            IgnoreFile::parse(Vec::new(), "*.LOG\n!Keep.log\nPre*\n[A-C]?.tmp\n").unwrap(),
        ));
        assert!(stack.is_ignored(b"debug.log", false));
        assert!(!stack.is_ignored(b"keep.log", false));
        assert!(stack.is_ignored(b"prefix.txt", false));
        assert!(stack.is_ignored(b"b1.TMP", false));

        // POSIX character class, unclosed bracket, and >= 3 wildcard runs fall back.
        assert!(IgnoreFile::parse(Vec::new(), "[[:alpha:]].txt\n").is_none());
        assert!(IgnoreFile::parse(Vec::new(), "[unclosed.txt\n").is_none());
        assert!(IgnoreFile::parse(Vec::new(), "a*b*c*d\n").is_none());

        // Non-ASCII rule sets has_non_ascii.
        let non_ascii = IgnoreFile::parse(Vec::new(), "café.txt\n").unwrap();
        assert!(non_ascii.has_non_ascii());
    }
}
