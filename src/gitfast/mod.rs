//! Native, zero-subprocess Git metadata readers, CoW worktree creation, and
//! parallel worktree removal/prune primitives with automatic `git2`/`gitcmd`
//! fallback.
//!
//! Every reader and mutator degrades cleanly when encountering uncommon
//! repository extensions (`reftable`, `sha256`, `worktreeConfig`, config
//! includes), hooks, attribute filters, submodules, custom prune expiry, or
//! commits absent from the commit-graph.

// Windows reads status and creates worktrees through libgit2 and `git`, so
// parts of the shared parsers have no caller there.
#![cfg_attr(windows, allow(dead_code))]

pub(crate) mod cache;
pub(crate) mod commit_graph;
pub(crate) mod config;
#[cfg(unix)]
pub(crate) mod create;
#[cfg(windows)]
#[path = "create_windows.rs"]
pub(crate) mod create;
pub(crate) mod gitignore;
pub(crate) mod index;
pub(crate) mod refs;
pub(crate) mod registry;
pub(crate) mod remove;
#[cfg(unix)]
pub(crate) mod status;
#[cfg(windows)]
#[path = "status_windows.rs"]
pub(crate) mod status;

// Shared macOS `getattrlistbulk(2)` FFI declaration so all `gitfast` callers
// (`create`, `registry`, `status`) share one extern signature without
// `clashing_extern_declarations` warnings.
#[cfg(target_os = "macos")]
extern "C" {
    pub(crate) fn getattrlistbulk(
        dirfd: libc::c_int,
        alist: *mut libc::c_void,
        attribute_buffer: *mut libc::c_void,
        buffer_size: libc::size_t,
        options: u64,
    ) -> libc::c_int;
}

/// Raw 20-byte SHA-1 object identifier.
pub(crate) type Oid20 = [u8; 20];

/// Parse a 40-character hexadecimal SHA-1 object ID. Returns `None` for
/// non-SHA-1 strings (including 64-char SHA-256 OIDs, which fall back to
/// `git2`).
pub(crate) fn parse_hex_oid(hex: &str) -> Option<Oid20> {
    let bytes = hex.as_bytes();
    if bytes.len() != 40 {
        return None;
    }
    let mut out = [0u8; 20];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Convert a 20-byte SHA-1 OID into a `git2::Oid`.
#[inline]
pub(crate) fn to_git2_oid(oid: Oid20) -> git2::Oid {
    git2::Oid::from_bytes(&oid).expect("20-byte SHA-1 oid is always valid")
}

/// Convert a `git2::Oid` into a 20-byte SHA-1 OID (`None` for non-20-byte OIDs).
#[inline]
pub(crate) fn from_git2_oid(oid: git2::Oid) -> Option<Oid20> {
    oid.as_bytes().try_into().ok()
}
