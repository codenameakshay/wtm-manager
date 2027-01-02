//! `wtm hydrate` — get a fresh Flutter or Dart worktree ready from another
//! worktree of the same repository, instead of resolving and compiling again.
//!
//! Everything copied here is a cache keyed on the resolved packages, so it is
//! only reused when both worktrees resolve to the same ones. Several of these
//! files name the worktree they were made in; those paths are rewritten, or
//! the new worktree would quietly use files of the old one.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use super::sweep::{join_rel, tracked_dirs, tracked_in};
use crate::cli::{GlobalArgs, HydrateArgs};
use crate::config::{Config, CopyEntry, CopyMode};
use crate::error::{Error, Result};
use crate::platform::is_link;
use crate::remote::format_size;
use crate::repo::{canonicalize_lossy, RepoContext};
use crate::setup;
use crate::template::normalize;
use crate::worktree;

/// Compiled caches copied whole, relative to a package: the compiled
/// `build_runner` script, and native libraries with the record of what they
/// were built from. Flutter builds them again without that record, whatever is
/// in `build/native_assets`. Their tools compare the contents of every input
/// before they use one of these, so a change here is still noticed.
const CACHES: &[(&str, &str)] = &[
    (".dart_tool/build/entrypoint", "build_runner"),
    (".dart_tool/hooks_runner", "native_assets"),
    ("build/native_assets", "native_assets"),
];

/// Files that pub and Flutter write next to `package_config.json`. Flutter
/// resolves again when `package_graph.json` or `version` is missing.
const CONFIG_COMPANIONS: &[&str] = &["version", "package_graph.json", "package_config_subset"];

const PACKAGE_CONFIG: &str = ".dart_tool/package_config.json";
const WORKSPACE_REF: &str = ".dart_tool/pub/workspace_ref.json";

/// Files that choose the Flutter SDK. The package config names the SDK, so it
/// can't move between worktrees that use different ones.
const SDK_PINS: &[&str] = &[".fvmrc", ".fvm/fvm_config.json", ".tool-versions"];

#[derive(Debug)]
struct Item {
    path: String,
    kind: &'static str,
    /// `copied`, `would_copy`, `skipped` or `failed`.
    status: &'static str,
    bytes: u64,
    reason: Option<String>,
}

/// What hydrating a worktree did.
#[derive(Debug)]
pub struct Report {
    source: PathBuf,
    target: PathBuf,
    dry_run: bool,
    items: Vec<Item>,
}

impl Report {
    fn failures(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| item.status == "failed")
            .map(|item| format!("{}: {}", item.path, item.reason.as_deref().unwrap_or("")))
            .collect()
    }

    pub(super) fn to_json(&self) -> Value {
        let failures = self.failures();
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|item| {
                json!({
                    "path": item.path,
                    "kind": item.kind,
                    "status": item.status,
                    "bytes": item.bytes,
                    "reason": item.reason,
                })
            })
            .collect();
        json!({
            "ok": failures.is_empty(),
            "action": "hydrate",
            "dry_run": self.dry_run,
            "source": self.source,
            "target": self.target,
            "items": items,
            "failures": failures,
        })
    }

    fn counted(&self) -> impl Iterator<Item = &Item> {
        self.items
            .iter()
            .filter(|item| matches!(item.status, "copied" | "would_copy"))
    }

    /// One line for `wtm add`, plus one for everything that was not copied.
    pub(super) fn print_summary(&self) {
        for failure in self.failures() {
            eprintln!("warning: could not hydrate {failure}");
        }
        for item in &self.items {
            if let ("skipped", Some(reason)) = (item.status, &item.reason) {
                eprintln!("not hydrated: {}: {reason}", item.path);
            }
        }
        let bytes = self.counted().map(|item| item.bytes).sum();
        match self.counted().count() {
            0 => eprintln!("nothing to hydrate"),
            n => eprintln!("hydrated {n} item(s), {}", format_size(bytes)),
        }
    }

    fn add(
        &mut self,
        path: String,
        kind: &'static str,
        outcome: std::result::Result<u64, Problem>,
    ) {
        let (status, bytes, reason) = match outcome {
            Ok(bytes) if self.dry_run => ("would_copy", bytes, None),
            Ok(bytes) => ("copied", bytes, None),
            Err(Problem::Skip(reason)) => ("skipped", 0, Some(reason)),
            Err(Problem::Fail(reason)) => ("failed", 0, Some(reason)),
        };
        self.items.push(Item {
            path,
            kind,
            status,
            bytes,
            reason,
        });
    }
}

/// Why something was not copied.
#[derive(Debug, Clone)]
enum Problem {
    /// It should not be, or need not be.
    Skip(String),
    Fail(String),
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Problem::Fail(error.to_string())
    }
}

impl From<Error> for Problem {
    fn from(error: Error) -> Self {
        Problem::Fail(error.to_string())
    }
}

fn skip<T>(reason: impl Into<String>) -> std::result::Result<T, Problem> {
    Err(Problem::Skip(reason.into()))
}

const ALREADY_THERE: &str = "already there";

struct Hydration<'a> {
    source: &'a Path,
    target: &'a Path,
    force: bool,
    dry_run: bool,
}

pub fn run(args: &HydrateArgs, global: &GlobalArgs) -> Result<()> {
    let (ctx, config) = super::prepare(global)?;
    let target = match &args.worktree {
        Some(named) => find(&ctx, named)?,
        None => current(&ctx)?,
    };
    let source = match &args.from {
        Some(named) => find(&ctx, named)?,
        None => ctx.main_root.clone(),
    };
    if source == target {
        return Err(Error::Other(format!(
            "can't hydrate {} from itself; name another worktree, or one to copy from with --from",
            target.display()
        )));
    }

    let hydration = Hydration {
        source: &source,
        target: &target,
        force: args.force,
        dry_run: args.dry_run,
    };
    let mut report = hydration.report();
    hydration.packages(&mut report);
    hydration.local_files(&ctx, &config, &mut report);

    if args.json {
        crate::output::print_json(&report.to_json());
    } else {
        print_text(&report, global.quiet);
    }
    let failures = report.failures();
    if failures.is_empty() {
        return Ok(());
    }
    Err(Error::Other(format!(
        "hydrate completed with {} failure(s): {}",
        failures.len(),
        failures.join("; ")
    )))
}

/// The part of `wtm hydrate` that `wtm add` runs: the package configs and
/// compiled caches, but not the local files, which are up to its setup.
pub(super) fn caches(source: &Path, target: &Path) -> Report {
    let source = canonicalize_lossy(source);
    let target = canonicalize_lossy(target);
    let hydration = Hydration {
        source: &source,
        target: &target,
        force: false,
        dry_run: false,
    };
    let mut report = hydration.report();
    hydration.packages(&mut report);
    report
}

fn print_text(report: &Report, quiet: bool) {
    for item in &report.items {
        let verb = match item.status {
            "copied" => "copied",
            "would_copy" => "would copy",
            _ if quiet => continue,
            "failed" => "failed",
            _ => "skipped",
        };
        match &item.reason {
            Some(reason) => eprintln!("{verb} {}: {reason}", item.path),
            None => println!("{verb} {} ({})", item.path, format_size(item.bytes)),
        }
    }
    if report.items.is_empty() && !quiet {
        eprintln!("nothing to hydrate: no Dart packages, and no files in `setup.copy`");
    }
}

/// A worktree of this repository, given as a path or a name.
fn find(ctx: &RepoContext, named: &str) -> Result<PathBuf> {
    let path = Path::new(named);
    if path.is_dir() {
        if let Some(found) = worktree::containing_light(ctx, path)? {
            return Ok(canonicalize_lossy(&found.path));
        }
    }
    let found = worktree::find_light(ctx, named)?;
    crate::platform::ensure_local(&found.path)?;
    if found.is_missing || !found.path.is_dir() {
        return Err(Error::Other(format!(
            "the folder of worktree '{named}' is missing: {}",
            found.path.display()
        )));
    }
    Ok(canonicalize_lossy(&found.path))
}

fn current(ctx: &RepoContext) -> Result<PathBuf> {
    let found = worktree::containing_light(ctx, &std::env::current_dir()?)?;
    found
        .map(|found| canonicalize_lossy(&found.path))
        .ok_or_else(|| Error::Other("not inside a worktree; name the one to hydrate".into()))
}

impl Hydration<'_> {
    fn report(&self) -> Report {
        Report {
            source: self.source.to_path_buf(),
            target: self.target.to_path_buf(),
            dry_run: self.dry_run,
            items: Vec::new(),
        }
    }

    fn packages(&self, report: &mut Report) {
        let index = git2::Repository::open(self.target).and_then(|repo| repo.index());
        let dirs = match index {
            Ok(index) => tracked_dirs(&index, "pubspec.yaml"),
            Err(error) => {
                let problem = Problem::Fail(format!("could not read its git index: {error}"));
                report.add(".".into(), "package_config", Err(problem));
                return;
            }
        };

        // Packages of one pub workspace share the lock file, and the package
        // config, of its root. Check each of those once.
        let mut roots: BTreeMap<String, bool> = BTreeMap::new();
        for dir in dirs {
            let root = self.workspace_root(&dir).unwrap_or_else(|| dir.clone());
            // Nothing was ever resolved here: an example, or a template.
            if !self.source.join(&root).join("pubspec.lock").exists() {
                continue;
            }
            let usable = *roots.entry(root.clone()).or_insert_with(|| {
                let rel = join_rel(&root, PACKAGE_CONFIG);
                match self.package_config(&root) {
                    Ok(contents) => {
                        let wrote = self.write_package_config(&root, &contents);
                        // The caches are of no use without a package config.
                        let usable = match &wrote {
                            Ok(_) => true,
                            Err(Problem::Skip(reason)) => reason == ALREADY_THERE,
                            Err(Problem::Fail(_)) => false,
                        };
                        report.add(rel, "package_config", wrote);
                        usable
                    }
                    Err(problem) => {
                        report.add(rel, "package_config", Err(problem));
                        false
                    }
                }
            });
            if !usable {
                continue;
            }
            // Written by pub next to the package config, so not worth a line.
            let reference = join_rel(&dir, WORKSPACE_REF);
            if let Err(problem @ Problem::Fail(_)) = self.copy_small(&reference) {
                report.add(reference, "package_config", Err(problem));
            }
            for (cache, kind) in CACHES {
                let rel = join_rel(&dir, cache);
                if self.source.join(&rel).symlink_metadata().is_ok() {
                    let copied = self.cache(&rel);
                    report.add(rel, kind, copied);
                }
            }
        }
    }

    /// The package that the pub workspace member `dir` resolves with.
    fn workspace_root(&self, dir: &str) -> Option<String> {
        let reference = self.source.join(join_rel(dir, WORKSPACE_REF));
        let parsed: Value = serde_json::from_slice(&fs::read(&reference).ok()?).ok()?;
        let root = Path::new(parsed.get("workspaceRoot")?.as_str()?);
        let root = normalize(&reference.parent()?.join(root));
        let rel = root.strip_prefix(self.source).ok()?;
        Some(rel.to_str()?.replace('\\', "/"))
    }

    /// The source's package config, made to fit the target, or why the target
    /// would not resolve to the same packages.
    fn package_config(&self, root: &str) -> std::result::Result<Vec<u8>, Problem> {
        let source = self.source.join(root);
        let target = self.target.join(root);
        let Ok(lock) = fs::read(target.join("pubspec.lock")) else {
            return skip("this worktree has no pubspec.lock");
        };
        if fs::read(source.join("pubspec.lock"))? != lock {
            return skip("pubspec.lock is different here; run `pub get`");
        }
        for pin in SDK_PINS {
            for (from, to) in [(self.source, self.target), (&source, &target)] {
                let pinned = |worktree: &Path| fs::read(worktree.join(pin)).ok();
                let (theirs, ours) = (pinned(from), pinned(to));
                // A new worktree never has the files git ignores, and `.fvm`
                // often is one. That says nothing about the SDK.
                let only_ignored = ours.is_none() && is_ignored(&from.join(pin));
                if theirs != ours && !only_ignored {
                    return skip(format!("{pin} is different here, so the SDK may be too"));
                }
            }
        }

        let path = source.join(PACKAGE_CONFIG);
        let Ok(meta) = fs::metadata(&path) else {
            return skip("the source worktree has none; run `pub get` there");
        };
        // A `git pull` changes the lock file without resolving again.
        if meta.modified()? < fs::metadata(source.join("pubspec.lock"))?.modified()? {
            return skip(
                "the source worktree's is older than its pubspec.lock; run `pub get` there",
            );
        }
        let contents = fs::read(&path)?;
        let Ok(mut config) = serde_json::from_slice::<Value>(&contents) else {
            return skip("the source worktree's is not valid JSON; run `pub get` there");
        };
        if self.move_package_config(&mut config, root)? {
            return serde_json::to_vec_pretty(&config).map_err(|e| Problem::Fail(e.to_string()));
        }
        Ok(contents)
    }

    /// Point every path in `config` that leads into the source worktree at
    /// the target instead. Returns whether anything changed.
    fn move_package_config(
        &self,
        config: &mut Value,
        root: &str,
    ) -> std::result::Result<bool, Problem> {
        let dart_tool = self.source.join(root).join(".dart_tool");
        let mut changed = false;
        for field in ["flutterRoot", "pubCache"] {
            let Some(value) = config.get_mut(field) else {
                continue;
            };
            let path = value.as_str().and_then(path_from_uri);
            if let Some(rel) = path.as_ref().and_then(|p| p.strip_prefix(self.source).ok()) {
                *value = uri_from_path(&self.target.join(rel)).into();
                changed = true;
            }
        }
        let Some(packages) = config.get_mut("packages").and_then(Value::as_array_mut) else {
            return skip("the source worktree's lists no packages; run `pub get` there");
        };
        for package in packages {
            let name = package["name"].as_str().unwrap_or("?").to_string();
            let Some(uri) = package["rootUri"].as_str() else {
                return skip(format!("package {name} has no rootUri in it"));
            };
            let absolute = path_from_uri(uri);
            let path = match &absolute {
                Some(path) => normalize(path),
                None if uri.contains("://") => continue,
                None => normalize(&dart_tool.join(percent_decode(uri))),
            };
            let Ok(rel) = path.strip_prefix(self.source) else {
                // Shared, such as the pub cache. A relative path to it only
                // works from where the source worktree is.
                if absolute.is_none() {
                    package["rootUri"] = uri_from_path(&path).into();
                    changed = true;
                }
                continue;
            };
            let here = self.target.join(rel);
            let constraints = |package: &Path| {
                let text = fs::read_to_string(package.join("pubspec.yaml")).ok()?;
                Some(environment(&text))
            };
            let wanted = constraints(&here);
            if wanted.is_none() {
                return skip(format!("package {name} is not in this worktree"));
            }
            // The SDK constraint sets the package's language version.
            if wanted != constraints(&path) {
                return skip(format!("package {name} has other SDK constraints here"));
            }
            if absolute.is_some() {
                package["rootUri"] = uri_from_path(&here).into();
                changed = true;
            }
        }
        Ok(changed)
    }

    /// Write the package config last: it is what tells pub and Flutter that
    /// the rest is there. All of it is new, and so newer than `pubspec.lock`,
    /// which is how they tell that it is up to date.
    fn write_package_config(
        &self,
        root: &str,
        contents: &[u8],
    ) -> std::result::Result<u64, Problem> {
        let rel = join_rel(root, PACKAGE_CONFIG);
        self.folders(&rel, false)?;
        if self.exists(&rel) && !self.force {
            return skip(ALREADY_THERE);
        }
        for name in CONFIG_COMPANIONS {
            let rel = join_rel(root, &format!(".dart_tool/{name}"));
            if let Err(problem @ Problem::Fail(_)) = self.copy_small(&rel) {
                return Err(problem);
            }
        }
        if !self.dry_run {
            self.write(&rel, contents)?;
        }
        Ok(contents.len() as u64)
    }

    /// Copy a small generated file that must not name the source worktree.
    fn copy_small(&self, rel: &str) -> std::result::Result<(), Problem> {
        let contents = match fs::read(self.source.join(rel)) {
            Ok(contents) => contents,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let text = String::from_utf8_lossy(&contents);
        let names_source = spellings(self.source)
            .iter()
            .any(|path| text.contains(path));
        if names_source || (self.exists(rel) && !self.force) {
            return Ok(());
        }
        if !self.dry_run {
            self.write(rel, &contents)?;
        }
        Ok(())
    }

    fn exists(&self, rel: &str) -> bool {
        self.target.join(rel).symlink_metadata().is_ok()
    }

    /// Check the folders that `rel` is in, and with `create` make the missing
    /// ones. Stops at a link, which could lead anywhere, before it makes
    /// anything behind it.
    fn folders(&self, rel: &str, create: bool) -> std::result::Result<(), Problem> {
        let mut folder = self.target.to_path_buf();
        for part in Path::new(rel)
            .parent()
            .into_iter()
            .flat_map(Path::components)
        {
            folder.push(part);
            match fs::symlink_metadata(&folder) {
                Ok(meta) if is_link(&meta) => return skip("a symlink leads to it"),
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return skip(format!("{} is not a folder", folder.display())),
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
                Err(_) if create => fs::create_dir(&folder)?,
                Err(_) => break,
            }
        }
        Ok(())
    }

    /// Write a file of the target worktree in one step, creating its folders.
    fn write(&self, rel: &str, contents: &[u8]) -> std::result::Result<(), Problem> {
        self.folders(rel, true)?;
        let path = self.target.join(rel);
        let staged = staging(&path);
        let written = fs::write(&staged, contents).and_then(|()| fs::rename(&staged, &path));
        if written.is_err() {
            let _ = fs::remove_file(&staged);
        }
        Ok(written?)
    }

    /// Clone a cache directory. It is made under another name and renamed when
    /// complete, so a tool never finds half of one.
    fn cache(&self, rel: &str) -> std::result::Result<u64, Problem> {
        self.folders(rel, false)?;
        if self.exists(rel) {
            return skip(ALREADY_THERE);
        }
        let source = self.source.join(rel);
        let files = files_in(&source)?;
        let bytes = files.iter().map(|(_, meta)| meta.len()).sum();
        if files.is_empty() {
            return skip("empty in the source worktree");
        }
        if files
            .iter()
            .any(|(file, _)| file.ends_with("CMakeCache.txt"))
        {
            return skip("it holds a CMake build, which only works where it was made");
        }
        if self.dry_run {
            return Ok(bytes);
        }

        let target = self.target.join(rel);
        let staged = staging(&target);
        let staged_rel = rel_str(&staged, self.target)?;
        let finish = || -> std::result::Result<(), Problem> {
            setup::copy_between(self.source, self.target, rel, &staged_rel, CopyMode::Copy)?;
            for (file, meta) in &files {
                let copy = staged.join(file);
                self.move_paths(&copy)?;
                // build_runner compares the times of these files.
                if let Ok(time) = meta.modified() {
                    let _ = fs::File::options()
                        .write(true)
                        .open(&copy)
                        .and_then(|file| file.set_modified(time));
                }
            }
            Ok(fs::rename(&staged, &target)?)
        };
        let finished = finish();
        if finished.is_err() {
            let _ = fs::remove_dir_all(&staged);
        }
        finished.map(|()| bytes)
    }

    /// Rewrite the worktree's path in the text files that hold it: the list of
    /// inputs that `build_runner` and the native build hooks check before they
    /// reuse what they compiled, and Flutter's list of native libraries.
    fn move_paths(&self, file: &Path) -> std::result::Result<(), Problem> {
        // Older Flutter versions write `native_assets.yaml`.
        let holds_paths = file.ends_with("native_assets.yaml")
            || file
                .extension()
                .is_some_and(|ending| ending == "deps" || ending == "d" || ending == "json");
        if !holds_paths {
            return Ok(());
        }
        let Ok(text) = fs::read_to_string(file) else {
            return Ok(());
        };
        let moved = relocate(&text, self.source, self.target);
        if moved != text {
            fs::write(file, moved)?;
        }
        Ok(())
    }

    /// Copy the files that `setup.copy` lists, or the env files a person
    /// agreed to have copied: what `wtm add` copies into a new worktree.
    fn local_files(&self, ctx: &RepoContext, config: &Config, report: &mut Report) {
        let config = super::add::with_env_copy(ctx, config);
        if config.setup.copy.is_empty() {
            if let setup::EnvCopy::Unanswered(files) = setup::env_copy(ctx) {
                for file in files {
                    let reason = "nobody agreed to copy it yet; list it under [[setup.copy]], \
                                  or answer the question `wtm add` asks in a terminal";
                    report.add(file, "local_file", skip(reason));
                }
            }
            return;
        }
        let index = git2::Repository::open(self.target).and_then(|repo| repo.index());
        let tracked: Option<Vec<Vec<u8>>> = index
            .ok()
            .map(|index| index.iter().map(|entry| entry.path).collect());
        for entry in &config.setup.copy {
            // Replacing a folder would delete what only it has, so go file by file.
            let source = self.source.join(&entry.path);
            let is_dir = source
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && !is_link(&meta));
            if !(self.force && is_dir && self.exists(&entry.path)) {
                let copied = self.local_file(entry, tracked.as_deref());
                report.add(entry.path.clone(), "local_file", copied);
                continue;
            }
            let files = match files_in(&source) {
                Ok(files) => files,
                Err(problem) => {
                    report.add(entry.path.clone(), "local_file", Err(problem));
                    continue;
                }
            };
            for (file, _) in files {
                let file = file.to_string_lossy().replace('\\', "/");
                let file = CopyEntry {
                    path: join_rel(entry.path.trim_end_matches('/'), &file),
                    mode: entry.mode,
                };
                let copied = self.local_file(&file, tracked.as_deref());
                report.add(file.path, "local_file", copied);
            }
        }
    }

    fn local_file(
        &self,
        entry: &CopyEntry,
        tracked: Option<&[Vec<u8>]>,
    ) -> std::result::Result<u64, Problem> {
        let rel = setup::validate_relative_path(&entry.path)?;
        let meta = match fs::symlink_metadata(self.source.join(rel)) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return skip("not in the source worktree");
            }
            Err(error) => return Err(error.into()),
        };
        let bytes = if meta.is_dir() {
            let files = files_in(&self.source.join(rel))?;
            files.iter().map(|(_, meta)| meta.len()).sum()
        } else {
            meta.len()
        };

        let target = self.target.join(rel);
        let existing = fs::symlink_metadata(&target).ok();
        if let Some(existing) = &existing {
            if !self.force {
                return skip(ALREADY_THERE);
            }
            if existing.is_dir() || meta.is_dir() {
                return skip("a folder and a file have the same name");
            }
            // An index that can't be read protects everything.
            let plain: PathBuf = rel
                .components()
                .filter(|c| *c != Component::CurDir)
                .collect();
            let plain = plain.to_string_lossy().replace('\\', "/");
            if tracked.is_none_or(|tracked| tracked_in(tracked, &plain).is_some()) {
                return skip("git tracks it here");
            }
        }
        if self.dry_run {
            return Ok(bytes);
        }
        if existing.is_none() {
            setup::copy_between(
                self.source,
                self.target,
                &entry.path,
                &entry.path,
                entry.mode,
            )?;
            return Ok(bytes);
        }
        // Copied first and then put in place, so a failure keeps the old one.
        let staged = staging(&target);
        let staged_rel = rel_str(&staged, self.target)?;
        setup::copy_between(
            self.source,
            self.target,
            &entry.path,
            &staged_rel,
            entry.mode,
        )?;
        if let Err(error) = fs::rename(&staged, &target) {
            let _ = fs::remove_file(&staged);
            return Err(error.into());
        }
        Ok(bytes)
    }
}

fn is_ignored(path: &Path) -> bool {
    let repo = path.parent().map(git2::Repository::discover);
    repo.and_then(|repo| repo.ok()?.is_path_ignored(path).ok()) == Some(true)
}

/// A name next to `path` that no other process uses.
fn staging(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}.wtm-{}", std::process::id()))
}

fn rel_str(path: &Path, root: &Path) -> std::result::Result<String, Problem> {
    path.strip_prefix(root)
        .ok()
        .and_then(Path::to_str)
        .map(str::to_string)
        .ok_or_else(|| Problem::Skip("its path is not valid text".into()))
}

/// Every file under `dir`, relative to it. A symlink is a reason to skip the
/// whole directory, as in `setup.copy`.
fn files_in(dir: &Path) -> std::result::Result<Vec<(PathBuf, fs::Metadata)>, Problem> {
    fn visit(
        dir: &Path,
        rel: &Path,
        files: &mut Vec<(PathBuf, fs::Metadata)>,
    ) -> std::result::Result<(), Problem> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let (meta, rel) = (entry.metadata()?, rel.join(entry.file_name()));
            if is_link(&meta) {
                return skip(format!("{} is a symlink", entry.path().display()));
            } else if meta.is_dir() {
                visit(&entry.path(), &rel, files)?;
            } else if meta.is_file() {
                files.push((rel, meta));
            } else {
                return skip(format!("{} is not a file", entry.path().display()));
            }
        }
        Ok(())
    }
    let meta = fs::symlink_metadata(dir)?;
    if is_link(&meta) || !meta.is_dir() {
        return skip("not a directory in the source worktree");
    }
    let mut files = Vec::new();
    visit(dir, Path::new(""), &mut files)?;
    Ok(files)
}

/// The `environment:` block of a pubspec, which holds the SDK constraints.
fn environment(pubspec: &str) -> Vec<String> {
    pubspec
        .lines()
        .skip_while(|line| !line.starts_with("environment:"))
        .enumerate()
        .take_while(|(ix, line)| *ix == 0 || line.starts_with([' ', '\t', '#']) || line.is_empty())
        .map(|(_, line)| line.split(" #").next().unwrap_or(line).trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// The ways a generated file can spell `path`, always in the same order: as a
/// `file://` URI, plain, in JSON, and in a dependency file, which escapes
/// spaces as well. The last three also with the `/` that many tools write on
/// Windows.
fn spellings(path: &Path) -> Vec<String> {
    let plain = path.to_string_lossy().into_owned();
    let forward = match cfg!(windows) || crate::platform::is_foreign_path(path) {
        true => plain.replace('\\', "/"),
        false => plain.clone(),
    };
    let json = plain.replace('\\', r"\\");
    vec![
        uri_from_path(path),
        json.replace(' ', r"\ "),
        json,
        plain,
        forward.replace(' ', r"\ "),
        forward,
    ]
}

/// Replace the directory `from` with `to` wherever a path in `text` starts
/// with it, in any of its [`spellings`].
fn relocate(text: &str, from: &Path, to: &Path) -> String {
    let spellings: Vec<_> = spellings(from).into_iter().zip(spellings(to)).collect();

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before = None;
    'text: while let Some(next) = rest.chars().next() {
        // Only where a path can start, and only whole folder names.
        if !before.is_some_and(|c: char| c.is_alphanumeric() || "/\\._-:".contains(c)) {
            for (from, to) in &spellings {
                if let Some(after) = rest.strip_prefix(from.as_str()) {
                    if after.starts_with(['/', '\\', '"', '\'']) {
                        out.push_str(to);
                        rest = after;
                        before = Some('/');
                        continue 'text;
                    }
                }
            }
        }
        out.push(next);
        before = Some(next);
        rest = &rest[next.len_utf8()..];
    }
    out
}

/// The path in a `file://` URI; `None` for anything else.
fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let path = percent_decode(uri.strip_prefix("file://")?);
    // `file:///C:/dir` is `C:/dir`.
    let path = match path.strip_prefix('/') {
        Some(windows) if cfg!(windows) => windows.to_string(),
        _ => path,
    };
    let path = crate::platform::native_path(path.trim_end_matches('/'));
    // Drop what `strip_prefix` would trip over, such as `//` in the middle.
    Some(path.components().collect())
}

fn uri_from_path(path: &Path) -> String {
    let mut uri = String::from("file://");
    for component in path.components() {
        let part = match component {
            Component::RootDir => continue,
            other => other.as_os_str().to_string_lossy(),
        };
        uri.push('/');
        for byte in part.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&byte) {
                uri.push(byte as char);
            } else {
                uri.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    uri
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut ix = 0;
    while ix < bytes.len() {
        let code = bytes
            .get(ix + 1..ix + 3)
            .filter(|_| bytes[ix] == b'%')
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(code.unwrap_or(bytes[ix]));
        ix += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_survive_a_round_trip() {
        #[cfg(unix)]
        let (path, uri) = ("/w/my app/é+1", "file:///w/my%20app/%C3%A9+1");
        #[cfg(windows)]
        let (path, uri) = (r"C:\w\my app\é+1", "file:///C:/w/my%20app/%C3%A9+1");
        assert_eq!(uri_from_path(Path::new(path)), uri);
        assert_eq!(path_from_uri(uri).as_deref(), Some(Path::new(path)));
        assert_eq!(path_from_uri("../packages/x"), None);
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[cfg(unix)]
    #[test]
    fn relocate_moves_whole_folders_in_every_spelling() {
        let moved = |text: &str| relocate(text, Path::new("/w/my app"), Path::new("/w/my app-2"));
        assert_eq!(
            moved(r"/w/my\ app/out.dill: /w/my\ app/a.dart file:///w/my%20app/b.dart /pub/c.dart"),
            r"/w/my\ app-2/out.dill: /w/my\ app-2/a.dart file:///w/my%20app-2/b.dart /pub/c.dart"
        );
        assert_eq!(
            moved(r#"["absolute","/w/my app/build/x.dylib"]"#),
            r#"["absolute","/w/my app-2/build/x.dylib"]"#
        );
        // A sibling with a longer name, and the same path inside another.
        for other in ["/w/my app-old/x", "/mnt/w/my app/x"] {
            assert_eq!(moved(other), other);
        }
    }

    #[test]
    fn relocate_knows_both_slashes_of_a_windows_path() {
        let moved = |text: &str| relocate(text, Path::new(r"C:\w\my app"), Path::new(r"D:\new"));
        for (text, expected) in [
            (r"C:\w\my app\x.dll", r"D:\new\x.dll"),
            (r#""C:\\w\\my app\\x.dll""#, r#""D:\\new\\x.dll""#),
            (r"C:\\w\\my\ app\\x.dart", r"D:\\new\\x.dart"),
            ("C:/w/my app/x.dll", "D:/new/x.dll"),
            (r"C:/w/my\ app/x.dart", "D:/new/x.dart"),
            ("C:/w/my app-old/x.dll", "C:/w/my app-old/x.dll"),
        ] {
            assert_eq!(moved(text), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn relocate_into_a_folder_of_the_source_moves_once() {
        assert_eq!(
            relocate("/r/a /r/b", Path::new("/r"), Path::new("/r/.worktrees/x")),
            "/r/.worktrees/x/a /r/.worktrees/x/b"
        );
    }

    #[test]
    fn environment_holds_only_the_sdk_constraints() {
        let pubspec = "name: app\nversion: 1.0.0+1\nenvironment:\n  sdk: ^3.5.0 # dart\n\n  flutter: '>=3.24.0'\ndependencies:\n  path: any\n";
        assert_eq!(
            environment(pubspec),
            ["environment:", "sdk: ^3.5.0", "flutter: '>=3.24.0'"]
        );
        assert!(environment("name: app\n").is_empty());
    }
}
