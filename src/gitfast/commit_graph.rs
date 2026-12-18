//! Pure-Rust Git commit-graph (`objects/info/commit-graph`) reader and
//! generation-pruned reachability engine (`is_ancestor`, batched
//! `BaseAncestors`, and `ahead_behind`).

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use super::cache::commit_graph_cache;
use super::Oid20;

const MAGIC: &[u8; 4] = b"CGPH";
const NO_PARENT: u32 = 0x7000_0000;
const EXTRA_EDGES_MASK: u32 = 0x8000_0000;
const EXTRA_EDGES_LAST: u32 = 0x8000_0000;
const GEN_V1_MAX: u32 = 0x3FFF_FFFF;
const CDAT_ENTRY_SIZE: usize = 36;

/// Parsed single-file Git commit-graph (`objects/info/commit-graph`).
pub(crate) struct CommitGraph {
    data: Vec<u8>,
    oidf_start: usize,
    oidl_start: usize,
    cdat_start: usize,
    edge_range: Option<(usize, usize)>,
    num_commits: u32,
}

/// Match git's `commit_graph_compatible`: refuse the commit-graph when
/// shallow clones, grafts, or replace refs alter parent relationships.
fn commit_graph_compatible(git_dir: &Path) -> bool {
    if fs::symlink_metadata(git_dir.join("shallow")).is_ok() {
        return false;
    }
    if fs::symlink_metadata(git_dir.join("info").join("grafts")).is_ok() {
        return false;
    }
    if let Ok(mut entries) = fs::read_dir(git_dir.join("refs").join("replace")) {
        if entries.next().is_some() {
            return false;
        }
    }
    true
}

impl CommitGraph {
    /// Load `<git_dir>/objects/info/commit-graph` via the stat-validated
    /// in-process cache if present and supported (format v1, SHA-1, single-layer,
    /// no shallow/grafts/replace refs). Returns `None` if absent or unsupported
    /// so callers fall back seamlessly to `git2`.
    pub(crate) fn load(git_dir: &Path) -> Option<Arc<Self>> {
        if !commit_graph_compatible(git_dir) {
            return None;
        }
        let path = git_dir.join("objects").join("info").join("commit-graph");
        commit_graph_cache().get_or_load(&path, |stamp| {
            stamp?;
            let data = fs::read(&path).ok()?;
            Self::parse(data).map(Arc::new)
        })
    }

    pub(crate) fn parse(data: Vec<u8>) -> Option<Self> {
        if data.len() < 8 || &data[0..4] != MAGIC {
            return None;
        }
        let version = data[4];
        let hash_version = data[5];
        let num_chunks = data[6] as usize;
        let num_base_graphs = data[7];
        if version != 1 || hash_version != 1 || num_chunks == 0 || num_base_graphs != 0 {
            return None;
        }

        let toc_end = 8usize.checked_add((num_chunks + 1).checked_mul(12)?)?;
        if data.len() < toc_end {
            return None;
        }

        let mut oidf_range = None;
        let mut oidl_range = None;
        let mut cdat_range = None;
        let mut edge_range = None;

        for i in 0..num_chunks {
            let entry_off = 8 + i * 12;
            let next_off = entry_off + 12;
            let chunk_id = &data[entry_off..entry_off + 4];
            let start = u64::from_be_bytes(data[entry_off + 4..entry_off + 12].try_into().ok()?);
            let end = u64::from_be_bytes(data[next_off + 4..next_off + 12].try_into().ok()?);
            let start = usize::try_from(start).ok()?;
            let end = usize::try_from(end).ok()?;
            if start > end || end > data.len() {
                return None;
            }
            match chunk_id {
                b"OIDF" => oidf_range = Some((start, end)),
                b"OIDL" => oidl_range = Some((start, end)),
                b"CDAT" => cdat_range = Some((start, end)),
                b"EDGE" => edge_range = Some((start, end)),
                _ => {}
            }
        }

        let (oidf_start, oidf_end) = oidf_range?;
        let (oidl_start, oidl_end) = oidl_range?;
        let (cdat_start, cdat_end) = cdat_range?;

        if oidf_end - oidf_start != 256 * 4 {
            return None;
        }

        let num_commits = read_be_u32(&data, oidf_start + 255 * 4);
        let count = usize::try_from(num_commits).ok()?;
        if oidl_end - oidl_start < count.checked_mul(20)? {
            return None;
        }
        if cdat_end - cdat_start < count.checked_mul(CDAT_ENTRY_SIZE)? {
            return None;
        }

        Some(Self {
            data,
            oidf_start,
            oidl_start,
            cdat_start,
            edge_range,
            num_commits,
        })
    }

    /// Look up `oid` via fanout table + binary search in `OIDL`.
    pub(crate) fn lookup(&self, oid: &Oid20) -> Option<u32> {
        let first = oid[0] as usize;
        let lo = if first == 0 {
            0
        } else {
            read_be_u32(&self.data, self.oidf_start + (first - 1) * 4)
        };
        let hi = read_be_u32(&self.data, self.oidf_start + first * 4);
        if lo > hi || hi > self.num_commits {
            return None;
        }

        let mut left = lo;
        let mut right = hi;
        while left < right {
            let mid = left + (right - left) / 2;
            let off = self.oidl_start + (mid as usize) * 20;
            let cand = &self.data[off..off + 20];
            match cand.cmp(oid.as_slice()) {
                std::cmp::Ordering::Equal => return Some(mid),
                std::cmp::Ordering::Less => left = mid + 1,
                std::cmp::Ordering::Greater => right = mid,
            }
        }
        None
    }

    /// Committer timestamp (Unix seconds) from `CDAT`.
    #[inline]
    pub(crate) fn commit_time(&self, idx: u32) -> i64 {
        let off = self.cdat_start + (idx as usize) * CDAT_ENTRY_SIZE + 28;
        let raw = read_be_u64(&self.data, off);
        (raw & 0x0003_FFFF_FFFF) as i64
    }

    /// Root tree OID from `CDAT` (used for O(1) `HEAD == Index` verification).
    #[inline]
    pub(crate) fn root_tree_oid(&self, idx: u32) -> Oid20 {
        let off = self.cdat_start + (idx as usize) * CDAT_ENTRY_SIZE;
        self.data[off..off + 20]
            .try_into()
            .expect("20-byte tree oid")
    }

    /// Topological generation number (v1, top 30 bits of CDAT gen/time word).
    #[inline]
    pub(crate) fn generation(&self, idx: u32) -> u32 {
        let off = self.cdat_start + (idx as usize) * CDAT_ENTRY_SIZE + 28;
        let raw = read_be_u64(&self.data, off);
        (raw >> 34) as u32
    }

    /// Append parent commit indices of `idx` into `out`. Returns `false` if a
    /// malformed parent index is encountered (triggering `git2` fallback).
    fn parents(&self, idx: u32, out: &mut Vec<u32>) -> bool {
        out.clear();
        let off = self.cdat_start + (idx as usize) * CDAT_ENTRY_SIZE + 20;
        let p1 = read_be_u32(&self.data, off);
        let p2 = read_be_u32(&self.data, off + 4);

        if p1 == NO_PARENT {
            return true;
        }
        if p1 >= self.num_commits {
            return false;
        }
        out.push(p1);

        if p2 == NO_PARENT {
            return true;
        }
        if (p2 & EXTRA_EDGES_MASK) == 0 {
            if p2 >= self.num_commits {
                return false;
            }
            out.push(p2);
            return true;
        }

        // Octopus merge: follow extra parent list in EDGE chunk.
        let Some((edge_start, edge_end)) = self.edge_range else {
            return false;
        };
        let mut edge_idx = (p2 & !EXTRA_EDGES_MASK) as usize;
        loop {
            let byte_off = edge_start + edge_idx * 4;
            if byte_off + 4 > edge_end {
                return false;
            }
            let raw = read_be_u32(&self.data, byte_off);
            let parent = raw & !EXTRA_EDGES_LAST;
            if parent >= self.num_commits {
                return false;
            }
            out.push(parent);
            if (raw & EXTRA_EDGES_LAST) != 0 {
                break;
            }
            edge_idx += 1;
        }
        true
    }

    /// Compute `(ahead, behind)` between `local` and `upstream` using a
    /// generation-ordered two-color paint walk. Returns `None` if generation
    /// numbers are unavailable or saturated so the caller falls back to `git2`.
    pub(crate) fn ahead_behind(&self, local: u32, upstream: u32) -> Option<(usize, usize)> {
        if local == upstream {
            return Some((0, 0));
        }

        const LOCAL: u8 = 1;
        const UPSTREAM: u8 = 2;
        const COMMON: u8 = LOCAL | UPSTREAM;

        let local_gen = self.generation(local);
        let up_gen = self.generation(upstream);
        if !usable_gen(local_gen) || !usable_gen(up_gen) {
            return None;
        }

        let mut marks: HashMap<u32, u8> = HashMap::new();
        let mut in_heap: HashSet<u32> = HashSet::new();
        let mut heap: BinaryHeap<(u32, u32)> = BinaryHeap::new();
        let mut non_common_in_heap: usize = 0;

        marks.insert(local, LOCAL);
        in_heap.insert(local);
        heap.push((local_gen, local));
        non_common_in_heap += 1;

        marks.insert(upstream, UPSTREAM);
        in_heap.insert(upstream);
        heap.push((up_gen, upstream));
        non_common_in_heap += 1;

        let mut parents_buf = Vec::with_capacity(4);
        while non_common_in_heap > 0 {
            let Some((_, u)) = heap.pop() else {
                break;
            };
            in_heap.remove(&u);
            let mark = marks[&u];
            if mark != COMMON {
                non_common_in_heap -= 1;
            }

            if !self.parents(u, &mut parents_buf) {
                return None;
            }
            for &p in &parents_buf {
                let p_gen = self.generation(p);
                if !usable_gen(p_gen) {
                    return None;
                }
                let old = marks.get(&p).copied().unwrap_or(0);
                let combined = old | mark;
                if combined == old {
                    continue;
                }
                marks.insert(p, combined);
                if in_heap.contains(&p) {
                    if old != COMMON && combined == COMMON {
                        non_common_in_heap -= 1;
                    }
                } else {
                    in_heap.insert(p);
                    heap.push((p_gen, p));
                    if combined != COMMON {
                        non_common_in_heap += 1;
                    }
                }
            }
        }

        let mut ahead = 0usize;
        let mut behind = 0usize;
        for &m in marks.values() {
            if m == LOCAL {
                ahead += 1;
            } else if m == UPSTREAM {
                behind += 1;
            }
        }
        Some((ahead, behind))
    }
}

/// Shared lazy ancestor frontier for a single `base` commit, answering batched
/// `is_ancestor(tip, base)` queries across all worktrees while expanding the
/// base's history at most once.
pub(crate) struct BaseAncestors<'a> {
    graph: &'a CommitGraph,
    visited: HashSet<u32>,
    frontier: BinaryHeap<(u32, u32)>,
    parents_buf: Vec<u32>,
    valid: bool,
}

impl<'a> BaseAncestors<'a> {
    pub(crate) fn new(graph: &'a CommitGraph, base_idx: u32) -> Option<Self> {
        let base_gen = graph.generation(base_idx);
        if !usable_gen(base_gen) {
            return None;
        }
        let mut visited = HashSet::new();
        visited.insert(base_idx);
        let mut frontier = BinaryHeap::new();
        frontier.push((base_gen, base_idx));
        Some(Self {
            graph,
            visited,
            frontier,
            parents_buf: Vec::with_capacity(4),
            valid: true,
        })
    }

    /// Is `tip_idx` equal to or an ancestor of `base_idx`? Returns `None` if
    /// generation numbers are unusable (caller falls back to `git2`).
    pub(crate) fn is_ancestor(&mut self, tip_idx: u32) -> Option<bool> {
        if !self.valid {
            return None;
        }
        if self.visited.contains(&tip_idx) {
            return Some(true);
        }
        let target_gen = self.graph.generation(tip_idx);
        if !usable_gen(target_gen) {
            return None;
        }

        while let Some(&(top_gen, _)) = self.frontier.peek() {
            if top_gen <= target_gen {
                break;
            }
            let Some((_, u)) = self.frontier.pop() else {
                break;
            };
            if !self.graph.parents(u, &mut self.parents_buf) {
                self.valid = false;
                return None;
            }
            for &p in &self.parents_buf {
                let p_gen = self.graph.generation(p);
                if !usable_gen(p_gen) {
                    self.valid = false;
                    return None;
                }
                if self.visited.insert(p) {
                    self.frontier.push((p_gen, p));
                }
            }
        }

        Some(self.visited.contains(&tip_idx))
    }
}

#[inline]
fn usable_gen(gen_num: u32) -> bool {
    gen_num > 0 && gen_num < GEN_V1_MAX
}

#[inline]
fn read_be_u32(data: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(data[off..off + 4].try_into().expect("4 bytes"))
}

#[inline]
fn read_be_u64(data: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(data[off..off + 8].try_into().expect("8 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitfast::{from_git2_oid, parse_hex_oid, to_git2_oid};
    use crate::testgit::{commit_file, git, init_repo};

    #[test]
    fn commit_graph_matches_libgit2_for_meta_merged_and_ahead_behind() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        let c0 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        // Create diverged branches + a merge commit + an octopus merge.
        git(&main, &["checkout", "-b", "side-a"]);
        commit_file(&main, "a1.txt");
        let a1 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();
        commit_file(&main, "a2.txt");
        let a2 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        git(&main, &["checkout", "main"]);
        git(&main, &["checkout", "-b", "side-b"]);
        commit_file(&main, "b1.txt");
        let b1 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        git(&main, &["checkout", "main"]);
        git(&main, &["checkout", "-b", "side-c"]);
        commit_file(&main, "c1.txt");
        let c1 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        git(&main, &["checkout", "main"]);
        commit_file(&main, "m1.txt");
        let m1 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();
        // Octopus merge of side-a, side-b, side-c into main.
        git(
            &main,
            &[
                "merge", "--no-ff", "-m", "octopus", "side-a", "side-b", "side-c",
            ],
        );
        let merged_head = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        // Add one more commit on side-a after the merge (unmerged).
        git(&main, &["checkout", "side-a"]);
        commit_file(&main, "a3.txt");
        let a3 = parse_hex_oid(git(&main, &["rev-parse", "HEAD"]).trim()).unwrap();

        // Write the commit-graph file.
        git(&main, &["commit-graph", "write", "--reachable"]);

        let cg = CommitGraph::load(&main.join(".git")).expect("commit-graph should load");
        let repo = git2::Repository::open(&main).unwrap();

        let all_oids = [c0, a1, a2, b1, c1, m1, merged_head, a3];
        for oid in all_oids {
            let idx = cg.lookup(&oid).expect("oid in commit-graph");
            let commit = repo.find_commit(to_git2_oid(oid)).unwrap();
            assert_eq!(cg.commit_time(idx), commit.time().seconds());
            assert_eq!(Some(cg.root_tree_oid(idx)), from_git2_oid(commit.tree_id()));
        }

        // Batched BaseAncestors parity against git2::graph_descendant_of.
        let base_idx = cg.lookup(&merged_head).unwrap();
        let mut base_anc = BaseAncestors::new(&cg, base_idx).unwrap();
        for oid in all_oids {
            let idx = cg.lookup(&oid).unwrap();
            let got = base_anc.is_ancestor(idx).unwrap();
            let expected = oid == merged_head
                || repo
                    .graph_descendant_of(to_git2_oid(merged_head), to_git2_oid(oid))
                    .unwrap();
            assert_eq!(got, expected, "is_ancestor mismatch for {oid:?}");
        }

        // Pairwise ahead_behind parity against git2::graph_ahead_behind.
        for &x in &all_oids {
            for &y in &all_oids {
                let xi = cg.lookup(&x).unwrap();
                let yi = cg.lookup(&y).unwrap();
                let got = cg.ahead_behind(xi, yi).unwrap();
                let expected = repo
                    .graph_ahead_behind(to_git2_oid(x), to_git2_oid(y))
                    .unwrap();
                assert_eq!(got, expected, "ahead_behind mismatch for ({x:?}, {y:?})");
            }
        }
    }

    #[test]
    fn commit_graph_load_rejects_shallow_grafts_and_replace_refs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        init_repo(&main);
        git(&main, &["commit-graph", "write", "--reachable"]);
        let git_dir = main.join(".git");
        assert!(CommitGraph::load(&git_dir).is_some());

        // shallow
        fs::write(
            git_dir.join("shallow"),
            "0000000000000000000000000000000000000000\n",
        )
        .unwrap();
        assert!(CommitGraph::load(&git_dir).is_none());
        fs::remove_file(git_dir.join("shallow")).unwrap();
        assert!(CommitGraph::load(&git_dir).is_some());

        // info/grafts
        fs::create_dir_all(git_dir.join("info")).unwrap();
        fs::write(git_dir.join("info").join("grafts"), "").unwrap();
        assert!(CommitGraph::load(&git_dir).is_none());
        fs::remove_file(git_dir.join("info").join("grafts")).unwrap();
        assert!(CommitGraph::load(&git_dir).is_some());

        // refs/replace/*
        let replace_dir = git_dir.join("refs").join("replace");
        fs::create_dir_all(&replace_dir).unwrap();
        assert!(CommitGraph::load(&git_dir).is_some());
        fs::write(
            replace_dir.join("abc"),
            "0000000000000000000000000000000000000000\n",
        )
        .unwrap();
        assert!(CommitGraph::load(&git_dir).is_none());
    }
}
