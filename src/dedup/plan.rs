//! The whole-file dedup plan: the pure half of the old `dedup::macos`
//! backend (wave-2 task 2), split from the act in this task (FS-cohesion
//! task 10). The block conveyor (`pipeline`) is a reflink/FIDEDUPERANGE
//! design: it indexes aligned anchor blocks and asks the kernel to share
//! ranges. APFS offers none of that surface — but it offers clonefile(2),
//! a whole-file copy-on-write clone (`core::fs::os::macos::clone_file`).
//! This plan trades granularity for support: every file is hashed whole,
//! files equal by (device, size, hash) are grouped, and every member but
//! the representative is replaced by a clone of the representative (the
//! act — [`super::act`] — performs the tmp-swap protocol).
//!
//! Everything here is platform-independent and unit-tested on every
//! platform; only the act layer needs APFS.
//!
//! Second-run caveat (KNOWN-ISSUES, Task 4): a clone lands on a fresh
//! inode, so the next run sees new `FileId`s, re-hashes, re-groups and
//! re-clones. The result stays byte-identical (the act verifies content
//! equality before touching anything), so re-running is safe, merely not
//! free — the clone work repeats until either copy diverges.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::dedup::types::FileId;

/// One candidate file, as the scan produced it. `hash` is the whole-file
/// xxh3-64; `dev` rides along in the group key so a group can never span
/// volumes (a cross-volume clone would fail with EXDEV at act time —
/// excluding such pairs at plan time turns that into honest accounting).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub dev: u64,
    pub id: FileId,
    pub path: PathBuf,
    pub size: u64,
    pub hash: u64,
}

/// A group of byte-identical files on one volume. `members` is sorted by
/// path; the first element is the representative every other member is
/// cloned from. Stable order: the same directory listing produces the
/// same representative, run after run.
#[derive(Debug, Clone)]
pub struct Group {
    pub members: Vec<Member>,
}

impl Group {
    /// The representative: the first member in path order.
    pub fn representative(&self) -> &Member {
        &self.members[0]
    }

    /// The members to be replaced by clones (everyone but the
    /// representative).
    pub fn targets(&self) -> &[Member] {
        &self.members[1..]
    }
}

/// Groups members by `(dev, size, hash)`; groups of one are dropped (a
/// single member has nothing to share with). Within a group, members sort
/// by path.
pub fn group(mut members: Vec<Member>) -> Vec<Group> {
    let mut keyed: BTreeMap<(u64, u64, u64), Vec<Member>> = BTreeMap::new();
    for m in members.drain(..) {
        keyed.entry((m.dev, m.size, m.hash)).or_default().push(m);
    }
    keyed
        .into_values()
        .filter_map(|mut g| {
            if g.len() < 2 {
                return None;
            }
            g.sort_by(|a, b| a.path.cmp(&b.path));
            Some(Group { members: g })
        })
        .collect()
}

/// One clone the plan will execute: `target` is replaced by a clone of
/// `source` (the group's representative).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action<'a> {
    pub source: &'a Member,
    pub target: &'a Member,
}

/// The whole plan over a run's groups: one [`Action`] per non-
/// representative member, in group order. `freed` is the arithmetic the
/// report promises: every target's own size — after the swap the target's
/// inode is gone and its extents are shared.
pub fn plan<'a>(groups: &'a [Group]) -> (Vec<Action<'a>>, u64) {
    let mut actions = Vec::new();
    let mut freed = 0;
    for g in groups {
        let source = g.representative();
        for target in g.targets() {
            freed += target.size;
            actions.push(Action { source, target });
        }
    }
    (actions, freed)
}

/// Whole-file xxh3-64, read in bounded chunks.
pub fn hash_file(path: &Path) -> std::io::Result<(u64, u64)> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let mut hasher = WholeHash::new();
    std::io::copy(&mut f, &mut hasher)?;
    Ok((size, hasher.finish()))
}

/// Streaming xxh3-64 over 1 MiB chunks (`std::io::copy`'s sink).
pub struct WholeHash(xxhash_rust::xxh3::Xxh3Default);

impl WholeHash {
    pub fn new() -> Self {
        Self(Default::default())
    }

    pub fn finish(self) -> u64 {
        self.0.digest()
    }
}

impl Default for WholeHash {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for WholeHash {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Byte-for-byte comparison, streamed: the act never swaps a clone over a
/// member whose bytes differ from the representative. An xxh3 collision
/// would otherwise silently replace one file's content with another's —
/// the hash only nominates candidates, the comparison confirms them (the
/// same verify-then-act split the block conveyor's dedup stage uses).
pub fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = (Vec::new(), Vec::new());
    let mut chunk = [0u8; 64 * 1024];
    loop {
        ba.clear();
        bb.clear();
        let (na, nb) = (read_fill(&mut fa, &mut chunk, &mut ba)?, {
            let mut buf = [0u8; 64 * 1024];
            read_fill(&mut fb, &mut buf, &mut bb)?
        });
        if na != nb {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
        if ba != bb {
            return Ok(false);
        }
    }
}

/// One `read` per call, appended to `out`; 0 means EOF.
fn read_fill(f: &mut std::fs::File, chunk: &mut [u8], out: &mut Vec<u8>) -> std::io::Result<usize> {
    let n = f.read(chunk)?;
    out.extend_from_slice(&chunk[..n]);
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn member(dev: u64, ino: u64, path: &str, size: u64, hash: u64) -> Member {
        Member {
            dev,
            id: FileId { dev, ino },
            path: PathBuf::from(path),
            size,
            hash,
        }
    }

    #[test]
    fn identical_members_group_and_loners_are_dropped() {
        let groups = group(vec![
            member(1, 1, "/a", 100, 7),
            member(1, 2, "/c", 100, 7),
            member(1, 3, "/b", 100, 7),
            // Different dev: same bytes, other volume — never grouped.
            member(2, 4, "/d", 100, 7),
            // Different hash or size: different content.
            member(1, 5, "/e", 100, 8),
            member(1, 6, "/f", 50, 7),
        ]);
        assert_eq!(groups.len(), 1, "{groups:?}");
        let g = &groups[0];
        assert_eq!(g.members.len(), 3);
        // Stable path order, representative first.
        let paths: Vec<_> = g.members.iter().map(|m| m.path.clone()).collect();
        let expected: Vec<PathBuf> = ["/a", "/b", "/c"].iter().map(PathBuf::from).collect();
        assert_eq!(paths, expected);
        assert_eq!(g.representative().path, PathBuf::from("/a"));
        assert_eq!(g.targets().len(), 2);
    }

    #[test]
    fn plan_lists_every_target_and_sums_their_sizes() {
        let groups = group(vec![
            member(1, 1, "/a", 100, 7),
            member(1, 2, "/b", 100, 7),
            member(1, 3, "/c", 100, 7),
            member(1, 4, "/x", 10, 9),
            member(1, 5, "/y", 10, 9),
        ]);
        let (actions, freed) = plan(&groups);
        assert_eq!(actions.len(), 3);
        assert_eq!(freed, 2 * 100 + 10);
        // Every action's source is its own group's representative; the
        // actions come out in group order, targets of a group together.
        let mut idx = 0;
        for g in &groups {
            for a in &actions[idx..idx + g.targets().len()] {
                assert_eq!(a.source.path, g.representative().path);
                assert_eq!(a.target.dev, g.representative().dev);
            }
            idx += g.targets().len();
        }
        assert_eq!(idx, actions.len());
    }

    #[test]
    fn a_group_never_spans_volumes_even_when_bytes_match() {
        let groups = group(vec![member(1, 1, "/a", 5, 1), member(2, 2, "/b", 5, 1)]);
        assert!(groups.is_empty(), "{groups:?}");
    }

    #[test]
    fn empty_input_plans_nothing() {
        let groups = group(Vec::new());
        let (actions, freed) = plan(&groups);
        assert!(actions.is_empty());
        assert_eq!(freed, 0);
    }

    #[test]
    fn same_bytes_compares_content_not_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("c"),
        );
        std::fs::write(&a, b"hello world").unwrap();
        std::fs::write(&b, b"hello world").unwrap();
        std::fs::write(&c, b"hello there").unwrap();
        assert!(same_bytes(&a, &b).unwrap());
        assert!(!same_bytes(&a, &c).unwrap());
        std::fs::write(&c, b"hi").unwrap();
        assert!(!same_bytes(&a, &c).unwrap(), "sizes differ");
    }

    #[test]
    fn hashing_is_deterministic_and_content_sensitive() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        std::fs::write(&a, vec![42u8; 300_000]).unwrap();
        let (size, h1) = hash_file(&a).unwrap();
        let (_, h2) = hash_file(&a).unwrap();
        assert_eq!(size, 300_000);
        assert_eq!(h1, h2);
        std::fs::write(&a, vec![43u8; 300_000]).unwrap();
        assert_ne!(h1, hash_file(&a).unwrap().1);
    }
}
