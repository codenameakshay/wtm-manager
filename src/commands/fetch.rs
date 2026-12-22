//! `wtm fetch` — update remote-tracking refs so ahead/behind and
//! upstream-gone status are honest.
//!
//! Shells out to `git fetch --prune` rather than git2 so SSH agents,
//! keychains, and `credential.helper` keep working.

use std::path::Path;

use crate::cli::{FetchArgs, GlobalArgs};
use crate::error::{Error, Result};
use crate::gitcmd;
use crate::repo::{self, RepoContext};

/// Result of a fetch: which remote ran and how many refs git reported as
/// updated, created, or deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOutcome {
    pub remote: String,
    pub updated_refs: usize,
}

/// Fetch the default remote (or `--remote`) and print a one-line summary.
pub fn run(args: &FetchArgs, global: &GlobalArgs) -> Result<()> {
    let ctx = repo::discover(global.repo.as_deref())?;
    let outcome = fetch(&ctx, args.remote.as_deref())?;
    if !global.quiet {
        if outcome.updated_refs == 0 {
            println!("fetched {} (no refs updated)", outcome.remote);
        } else {
            println!(
                "fetched {} ({} ref{})",
                outcome.remote,
                outcome.updated_refs,
                if outcome.updated_refs == 1 { "" } else { "s" }
            );
        }
    }
    Ok(())
}

/// Run `git fetch --prune` against `remote`, or the default remote when
/// `None`. `--prune` matters here: without it, a remote-tracking ref for a
/// branch deleted upstream (e.g. after a merged PR) lingers, and
/// upstream-gone status would keep reporting it as present.
pub fn fetch(ctx: &RepoContext, remote: Option<&str>) -> Result<FetchOutcome> {
    let remote_name = match remote {
        Some(r) => r.to_string(),
        None => default_remote_name(ctx)?,
    };

    let output = gitcmd::run_capture(&ctx.main_root, &["fetch", "--prune", &remote_name])?;

    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    if !output.status.success() {
        let trimmed = combined.trim();
        return Err(Error::GitCommand {
            args: format!("fetch --prune {remote_name}"),
            status: output.status.to_string(),
            stderr: if trimmed.is_empty() {
                "(no output)".to_string()
            } else {
                trimmed.to_string()
            },
        });
    }

    Ok(FetchOutcome {
        updated_refs: count_updated_refs(&combined),
        remote: remote_name,
    })
}

/// `origin` if configured, else the first remote name alphabetically.
/// Reads `[remote "..."]` directly from `<git_dir>/config` to avoid opening
/// `git2`, falling back to `git2` when `include`/`includeIf`,
/// `extensions.worktreeConfig`, legacy `[remote.name]` syntax, or no local
/// remotes are present.
fn default_remote_name(ctx: &RepoContext) -> Result<String> {
    let mut names = match fast_remote_names_from_config(&ctx.git_dir.join("config")) {
        Some(names) => names,
        None => {
            let git_repo = ctx.open_main()?;
            git_repo
                .remotes()?
                .iter()
                .filter_map(|entry| entry.ok().flatten())
                .map(str::to_owned)
                .collect()
        }
    };
    if names.iter().any(|n| n == "origin") {
        return Ok("origin".to_string());
    }
    names.sort();
    names
        .into_iter()
        .next()
        .ok_or_else(|| Error::Other("this repository has no configured remotes".to_string()))
}

fn fast_remote_names_from_config(config_path: &Path) -> Option<Vec<String>> {
    let contents = std::fs::read_to_string(config_path).ok()?;
    parse_remote_names_from_git_config(&contents)
}

/// Fast parser for `[remote "<name>"]` sections in a `.git/config` file.
/// Only counts a remote when it defines `url` or `pushurl`, matching
/// `libgit2::Repository::remotes()`.
///
/// Returns `None` whenever the file uses includes, worktreeConfig, or syntax
/// we prefer to delegate to `git2`, or when no remotes are found locally.
/// Caveat: this reads only `<git_dir>/config`, so a remote defined solely in
/// global/system git config is only seen when the repo has no local remotes
/// (which falls back to `git2`).
fn parse_remote_names_from_git_config(contents: &str) -> Option<Vec<String>> {
    enum Section {
        Other,
        Extensions,
        Remote(String),
    }

    let mut section = Section::Other;
    let mut names: Vec<String> = Vec::new();
    let mut in_continuation = false;

    for raw_line in contents.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if in_continuation {
            in_continuation = ends_with_unescaped_backslash(line);
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[') {
            let (header, after) = split_section_header(rest)?;
            let after_trimmed = after.trim_start();
            if !after_trimmed.is_empty()
                && !after_trimmed.starts_with('#')
                && !after_trimmed.starts_with(';')
            {
                // Inline key-value after `[section]` — fall back to git2.
                return None;
            }
            let name_end = header
                .find(|c: char| c.is_ascii_whitespace() || c == '.')
                .unwrap_or(header.len());
            let sec_name = &header[..name_end];
            let sec_rest = &header[name_end..];
            if sec_name.eq_ignore_ascii_case("include")
                || sec_name.eq_ignore_ascii_case("includeif")
            {
                return None;
            } else if sec_name.eq_ignore_ascii_case("extensions") {
                section = Section::Extensions;
            } else if sec_name.eq_ignore_ascii_case("remote") {
                if sec_rest.starts_with('.') {
                    // Legacy `[remote.name]` syntax — fall back to git2.
                    return None;
                }
                let sub = parse_quoted_subsection(sec_rest.trim())?;
                section = Section::Remote(sub);
            } else {
                section = Section::Other;
            }
        } else {
            let key_end = trimmed
                .find(|c: char| c == '=' || c.is_ascii_whitespace() || c == '#' || c == ';')
                .unwrap_or(trimmed.len());
            let key = &trimmed[..key_end];
            match &section {
                Section::Extensions if key.eq_ignore_ascii_case("worktreeconfig") => {
                    return None;
                }
                Section::Remote(name)
                    if (key.eq_ignore_ascii_case("url") || key.eq_ignore_ascii_case("pushurl"))
                        && !names.iter().any(|existing| existing == name) =>
                {
                    names.push(name.clone());
                }
                _ => {}
            }
            in_continuation = ends_with_unescaped_backslash(trimmed);
        }
    }

    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

fn ends_with_unescaped_backslash(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Split `header]rest` respecting double quotes and backslash escapes inside
/// the subsection name.
fn split_section_header(s: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ']' if !in_quotes => return Some((&s[..idx], &s[idx + 1..])),
            _ => {}
        }
    }
    None
}

fn parse_quoted_subsection(s: &str) -> Option<String> {
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let next = chars.next()?;
            out.push(next);
        } else if ch == '"' {
            return None;
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Count of ` -> ` lines in `git fetch` output: git prints one such line per
/// ref it creates, updates, or deletes, so this is a heuristic, not an exact
/// per-ref diff.
fn count_updated_refs(output: &str) -> usize {
    output.lines().filter(|line| line.contains(" -> ")).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};
    use std::path::PathBuf;

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        (tmp, main)
    }

    #[test]
    fn count_updated_refs_counts_arrow_lines_only() {
        let output = "\
From github.com:owner/repo
   1234abc..5678def  main       -> origin/main
 * [new branch]      feat       -> origin/feat
 - [deleted]         (none)     -> origin/old
Fetching origin
";
        assert_eq!(count_updated_refs(output), 3);
    }

    #[test]
    fn count_updated_refs_is_honestly_zero_when_nothing_changed() {
        assert_eq!(count_updated_refs("From github.com:owner/repo\n"), 0);
        assert_eq!(count_updated_refs(""), 0);
    }

    #[test]
    fn default_remote_name_prefers_origin() {
        let (_tmp, main) = fixture();
        git(
            &main,
            &[
                "remote",
                "add",
                "zzz-other",
                "https://example.invalid/z.git",
            ],
        );
        git(
            &main,
            &["remote", "add", "origin", "https://example.invalid/o.git"],
        );
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        assert_eq!(default_remote_name(&ctx).unwrap(), "origin");
    }

    #[test]
    fn default_remote_name_falls_back_to_first_alphabetically() {
        let (_tmp, main) = fixture();
        git(
            &main,
            &["remote", "add", "zzz", "https://example.invalid/z.git"],
        );
        git(
            &main,
            &["remote", "add", "aaa", "https://example.invalid/a.git"],
        );
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        assert_eq!(default_remote_name(&ctx).unwrap(), "aaa");
    }

    #[test]
    fn default_remote_name_errors_clearly_with_no_remotes() {
        let (_tmp, main) = fixture();
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let err = default_remote_name(&ctx).unwrap_err();
        assert!(err.to_string().contains("no configured remotes"), "{err}");
    }

    #[test]
    fn fetch_from_a_local_path_remote_succeeds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let origin = tmp.path().join("origin");
        let clone = tmp.path().join("clone");
        init_repo(&origin);
        git(
            tmp.path(),
            &["clone", origin.to_str().unwrap(), clone.to_str().unwrap()],
        );
        crate::testgit::commit_file(&origin, "from-origin.txt");

        let ctx = crate::repo::discover(Some(&clone)).unwrap();
        let outcome = fetch(&ctx, None).unwrap();
        assert_eq!(outcome.remote, "origin");
        assert!(outcome.updated_refs >= 1, "{outcome:?}");
    }

    #[test]
    fn fast_remote_parser_reads_remotes_and_falls_back_on_includes() {
        let cfg = "\
# comment
[core]
\trepositoryformatversion = 0
[remote \"upstream\"]
\turl = https://example.invalid/up.git
\tfetch = +refs/heads/*:refs/remotes/upstream/*
[REMOTE \"origin\"] ; inline comment
\tURL = https://example.invalid/o.git
";
        let names = parse_remote_names_from_git_config(cfg).unwrap();
        assert_eq!(names, ["upstream", "origin"]);

        // Includes trigger git2 fallback
        let with_include = format!("{cfg}\n[include]\n\tpath = extra.cfg\n");
        assert_eq!(parse_remote_names_from_git_config(&with_include), None);

        let with_include_if = format!("{cfg}\n[includeIf \"gitdir:/tmp/\"]\n\tpath = extra.cfg\n");
        assert_eq!(parse_remote_names_from_git_config(&with_include_if), None);

        // extensions.worktreeConfig triggers git2 fallback
        let with_wt_cfg = format!("{cfg}\n[extensions]\n\tworktreeConfig = true\n");
        assert_eq!(parse_remote_names_from_git_config(&with_wt_cfg), None);

        // Empty remote section (no url/pushurl) -> None
        assert_eq!(
            parse_remote_names_from_git_config("[remote \"empty\"]\n\tprune = true\n"),
            None
        );

        // Matches libgit2::Repository::remotes(): fetch-only sections are
        // ignored, while pushurl-only sections are included.
        let keyed = "\
[remote \"fetchonly\"]
\tfetch = +refs/heads/*:refs/remotes/fetchonly/*
[remote \"pushonly\"]
\tpushurl = https://example.invalid/push.git
";
        assert_eq!(
            parse_remote_names_from_git_config(keyed),
            Some(vec!["pushonly".to_string()])
        );
        assert_eq!(
            parse_remote_names_from_git_config(
                "[remote \"fetchonly\"]\n\tfetch = +refs/heads/*:refs/remotes/fetchonly/*\n"
            ),
            None
        );
    }

    #[test]
    fn fast_remote_parser_matches_libgit2_for_fetch_only_and_pushurl_only() {
        let (_tmp, main) = fixture();
        let cfg_path = main.join(".git/config");
        let mut cfg = std::fs::read_to_string(&cfg_path).unwrap();
        cfg.push_str(
            "\n[remote \"aaa-fetchonly\"]\n\tfetch = +refs/heads/*:refs/remotes/aaa-fetchonly/*\n\
             [remote \"zzz-pushonly\"]\n\tpushurl = https://example.invalid/push.git\n",
        );
        std::fs::write(&cfg_path, cfg).unwrap();

        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let git2_names: Vec<String> = ctx
            .open_main()
            .unwrap()
            .remotes()
            .unwrap()
            .iter()
            .filter_map(|e| e.ok().flatten())
            .map(str::to_owned)
            .collect();
        let fast_names = fast_remote_names_from_config(&cfg_path).unwrap();
        assert_eq!(fast_names, ["zzz-pushonly"]);
        assert_eq!(fast_names, git2_names);
        assert_eq!(default_remote_name(&ctx).unwrap(), "zzz-pushonly");
    }

    #[test]
    fn default_remote_name_falls_back_to_git2_for_include_path() {
        let (tmp, main) = fixture();
        let extra = tmp.path().join("extra.gitconfig");
        std::fs::write(
            &extra,
            "[remote \"origin\"]\n\turl = https://example.invalid/included.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
        )
        .unwrap();
        let cfg_path = main.join(".git/config");
        let mut cfg = std::fs::read_to_string(&cfg_path).unwrap();
        // Git reads `\` in a config value as an escape, so Windows paths need `/`.
        let extra = extra.display().to_string().replace('\\', "/");
        cfg.push_str(&format!("\n[include]\n\tpath = {extra}\n"));
        std::fs::write(&cfg_path, cfg).unwrap();

        assert_eq!(fast_remote_names_from_config(&cfg_path), None);
        let ctx = crate::repo::discover(Some(&main)).unwrap();
        assert_eq!(default_remote_name(&ctx).unwrap(), "origin");
    }
}
