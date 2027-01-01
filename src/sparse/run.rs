//! Orchestration (plan Task 5): walk → parallel process → counters.
//!
//! The engine is a library function, not `main`, so the plan's "stop
//! pre-set → 130" is testable deterministically: tests drive `run` with a
//! stop flag that is already set. `main` only parses, wires, prints the
//! report, and maps the outcome to an exit code.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::core::id::FileId;
use crate::core::walk::{self, WalkEntry, WalkParams, WalkStream};
use rayon::prelude::*;

use crate::sparse::cache::Cache;
use crate::sparse::materialize;
use crate::sparse::probe::{PunchSupport, filesystem_name};
use crate::sparse::process::{self, Ctx, FileOutcome, RealPunch};

/// Why a file was not processed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The file's filesystem does not support punch-hole (empirically
    /// probed, cached per device).
    UnsupportedFs,
    /// Opening or processing the file failed.
    IoError,
}

/// Per-file counters, shared across workers.
#[derive(Debug, Default)]
struct Stats {
    processed: AtomicU64,
    holes: AtomicU64,
    bytes_released: AtomicU64,
    bytes_read: AtomicU64,
    skipped_unsupported: AtomicU64,
    skipped_io_error: AtomicU64,
}

impl Stats {
    fn record_outcome(&self, outcome: &FileOutcome) {
        self.processed.fetch_add(1, Relaxed);
        self.holes.fetch_add(outcome.runs, Relaxed);
        self.bytes_released
            .fetch_add(outcome.bytes_released, Relaxed);
        self.bytes_read.fetch_add(outcome.bytes_read, Relaxed);
    }

    fn skip(&self, reason: SkipReason) {
        match reason {
            SkipReason::UnsupportedFs => {
                self.skipped_unsupported.fetch_add(1, Relaxed);
            }
            SkipReason::IoError => {
                self.skipped_io_error.fetch_add(1, Relaxed);
            }
        }
    }

    fn snapshot(&self) -> Summary {
        Summary {
            processed: self.processed.load(Relaxed),
            holes: self.holes.load(Relaxed),
            bytes_released: self.bytes_released.load(Relaxed),
            bytes_read: self.bytes_read.load(Relaxed),
            skipped_unsupported: self.skipped_unsupported.load(Relaxed),
            skipped_io_error: self.skipped_io_error.load(Relaxed),
            interrupted: false,
        }
    }
}

/// Plain-number snapshot of a run, for the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub processed: u64,
    pub holes: u64,
    pub bytes_released: u64,
    pub bytes_read: u64,
    pub skipped_unsupported: u64,
    pub skipped_io_error: u64,
    /// The stop flag was up when the run ended: results are partial and
    /// the exit code is 130.
    pub interrupted: bool,
}

impl Summary {
    pub fn skipped(&self) -> u64 {
        self.skipped_unsupported + self.skipped_io_error
    }
}

/// Progress sink: the walk is streaming, so there is no total to reach —
/// the byte counter on a spinner is the whole truth available. Lives here
/// so the engine has no progress-bar dependency, exactly like fsdedup's
/// `report::Progress`.
pub trait Progress: Sync {
    fn inc(&self, bytes: u64);
}

impl Progress for () {
    fn inc(&self, _bytes: u64) {}
}

/// Everything the engine needs besides the data itself.
pub struct Engine<'a> {
    pub paths: &'a [PathBuf],
    pub excludes: &'a [String],
    pub one_file_system: bool,
    /// Smallest zero run worth punching; `None` resolves to the file's
    /// filesystem block size, per device.
    pub min_hole_size: Option<u64>,
    pub dry_run: bool,
    /// Un-sparse mode (`--materialize`): allocate the holes instead of
    /// punching zero runs. Linux: one fallocate(mode=0) per file; the
    /// report's `bytes_released` reads as the bytes the run would
    /// allocate (the hole sum) under a dry run.
    pub materialize: bool,
    pub cache: Option<&'a Cache>,
    /// This run's cache epoch (bumped once per run, alongside `cache`).
    /// A dry run passes `None`: it stamps nothing.
    pub epoch: Option<i64>,
    pub punch_support: &'a PunchSupport,
    /// The hashfile's identities — the database file plus SQLite's
    /// sidecars (`-wal`, `-shm`, `-journal`), where they exist (see
    /// [`hashfile_ids`]). Never walked, even when they live inside the
    /// tree: each holds punchable zero pages, and a punch racing the
    /// database's writer would destroy pages. Matched by FileId — paths
    /// are alias-unsafe. Empty when there is no hashfile.
    pub hashfile_ids: Vec<FileId>,
    /// Byte-counter sink for the live progress display.
    pub progress: &'a dyn Progress,
    /// Worker threads for the walk (`-j/--jobs`).
    pub jobs: usize,
    pub stop: Arc<AtomicBool>,
}

/// Walks the paths and processes every file in parallel — per file: probe
/// → cache → extents → plan → punch (spec §3). Returns the run's counters;
/// whether the run was interrupted shows in `engine.stop`.
pub fn run(engine: &Engine) -> io::Result<Summary> {
    let params = WalkParams {
        excludes: walk::build_globset(engine.excludes).map_err(io::Error::other)?,
        one_file_system: engine.one_file_system,
        // No size floor: even a small file can hold a worth-while run, and
        // the planner drops what does not clear the threshold anyway.
        min_size: 0,
    };
    let stats = Stats::default();
    let block_sizes: Mutex<HashMap<u64, u64>> = Mutex::new(HashMap::new());
    let pool = build_pool(engine.jobs)?;

    let mut summary = pool.install(|| {
        let mut stream = WalkStream::new(engine.paths, &params);

        (&mut stream).par_bridge().for_each(|entry: WalkEntry| {
            // Stop per file (spec §3): nothing new starts once the flag is up.
            if engine.stop.load(Relaxed) {
                return;
            }
            // The hashfile itself — and its SQLite sidecars — are never
            // processed, even when they live inside the tree. Not counted
            // as a skip: they are not user files, and --strict must not
            // fire for them.
            if engine.hashfile_ids.contains(&entry.id) {
                return;
            }
            match process_entry(engine, &block_sizes, &entry) {
                Ok(outcome) => {
                    engine.progress.inc(outcome.bytes_read);
                    stats.record_outcome(&outcome);
                }
                Err(reason) => stats.skip(reason),
            }
        });

        let mut summary = stats.snapshot();
        // Walk errors (unreadable directories, vanished entries) are
        // io-error skips: the report owes the user every file it did not
        // process.
        summary.skipped_io_error += stream.stats().errors;
        summary
    });
    summary.interrupted = engine.stop.load(Relaxed);

    // The cache purge belongs to the end of a COMPLETED run only (Task 4
    // re-review routing): after an interrupt, files the walk never reached
    // must keep their rows, or the next run would re-read them. A dry run
    // never purges either — it stamps nothing, so a purge would forget
    // every row the cache ever had.
    if !summary.interrupted
        && !engine.dry_run
        && let (Some(cache), Some(epoch)) = (engine.cache, engine.epoch)
    {
        cache.purge_stale(epoch).map_err(io::Error::other)?;
    }
    Ok(summary)
}

/// The worker pool for the walk, sized by `-j/--jobs`. Zero clamps to one
/// worker — a zero-thread pool would never run anything.
fn build_pool(jobs: usize) -> io::Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.max(1))
        .build()
        .map_err(io::Error::other)
}

/// The identities of everything belonging to the hashfile: the database
/// file plus SQLite's sidecars (`-wal`, `-shm`, `-journal`), where they
/// exist. All of them are excluded from the walk — each holds punchable
/// zero pages, and punching any part of a live database races its writer.
/// Matched by FileId, never by path: paths are alias-unsafe.
pub fn hashfile_ids(hashfile: &Path) -> Vec<FileId> {
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .filter_map(|suffix| {
            let mut candidate = hashfile.as_os_str().to_os_string();
            candidate.push(suffix);
            let md = std::fs::metadata(Path::new(&candidate)).ok()?;
            FileId::from_metadata(&md).ok()
        })
        .collect()
}

/// One file: probe → block size → pipeline. `Err` = skip, with the reason;
/// every skip logs why (`--strict` runs owe the user a diagnosis).
fn process_entry(
    engine: &Engine,
    block_sizes: &Mutex<HashMap<u64, u64>>,
    entry: &WalkEntry,
) -> Result<FileOutcome, SkipReason> {
    let dir = probe_dir(&entry.path);
    // The empirical probe is the truth source: it gates the actual punch.
    // (The model's route() is hardwired Some for the generic punch, so a
    // route check here would be dead by construction — removed.)
    let supported = match engine.punch_support.supported(&dir) {
        Ok(supported) => supported,
        Err(e) => {
            tracing::warn!(
                path = %entry.path.display(),
                error = %e,
                "support probe failed; skipping"
            );
            return Err(skip_reason(&e));
        }
    };
    if !supported {
        tracing::warn!(
            path = %entry.path.display(),
            fs = ?filesystem_name(&dir),
            "filesystem does not support punch-hole; skipping"
        );
        return Err(SkipReason::UnsupportedFs);
    }
    let block_size = match block_size_for(entry.id.dev, &dir, block_sizes) {
        Ok(block_size) => block_size,
        Err(e) => {
            tracing::warn!(
                path = %entry.path.display(),
                error = %e,
                "cannot resolve the filesystem block size; skipping"
            );
            return Err(skip_reason(&e));
        }
    };

    let ctx = Ctx {
        punch: RealPunch,
        block_size,
        min_hole_size: engine.min_hole_size.unwrap_or(block_size),
        dry_run: engine.dry_run,
    };
    // `--materialize`: the un-sparse direction. No cache (the punch
    // cache's rows answer "where are the zero runs", not "where are the
    // holes"), no epoch, no punch — the file is opened, its extent map
    // taken, the hole sum is the dry-run figure or the fallocate target.
    // `--materialize`: the un-sparse direction. No cache (the punch
    // cache's rows answer "where are the zero runs", not "where are the
    // holes"), no epoch, no punch — the file is opened, its extent map
    // taken, the hole sum is the dry-run figure or the fallocate target.
    // Off Linux the fallocate route does not exist yet and falling
    // through to the punch pipeline would run the OPPOSITE operation —
    // a loud unsupported skip instead.
    #[cfg(target_os = "linux")]
    if engine.materialize {
        return materialize_entry(engine, &entry.path);
    }
    #[cfg(not(target_os = "linux"))]
    if engine.materialize {
        tracing::warn!(
            path = %entry.path.display(),
            remedy = "materialize is Linux-only in this version",
            "--materialize has no route on this platform; skipping"
        );
        return Err(SkipReason::UnsupportedFs);
    }
    // The epoch travels as-is: `None` under a dry run (nothing is stamped)
    // and every cache write in the pipeline requires both halves present.
    // No placeholder, or a mistake could stamp a fake epoch.
    match process::process_file(&ctx, &entry.path, engine.cache, engine.epoch) {
        Ok(outcome) => Ok(outcome),
        Err(e) => {
            tracing::warn!(
                path = %entry.path.display(),
                error = %e,
                "processing failed; skipping"
            );
            Err(skip_reason(&e))
        }
    }
}

/// Which skip an `Err` from the probe, the block-size lookup, or the
/// pipeline becomes: `ErrorKind::Unsupported` is the
/// filesystem-lacks-the-API class (a platform primitive's loud refusal,
/// a filesystem answering EOPNOTSUPP) and joins the unsupported-fs
/// accounting — the loud skip the spec §2.4 owes the user — while
/// everything else stays an honest I/O error.
fn skip_reason(e: &io::Error) -> SkipReason {
    if e.kind() == io::ErrorKind::Unsupported {
        SkipReason::UnsupportedFs
    } else {
        SkipReason::IoError
    }
}

/// The `--materialize` per-file path: the extent map decides, the hole
/// sum is the dry-run figure, `fallocate(mode=0)` (Linux) is the act.
/// The counters reuse the punch vocabulary: `runs` counts the file,
/// `bytes_released` reads as the bytes allocated (or to be allocated).
/// The `--materialize` per-file path. Linux-only in this build: the
/// fallocate route. Windows/macOS materialize through a rewrite layered
/// on the compress phase's copy-swap (their punch flags are set-only) —
/// deferred until their phases grow the flag.
#[cfg(target_os = "linux")]
fn materialize_entry(engine: &Engine, path: &std::path::Path) -> Result<FileOutcome, SkipReason> {
    use crate::core::fs::FsBackend as _;
    let backend = crate::core::fs::os::linux::LinuxBackend;
    let handle = backend.open_rw(path).map_err(|e| {
        tracing::warn!(path = %path.display(), error = %e, "cannot open for materialize");
        skip_reason(&e)
    })?;
    let extents = backend.extents(&handle).map_err(|e| {
        tracing::warn!(path = %path.display(), error = %e, "cannot read extents");
        skip_reason(&e)
    })?;
    let size = handle.metadata().map_err(|e| skip_reason(&e))?.len();
    let needed = materialize::required_bytes(size, &extents);
    if needed == 0 {
        // Fully dense: nothing to allocate.
        return Ok(FileOutcome {
            runs: 0,
            bytes_released: 0,
            bytes_read: size,
            warm: false,
        });
    }
    if engine.dry_run {
        return Ok(FileOutcome {
            runs: 1,
            bytes_released: needed,
            bytes_read: 0,
            warm: false,
        });
    }
    match materialize::materialize_range(&handle, size) {
        Ok(()) => Ok(FileOutcome {
            runs: 1,
            bytes_released: needed,
            bytes_read: 0,
            warm: false,
        }),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "materialize failed; skipping");
            Err(skip_reason(&e))
        }
    }
}

/// The directory a device probe can create its scratch file in: the file's
/// parent. A bare file name's `parent()` is the empty path, which becomes
/// the current directory (fsdedup's `probe_dir` convention).
fn probe_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The filesystem block size for a device, resolved once per device via
/// statx and cached — it is the per-device default for `--min-hole-size`.
fn block_size_for(dev: u64, dir: &Path, cache: &Mutex<HashMap<u64, u64>>) -> io::Result<u64> {
    if let Some(bs) = cache.lock().unwrap().get(&dev) {
        return Ok(*bs);
    }
    let bs = crate::core::fs::os::fs_block_size(dir)? as u64;
    if bs == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("filesystem reported an unusable block size on device {dev}"),
        ));
    }
    cache.lock().unwrap().insert(dev, bs);
    Ok(bs)
}

// The skip classification is pure decision logic — every platform runs it.
#[cfg(test)]
mod skip_reason_tests {
    use super::*;

    #[test]
    fn unsupported_errors_join_the_unsupported_fs_accounting() {
        // What a platform punch primitive's loud refusal and a filesystem
        // answering EOPNOTSUPP both look like after std decoding.
        let e = io::Error::new(io::ErrorKind::Unsupported, "no punch here");
        assert_eq!(skip_reason(&e), SkipReason::UnsupportedFs);
    }

    #[test]
    fn other_errors_stay_io_errors() {
        let e = io::Error::from_raw_os_error(5); // EIO
        assert_eq!(skip_reason(&e), SkipReason::IoError);
    }
}

// Live engine tests: real files, real permissions, a real punch — Linux.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    use crate::core::id::FileId;
    use crate::sparse::cache::Verdict;
    use std::fs::File;
    use std::io::Write;
    use std::os::linux::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    const KIB: u64 = 1 << 10;

    fn test_dir() -> PathBuf {
        std::env::var("FSPARSE_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    }

    fn skip_if_punch_not_allowed(test: &str) -> bool {
        if std::env::var_os("FSPARSE_ALLOW_NO_PUNCH").is_some() {
            eprintln!(
                "skip: {test} (FSPARSE_ALLOW_NO_PUNCH is set; this \
                 filesystem is assumed to lack punch support)"
            );
            true
        } else {
            false
        }
    }

    /// `[64K A][128K zeros][64K B]` — one hole.
    fn one_hole_file(dir: &Path, name: &str) -> (PathBuf, Vec<u8>) {
        let kib = KIB as usize;
        let mut data = vec![0u8; 256 * kib];
        data[..64 * kib].fill(b'A');
        data[192 * kib..].fill(b'B');
        let path = dir.join(name);
        let mut f = File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
        (path, data)
    }

    fn stop_flag(up: bool) -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(up))
    }

    /// Counts bytes pushed through the progress seam.
    struct CountingProgress(AtomicU64);

    impl Progress for CountingProgress {
        fn inc(&self, bytes: u64) {
            self.0.fetch_add(bytes, Relaxed);
        }
    }

    #[test]
    fn a_real_run_punches_and_reports() {
        if skip_if_punch_not_allowed("a_real_run_punches_and_reports") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = one_hole_file(dir.path(), "a");
        let punch = PunchSupport::new();

        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: None,
            epoch: None,
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(summary.processed, 1);
        assert_eq!(summary.holes, 1);
        assert_eq!(summary.bytes_released, 128 * KIB);
        assert_eq!(summary.skipped(), 0);
        assert!(!summary.interrupted, "the stop flag was never set");
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            data.len() as u64,
            "size unchanged"
        );
    }

    #[test]
    fn a_dry_run_counts_but_writes_nothing() {
        if skip_if_punch_not_allowed("a_dry_run_counts_but_writes_nothing") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = one_hole_file(dir.path(), "a");
        let before = std::fs::metadata(&path).unwrap().st_blocks();
        let punch = PunchSupport::new();

        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: true,
            materialize: false,
            cache: None,
            epoch: None,
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(summary.holes, 1, "counts what would be punched");
        assert_eq!(summary.bytes_released, 128 * KIB);
        assert_eq!(
            std::fs::metadata(&path).unwrap().st_blocks(),
            before,
            "a dry run releases nothing"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn materialize_reallocates_the_punched_hole() {
        if skip_if_punch_not_allowed("materialize_reallocates_the_punched_hole") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let punch = PunchSupport::new();
        if !punch.supported(&dir.path()).unwrap_or(false) {
            eprintln!("skip: materialize_reallocates_the_punched_hole (no punch support)");
            return;
        }
        // Punch first: the file loses its 128K middle.
        let (path, data) = one_hole_file(dir.path(), "m");
        {
            let f = File::options().read(true).write(true).open(&path).unwrap();
            crate::sparse::punch::punch_range(&f, 64 * KIB, 128 * KIB).expect("a real punch");
            f.sync_all().unwrap();
        }
        let punched = std::fs::metadata(&path).unwrap().st_blocks();
        assert!(
            punched < 512,
            "the punch must have released blocks (st_blocks 512 expected full): {punched}"
        );

        // Dry-run materialize: reports the bytes it would allocate, writes
        // nothing.
        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: None,
            dry_run: true,
            materialize: true,
            cache: None,
            epoch: None,
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the dry run succeeds");
        assert_eq!(summary.bytes_released, 128 * KIB, "the hole sum");
        assert_eq!(
            std::fs::metadata(&path).unwrap().st_blocks(),
            punched,
            "a dry run allocates nothing"
        );

        // The real materialize: st_blocks returns to the full file.
        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: None,
            dry_run: false,
            materialize: true,
            cache: None,
            epoch: None,
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the materialize succeeds");
        assert_eq!(summary.processed, 1);
        assert_eq!(
            std::fs::metadata(&path).unwrap().st_blocks(),
            512,
            "the file is fully allocated again (256K in 512-byte sectors)"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            data.len() as u64,
            "size unchanged"
        );
    }

    #[test]
    fn a_stop_pre_set_interrupts_with_zero_punches() {
        // The plan's deterministic 130 case: with the stop flag already
        // up, the walk processes nothing, punches nothing, and reports an
        // interrupted run.
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = one_hole_file(dir.path(), "a");
        let punch = PunchSupport::new();

        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: None,
            epoch: None,
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(true),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(summary.processed, 0, "nothing is processed after stop");
        assert_eq!(summary.holes, 0, "zero punches");
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn an_unreadable_file_is_an_io_error_skip() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (good, good_data) = one_hole_file(dir.path(), "good");
        let (bad, bad_data) = one_hole_file(dir.path(), "bad");
        // If we can still write it (root ignores permissions), the skip
        // cannot be provoked — bow out.
        if std::fs::OpenOptions::new().write(true).open(&bad).is_ok() {
            eprintln!("skip: an_unreadable_file_is_an_io_error_skip (running as root)");
            return;
        }
        std::fs::set_permissions(&bad, PermissionsExt::from_mode(0o000)).unwrap();
        let punch = PunchSupport::new();

        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: None,
            epoch: None,
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(summary.skipped_io_error, 1, "the unreadable file skips");
        assert_eq!(summary.skipped(), 1);
        assert_eq!(summary.processed, 1, "the good file still processes");
        assert_eq!(std::fs::read(&good).unwrap(), good_data);
        std::fs::set_permissions(&bad, PermissionsExt::from_mode(0o644)).unwrap();
        assert_eq!(std::fs::read(&bad).unwrap(), bad_data);
    }

    #[test]
    fn a_cached_second_run_is_warm_and_punch_free() {
        if skip_if_punch_not_allowed("a_cached_second_run_is_warm_and_punch_free") {
            return;
        }
        // The walked tree is a SUBDIRECTORY: the hashfile itself must not
        // be walked (it is a file like any other to the walk).
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let (path, data) = one_hole_file(&tree, "a");
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let punch = PunchSupport::new();

        let epoch1 = cache.next_epoch().unwrap();
        let first = Engine {
            paths: std::slice::from_ref(&tree),
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: Some(&cache),
            epoch: Some(epoch1),
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let s1 = run(&first).expect("the first run succeeds");
        assert_eq!(s1.holes, 1);
        assert_eq!(s1.processed, 1, "only the tree is walked, not the hashfile");

        let epoch2 = cache.next_epoch().unwrap();
        let second = Engine {
            paths: std::slice::from_ref(&tree),
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: Some(&cache),
            epoch: Some(epoch2),
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let s2 = run(&second).expect("the second run succeeds");

        assert_eq!(s2.holes, 0, "nothing left to punch");
        assert_eq!(s2.bytes_read, 0, "the warm skip reads nothing");
        assert_eq!(s2.processed, 1);
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn purge_happens_after_a_completed_run_only() {
        // Rows for files the walk did not visit must survive an interrupt
        // (they may be visited by the next run) and be purged only when a
        // run completes (Task 4 re-review routing).
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let (path, _data) = one_hole_file(&tree, "a");
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let punch = PunchSupport::new();

        // A row for a file far outside the walk scope, stamped last epoch.
        let outside = FileId {
            dev: 7,
            ino: 424242,
        };
        let e1 = cache.next_epoch().unwrap();
        cache.record(outside, "/elsewhere", 1, 1, e1).unwrap();

        // An INTERRUPTED run (stop pre-set): the row survives.
        let e2 = cache.next_epoch().unwrap();
        let interrupted = Engine {
            paths: std::slice::from_ref(&tree),
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: Some(&cache),
            epoch: Some(e2),
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(true),
        };
        run(&interrupted).unwrap();
        assert_eq!(
            cache.check(outside, 1, 1).unwrap(),
            Verdict::Warm,
            "an interrupted run must not purge"
        );

        // A COMPLETED run: the unvisited row is purged.
        let e3 = cache.next_epoch().unwrap();
        let completed = Engine {
            paths: std::slice::from_ref(&tree),
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: Some(&cache),
            epoch: Some(e3),
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&completed).unwrap();
        assert!(!summary.interrupted);
        assert_eq!(
            cache.check(outside, 1, 1).unwrap(),
            Verdict::Process,
            "a completed run purges rows it never refreshed"
        );
        // The visited file's row was freshened by its warm skip / record:
        assert_eq!(
            cache
                .check(
                    FileId {
                        dev: std::fs::metadata(&path).unwrap().st_dev(),
                        ino: std::fs::metadata(&path).unwrap().st_ino(),
                    },
                    std::fs::metadata(&path).unwrap().st_size(),
                    std::fs::metadata(&path).unwrap().st_mtime_nsec(),
                )
                .unwrap(),
            Verdict::Warm,
            "visited files keep their cache rows across runs"
        );
    }

    #[test]
    fn purge_never_runs_after_a_dry_run() {
        // Even with an epoch handed to it, a dry run must not purge: it
        // stamps nothing, so purging would forget every row the cache ever
        // had (Task 4 routing: a dry run writes nothing).
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let (_path, _data) = one_hole_file(&tree, "a");
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let punch = PunchSupport::new();

        let outside = FileId {
            dev: 7,
            ino: 424242,
        };
        let e1 = cache.next_epoch().unwrap();
        cache.record(outside, "/elsewhere", 1, 1, e1).unwrap();

        let engine = Engine {
            paths: std::slice::from_ref(&tree),
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: true,
            materialize: false,
            cache: Some(&cache),
            epoch: Some(e1 + 1), // the shape the old main() handed over
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        run(&engine).unwrap();

        assert_eq!(
            cache.check(outside, 1, 1).unwrap(),
            Verdict::Warm,
            "a dry run must not purge rows it did not stamp"
        );
    }

    #[test]
    fn a_dry_run_leaves_the_cache_exactly_as_it_found_it() {
        // A dry run consults the cache, but read-only: warm files count as
        // processed-with-nothing-to-punch, no row is freshened or purged,
        // and the next real run finds the cache intact.
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let (path, data) = one_hole_file(&tree, "a");
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let punch = PunchSupport::new();

        let md = std::fs::metadata(&path).unwrap();
        let in_tree = FileId {
            dev: md.st_dev(),
            ino: md.st_ino(),
        };
        let e1 = cache.next_epoch().unwrap();
        cache
            .record(
                in_tree,
                &path.to_string_lossy(),
                md.st_size(),
                md.st_mtime_nsec(),
                e1,
            )
            .unwrap();
        let outside = FileId {
            dev: 7,
            ino: 424242,
        };
        cache.record(outside, "/elsewhere", 1, 1, e1).unwrap();

        let engine = Engine {
            paths: std::slice::from_ref(&tree),
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: true,
            materialize: false,
            cache: Some(&cache),
            epoch: None, // a dry run never bumps the epoch
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(summary.processed, 1, "warm: counted as processed");
        assert_eq!(summary.holes, 0, "warm: nothing to punch");
        assert_eq!(summary.skipped(), 0);
        assert_eq!(
            cache
                .check(in_tree, md.st_size(), md.st_mtime_nsec())
                .unwrap(),
            Verdict::Warm
        );
        let conn = cache.db().pub_conn();
        let epochs: Vec<i64> = conn
            .prepare("SELECT epoch FROM sparse_seen")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            epochs.len(),
            2,
            "neither row may be purged by a dry run: {epochs:?}"
        );
        assert!(
            epochs.iter().all(|&e| e == e1),
            "no row may be rewritten by a dry run: {epochs:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn an_unsupported_filesystem_skips_with_a_reason() {
        // A probe verdict of "no punch support" is a skip with a reason
        // (spec §6): never an error, never a write, never a half-processed
        // file.
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (a, a_data) = one_hole_file(dir.path(), "a");
        let (b, b_data) = one_hole_file(dir.path(), "b");
        let unsupported = PunchSupport::with_probe(|_| Ok(false));

        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: None,
            epoch: None,
            punch_support: &unsupported,
            hashfile_ids: Vec::new(),
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(summary.skipped_unsupported, 2, "both files skip");
        assert_eq!(summary.skipped(), 2);
        assert_eq!(summary.processed, 0, "an unsupported fs processes nothing");
        assert_eq!(summary.holes, 0);
        assert_eq!(std::fs::read(&a).unwrap(), a_data, "content untouched");
        assert_eq!(std::fs::read(&b).unwrap(), b_data, "content untouched");
    }

    #[test]
    fn progress_follows_the_bytes_read() {
        if skip_if_punch_not_allowed("progress_follows_the_bytes_read") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (_path, _data) = one_hole_file(dir.path(), "a");
        let punch = PunchSupport::new();
        let progress = CountingProgress(AtomicU64::new(0));

        let engine = Engine {
            paths: &[dir.path().to_path_buf()],
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: None,
            epoch: None,
            punch_support: &punch,
            hashfile_ids: Vec::new(),
            progress: &progress,
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(summary.processed, 1);
        assert_eq!(
            progress.0.load(Relaxed),
            summary.bytes_read,
            "the spinner counts exactly the bytes the run read"
        );
        assert!(
            summary.bytes_read > 0,
            "the fixture must produce reads for the spinner to mirror"
        );
    }

    #[test]
    fn jobs_bounds_the_worker_pool() {
        assert_eq!(build_pool(3).unwrap().current_num_threads(), 3);
        assert_eq!(
            build_pool(0).unwrap().current_num_threads(),
            1,
            "a zero --jobs clamps to one worker, not a pool that never runs"
        );
    }

    #[test]
    fn the_hashfile_inside_the_tree_is_never_walked() {
        // The hashfile may live INSIDE the walked tree — it is a file like
        // any other there. Its freelist/tail zero pages are punch bait, a
        // punch racing dedup's writer would destroy pages (fsdedup spec
        // §11.1), and the epoch bump touches the DB before the walk stats
        // it — punching it would also set up a guaranteed stat-mismatch
        // re-read loop. The database's SQLite sidecars (-wal, -shm) live
        // beside it and are excluded with it. Excluded by FileId
        // (dev, ino), never by path: paths are alias-unsafe.
        if skip_if_punch_not_allowed("the_hashfile_inside_the_tree_is_never_walked") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let hash_path = tree.join("h.db");
        let cache = Cache::open(&hash_path).unwrap();
        let e1 = cache.next_epoch().unwrap();
        let outside = FileId {
            dev: 7,
            ino: 424242,
        };
        cache.record(outside, "/elsewhere", 1, 1, e1).unwrap();

        let (path, data) = one_hole_file(&tree, "a");
        let punch = PunchSupport::new();
        let ids = hashfile_ids(&hash_path);
        assert!(
            ids.len() >= 2,
            "the fixture expects the sidecars to exist beside the database"
        );
        let db_id = ids[0];
        let blocks_before = std::fs::metadata(&hash_path).unwrap().st_blocks();

        let engine = Engine {
            paths: std::slice::from_ref(&tree),
            excludes: &[],
            one_file_system: false,
            min_hole_size: Some(4096),
            dry_run: false,
            materialize: false,
            cache: Some(&cache),
            epoch: Some(e1),
            punch_support: &punch,
            hashfile_ids: ids,
            progress: &(),
            jobs: 2,
            stop: stop_flag(false),
        };
        let summary = run(&engine).expect("the run succeeds");

        assert_eq!(
            summary.processed, 1,
            "only the tree file is processed; the hashfile and its sidecars are never walked"
        );
        assert_eq!(summary.holes, 1);
        assert_eq!(
            summary.skipped(),
            0,
            "the exclusion is not a skip: --strict must not fire for the hashfile"
        );
        assert_eq!(
            std::fs::metadata(&hash_path).unwrap().st_blocks(),
            blocks_before,
            "the hashfile loses no blocks to punching"
        );
        let conn = cache.db().pub_conn();
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok", "the database must come out untouched");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sparse_seen", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 2,
            "exactly the fixture row and the processed tree file are recorded"
        );
        let hashfile_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sparse_seen s
                 JOIN files f ON f.id = s.file_id
                 WHERE f.dev = ?1 AND f.ino = ?2",
                [db_id.dev as i64, db_id.ino as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            hashfile_rows, 0,
            "no cache row is ever recorded for the hashfile itself"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }
}
