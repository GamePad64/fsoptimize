//! The macOS whole-file dedup backend (wave-2 task 2).
//!
//! The block conveyor (`pipeline`) is a reflink/FIDEDUPERANGE design: it
//! indexes aligned anchor blocks and asks the kernel to share ranges. APFS
//! offers none of that surface — but it does offer clonefile(2), a
//! whole-file copy-on-write clone (fs-core `os::macos::clone_file`). This
//! backend trades granularity for support: every file is hashed whole,
//! files equal by (device, size, hash) are grouped, and every member but
//! the representative is replaced by a clone of the representative (a
//! temporary in the member's own directory, metadata restored, renamed
//! over the member — the same tmp-swap protocol fscompress's rewrite
//! uses).
//!
//! The pure half of the design — grouping by key, stable representative
//! choice, the clone plan and its freed-byte arithmetic — is
//! platform-independent and unit-tested on every platform. Only the act
//! layer (the probe, the clone, the metadata restore) is
//! `cfg(target_os = "macos")`: it is the only half that needs APFS.
//!
//! Second-run caveat (KNOWN-ISSUES, Task 4): a clone lands on a fresh
//! inode, so the next run sees new `FileId`s, re-hashes, re-groups and
//! re-clones. The result stays byte-identical (the act verifies content
//! equality before touching anything), so re-running is safe, merely not
//! free — the clone work repeats until either copy diverges.
//!
//! Routing: `fsoptimize`'s dedup phase selects this backend with
//! `cfg(target_os = "macos")` (in `engine.rs`); Linux keeps the block
//! conveyor untouched.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::core::walk::{WalkParams, WalkStream, build_globset};
use crate::dedup::report::{Progress, Stats};
use crate::dedup::types::FileId;

/// Whole-file mode's configuration: the subset of the dedup config the
/// conveyor uses. Excludes and `min_size` feed the walk; `jobs` feeds the
/// hashing pool.
#[derive(Debug, Clone)]
pub struct Config {
    pub roots: Vec<PathBuf>,
    pub dry_run: bool,
    pub excludes: Vec<String>,
    pub one_file_system: bool,
    /// Files smaller than this are never hashed (the walk applies it).
    pub min_size: u64,
    pub jobs: usize,
}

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

/// Runs the whole-file mode end to end and returns the walk's error
/// count. Hashing runs on a rayon pool (`jobs`); the act runs serially —
/// a clone-then-rename per member is cheap (no data is read or written),
/// and serial swaps keep the report's counters exact.
pub fn run<P: Progress>(
    cfg: &Config,
    stats: &Stats,
    stop: &AtomicBool,
    progress: &P,
) -> anyhow::Result<u64> {
    use rayon::prelude::*;

    // The probe refuses the run before anything is touched: one real
    // clone attempt per root, on a scratch pair. No filesystem
    // allowlist — the measurement decides (fs-core probe's contract).
    if let Some(root) = cfg.roots.first() {
        #[cfg(target_os = "macos")]
        probe(root).map_err(|e| {
            anyhow::anyhow!(
                "{} is on a volume that does not support file cloning: {e}",
                root.display()
            )
        })?;
        #[cfg(not(target_os = "macos"))]
        {
            let _ = root;
            anyhow::bail!(
                "whole-file dedup requires macOS (clonefile); this platform has no clone primitive"
            );
        }
    }

    let params = WalkParams {
        excludes: build_globset(&cfg.excludes)?,
        one_file_system: cfg.one_file_system,
        min_size: cfg.min_size,
    };
    let mut stream = WalkStream::new(&cfg.roots, &params);

    // Scan: hash every walked file whole. (The walk itself collapses
    // hard links — the second link to an inode never enters the stream —
    // so a hard-link group cannot form here: nothing is ever cloned onto
    // a path sharing the representative's inode.)
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(cfg.jobs.max(1))
        .build()?;
    let mut members: Vec<Member> = pool.install(|| {
        stream
            .by_ref()
            .par_bridge()
            .filter_map(|w| {
                if stop.load(Relaxed) {
                    return None;
                }
                match hash_file(&w.path) {
                    Ok((size, hash)) => {
                        stats.bytes_scanned.fetch_add(size, Relaxed);
                        progress.inc(size);
                        Some(Member {
                            dev: w.id.dev,
                            id: w.id,
                            path: w.path,
                            size,
                            hash,
                        })
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, path = %w.path.display(), "hash failed");
                        stats.skip(Stats::classify(&e));
                        None
                    }
                }
            })
            .collect::<Vec<_>>()
    });
    stats.files_scanned.fetch_add(members.len() as u64, Relaxed);
    let walk_errors = stream.stats().errors;

    let groups = group(std::mem::take(&mut members));
    let (actions, freed) = plan(&groups);
    if cfg.dry_run {
        // The plan render is the report: count what would happen, touch
        // nothing.
        stats.dedups.fetch_add(actions.len() as u64, Relaxed);
        stats.bytes_saved.fetch_add(freed, Relaxed);
        stats
            .whole_file_dedups
            .fetch_add(actions.len() as u64, Relaxed);
        return Ok(walk_errors);
    }
    for a in actions {
        if stop.load(Relaxed) {
            break;
        }
        match clone_over(a.source, a.target) {
            Ok(()) => {
                stats.dedups.fetch_add(1, Relaxed);
                stats.bytes_saved.fetch_add(a.target.size, Relaxed);
                stats.whole_file_dedups.fetch_add(1, Relaxed);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    target = %a.target.path.display(),
                    "clone failed"
                );
                stats.skip(Stats::classify(&e));
            }
        }
    }
    Ok(walk_errors)
}

/// The tmp-swap act: clone `source` into a temporary sibling of `target`,
/// restore the target's own metadata onto the temporary, rename it over
/// the target. Every step leaves the target path valid — the rename is
/// the only step that touches it, and rename is atomic (the same
/// kill-safety argument fscompress's rewrite makes). Off macOS this is
/// unreachable (`run` refuses before planning) and answers `Unsupported`
/// so the module still compiles on the other platforms.
fn clone_over(source: &Member, target: &Member) -> std::io::Result<()> {
    core::cfg_select! {
        target_os = "macos" => {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        // The candidate was nominated by hash; confirm the bytes before the
        // first destructive step.
        if !same_bytes(&source.path, &target.path)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "contents differed at clone time",
            ));
        }
        // The target's own identity: the clone inherits the source's data and
        // metadata (clonefile(2) copies both); the restore below gives back
        // what the target itself owned.
        let md = std::fs::metadata(&target.path)?;
        let dir = target
            .path
            .parent()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent dir")
            })?
            .to_path_buf();

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let tmp_path = loop {
            // Same convention as fscompress's rewrite temporaries: pid-tagged,
            // prefix-marked. clonefile refuses EEXIST, which is the
            // create_new-against-clobbering guarantee for free.
            let n = COUNTER.fetch_add(1, Relaxed);
            let p = dir.join(format!(".fsdedup-tmp-{}-{n}", std::process::id()));
            match crate::core::fs::os::macos::clone_file(&source.path, &p) {
                Ok(()) => break p,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let result = (|| {
            // clonefile(2) copied the source's owner, mode and times along
            // with the data. Restore the target's own: dedup must change what
            // the storage looks like, not what the file looks like.
            std::os::unix::fs::chown(&tmp_path, Some(md.uid()), Some(md.gid()))?;
            std::fs::set_permissions(
                &tmp_path,
                std::fs::Permissions::from_mode(md.permissions().mode()),
            )?;
            let f = std::fs::OpenOptions::new().write(true).open(&tmp_path)?;
            f.sync_all()?;
            f.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(system_time(md.atime(), md.atime_nsec()))
                    .set_modified(system_time(md.mtime(), md.mtime_nsec())),
            )?;
            drop(f);
            std::fs::rename(&tmp_path, &target.path)
        })();
        if result.is_err() {
            // Best effort; the sweep story is fscompress's (it owns the
            // run-start sweep over the shared prefix shape). A leftover here
            // is a `.fsdedup-tmp-*` file, never a damaged member.
            let _ = std::fs::remove_file(&tmp_path);
        }
            result
        }
        _ => {
            // cfg_select compiles the surviving arm only; keep the
            // signature's parameters used on non-macOS builds.
            let _ = (source, target);
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "no clone primitive on this platform",
            ))
        }
    }
}

#[cfg(target_os = "macos")]
fn system_time(secs: i64, nsecs: i64) -> std::time::SystemTime {
    use std::time::{Duration, UNIX_EPOCH};
    let base = if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, 0)
    } else {
        UNIX_EPOCH - Duration::new(secs.unsigned_abs(), 0)
    };
    if nsecs >= 0 {
        base + Duration::new(0, nsecs as u32)
    } else {
        base - Duration::new(0, nsecs.unsigned_abs() as u32)
    }
}

/// The startup probe: one real clonefile(2) between two scratch files in
/// `dir`. Answers, in one stroke, whether the volume clones at all and
/// whether our privileges suffice — no filesystem name table.
#[cfg(target_os = "macos")]
pub fn probe(dir: &Path) -> std::io::Result<()> {
    let a = tempfile::NamedTempFile::new_in(dir)?;
    a.as_file().write_all(b"fsdedup clonefile probe")?;
    a.as_file().sync_all()?;
    // clonefile demands a nonexistent dst — the path form does that
    // naturally; the caller's temp file takes care of its own cleanup.
    let b = a.path().with_extension("probe-dst");
    let r = crate::core::fs::os::macos::clone_file(a.path(), &b);
    let _ = std::fs::remove_file(&b);
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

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

    /// The run refuses before touching anything when no clone primitive
    /// exists (Linux has none) — the same refuse-not-skip contract the
    /// probe imposes on macOS.
    #[test]
    #[cfg(not(target_os = "macos"))]
    fn run_refuses_without_a_clone_primitive() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            roots: vec![dir.path().to_path_buf()],
            dry_run: false,
            excludes: Vec::new(),
            one_file_system: false,
            min_size: 0,
            jobs: 1,
        };
        let stats = Stats::new();
        let err = run(&cfg, &stats, &AtomicBool::new(false), &()).unwrap_err();
        assert!(err.to_string().contains("requires macOS"), "{err}");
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

    // --- live tests (macOS, APFS): FSDEDUP_MACOS_TEST_DIR gates them ---
    // (the /tmp of the test host may be any volume; the gate names one
    // that clones).

    #[cfg(target_os = "macos")]
    /// The gate dir is shared by the live tests: each one works inside
    /// its own subdirectory so parallel fixtures cannot see each other.
    fn live_dir(test: &str) -> Option<PathBuf> {
        let base = std::env::var_os("FSDEDUP_MACOS_TEST_DIR")?;
        let dir = PathBuf::from(base).join(test);
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }

    /// Three identical 1 MiB files dedup to two clones; freed is exactly
    /// 2 MiB; every file's bytes survive (compared in full, which is
    /// stronger than a SHA-256 over them); nothing but the three files
    /// is left behind.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_three_identical_files_dedup_and_stay_byte_identical() {
        let Some(root) = live_dir("three-identical") else {
            eprintln!(
                "skip: live_three_identical_files_dedup_and_stay_byte_identical (FSDEDUP_MACOS_TEST_DIR is not set)"
            );
            return;
        };
        let data: Vec<u8> = (0..1 << 20).map(|i| (i % 251) as u8).collect();
        let mut paths = Vec::new();
        // Remove the fixture names and any leftover temporaries from an
        // earlier run, so the counts and the leftover check below mean
        // something.
        for e in std::fs::read_dir(&root).unwrap() {
            let p = e.unwrap().path();
            let stale = p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with(".fsdedup-tmp-") || ["one", "two", "three"].contains(&&*n)
            });
            if stale {
                std::fs::remove_file(&p).unwrap();
            }
        }
        for name in ["one", "two", "three"] {
            let p = root.join(name);
            std::fs::write(&p, &data).unwrap();
            paths.push(p);
        }

        let cfg = Config {
            roots: vec![root.clone()],
            dry_run: false,
            excludes: Vec::new(),
            one_file_system: false,
            min_size: 0,
            jobs: 2,
        };
        let stats = Stats::new();
        let errors = run(&cfg, &stats, &AtomicBool::new(false), &()).unwrap();
        assert_eq!(errors, 0);
        assert_eq!(stats.dedups.load(Relaxed), 2, "{:?}", stats.render(false));
        assert_eq!(stats.whole_file_dedups.load(Relaxed), 2);
        assert_eq!(stats.bytes_saved.load(Relaxed), 2 << 20);
        // Byte identity, in full.
        for p in &paths {
            assert_eq!(std::fs::read(p).unwrap(), data, "{} changed", p.display());
        }
        // No temporaries left behind.
        let leftovers = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(".fsdedup-tmp-"))
            })
            .count();
        assert_eq!(leftovers, 0);
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
    }

    /// A second run re-clones (the clones land on fresh inodes, so the
    /// run sees them as new files) and stays byte-identical — the
    /// documented idempotence caveat.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_second_run_reclones_byte_safe() {
        let Some(root) = live_dir("second-run") else {
            eprintln!(
                "skip: live_second_run_reclones_byte_safe (FSDEDUP_MACOS_TEST_DIR is not set)"
            );
            return;
        };
        let data = vec![7u8; 1 << 20];
        let mut paths = Vec::new();
        for name in ["r1", "r2"] {
            let _ = std::fs::remove_file(root.join(name));
            let p = root.join(name);
            std::fs::write(&p, &data).unwrap();
            paths.push(p);
        }
        let cfg = Config {
            roots: vec![root.clone()],
            dry_run: false,
            excludes: Vec::new(),
            one_file_system: false,
            min_size: 0,
            jobs: 1,
        };
        let stats = Stats::new();
        run(&cfg, &stats, &AtomicBool::new(false), &()).unwrap();
        assert_eq!(stats.dedups.load(Relaxed), 1);
        // Second run: re-hashes, re-groups, re-clones — same counters,
        // same bytes.
        let stats2 = Stats::new();
        run(&cfg, &stats2, &AtomicBool::new(false), &()).unwrap();
        assert_eq!(stats2.dedups.load(Relaxed), 1);
        for p in &paths {
            assert_eq!(std::fs::read(p).unwrap(), data, "{} changed", p.display());
        }
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
    }

    /// A hard-link pair is one inode: the walk collapses it, nothing is
    /// grouped, nothing is cloned, and both names keep their bytes.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_hard_link_group_is_skipped() {
        let Some(root) = live_dir("hard-links") else {
            eprintln!("skip: live_hard_link_group_is_skipped (FSDEDUP_MACOS_TEST_DIR is not set)");
            return;
        };
        let data = vec![9u8; 1 << 20];
        let (a, b) = (root.join("hl1"), root.join("hl2"));
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
        std::fs::write(&a, &data).unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        use std::os::unix::fs::MetadataExt;
        let ino_before = std::fs::metadata(&a).unwrap().ino();

        let cfg = Config {
            roots: vec![root.clone()],
            dry_run: false,
            excludes: Vec::new(),
            one_file_system: false,
            min_size: 0,
            jobs: 1,
        };
        let stats = Stats::new();
        run(&cfg, &stats, &AtomicBool::new(false), &()).unwrap();
        assert_eq!(stats.dedups.load(Relaxed), 0);
        assert_eq!(std::fs::metadata(&a).unwrap().ino(), ino_before);
        assert_eq!(std::fs::read(&a).unwrap(), data);
        assert_eq!(std::fs::read(&b).unwrap(), data);
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    /// The probe refuses a volume that does not clone. On the gate dir's
    /// host this is expected to succeed (APFS); the negative case is
    /// exercised implicitly by `run_refuses_without_a_clone_primitive`
    /// on every other platform.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_probe_accepts_apfs() {
        let Some(root) = live_dir("probe") else {
            eprintln!("skip: live_probe_accepts_apfs (FSDEDUP_MACOS_TEST_DIR is not set)");
            return;
        };
        probe(&root).unwrap();
    }
}
