//! Thread-safe, stat-validated in-process caches for Git metadata.
//!
//! Every mutable-file cache entry is validated on every read against the file's
//! current `(dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec)`
//! stamp so external mutations are observed immediately with zero staleness.
//! Immutable Git commit objects are keyed by their content-addressed SHA-1 OID.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use super::commit_graph::CommitGraph;
use super::config::{RepoConfig, StatusConfig};
use super::gitignore::{IgnoreFile, IgnoreLoad};
use super::Oid20;

const FILE_CACHE_CAP: usize = 512;
const OID_CACHE_CAP: usize = 4096;

/// Exact filesystem metadata stamp used to validate cached file/directory
/// parses with zero staleness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: i64,
    pub(crate) ctime_sec: i64,
    pub(crate) ctime_nsec: i64,
}

#[cfg(windows)]
impl FileStamp {
    /// Weaker than [`Self::of_path`]: plain metadata carries no file index.
    pub(crate) fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self::from_ticks(
            0,
            0,
            meta.file_size(),
            meta.last_write_time() as i64,
            meta.creation_time() as i64,
        )
    }

    pub(crate) fn of_path(path: &Path) -> Option<Self> {
        let id = crate::platform::file_identity(path).ok()?;
        Some(Self::from_ticks(
            id.volume,
            id.index,
            id.size,
            id.modified,
            id.changed,
        ))
    }

    fn from_ticks(dev: u64, ino: u64, size: u64, modified: i64, changed: i64) -> Self {
        const TICKS_PER_SEC: i64 = 10_000_000;
        Self {
            dev,
            ino,
            size,
            mtime_sec: modified / TICKS_PER_SEC,
            mtime_nsec: modified % TICKS_PER_SEC * 100,
            ctime_sec: changed / TICKS_PER_SEC,
            ctime_nsec: changed % TICKS_PER_SEC * 100,
        }
    }
}

#[cfg(unix)]
impl FileStamp {
    pub(crate) fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    pub(crate) fn of_path(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().map(|m| Self::from_metadata(&m))
    }
}

/// Stamp for files observed inside a directory via `getattrlistbulk` (where
/// `dev` is implied by the parent directory path and `ino/size/mtime/ctime`
/// are returned in one bulk syscall).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BulkStamp {
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: i64,
    pub(crate) ctime_sec: i64,
    pub(crate) ctime_nsec: i64,
}

impl From<FileStamp> for BulkStamp {
    fn from(s: FileStamp) -> Self {
        Self {
            ino: s.ino,
            size: s.size,
            mtime_sec: s.mtime_sec,
            mtime_nsec: s.mtime_nsec,
            ctime_sec: s.ctime_sec,
            ctime_nsec: s.ctime_nsec,
        }
    }
}

// ---------------------------------------------------------------------------
// Generic stat-validated file cache
// ---------------------------------------------------------------------------

pub(crate) struct StatFileCache<V> {
    map: RwLock<HashMap<PathBuf, (Option<FileStamp>, V)>>,
}

impl<V: Clone> StatFileCache<V> {
    pub(crate) fn new() -> Self {
        Self {
            map: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn get_or_load<F>(&self, path: &Path, load: F) -> V
    where
        F: FnOnce(Option<FileStamp>) -> V,
    {
        let stamp = FileStamp::of_path(path);
        if let Ok(guard) = self.map.read() {
            if let Some((cached_stamp, val)) = guard.get(path) {
                if *cached_stamp == stamp {
                    return val.clone();
                }
            }
        }
        let val = load(stamp);
        if let Ok(mut guard) = self.map.write() {
            if guard.len() >= FILE_CACHE_CAP && !guard.contains_key(path) {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (stamp, val.clone()));
        }
        val
    }
}

// ---------------------------------------------------------------------------
// Global caches
// ---------------------------------------------------------------------------

pub(crate) fn repo_config_cache() -> &'static StatFileCache<Arc<RepoConfig>> {
    static CACHE: OnceLock<StatFileCache<Arc<RepoConfig>>> = OnceLock::new();
    CACHE.get_or_init(StatFileCache::new)
}

#[derive(Debug, Default)]
pub(crate) struct PackedRefsData {
    pub(crate) packed: HashMap<String, Oid20>,
    pub(crate) peeled: HashMap<String, Oid20>,
}

pub(crate) fn packed_refs_cache() -> &'static StatFileCache<Arc<PackedRefsData>> {
    static CACHE: OnceLock<StatFileCache<Arc<PackedRefsData>>> = OnceLock::new();
    CACHE.get_or_init(StatFileCache::new)
}

pub(crate) fn commit_graph_cache() -> &'static StatFileCache<Option<Arc<CommitGraph>>> {
    static CACHE: OnceLock<StatFileCache<Option<Arc<CommitGraph>>>> = OnceLock::new();
    CACHE.get_or_init(StatFileCache::new)
}

/// Cached result of loading a `.gitignore` / exclude file.
#[derive(Debug, Clone)]
pub(crate) enum CachedIgnore {
    Loaded(Arc<IgnoreFile>),
    Empty,
    Fallback,
}

/// Stat-validated cache for parsed ignore files (`info/exclude`, global
/// excludes, and `.gitignore`), keyed by `(file_path, base_dir)`.
#[allow(clippy::type_complexity)]
fn ignore_file_cache(
) -> &'static RwLock<HashMap<(PathBuf, Vec<u8>), (BulkStamp, Option<Arc<IgnoreFile>>)>> {
    static CACHE: OnceLock<
        RwLock<HashMap<(PathBuf, Vec<u8>), (BulkStamp, Option<Arc<IgnoreFile>>)>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(crate) fn get_or_load_ignore_with_stamp(
    path: &Path,
    base_dir: &[u8],
    stamp: BulkStamp,
    load: impl FnOnce() -> IgnoreLoad,
) -> CachedIgnore {
    let key = (path.to_path_buf(), base_dir.to_vec());
    if let Ok(guard) = ignore_file_cache().read() {
        if let Some((cached_stamp, val)) = guard.get(&key) {
            if *cached_stamp == stamp {
                return match val {
                    Some(ig) => CachedIgnore::Loaded(Arc::clone(ig)),
                    None => CachedIgnore::Empty,
                };
            }
        }
    }
    let (cached_val, result) = match load() {
        IgnoreLoad::Loaded(ig) => {
            let arc = Arc::new(ig);
            (Some(Arc::clone(&arc)), CachedIgnore::Loaded(arc))
        }
        IgnoreLoad::Empty => (None, CachedIgnore::Empty),
        IgnoreLoad::Fallback => return CachedIgnore::Fallback,
    };
    if let Ok(mut guard) = ignore_file_cache().write() {
        if guard.len() >= FILE_CACHE_CAP && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, (stamp, cached_val));
    }
    result
}

pub(crate) fn get_or_load_ignore(path: &Path, base_dir: &[u8]) -> CachedIgnore {
    match fs::metadata(path) {
        Ok(meta) => {
            let stamp = BulkStamp::from(FileStamp::from_metadata(&meta));
            get_or_load_ignore_with_stamp(path, base_dir, stamp, || {
                IgnoreFile::load(base_dir.to_vec(), path)
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CachedIgnore::Empty,
        Err(_) => CachedIgnore::Fallback,
    }
}

/// Stat-validated cache for resolved [`StatusConfig`] across system/global/repo
/// config layers and relevant environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusConfigStamp {
    pub(crate) files: Vec<(PathBuf, Option<FileStamp>)>,
    pub(crate) env_sig: [Option<String>; 5],
}

type StatusConfigCacheMap = HashMap<PathBuf, (StatusConfigStamp, Arc<StatusConfig>)>;

fn status_config_cache() -> &'static RwLock<StatusConfigCacheMap> {
    static CACHE: OnceLock<RwLock<StatusConfigCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(crate) fn get_or_load_status_config(
    git_dir: &Path,
    stamp: StatusConfigStamp,
    load: impl FnOnce() -> (StatusConfig, bool),
) -> Arc<StatusConfig> {
    if let Ok(guard) = status_config_cache().read() {
        if let Some((cached_stamp, val)) = guard.get(git_dir) {
            if *cached_stamp == stamp {
                return Arc::clone(val);
            }
        }
    }
    let (cfg, cacheable) = load();
    let val = Arc::new(cfg);
    if let Ok(mut guard) = status_config_cache().write() {
        if cacheable {
            if guard.len() >= FILE_CACHE_CAP && !guard.contains_key(git_dir) {
                guard.clear();
            }
            guard.insert(git_dir.to_path_buf(), (stamp, Arc::clone(&val)));
        } else {
            guard.remove(git_dir);
        }
    }
    val
}

// ---------------------------------------------------------------------------
// Immutable commit metadata cache + pack/loose-validated short_id cache
// ---------------------------------------------------------------------------

/// Immutable commit metadata: `(commit_time_unix_secs, root_tree_oid)`.
fn commit_meta_cache() -> &'static RwLock<HashMap<Oid20, (i64, Oid20)>> {
    static CACHE: OnceLock<RwLock<HashMap<Oid20, (i64, Oid20)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(crate) fn get_commit_meta(oid: &Oid20) -> Option<(i64, Oid20)> {
    commit_meta_cache().read().ok()?.get(oid).copied()
}

pub(crate) fn put_commit_meta(oid: Oid20, meta: (i64, Oid20)) {
    if let Ok(mut guard) = commit_meta_cache().write() {
        if guard.len() >= OID_CACHE_CAP && !guard.contains_key(&oid) {
            guard.clear();
        }
        guard.insert(oid, meta);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShortIdStamp {
    pack_dir: Option<FileStamp>,
    loose_fanout_dir: Option<FileStamp>,
}

type ShortIdCacheMap = HashMap<(PathBuf, Oid20), (ShortIdStamp, String)>;

fn short_id_cache() -> &'static RwLock<ShortIdCacheMap> {
    static CACHE: OnceLock<RwLock<ShortIdCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Look up a cached `short_id`, validated against `<git_dir>/objects/pack` and
/// `<git_dir>/objects/<first-byte-hex>` directory stamps so any new object or
/// packfile that could introduce a prefix collision invalidates immediately.
pub(crate) fn get_short_id(
    git_dir: &Path,
    pack_stamp: Option<FileStamp>,
    oid: Oid20,
) -> Option<String> {
    let loose_stamp = loose_fanout_stamp(git_dir, oid[0]);
    let stamp = ShortIdStamp {
        pack_dir: pack_stamp,
        loose_fanout_dir: loose_stamp,
    };
    let key = (git_dir.to_path_buf(), oid);
    let guard = short_id_cache().read().ok()?;
    let (cached_stamp, short) = guard.get(&key)?;
    if *cached_stamp == stamp {
        Some(short.clone())
    } else {
        None
    }
}

pub(crate) fn put_short_id(
    git_dir: &Path,
    pack_stamp: Option<FileStamp>,
    oid: Oid20,
    short: String,
) {
    let loose_stamp = loose_fanout_stamp(git_dir, oid[0]);
    let stamp = ShortIdStamp {
        pack_dir: pack_stamp,
        loose_fanout_dir: loose_stamp,
    };
    let key = (git_dir.to_path_buf(), oid);
    if let Ok(mut guard) = short_id_cache().write() {
        if guard.len() >= OID_CACHE_CAP && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, (stamp, short));
    }
}

fn loose_fanout_stamp(git_dir: &Path, first_byte: u8) -> Option<FileStamp> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let dir_name = [
        HEX[(first_byte >> 4) as usize],
        HEX[(first_byte & 0x0F) as usize],
    ];
    let dir_str = std::str::from_utf8(&dir_name).expect("ascii hex");
    FileStamp::of_path(&git_dir.join("objects").join(dir_str))
}

// ---------------------------------------------------------------------------
// Loose-ref and worktree-admin stat-validated caches
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum CachedLooseRef {
    Oid(Oid20),
    SymRef(String),
    Invalid,
}

fn loose_ref_cache() -> &'static RwLock<HashMap<PathBuf, (BulkStamp, CachedLooseRef)>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, (BulkStamp, CachedLooseRef)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(crate) fn get_loose_ref_with_stamp(path: &Path, stamp: BulkStamp) -> Option<CachedLooseRef> {
    let guard = loose_ref_cache().read().ok()?;
    let (cached_stamp, val) = guard.get(path)?;
    if *cached_stamp == stamp {
        Some(val.clone())
    } else {
        None
    }
}

pub(crate) fn put_loose_ref_with_stamp(path: PathBuf, stamp: BulkStamp, val: CachedLooseRef) {
    if let Ok(mut guard) = loose_ref_cache().write() {
        if guard.len() >= OID_CACHE_CAP && !guard.contains_key(&path) {
            guard.clear();
        }
        guard.insert(path, (stamp, val));
    }
}

/// Cached parsed contents of `<git_dir>/worktrees/<name>/{HEAD,gitdir,locked}`.
#[derive(Debug, Clone)]
pub(crate) struct CachedAdminEntry {
    pub(crate) head_stamp: BulkStamp,
    pub(crate) gitdir_stamp: BulkStamp,
    pub(crate) locked_stamp: Option<BulkStamp>,
    pub(crate) head_content: String,
    pub(crate) branch: Option<String>,
    pub(crate) detached_oid: Option<Oid20>,
    pub(crate) head_refname: Option<String>,
    pub(crate) raw_wt_path: Option<PathBuf>,
    pub(crate) is_locked: bool,
    pub(crate) lock_reason: Option<String>,
}

fn admin_entry_cache() -> &'static RwLock<HashMap<PathBuf, CachedAdminEntry>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, CachedAdminEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(crate) fn get_admin_entry(
    entry_dir: &Path,
    head_stamp: BulkStamp,
    gitdir_stamp: BulkStamp,
    locked_stamp: Option<BulkStamp>,
) -> Option<CachedAdminEntry> {
    let guard = admin_entry_cache().read().ok()?;
    let cached = guard.get(entry_dir)?;
    if cached.head_stamp == head_stamp
        && cached.gitdir_stamp == gitdir_stamp
        && cached.locked_stamp == locked_stamp
    {
        Some(cached.clone())
    } else {
        None
    }
}

pub(crate) fn put_admin_entry(entry_dir: PathBuf, entry: CachedAdminEntry) {
    if let Ok(mut guard) = admin_entry_cache().write() {
        if guard.len() >= OID_CACHE_CAP && !guard.contains_key(&entry_dir) {
            guard.clear();
        }
        guard.insert(entry_dir, entry);
    }
}
