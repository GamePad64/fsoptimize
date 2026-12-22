use std::collections::HashMap;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::core::fs::{DedupOutcome, Extent, FsBackend};
use crate::dedup::types::{FileId, Match};

/// Ceiling on the length of a single FIDEDUPERANGE call. The kernel itself
/// cuts long requests short, but explicit splitting makes progress
/// observable and lets the stop flag be checked between chunks.
pub const MAX_DEDUP_CHUNK: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct DedupParams {
    pub block_size: u32,
    pub min_match: u64,
}

/// An aligned range ready to be handed to the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub src_off: u64,
    pub dst_off: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecOutcome {
    pub deduped: u64,
    pub differs: bool,
    pub unsupported: bool,
}

/// Reduces a found match to the requirements of FIDEDUPERANGE.
pub fn plan(m: &Match, params: &DedupParams) -> Option<Plan> {
    let bs = params.block_size as u64;
    // Rounding the length down below (`& !(bs - 1)`) is bit masking and is
    // correct only for a power of two. Every real FS has a block size that
    // is one, and `probe` rejects filesystems for which that is not so, but
    // the assumption is worth pinning explicitly here.
    debug_assert!(bs.is_power_of_two(), "block_size must be a power of two");
    let residue = m.src.offset % bs;

    // Both offsets are shifted by the same amount, so aligning them at once
    // is only possible when the residues are equal.
    if residue != m.dst.offset % bs {
        return None;
    }

    let head = (bs - residue) % bs;
    if head >= m.len {
        return None;
    }
    let len = (m.len - head) & !(bs - 1);
    if len < params.min_match {
        return None;
    }

    Some(Plan {
        src_off: m.src.offset + head,
        dst_off: m.dst.offset + head,
        len,
    })
}

/// The physical address corresponding to a logical offset.
fn phys_at(extents: &[Extent], off: u64) -> Option<u64> {
    extents
        .iter()
        .find(|e| off >= e.logical && off < e.logical.saturating_add(e.len))
        .map(|e| e.physical.saturating_add(off - e.logical))
}

/// Whether both ranges already point at the same physical blocks.
///
/// This is the only cheap way to avoid spending work on what is already
/// deduplicated: we have no root for reverse mapping, but we can compare
/// the physical addresses from FIEMAP.
///
/// The guarantee here is not what `fe_physical` means — on a compressed
/// extent (the `FIEMAP_EXTENT_ENCODED` flag) it is the kernel's internal
/// representation, not a "physical address" in the usual sense. The
/// guarantee is **symmetry**: the same formula is applied to both sides,
/// and the comparison answers correctly exactly when the extent maps of
/// both sides are laid out the same way — which is precisely the state a
/// successful dedup creates. On btrfs `FIDEDUPERANGE` copies the
/// file-extent item, and after that both files get identical `disk_bytenr`
/// and offset within the extent, compressed or not. Verified by hand on a
/// directory with `chattr +c`: a second pass over already-deduplicated
/// compressed data gives `already shared: 1, deduped: 0` — idempotence
/// holds there too.
///
/// This check can be wrong on duplicates shifted by blocks inside
/// compressed data, or when the extents on the two sides are split
/// differently. A miss in either direction is safe: a false negative costs
/// one extra, but idempotent, kernel call; a false positive costs a missed
/// dedup opportunity. Neither can damage data: by the time this function
/// is called, `extend_match` has already compared the bytes of the range,
/// and the decision below is only whether to call the kernel, which will
/// compare them once more itself.
pub fn already_shared(
    src_ex: &[Extent],
    src_off: u64,
    dst_ex: &[Extent],
    dst_off: u64,
    len: u64,
    block_size: u32,
) -> bool {
    let bs = block_size as u64;
    let mut off = 0;
    while off < len {
        match (
            phys_at(src_ex, src_off + off),
            phys_at(dst_ex, dst_off + off),
        ) {
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
        off += bs;
    }
    true
}

/// Executes the plan, splitting it into chunks no longer than
/// `MAX_DEDUP_CHUNK`.
///
/// `stop` is checked between chunks, not only between files or anchors:
/// one anchor on a pair of multi-gigabyte duplicates can yield a plan of
/// thousands of chunks, and without this check an interrupt would wait
/// until the whole plan was executed. Stopping on `stop` is not an error:
/// the function simply returns what it managed to do, just as on zero
/// progress from the kernel.
pub fn execute<B: FsBackend>(
    backend: &B,
    src_h: &B::Handle,
    dst_h: &B::Handle,
    p: &Plan,
    block_size: u32,
    stop: &AtomicBool,
) -> io::Result<ExecOutcome> {
    let bs = block_size as u64;
    let mut out = ExecOutcome::default();
    let mut done = 0u64;

    while done < p.len {
        if stop.load(Relaxed) {
            break;
        }
        let want = (p.len - done).min(MAX_DEDUP_CHUNK);
        match backend.dedup(src_h, p.src_off + done, dst_h, p.dst_off + done, want)? {
            DedupOutcome::Deduped(n) => {
                out.deduped += n;
                done += n;
                // The kernel is free to share less than requested. If the
                // remainder is no longer block-aligned, we cannot continue —
                // the next call would return EINVAL.
                if n == 0 || !done.is_multiple_of(bs) {
                    break;
                }
            }
            DedupOutcome::Differs => {
                out.differs = true;
                break;
            }
            DedupOutcome::Unsupported => {
                out.unsupported = true;
                break;
            }
        }
    }

    Ok(out)
}

/// Bookkeeping for target-file ranges already planned or executed within
/// the current run.
///
/// Without it, `--dry-run` overestimates the savings: nothing is actually
/// shared, so the same region of a target file can become a candidate many
/// times and be counted several times. In the live mode it also prevents
/// reprocessing one region: with dense anchoring (a low `anchor_rate`) a
/// single duplicated region contains many anchors, and each is extended
/// independently to the whole region — without this bookkeeping every such
/// anchor would re-read the files and call the kernel again.
#[derive(Default)]
pub struct PlannedRanges {
    inner: Mutex<HashMap<FileId, Vec<(u64, u64)>>>,
}

impl PlannedRanges {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a target range and returns how many of its bytes were not
    /// planned before.
    pub fn add(&self, file: FileId, start: u64, len: u64) -> u64 {
        if len == 0 {
            return 0;
        }
        let end = start + len;
        let mut guard = self.inner.lock().unwrap();
        let ranges = guard.entry(file).or_default();

        let overlap: u64 = ranges
            .iter()
            .map(|&(s, e)| {
                let lo = s.max(start);
                let hi = e.min(end);
                hi.saturating_sub(lo)
            })
            .sum();

        ranges.push((start, end));
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for &(s, e) in ranges.iter() {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        *ranges = merged;

        len - overlap
    }

    /// Whether this target byte is already covered by a previously executed
    /// or planned operation.
    pub fn covers(&self, file: FileId, offset: u64) -> bool {
        let guard = self.inner.lock().unwrap();
        match guard.get(&file) {
            Some(ranges) => ranges.iter().any(|&(s, e)| offset >= s && offset < e),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::fake::FakeBackend;
    use crate::core::fs::{ExtentFlags, FIEMAP_EXTENT_LAST, FsBackend};
    use crate::dedup::types::{FileId, FileRef, Location, Match};

    const BS: u32 = 4096;

    fn params(min_match: u64) -> DedupParams {
        DedupParams {
            block_size: BS,
            min_match,
        }
    }

    fn m(src_off: u64, dst_off: u64, len: u64) -> Match {
        let a = FileId { dev: 1, ino: 1 };
        let b = FileId { dev: 1, ino: 2 };
        Match {
            src: Location {
                file: FileRef::new(a, "/a"),
                offset: src_off,
            },
            dst: Location {
                file: FileRef::new(b, "/b"),
                offset: dst_off,
            },
            len,
        }
    }

    fn ext(logical: u64, physical: u64, len: u64) -> Extent {
        Extent {
            logical,
            physical,
            len,
            flags: ExtentFlags(FIEMAP_EXTENT_LAST),
        }
    }

    /// A stop flag that is never raised — for tests that do not care about
    /// interruption.
    fn no_stop() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn aligned_match_passes_through_unchanged() {
        let p = plan(&m(0, 8192, 65536), &params(4096)).unwrap();
        assert_eq!(
            p,
            Plan {
                src_off: 0,
                dst_off: 8192,
                len: 65536
            }
        );
    }

    #[test]
    fn unaligned_start_is_trimmed_on_both_sides_equally() {
        // Both offsets have residue 100, so a shift of 3996 aligns both.
        let p = plan(&m(100, 4096 + 100, 65536), &params(4096)).unwrap();
        assert_eq!(p.src_off, 4096);
        assert_eq!(p.dst_off, 8192);
        assert_eq!(p.len % 4096, 0);
        assert_eq!(p.len, 61440);
    }

    #[test]
    fn mismatched_residues_are_rejected() {
        // This should never arise, but a pure function must defend itself.
        assert!(plan(&m(100, 200, 1 << 20), &params(4096)).is_none());
    }

    #[test]
    fn tail_shorter_than_a_block_is_dropped() {
        let p = plan(&m(0, 4096, 4096 + 100), &params(4096)).unwrap();
        assert_eq!(p.len, 4096);
    }

    #[test]
    fn result_shorter_than_min_match_is_rejected() {
        assert!(plan(&m(0, 4096, 8192), &params(65536)).is_none());
        assert!(plan(&m(100, 4196, 4096), &params(4096)).is_none());
    }

    #[test]
    fn already_shared_detects_identical_physical_layout() {
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(0, 1 << 30, 1 << 20)];
        assert!(already_shared(&a, 0, &b, 0, 1 << 20, BS));
    }

    #[test]
    fn already_shared_is_false_for_distinct_extents() {
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(0, 2 << 30, 1 << 20)];
        assert!(!already_shared(&a, 0, &b, 0, 1 << 20, BS));
    }

    #[test]
    fn already_shared_is_false_when_only_a_prefix_matches() {
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(0, 1 << 30, 1 << 19), ext(1 << 19, 3 << 30, 1 << 19)];
        assert!(!already_shared(&a, 0, &b, 0, 1 << 20, BS));
    }

    #[test]
    fn already_shared_handles_shifted_offsets() {
        // The same physical block, but at different logical offsets.
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(1 << 20, 1 << 30, 1 << 20)];
        assert!(already_shared(&a, 0, &b, 1 << 20, 1 << 20, BS));
    }

    #[test]
    fn execute_splits_long_ranges_into_chunks() {
        let be = FakeBackend::new();
        let len = 40 * 1024 * 1024u64; // 40 MiB — larger than MAX_DEDUP_CHUNK
        let data = vec![0x5Au8; len as usize];
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data, FileId { dev: 1, ino: 2 });

        let ha = be.open_ro(std::path::Path::new("/a")).unwrap();
        let hb = be.open_rw(std::path::Path::new("/b")).unwrap();
        let p = Plan {
            src_off: 0,
            dst_off: 0,
            len,
        };

        let out = execute(&be, &ha, &hb, &p, BS, &no_stop()).unwrap();
        assert_eq!(out.deduped, len);
        assert!(!out.differs);

        let ops = be.ops();
        assert_eq!(ops.len(), 3, "40 MiB must land in three calls of <=16 MiB");
        assert!(ops.iter().all(|o| o.len <= MAX_DEDUP_CHUNK));
        assert_eq!(ops.iter().map(|o| o.len).sum::<u64>(), len);
    }

    #[test]
    fn execute_stops_on_differs() {
        let be = FakeBackend::new();
        be.add_file("/a", vec![1u8; 1 << 20], FileId { dev: 1, ino: 1 });
        be.add_file("/b", vec![2u8; 1 << 20], FileId { dev: 1, ino: 2 });

        let ha = be.open_ro(std::path::Path::new("/a")).unwrap();
        let hb = be.open_rw(std::path::Path::new("/b")).unwrap();
        let out = execute(
            &be,
            &ha,
            &hb,
            &Plan {
                src_off: 0,
                dst_off: 0,
                len: 1 << 20,
            },
            BS,
            &no_stop(),
        )
        .unwrap();

        assert!(out.differs);
        assert_eq!(out.deduped, 0);
        assert!(be.ops().is_empty());
    }

    /// A backend test double that answers with a predetermined sequence of
    /// `dedup` outcomes. `FakeBackend` cannot model partial or zero progress
    /// — it either shares the whole requested range (the bytes matched) or
    /// returns `Differs` wholesale. Zero progress without an error is
    /// exactly the risk noted in the doc comment of `FsBackend::dedup`:
    /// `execute` must treat `n == 0` as a signal to stop, not as a reason to
    /// retry.
    struct ScriptedBackend {
        outcomes: Mutex<std::collections::VecDeque<DedupOutcome>>,
        calls: Mutex<u32>,
    }

    impl ScriptedBackend {
        fn new(outcomes: Vec<DedupOutcome>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                calls: Mutex::new(0),
            }
        }

        fn call_count(&self) -> u32 {
            *self.calls.lock().unwrap()
        }
    }

    impl FsBackend for ScriptedBackend {
        type Handle = ();

        fn open_ro(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() does not call open_ro")
        }

        fn open_rw(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() does not call open_rw")
        }

        fn file_id(&self, _h: &()) -> io::Result<FileId> {
            unimplemented!("execute() does not call file_id")
        }

        fn size(&self, _h: &()) -> io::Result<u64> {
            unimplemented!("execute() does not call size")
        }

        fn extents(&self, _h: &()) -> io::Result<Vec<Extent>> {
            unimplemented!("execute() does not call extents")
        }

        fn read_at(&self, _h: &(), _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
            unimplemented!("execute() does not call read_at")
        }

        fn dedup(
            &self,
            _src: &(),
            _src_off: u64,
            _dst: &(),
            _dst_off: u64,
            _len: u64,
        ) -> io::Result<DedupOutcome> {
            *self.calls.lock().unwrap() += 1;
            Ok(self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("script exhausted"))
        }
    }

    #[test]
    fn execute_stops_when_kernel_reports_zero_progress() {
        // The first call is partial but block-aligned progress: the loop
        // must continue from the second chunk. The second call is zero
        // progress: the loop must stop, not retry (otherwise — a hang) and
        // not count it as extra progress.
        let be = ScriptedBackend::new(vec![
            DedupOutcome::Deduped(BS as u64),
            DedupOutcome::Deduped(0),
        ]);
        let p = Plan {
            src_off: 0,
            dst_off: 0,
            len: 3 * BS as u64,
        };

        let out = execute(&be, &(), &(), &p, BS, &no_stop()).unwrap();

        assert_eq!(out.deduped, BS as u64);
        assert!(!out.differs);
        assert!(!out.unsupported);
        // If `n == 0` did not stop the loop, the third call would run into
        // the exhausted script (a panic) instead of stopping cleanly on two
        // calls.
        assert_eq!(be.call_count(), 2);
    }

    /// A backend whose `dedup()` raises the `stop` it was passed — it
    /// emulates a SIGINT that arrived right during the kernel call, and
    /// always reports progress of exactly one block, so `execute` is forced
    /// to make several chunks to cover the whole plan.
    struct StopDuringCall<'a> {
        stop: &'a AtomicBool,
        calls: Mutex<u32>,
    }

    impl FsBackend for StopDuringCall<'_> {
        type Handle = ();

        fn open_ro(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() does not call open_ro")
        }

        fn open_rw(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() does not call open_rw")
        }

        fn file_id(&self, _h: &()) -> io::Result<FileId> {
            unimplemented!("execute() does not call file_id")
        }

        fn size(&self, _h: &()) -> io::Result<u64> {
            unimplemented!("execute() does not call size")
        }

        fn extents(&self, _h: &()) -> io::Result<Vec<Extent>> {
            unimplemented!("execute() does not call extents")
        }

        fn read_at(&self, _h: &(), _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
            unimplemented!("execute() does not call read_at")
        }

        fn dedup(
            &self,
            _src: &(),
            _src_off: u64,
            _dst: &(),
            _dst_off: u64,
            _len: u64,
        ) -> io::Result<DedupOutcome> {
            *self.calls.lock().unwrap() += 1;
            self.stop.store(true, Relaxed);
            Ok(DedupOutcome::Deduped(BS as u64))
        }
    }

    #[test]
    fn execute_checks_the_stop_flag_between_chunks() {
        // On a pair of multi-gigabyte duplicates one anchor yields a plan of
        // thousands of MAX_DEDUP_CHUNK chunks; without a check inside the
        // loop, Ctrl-C would wait until the whole plan was executed. Here
        // the plan is just 3 blocks, but `StopDuringCall` raises the flag
        // right during the first kernel call — just as a real SIGINT could
        // arrive in the middle of an ioctl — and there must be no second
        // call.
        let stop = AtomicBool::new(false);
        let be = StopDuringCall {
            stop: &stop,
            calls: Mutex::new(0),
        };
        let p = Plan {
            src_off: 0,
            dst_off: 0,
            len: 3 * BS as u64,
        };

        let out = execute(&be, &(), &(), &p, BS, &stop).unwrap();

        assert_eq!(out.deduped, BS as u64, "the first chunk still counts");
        assert!(!out.differs && !out.unsupported, "stopping is not an error");
        assert_eq!(
            *be.calls.lock().unwrap(),
            1,
            "the flag raised during the first call must prevent the second"
        );
    }

    #[test]
    fn planned_ranges_counts_each_byte_once() {
        let f = FileId { dev: 1, ino: 1 };
        let pr = PlannedRanges::new();
        assert_eq!(pr.add(f, 0, 1000), 1000);
        // A full repeat brings no new savings.
        assert_eq!(pr.add(f, 0, 1000), 0);
        // A partial overlap: only 500 bytes are new.
        assert_eq!(pr.add(f, 500, 1000), 500);
        // A disjoint range is counted in full.
        assert_eq!(pr.add(f, 5000, 100), 100);
    }

    #[test]
    fn planned_ranges_merges_adjacent_intervals() {
        let f = FileId { dev: 1, ino: 1 };
        let pr = PlannedRanges::new();
        pr.add(f, 0, 100);
        pr.add(f, 100, 100);
        // A range covering both merged intervals yields nothing new.
        assert_eq!(pr.add(f, 0, 200), 0);
    }

    #[test]
    fn planned_ranges_are_per_file() {
        let a = FileId { dev: 1, ino: 1 };
        let b = FileId { dev: 1, ino: 2 };
        let pr = PlannedRanges::new();
        assert_eq!(pr.add(a, 0, 1000), 1000);
        assert_eq!(pr.add(b, 0, 1000), 1000);
    }

    #[test]
    fn covers_reflects_recorded_ranges() {
        let f = FileId { dev: 1, ino: 1 };
        let pr = PlannedRanges::new();
        assert!(!pr.covers(f, 500), "nothing recorded yet");
        pr.add(f, 500, 1000);
        assert!(!pr.covers(f, 499), "before the start of the range");
        assert!(pr.covers(f, 500), "start of the range, inclusive");
        assert!(pr.covers(f, 1499), "end of the range, inclusive");
        assert!(!pr.covers(f, 1500), "end of the range, exclusive");
        assert!(!pr.covers(FileId { dev: 1, ino: 2 }, 500), "another file");
    }
}
