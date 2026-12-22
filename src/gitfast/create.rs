//! Native worktree creation fast path with subtree-level APFS CoW cloning
//! (macOS), direct ODB blob materialization, and binary v2 Git index + `TREE`
//! cache-tree generation.
//!
//! Any unsupported repository configuration, hook, attribute transform,
//! submodule/gitlink, or unusual edge case returns
//! [`NativeCreateOutcome::Fallback`] BEFORE mutating the repository so the
//! caller falls back cleanly to `gitcmd::worktree_add*`.

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use super::config::RepoConfig;
use super::{from_git2_oid, to_git2_oid, Oid20};
use crate::error::{Error, Result};
use crate::repo::RepoContext;

/// Empty Git tree OID (`4b825dc642cb6eb9a060e54bf8d69288fbee4904`).
const EMPTY_TREE_OID: Oid20 = [
    0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6, 0x92, 0x88,
    0xfb, 0xee, 0x49, 0x04,
];

/// Fan out ODB blob materialization across rayon when at least this many
/// individual files are written from the ODB.
const PARALLEL_FILE_THRESHOLD: usize = 64;

/// On macOS, use per-file `clonefile` for clean tracked files not covered by a
/// `pure_tracked` directory only when the file is at least this large (below
/// this size, ODB write avoids per-file `clonefile` syscall overhead).
#[cfg(target_os = "macos")]
const PER_FILE_COW_MIN_BYTES: u32 = 64 * 1024;

/// Creation mode requested by `commands::add`.
pub(crate) enum CreateMode<'a> {
    NewBranch { branch: &'a str },
    ExistingBranch { branch: &'a str },
    Detached,
}

/// Outcome of attempting native worktree creation.
pub(crate) enum NativeCreateOutcome {
    /// Worktree was created natively; carries the allocated registry name and
    /// canonicalized destination path.
    Created {
        wt_name: String,
        canon_dest: PathBuf,
    },
    /// A safety gate condition or unsupported feature was encountered; caller
    /// should invoke `gitcmd::worktree_add*`.
    Fallback,
}

/// Attempt to create a linked worktree natively without spawning `git`.
///
/// `target_oid` is the commit OID to check out, and `upstream_shorthand` is
/// the optional remote-tracking upstream (e.g. `"origin/main"`) to configure
/// on a newly created branch when `branch.autoSetupMerge` permits.
pub(crate) fn try_create_worktree(
    ctx: &RepoContext,
    repo: &git2::Repository,
    repo_cfg: &RepoConfig,
    dest: &Path,
    mode: CreateMode<'_>,
    target_oid: git2::Oid,
    upstream_shorthand: Option<&str>,
) -> Result<NativeCreateOutcome> {
    let Some(gate) = check_safety_gate(ctx, repo, repo_cfg, &mode, upstream_shorthand) else {
        return Ok(NativeCreateOutcome::Fallback);
    };

    // Validate destination leaf name early (needed for `<git_dir>/worktrees/<name>`).
    let Some(base_wt_name) = dest.file_name().and_then(|n| n.to_str()) else {
        return Ok(NativeCreateOutcome::Fallback);
    };
    if !is_safe_worktree_name(base_wt_name) {
        return Ok(NativeCreateOutcome::Fallback);
    }

    // Validate new branch name before touching disk; invalid names fall back so
    // `git` prints its canonical error message.
    if let CreateMode::NewBranch { branch } = mode {
        if !git2::Branch::name_is_valid(branch).unwrap_or(false) {
            return Ok(NativeCreateOutcome::Fallback);
        }
    }

    let Ok(target_commit) = repo.find_commit(target_oid) else {
        return Ok(NativeCreateOutcome::Fallback);
    };
    let Ok(target_tree) = target_commit.tree() else {
        return Ok(NativeCreateOutcome::Fallback);
    };
    let Some(target_tree_oid) = from_git2_oid(target_tree.id()) else {
        return Ok(NativeCreateOutcome::Fallback);
    };
    let Some(target_commit_oid20) = from_git2_oid(target_oid) else {
        return Ok(NativeCreateOutcome::Fallback);
    };

    // Load main index (read-only) for fast tree loading AND macOS CoW matching.
    let main_index = MainIndex::load(&ctx.git_dir);

    let Some(target) = build_target_tree(repo, &target_tree, target_tree_oid, main_index.as_ref())
    else {
        return Ok(NativeCreateOutcome::Fallback);
    };

    let dir_tree = DirTree::build(&target.entries);

    // Pre-compute canonical destination path (parent may not exist yet).
    let preview_canon_dest = canonicalize_future_path(dest);

    // On macOS, classify `pure_tracked` subtrees and clean individual files in
    // `main_root` BEFORE mutating anything on disk.
    #[cfg(target_os = "macos")]
    let classification = main_index.as_ref().map(|idx| {
        classify_main_tree(
            &ctx.main_root,
            &preview_canon_dest,
            &dir_tree,
            &target.entries,
            target.matches_main_index,
            idx,
        )
    });

    // --- Begin mutations under RollbackGuard ---
    // Any I/O or validation error after mutations have started (except
    // `DestinationExists`) rolls back via `RollbackGuard` and returns
    // `Fallback` so `git worktree add` retries cleanly.
    match execute_mutations(
        ctx,
        repo,
        dest,
        &preview_canon_dest,
        base_wt_name,
        mode,
        &target_commit,
        target_commit_oid20,
        upstream_shorthand,
        &gate,
        &target,
        &dir_tree,
        #[cfg(target_os = "macos")]
        classification.as_ref(),
    ) {
        Ok(outcome) => Ok(outcome),
        Err(Error::DestinationExists(path)) => Err(Error::DestinationExists(path)),
        Err(_) => Ok(NativeCreateOutcome::Fallback),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_mutations(
    ctx: &RepoContext,
    repo: &git2::Repository,
    dest: &Path,
    preview_canon_dest: &Path,
    base_wt_name: &str,
    mode: CreateMode<'_>,
    target_commit: &git2::Commit<'_>,
    target_commit_oid20: Oid20,
    upstream_shorthand: Option<&str>,
    gate: &SafetyGate,
    target: &TargetTree,
    dir_tree: &DirTree,
    #[cfg(target_os = "macos")] classification: Option<&Classification>,
) -> Result<NativeCreateOutcome> {
    let mut guard = RollbackGuard::new(ctx.git_dir.clone());

    // 1. Allocate unique `<git_dir>/worktrees/<wt_name>` atomically, and
    //    immediately protect it with `locked` + `gitdir` so concurrent
    //    `git worktree prune` / `worktree_prune_native` cannot delete it
    //    mid-checkout.
    let (wt_name, admin_dir) = allocate_admin_dir(&ctx.git_dir, base_wt_name)?;
    guard.admin_dir = Some(admin_dir.clone());

    let locked_path = admin_dir.join("locked");
    write_file_bytes(&locked_path, b"initializing\n")?;
    let mut init_gitdir = Vec::with_capacity(preview_canon_dest.as_os_str().len() + 6);
    init_gitdir.extend_from_slice(preview_canon_dest.as_os_str().as_bytes());
    init_gitdir.extend_from_slice(b"/.git\n");
    write_file_bytes(&admin_dir.join("gitdir"), &init_gitdir)?;

    // 2. Create branch ref (and optional upstream tracking) for NewBranch.
    if let CreateMode::NewBranch { branch } = mode {
        let mut new_branch = match repo.branch(branch, target_commit, false) {
            Ok(b) => b,
            Err(_) => {
                // D/F conflict, race, or invalid ref: roll back admin_dir and
                // delegate to `git` for exact error reporting.
                return Ok(NativeCreateOutcome::Fallback);
            }
        };
        guard.created_branch = Some(branch.to_string());

        if gate.allow_auto_setup_merge {
            if let Some(up) = upstream_shorthand {
                if new_branch.set_upstream(Some(up)).is_err() {
                    return Ok(NativeCreateOutcome::Fallback);
                }
            }
        }
    }

    // 3. Create destination directory atomically, retrying on ENOENT if a
    //    concurrent rmdir removed an empty parent directory.
    create_dest_dir_atomic(dest)?;
    guard.dest_dir = Some(dest.to_path_buf());
    let canon_dest = fs::canonicalize(dest).unwrap_or_else(|_| preview_canon_dest.to_path_buf());

    // 4. Materialize working tree files (subtree CoW on macOS + ODB writes) and
    //    collect real post-checkout stat metadata for every entry.
    let mut stats: Vec<Option<IndexStat>> = vec![None; target.entries.len()];

    #[cfg(target_os = "macos")]
    let file_tasks = materialize_tree_macos(
        &ctx.main_root,
        &canon_dest,
        dir_tree,
        &target.entries,
        classification,
        &mut stats,
    )?;

    #[cfg(not(target_os = "macos"))]
    let file_tasks = materialize_tree_generic(&canon_dest, dir_tree, &target.entries)?;

    materialize_file_tasks(
        ctx,
        repo,
        &canon_dest,
        &target.entries,
        &file_tasks,
        &mut stats,
    )?;

    // Ensure every single entry has real stat metadata.
    let final_stats: Vec<IndexStat> = stats
        .into_iter()
        .map(|s| s.ok_or_else(|| Error::Other("missing stat metadata after checkout".into())))
        .collect::<Result<Vec<_>>>()?;

    // 5. Write admin files + binary v2 index + `<dest>/.git`, then remove the
    //    temporary `locked` guard as the very last step.
    let index_bytes = serialize_index_v2(&target.entries, &final_stats, &target.raw_tree_ext);
    write_file_bytes(&admin_dir.join("commondir"), b"../..\n")?;

    let mut gitdir_content = Vec::with_capacity(canon_dest.as_os_str().len() + 6);
    gitdir_content.extend_from_slice(canon_dest.as_os_str().as_bytes());
    gitdir_content.extend_from_slice(b"/.git\n");
    write_file_bytes(&admin_dir.join("gitdir"), &gitdir_content)?;

    let head_content = match mode {
        CreateMode::NewBranch { branch } | CreateMode::ExistingBranch { branch } => {
            format!("ref: refs/heads/{branch}\n")
        }
        CreateMode::Detached => format!("{}\n", hex_oid(&target_commit_oid20)),
    };
    write_file_bytes(&admin_dir.join("HEAD"), head_content.as_bytes())?;
    write_file_bytes(&admin_dir.join("index"), &index_bytes)?;

    let mut dotgit_content = Vec::with_capacity(admin_dir.as_os_str().len() + 10);
    dotgit_content.extend_from_slice(b"gitdir: ");
    dotgit_content.extend_from_slice(admin_dir.as_os_str().as_bytes());
    dotgit_content.push(b'\n');
    write_file_bytes(&canon_dest.join(".git"), &dotgit_content)?;

    fs::remove_file(&locked_path)?;

    // Everything succeeded — disarm rollback!
    guard.disarm();
    Ok(NativeCreateOutcome::Created {
        wt_name,
        canon_dest,
    })
}

// ---------------------------------------------------------------------------
// Rollback guard
// ---------------------------------------------------------------------------

struct RollbackGuard {
    git_dir: PathBuf,
    dest_dir: Option<PathBuf>,
    admin_dir: Option<PathBuf>,
    created_branch: Option<String>,
    armed: bool,
}

impl RollbackGuard {
    fn new(git_dir: PathBuf) -> Self {
        Self {
            git_dir,
            dest_dir: None,
            admin_dir: None,
            created_branch: None,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(dest) = self.dest_dir.take() {
            let _ = fs::remove_dir_all(&dest);
        }
        if let Some(admin) = self.admin_dir.take() {
            let _ = fs::remove_dir_all(&admin);
        }
        if let Some(branch) = self.created_branch.take() {
            if let Ok(repo) = git2::Repository::open_bare(&self.git_dir) {
                if let Ok(mut b) = repo.find_branch(&branch, git2::BranchType::Local) {
                    let _ = b.delete();
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Section 1: Strict safety gate
// ---------------------------------------------------------------------------

struct SafetyGate {
    allow_auto_setup_merge: bool,
}

fn check_safety_gate(
    ctx: &RepoContext,
    repo: &git2::Repository,
    repo_cfg: &RepoConfig,
    mode: &CreateMode<'_>,
    upstream_shorthand: Option<&str>,
) -> Option<SafetyGate> {
    // Any Git environment override falls back to the git CLI.
    // Note: `GIT_CONFIG_GLOBAL` is intentionally supported via `repo.config()`.
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ] {
        if std::env::var_os(var).is_some() {
            return None;
        }
    }

    if repo_cfg.is_reftable || repo_cfg.is_sha256 || repo_cfg.worktree_config {
        return None;
    }

    if ctx.git_dir.join("info").join("sparse-checkout").exists() {
        return None;
    }

    let mut cfg = repo.config().ok()?;
    let snapshot = cfg.snapshot().ok()?;
    let mut entries = snapshot.entries(None).ok()?;

    let mut extensions: HashMap<String, String> = HashMap::new();
    let mut sparse_checkout: Option<String> = None;
    let mut split_index: Option<String> = None;
    let mut symlinks: Option<String> = None;
    let mut filemode: Option<String> = None;
    let mut autocrlf: Option<String> = None;
    let mut eol: Option<String> = None;
    let mut hooks_path: Option<String> = None;
    let mut attributes_file: Option<String> = None;
    let mut repo_format_version: Option<String> = None;
    let mut shared_repository: Option<String> = None;
    let mut use_relative_paths: Option<String> = None;
    let mut auto_setup_merge: Option<String> = None;
    let mut auto_setup_rebase: Option<String> = None;

    while let Some(item) = entries.next() {
        let entry = item.ok()?;
        let Ok(name) = entry.name() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let val = entry.value().unwrap_or("").to_string();

        if lower.starts_with("extensions.") {
            extensions.insert(lower, val);
        } else {
            match lower.as_str() {
                "core.sparsecheckout" => sparse_checkout = Some(val),
                "core.splitindex" => split_index = Some(val),
                "core.symlinks" => symlinks = Some(val),
                "core.filemode" => filemode = Some(val),
                "core.autocrlf" => autocrlf = Some(val),
                "core.eol" => eol = Some(val),
                "core.hookspath" => hooks_path = Some(val),
                "core.attributesfile" => attributes_file = Some(val),
                "core.repositoryformatversion" => repo_format_version = Some(val),
                "core.sharedrepository" => shared_repository = Some(val),
                "worktree.userelativepaths" => use_relative_paths = Some(val),
                "branch.autosetupmerge" => auto_setup_merge = Some(val),
                "branch.autosetuprebase" => auto_setup_rebase = Some(val),
                _ => {}
            }
        }
    }

    if let Some(ver) = repo_format_version.as_deref() {
        let parsed: u32 = ver.trim().parse().ok()?;
        if parsed > 1 {
            return None;
        }
    }

    for (ext, val) in &extensions {
        match ext.as_str() {
            "extensions.worktreeconfig" if is_git_true(val) => return None,
            "extensions.worktreeconfig" => {}
            "extensions.refstorage" if !val.eq_ignore_ascii_case("files") => return None,
            "extensions.refstorage" => {}
            "extensions.objectformat" if !val.eq_ignore_ascii_case("sha1") => return None,
            "extensions.objectformat" => {}
            "extensions.relativeworktrees" if is_git_true(val) => return None,
            "extensions.relativeworktrees" => {}
            _ => return None,
        }
    }

    if sparse_checkout.as_deref().is_some_and(is_git_true) {
        return None;
    }
    if split_index.as_deref().is_some_and(is_git_true) {
        return None;
    }
    if symlinks.as_deref().is_some_and(is_git_false) {
        return None;
    }
    if filemode.as_deref().is_some_and(is_git_false) {
        return None;
    }
    if autocrlf.as_deref().is_some_and(|v| !is_git_false(v)) {
        return None;
    }
    if eol.as_deref().is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    if shared_repository
        .as_deref()
        .is_some_and(|v| !is_git_false(v) && !v.eq_ignore_ascii_case("umask"))
    {
        return None;
    }
    if use_relative_paths.as_deref().is_some_and(is_git_true) {
        return None;
    }

    let mut allow_auto_setup_merge = true;
    if matches!(mode, CreateMode::NewBranch { .. }) {
        if let Some(rebase) = auto_setup_rebase.as_deref() {
            if !rebase.eq_ignore_ascii_case("never") && !is_git_false(rebase) {
                return None;
            }
        }
        if let Some(merge) = auto_setup_merge.as_deref() {
            if is_git_false(merge) {
                allow_auto_setup_merge = false;
            } else if is_git_true(merge) {
                allow_auto_setup_merge = true;
            } else if upstream_shorthand.is_some()
                || merge.eq_ignore_ascii_case("always")
                || merge.eq_ignore_ascii_case("inherit")
            {
                return None;
            }
        }
    }

    // Hooks check: executable `post-checkout` or `reference-transaction`.
    let hooks_dir = resolve_hooks_dir(ctx, hooks_path.as_deref())?;
    if is_executable_file(&hooks_dir.join("post-checkout"))
        || is_executable_file(&hooks_dir.join("reference-transaction"))
    {
        return None;
    }

    // Repo, global, and system gitattributes check.
    if file_triggers_attribute_transform(&ctx.git_dir.join("info").join("attributes")) {
        return None;
    }
    if let Some(global_attrs) = resolve_global_attributes_file(attributes_file.as_deref()) {
        if file_triggers_attribute_transform(&global_attrs) {
            return None;
        }
    }
    if std::env::var_os("GIT_ATTR_NOSYSTEM").is_none()
        && file_triggers_attribute_transform(Path::new("/etc/gitattributes"))
    {
        return None;
    }

    Some(SafetyGate {
        allow_auto_setup_merge,
    })
}

fn resolve_hooks_dir(ctx: &RepoContext, configured: Option<&str>) -> Option<PathBuf> {
    let Some(raw) = configured else {
        return Some(ctx.git_dir.join("hooks"));
    };
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = crate::platform::home_env()?;
        return Some(PathBuf::from(home).join(rest));
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        // Relative `core.hooksPath` can depend on the checked-out worktree; fall back to `git`.
        None
    }
}

fn resolve_global_attributes_file(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(raw) = configured {
        if raw.is_empty() {
            return None;
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return crate::platform::home_env().map(|h| PathBuf::from(h).join(rest));
        }
        return Some(PathBuf::from(raw));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("git").join("attributes"));
        }
    }
    crate::platform::home_env().map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("git")
            .join("attributes")
    })
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn file_triggers_attribute_transform(path: &Path) -> bool {
    match fs::read(path) {
        Ok(bytes) => attributes_trigger_checkout_transform(&bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true, // Fail closed on unreadable attributes file.
    }
}

/// Return `true` if a `.gitattributes` file contains any rule that alters
/// checked-out bytes (`filter`, `ident`, `eol`, `text`, `crlf`,
/// `working-tree-encoding`, or `[attr]` macros).
pub(crate) fn attributes_trigger_checkout_transform(content: &[u8]) -> bool {
    let text = String::from_utf8_lossy(content);
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("[attr]") {
            return true;
        }
        let mut tokens = line.split_whitespace();
        let _pattern = tokens.next();
        for tok in tokens {
            let bare = tok.trim_start_matches(['-', '!']);
            let key = bare.split('=').next().unwrap_or(bare);
            if matches!(
                key,
                "filter" | "ident" | "eol" | "text" | "crlf" | "working-tree-encoding"
            ) {
                return true;
            }
        }
    }
    false
}

fn is_git_true(v: &str) -> bool {
    v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("yes")
        || v.eq_ignore_ascii_case("on")
        || v == "1"
}

fn is_git_false(v: &str) -> bool {
    v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("no")
        || v.eq_ignore_ascii_case("off")
        || v == "0"
        || v.is_empty()
}

fn is_safe_worktree_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && git2::Reference::is_valid_name(&format!("refs/heads/{name}"))
}

fn is_safe_path_component(comp: &[u8]) -> bool {
    if comp.is_empty() || comp == b"." || comp == b".." || comp.contains(&0) {
        return false;
    }
    // Reject `.git` in any ASCII casing.
    if comp.eq_ignore_ascii_case(b".git") {
        return false;
    }
    true
}

fn is_safe_git_path(path: &[u8]) -> bool {
    !path.is_empty()
        && !path.starts_with(b"/")
        && !path.ends_with(b"/")
        && path.split(|&b| b == b'/').all(is_safe_path_component)
}

// ---------------------------------------------------------------------------
// Section 2: Binary Git index reader (v2/v3/v4) + TargetTree builder
// ---------------------------------------------------------------------------

struct MainIndexEntry {
    path: Vec<u8>,
    mode: u32,
    oid: Oid20,
    #[cfg(target_os = "macos")]
    ctime_sec: u32,
    #[cfg(target_os = "macos")]
    ctime_nsec: u32,
    #[cfg(target_os = "macos")]
    mtime_sec: u32,
    #[cfg(target_os = "macos")]
    mtime_nsec: u32,
    #[cfg(target_os = "macos")]
    dev: u32,
    #[cfg(target_os = "macos")]
    ino: u32,
    #[cfg(target_os = "macos")]
    file_size: u32,
}

struct MainIndex {
    entries: Vec<MainIndexEntry>,
    root_tree_oid: Option<Oid20>,
    root_entry_count: usize,
    raw_tree_ext: Option<Vec<u8>>,
    #[cfg(target_os = "macos")]
    index_mtime_sec: i64,
    #[cfg(target_os = "macos")]
    index_mtime_nsec: i64,
}

impl MainIndex {
    fn load(git_dir: &Path) -> Option<Self> {
        let index_path = git_dir.join("index");
        #[cfg(target_os = "macos")]
        let (index_mtime_sec, index_mtime_nsec) = {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::metadata(&index_path).ok()?;
            (meta.mtime(), meta.mtime_nsec())
        };

        let data = fs::read(&index_path).ok()?;
        // Minimum: 12-byte header + 20-byte SHA-1 trailer.
        if data.len() < 32 || &data[0..4] != b"DIRC" {
            return None;
        }
        let version = read_be_u32(&data, 4)?;
        if !(2..=4).contains(&version) {
            return None;
        }
        let count = read_be_u32(&data, 8)? as usize;
        let body_end = data.len() - 20;
        let mut pos = 12usize;

        let mut entries = Vec::with_capacity(count);
        let mut prev_path: Vec<u8> = Vec::new();

        for _ in 0..count {
            let entry_start = pos;
            if pos + 62 > body_end {
                return None;
            }
            #[cfg(target_os = "macos")]
            let ctime_sec = read_be_u32(&data, pos)?;
            #[cfg(target_os = "macos")]
            let ctime_nsec = read_be_u32(&data, pos + 4)?;
            #[cfg(target_os = "macos")]
            let mtime_sec = read_be_u32(&data, pos + 8)?;
            #[cfg(target_os = "macos")]
            let mtime_nsec = read_be_u32(&data, pos + 12)?;
            #[cfg(target_os = "macos")]
            let dev = read_be_u32(&data, pos + 16)?;
            #[cfg(target_os = "macos")]
            let ino = read_be_u32(&data, pos + 20)?;
            let mode = read_be_u32(&data, pos + 24)?;
            #[cfg(target_os = "macos")]
            let file_size = read_be_u32(&data, pos + 36)?;

            let mut oid = [0u8; 20];
            oid.copy_from_slice(&data[pos + 40..pos + 60]);
            let flags = read_be_u16(&data, pos + 60)?;
            pos += 62;

            let stage = (flags >> 12) & 0x3;
            if stage != 0 {
                return None;
            }
            let extended = (flags & 0x4000) != 0;
            if extended {
                if version < 3 || pos + 2 > body_end {
                    return None;
                }
                let ext_flags = read_be_u16(&data, pos)?;
                // Reject skip-worktree (0x4000) and intent-to-add (0x2000).
                if (ext_flags & 0x6000) != 0 {
                    return None;
                }
                pos += 2;
            }

            let path = if version == 4 {
                let (strip_len, next_pos) = read_v4_varint(&data, pos, body_end)?;
                pos = next_pos;
                if strip_len > prev_path.len() {
                    return None;
                }
                let nul_rel = data[pos..body_end].iter().position(|&b| b == 0)?;
                let suffix = &data[pos..pos + nul_rel];
                pos += nul_rel + 1;

                let prefix_len = prev_path.len() - strip_len;
                let mut full = Vec::with_capacity(prefix_len + suffix.len());
                full.extend_from_slice(&prev_path[..prefix_len]);
                full.extend_from_slice(suffix);
                prev_path = full.clone();
                full
            } else {
                let name_len = (flags & 0x0FFF) as usize;
                let path_bytes = if name_len < 0x0FFF {
                    if pos + name_len >= body_end {
                        return None;
                    }
                    let slice = &data[pos..pos + name_len];
                    if data[pos + name_len] != 0 {
                        return None;
                    }
                    pos += name_len;
                    slice
                } else {
                    let nul_rel = data[pos..body_end].iter().position(|&b| b == 0)?;
                    let slice = &data[pos..pos + nul_rel];
                    pos += nul_rel;
                    slice
                };
                // Advance past 1..=8 NUL padding bytes to 8-byte boundary from entry_start.
                let used = pos - entry_start;
                let pad = 8 - (used % 8);
                if pos + pad > body_end {
                    return None;
                }
                pos += pad;
                path_bytes.to_vec()
            };

            entries.push(MainIndexEntry {
                path,
                mode,
                oid,
                #[cfg(target_os = "macos")]
                ctime_sec,
                #[cfg(target_os = "macos")]
                ctime_nsec,
                #[cfg(target_os = "macos")]
                mtime_sec,
                #[cfg(target_os = "macos")]
                mtime_nsec,
                #[cfg(target_os = "macos")]
                dev,
                #[cfg(target_os = "macos")]
                ino,
                #[cfg(target_os = "macos")]
                file_size,
            });
        }

        // Parse extensions.
        let mut root_tree_oid = None;
        let mut root_entry_count = 0usize;
        let mut raw_tree_ext = None;

        while pos + 8 <= body_end {
            let sig = &data[pos..pos + 4];
            let ext_len = read_be_u32(&data, pos + 4)? as usize;
            pos += 8;
            if pos + ext_len > body_end {
                return None;
            }
            let payload = &data[pos..pos + ext_len];
            pos += ext_len;

            if sig == b"link" {
                // Split index: do not trust main index alone.
                return None;
            }
            if sig == b"TREE" {
                if let Some((oid, total)) = validate_tree_extension(payload) {
                    root_tree_oid = Some(oid);
                    root_entry_count = total;
                    raw_tree_ext = Some(payload.to_vec());
                }
            }
        }

        Some(Self {
            entries,
            root_tree_oid,
            root_entry_count,
            raw_tree_ext,
            #[cfg(target_os = "macos")]
            index_mtime_sec,
            #[cfg(target_os = "macos")]
            index_mtime_nsec,
        })
    }
}

/// Validate a Git `TREE` cache-tree extension payload, ensuring every node is
/// valid (`entry_count >= 0`) and the entire payload is consumed cleanly.
/// Returns `(root_tree_oid, root_entry_count)`.
fn validate_tree_extension(payload: &[u8]) -> Option<(Oid20, usize)> {
    fn parse_node(data: &[u8], pos: &mut usize, is_root: bool) -> Option<(Oid20, usize)> {
        let nul_rel = data[*pos..].iter().position(|&b| b == 0)?;
        let name = &data[*pos..*pos + nul_rel];
        if is_root && !name.is_empty() {
            return None;
        }
        *pos += nul_rel + 1;

        let nl_rel = data[*pos..].iter().position(|&b| b == b'\n')?;
        let header = std::str::from_utf8(&data[*pos..*pos + nl_rel]).ok()?;
        *pos += nl_rel + 1;

        let (count_str, sub_str) = header.split_once(' ')?;
        let entry_count: i64 = count_str.parse().ok()?;
        let subtrees: usize = sub_str.parse().ok()?;
        if entry_count < 0 {
            return None;
        }
        if *pos + 20 > data.len() {
            return None;
        }
        let mut oid = [0u8; 20];
        oid.copy_from_slice(&data[*pos..*pos + 20]);
        *pos += 20;

        for _ in 0..subtrees {
            parse_node(data, pos, false)?;
        }
        Some((oid, entry_count as usize))
    }

    let mut pos = 0;
    let res = parse_node(payload, &mut pos, true)?;
    if pos != payload.len() {
        return None;
    }
    Some(res)
}

fn read_v4_varint(data: &[u8], mut pos: usize, end: usize) -> Option<(usize, usize)> {
    if pos >= end {
        return None;
    }
    let mut b = data[pos];
    pos += 1;
    let mut val = (b & 0x7F) as usize;
    while (b & 0x80) != 0 {
        if pos >= end {
            return None;
        }
        b = data[pos];
        pos += 1;
        val = val.checked_add(1)?.checked_shl(7)? | ((b & 0x7F) as usize);
    }
    Some((val, pos))
}

#[inline]
fn read_be_u32(data: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

#[inline]
fn read_be_u16(data: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

struct TargetEntry {
    path: Vec<u8>,
    mode: u32,
    oid: Oid20,
}

impl TargetEntry {
    #[inline]
    fn leaf_name(&self) -> &[u8] {
        match self.path.iter().rposition(|&b| b == b'/') {
            Some(i) => &self.path[i + 1..],
            None => &self.path,
        }
    }
}

struct TargetTree {
    entries: Vec<TargetEntry>,
    raw_tree_ext: Vec<u8>,
    #[cfg(target_os = "macos")]
    matches_main_index: bool,
}

struct CacheTreeNode {
    name: Vec<u8>,
    entry_count: usize,
    tree_oid: Oid20,
    children: Vec<CacheTreeNode>,
}

fn build_target_tree(
    repo: &git2::Repository,
    target_tree: &git2::Tree<'_>,
    target_tree_oid: Oid20,
    main_index: Option<&MainIndex>,
) -> Option<TargetTree> {
    // Fast path: empty tree.
    if target_tree_oid == EMPTY_TREE_OID {
        let mut raw_tree_ext = Vec::with_capacity(25);
        raw_tree_ext.push(0);
        raw_tree_ext.extend_from_slice(b"0 0\n");
        raw_tree_ext.extend_from_slice(&EMPTY_TREE_OID);
        return Some(TargetTree {
            entries: Vec::new(),
            raw_tree_ext,
            #[cfg(target_os = "macos")]
            matches_main_index: false,
        });
    }

    // Fast path: main worktree's index already matches `target_tree_oid` with a
    // validated `TREE` cache-tree extension — avoids decompressing any tree
    // objects from the ODB!
    if let Some(idx) = main_index {
        if idx.root_tree_oid == Some(target_tree_oid) && idx.root_entry_count == idx.entries.len() {
            if let Some(raw_tree_ext) = idx.raw_tree_ext.as_ref() {
                let mut entries = Vec::with_capacity(idx.entries.len());
                for e in &idx.entries {
                    if !matches!(e.mode, 0o100644 | 0o100755 | 0o120000) {
                        return None;
                    }
                    if !is_safe_git_path(&e.path) {
                        return None;
                    }
                    let leaf = match e.path.iter().rposition(|&b| b == b'/') {
                        Some(i) => &e.path[i + 1..],
                        None => &e.path,
                    };
                    if leaf == b".gitmodules" {
                        return None;
                    }
                    if leaf == b".gitattributes" {
                        let blob = repo.find_blob(to_git2_oid(e.oid)).ok()?;
                        if attributes_trigger_checkout_transform(blob.content()) {
                            return None;
                        }
                    }
                    entries.push(TargetEntry {
                        path: e.path.clone(),
                        mode: e.mode,
                        oid: e.oid,
                    });
                }
                return Some(TargetTree {
                    entries,
                    raw_tree_ext: raw_tree_ext.clone(),
                    #[cfg(target_os = "macos")]
                    matches_main_index: true,
                });
            }
        }
    }

    // General path: walk `target_tree` from the ODB, constructing both sorted
    // entries and the `TREE` cache-tree extension.
    let mut entries = Vec::new();
    let root_node = walk_git_tree(repo, target_tree, &[], Vec::new(), &mut entries)?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let mut raw_tree_ext = Vec::new();
    serialize_cache_tree(&root_node, &mut raw_tree_ext);

    Some(TargetTree {
        entries,
        raw_tree_ext,
        #[cfg(target_os = "macos")]
        matches_main_index: false,
    })
}

fn walk_git_tree(
    repo: &git2::Repository,
    tree: &git2::Tree<'_>,
    prefix: &[u8],
    name: Vec<u8>,
    entries: &mut Vec<TargetEntry>,
) -> Option<CacheTreeNode> {
    let tree_oid = from_git2_oid(tree.id())?;
    let mut entry_count = 0usize;
    let mut children = Vec::new();

    for item in tree.iter() {
        let comp = item.name_bytes();
        if !is_safe_path_component(comp) {
            return None;
        }
        let mut full_path =
            Vec::with_capacity(prefix.len() + usize::from(!prefix.is_empty()) + comp.len());
        if !prefix.is_empty() {
            full_path.extend_from_slice(prefix);
            full_path.push(b'/');
        }
        full_path.extend_from_slice(comp);

        match item.kind() {
            Some(git2::ObjectType::Blob) => {
                let mode = item.filemode() as u32;
                if !matches!(mode, 0o100644 | 0o100755 | 0o120000) {
                    return None;
                }
                let oid = from_git2_oid(item.id())?;
                if comp == b".gitmodules" {
                    return None;
                }
                if comp == b".gitattributes" {
                    let blob = repo.find_blob(item.id()).ok()?;
                    if attributes_trigger_checkout_transform(blob.content()) {
                        return None;
                    }
                }
                entries.push(TargetEntry {
                    path: full_path,
                    mode,
                    oid,
                });
                entry_count += 1;
            }
            Some(git2::ObjectType::Tree) => {
                let subtree = repo.find_tree(item.id()).ok()?;
                let child = walk_git_tree(repo, &subtree, &full_path, comp.to_vec(), entries)?;
                if child.entry_count == 0 {
                    return None;
                }
                entry_count += child.entry_count;
                children.push(child);
            }
            // Gitlink/submodule (`0o160000`) or unexpected object type -> fallback.
            _ => return None,
        }
    }

    children.sort_by(|a, b| a.name.cmp(&b.name));
    Some(CacheTreeNode {
        name,
        entry_count,
        tree_oid,
        children,
    })
}

fn serialize_cache_tree(node: &CacheTreeNode, out: &mut Vec<u8>) {
    out.extend_from_slice(&node.name);
    out.push(0);
    out.extend_from_slice(format!("{} {}\n", node.entry_count, node.children.len()).as_bytes());
    out.extend_from_slice(&node.tree_oid);
    for child in &node.children {
        serialize_cache_tree(child, out);
    }
}

// ---------------------------------------------------------------------------
// Directory tree built from sorted `TargetEntry` list
// ---------------------------------------------------------------------------

struct DirNode {
    rel_path: Vec<u8>,
    name: Vec<u8>,
    /// Indices into `target.entries`, sorted by leaf name.
    files: Vec<usize>,
    /// Indices into `DirTree.nodes`, sorted by `name`.
    subdirs: Vec<usize>,
    #[cfg(target_os = "macos")]
    total_entries: usize,
}

struct DirTree {
    nodes: Vec<DirNode>,
}

impl DirTree {
    fn build(entries: &[TargetEntry]) -> Self {
        let mut nodes = vec![DirNode {
            rel_path: Vec::new(),
            name: Vec::new(),
            files: Vec::new(),
            subdirs: Vec::new(),
            #[cfg(target_os = "macos")]
            total_entries: 0,
        }];
        let mut dir_lookup: HashMap<Vec<u8>, usize> = HashMap::new();
        dir_lookup.insert(Vec::new(), 0);

        for (idx, entry) in entries.iter().enumerate() {
            let parent_rel = match entry.path.iter().rposition(|&b| b == b'/') {
                Some(i) => &entry.path[..i],
                None => &[],
            };
            let dir_idx = Self::ensure_dir(&mut nodes, &mut dir_lookup, parent_rel);
            nodes[dir_idx].files.push(idx);
        }

        // Sort `files` by leaf name, `subdirs` by component name, and compute
        // `total_entries` bottom-up on macOS.
        for node in &mut nodes {
            node.files
                .sort_by(|&a, &b| entries[a].leaf_name().cmp(entries[b].leaf_name()));
        }
        for i in 0..nodes.len() {
            let mut subs = std::mem::take(&mut nodes[i].subdirs);
            subs.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));
            nodes[i].subdirs = subs;
        }
        #[cfg(target_os = "macos")]
        Self::compute_totals(&mut nodes, 0);

        Self { nodes }
    }

    fn ensure_dir(
        nodes: &mut Vec<DirNode>,
        lookup: &mut HashMap<Vec<u8>, usize>,
        rel_path: &[u8],
    ) -> usize {
        if let Some(&idx) = lookup.get(rel_path) {
            return idx;
        }
        let (parent_rel, name) = match rel_path.iter().rposition(|&b| b == b'/') {
            Some(i) => (&rel_path[..i], &rel_path[i + 1..]),
            None => (&[][..], rel_path),
        };
        let parent_idx = Self::ensure_dir(nodes, lookup, parent_rel);
        let new_idx = nodes.len();
        nodes.push(DirNode {
            rel_path: rel_path.to_vec(),
            name: name.to_vec(),
            files: Vec::new(),
            subdirs: Vec::new(),
            #[cfg(target_os = "macos")]
            total_entries: 0,
        });
        nodes[parent_idx].subdirs.push(new_idx);
        lookup.insert(rel_path.to_vec(), new_idx);
        new_idx
    }

    #[cfg(target_os = "macos")]
    fn compute_totals(nodes: &mut [DirNode], idx: usize) -> usize {
        let mut total = nodes[idx].files.len();
        let subdirs = nodes[idx].subdirs.clone();
        for sub in subdirs {
            total += Self::compute_totals(nodes, sub);
        }
        nodes[idx].total_entries = total;
        total
    }
}

// ---------------------------------------------------------------------------
// Section 3: macOS `getattrlistbulk` + `pure_tracked` subtree CoW
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos_cow {
    use super::*;

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const FSOPT_NOFOLLOW: u64 = 0x0000_0001;

    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
    const ATTR_CMN_OWNERID: u32 = 0x0000_8000;
    const ATTR_CMN_GRPID: u32 = 0x0001_0000;
    const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

    pub(super) const VREG: u32 = 1;
    pub(super) const VDIR: u32 = 2;
    pub(super) const VLNK: u32 = 5;

    const CLONE_NOFOLLOW: u32 = 0x0001;
    const CLONE_NOOWNERCOPY: u32 = 0x0002;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AttributeSet {
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AttrReference {
        dataoffset: i32,
        length: u32,
    }

    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
            -> libc::c_int;
    }

    pub(super) struct BulkEntry {
        pub(super) name: Vec<u8>,
        pub(super) objtype: u32,
        pub(super) stat: IndexStat,
        pub(super) mode_bits: u32,
        pub(super) mtime_sec_i64: i64,
        pub(super) mtime_nsec_i64: i64,
        pub(super) size_u64: u64,
        pub(super) has_size: bool,
    }

    pub(super) fn open_dir_nofollow(path: &Path) -> io::Result<OwnedFd> {
        let cstr = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        // SAFETY: `cstr` is NUL-terminated.
        let fd = unsafe {
            libc::open(
                cstr.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is owned exclusively here.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) fn read_dir_bulk(
        dir_fd: std::os::fd::RawFd,
        buf: &mut Vec<u8>,
    ) -> io::Result<Vec<BulkEntry>> {
        if buf.len() < 64 * 1024 {
            buf.resize(64 * 1024, 0);
        }
        let mut alist = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: ATTR_CMN_RETURNED_ATTRS
                | ATTR_CMN_NAME
                | ATTR_CMN_DEVID
                | ATTR_CMN_OBJTYPE
                | ATTR_CMN_MODTIME
                | ATTR_CMN_CHGTIME
                | ATTR_CMN_OWNERID
                | ATTR_CMN_GRPID
                | ATTR_CMN_ACCESSMASK
                | ATTR_CMN_FILEID,
            volattr: 0,
            dirattr: 0,
            fileattr: ATTR_FILE_DATALENGTH,
            forkattr: 0,
        };

        let mut out = Vec::new();
        loop {
            // SAFETY: `alist` and `buf` are valid for the duration of the syscall.
            let count = unsafe {
                crate::gitfast::getattrlistbulk(
                    dir_fd,
                    (&raw mut alist).cast::<libc::c_void>(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                    FSOPT_NOFOLLOW,
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error());
            }
            if count == 0 {
                break;
            }

            let mut offset = 0usize;
            for _ in 0..count {
                let entry_len = read_unaligned_checked::<u32>(buf, offset, buf.len())? as usize;
                if entry_len < 4 || offset.checked_add(entry_len).is_none_or(|e| e > buf.len()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid getattrlistbulk entry length",
                    ));
                }
                let entry_end = offset + entry_len;
                let mut cur = offset + 4;

                let returned = read_unaligned_checked::<AttributeSet>(buf, cur, entry_end)?;
                cur += std::mem::size_of::<AttributeSet>();

                let mut name = Vec::new();
                if (returned.commonattr & ATTR_CMN_NAME) != 0 {
                    let ref_off = cur;
                    let aref = read_unaligned_checked::<AttrReference>(buf, cur, entry_end)?;
                    cur += std::mem::size_of::<AttrReference>();
                    if aref.dataoffset >= 0 {
                        let start =
                            ref_off
                                .checked_add(aref.dataoffset as usize)
                                .ok_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "getattrlistbulk name offset overflow",
                                    )
                                })?;
                        let len = aref.length as usize;
                        let end = start.checked_add(len).ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "getattrlistbulk name length overflow",
                            )
                        })?;
                        if end > entry_end {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "truncated getattrlistbulk name",
                            ));
                        }
                        let slice = &buf[start..end];
                        let trimmed = match slice.iter().position(|&b| b == 0) {
                            Some(n) => &slice[..n],
                            None => slice,
                        };
                        name.extend_from_slice(trimmed);
                    }
                }

                let mut dev = 0u32;
                if (returned.commonattr & ATTR_CMN_DEVID) != 0 {
                    dev = read_unaligned_checked::<i32>(buf, cur, entry_end)? as u32;
                    cur += 4;
                }

                let mut objtype = 0u32;
                if (returned.commonattr & ATTR_CMN_OBJTYPE) != 0 {
                    objtype = read_unaligned_checked::<u32>(buf, cur, entry_end)?;
                    cur += 4;
                }

                let mut mtime_sec_i64 = 0i64;
                let mut mtime_nsec_i64 = 0i64;
                if (returned.commonattr & ATTR_CMN_MODTIME) != 0 {
                    let ts = read_unaligned_checked::<libc::timespec>(buf, cur, entry_end)?;
                    mtime_sec_i64 = ts.tv_sec;
                    mtime_nsec_i64 = ts.tv_nsec;
                    cur += std::mem::size_of::<libc::timespec>();
                }

                let mut ctime_sec_i64 = 0i64;
                let mut ctime_nsec_i64 = 0i64;
                if (returned.commonattr & ATTR_CMN_CHGTIME) != 0 {
                    let ts = read_unaligned_checked::<libc::timespec>(buf, cur, entry_end)?;
                    ctime_sec_i64 = ts.tv_sec;
                    ctime_nsec_i64 = ts.tv_nsec;
                    cur += std::mem::size_of::<libc::timespec>();
                }

                let mut uid = 0u32;
                if (returned.commonattr & ATTR_CMN_OWNERID) != 0 {
                    uid = read_unaligned_checked::<u32>(buf, cur, entry_end)?;
                    cur += 4;
                }

                let mut gid = 0u32;
                if (returned.commonattr & ATTR_CMN_GRPID) != 0 {
                    gid = read_unaligned_checked::<u32>(buf, cur, entry_end)?;
                    cur += 4;
                }

                let mut mode_bits = 0u32;
                if (returned.commonattr & ATTR_CMN_ACCESSMASK) != 0 {
                    mode_bits = read_unaligned_checked::<u32>(buf, cur, entry_end)?;
                    cur += 4;
                }

                let mut ino = 0u32;
                if (returned.commonattr & ATTR_CMN_FILEID) != 0 {
                    ino = read_unaligned_checked::<u64>(buf, cur, entry_end)? as u32;
                    cur += 8;
                }

                let mut size_u64 = 0u64;
                let mut has_size = false;
                if (returned.fileattr & ATTR_FILE_DATALENGTH) != 0 {
                    let sz = read_unaligned_checked::<i64>(buf, cur, entry_end)?;
                    if sz >= 0 {
                        size_u64 = sz as u64;
                        has_size = true;
                    }
                    let _ = cur + 8;
                }

                // Symlinks often omit `ATTR_FILE_DATALENGTH` in getattrlistbulk;
                // fetch exact `fstatat` metadata for symlinks so size/times are exact.
                let mut stat = IndexStat {
                    ctime_sec: ctime_sec_i64 as u32,
                    ctime_nsec: ctime_nsec_i64 as u32,
                    mtime_sec: mtime_sec_i64 as u32,
                    mtime_nsec: mtime_nsec_i64 as u32,
                    dev,
                    ino,
                    uid,
                    gid,
                    file_size: size_u64 as u32,
                };
                if objtype == VLNK && !has_size {
                    if let Ok(st) = fstatat_nofollow(dir_fd, &name) {
                        stat = stat_from_libc(&st);
                        mtime_sec_i64 = st.st_mtime;
                        mtime_nsec_i64 = st.st_mtime_nsec;
                        size_u64 = st.st_size.max(0) as u64;
                        has_size = true;
                    }
                }

                out.push(BulkEntry {
                    name,
                    objtype,
                    stat,
                    mode_bits,
                    mtime_sec_i64,
                    mtime_nsec_i64,
                    size_u64,
                    has_size,
                });

                offset = entry_end;
            }
        }
        Ok(out)
    }

    fn fstatat_nofollow(dir_fd: std::os::fd::RawFd, name: &[u8]) -> io::Result<libc::stat> {
        let cstr = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in name"))?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `dir_fd` is open and `cstr` is NUL-terminated.
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                cstr.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstatat` initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    #[inline]
    pub(super) fn read_unaligned_checked<T: Copy>(
        buf: &[u8],
        off: usize,
        limit: usize,
    ) -> io::Result<T> {
        let end = off.checked_add(std::mem::size_of::<T>()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "getattrlistbulk offset overflow",
            )
        })?;
        if end > limit || end > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated getattrlistbulk record",
            ));
        }
        let slice = buf.get(off..end).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated getattrlistbulk record",
            )
        })?;
        // SAFETY: `slice` is `size_of::<T>()` valid bytes and `T: Copy`;
        // `read_unaligned` handles 4-byte packed kernel records safely.
        Ok(unsafe { slice.as_ptr().cast::<T>().read_unaligned() })
    }

    pub(super) fn clonefile_path(src: &Path, dst: &Path) -> io::Result<()> {
        let src_c = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in src path"))?;
        let dst_c = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in dst path"))?;
        // SAFETY: both paths are valid NUL-terminated C strings.
        let rc = unsafe {
            clonefile(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScannedStamp {
    mtime_sec: i64,
    mtime_nsec: i64,
    size: u64,
}

#[cfg(target_os = "macos")]
struct Classification {
    dir_pure: Vec<bool>,
    entry_clean: Vec<Option<ScannedStamp>>,
}

#[cfg(target_os = "macos")]
fn classify_main_tree(
    main_root: &Path,
    canon_dest: &Path,
    dir_tree: &DirTree,
    target_entries: &[TargetEntry],
    matches_main_index: bool,
    main_index: &MainIndex,
) -> Classification {
    let mut dir_pure = vec![false; dir_tree.nodes.len()];
    let mut entry_clean = vec![None; target_entries.len()];
    let mut buf = Vec::with_capacity(64 * 1024);

    classify_dir_recursive(
        0,
        main_root,
        canon_dest,
        dir_tree,
        target_entries,
        matches_main_index,
        main_index,
        &mut dir_pure,
        &mut entry_clean,
        &mut buf,
    );

    Classification {
        dir_pure,
        entry_clean,
    }
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn classify_dir_recursive(
    dir_idx: usize,
    main_root: &Path,
    canon_dest: &Path,
    dir_tree: &DirTree,
    target_entries: &[TargetEntry],
    matches_main_index: bool,
    main_index: &MainIndex,
    dir_pure: &mut [bool],
    entry_clean: &mut [Option<ScannedStamp>],
    buf: &mut Vec<u8>,
) -> bool {
    use macos_cow::{open_dir_nofollow, read_dir_bulk, VDIR, VLNK, VREG};

    let node = &dir_tree.nodes[dir_idx];
    let dir_path = if node.rel_path.is_empty() {
        main_root.to_path_buf()
    } else {
        main_root.join(OsStr::from_bytes(&node.rel_path))
    };

    // Never clone root itself or any ancestor of the destination worktree.
    let self_eligible =
        dir_idx != 0 && node.total_entries > 0 && !canon_dest.starts_with(&dir_path);

    let Ok(dir_fd) = open_dir_nofollow(&dir_path) else {
        return false;
    };
    let Ok(entries) = read_dir_bulk(dir_fd.as_raw_fd(), buf) else {
        return false;
    };
    drop(dir_fd);

    let mut all_clean = self_eligible;
    let mut seen_files = 0usize;
    let mut seen_subdirs = 0usize;

    for entry in entries {
        if entry.name == b"." || entry.name == b".." {
            continue;
        }
        if entry.name.eq_ignore_ascii_case(b".git") {
            all_clean = false;
            continue;
        }

        if entry.objtype == VDIR {
            match node
                .subdirs
                .binary_search_by(|&s| dir_tree.nodes[s].name.as_slice().cmp(entry.name.as_slice()))
            {
                Ok(pos) => {
                    seen_subdirs += 1;
                    let child_idx = node.subdirs[pos];
                    let child_readable_writable = (entry.mode_bits & 0o700) == 0o700;
                    let child_pure = classify_dir_recursive(
                        child_idx,
                        main_root,
                        canon_dest,
                        dir_tree,
                        target_entries,
                        matches_main_index,
                        main_index,
                        dir_pure,
                        entry_clean,
                        buf,
                    );
                    if !child_pure || !child_readable_writable {
                        if !child_readable_writable {
                            dir_pure[child_idx] = false;
                        }
                        all_clean = false;
                    }
                }
                Err(_) => {
                    // Untracked or ignored directory (e.g. `target/`, `node_modules/`):
                    // never descend into it, and mark this parent dir non-pure!
                    all_clean = false;
                }
            }
        } else if entry.objtype == VREG || entry.objtype == VLNK {
            match node
                .files
                .binary_search_by(|&f| target_entries[f].leaf_name().cmp(entry.name.as_slice()))
            {
                Ok(pos) => {
                    seen_files += 1;
                    let entry_idx = node.files[pos];
                    let target = &target_entries[entry_idx];
                    let idx_entry = if matches_main_index {
                        main_index.entries.get(entry_idx)
                    } else {
                        main_index
                            .entries
                            .binary_search_by(|e| e.path.as_slice().cmp(target.path.as_slice()))
                            .ok()
                            .map(|i| &main_index.entries[i])
                    };
                    let is_clean = idx_entry.is_some_and(|idx| {
                        is_entry_stat_clean(
                            target,
                            &entry,
                            idx,
                            main_index.index_mtime_sec,
                            main_index.index_mtime_nsec,
                        )
                    });
                    if is_clean {
                        entry_clean[entry_idx] = Some(ScannedStamp {
                            mtime_sec: entry.mtime_sec_i64,
                            mtime_nsec: entry.mtime_nsec_i64,
                            size: entry.size_u64,
                        });
                    } else {
                        all_clean = false;
                    }
                }
                Err(_) => {
                    // Untracked or ignored file (e.g. `.env`): mark parent dir non-pure!
                    all_clean = false;
                }
            }
        } else {
            // Non-regular/non-dir/non-symlink entry (FIFO, socket, etc.).
            all_clean = false;
        }
    }

    let pure = all_clean && seen_files == node.files.len() && seen_subdirs == node.subdirs.len();
    dir_pure[dir_idx] = pure;
    pure
}

#[cfg(target_os = "macos")]
fn is_entry_stat_clean(
    target: &TargetEntry,
    disk: &macos_cow::BulkEntry,
    idx: &MainIndexEntry,
    index_mtime_sec: i64,
    index_mtime_nsec: i64,
) -> bool {
    use macos_cow::{VLNK, VREG};

    if idx.oid != target.oid || idx.mode != target.mode {
        return false;
    }
    if !disk.has_size || disk.size_u64 > u32::MAX as u64 {
        return false;
    }
    match target.mode {
        0o100644 => {
            if disk.objtype != VREG || (disk.mode_bits & 0o100) != 0 {
                return false;
            }
        }
        0o100755 => {
            if disk.objtype != VREG || (disk.mode_bits & 0o100) == 0 {
                return false;
            }
        }
        0o120000 => {
            if disk.objtype != VLNK {
                return false;
            }
        }
        _ => return false,
    }

    // Stat match against main index.
    let s = &disk.stat;
    if s.ctime_sec != idx.ctime_sec
        || s.ctime_nsec != idx.ctime_nsec
        || s.mtime_sec != idx.mtime_sec
        || s.mtime_nsec != idx.mtime_nsec
        || s.ino != idx.ino
        || s.file_size != idx.file_size
    {
        return false;
    }
    if idx.dev != 0 && s.dev != idx.dev {
        return false;
    }

    // Non-racy check: file mtime must be strictly older than `<git_dir>/index` mtime.
    if idx.mtime_nsec == 0 || index_mtime_nsec == 0 {
        disk.mtime_sec_i64 < index_mtime_sec
    } else {
        (disk.mtime_sec_i64, disk.mtime_nsec_i64) < (index_mtime_sec, index_mtime_nsec)
    }
}

// ---------------------------------------------------------------------------
// Section 4: Tree materialization & post-clone stat refresh
// ---------------------------------------------------------------------------

struct FileTask {
    entry_idx: usize,
    #[cfg(target_os = "macos")]
    cow_src: Option<(PathBuf, ScannedStamp)>,
}

#[cfg(target_os = "macos")]
fn materialize_tree_macos(
    main_root: &Path,
    dest_root: &Path,
    dir_tree: &DirTree,
    target_entries: &[TargetEntry],
    classification: Option<&Classification>,
    stats: &mut [Option<IndexStat>],
) -> Result<Vec<FileTask>> {
    let mut cloned_dirs: Vec<usize> = Vec::new();
    let mut file_tasks: Vec<FileTask> = Vec::new();

    materialize_dir_macos(
        0,
        main_root,
        dest_root,
        dir_tree,
        target_entries,
        classification,
        &mut cloned_dirs,
        &mut file_tasks,
    )?;

    // Refresh real post-clone stats for every cloned subtree via `getattrlistbulk`,
    // verifying zero unexpected files and exact TOCTOU stamp parity.
    if !cloned_dirs.is_empty() {
        let entry_clean = classification
            .map(|c| c.entry_clean.as_slice())
            .ok_or_else(|| Error::Other("missing classification for cloned subtree".into()))?;

        let mut flat_dirs = Vec::new();
        let mut total_cloned_entries = 0usize;
        for &root_idx in &cloned_dirs {
            total_cloned_entries += dir_tree.nodes[root_idx].total_entries;
            collect_subtree_dir_indices(dir_tree, root_idx, &mut flat_dirs);
        }

        if flat_dirs.len() >= 4 && total_cloned_entries >= 256 {
            let batch_stats: Vec<Vec<(usize, IndexStat)>> = flat_dirs
                .par_iter()
                .map_init(
                    || Vec::with_capacity(64 * 1024),
                    |buf, &dir_idx| {
                        let mut local = Vec::with_capacity(dir_tree.nodes[dir_idx].files.len());
                        collect_one_dir_stats(
                            dir_idx,
                            dest_root,
                            dir_tree,
                            target_entries,
                            entry_clean,
                            buf,
                            &mut local,
                        )?;
                        Ok(local)
                    },
                )
                .collect::<Result<Vec<_>>>()?;
            for chunk in batch_stats {
                for (idx, st) in chunk {
                    stats[idx] = Some(st);
                }
            }
        } else {
            let mut buf = Vec::with_capacity(64 * 1024);
            let mut local = Vec::new();
            for dir_idx in flat_dirs {
                local.clear();
                collect_one_dir_stats(
                    dir_idx,
                    dest_root,
                    dir_tree,
                    target_entries,
                    entry_clean,
                    &mut buf,
                    &mut local,
                )?;
                for &(idx, st) in &local {
                    stats[idx] = Some(st);
                }
            }
        }
    }

    Ok(file_tasks)
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn materialize_dir_macos(
    dir_idx: usize,
    main_root: &Path,
    dest_root: &Path,
    dir_tree: &DirTree,
    target_entries: &[TargetEntry],
    classification: Option<&Classification>,
    cloned_dirs: &mut Vec<usize>,
    file_tasks: &mut Vec<FileTask>,
) -> Result<()> {
    let node = &dir_tree.nodes[dir_idx];

    for &entry_idx in &node.files {
        let entry = &target_entries[entry_idx];
        let cow_src = classification
            .and_then(|c| c.entry_clean[entry_idx])
            .filter(|stamp| {
                entry.mode != 0o120000 && stamp.size >= u64::from(PER_FILE_COW_MIN_BYTES)
            })
            .map(|stamp| (main_root.join(OsStr::from_bytes(&entry.path)), stamp));
        file_tasks.push(FileTask { entry_idx, cow_src });
    }

    for &child_idx in &node.subdirs {
        let child = &dir_tree.nodes[child_idx];
        let rel_os = OsStr::from_bytes(&child.rel_path);
        let dst_dir = dest_root.join(rel_os);

        let is_pure = classification.is_some_and(|c| c.dir_pure[child_idx]);
        if is_pure {
            let src_dir = main_root.join(rel_os);
            if macos_cow::clonefile_path(&src_dir, &dst_dir).is_ok() {
                cloned_dirs.push(child_idx);
                continue;
            }
            // Clean up any partial clone before falling back to directory
            // creation + ODB materialization for this subtree.
            let _ = fs::remove_dir_all(&dst_dir);
        }

        fs::create_dir(&dst_dir)?;
        materialize_dir_macos(
            child_idx,
            main_root,
            dest_root,
            dir_tree,
            target_entries,
            classification,
            cloned_dirs,
            file_tasks,
        )?;
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn collect_subtree_dir_indices(dir_tree: &DirTree, dir_idx: usize, out: &mut Vec<usize>) {
    let node = &dir_tree.nodes[dir_idx];
    out.push(dir_idx);
    for &child in &node.subdirs {
        collect_subtree_dir_indices(dir_tree, child, out);
    }
}

#[cfg(target_os = "macos")]
fn collect_one_dir_stats(
    dir_idx: usize,
    dest_root: &Path,
    dir_tree: &DirTree,
    target_entries: &[TargetEntry],
    entry_clean: &[Option<ScannedStamp>],
    buf: &mut Vec<u8>,
    out: &mut Vec<(usize, IndexStat)>,
) -> Result<()> {
    use macos_cow::{open_dir_nofollow, read_dir_bulk, VDIR, VLNK, VREG};

    let node = &dir_tree.nodes[dir_idx];
    let dir_path = dest_root.join(OsStr::from_bytes(&node.rel_path));
    let dir_fd = open_dir_nofollow(&dir_path)?;
    let entries = read_dir_bulk(dir_fd.as_raw_fd(), buf)?;
    drop(dir_fd);

    let mut seen_files = 0usize;
    let mut seen_subdirs = 0usize;

    for entry in entries {
        if entry.name == b"." || entry.name == b".." {
            continue;
        }
        if entry.objtype == VDIR {
            if node
                .subdirs
                .binary_search_by(|&s| dir_tree.nodes[s].name.as_slice().cmp(entry.name.as_slice()))
                .is_err()
            {
                return Err(Error::Other(
                    "unexpected directory in cloned subtree".into(),
                ));
            }
            seen_subdirs += 1;
        } else if entry.objtype == VREG || entry.objtype == VLNK {
            let Ok(pos) = node
                .files
                .binary_search_by(|&f| target_entries[f].leaf_name().cmp(entry.name.as_slice()))
            else {
                return Err(Error::Other("unexpected file in cloned subtree".into()));
            };
            let entry_idx = node.files[pos];
            let Some(expected) = entry_clean[entry_idx] else {
                return Err(Error::Other("missing TOCTOU stamp for cloned file".into()));
            };
            if !entry.has_size
                || entry.mtime_sec_i64 != expected.mtime_sec
                || entry.mtime_nsec_i64 != expected.mtime_nsec
                || entry.size_u64 != expected.size
            {
                return Err(Error::Other("TOCTOU mismatch on cloned file".into()));
            }
            seen_files += 1;
            out.push((entry_idx, entry.stat));
        } else {
            return Err(Error::Other(
                "unexpected special entry in cloned subtree".into(),
            ));
        }
    }

    if seen_files != node.files.len() || seen_subdirs != node.subdirs.len() {
        return Err(Error::Other(
            "entry count mismatch in cloned subtree".into(),
        ));
    }

    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn materialize_tree_generic(
    dest_root: &Path,
    dir_tree: &DirTree,
    _target_entries: &[TargetEntry],
) -> Result<Vec<FileTask>> {
    let mut file_tasks = Vec::new();
    materialize_dir_generic(0, dest_root, dir_tree, &mut file_tasks)?;
    Ok(file_tasks)
}

#[cfg(not(target_os = "macos"))]
fn materialize_dir_generic(
    dir_idx: usize,
    dest_root: &Path,
    dir_tree: &DirTree,
    file_tasks: &mut Vec<FileTask>,
) -> Result<()> {
    let node = &dir_tree.nodes[dir_idx];
    for &entry_idx in &node.files {
        file_tasks.push(FileTask { entry_idx });
    }
    for &child_idx in &node.subdirs {
        let child = &dir_tree.nodes[child_idx];
        fs::create_dir(dest_root.join(OsStr::from_bytes(&child.rel_path)))?;
        materialize_dir_generic(child_idx, dest_root, dir_tree, file_tasks)?;
    }
    Ok(())
}

fn materialize_file_tasks(
    ctx: &RepoContext,
    repo: &git2::Repository,
    dest_root: &Path,
    target_entries: &[TargetEntry],
    tasks: &[FileTask],
    stats: &mut [Option<IndexStat>],
) -> Result<()> {
    if tasks.is_empty() {
        return Ok(());
    }

    if tasks.len() < PARALLEL_FILE_THRESHOLD {
        let odb = repo.odb()?;
        for task in tasks {
            let st = materialize_one_file(&odb, dest_root, &target_entries[task.entry_idx], task)?;
            stats[task.entry_idx] = Some(st);
        }
        return Ok(());
    }

    let git_dir = &ctx.git_dir;
    let results: Vec<(usize, IndexStat)> = tasks
        .par_iter()
        .map_init(
            || git2::Repository::open_bare(git_dir),
            |repo_res, task| -> Result<(usize, IndexStat)> {
                let repo = repo_res
                    .as_ref()
                    .map_err(|e| Error::Other(format!("failed to open repository: {e}")))?;
                let odb = repo.odb()?;
                let st =
                    materialize_one_file(&odb, dest_root, &target_entries[task.entry_idx], task)?;
                Ok((task.entry_idx, st))
            },
        )
        .collect::<Result<Vec<_>>>()?;

    for (idx, st) in results {
        stats[idx] = Some(st);
    }
    Ok(())
}

fn materialize_one_file(
    odb: &git2::Odb<'_>,
    dest_root: &Path,
    entry: &TargetEntry,
    task: &FileTask,
) -> Result<IndexStat> {
    let dst_path = dest_root.join(OsStr::from_bytes(&entry.path));

    #[cfg(target_os = "macos")]
    if let Some((src_path, expected)) = task.cow_src.as_ref() {
        if macos_cow::clonefile_path(src_path, &dst_path).is_ok() {
            let st = lstat_raw(&dst_path)?;
            if st.st_mtime == expected.mtime_sec
                && st.st_mtime_nsec == expected.mtime_nsec
                && st.st_size >= 0
                && st.st_size as u64 == expected.size
            {
                return Ok(stat_from_libc(&st));
            }
            // Source changed between classify and clonefile: discard clone and
            // materialize clean bytes from the ODB instead.
            let _ = fs::remove_file(&dst_path);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = task;

    let obj = odb.read(to_git2_oid(entry.oid))?;
    let data = obj.data();

    if entry.mode == 0o120000 {
        std::os::unix::fs::symlink(OsStr::from_bytes(data), &dst_path)?;
        return lstat_index(&dst_path);
    }

    let perm_mode: libc::c_uint = if entry.mode == 0o100755 { 0o777 } else { 0o666 };
    let cpath = CString::new(dst_path.as_os_str().as_bytes())
        .map_err(|_| Error::Io(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path")))?;

    // SAFETY: `cpath` is valid NUL-terminated bytes.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            perm_mode,
        )
    };
    if raw_fd < 0 {
        return Err(Error::Io(io::Error::last_os_error()));
    }
    // SAFETY: `raw_fd` is exclusively owned here.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut file = fs::File::from(owned);
    if !data.is_empty() {
        file.write_all(data)?;
    }

    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `file` holds a valid open file descriptor.
    if unsafe { libc::fstat(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(Error::Io(io::Error::last_os_error()));
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    Ok(stat_from_libc(&st))
}

fn lstat_raw(path: &Path) -> Result<libc::stat> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::Io(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path")))?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `cpath` is a valid NUL-terminated path.
    if unsafe { libc::lstat(cpath.as_ptr(), st.as_mut_ptr()) } != 0 {
        return Err(Error::Io(io::Error::last_os_error()));
    }
    // SAFETY: `lstat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn lstat_index(path: &Path) -> Result<IndexStat> {
    lstat_raw(path).map(|st| stat_from_libc(&st))
}

// ---------------------------------------------------------------------------
// Section 5: Binary v2 Git Index Writer + Pure-Rust SHA-1 + Admin Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexStat {
    ctime_sec: u32,
    ctime_nsec: u32,
    mtime_sec: u32,
    mtime_nsec: u32,
    dev: u32,
    ino: u32,
    uid: u32,
    gid: u32,
    file_size: u32,
}

fn stat_from_libc(st: &libc::stat) -> IndexStat {
    IndexStat {
        ctime_sec: st.st_ctime as u32,
        ctime_nsec: st.st_ctime_nsec as u32,
        mtime_sec: st.st_mtime as u32,
        mtime_nsec: st.st_mtime_nsec as u32,
        dev: st.st_dev as u32,
        ino: st.st_ino as u32,
        uid: st.st_uid,
        gid: st.st_gid,
        file_size: st.st_size as u32,
    }
}

fn serialize_index_v2(
    entries: &[TargetEntry],
    stats: &[IndexStat],
    raw_tree_ext: &[u8],
) -> Vec<u8> {
    let est_size = 12 + entries.len() * 96 + 8 + raw_tree_ext.len() + 20;
    let mut buf = Vec::with_capacity(est_size);

    // 12-byte header: DIRC, version 2, entry count.
    buf.extend_from_slice(b"DIRC");
    buf.extend_from_slice(&2u32.to_be_bytes());
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());

    for (entry, st) in entries.iter().zip(stats.iter()) {
        buf.extend_from_slice(&st.ctime_sec.to_be_bytes());
        buf.extend_from_slice(&st.ctime_nsec.to_be_bytes());
        buf.extend_from_slice(&st.mtime_sec.to_be_bytes());
        buf.extend_from_slice(&st.mtime_nsec.to_be_bytes());
        buf.extend_from_slice(&st.dev.to_be_bytes());
        buf.extend_from_slice(&st.ino.to_be_bytes());
        buf.extend_from_slice(&entry.mode.to_be_bytes());
        buf.extend_from_slice(&st.uid.to_be_bytes());
        buf.extend_from_slice(&st.gid.to_be_bytes());
        buf.extend_from_slice(&st.file_size.to_be_bytes());
        buf.extend_from_slice(&entry.oid);

        let flags = entry.path.len().min(0x0FFF) as u16;
        buf.extend_from_slice(&flags.to_be_bytes());
        buf.extend_from_slice(&entry.path);

        let entry_len = 62 + entry.path.len();
        let pad = 8 - (entry_len % 8);
        buf.extend_from_slice(&[0u8; 8][..pad]);
    }

    // `TREE` cache-tree extension.
    if !raw_tree_ext.is_empty() {
        buf.extend_from_slice(b"TREE");
        buf.extend_from_slice(&(raw_tree_ext.len() as u32).to_be_bytes());
        buf.extend_from_slice(raw_tree_ext);
    }

    // Trailing 20-byte SHA-1 checksum over all preceding bytes.
    let digest = sha1(&buf);
    buf.extend_from_slice(&digest);
    buf
}

fn create_dest_dir_atomic(dest: &Path) -> Result<()> {
    for attempt in 0..5 {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::create_dir(dest) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Error::DestinationExists(dest.to_path_buf()));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && attempt < 4 => continue,
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Err(Error::Io(io::Error::new(
        io::ErrorKind::NotFound,
        "parent directory vanished during worktree creation",
    )))
}

fn allocate_admin_dir(git_dir: &Path, base_name: &str) -> Result<(String, PathBuf)> {
    let worktrees_dir = git_dir.join("worktrees");

    let mut suffix = 0u32;
    let mut enoent_retries = 0u32;
    loop {
        fs::create_dir_all(&worktrees_dir)?;
        let candidate = if suffix == 0 {
            base_name.to_string()
        } else {
            format!("{base_name}{suffix}")
        };
        let path = worktrees_dir.join(&candidate);
        match fs::create_dir(&path) {
            Ok(()) => return Ok((candidate, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                suffix = suffix
                    .checked_add(1)
                    .ok_or_else(|| Error::Other("exhausted worktree registry names".into()))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && enoent_retries < 4 => {
                enoent_retries += 1;
            }
            Err(e) => return Err(Error::Io(e)),
        }
    }
}

fn canonicalize_future_path(dest: &Path) -> PathBuf {
    let mut suffix = Vec::new();
    let mut cur = dest;
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                if let Ok(canon) = fs::canonicalize(parent) {
                    let mut out = canon;
                    for s in suffix.into_iter().rev() {
                        out.push(s);
                    }
                    return out;
                }
                cur = parent;
            }
            _ => break,
        }
    }
    dest.to_path_buf()
}

fn write_file_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes)?;
    Ok(())
}

fn hex_oid(oid: &Oid20) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(40);
    for &b in oid {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-1 implementation (zero extra crate dependencies).
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let (chunks, rem) = data.as_chunks::<64>();
    for block in chunks {
        sha1_compress(&mut h0, &mut h1, &mut h2, &mut h3, &mut h4, block);
    }

    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_tail = if rem.len() < 56 { 64 } else { 128 };
    tail[total_tail - 8..total_tail].copy_from_slice(&bit_len.to_be_bytes());

    let (tail_chunks, _) = tail[..total_tail].as_chunks::<64>();
    for block in tail_chunks {
        sha1_compress(&mut h0, &mut h1, &mut h2, &mut h3, &mut h4, block);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

#[inline]
fn sha1_compress(
    h0: &mut u32,
    h1: &mut u32,
    h2: &mut u32,
    h3: &mut u32,
    h4: &mut u32,
    block: &[u8; 64],
) {
    let mut w = [0u32; 80];
    let (words, _) = block.as_chunks::<4>();
    for (slot, word) in w.iter_mut().zip(words) {
        *slot = u32::from_be_bytes(*word);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }

    let (mut a, mut b, mut c, mut d, mut e) = (*h0, *h1, *h2, *h3, *h4);
    for (i, &wi) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
            _ => (b ^ c ^ d, 0xCA62_C1D6),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }

    *h0 = h0.wrapping_add(a);
    *h1 = h1.wrapping_add(b);
    *h2 = h2.wrapping_add(c);
    *h3 = h3.wrapping_add(d);
    *h4 = h4.wrapping_add(e);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};

    #[test]
    fn sha1_matches_nist_vectors() {
        assert_eq!(
            hex_oid(&sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex_oid(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex_oid(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn attributes_detector_distinguishes_transforming_and_harmless_rules() {
        assert!(!attributes_trigger_checkout_transform(
            b"# comment\n*.rs linguist-language=Rust\n*.lock diff=false\n"
        ));
        assert!(attributes_trigger_checkout_transform(b"*.bin filter=lfs\n"));
        assert!(attributes_trigger_checkout_transform(b"*.txt eol=crlf\n"));
        assert!(attributes_trigger_checkout_transform(b"* text=auto\n"));
        assert!(attributes_trigger_checkout_transform(b"*.c ident\n"));
        assert!(attributes_trigger_checkout_transform(
            b"[attr]binary -diff -merge -text\n"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn getattrlistbulk_matches_lstat_fields() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("plain.txt"), "hello world\n").unwrap();
        fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(root.join("subdir")).unwrap();
        std::os::unix::fs::symlink("plain.txt", root.join("link.txt")).unwrap();

        let dir_fd = macos_cow::open_dir_nofollow(root).unwrap();
        let mut buf = Vec::new();
        let entries = macos_cow::read_dir_bulk(dir_fd.as_raw_fd(), &mut buf).unwrap();

        for name in ["plain.txt", "run.sh", "link.txt"] {
            let entry = entries
                .iter()
                .find(|e| e.name == name.as_bytes())
                .unwrap_or_else(|| panic!("missing {name}"));
            let lstat = lstat_index(&root.join(name)).unwrap();
            assert_eq!(entry.stat, lstat, "stat mismatch for {name}");
        }
        let sub = entries
            .iter()
            .find(|e| e.name == b"subdir")
            .expect("subdir present");
        assert_eq!(sub.objtype, macos_cow::VDIR);
    }

    #[test]
    fn native_create_passes_git_fsck_status_and_handles_modes_symlinks_and_isolation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        // Nested tracked dirs, executable script, symlink, and non-ASCII path.
        fs::create_dir_all(main.join("src").join("nested")).unwrap();
        fs::write(
            main.join("src").join("lib.rs"),
            "pub fn x() -> u32 { 42 }\n",
        )
        .unwrap();
        fs::write(
            main.join("src").join("nested").join("café.txt"),
            "naïve utf-8\n",
        )
        .unwrap();
        fs::write(main.join("src").join("tool.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(
            main.join("src").join("tool.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("lib.rs", main.join("src").join("link.rs")).unwrap();
        fs::write(main.join(".gitignore"), "target/\n.env\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-m", "add fixture tree"]);

        // Place untracked & ignored files in main_root AND inside a tracked dir.
        fs::write(main.join(".env"), "SECRET=do-not-leak\n").unwrap();
        fs::write(main.join("untracked.txt"), "do not leak\n").unwrap();
        fs::create_dir_all(main.join("target").join("debug")).unwrap();
        fs::write(main.join("target").join("debug").join("bin"), "ignored").unwrap();

        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let repo = git2::Repository::open_bare(&ctx.git_dir).unwrap();
        let repo_cfg = RepoConfig::load(&ctx.git_dir);
        let head_oid = repo.head().unwrap().peel_to_commit().unwrap().id();

        let dest = tmp.path().join("wts").join("feat-native");
        let outcome = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &dest,
            CreateMode::NewBranch {
                branch: "feat/native",
            },
            head_oid,
            None,
        )
        .unwrap();

        let NativeCreateOutcome::Created { wt_name, .. } = outcome else {
            panic!("expected native fast path to execute");
        };
        assert_eq!(wt_name, "feat-native");

        // Verify git status is 100% clean and git fsck --full passes.
        assert_eq!(git(&dest, &["status", "--porcelain"]).trim(), "");
        git(&dest, &["fsck", "--full"]);
        git(&main, &["fsck", "--full"]);
        assert_eq!(
            git(&dest, &["branch", "--show-current"]).trim(),
            "feat/native"
        );

        // Verify executable bit, symlink, and non-ASCII file.
        assert_eq!(
            fs::metadata(dest.join("src").join("tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o100,
            0o100
        );
        assert_eq!(
            fs::read_link(dest.join("src").join("link.rs")).unwrap(),
            Path::new("lib.rs")
        );
        assert_eq!(
            fs::read_to_string(dest.join("src").join("nested").join("café.txt")).unwrap(),
            "naïve utf-8\n"
        );

        // Verify ZERO untracked/ignored leakage!
        assert!(!dest.join(".env").exists());
        assert!(!dest.join("untracked.txt").exists());
        assert!(!dest.join("target").exists());
    }

    #[test]
    fn native_create_falls_back_on_hooks_and_gitattributes_and_submodules() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let repo = git2::Repository::open_bare(&ctx.git_dir).unwrap();
        let repo_cfg = RepoConfig::load(&ctx.git_dir);
        let head_oid = repo.head().unwrap().peel_to_commit().unwrap().id();

        // 1. Executable post-checkout hook triggers fallback.
        let hook = main.join(".git").join("hooks").join("post-checkout");
        fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let out = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &tmp.path().join("wt-hook"),
            CreateMode::Detached,
            head_oid,
            None,
        )
        .unwrap();
        assert!(matches!(out, NativeCreateOutcome::Fallback));
        fs::remove_file(&hook).unwrap();

        // 2. Custom `core.hooksPath` with executable `reference-transaction` hook triggers fallback.
        let custom_hooks = tmp.path().join("my-hooks");
        fs::create_dir(&custom_hooks).unwrap();
        let ref_hook = custom_hooks.join("reference-transaction");
        fs::write(&ref_hook, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&ref_hook, fs::Permissions::from_mode(0o755)).unwrap();
        git(
            &main,
            &["config", "core.hooksPath", custom_hooks.to_str().unwrap()],
        );
        let out_hooks = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &tmp.path().join("wt-custom-hook"),
            CreateMode::Detached,
            head_oid,
            None,
        )
        .unwrap();
        assert!(matches!(out_hooks, NativeCreateOutcome::Fallback));
        git(&main, &["config", "--unset", "core.hooksPath"]);

        // 3. Config-based safety gates (`core.autocrlf`, `core.eol`, `core.symlinks=false`,
        //    `core.sparseCheckout`, `worktree.useRelativePaths`).
        for (key, val) in [
            ("core.autocrlf", "true"),
            ("core.eol", "crlf"),
            ("core.symlinks", "false"),
            ("core.sparseCheckout", "true"),
            ("worktree.useRelativePaths", "true"),
        ] {
            git(&main, &["config", key, val]);
            let res = try_create_worktree(
                &ctx,
                &repo,
                &RepoConfig::load(&ctx.git_dir),
                &tmp.path().join("wt-cfg"),
                CreateMode::Detached,
                head_oid,
                None,
            )
            .unwrap();
            assert!(
                matches!(res, NativeCreateOutcome::Fallback),
                "expected fallback when {key}={val}"
            );
            git(&main, &["config", "--unset", key]);
        }

        // 4. Global/included `[filter "lfs"]` WITHOUT `.gitattributes` is inert
        //    in Git and must NOT disable the native fast path; adding a
        //    `.gitattributes` rule with `filter=lfs` MUST trigger fallback.
        let fake_global = tmp.path().join("fake-global.gitconfig");
        fs::write(
            &fake_global,
            "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\tprocess = git-lfs filter-process\n\trequired = true\n",
        )
        .unwrap();
        git(
            &main,
            &["config", "include.path", fake_global.to_str().unwrap()],
        );
        let wt_lfs_inert = tmp.path().join("wt-lfs-inert");
        let out_inert = try_create_worktree(
            &ctx,
            &repo,
            &RepoConfig::load(&ctx.git_dir),
            &wt_lfs_inert,
            CreateMode::Detached,
            head_oid,
            None,
        )
        .unwrap();
        assert!(
            matches!(out_inert, NativeCreateOutcome::Created { .. }),
            "inert [filter \"lfs\"] without .gitattributes must still use native fast path"
        );
        assert_eq!(git(&wt_lfs_inert, &["status", "--porcelain"]).trim(), "");
        git(&wt_lfs_inert, &["fsck", "--full"]);

        // 5. `.gitattributes` with `filter=...` triggers fallback.
        fs::write(main.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        git(&main, &["add", ".gitattributes"]);
        git(&main, &["commit", "-m", "add lfs attr"]);
        let head2 = repo.head().unwrap().peel_to_commit().unwrap().id();
        let out2 = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &tmp.path().join("wt-attr"),
            CreateMode::Detached,
            head2,
            None,
        )
        .unwrap();
        assert!(matches!(out2, NativeCreateOutcome::Fallback));

        // 6. `.gitmodules` in target tree triggers fallback.
        fs::remove_file(main.join(".gitattributes")).unwrap();
        fs::write(main.join(".gitmodules"), "[submodule \"x\"]\n").unwrap();
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-m", "add gitmodules"]);
        let head3 = repo.head().unwrap().peel_to_commit().unwrap().id();
        let out3 = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &tmp.path().join("wt-submod"),
            CreateMode::Detached,
            head3,
            None,
        )
        .unwrap();
        assert!(matches!(out3, NativeCreateOutcome::Fallback));
    }

    #[test]
    fn native_create_isolates_untracked_and_dirty_files_inside_tracked_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        fs::create_dir_all(main.join("src").join("clean_sub")).unwrap();
        fs::write(main.join("src").join("dirty.rs"), "committed\n").unwrap();
        fs::write(
            main.join("src").join("clean_sub").join("mod.rs"),
            "pub const OK: bool = true;\n",
        )
        .unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-m", "add src tree"]);

        // Dirty a tracked file and drop an untracked file directly inside `src/`.
        // `src/` must NOT be cloned as a whole, while `src/clean_sub/` stays clean.
        fs::write(
            main.join("src").join("dirty.rs"),
            "UNCOMMITTED LOCAL EDIT\n",
        )
        .unwrap();
        fs::write(main.join("src").join("leak.tmp"), "must not leak\n").unwrap();

        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let repo = git2::Repository::open_bare(&ctx.git_dir).unwrap();
        let repo_cfg = RepoConfig::load(&ctx.git_dir);
        let head_oid = repo.head().unwrap().peel_to_commit().unwrap().id();

        let dest = tmp.path().join("wt-iso");
        let outcome = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &dest,
            CreateMode::NewBranch { branch: "iso" },
            head_oid,
            None,
        )
        .unwrap();
        assert!(matches!(outcome, NativeCreateOutcome::Created { .. }));

        assert_eq!(
            fs::read_to_string(dest.join("src").join("dirty.rs")).unwrap(),
            "committed\n",
            "local dirty edit in main must never leak into new worktree"
        );
        assert!(
            !dest.join("src").join("leak.tmp").exists(),
            "untracked file inside tracked dir must never leak"
        );
        assert_eq!(
            fs::read_to_string(dest.join("src").join("clean_sub").join("mod.rs")).unwrap(),
            "pub const OK: bool = true;\n"
        );
        assert_eq!(git(&dest, &["status", "--porcelain"]).trim(), "");
        git(&dest, &["fsck", "--full"]);
    }

    #[test]
    fn native_create_handles_empty_commit_different_tree_and_dangling_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-b", "main"]);
        git(&main, &["config", "user.name", "Test"]);
        git(&main, &["config", "user.email", "test@example.com"]);
        git(&main, &["commit", "--allow-empty", "-m", "empty root"]);
        let empty_oid = git2::Oid::from_str(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        // Second commit adds a nested file + dangling symlink.
        fs::create_dir_all(main.join("sub")).unwrap();
        fs::write(main.join("sub").join("a.txt"), "hello\n").unwrap();
        std::os::unix::fs::symlink("does-not-exist", main.join("sub").join("broken.lnk")).unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-m", "with dangling symlink"]);
        let second_oid = git2::Oid::from_str(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let repo = git2::Repository::open_bare(&ctx.git_dir).unwrap();
        let repo_cfg = RepoConfig::load(&ctx.git_dir);

        // Worktree at empty root commit (differs from main HEAD -> Case 2!).
        let wt_empty = tmp.path().join("wt-empty");
        let out_empty = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &wt_empty,
            CreateMode::NewBranch { branch: "empty-br" },
            empty_oid,
            None,
        )
        .unwrap();
        assert!(matches!(out_empty, NativeCreateOutcome::Created { .. }));
        assert!(!wt_empty.join("sub").exists());
        assert_eq!(git(&wt_empty, &["status", "--porcelain"]).trim(), "");
        git(&wt_empty, &["fsck", "--full"]);

        // Worktree at second commit with dangling symlink.
        let wt_lnk = tmp.path().join("wt-lnk");
        let out_lnk = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &wt_lnk,
            CreateMode::Detached,
            second_oid,
            None,
        )
        .unwrap();
        assert!(matches!(out_lnk, NativeCreateOutcome::Created { .. }));
        assert_eq!(
            fs::read_link(wt_lnk.join("sub").join("broken.lnk")).unwrap(),
            Path::new("does-not-exist")
        );
        assert_eq!(git(&wt_lnk, &["status", "--porcelain"]).trim(), "");
        git(&wt_lnk, &["fsck", "--full"]);
    }

    #[test]
    fn rollback_guard_cleans_dest_admin_dir_and_created_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let repo = git2::Repository::open_bare(&ctx.git_dir).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("rollback-me", &head, false).unwrap();

        let (_, admin_dir) = allocate_admin_dir(&ctx.git_dir, "rb-wt").unwrap();
        let dest = tmp.path().join("rb-wt");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("partial.txt"), "x").unwrap();

        {
            let mut guard = RollbackGuard::new(ctx.git_dir.clone());
            guard.admin_dir = Some(admin_dir.clone());
            guard.dest_dir = Some(dest.clone());
            guard.created_branch = Some("rollback-me".to_string());
            // Drop without disarming -> must clean everything up.
        }

        assert!(!dest.exists(), "rollback must remove destination dir");
        assert!(!admin_dir.exists(), "rollback must remove admin dir");
        assert!(
            repo.find_branch("rollback-me", git2::BranchType::Local)
                .is_err(),
            "rollback must delete newly created branch ref"
        );
    }

    #[test]
    fn safety_gate_rejects_relative_hooks_shared_repo_and_bad_worktree_names() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let ctx = crate::repo::discover(Some(&main)).unwrap();
        let repo = git2::Repository::open_bare(&ctx.git_dir).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap().id();
        let repo_cfg = RepoConfig::load(&ctx.git_dir);

        // Relative core.hooksPath must fall back.
        git(&main, &["config", "core.hooksPath", ".githooks"]);
        let out = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &tmp.path().join("wt-rel-hooks"),
            CreateMode::Detached,
            head,
            None,
        )
        .unwrap();
        assert!(matches!(out, NativeCreateOutcome::Fallback));
        git(&main, &["config", "--unset", "core.hooksPath"]);

        // core.sharedRepository = group must fall back.
        git(&main, &["config", "core.sharedRepository", "group"]);
        let out = try_create_worktree(
            &ctx,
            &repo,
            &repo_cfg,
            &tmp.path().join("wt-shared"),
            CreateMode::Detached,
            head,
            None,
        )
        .unwrap();
        assert!(matches!(out, NativeCreateOutcome::Fallback));
        git(&main, &["config", "--unset", "core.sharedRepository"]);

        // Invalid refname worktree ids must be rejected.
        for bad in [
            "", ".", "..", ".hidden", "foo.lock", "a..b", "a:b", "a?b", "a*b", "a[b", "a~b", "a^b",
            "a b", "a@{b}",
        ] {
            assert!(
                !is_safe_worktree_name(bad),
                "expected {bad:?} to be rejected"
            );
        }
        assert!(is_safe_worktree_name("feat-123"));
        assert!(is_safe_worktree_name("café"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn read_unaligned_checked_and_toctou_stats_guard() {
        let small = [1u8, 2, 3];
        let err = macos_cow::read_unaligned_checked::<u32>(&small, 0, small.len()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err2 = macos_cow::read_unaligned_checked::<u32>(&[0u8; 8], 2, 5).unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            macos_cow::read_unaligned_checked::<u32>(&42u32.to_ne_bytes(), 0, 4).unwrap(),
            42
        );

        // Verify collect_one_dir_stats rejects unexpected files AND mtime/size drift.
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("sub");
        fs::create_dir(&dir).unwrap();
        let file_path = dir.join("a.txt");
        fs::write(&file_path, "hello").unwrap();
        let st = lstat_raw(&file_path).unwrap();

        let entries = vec![TargetEntry {
            path: b"sub/a.txt".to_vec(),
            mode: 0o100644,
            oid: [0u8; 20],
        }];
        let dir_tree = DirTree::build(&entries);
        let sub_idx = dir_tree.nodes[0].subdirs[0];
        let good_stamp = vec![Some(ScannedStamp {
            mtime_sec: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
            size: st.st_size as u64,
        })];

        let mut buf = Vec::new();
        let mut out = Vec::new();
        collect_one_dir_stats(
            sub_idx,
            tmp.path(),
            &dir_tree,
            &entries,
            &good_stamp,
            &mut buf,
            &mut out,
        )
        .unwrap();
        assert_eq!(out.len(), 1);

        // Size mismatch triggers TOCTOU error.
        let bad_stamp = vec![Some(ScannedStamp {
            mtime_sec: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
            size: (st.st_size as u64) + 1,
        })];
        out.clear();
        assert!(collect_one_dir_stats(
            sub_idx,
            tmp.path(),
            &dir_tree,
            &entries,
            &bad_stamp,
            &mut buf,
            &mut out,
        )
        .is_err());

        // Unexpected extra file triggers TOCTOU error.
        fs::write(dir.join("intruder.txt"), "oops").unwrap();
        out.clear();
        assert!(collect_one_dir_stats(
            sub_idx,
            tmp.path(),
            &dir_tree,
            &entries,
            &good_stamp,
            &mut buf,
            &mut out,
        )
        .is_err());
    }
}
