//! `wtm sweep` — free disk space by deleting build caches that the tools can
//! make again, in every worktree, and Xcode DerivedData that belongs to them.
//!
//! What may go is a short fixed list (`DART_CACHES`, `JS_CACHES`) next to
//! a tracked `pubspec.yaml` or `package.json`. On top of that, a directory is
//! left alone unless git ignores it and tracks nothing in it, and files that
//! look like secrets survive inside the ones that do go.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rayon::prelude::*;
use serde_json::{json, Value};

use crate::cli::{GlobalArgs, SweepArgs};
use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::model::WorktreeInfo;
use crate::platform::is_link;
use crate::remote::format_size;
use crate::repo::{self, canonicalize_lossy, RepoContext};
use crate::template::{self, TemplateContext};
use crate::worktree::{self, ListOptions};

/// Regenerable directories next to a `pubspec.yaml`.
const DART_CACHES: &[&str] = &[
    "build",
    ".dart_tool",
    "ios/Pods",
    "ios/.symlinks",
    "macos/Pods",
    "android/.gradle",
    "android/build",
    "android/app/build",
];

/// Regenerable directories next to a `package.json`. Opt-in.
const JS_CACHES: &[&str] = &["node_modules", ".turbo", ".next"];

/// Parse `90m`, `24h`, `7d`, `2w` or `30s`.
pub fn parse_duration(text: &str) -> std::result::Result<Duration, String> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let seconds = match &text[digits.len()..] {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        "w" => 7 * 24 * 60 * 60,
        "" if digits == "0" => 1,
        _ => 0,
    };
    digits
        .parse::<u64>()
        .ok()
        .filter(|_| seconds > 0)
        .and_then(|count| count.checked_mul(seconds))
        .map(Duration::from_secs)
        .ok_or_else(|| "use a number and a unit, such as 90m, 24h or 7d".to_string())
}

/// Files that are never deleted, wherever they are. Builds copy some of them
/// into their output, and nobody can tell such a copy from the only original.
fn is_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with(".env")
        || [
            "googleservice-info.plist",
            "google-services.json",
            "firebase_options.dart",
            "key.properties",
        ]
        .contains(&name.as_str())
        || [".jks", ".keystore", ".p12", ".p8"]
            .iter()
            .any(|ending| name.ends_with(ending))
}

/// What [`walk`] found, or deleted.
#[derive(Debug, Default)]
struct Tally {
    bytes: u64,
    /// The latest modification of any file or directory.
    newest: Option<SystemTime>,
    /// Secrets that stay.
    kept: Vec<PathBuf>,
    /// Folders with a `.git` *file*, and the git directory it names. Such a
    /// folder is a submodule, or a worktree of some other repository.
    checkouts: Vec<(PathBuf, PathBuf)>,
    /// Files with more than one name: `(names on disk, names seen, size)`.
    links: HashMap<(u64, u64), (u64, u64, u64)>,
    errors: Vec<String>,
}

impl Tally {
    fn merge(mut self, other: Tally) -> Tally {
        self.bytes += other.bytes;
        self.newest = self.newest.max(other.newest);
        self.kept.extend(other.kept);
        self.checkouts.extend(other.checkouts);
        for (id, (names, seen, size)) in other.links {
            self.links.entry(id).or_insert((names, 0, size)).1 += seen;
        }
        self.errors.extend(other.errors);
        self
    }

    fn saw(&mut self, meta: &fs::Metadata) {
        self.newest = self.newest.max(meta.modified().ok());
    }

    /// Count the disk space `meta` takes. A file with several names frees
    /// nothing until the last one is gone.
    #[cfg(unix)]
    fn count(&mut self, meta: &fs::Metadata) {
        use std::os::unix::fs::MetadataExt;
        let size = meta.blocks() * 512;
        if meta.is_dir() || meta.nlink() < 2 {
            self.bytes += size;
        } else {
            self.links
                .entry((meta.dev(), meta.ino()))
                .or_insert((meta.nlink(), 0, size))
                .1 += 1;
        }
    }

    #[cfg(not(unix))]
    fn count(&mut self, meta: &fs::Metadata) {
        if meta.is_file() {
            self.bytes += meta.len();
        }
    }

    fn total(&self) -> u64 {
        let gone = self
            .links
            .values()
            .filter(|(names, seen, _)| seen >= names)
            .map(|(_, _, size)| size);
        self.bytes + gone.sum::<u64>()
    }
}

/// Measure the directory `dir` or, with `delete`, delete it. One function does
/// both, so a dry run can't promise something else than what happens. Links
/// are never followed. With `keep_secrets`, secrets and the folders they are in stay.
fn walk(dir: &Path, delete: bool, keep_secrets: bool) -> Tally {
    let mut tally = Tally::default();
    let fail = |error: io::Error| format!("{}: {error}", dir.display());
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) => {
            tally.errors.push(fail(error));
            return tally;
        }
    };
    if is_link(&meta) {
        tally
            .errors
            .push(format!("{}: it is a link", dir.display()));
        return tally;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            tally.errors.push(fail(error));
            return tally;
        }
    };
    tally.saw(&meta);

    let entries: Vec<_> = entries.collect();
    let inside = entries
        .into_par_iter()
        .map(|entry| {
            let mut tally = Tally::default();
            let (path, meta) = match entry.and_then(|e| Ok((e.path(), e.metadata()?))) {
                Ok(found) => found,
                Err(error) => {
                    tally.errors.push(fail(error));
                    return tally;
                }
            };
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if keep_secrets && is_secret(&name) {
                tally.kept.push(path);
                return tally;
            }
            if meta.is_dir() && !is_link(&meta) {
                return walk(&path, delete, keep_secrets);
            }
            if name == ".git" && meta.is_file() {
                let git_dir = repo::parse_gitdir_file(&path, dir).unwrap_or_default();
                let git_dir = template::normalize(&git_dir);
                tally.checkouts.push((dir.to_path_buf(), git_dir));
            }
            tally.saw(&meta);
            if delete {
                if let Err(error) = crate::platform::remove_file_or_link(&path, &meta) {
                    tally.errors.push(format!("{}: {error}", path.display()));
                    return tally;
                }
            }
            tally.count(&meta);
            tally
        })
        .reduce(Tally::default, Tally::merge);
    tally = tally.merge(inside);

    if tally.kept.is_empty() && tally.errors.is_empty() {
        match if delete { fs::remove_dir(dir) } else { Ok(()) } {
            Ok(()) => tally.count(&meta),
            Err(error) => tally.errors.push(fail(error)),
        }
    }
    tally
}

/// The directories of a worktree that hold a tracked file called `marker`,
/// relative to its root, `""` for the root itself.
pub(super) fn tracked_dirs(index: &git2::Index, marker: &str) -> BTreeSet<String> {
    index
        .iter()
        .filter_map(|entry| {
            let path = String::from_utf8(entry.path).ok()?;
            let dir = path.strip_suffix(marker)?;
            (dir.is_empty() || dir.ends_with('/')).then(|| dir.trim_end_matches('/').to_string())
        })
        .collect()
}

pub(super) fn join_rel(dir: &str, name: &str) -> String {
    match dir {
        "" => name.to_string(),
        dir => format!("{dir}/{name}"),
    }
}

/// A tracked path in the way of deleting `rel`: in it, equal to it, or a
/// submodule around it. Letter case is ignored, because macOS and Windows
/// open `Build` when asked for `build`.
pub(super) fn tracked_in(tracked: &[Vec<u8>], rel: &str) -> Option<String> {
    let under = |path: &[u8], dir: &[u8]| {
        path.len() >= dir.len()
            && path[..dir.len()].eq_ignore_ascii_case(dir)
            && matches!(path.get(dir.len()), None | Some(b'/'))
    };
    tracked
        .iter()
        .find(|path| under(path, rel.as_bytes()) || under(rel.as_bytes(), path))
        .map(|path| String::from_utf8_lossy(path).into_owned())
}

/// One cache directory, and what happened to it.
#[derive(Debug)]
struct Cache {
    path: String,
    status: &'static str,
    bytes: u64,
    reason: Option<String>,
    kept: Vec<String>,
}

impl Cache {
    fn skipped(path: String, reason: String) -> Self {
        Cache {
            path,
            status: "skipped",
            bytes: 0,
            reason: Some(reason),
            kept: Vec::new(),
        }
    }

    fn counts(&self) -> bool {
        self.status != "skipped"
    }

    fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "status": self.status,
            "bytes": self.bytes,
            "reason": self.reason,
            "kept_files": self.kept,
        })
    }
}

#[derive(Debug)]
struct Swept {
    repo: PathBuf,
    name: String,
    path: PathBuf,
    /// Why the whole worktree was left alone.
    skipped: Option<String>,
    caches: Vec<Cache>,
}

impl Swept {
    fn bytes(&self) -> u64 {
        self.caches.iter().map(|c| c.bytes).sum()
    }
}

struct Options {
    dry_run: bool,
    min_age: Duration,
    include_main: bool,
    include_dirty: bool,
    js: bool,
}

impl Options {
    /// Why something last used at `used` is too fresh to delete.
    fn too_fresh(&self, used: Option<SystemTime>) -> Option<String> {
        let used = used?;
        // A time in the future counts as now.
        let age = used.elapsed().unwrap_or_default();
        (age < self.min_age).then(|| format!("used {}", super::add::ago(used)))
    }

    /// Why the changes in the worktree at `path` keep it from being swept.
    fn dirty(&self, path: &Path) -> Option<String> {
        if self.include_dirty {
            return None;
        }
        match super::remove::is_dirty(path) {
            Ok(false) => None,
            Ok(true) => Some("uncommitted changes".into()),
            Err(error) => Some(format!("could not check for changes: {error}")),
        }
    }

    /// Delete `dir`, or only say what deleting it would free.
    fn delete(&self, dir: &Path, found: Tally, keep_secrets: bool) -> (&'static str, Tally) {
        if self.dry_run {
            return ("would_remove", found);
        }
        let done = walk(dir, true, keep_secrets);
        let status = if done.errors.is_empty() {
            "removed"
        } else {
            "failed"
        };
        (status, done)
    }
}

fn first_errors(errors: &[String]) -> Option<String> {
    let more = errors.len().saturating_sub(1);
    let first = errors.first()?;
    Some(match more {
        0 => first.clone(),
        more => format!("{first} (and {more} more)"),
    })
}

fn sweep_worktree(
    repo: &Path,
    info: &WorktreeInfo,
    worktrees: &[PathBuf],
    options: &Options,
) -> Swept {
    let root = canonicalize_lossy(&info.path);
    let mut swept = Swept {
        repo: repo.to_path_buf(),
        name: info.display_name().to_string(),
        path: root.clone(),
        skipped: None,
        caches: Vec::new(),
    };
    match sweep_caches(&root, info, worktrees, options) {
        Ok(caches) => swept.caches = caches,
        Err(reason) => swept.skipped = Some(reason),
    }
    swept
}

fn sweep_caches(
    root: &Path,
    info: &WorktreeInfo,
    worktrees: &[PathBuf],
    options: &Options,
) -> std::result::Result<Vec<Cache>, String> {
    if info.is_main && !options.include_main {
        return Err("the main worktree (use --include-main)".into());
    }
    if crate::platform::is_foreign_path(&info.path) {
        return Err("it belongs to another operating system".into());
    }
    if info.is_missing {
        return Err("its folder is missing".into());
    }
    if let Some(reason) = options.dirty(root) {
        return Err(reason);
    }

    // No index, no proof that nothing in a cache is tracked: leave it all.
    let unreadable = |error: git2::Error| format!("could not read its git index: {error}");
    let git = git2::Repository::open(root).map_err(unreadable)?;
    let index = git.index().map_err(unreadable)?;
    let tracked: Vec<Vec<u8>> = index.iter().map(|entry| entry.path).collect();

    let mut rels: BTreeSet<String> = BTreeSet::new();
    let mut add = |marker: &str, caches: &[&str]| {
        for dir in tracked_dirs(&index, marker) {
            rels.extend(caches.iter().map(|cache| join_rel(&dir, cache)));
        }
    };
    add("pubspec.yaml", DART_CACHES);
    if options.js {
        add("package.json", JS_CACHES);
    }

    let mut caches = Vec::new();
    let mut found = Vec::new();
    for rel in rels {
        let dir = root.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        // A link anywhere on the way would lead the deletion out of here.
        let linked = Path::new(&rel)
            .ancestors()
            .filter(|part| *part != Path::new(""))
            .any(|part| fs::symlink_metadata(root.join(part)).is_ok_and(|meta| is_link(&meta)));
        let reason = if linked {
            Some("a symlink leads to it".to_string())
        } else if !meta.is_dir() {
            Some("not a directory".to_string())
        } else if let Some(path) = tracked_in(&tracked, &rel) {
            Some(format!("git tracks {path}"))
        } else if !git.is_path_ignored(format!("{rel}/")).unwrap_or(false) {
            Some("git does not ignore it, so it may be unsaved work".to_string())
        } else if worktrees.iter().any(|path| path.starts_with(&dir)) {
            Some("a worktree is in it".to_string())
        } else {
            None
        };
        if let Some(reason) = reason {
            caches.push(Cache::skipped(rel, reason));
            continue;
        }
        let tally = walk(&dir, false, true);
        // Packages that Xcode fetches bring submodules whose git directory is
        // in the cache too. Anything else is somebody's checkout.
        let foreign = |(_, git_dir): &&(PathBuf, PathBuf)| !git_dir.starts_with(&dir);
        if let Some((checkout, _)) = tally.checkouts.iter().find(foreign) {
            let reason = format!("{} is a git checkout", checkout.display());
            caches.push(Cache::skipped(rel, reason));
        } else {
            found.push((rel, dir, tally));
        }
    }

    // One fresh cache protects the others: a build uses several at once. A
    // checkout or commit counts as well, even if nothing was built since.
    let git_dir = git.path();
    let last_used = found
        .iter()
        .map(|(_, _, tally)| tally.newest)
        .chain(["HEAD", "logs/HEAD"].map(|name| {
            fs::metadata(git_dir.join(name))
                .and_then(|meta| meta.modified())
                .ok()
        }))
        .max()
        .flatten();
    if !found.is_empty() {
        if let Some(reason) = options.too_fresh(last_used) {
            return Err(reason);
        }
    }

    for (rel, dir, tally) in found {
        // Nothing but the secrets an earlier sweep left.
        if tally.total() == 0 && !tally.kept.is_empty() {
            continue;
        }
        let (status, done) = options.delete(&dir, tally, true);
        let mut kept: Vec<String> = done
            .kept
            .iter()
            .map(|path| {
                let path = path.strip_prefix(root).unwrap_or(path);
                path.to_string_lossy().into_owned()
            })
            .collect();
        kept.sort();
        caches.push(Cache {
            path: rel,
            status,
            bytes: done.total(),
            reason: first_errors(&done.errors),
            kept,
        });
    }
    caches.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(caches)
}

/// One folder in Xcode's DerivedData and the workspace it was built from.
#[derive(Debug, Clone)]
struct DerivedData {
    dir: PathBuf,
    workspace: PathBuf,
}

fn read_derived_data(root: &Path) -> Vec<DerivedData> {
    let entries = fs::read_dir(root).into_iter().flatten().flatten();
    let mut found: Vec<DerivedData> = entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let plist = fs::read_to_string(entry.path().join("info.plist")).ok()?;
            Some(DerivedData {
                dir: entry.path(),
                workspace: resolve(Path::new(&workspace_path(&plist)?)),
            })
        })
        .filter(|data| data.workspace.is_absolute())
        .collect();
    found.sort_by(|a, b| a.dir.cmp(&b.dir));
    found
}

/// `WorkspacePath` from Xcode's `info.plist`, which Xcode writes as XML.
fn workspace_path(plist: &str) -> Option<String> {
    let (_, rest) = plist.split_once("<key>WorkspacePath</key>")?;
    let value = rest.trim_start().strip_prefix("<string>")?;
    let (value, _) = value.split_once("</string>")?;
    let plain = value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    (!plain.is_empty()).then_some(plain)
}

/// [`canonicalize_lossy`] for a path that may be gone: resolves the part that
/// still exists, so it compares equal to paths of things next to it.
fn resolve(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|part| {
            let real = crate::platform::canonicalize(part).ok()?;
            Some(match path.strip_prefix(part) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            })
        })
        .unwrap_or_else(|| path.to_path_buf())
}

/// A path on a disk that is not connected looks deleted, but is not.
fn is_unmounted(path: &Path) -> bool {
    path.strip_prefix("/Volumes").is_ok_and(|rest| {
        rest.components()
            .next()
            .is_some_and(|disk| !Path::new("/Volumes").join(disk).exists())
    })
}

/// The folders where this repository keeps its worktrees, and nobody else
/// does. A workspace that is gone from one of them was a worktree of ours.
fn worktree_homes(ctx: &RepoContext, config: &Config, worktrees: &[PathBuf]) -> Vec<PathBuf> {
    let template = TemplateContext {
        repo_name: &ctx.repo_name,
        branch: "x",
        main_root: &ctx.main_root,
    };
    let rendered = template::render(&config.path_template, &template).ok();
    let user_home = crate::platform::home_env().map(|home| resolve(Path::new(&home)));
    let homes: BTreeSet<PathBuf> = worktrees
        .iter()
        .filter(|path| **path != ctx.main_root)
        .chain(rendered.as_ref())
        .filter_map(|path| Some(resolve(path.parent()?)))
        .collect();
    homes
        .into_iter()
        .filter(|home| !ctx.main_root.starts_with(home))
        .filter(|home| {
            !user_home
                .as_ref()
                .is_some_and(|user| user.starts_with(home))
        })
        .filter(|home| {
            // A checkout of ours shows that we use the folder, and one of any
            // other repository that we share it. An empty one shows nothing.
            let entries = fs::read_dir(home).into_iter().flatten().flatten();
            let mut ours = entries
                .map(|entry| entry.path())
                .filter(|dir| dir.join(".git").exists())
                .map(|dir| repo::discover(Some(&dir)).is_ok_and(|c| c.git_dir == ctx.git_dir))
                .peekable();
            ours.peek().is_some() && ours.all(|ours| ours)
        })
        .collect()
}

enum Owner<'a> {
    /// Built from a worktree that is still there.
    Worktree {
        is_main: bool,
        path: &'a Path,
    },
    Gone,
    /// Not ours, or not certain.
    Unknown,
}

fn owner<'a>(
    workspace: &Path,
    items: &[WorktreeInfo],
    worktrees: &'a [PathBuf],
    homes: &[PathBuf],
) -> Owner<'a> {
    // The deepest match wins: worktrees can be inside the main one.
    let holder = items
        .iter()
        .zip(worktrees)
        .filter(|(_, path)| workspace.starts_with(path))
        .max_by_key(|(_, path)| path.components().count());
    // The folder that held the workspace, directly in a home, is gone. If it
    // is still there, only the workspace was moved.
    let deleted_from = |home: &PathBuf| {
        let rest = workspace.strip_prefix(home).ok();
        rest.and_then(|rest| rest.components().next())
            .is_some_and(|folder| !home.join(folder).exists())
    };
    match holder {
        Some((info, path)) if !info.is_missing => {
            // `<main>/.worktrees/<deleted>` is under main, and in a home.
            if homes
                .iter()
                .any(|home| home.starts_with(path) && deleted_from(home))
            {
                Owner::Gone
            } else {
                Owner::Worktree {
                    is_main: info.is_main,
                    path,
                }
            }
        }
        // A lock says the folder comes back, such as one on a removable disk.
        Some((info, _)) if info.is_locked => Owner::Unknown,
        _ if workspace.exists() || is_unmounted(workspace) => Owner::Unknown,
        Some(_) => Owner::Gone,
        None if homes.iter().any(deleted_from) => Owner::Gone,
        None => Owner::Unknown,
    }
}

#[derive(Debug)]
struct SweptData {
    data: DerivedData,
    why: &'static str,
    result: Cache,
}

/// Delete the DerivedData of this repository's worktrees, taking what it
/// decides about out of `all`.
fn sweep_derived_data(
    all: &mut Vec<DerivedData>,
    items: &[WorktreeInfo],
    worktrees: &[PathBuf],
    homes: &[PathBuf],
    options: &Options,
) -> Vec<SweptData> {
    let mut ours = Vec::new();
    all.retain(|data| {
        let (why, worktree) = match owner(&data.workspace, items, worktrees, homes) {
            Owner::Worktree { is_main, path } if !is_main || options.include_main => {
                ("stale", Some(path))
            }
            Owner::Gone => ("orphaned", None),
            _ => return true,
        };
        ours.push((data.clone(), why, worktree));
        false
    });
    ours.into_par_iter()
        .map(|(data, why, worktree)| {
            let path = data.dir.to_string_lossy().into_owned();
            let found = walk(&data.dir, false, false);
            // Data of a worktree that is gone is of no use, however new it is.
            let keep = worktree.and_then(|path| {
                let dirty = options.dirty(path);
                dirty.or_else(|| options.too_fresh(found.newest))
            });
            let result = match keep {
                Some(reason) => Cache::skipped(path, reason),
                None => {
                    let (status, done) = options.delete(&data.dir, found, false);
                    Cache {
                        path,
                        status,
                        bytes: done.total(),
                        reason: first_errors(&done.errors),
                        kept: Vec::new(),
                    }
                }
            };
            SweptData { data, why, result }
        })
        .collect()
}

/// The repositories to sweep. With `--all`, one that can't be opened is
/// reported and skipped; it may be on a disk that is not connected.
fn repositories(args: &SweepArgs, global: &GlobalArgs) -> Result<Vec<(RepoContext, Config)>> {
    if !args.all {
        return Ok(vec![super::prepare(global)?]);
    }
    let mut repos: Vec<(RepoContext, Config)> = Vec::new();
    // The one you are in counts even if the app never opened it.
    if let Ok(ctx) = repo::discover(global.repo.as_deref()) {
        let config = config::load(&ctx);
        repos.push((ctx, config));
    }
    for entry in crate::registry::load().entries() {
        match repo::discover(Some(&entry.path)) {
            Ok(ctx) if repos.iter().any(|(seen, _)| seen.git_dir == ctx.git_dir) => {}
            Ok(ctx) => {
                let config = config::load(&ctx);
                repos.push((ctx, config));
            }
            Err(error) if !global.quiet => {
                eprintln!("warning: skipping {}: {error}", entry.path.display());
            }
            Err(_) => {}
        }
    }
    if repos.is_empty() {
        return Err(Error::Other(
            "no repositories to sweep; open one in the wtm app, or run this inside one".into(),
        ));
    }
    if !global.quiet {
        for problem in repos.iter().flat_map(|(_, config)| &config.problems) {
            eprintln!("warning: {problem}");
        }
    }
    Ok(repos)
}

pub fn run(args: &SweepArgs, global: &GlobalArgs) -> Result<()> {
    if args.derived_data && !cfg!(target_os = "macos") {
        return Err(Error::Other("--derived-data only works on macOS".into()));
    }
    let mut derived = match crate::platform::home_env().filter(|_| args.derived_data) {
        Some(home) => {
            read_derived_data(&Path::new(&home).join("Library/Developer/Xcode/DerivedData"))
        }
        None => Vec::new(),
    };

    let mut swept: Vec<Swept> = Vec::new();
    let mut data: Vec<SweptData> = Vec::new();
    for (ctx, config) in repositories(args, global)? {
        let options = Options {
            dry_run: args.dry_run,
            min_age: args.min_age,
            include_main: args.include_main,
            include_dirty: args.include_dirty,
            js: args.js || config.sweep_js,
        };
        let items = worktree::list(&ctx, &ListOptions::default())?;
        let worktrees: Vec<PathBuf> = items.iter().map(|info| resolve(&info.path)).collect();
        if !derived.is_empty() {
            let homes = worktree_homes(&ctx, &config, &worktrees);
            data.extend(sweep_derived_data(
                &mut derived,
                &items,
                &worktrees,
                &homes,
                &options,
            ));
        }
        swept.par_extend(
            items
                .par_iter()
                .map(|info| sweep_worktree(&ctx.main_root, info, &worktrees, &options)),
        );
    }

    let failures: Vec<String> = swept
        .iter()
        .flat_map(|worktree| worktree.caches.iter())
        .chain(data.iter().map(|data| &data.result))
        .filter(|cache| cache.status == "failed")
        .filter_map(|cache| cache.reason.clone())
        .collect();
    if args.json {
        print_json(args, &swept, &data, &failures);
    } else {
        print_text(args, global, &swept, &data);
    }
    if !failures.is_empty() {
        return Err(Error::Other(format!(
            "sweep completed with {} failure(s): {}",
            failures.len(),
            failures.join("; ")
        )));
    }
    Ok(())
}

fn total(swept: &[Swept], data: &[SweptData]) -> u64 {
    swept.iter().map(Swept::bytes).sum::<u64>() + data.iter().map(|d| d.result.bytes).sum::<u64>()
}

fn print_json(args: &SweepArgs, swept: &[Swept], data: &[SweptData], failures: &[String]) {
    let bytes = total(swept, data);
    let worktrees: Vec<Value> = swept
        .iter()
        .map(|worktree| {
            json!({
                "repo": worktree.repo,
                "name": worktree.name,
                "path": worktree.path,
                "bytes": worktree.bytes(),
                "skipped": worktree.skipped,
                "caches": worktree.caches.iter().map(Cache::to_json).collect::<Vec<_>>(),
            })
        })
        .collect();
    let derived: Vec<Value> = data
        .iter()
        .map(|data| {
            let mut object = data.result.to_json();
            object["workspace"] = json!(data.data.workspace);
            object["kind"] = json!(data.why);
            object
        })
        .collect();
    crate::output::print_json(&json!({
        "ok": failures.is_empty(),
        "action": "sweep",
        "dry_run": args.dry_run,
        "min_age_seconds": args.min_age.as_secs(),
        "reclaimed_bytes": if args.dry_run { 0 } else { bytes },
        "reclaimable_bytes": if args.dry_run { bytes } else { 0 },
        "worktrees": worktrees,
        "derived_data": derived,
        "failures": failures,
    }));
}

fn print_text(args: &SweepArgs, global: &GlobalArgs, swept: &[Swept], data: &[SweptData]) {
    let mut count = 0;
    let mut repo = None;
    for worktree in swept {
        if worktree.caches.iter().any(Cache::counts) {
            count += 1;
            if args.all && repo.replace(&worktree.repo) != Some(&worktree.repo) {
                println!("{}", worktree.repo.display());
            }
            println!("{}  {}", worktree.name, format_size(worktree.bytes()));
            for cache in worktree.caches.iter().filter(|cache| cache.counts()) {
                let note = match cache.kept.len() {
                    0 => String::new(),
                    n => format!("  (keeping {n} file(s) that look like secrets)"),
                };
                println!("  {}  {}{note}", cache.path, format_size(cache.bytes));
                if global.verbose {
                    cache.kept.iter().for_each(|kept| println!("    {kept}"));
                }
            }
        }
        if global.quiet {
            continue;
        }
        // Unused worktrees and the main one are the normal case, not news.
        if let Some(reason) = &worktree.skipped {
            if global.verbose {
                eprintln!("skipping '{}': {reason}", worktree.name);
            }
        }
        for cache in worktree.caches.iter().filter(|cache| !cache.counts()) {
            let reason = cache.reason.as_deref().unwrap_or_default();
            eprintln!("skipping {}/{}: {reason}", worktree.name, cache.path);
        }
    }
    let mut derived_count = 0;
    for SweptData { data, why, result } in data {
        if result.counts() {
            derived_count += 1;
            println!(
                "{}  {}  [{why}: {}]",
                result.path,
                format_size(result.bytes),
                data.workspace.display()
            );
        } else if global.verbose {
            let reason = result.reason.as_deref().unwrap_or_default();
            eprintln!("skipping {}: {reason}", result.path);
        }
    }

    if global.quiet {
        return;
    }
    let skipped = swept.iter().filter(|w| w.skipped.is_some()).count();
    if count + derived_count == 0 {
        eprintln!("nothing to sweep");
    } else {
        let verb = if args.dry_run { "would free" } else { "freed" };
        let mut from = format!("{count} worktree(s)");
        if derived_count > 0 {
            from.push_str(&format!(" and {derived_count} DerivedData folder(s)"));
        }
        eprintln!("{verb} {} from {from}", format_size(total(swept, data)));
    }
    if skipped > 0 && !global.verbose {
        eprintln!("left {skipped} worktree(s) alone (see why with --verbose)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_need_a_number_and_a_unit() {
        let hours = |n: u64| Ok(Duration::from_secs(n * 3600));
        assert_eq!(parse_duration("24h"), hours(24));
        assert_eq!(parse_duration("7d"), hours(7 * 24));
        assert_eq!(parse_duration("2w"), hours(14 * 24));
        assert_eq!(parse_duration("90m").unwrap().as_secs(), 5400);
        assert_eq!(parse_duration("0s"), Ok(Duration::ZERO));
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
        for bad in ["", "h", "24", "-1h", "1.5h", "7 days", "99999999999999999w"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn secrets_are_recognized_in_any_letter_case() {
        for name in [
            ".env",
            ".env.local",
            "GoogleService-Info.plist",
            "google-services.json",
            "firebase_options.dart",
            "upload.JKS",
            "dist.p12",
            "AuthKey_X.p8",
            "key.properties",
        ] {
            assert!(is_secret(name), "{name}");
        }
        for name in ["app.dill", "env", "Info.plist", "main.dart"] {
            assert!(!is_secret(name), "{name}");
        }
    }

    #[test]
    fn a_tracked_path_blocks_its_folder_in_any_letter_case() {
        let tracked = ["Build/keep.txt", "builder/x", "ios", "app/.dart_tool"]
            .map(|path| path.as_bytes().to_vec());
        assert_eq!(
            tracked_in(&tracked, "build").as_deref(),
            Some("Build/keep.txt")
        );
        // A submodule around the cache, and one in its place.
        assert_eq!(tracked_in(&tracked, "ios/Pods").as_deref(), Some("ios"));
        assert!(tracked_in(&tracked, "app/.dart_tool").is_some());
        assert_eq!(tracked_in(&tracked, "app/build"), None);
        assert_eq!(tracked_in(&tracked, "buil"), None);
    }

    #[test]
    fn workspace_path_is_read_from_an_xcode_plist() {
        let plist = "<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n\
            \t<key>LastAccessedDate</key>\n\t<date>2027-01-02T16:36:12Z</date>\n\
            \t<key>WorkspacePath</key>\n\t<string>/w/a &amp;lt; b/Runner.xcworkspace</string>\n\
            </dict>\n</plist>\n";
        assert_eq!(
            workspace_path(plist).as_deref(),
            Some("/w/a &lt; b/Runner.xcworkspace")
        );
        assert_eq!(workspace_path("bplist00"), None);
        assert_eq!(
            workspace_path("<key>WorkspacePath</key><string></string>"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_link_counts_only_when_its_last_name_goes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("cache");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a"), vec![1u8; 64 * 1024]).unwrap();
        let alone = walk(&dir, false, true).total();
        assert!(alone >= 64 * 1024);

        fs::hard_link(dir.join("a"), dir.join("b")).unwrap();
        assert_eq!(walk(&dir, false, true).total(), alone);

        fs::hard_link(dir.join("a"), tmp.path().join("outside")).unwrap();
        assert!(walk(&dir, false, true).total() < 64 * 1024);
    }

    #[test]
    fn an_unconnected_disk_is_not_a_deleted_worktree() {
        assert!(is_unmounted(Path::new("/Volumes/wtm-no-such-disk/app")));
        assert!(!is_unmounted(Path::new("/tmp/wtm-no-such-folder")));
    }
}
