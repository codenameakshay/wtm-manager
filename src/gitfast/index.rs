//! Binary `.git/index` parser (v2, v3 extended flags, v4 prefix-compressed
//! paths), `TREE` cache-tree extension reader, and stat-keyed in-process cache.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use super::cache::{BulkStamp, FileStamp};
use super::Oid20;

/// SHA-1 OID of the empty Git tree (`4b825dc642cb6eb9a060e54bf8d69288fbee4904`).
pub(crate) const EMPTY_TREE_OID: Oid20 = [
    0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6, 0x92, 0x88,
    0xfb, 0xee, 0x49, 0x04,
];

const FLAG_ASSUME_VALID: u16 = 0x8000;
const FLAG_EXTENDED: u16 = 0x4000;
const FLAG_STAGE_MASK: u16 = 0x3000;
const EXT_FLAG_SKIP_WORKTREE: u16 = 0x4000;
const EXT_FLAG_INTENT_TO_ADD: u16 = 0x2000;

/// Cap on the global stat-keyed parsed-index cache to bound memory in long-lived
/// `wtm-gui` processes.
const INDEX_CACHE_CAP: usize = 256;

/// One parsed stage-0 entry from `.git/index`.
#[derive(Debug, Clone)]
pub(crate) struct IndexEntry {
    pub(crate) ctime_sec: u32,
    pub(crate) ctime_nsec: u32,
    pub(crate) mtime_sec: u32,
    pub(crate) mtime_nsec: u32,
    pub(crate) ino: u32,
    pub(crate) mode: u32,
    pub(crate) file_size: u32,
    pub(crate) oid: Oid20,
    pub(crate) assume_valid: bool,
    pub(crate) path: Vec<u8>,
}

impl IndexEntry {
    #[inline]
    pub(crate) fn is_submodule(&self) -> bool {
        self.mode == 0o160000
    }

    #[inline]
    pub(crate) fn is_symlink(&self) -> bool {
        self.mode == 0o120000
    }
}

/// Parsed `.git/index` ready for O(log N) prefix queries and stat checks.
#[derive(Debug)]
pub(crate) struct ParsedIndex {
    /// Sorted lexicographically by raw `path` bytes (Git index invariant).
    pub(crate) entries: Vec<IndexEntry>,
    /// Valid root `TREE` cache-tree OID if present and non-invalidated
    /// (`entry_count >= 0` matching `entries.len()`).
    pub(crate) root_tree_oid: Option<Oid20>,
    /// `.git/index` file's own mtime `(sec, nsec)` for racily-clean checks.
    pub(crate) index_mtime_sec: i64,
    pub(crate) index_mtime_nsec: i64,
    /// True if any tracked entry path is `.gitattributes` or ends with `/.gitattributes`.
    pub(crate) has_gitattributes: bool,
    /// True if any tracked entry path contains a non-ASCII byte (`>= 0x80`).
    pub(crate) has_non_ascii: bool,
}

impl ParsedIndex {
    /// Empty virtual index (used when `.git/index` is absent on an empty-tree
    /// commit).
    pub(crate) fn empty() -> Self {
        Self {
            entries: Vec::new(),
            root_tree_oid: Some(EMPTY_TREE_OID),
            index_mtime_sec: 0,
            index_mtime_nsec: 0,
            has_gitattributes: false,
            has_non_ascii: false,
        }
    }

    /// Binary search for an exact tracked path.
    #[cfg(test)]
    #[inline]
    pub(crate) fn find_exact(&self, rel_path: &[u8]) -> Option<usize> {
        self.entries
            .binary_search_by(|e| e.path.as_slice().cmp(rel_path))
            .ok()
    }

    /// Does the index contain at least one tracked entry strictly inside
    /// `dir_rel` (i.e. with prefix `dir_rel + "/"`), in O(log N)?
    #[cfg(test)]
    pub(crate) fn has_tracked_under_dir(&self, dir_rel: &[u8]) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        // Find the first entry >= `dir_rel + "/"` via partition_point without
        // allocating.
        let idx = self.entries.partition_point(|e| {
            let p = e.path.as_slice();
            match p.get(..dir_rel.len()) {
                Some(head) => match head.cmp(dir_rel) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Greater => false,
                    std::cmp::Ordering::Equal => p.get(dir_rel.len()).is_none_or(|&b| b < b'/'),
                },
                None => p < dir_rel,
            }
        });
        self.entries.get(idx).is_some_and(|e| {
            e.path.starts_with(dir_rel) && e.path.get(dir_rel.len()) == Some(&b'/')
        })
    }

    /// Narrow `[lo..hi]` to the sorted subrange of entries strictly under
    /// `dir_rel` (i.e., starting with `dir_rel + "/"`).
    pub(crate) fn subdir_range(&self, lo: usize, hi: usize, dir_rel: &[u8]) -> (usize, usize) {
        if lo >= hi {
            return (lo, lo);
        }
        let slice = &self.entries[lo..hi];
        let start_rel = slice.partition_point(|e| {
            let p = e.path.as_slice();
            match p.get(..dir_rel.len()) {
                Some(head) => match head.cmp(dir_rel) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Greater => false,
                    std::cmp::Ordering::Equal => p.get(dir_rel.len()).is_none_or(|&b| b < b'/'),
                },
                None => p < dir_rel,
            }
        });
        let start = lo + start_rel;
        if start >= hi
            || !self.entries[start].path.starts_with(dir_rel)
            || self.entries[start].path.get(dir_rel.len()) != Some(&b'/')
        {
            return (start, start);
        }
        let tail = &self.entries[start..hi];
        let len_rel = tail.partition_point(|e| {
            e.path.starts_with(dir_rel) && e.path.get(dir_rel.len()) == Some(&b'/')
        });
        (start, start + len_rel)
    }

    /// Binary search for an exact tracked path within `[lo..hi]` where every
    /// entry in `lo..hi` already shares `prefix_len` leading bytes with
    /// `rel_path` (avoiding repeated prefix comparisons).
    #[inline]
    pub(crate) fn find_exact_in_range(
        &self,
        lo: usize,
        hi: usize,
        prefix_len: usize,
        name: &[u8],
    ) -> Option<usize> {
        let slice = &self.entries[lo..hi];
        slice
            .binary_search_by(|e| e.path[prefix_len..].cmp(name))
            .ok()
            .map(|rel| lo + rel)
    }

    /// Check if any tracked entry in `[lo..hi]` (sharing `prefix_len`) has a
    /// first path component matching `name` ASCII case-insensitively.
    pub(crate) fn has_case_insensitive_collision_in_range(
        &self,
        lo: usize,
        hi: usize,
        prefix_len: usize,
        name: &[u8],
    ) -> bool {
        for entry in &self.entries[lo..hi] {
            let rest = &entry.path[prefix_len..];
            let child = rest.split(|&b| b == b'/').next().unwrap_or(rest);
            if child.eq_ignore_ascii_case(name) {
                return true;
            }
        }
        false
    }
}

/// Result of attempting to load and parse `.git/index`.
pub(crate) enum IndexLoad {
    /// Parsed cleanly (possibly served from the stat-keyed in-process cache).
    Parsed(Arc<ParsedIndex>),
    /// `.git/index` does not exist on disk (normal for empty-tree worktrees).
    Missing,
    /// Encountered an unsupported index feature (split index, unmerged stages,
    /// intent-to-add, skip-worktree, unknown version/extension, corrupt data) ->
    /// caller must fall back to `git2`.
    Fallback,
}

struct CachedIndex {
    stamp: BulkStamp,
    parsed: Option<Arc<ParsedIndex>>, // None => cached Fallback
}

fn index_cache() -> &'static RwLock<HashMap<PathBuf, CachedIndex>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, CachedIndex>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Load and parse `index_path`, hitting the global stat-keyed cache when the
/// index file's `(ino, size, mtime, ctime)` is unchanged.
#[cfg(test)]
pub(crate) fn load_index(index_path: &Path) -> IndexLoad {
    load_index_with_hint(index_path, None)
}

/// Like `load_index`, accepting an optional pre-fetched `BulkStamp` from a
/// directory `getattrlistbulk` pass (`Some(None)` = index known absent,
/// `Some(Some(stamp))` = index known present with `stamp`, `None` = stat now).
pub(crate) fn load_index_with_hint(
    index_path: &Path,
    pre_stamp: Option<Option<BulkStamp>>,
) -> IndexLoad {
    let stamp = match pre_stamp {
        Some(Some(s)) => s,
        Some(None) => return IndexLoad::Missing,
        None => match fs::metadata(index_path) {
            Ok(m) => BulkStamp::from(FileStamp::from_metadata(&m)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return IndexLoad::Missing,
            Err(_) => return IndexLoad::Fallback,
        },
    };

    if let Ok(guard) = index_cache().read() {
        if let Some(cached) = guard.get(index_path) {
            if cached.stamp == stamp {
                return match &cached.parsed {
                    Some(arc) => IndexLoad::Parsed(Arc::clone(arc)),
                    None => IndexLoad::Fallback,
                };
            }
        }
    }

    let Ok(bytes) = fs::read(index_path) else {
        return IndexLoad::Fallback;
    };

    let parsed = parse_index_bytes(&bytes, stamp.mtime_sec, stamp.mtime_nsec).map(Arc::new);

    if let Ok(mut guard) = index_cache().write() {
        if guard.len() >= INDEX_CACHE_CAP && !guard.contains_key(index_path) {
            guard.clear();
        }
        guard.insert(
            index_path.to_path_buf(),
            CachedIndex {
                stamp,
                parsed: parsed.clone(),
            },
        );
    }

    match parsed {
        Some(arc) => IndexLoad::Parsed(arc),
        None => IndexLoad::Fallback,
    }
}

/// Parse raw `.git/index` bytes (v2, v3, or v4). Returns `None` for any
/// unsupported feature or malformed data (signaling `git2` fallback).
pub(crate) fn parse_index_bytes(
    data: &[u8],
    index_mtime_sec: i64,
    index_mtime_nsec: i64,
) -> Option<ParsedIndex> {
    // 12-byte header + 20-byte trailing SHA-1 checksum minimum.
    if data.len() < 32 || &data[0..4] != b"DIRC" {
        return None;
    }
    let version = read_be_u32(data, 4);
    if !matches!(version, 2..=4) {
        return None;
    }
    let count = read_be_u32(data, 8) as usize;
    let body_end = data.len() - 20;

    let mut entries = Vec::with_capacity(count.min(65_536));
    let mut pos = 12usize;
    let mut prev_path: Vec<u8> = Vec::new();
    let mut has_gitattributes = false;
    let mut has_non_ascii = false;

    for _ in 0..count {
        let entry_start = pos;
        if entry_start + 62 > body_end {
            return None;
        }
        let ctime_sec = read_be_u32(data, entry_start);
        let ctime_nsec = read_be_u32(data, entry_start + 4);
        let mtime_sec = read_be_u32(data, entry_start + 8);
        let mtime_nsec = read_be_u32(data, entry_start + 12);
        let ino = read_be_u32(data, entry_start + 20);
        let mode = read_be_u32(data, entry_start + 24);
        let file_size = read_be_u32(data, entry_start + 36);
        let oid: Oid20 = data[entry_start + 40..entry_start + 60].try_into().ok()?;
        let flags = read_be_u16(data, entry_start + 60);

        // Unmerged conflict entries (stage 1..=3): fall back to git2.
        if (flags & FLAG_STAGE_MASK) != 0 {
            return None;
        }
        let assume_valid = (flags & FLAG_ASSUME_VALID) != 0;
        let extended = (flags & FLAG_EXTENDED) != 0;

        pos = entry_start + 62;
        if extended {
            if version < 3 || pos + 2 > body_end {
                return None;
            }
            let ext_flags = read_be_u16(data, pos);
            pos += 2;
            // `skip-worktree` and `intent-to-add` entries fall back to git2 for
            // exact parity.
            if (ext_flags & (EXT_FLAG_SKIP_WORKTREE | EXT_FLAG_INTENT_TO_ADD)) != 0 {
                return None;
            }
        }

        let path = if version == 4 {
            let (strip_len, next_pos) = decode_git_varint(data, pos, body_end)?;
            pos = next_pos;
            let keep_len = prev_path.len().checked_sub(strip_len)?;
            let nul_rel = data[pos..body_end].iter().position(|&b| b == 0)?;
            let suffix = &data[pos..pos + nul_rel];
            pos += nul_rel + 1;
            let mut p = Vec::with_capacity(keep_len + suffix.len());
            p.extend_from_slice(&prev_path[..keep_len]);
            p.extend_from_slice(suffix);
            prev_path = p.clone();
            p
        } else {
            let nul_rel = data[pos..body_end].iter().position(|&b| b == 0)?;
            let p = data[pos..pos + nul_rel].to_vec();
            let nul_abs = pos + nul_rel;
            // Pad entry length (from entry_start, including at least 1 NUL) to
            // an 8-byte boundary.
            let padded = ((nul_abs - entry_start) + 8) & !7;
            pos = entry_start.checked_add(padded)?;
            if pos > body_end {
                return None;
            }
            p
        };

        if !has_gitattributes
            && (path.as_slice() == b".gitattributes" || path.ends_with(b"/.gitattributes"))
        {
            has_gitattributes = true;
        }
        if !has_non_ascii && path.iter().any(|&b| b >= 0x80) {
            has_non_ascii = true;
        }

        entries.push(IndexEntry {
            ctime_sec,
            ctime_nsec,
            mtime_sec,
            mtime_nsec,
            ino,
            mode,
            file_size,
            oid,
            assume_valid,
            path,
        });
    }

    // Parse extensions up to the 20-byte trailing checksum.
    let mut root_tree_oid: Option<Oid20> = None;
    while pos + 8 <= body_end {
        let sig = &data[pos..pos + 4];
        let ext_len = read_be_u32(data, pos + 4) as usize;
        pos += 8;
        let ext_end = pos.checked_add(ext_len)?;
        if ext_end > body_end {
            return None;
        }
        let ext_data = &data[pos..ext_end];
        pos = ext_end;

        if sig == b"link" {
            // Split index: fall back to git2.
            return None;
        }
        if sig == b"TREE" {
            if let Some((tree_entries, oid)) = parse_root_cache_tree(ext_data) {
                if tree_entries == entries.len() {
                    root_tree_oid = Some(oid);
                }
            }
        } else if sig[0].is_ascii_lowercase() {
            // Mandatory unknown extension (e.g. sparse-directory `sdir`):
            // fall back to git2.
            return None;
        }
    }

    if pos != body_end {
        return None;
    }

    // Empty index matches the empty tree even without a TREE extension.
    if entries.is_empty() && root_tree_oid.is_none() {
        root_tree_oid = Some(EMPTY_TREE_OID);
    }

    Some(ParsedIndex {
        entries,
        root_tree_oid,
        index_mtime_sec,
        index_mtime_nsec,
        has_gitattributes,
        has_non_ascii,
    })
}

/// Parse the root entry of a `TREE` cache-tree extension. Returns
/// `Some((entry_count, root_tree_oid))` only when the root entry is valid
/// (`entry_count >= 0`).
fn parse_root_cache_tree(ext: &[u8]) -> Option<(usize, Oid20)> {
    // Root path component is empty (`\0`).
    if ext.first() != Some(&0) {
        return None;
    }
    let rest = &ext[1..];
    let space = rest.iter().position(|&b| b == b' ')?;
    let count_str = std::str::from_utf8(&rest[..space]).ok()?;
    let entry_count: isize = count_str.parse().ok()?;
    if entry_count < 0 {
        return None;
    }
    let after_space = &rest[space + 1..];
    let nl = after_space.iter().position(|&b| b == b'\n')?;
    let oid_slice = after_space.get(nl + 1..nl + 21)?;
    let oid: Oid20 = oid_slice.try_into().ok()?;
    Some((entry_count as usize, oid))
}

fn decode_git_varint(data: &[u8], mut pos: usize, limit: usize) -> Option<(usize, usize)> {
    if pos >= limit {
        return None;
    }
    let mut byte = data[pos];
    pos += 1;
    let mut val = (byte & 0x7F) as usize;
    while (byte & 0x80) != 0 {
        if pos >= limit {
            return None;
        }
        byte = data[pos];
        pos += 1;
        val = val
            .checked_add(1)?
            .checked_shl(7)?
            .checked_add((byte & 0x7F) as usize)?;
    }
    Some((val, pos))
}

#[inline]
fn read_be_u16(data: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([data[off], data[off + 1]])
}

#[inline]
fn read_be_u32(data: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitfast::from_git2_oid;
    use crate::testgit::{commit_file, git, init_repo};

    #[test]
    fn parses_v2_v3_v4_and_rejects_split_index() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        fs::create_dir_all(main.join("src/nested")).unwrap();
        commit_file(&main, "src/nested/alpha.txt");
        commit_file(&main, "src/nested/beta.txt");
        let repo = git2::Repository::open(&main).unwrap();
        let head_tree =
            from_git2_oid(repo.head().unwrap().peel_to_commit().unwrap().tree_id()).unwrap();

        for ver in ["2", "3", "4"] {
            git(&main, &["update-index", "--index-version", ver]);
            // Refresh TREE cache-tree by writing tree via git status.
            git(&main, &["status", "--porcelain"]);
            let IndexLoad::Parsed(idx) = load_index(&main.join(".git/index")) else {
                panic!("index v{ver} should parse cleanly");
            };
            assert_eq!(idx.entries.len(), 3, "v{ver} entry count");
            assert_eq!(idx.root_tree_oid, Some(head_tree), "v{ver} TREE oid");
            assert!(idx.find_exact(b"src/nested/alpha.txt").is_some());
            assert!(idx.has_tracked_under_dir(b"src"));
            assert!(idx.has_tracked_under_dir(b"src/nested"));
            assert!(!idx.has_tracked_under_dir(b"sr"));
            assert!(!idx.has_tracked_under_dir(b"other"));
        }

        // Split index must fall back cleanly.
        git(&main, &["update-index", "--split-index"]);
        assert!(matches!(
            load_index(&main.join(".git/index")),
            IndexLoad::Fallback
        ));
    }
}
