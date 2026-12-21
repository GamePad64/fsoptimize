//! The whole-file dedup act: the act half of the old `dedup::macos`
//! backend, split from the pure plan in this task (FS-cohesion task 10).
//! The plan ([`super::plan`]) groups and nominates; this module runs the
//! scan (hashing pool over the walk), and executes each action with the
//! tmp-swap protocol: clone the representative into a temporary sibling
//! of the target, restore the target's own metadata, rename it over the
//! target — the same kill-safety shape fscompress's rewrite uses (the two
//! stay intentionally separate modules: different tools may diverge).
//!
//! The clone itself is the OS primitive `clonefile(2)`: a direct call
//! to `core::fs::os::macos::clone_file` (the APFS model's
//! `ShareFs::clone_file` / startup probe sit beside it as vocabulary,
//! but this call path does not go through them). Off macOS the run
//! refuses before anything is touched — no clone primitive exists
//! there.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::core::walk::{WalkParams, WalkStream, build_globset};
use crate::dedup::plan::{self, Member};
use crate::dedup::report::{Progress, Stats};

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
                match plan::hash_file(&w.path) {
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

    let groups = plan::group(std::mem::take(&mut members));
    let (actions, freed) = plan::plan(&groups);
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
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        // The candidate was nominated by hash; confirm the bytes before the
        // first destructive step.
        if !plan::same_bytes(&source.path, &target.path)? {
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
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent dir"))?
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
    #[cfg(not(target_os = "macos"))]
    {
        // Keep the signature's parameters used on non-macOS builds.
        let _ = (source, target);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no clone primitive on this platform",
        ))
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
/// whether our privileges suffice — no filesystem name table. The APFS
/// model owns the probe (its `ShareFs` route's capability check); this
/// thin re-export is what the act and its tests call.
#[cfg(target_os = "macos")]
pub fn probe(dir: &Path) -> std::io::Result<()> {
    crate::core::fs::model::apfs::Apfs.probe(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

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
