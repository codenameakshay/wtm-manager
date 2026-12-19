//! Fast Git reference resolver: single parse of `<git_dir>/packed-refs`
//! combined with cached lazy loose-ref reads and symbolic ref dereferencing.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::cache::{
    get_loose_ref_with_stamp, packed_refs_cache, put_loose_ref_with_stamp, BulkStamp,
    CachedLooseRef, FileStamp, PackedRefsData,
};
use super::{parse_hex_oid, Oid20};

const MAX_SYMREF_DEPTH: usize = 8;

#[derive(Debug, Clone)]
enum LooseRef {
    Missing,
    Oid(Oid20),
    SymRef(String),
}

/// Shared reference lookup table for one repository operation.
pub(crate) struct RefTable {
    git_dir: PathBuf,
    packed_data: Arc<PackedRefsData>,
    loose_cache: HashMap<String, LooseRef>,
}

impl RefTable {
    /// Load `<git_dir>/packed-refs` via the stat-validated in-process cache
    /// (an absent file is normal and yields an empty packed map).
    pub(crate) fn load(git_dir: &Path) -> Self {
        let packed_path = git_dir.join("packed-refs");
        let packed_data = packed_refs_cache().get_or_load(&packed_path, |stamp| {
            let mut packed = HashMap::new();
            let mut peeled = HashMap::new();
            if stamp.is_some() {
                if let Ok(content) = fs::read_to_string(&packed_path) {
                    let mut last_ref: Option<String> = None;
                    for line in content.lines() {
                        if line.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        if let Some(peeled_hex) = line.strip_prefix('^') {
                            if let (Some(prev), Some(oid)) =
                                (last_ref.as_ref(), parse_hex_oid(peeled_hex.trim()))
                            {
                                peeled.insert(prev.clone(), oid);
                            }
                            continue;
                        }
                        if let Some((hex, refname)) = line.split_once(' ') {
                            if let Some(oid) = parse_hex_oid(hex) {
                                let name = refname.trim().to_string();
                                packed.insert(name.clone(), oid);
                                last_ref = Some(name);
                            }
                        }
                    }
                }
            }
            Arc::new(PackedRefsData { packed, peeled })
        });

        Self {
            git_dir: git_dir.to_path_buf(),
            packed_data,
            loose_cache: HashMap::new(),
        }
    }

    /// Resolve a full refname (e.g. `refs/heads/main`, `refs/remotes/origin/HEAD`,
    /// or `HEAD`) to its target OID, following loose files over packed-refs and
    /// dereferencing symbolic refs up to depth 8.
    pub(crate) fn resolve(&mut self, refname: &str) -> Option<Oid20> {
        self.resolve_inner(refname, false)
    }

    /// Like [`Self::resolve`], but returns the peeled target OID when a packed
    /// annotated tag carries a `^<oid>` peeled line.
    pub(crate) fn resolve_peeled(&mut self, refname: &str) -> Option<Oid20> {
        self.resolve_inner(refname, true)
    }

    fn resolve_inner(&mut self, refname: &str, use_peeled: bool) -> Option<Oid20> {
        let mut current = refname.to_string();
        for _ in 0..MAX_SYMREF_DEPTH {
            match self.read_loose(&current) {
                LooseRef::Oid(oid) => return Some(oid),
                LooseRef::SymRef(target) => {
                    current = target;
                }
                LooseRef::Missing => {
                    if use_peeled {
                        if let Some(&p) = self.packed_data.peeled.get(&current) {
                            return Some(p);
                        }
                    }
                    return self.packed_data.packed.get(&current).copied();
                }
            }
        }
        None
    }

    /// Parse a `HEAD` file's contents into `(branch_shorthand, resolved_oid)`.
    pub(crate) fn resolve_head_content(
        &mut self,
        content: &str,
    ) -> (Option<String>, Option<Oid20>) {
        let line = content.lines().next().unwrap_or("").trim();
        if let Some(rest) = line.strip_prefix("ref:") {
            let refname = rest.trim();
            let branch = refname.strip_prefix("refs/heads/").map(str::to_owned);
            let oid = self.resolve(refname);
            (branch, oid)
        } else {
            (None, parse_hex_oid(line))
        }
    }

    /// Probe the default remote base candidates (`origin/HEAD`, `origin/main`,
    /// `origin/master`) in precedence order.
    pub(crate) fn probe_default_base(&mut self) -> Option<(&'static str, Oid20)> {
        const CANDIDATES: [(&str, &str); 3] = [
            ("origin/HEAD", "refs/remotes/origin/HEAD"),
            ("origin/main", "refs/remotes/origin/main"),
            ("origin/master", "refs/remotes/origin/master"),
        ];
        for (spec, full_ref) in CANDIDATES {
            if let Some(oid) = self.resolve_peeled(full_ref) {
                return Some((spec, oid));
            }
        }
        None
    }

    fn read_loose(&mut self, refname: &str) -> LooseRef {
        if let Some(cached) = self.loose_cache.get(refname) {
            return cached.clone();
        }
        let entry = read_loose_file(&self.git_dir, refname);
        self.loose_cache.insert(refname.to_string(), entry.clone());
        entry
    }
}

fn read_loose_file(git_dir: &Path, refname: &str) -> LooseRef {
    if !is_safe_ref_path(refname) {
        return LooseRef::Missing;
    }
    let path = git_dir.join(refname);
    let Some(stamp) = FileStamp::of_path(&path).map(BulkStamp::from) else {
        return LooseRef::Missing;
    };
    if let Some(cached) = get_loose_ref_with_stamp(&path, stamp) {
        return match cached {
            CachedLooseRef::Oid(oid) => LooseRef::Oid(oid),
            CachedLooseRef::SymRef(target) => LooseRef::SymRef(target),
            CachedLooseRef::Invalid => LooseRef::Missing,
        };
    }
    let Ok(content) = fs::read_to_string(&path) else {
        return LooseRef::Missing;
    };
    let line = content.lines().next().unwrap_or("").trim();
    let parsed = if let Some(rest) = line.strip_prefix("ref:") {
        let target = rest.trim();
        if !target.is_empty() {
            CachedLooseRef::SymRef(target.to_string())
        } else {
            CachedLooseRef::Invalid
        }
    } else if let Some(oid) = parse_hex_oid(line) {
        CachedLooseRef::Oid(oid)
    } else {
        CachedLooseRef::Invalid
    };
    put_loose_ref_with_stamp(path, stamp, parsed.clone());
    match parsed {
        CachedLooseRef::Oid(oid) => LooseRef::Oid(oid),
        CachedLooseRef::SymRef(target) => LooseRef::SymRef(target),
        CachedLooseRef::Invalid => LooseRef::Missing,
    }
}

fn is_safe_ref_path(refname: &str) -> bool {
    if refname.is_empty() || refname.starts_with('/') || refname.contains('\0') {
        return false;
    }
    refname
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgit::{git, init_repo};

    #[test]
    fn resolves_loose_packed_and_symref_chains() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);

        let head_hex = git(&main, &["rev-parse", "HEAD"]);
        let expected = parse_hex_oid(head_hex.trim()).unwrap();

        // Pack refs so refs/heads/main lives only in packed-refs.
        git(&main, &["pack-refs", "--all"]);
        git(
            &main,
            &["update-ref", "refs/remotes/origin/main", head_hex.trim()],
        );
        git(
            &main,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        let mut refs = RefTable::load(&main.join(".git"));
        assert_eq!(refs.resolve("refs/heads/main"), Some(expected));
        assert_eq!(refs.resolve("refs/remotes/origin/HEAD"), Some(expected));
        assert_eq!(refs.probe_default_base(), Some(("origin/HEAD", expected)));

        // Loose ref overrides packed-refs when updated.
        fs::write(main.join("new.txt"), "hi\n").unwrap();
        git(&main, &["add", "new.txt"]);
        git(&main, &["commit", "-m", "second"]);
        let head2 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();
        assert_ne!(head2, expected);

        let mut refs2 = RefTable::load(&main.join(".git"));
        assert_eq!(refs2.resolve("refs/heads/main"), Some(head2));
    }
}
