//! Repository discovery.
//!
//! Resolves the MAIN working tree from any starting directory — including
//! from inside a linked worktree or any subdirectory of one. All returned
//! paths are canonicalized so that e.g. macOS `/tmp` and `/private/tmp`
//! compare equal.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Resolved repository context. Holds paths only (git2::Repository is not
/// Sync; callers open repositories on demand, per thread).
#[derive(Debug, Clone)]
pub struct RepoContext {
    /// Absolute path to the MAIN working tree root (not a linked worktree).
    pub main_root: PathBuf,
    /// Absolute path to the main repository's .git directory (common dir).
    pub git_dir: PathBuf,
    /// Directory name of the main working tree (used as {repo} in templates).
    pub repo_name: String,
}

impl RepoContext {
    /// Open a git2 Repository for the main working tree.
    pub fn open_main(&self) -> Result<git2::Repository> {
        Ok(git2::Repository::open(&self.main_root)?)
    }
}

/// Discover the repository from `start` (or the current directory), resolving
/// to the MAIN working tree even when invoked from inside a linked worktree or
/// any subdirectory. Errors: RepoNotFound, BareRepo.
pub fn discover(start: Option<&Path>) -> Result<RepoContext> {
    discover_with_current_root(start).map(|(ctx, _)| ctx)
}

/// Discover the repository together with the canonical root of the specific
/// working tree (main or linked) containing `start`.
///
/// Uses a pure-filesystem upward walk for normal repositories and linked
/// worktrees, avoiding `libgit2` repository opens and config parsing on the
/// hot path. Falls back to `git2::Repository::discover` when git environment
/// overrides are present, when a directory looks bare or inside `.git/`, or
/// for non-standard `.git` files (such as submodules or `--separate-git-dir`).
pub(crate) fn discover_with_current_root(
    start: Option<&Path>,
) -> Result<(RepoContext, Option<PathBuf>)> {
    let start_path = match start {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };

    if has_git_discovery_env() {
        return discover_via_git2(&start_path);
    }

    match discover_fast_path(&start_path, current_euid()) {
        FastDiscover::Found(ctx, cur) => Ok((ctx, cur)),
        FastDiscover::NotFound => Err(Error::RepoNotFound(start_path)),
        FastDiscover::Fallback => {
            // libgit2 walks up from the path as written, which misses the
            // repository behind a symlinked directory. The fast path resolves
            // that itself, but on Windows it always falls back.
            #[cfg(windows)]
            let start_path = canonicalize_lossy(&start_path);
            discover_via_git2(&start_path)
        }
    }
}

enum FastDiscover {
    Found(RepoContext, Option<PathBuf>),
    NotFound,
    Fallback,
}

fn discover_fast_path(start_path: &Path, expected_uid: u32) -> FastDiscover {
    let Ok(canon_start) = crate::platform::canonicalize(start_path) else {
        return FastDiscover::Fallback;
    };
    if !canon_start.is_dir() {
        return FastDiscover::Fallback;
    }

    for dir in canon_start.ancestors() {
        let dot_git = dir.join(".git");
        if let Ok(sym_meta) = std::fs::symlink_metadata(&dot_git) {
            let is_symlink = sym_meta.file_type().is_symlink();
            let meta = if is_symlink {
                std::fs::metadata(&dot_git).ok()
            } else {
                Some(sym_meta)
            };

            if let Some(meta) = meta {
                if meta.is_dir() {
                    if dot_git.join("HEAD").is_file() {
                        if dot_git.join("commondir").is_file() {
                            return FastDiscover::Fallback;
                        }
                        if dot_git.join("objects").is_dir() && dot_git.join("refs").is_dir() {
                            let git_dir = if is_symlink {
                                canonicalize_lossy(&dot_git)
                            } else {
                                dot_git.clone()
                            };
                            if !check_owner_uid(dir, expected_uid)
                                || !check_owner_uid(&dot_git, expected_uid)
                                || !check_owner_uid(&git_dir, expected_uid)
                                || has_core_worktree_config(&git_dir)
                            {
                                return FastDiscover::Fallback;
                            }
                            let main_root = dir.to_path_buf();
                            let current_root = Some(main_root.clone());
                            return FastDiscover::Found(
                                build_context(main_root, git_dir),
                                current_root,
                            );
                        }
                    }
                } else if meta.is_file() {
                    if let Some(gitdir_path) = parse_gitdir_file(&dot_git, dir) {
                        if let Some(common_path) = read_commondir(&gitdir_path) {
                            if gitdir_path.join("HEAD").is_file() {
                                let git_dir = canonicalize_lossy(&common_path);
                                if git_dir.join("HEAD").is_file()
                                    && git_dir.join("objects").is_dir()
                                    && git_dir.join("refs").is_dir()
                                {
                                    if !check_owner_uid(dir, expected_uid)
                                        || !check_owner_uid(&dot_git, expected_uid)
                                        || !check_owner_uid(&gitdir_path, expected_uid)
                                        || !check_owner_uid(&git_dir, expected_uid)
                                        || has_core_worktree_config(&git_dir)
                                    {
                                        return FastDiscover::Fallback;
                                    }
                                    let Some(main_root) = git_dir.parent().map(Path::to_path_buf)
                                    else {
                                        return FastDiscover::Fallback;
                                    };
                                    let current_root = Some(dir.to_path_buf());
                                    return FastDiscover::Found(
                                        build_context(main_root, git_dir),
                                        current_root,
                                    );
                                }
                            }
                        }
                    }
                    // Submodule, `--separate-git-dir`, or broken `.git` file:
                    // delegate to libgit2 for exact compatibility.
                    return FastDiscover::Fallback;
                }
            }
        }

        // Bare repository root or invocation from inside `.git/` / `.git/worktrees/<name>`:
        // preserve exact `Error::BareRepo` and inside-`.git` behavior via libgit2.
        if dir.join("HEAD").is_file()
            && (dir.join("objects").is_dir() || dir.join("commondir").is_file())
        {
            return FastDiscover::Fallback;
        }
    }

    FastDiscover::NotFound
}

#[cfg(unix)]
fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn current_euid() -> u32 {
    0
}

/// Verify that `path` (and its target when a symlink) is owned by `expected_uid`
/// (CVE-2022-24765). Returns `false` on mismatch or metadata failure so callers
/// fall back to `libgit2`, which enforces `safe.directory`.
#[cfg(unix)]
pub(crate) fn check_owner_uid(path: &Path, expected_uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(sym_meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if sym_meta.uid() != expected_uid {
        return false;
    }
    if sym_meta.file_type().is_symlink() {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if meta.uid() != expected_uid {
            return false;
        }
    }
    true
}

#[cfg(not(unix))]
pub(crate) fn check_owner_uid(_path: &Path, _expected_uid: u32) -> bool {
    false
}

/// Return `true` if `<git_dir>/config` sets `core.worktree` (or cannot be read),
/// signaling the caller to fall back to `libgit2`.
fn has_core_worktree_config(git_dir: &Path) -> bool {
    let bytes = match std::fs::read(git_dir.join("config")) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };

    let mut in_core = false;
    for raw_line in bytes.split(|&b| b == b'\n') {
        let mut line = trim_ascii_bytes(raw_line);
        if line.is_empty() || line[0] == b'#' || line[0] == b';' {
            continue;
        }
        if line[0] == b'[' {
            let Some(close) = line.iter().position(|&b| b == b']') else {
                continue;
            };
            let header = trim_ascii_bytes(&line[1..close]);
            in_core = header.eq_ignore_ascii_case(b"core");
            line = trim_ascii_bytes(&line[close + 1..]);
            if line.is_empty() || line[0] == b'#' || line[0] == b';' {
                continue;
            }
        }
        if in_core {
            let key = match line.iter().position(|&b| b == b'=') {
                Some(eq) => trim_ascii_bytes(&line[..eq]),
                None => trim_ascii_bytes(line),
            };
            if key.eq_ignore_ascii_case(b"worktree") {
                return true;
            }
        }
    }
    false
}

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn has_git_discovery_env() -> bool {
    std::env::var_os("GIT_DIR").is_some()
        || std::env::var_os("GIT_WORK_TREE").is_some()
        || std::env::var_os("GIT_CEILING_DIRECTORIES").is_some()
}

fn discover_via_git2(start_path: &Path) -> Result<(RepoContext, Option<PathBuf>)> {
    let repo = git2::Repository::discover(start_path)
        .map_err(|_| Error::RepoNotFound(start_path.to_path_buf()))?;

    let (main_root, git_dir, current_root) = if repo.is_worktree() {
        // For a linked worktree, the common dir is the main repository's
        // .git directory; the main working tree root is its parent.
        let git_dir = canonicalize_lossy(repo.commondir());
        let main_root = git_dir.parent().ok_or(Error::BareRepo)?.to_path_buf();
        let current_root = repo.workdir().map(canonicalize_lossy);
        (main_root, git_dir, current_root)
    } else {
        let workdir = repo.workdir().ok_or(Error::BareRepo)?;
        let main_root = canonicalize_lossy(workdir);
        let git_dir = canonicalize_lossy(repo.commondir());
        (main_root.clone(), git_dir, Some(main_root))
    };

    Ok((build_context(main_root, git_dir), current_root))
}

fn build_context(main_root: PathBuf, git_dir: PathBuf) -> RepoContext {
    let repo_name = main_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());

    RepoContext {
        main_root,
        git_dir,
        repo_name,
    }
}

/// Parse a `.git` file containing `gitdir: <path>`, resolving relative paths
/// against `worktree_dir`.
pub(crate) fn parse_gitdir_file(dot_git: &Path, worktree_dir: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(dot_git).ok()?;
    let first_line = content.lines().next()?;
    let raw = first_line.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(resolve_relative(worktree_dir, raw))
}

/// Read `<gitdir>/commondir`, resolving relative paths against `gitdir`.
pub(crate) fn read_commondir(gitdir: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let raw = content.trim();
    if raw.is_empty() {
        return None;
    }
    Some(resolve_relative(gitdir, raw))
}

pub(crate) fn resolve_relative(base: &Path, target: &str) -> PathBuf {
    let path = crate::platform::native_path(target);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

/// Canonicalize when possible (resolves macOS `/tmp` vs `/private/tmp`,
/// symlinks, and `..` segments); returns the path unchanged when the file
/// does not exist or canonicalization fails.
pub fn canonicalize_lossy(path: &Path) -> PathBuf {
    crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};
    use std::fs;

    #[test]
    fn discovers_from_main_root() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let ctx = discover(Some(&main)).unwrap();
        let canon = crate::platform::canonicalize(&main).unwrap();
        assert_eq!(ctx.main_root, canon);
        assert_eq!(
            ctx.git_dir,
            crate::platform::canonicalize(&main.join(".git")).unwrap()
        );
        assert_eq!(ctx.repo_name, "main");
        ctx.open_main().unwrap();
    }

    #[test]
    fn discovers_from_subdirectory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let sub = main.join("a").join("b");
        fs::create_dir_all(&sub).unwrap();

        let ctx = discover(Some(&sub)).unwrap();
        assert_eq!(ctx.main_root, crate::platform::canonicalize(&main).unwrap());
    }

    #[test]
    fn discovers_main_from_linked_worktree() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let wt = tmp.path().join("wts").join("feat");
        git(
            &main,
            &["worktree", "add", "-b", "feat", wt.to_str().unwrap()],
        );

        // From the worktree root.
        let ctx = discover(Some(&wt)).unwrap();
        assert_eq!(ctx.main_root, crate::platform::canonicalize(&main).unwrap());
        assert_eq!(ctx.repo_name, "main");
        assert_eq!(
            ctx.git_dir,
            crate::platform::canonicalize(&main.join(".git")).unwrap()
        );

        // From a subdirectory inside the worktree.
        let sub = wt.join("nested").join("dir");
        fs::create_dir_all(&sub).unwrap();
        let ctx = discover(Some(&sub)).unwrap();
        assert_eq!(ctx.main_root, crate::platform::canonicalize(&main).unwrap());
    }

    #[test]
    fn bare_repository_is_rejected() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bare = tmp.path().join("bare.git");
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare"]);

        let err = discover(Some(&bare)).unwrap_err();
        assert!(matches!(err, Error::BareRepo), "got: {err}");
    }

    #[test]
    fn missing_repository_is_reported() {
        let tmp = tempfile::TempDir::new().unwrap();
        let err = discover(Some(tmp.path())).unwrap_err();
        assert!(matches!(err, Error::RepoNotFound(_)), "got: {err}");
    }

    #[test]
    fn discover_with_current_root_handles_linked_nested_and_symlinked_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let canon_main = crate::platform::canonicalize(&main).unwrap();

        let (ctx, cur) = discover_with_current_root(Some(&main)).unwrap();
        assert_eq!(ctx.main_root, canon_main);
        assert_eq!(cur.as_deref(), Some(canon_main.as_path()));

        // Linked worktree outside main.
        let wt = tmp.path().join("wts").join("feat");
        git(
            &main,
            &["worktree", "add", "-b", "feat", wt.to_str().unwrap()],
        );
        let sub = wt.join("a").join("b");
        fs::create_dir_all(&sub).unwrap();
        let canon_wt = crate::platform::canonicalize(&wt).unwrap();

        let (ctx, cur) = discover_with_current_root(Some(&sub)).unwrap();
        assert_eq!(ctx.main_root, canon_main);
        assert_eq!(cur.as_deref(), Some(canon_wt.as_path()));

        // Nested linked worktree inside main (e.g. `.claude/worktrees/agent`).
        let nested = main.join(".claude").join("worktrees").join("agent");
        git(
            &main,
            &["worktree", "add", "-b", "agent", nested.to_str().unwrap()],
        );
        let nested_sub = nested.join("deep");
        fs::create_dir_all(&nested_sub).unwrap();
        let canon_nested = crate::platform::canonicalize(&nested).unwrap();

        let (ctx, cur) = discover_with_current_root(Some(&nested_sub)).unwrap();
        assert_eq!(ctx.main_root, canon_main);
        assert_eq!(cur.as_deref(), Some(canon_nested.as_path()));

        // Symlink pointing into a linked worktree subdir resolves cleanly.
        let link = tmp.path().join("sym-sub");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sub, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&sub, &link).unwrap();
        let (ctx, cur) = discover_with_current_root(Some(&link)).unwrap();
        assert_eq!(ctx.main_root, canon_main);
        assert_eq!(cur.as_deref(), Some(canon_wt.as_path()));
    }

    #[test]
    fn discover_handles_inside_dot_git_bare_subdirs_and_missing_paths() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        // Inside `.git/objects` falls back to git2 and preserves its exact result.
        let inside_git = main.join(".git").join("objects");
        let via_discover = discover_with_current_root(Some(&inside_git));
        let via_git2 = discover_via_git2(&inside_git);
        assert_eq!(via_discover.is_ok(), via_git2.is_ok());
        if let (Ok((c1, r1)), Ok((c2, r2))) = (via_discover, via_git2) {
            assert_eq!(c1.main_root, c2.main_root);
            assert_eq!(c1.git_dir, c2.git_dir);
            assert_eq!(r1, r2);
        }

        // Subdirectory of a bare repository still yields Error::BareRepo.
        let bare = tmp.path().join("bare.git");
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare"]);
        let bare_refs = bare.join("refs");
        let err = discover(Some(&bare_refs)).unwrap_err();
        assert!(matches!(err, Error::BareRepo), "got: {err}");

        // Non-existent start path yields Error::RepoNotFound.
        let err = discover(Some(&tmp.path().join("does-not-exist"))).unwrap_err();
        assert!(matches!(err, Error::RepoNotFound(_)), "got: {err}");
    }

    // Windows has no owner-uid check: the fast path always defers to libgit2
    // there, so the uid-based expectations only exist on Unix.
    #[cfg(unix)]
    #[test]
    fn fast_path_rejects_uid_mismatch_and_triggers_fallback() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let euid = current_euid();
        let wrong_uid = euid.wrapping_add(1);

        assert!(check_owner_uid(&main, euid));
        assert!(!check_owner_uid(&main, wrong_uid));
        assert!(!check_owner_uid(&main.join(".git"), wrong_uid));

        // Normal repo with mismatched UID must fall back to git2.
        assert!(matches!(
            discover_fast_path(&main, wrong_uid),
            FastDiscover::Fallback
        ));
        assert!(matches!(
            discover_fast_path(&main, euid),
            FastDiscover::Found(_, _)
        ));

        // Linked worktree with mismatched UID must also fall back to git2.
        let wt = tmp.path().join("wts").join("feat");
        git(
            &main,
            &["worktree", "add", "-b", "feat", wt.to_str().unwrap()],
        );
        assert!(matches!(
            discover_fast_path(&wt, wrong_uid),
            FastDiscover::Fallback
        ));
        assert!(matches!(
            discover_fast_path(&wt, euid),
            FastDiscover::Found(_, _)
        ));
    }

    #[test]
    fn fast_path_requires_refs_dir_and_falls_back_on_core_worktree() {
        let tmp = tempfile::TempDir::new().unwrap();
        let fake = tmp.path().join("fake");
        fs::create_dir_all(fake.join(".git").join("objects")).unwrap();
        fs::write(fake.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();

        // Without `refs/`, `.git` is not a valid git directory.
        assert!(matches!(
            discover_fast_path(&fake, current_euid()),
            FastDiscover::NotFound
        ));

        // Adding `core.worktree` to a real repo forces fallback to libgit2.
        let main = tmp.path().join("main");
        init_repo(&main);
        let alt_wt = tmp.path().join("alt-wt");
        fs::create_dir_all(&alt_wt).unwrap();
        git(
            &main,
            &["config", "core.worktree", alt_wt.to_str().unwrap()],
        );
        assert!(has_core_worktree_config(&main.join(".git")));
        assert!(matches!(
            discover_fast_path(&main, current_euid()),
            FastDiscover::Fallback
        ));
    }
}
