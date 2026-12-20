//! Per-file pipeline (spec §3): extents (FIEMAP) → read + scan per data
//! extent → plan runs per extent → batch adjacent → punch → counters.
//!
//! Fragments are planned PER EXTENT (never across one): a run must never
//! span an extent gap, or the planner would punch over real data. Batching
//! adjacent plans back into single punch calls happens afterwards, at the
//! file level — that is the only place adjacency across an extent boundary
//! is allowed to matter.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::core::fs::os::PlatformBackend;
use crate::core::fs::{
    read_exact_at, Extent, FsBackend, FIEMAP_EXTENT_DATA_ENCRYPTED, FIEMAP_EXTENT_DATA_INLINE,
    FIEMAP_EXTENT_DELALLOC, FIEMAP_EXTENT_NOT_ALIGNED, FIEMAP_EXTENT_UNKNOWN,
};
use crate::core::id::{mtime_ns, FileId};

use crate::sparse::cache::{Cache, Verdict};
use crate::sparse::punch::punch_range;
use crate::sparse::zeros::{scan_buf, Runs};

/// Where punches go: the real one calls the kernel; tests substitute a
/// counter to pin the batching and the dry-run behavior.
pub trait Punch: Send + Sync {
    fn punch(&self, file: &File, offset: u64, len: u64) -> io::Result<()>;
}

/// The real puncher.
pub struct RealPunch;

impl Punch for RealPunch {
    fn punch(&self, file: &File, offset: u64, len: u64) -> io::Result<()> {
        punch_range(file, offset, len)
    }
}

/// Data extents are read in pieces of at most this size; the results must
/// not depend on it (plan review focus 1, pinned in `zeros`).
pub const READ_CHUNK: u64 = 1 << 20;

/// Whether an extent may be punched. fs-core's `ExtentFlags::is_dedupable`
/// answers the hashing question ("is there data here worth anchoring?") and
/// therefore rejects UNWRITTEN — but an unwritten extent is allocated
/// blocks that read back as zeros, exactly what fsparse exists to release
/// (fallocate'd VM disks, `preallocation=falloc` images). This predicate
/// flips UNWRITTEN to allowed: reads on it return well-defined zeros, so
/// the read+scan path handles it unchanged. fs-core's predicate stays
/// untouched — the two tools' semantics legitimately differ. Still
/// rejected: DELALLOC (dirty pages not yet in the extent — punching would
/// drop real data), UNKNOWN (no location), DATA_ENCRYPTED, NOT_ALIGNED,
/// and DATA_INLINE (real data living in the inode).
fn punchable(extent: &Extent) -> bool {
    const REJECT: u32 = FIEMAP_EXTENT_DELALLOC
        | FIEMAP_EXTENT_UNKNOWN
        | FIEMAP_EXTENT_DATA_ENCRYPTED
        | FIEMAP_EXTENT_NOT_ALIGNED
        | FIEMAP_EXTENT_DATA_INLINE;
    extent.flags.0 & REJECT == 0
}

/// What one file contributed to the run report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileOutcome {
    /// Punch calls made (adjacent runs batch into one call). Under
    /// `dry_run` these are the calls that *would* be made.
    pub runs: u64,
    /// Bytes the punches released (or would release).
    pub bytes_released: u64,
    /// Data-extent bytes actually read (0 for a warm skip).
    pub bytes_read: u64,
    /// The cache said "unchanged since last processed": nothing was read.
    pub warm: bool,
}

/// Everything the pipeline needs besides the file itself.
pub struct Ctx<P: Punch> {
    pub punch: P,
    /// The filesystem block size (probed for the file's device).
    pub block_size: u64,
    /// Smallest zero run worth punching; 0 means "any aligned interior".
    pub min_hole_size: u64,
    pub dry_run: bool,
}

/// Merges adjacent planned runs — a zero run that reaches an extent's end
/// and continues at the next extent's start becomes ONE punch call. Fewer
/// ioctls, same holes. Takes sorted, non-overlapping runs.
pub fn batch_adjacent(runs: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(runs.len());
    for &(off, len) in runs {
        match out.last_mut() {
            Some(last) if last.0.saturating_add(last.1) == off => last.1 += len,
            _ => out.push((off, len)),
        }
    }
    out
}

/// Processes one file. With a cache, a file unchanged since its last
/// processing is skipped unread; otherwise the data extents are scanned,
/// the planned runs are punched (unless `dry_run`), and the result is
/// recorded. The epoch travels as an `Option`: a dry run carries none
/// (it records nothing), and every cache write requires both the cache
/// and an epoch to be present — there is no placeholder value that could
/// stamp a fake epoch into a row.
pub fn process_file<P: Punch>(
    ctx: &Ctx<P>,
    path: &Path,
    cache: Option<&Cache>,
    epoch: Option<i64>,
) -> io::Result<FileOutcome> {
    // The cache decision comes first and needs no descriptor at all: a
    // warm-but-write-unprivileged file must report a warm skip, not an
    // io-error from open_rw (Task 4 re-review routing).
    let md = std::fs::metadata(path)?;
    let id = FileId::from_walk(&md, path)?;
    let size = md.len();
    let mtime = mtime_ns(&md);
    let path_str = path.to_string_lossy().into_owned();

    if let Some(cache) = cache {
        if cache.check(id, size, mtime).map_err(io::Error::other)? == Verdict::Warm {
            // Unchanged since it was last processed. Freshen the row's
            // epoch so this run's purge does not forget a file the walk
            // still sees — but only in a run that both writes and carries
            // an epoch: a dry run records nothing (Task 4 re-review
            // routing).
            if !ctx.dry_run {
                if let Some(epoch) = epoch {
                    cache
                        .record(id, &path_str, size, mtime, epoch)
                        .map_err(io::Error::other)?;
                }
            }
            return Ok(FileOutcome {
                warm: true,
                ..FileOutcome::default()
            });
        }
    }

    let backend = PlatformBackend;
    let file = backend.open_rw(path)?;

    // From here the held descriptor's own identity is authoritative — if
    // the file was renamed between walk and processing, the id must
    // describe the inode we are actually holding (backend.file_id: fd
    // stat on Unix, GetFileInformationByHandle on Windows). (The stat for
    // the record is taken again after the punches.)
    let id = backend.file_id(&file)?;

    // Plan per extent: fragments of one extent must never be merged with
    // another's — between two extents there can be real data the planner
    // cannot see, and a run spanning the gap would punch over it.
    let extents: Vec<Extent> = backend
        .extents(&file)?
        .into_iter()
        .filter(punchable)
        .collect();
    let planner = Runs::new(ctx.block_size, ctx.min_hole_size);
    let mut planned: Vec<(u64, u64)> = Vec::new();
    let mut bytes_read = 0u64;
    for extent in &extents {
        let mut frags: Vec<(u64, u64)> = Vec::new();
        let mut done = 0u64;
        while done < extent.len {
            let n = READ_CHUNK.min(extent.len - done) as usize;
            let mut buf = vec![0u8; n];
            read_exact_at(&backend, &file, &mut buf, extent.logical + done)?;
            bytes_read += n as u64;
            frags.extend(scan_buf(&buf, extent.logical + done));
            done += n as u64;
        }
        planned.extend(planner.from_parts(&frags));
    }

    // Only now, with every extent planned independently, may adjacency
    // across an extent boundary turn two plans into one call.
    let batches = batch_adjacent(&planned);
    let outcome = FileOutcome {
        runs: batches.len() as u64,
        bytes_released: batches.iter().map(|&(_, len)| len).sum(),
        bytes_read,
        warm: false,
    };

    if !ctx.dry_run {
        for &(off, len) in &batches {
            ctx.punch.punch(&file, off, len)?;
        }
        if let (Some(cache), Some(epoch)) = (cache, epoch) {
            // Only a fully processed file is recorded; a dry run records
            // nothing. The stat is taken AGAIN — from the fd — after the
            // punches: punching updates mtime, and the cache must remember
            // the file as it is *now* — otherwise the next run would see a
            // mismatch and re-read forever.
            let now = file.metadata()?;
            cache
                .record(id, &path_str, now.len(), mtime_ns(&now), epoch)
                .map_err(io::Error::other)?;
        }
    }
    Ok(outcome)
}

// Live pipeline: FIEMAP + fallocate on a real filesystem — Linux only.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    use std::io::Write;
    use std::os::linux::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    const KIB: u64 = 1 << 10;

    fn test_dir() -> PathBuf {
        std::env::var("FSPARSE_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    }

    /// Same explicit-skip convention as the punch tests: never gate these
    /// by asking the code under test.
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

    /// Counts punch calls; records the requested ranges.
    struct CountingPunch {
        calls: Mutex<Vec<(u64, u64)>>,
    }

    impl Punch for CountingPunch {
        fn punch(&self, _file: &File, offset: u64, len: u64) -> io::Result<()> {
            self.calls.lock().unwrap().push((offset, len));
            Ok(())
        }
    }

    /// `[64K A][128K zeros][64K B][128K zeros][64K C]` — two zero runs
    /// separated by real data, so they can never batch together.
    fn two_hole_file(dir: &Path) -> (PathBuf, Vec<u8>) {
        let kib = KIB as usize;
        let mut data = vec![0u8; 448 * kib];
        data[..64 * kib].fill(b'A');
        data[192 * kib..256 * kib].fill(b'B');
        data[384 * kib..].fill(b'C');
        let path = dir.join("two-holes");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
        (path, data)
    }

    /// The real world is not block-aligned: the kernel rounds the last
    /// extent's length up to the block size, and before the backend capped
    /// extents at EOF, every file with a partial final block (i.e. nearly
    /// every real file — a 144 MB .deb, a 1000×1000-byte fixture) died in
    /// `read_exact_at` with "unexpected end of file". Pinned end to end.
    #[test]
    fn an_unaligned_file_is_processed_not_skipped() {
        if skip_if_punch_not_allowed("an_unaligned_file_is_processed_not_skipped") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        // 1 000 000 bytes: 244 full 4K blocks + 1984-byte tail; the same
        // two-hole shape as `two_hole_file`, so the plan is comparable —
        // the tail is data, the only zeros are the two interior holes.
        let kib = KIB as usize;
        let mut data = vec![0u8; 1_000_000];
        data[..64 * kib].fill(b'A');
        data[128 * kib..192 * kib].fill(b'B');
        data[256 * kib..].fill(b'C');
        let path = dir.path().join("unaligned");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
        assert_ne!(data.len() % 4096, 0, "the fixture must be unaligned");

        let outcome = process_file(&ctx(RealPunch, false), &path, None, None)
            .expect("an unaligned file is processed, not skipped");

        assert_eq!(outcome.runs, 2);
        assert_eq!(outcome.bytes_released, 128 * KIB);
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, data.len());
    }

    /// What `du` reports, in bytes.
    fn allocated(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().st_blocks() as u64 * 512
    }

    fn ctx<P: Punch>(punch: P, dry_run: bool) -> Ctx<P> {
        Ctx {
            punch,
            block_size: 4096,
            min_hole_size: 4096,
            dry_run,
        }
    }

    #[test]
    fn holes_appear_where_planned_and_content_and_size_survive() {
        if skip_if_punch_not_allowed("holes_appear_where_planned_and_content_and_size_survive") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = two_hole_file(dir.path());

        let ctx = ctx(
            CountingPunch {
                calls: Mutex::new(Vec::new()),
            },
            false,
        );
        let outcome = process_file(&ctx, &path, None, None).expect("the pipeline succeeds");

        assert_eq!(outcome.runs, 2, "two separated runs, two punch calls");
        assert_eq!(outcome.bytes_released, 256 * KIB);
        assert_eq!(outcome.bytes_read, 448 * KIB, "all data extents are read");
        assert_eq!(
            *ctx.punch.calls.lock().unwrap(),
            vec![(64 * KIB, 128 * KIB), (256 * KIB, 128 * KIB)],
            "holes appear exactly where the zeros are"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            data.len() as u64,
            "size unchanged"
        );
    }

    #[test]
    fn a_real_punch_releases_the_blocks() {
        if skip_if_punch_not_allowed("a_real_punch_releases_the_blocks") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = two_hole_file(dir.path());
        let before = allocated(&path);

        let outcome = process_file(&ctx(RealPunch, false), &path, None, None).unwrap();

        assert_eq!(outcome.runs, 2);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            data.len() as u64,
            "size unchanged"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
        assert!(
            before.saturating_sub(allocated(&path)) >= 128 * KIB,
            "du must see the drop: {before} -> {}",
            allocated(&path)
        );
    }

    #[test]
    fn dry_run_counts_without_punching_or_touching() {
        if skip_if_punch_not_allowed("dry_run_counts_without_punching_or_touching") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = two_hole_file(dir.path());
        let before = allocated(&path);

        let ctx = ctx(
            CountingPunch {
                calls: Mutex::new(Vec::new()),
            },
            true,
        );
        let outcome = process_file(&ctx, &path, None, None).unwrap();

        assert_eq!(outcome.runs, 2, "counts what would be punched");
        assert_eq!(outcome.bytes_released, 256 * KIB);
        assert!(
            ctx.punch.calls.lock().unwrap().is_empty(),
            "dry run never calls the puncher"
        );
        assert_eq!(allocated(&path), before, "dry run allocates nothing away");
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn second_run_without_cache_rereads_only_real_data() {
        if skip_if_punch_not_allowed("second_run_without_cache_rereads_only_real_data") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = two_hole_file(dir.path());

        let first = process_file(&ctx(RealPunch, false), &path, None, None).unwrap();
        assert_eq!(first.runs, 2);

        // Natural idempotency: the former zero ranges are holes now, so
        // they are not data extents anymore — they are never read, and
        // there is nothing left to punch.
        let ctx = ctx(
            CountingPunch {
                calls: Mutex::new(Vec::new()),
            },
            false,
        );
        let second = process_file(&ctx, &path, None, None).unwrap();

        assert_eq!(second.runs, 0, "nothing left to punch");
        assert!(ctx.punch.calls.lock().unwrap().is_empty());
        assert_eq!(
            second.bytes_read,
            192 * KIB,
            "only the three data regions are read; the former zero ranges are holes now"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn warm_cache_skips_the_file_entirely() {
        if skip_if_punch_not_allowed("warm_cache_skips_the_file_entirely") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = two_hole_file(dir.path());
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let epoch = cache.next_epoch().unwrap();

        let first = process_file(&ctx(RealPunch, false), &path, Some(&cache), Some(epoch)).unwrap();
        assert_eq!(first.runs, 2, "the first run really punches");

        let epoch2 = cache.next_epoch().unwrap();
        let ctx = ctx(
            CountingPunch {
                calls: Mutex::new(Vec::new()),
            },
            false,
        );
        let second =
            process_file(&ctx, &path, Some(&cache), Some(epoch2)).expect("the cache answers");

        assert!(second.warm, "unchanged stat -> warm skip");
        assert_eq!(second.bytes_read, 0, "a warm skip reads nothing");
        assert!(ctx.punch.calls.lock().unwrap().is_empty());
        // The warm skip freshens the row: it carries this run's epoch, so
        // the end-of-run purge will not forget a file the walk still sees.
        let conn = cache.db().pub_conn();
        let stamped: i64 = conn
            .query_row("SELECT epoch FROM sparse_seen", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stamped, epoch2);
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn dry_run_never_records() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, _data) = two_hole_file(dir.path());
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let epoch = cache.next_epoch().unwrap();

        let ctx = ctx(RealPunch, true);
        let outcome = process_file(&ctx, &path, Some(&cache), Some(epoch)).unwrap();

        assert_eq!(outcome.runs, 2, "counts what would be punched");
        let md = std::fs::metadata(&path).unwrap();
        let id = FileId {
            dev: md.st_dev(),
            ino: md.st_ino(),
        };
        assert_eq!(
            cache
                .check(id, md.st_size() as u64, md.st_mtime_nsec())
                .unwrap(),
            Verdict::Process,
            "a dry run must not make the next run warm"
        );
        let rows: i64 = cache
            .db()
            .pub_conn()
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "a dry run must not even create the identity row");
    }

    #[test]
    fn warm_skip_does_not_need_write_access() {
        // The cache decision precedes open_rw: a file the user cannot
        // write is still a warm skip, not an io-error.
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = two_hole_file(dir.path());
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let epoch = cache.next_epoch().unwrap();

        // First, a real run records the file.
        let first = process_file(&ctx(RealPunch, false), &path, Some(&cache), Some(epoch)).unwrap();
        assert_eq!(first.runs, 2);

        // If we can still write it (root ignores permissions), this test
        // cannot prove anything — bow out.
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            eprintln!("skip: warm_skip_does_not_need_write_access (running as root)");
            return;
        }
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o444))
            .unwrap();

        let ctx = ctx(RealPunch, false);
        let second = process_file(&ctx, &path, Some(&cache), Some(epoch))
            .expect("a warm skip must not require opening the file for writing");
        assert!(second.warm);
        assert_eq!(second.bytes_read, 0);
        assert_eq!(std::fs::read(&path).unwrap(), data, "content unchanged");
    }

    #[test]
    fn dry_run_does_not_freshen_the_cache() {
        // A dry run records nothing — including the warm-skip epoch
        // freshen (Task 4 re-review routing).
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, _data) = two_hole_file(dir.path());
        let cache = Cache::open(&dir.path().join("h.db")).unwrap();
        let epoch1 = cache.next_epoch().unwrap();
        process_file(&ctx(RealPunch, false), &path, Some(&cache), Some(epoch1)).unwrap();

        let epoch2 = cache.next_epoch().unwrap();
        let ctx = ctx(RealPunch, true);
        let outcome = process_file(&ctx, &path, Some(&cache), Some(epoch2)).unwrap();
        assert!(outcome.warm);

        let conn = cache.db().pub_conn();
        let stamped: i64 = conn
            .query_row("SELECT epoch FROM sparse_seen", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stamped, epoch1, "a dry run must not rewrite the epoch");
    }

    #[test]
    fn adjacent_runs_batch_into_one_call() {
        assert_eq!(
            batch_adjacent(&[(4096, 4096), (8192, 4096), (65536, 4096)]),
            vec![(4096, 8192), (65536, 4096)]
        );
        assert!(batch_adjacent(&[]).is_empty());
        assert_eq!(batch_adjacent(&[(0, 100)]), vec![(0, 100)]);
    }

    #[test]
    fn a_preallocated_range_is_punched() {
        // fallocate'd (unwritten) extents are allocated blocks that read
        // back as zeros — the purest punch candidate (fallocate'd VM disks,
        // `preallocation=falloc` images). fs-core's `is_dedupable` rejects
        // them, rightly for hashing ("no data there" — nothing to anchor);
        // punching must not: they are exactly what this tool exists to
        // release.
        if skip_if_punch_not_allowed("a_preallocated_range_is_punched") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("prealloc");
        let kib = KIB as usize;
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&vec![b'A'; 64 * kib]).unwrap();
        // Preallocate the middle: allocated blocks that read back as zeros.
        rustix::fs::fallocate(&f, rustix::fs::FallocateFlags::empty(), 64 * KIB, 128 * KIB)
            .expect("fallocate preallocation works");
        use std::os::unix::fs::FileExt;
        f.write_all_at(&vec![b'B'; 64 * kib], 192 * KIB).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let before = allocated(&path);
        let outcome = process_file(&ctx(RealPunch, false), &path, None, None).unwrap();

        assert_eq!(outcome.runs, 1, "the preallocated zero run is planned");
        assert_eq!(outcome.bytes_released, 128 * KIB);
        assert!(
            before.saturating_sub(allocated(&path)) >= 128 * KIB,
            "the preallocated blocks must actually be released: {before} -> {}",
            allocated(&path)
        );
        // Content unchanged: the preallocated zeros stay zeros, the data
        // regions survive.
        let mut content = vec![0u8; 256 * kib];
        content[..64 * kib].fill(b'A');
        content[192 * kib..].fill(b'B');
        assert_eq!(std::fs::read(&path).unwrap(), content);
    }

    #[test]
    fn runs_are_planned_per_extent_then_batched_across_boundaries() {
        // The binding from the Task 3 review: the planner never sees
        // fragments of two extents together. Two contiguous zero extents
        // are planned independently — neither run knows the other — and
        // batching is what joins them into one call.
        let planner = Runs::new(4096, 4096);
        let extent1 = planner.from_parts(&scan_buf(&[0u8; 8192], 0));
        let extent2 = planner.from_parts(&scan_buf(&[0u8; 8192], 8192));
        assert_eq!(extent1, vec![(0, 8192)]);
        assert_eq!(extent2, vec![(8192, 8192)]);
        assert_eq!(
            batch_adjacent(&[extent1, extent2].concat()),
            vec![(0, 16384)],
            "adjacent per-extent plans batch into one punch call"
        );
    }
}
