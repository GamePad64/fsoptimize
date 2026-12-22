// The suite drives the real Linux dedup machinery end to end (FIDEDUPERANGE,
// FIEMAP, fallocate) — nothing on other targets to compose yet, so the file
// is not even compiled there (os-port Task 1 review: it cannot build off
// Linux, where the backend module does not exist).
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::linux::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::core::db::{Db, DbWriter, Write as DbWrite};
use crate::core::fs::os::linux::LinuxBackend;
use crate::core::fs::probe::probe;
use crate::core::fs::{Capabilities, Extent, FsBackend};
use crate::core::walk::{self, WalkParams};
use crate::dedup::config::Config;
use crate::dedup::index::memory::MemoryIndex;
use crate::dedup::pipeline::{self, CapsCache, Modes, Stores};
use crate::dedup::report::Stats;
use crate::dedup::types::Location;
use dashmap::DashMap;

fn test_root() -> PathBuf {
    std::env::var("FSDEDUP_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Returns `None` if the FS does not support dedup: the scenario is then
/// skipped rather than failed.
fn caps_or_skip(dir: &Path) -> Option<Capabilities> {
    match probe(dir) {
        Ok(c) if c.dedup => Some(c),
        Ok(_) => {
            eprintln!("skip: {} has no dedup support", dir.display());
            None
        }
        Err(e) => {
            eprintln!("skip: probe failed on {}: {e}", dir.display());
            None
        }
    }
}

fn payload(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

/// Like `payload`, but without a short period.
///
/// `payload` is deliberately periodic with a period of 251 bytes (see the
/// note about 7.0 MiB in `tests/cli.rs`). With `block_size = 4096` and
/// `gcd(4096, 251) == 1`, in any area larger than ~1 MiB (`251 * 4096`
/// bytes) blocks at DIFFERENT offsets within ONE file start literally
/// matching byte for byte — not by design, but for real. Used instead of
/// `payload` everywhere a scenario needs a guarantee about
/// CROSS-FILE/shifted matches that in-file repeats could distort:
/// - `duplicate_shifted_by_a_partial_block_is_not_found` needs a zero
///   count of accidental matches;
/// - `partial_overlap_is_deduplicated_only_where_it_matches` — the upper
///   savings bound (`saved <= common.len()`) holds only if `common`
///   itself has no internal repeats;
/// - `duplicate_shifted_by_whole_blocks_is_found` — without this, `a.bin`
///   ON ITS OWN, with no `b.bin` in the directory at all, already yielded
///   `bytes_saved = 3 166 208` from its own periodicity — the "shift
///   found" test passed regardless of whether cross-file shift detection
///   worked at all (verified: drop the `b.bin` entry and run the scenario
///   alone).
///
/// In `partial_overlap_is_deduplicated_only_where_it_matches` the tails
/// (`payload(50, …)` / `payload(90, …)`, 1 MiB = 256 blocks each) are
/// deliberately left on `payload`: different seeds shift all bytes by a
/// constant mod 256, so the tails never match each other or the random
/// `common`. But 256 blocks > the 251-block period, so each tail DOES have
/// internal repeats of its own — they are harmless only because the
/// largest such possible match (a shift of exactly one period, 251
/// blocks) fits into the remaining tail by only 5 blocks =
/// 20 480 bytes, which is structurally below `min_match = 65536` and is
/// discarded by the matcher. If `min_match` is lowered or the tails grow
/// by more than a period, this condition will need revisiting.
///
/// Xorshift64 with a 64-bit state has a period many orders of magnitude
/// larger than any file in this test set, so no accidental repeats occur
/// within a single run.
fn unique_payload(seed: u8, len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ (seed as u64);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xff) as u8
        })
        .collect()
}

fn write(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let p = dir.join(name);
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(data).unwrap();
    f.sync_all().unwrap();
    p
}

/// Snapshot of every file's content in the directory — for checking the main invariant.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        if e.file_type().is_file() {
            out.insert(e.path().to_path_buf(), std::fs::read(e.path()).unwrap());
        }
    }
    out
}

fn cfg(dir: &Path, dry_run: bool, min_match: u64) -> Config {
    Config {
        roots: vec![dir.to_path_buf()],
        dry_run,
        jobs: 4,
        dedup_jobs: 4,
        block_size: 4096,
        anchor_rate: 32,
        min_match,
        excludes: vec![],
        one_file_system: false,
        strict: false,
        hashfile: None,
        scan_only: false,
        dedupe_only: false,
    }
}

fn run(dir: &Path, cfg: &Config, caps: &Capabilities) -> Stats {
    // Per-run conveyor rig: temp Db + writer with the pinned eviction
    // closure (Task 5: committed anchor hashes leave the pending window,
    // strictly after the commit) + in-memory index — the same shape main
    // builds, except the index implementation. A fresh database per call
    // keeps every scenario below measuring the real hashing/dedup path,
    // not the warm shortcut of a shared hashfile.
    let db_dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open(&db_dir.path().join("h.db")).unwrap());
    let epoch = db.run_epoch_bump().unwrap();
    let pending: Arc<DashMap<u64, Location>> = Arc::new(DashMap::new());
    let for_writer = Arc::clone(&pending);
    let writer = DbWriter::spawn(
        Arc::clone(&db),
        Box::new(move |batch: &[DbWrite]| {
            for msg in batch {
                if let DbWrite::Anchor { hash, .. } = msg {
                    for_writer.remove(hash);
                }
            }
        }),
    );
    let stores = Stores {
        db: &db,
        writer: &writer,
        epoch,
    };

    // The scenario directory's device is seeded from the caller's probe:
    // `CapsCache` must never reach a real re-probe.
    let dev = std::fs::metadata(dir).unwrap().st_dev();
    let caps_cache = Arc::new(CapsCache::new(HashMap::from([(dev, *caps)])));

    let wp = WalkParams {
        excludes: walk::build_globset(&[]).unwrap(),
        one_file_system: false,
        min_size: cfg.min_match,
    };
    let stats = Stats::new();
    let stop = AtomicBool::new(false);
    let index = MemoryIndex::new();
    pipeline::run(
        &LinuxBackend,
        &stores,
        cfg,
        &Modes::default(),
        caps_cache,
        walk::WalkStream::new(&[dir.to_path_buf()], &wp),
        &index,
        &stats,
        &stop,
        &(),
    )
    .unwrap();
    stats
}

#[test]
fn two_identical_files_are_deduplicated_without_data_loss() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(1, 8 << 20);
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before, "contents changed");
    assert!(stats.bytes_saved.load(Relaxed) > 0, "nothing was saved");

    // Physically, the files must converge.
    let be = LinuxBackend;
    let ea = be
        .extents(&be.open_ro(&dir.path().join("a.bin")).unwrap())
        .unwrap();
    let eb = be
        .extents(&be.open_ro(&dir.path().join("b.bin")).unwrap())
        .unwrap();
    assert_eq!(ea[0].physical, eb[0].physical);
}

#[test]
fn partial_overlap_is_deduplicated_only_where_it_matches() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    // `unique_payload` for `common`, not `payload`: the bound below assumes
    // `common` has no internal repeats of its own (see the comment on
    // `unique_payload` for why `payload` doesn't hold that here).
    let common = unique_payload(2, 4 << 20);
    let mut a = common.clone();
    a.extend_from_slice(&payload(50, 1 << 20));
    let mut b = common.clone();
    b.extend_from_slice(&payload(90, 1 << 20));
    write(dir.path(), "a.bin", &a);
    write(dir.path(), "b.bin", &b);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before);
    let saved = stats.bytes_saved.load(Relaxed);
    assert!(saved > 0, "the shared part was not found");
    assert!(
        saved <= common.len() as u64,
        "saved {saved} with a shared part of {} — expansion went beyond the match",
        common.len()
    );
}

#[test]
fn duplicate_shifted_by_whole_blocks_is_found() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    // `unique_payload` for `common`, not `payload`: without it this test
    // cannot fail against the regression it names — `payload`'s internal
    // repeats alone produced `bytes_saved > 0` even with no `b.bin` at all
    // (verified: 3,166,208 bytes "saved" from `a.bin` in isolation). See
    // the comment on `unique_payload`.
    let common = unique_payload(3, 4 << 20);
    let mut b = payload(77, 8 * 4096); // shift by 8 whole blocks
    b.extend_from_slice(&common);
    write(dir.path(), "a.bin", &common);
    write(dir.path(), "b.bin", &b);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before);
    assert!(stats.bytes_saved.load(Relaxed) > 0, "block shift not found");
}

#[test]
fn duplicate_shifted_by_a_partial_block_is_not_found() {
    // A deliberate limitation of the fixed-boundary anchor scheme. The
    // test pins it so any behavior change gets noticed.
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    // `unique_payload` for `common`, not `payload`: this assertion needs a
    // hard guarantee of zero accidental matches, which `payload`'s 251-byte
    // period cannot give at this size (see the comment on `unique_payload`).
    let common = unique_payload(4, 4 << 20);
    let mut b = payload(77, 100); // shift by 100 bytes
    b.extend_from_slice(&common);
    write(dir.path(), "a.bin", &common);
    write(dir.path(), "b.bin", &b);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(
        stats.bytes_saved.load(Relaxed),
        0,
        "unaligned shift found — CDC must have appeared, update the docs"
    );
}

#[test]
fn second_run_is_a_no_op() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(5, 8 << 20);
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);

    // jobs = 1: this test isolates the `already_shared` guard, not the
    // scheduler. `insert_or_get` resolves races by hash, not by file (see
    // `dedup_race_with_multiple_jobs_stays_bounded` in pipeline.rs) — under
    // multiple threads two identical files can split block ownership
    // between them and not reach full physical convergence in one pass, so
    // a second run would legitimately still find work. That's the
    // scheduler's doing, not the guard's; jobs = 1 makes the first run
    // deterministically exhaustive so this test actually measures the
    // guard alone.
    let single_threaded = Config {
        jobs: 1,
        dedup_jobs: 1,
        ..cfg(dir.path(), false, 65536)
    };

    let first = run(dir.path(), &single_threaded, &caps);
    assert!(first.bytes_saved.load(Relaxed) > 0);
    let before = snapshot(dir.path());

    let second = run(dir.path(), &single_threaded, &caps);
    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(
        second.bytes_saved.load(Relaxed),
        0,
        "the second run deduplicated again — the physical-address guard is not working"
    );
    assert!(second.already_shared.load(Relaxed) > 0);
}

#[test]
fn sparse_files_survive_intact() {
    use std::io::Seek;

    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let block = payload(6, 1 << 20);
    for name in ["a.bin", "b.bin"] {
        let mut f = std::fs::File::create(dir.path().join(name)).unwrap();
        f.write_all(&block).unwrap();
        f.seek(std::io::SeekFrom::Start((1 << 20) + (8 << 20)))
            .unwrap();
        f.write_all(&block).unwrap();
        f.sync_all().unwrap();
    }
    let before = snapshot(dir.path());

    run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before, "sparse file corrupted");
}

#[test]
fn files_below_min_match_are_left_alone() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(7, 8192); // below min_match = 64K
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(stats.bytes_saved.load(Relaxed), 0);
}

#[test]
fn read_only_file_is_skipped_without_failing_the_run() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(8, 8 << 20);
    write(dir.path(), "a.bin", &data);
    let b = write(dir.path(), "b.bin", &data);

    let mut perms = std::fs::metadata(&b).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(true);
    std::fs::set_permissions(&b, perms).unwrap();

    let before = snapshot(dir.path());
    // The run must complete normally, not panic.
    run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before);

    // Restore permissions, or the tempdir will not be deletable.
    let mut perms = std::fs::metadata(&b).unwrap().permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&b, perms).unwrap();
}

#[test]
fn dry_run_prediction_matches_the_real_run() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(9, 8 << 20);
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);
    write(dir.path(), "c.bin", &data);
    let before = snapshot(dir.path());

    // `FIDEDUPERANGE` preserves file contents by design — that's the whole
    // point of reflink dedup — so a regression where `--dry-run` fell
    // through to a real run would still leave every byte identical, and
    // the content-only `snapshot` check below would stay green. The
    // physical layout is the thing that would actually move, so capture
    // each file's extent map before the dry run and require it to be
    // byte-for-byte the same set of (offset, physical, length) triples
    // afterwards — not just "some extents exist", the literal map.
    let be = LinuxBackend;
    let extents_of = |name: &str| -> Vec<Extent> {
        be.extents(&be.open_ro(&dir.path().join(name)).unwrap())
            .unwrap()
    };
    let extents_before: Vec<(&str, Vec<Extent>)> = ["a.bin", "b.bin", "c.bin"]
        .into_iter()
        .map(|name| (name, extents_of(name)))
        .collect();

    // jobs = 1: same reasoning as `second_run_is_a_no_op` above —
    // `insert_or_get` resolves races by hash, not by file, so under
    // multiple threads two identical files can split block ownership and
    // dedup each other in both directions, double-counting savings. Three
    // identical files at `jobs: 4` made this assertion a latent flake: it
    // was pinned to `jobs: 1` everywhere else this race matters (the
    // pipeline unit tests and `second_run_is_a_no_op`, each with this same
    // comment) but was missed here.
    let dry_cfg = Config {
        jobs: 1,
        dedup_jobs: 1,
        ..cfg(dir.path(), true, 65536)
    };
    let wet_cfg = Config {
        jobs: 1,
        dedup_jobs: 1,
        ..cfg(dir.path(), false, 65536)
    };

    let dry = run(dir.path(), &dry_cfg, &caps);
    assert_eq!(snapshot(dir.path()), before, "the dry run changed files");

    for (name, extents_before) in &extents_before {
        let extents_after = extents_of(name);
        // Structural comparison via `Extent`'s `PartialEq`, not a
        // formatted/debug-string comparison: the point is that the actual
        // offsets and lengths line up, not that their textual rendering
        // happens to match.
        assert_eq!(
            &extents_after, extents_before,
            "extents of {name} changed under --dry-run — flag not honored, real dedup happened"
        );
    }

    let wet = run(dir.path(), &wet_cfg, &caps);
    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(
        dry.bytes_saved.load(Relaxed),
        wet.bytes_saved.load(Relaxed),
        "the --dry-run prediction diverged from the actual run"
    );
}

#[test]
fn duplicates_inside_a_single_file_are_handled() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let chunk = payload(10, 4 << 20);
    let mut data = chunk.clone();
    data.extend_from_slice(&chunk);
    write(dir.path(), "self.bin", &data);
    let before = snapshot(dir.path());

    // The main thing: no EINVAL from overlapping ranges, and intact data.
    run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before);
}
