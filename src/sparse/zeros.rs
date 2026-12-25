//! Zero-run detection (plan Task 3): per-buffer scanning and the planner
//! that turns fragments into punchable runs. The planner never sees a
//! buffer boundary — only fragments — so the read-buffer size cannot shape
//! the results (plan review focus 1).

/// Finds the zero runs of one buffer, as `(absolute offset, len)`
/// fragments — `base` plus the positions inside `buf`. Scanning stops
/// skipping at every non-zero byte, memchr-style; the fragments of one
/// extent, scanned chunk by chunk, are what the planner consumes.
#[optimize(speed)]
pub fn scan_buf(buf: &[u8], base: u64) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut start: Option<usize> = None;
    for (i, &b) in buf.iter().enumerate() {
        if b == 0 {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            runs.push((base + s as u64, (i - s) as u64));
        }
    }
    if let Some(s) = start {
        runs.push((base + s as u64, (buf.len() - s) as u64));
    }
    runs
}

/// The run planner: it knows the filesystem block size and the smallest
/// zero run worth punching, and turns per-buffer fragments into the runs
/// to punch. Built once per file (the block size belongs to the file's
/// filesystem, the threshold to the configuration), never per buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Runs {
    block_size: u64,
    min_hole_size: u64,
}

impl Runs {
    /// `block_size` must be positive: it is the alignment unit. Expect a
    /// power of two — the probed filesystem block size, as fsdedup's
    /// probe guarantees; the alignment arithmetic is only well-defined
    /// where rounding an offset up stays in range, and a non-power-of-two
    /// block size makes that harder to reason about near `u64::MAX`.
    pub fn new(block_size: u64, min_hole_size: u64) -> Self {
        assert!(block_size > 0, "block size must be positive");
        Self {
            block_size,
            min_hole_size,
        }
    }

    /// Plans the punchable runs from per-buffer zero-run fragments:
    /// merge abutting fragments, trim each run to its block-aligned
    /// interior, drop what is below the threshold.
    ///
    /// The fragments must all come from ONE extent — never pass fragments
    /// spanning an extent gap. The merge treats a gap as if it were
    /// abutting zero and would punch over whatever occupies it. Call this
    /// once per extent, then batch the adjacent results at the file level.
    ///
    /// A `min_hole_size` of 0 (accepted by the config) means "any
    /// block-aligned interior is worth punching": the alignment is the
    /// effective floor, since a non-empty aligned interior is at least one
    /// block and sub-block edges are trimmed away. Runs are returned
    /// sorted, non-overlapping, block-aligned.
    pub fn planned_parts(&self, parts: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let bs = self.block_size;
        let mut parts = parts.to_vec();
        parts.sort_unstable_by_key(|&(off, len)| (off, len));

        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(parts.len());
        for &(off, len) in &parts {
            let end = off.saturating_add(len);
            match merged.last_mut() {
                // Abutting or overlapping fragments extend the current run.
                Some(last) if last.0.saturating_add(last.1) >= off => {
                    let last_end = last.0.saturating_add(last.1);
                    last.1 = last_end.max(end) - last.0;
                }
                _ => merged.push((off, len)),
            }
        }

        merged
            .into_iter()
            .filter_map(|(off, len)| {
                // The aligned interior: round the start up, the end down.
                let start = off.div_ceil(bs) * bs;
                let end = off.saturating_add(len) / bs * bs;
                let len = end.checked_sub(start)?;
                // An empty interior is not a run — under a threshold of 0
                // it must still not reach the puncher (a zero-length punch
                // would be an EINVAL).
                (len > 0 && len >= self.min_hole_size).then_some((start, len))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use proptest::prelude::*;

    /// Scans `buf` in fixed-size chunks, the way the reader will: one
    /// `scan_buf` per chunk, absolute fragments out.
    fn scan_split(buf: &[u8], chunk: usize) -> Vec<(u64, u64)> {
        let mut parts = Vec::new();
        for (i, c) in buf.chunks(chunk.max(1)).enumerate() {
            parts.extend(scan_buf(c, (i * chunk.max(1)) as u64));
        }
        parts
    }

    #[test]
    fn scan_buf_finds_runs_with_absolute_offsets() {
        let mut buf = vec![1u8; 16];
        buf[3..7].fill(0);
        assert_eq!(scan_buf(&buf, 1000), vec![(1003, 4)]);
    }

    #[test]
    fn scan_buf_handles_runs_at_both_ends() {
        let mut buf = vec![0u8; 16];
        buf[5] = 9;
        buf[10] = 9;
        assert_eq!(scan_buf(&buf, 0), vec![(0, 5), (6, 4), (11, 5)]);
    }

    #[test]
    fn scan_buf_of_an_empty_buffer_is_empty() {
        assert!(scan_buf(&[], 42).is_empty());
    }

    #[test]
    fn fragments_crossing_many_buffers_merge_into_one_run() {
        // 7 KiB: 700 zeros, 512 non-zeros, zeros to the end. Scanned in
        // 1 KiB chunks, the second run crosses 5 chunk boundaries and must
        // still come out as one run.
        let mut buf = vec![9u8; 7 * 1024];
        buf[..700].fill(0);
        buf[1212..].fill(0);
        let planner = Runs::new(1, 0);
        assert_eq!(
            planner.planned_parts(&scan_split(&buf, 1024)),
            vec![(0, 700), (1212, 7 * 1024 - 1212)]
        );
    }

    #[test]
    fn all_zero_file_is_one_run_reaching_both_ends() {
        let buf = vec![0u8; 3 * 4096];
        let planner = Runs::new(4096, 4096);
        assert_eq!(
            planner.planned_parts(&scan_split(&buf, 1024)),
            vec![(0, 3 * 4096)]
        );
    }

    #[test]
    fn no_zeros_no_runs() {
        let buf = vec![7u8; 4096];
        let planner = Runs::new(4096, 4096);
        assert!(planner.planned_parts(&scan_split(&buf, 512)).is_empty());
    }

    #[test]
    fn sub_threshold_runs_are_dropped() {
        let mut buf = vec![0u8; 4096];
        buf[1000] = 1; // two runs: 1000 and 3095 bytes, both below 4096
        let planner = Runs::new(1, 4096);
        assert!(planner.planned_parts(&scan_buf(&buf, 0)).is_empty());
        assert_eq!(
            Runs::new(1, 4096).planned_parts(&[(0, 4096)]),
            vec![(0, 4096)],
            "a run of exactly the threshold is kept"
        );
    }

    #[test]
    fn runs_are_trimmed_to_the_block_aligned_interior() {
        let planner = Runs::new(4096, 1);
        // 8193 zero bytes from offset 1: the aligned interior is
        // [4096, 8192) — one block.
        assert_eq!(planner.planned_parts(&[(1, 8193)]), vec![(4096, 4096)]);
        // A run shorter than one block, starting mid-block: nothing is
        // left after trimming.
        assert!(planner.planned_parts(&[(1, 4097)]).is_empty());
        // A sub-block run at a block edge: also nothing.
        assert!(planner.planned_parts(&[(0, 100)]).is_empty());
    }

    #[test]
    fn runs_at_start_and_end_survive_alignment() {
        // 16 KiB file: zeros [0, 8192), data, zeros [12288, 16384). The
        // start run keeps offset 0; the end run reaches EOF exactly.
        let mut buf = vec![0u8; 16384];
        buf[8192..12288].fill(255);
        let planner = Runs::new(4096, 4096);
        assert_eq!(
            planner.planned_parts(&scan_split(&buf, 4096)),
            vec![(0, 8192), (12288, 4096)]
        );
    }

    #[test]
    fn the_last_block_is_trimmed_even_at_an_unaligned_eof() {
        // EOF at 16385: the end run's aligned end is 16384.
        let planner = Runs::new(4096, 1);
        assert_eq!(
            planner.planned_parts(&[(12288, 16385 - 12288)]),
            vec![(12288, 4096)]
        );
    }

    #[test]
    fn a_zero_threshold_means_any_block_aligned_interior() {
        // Config accepts --min-hole-size 0; the effective floor is the
        // alignment itself: only whole-block interiors survive, so zero
        // cannot degrade into "punch unaligned bytes".
        let planner = Runs::new(4096, 0);
        assert_eq!(planner.planned_parts(&[(4096, 4096)]), vec![(4096, 4096)]);
        assert!(planner.planned_parts(&[(1, 4097)]).is_empty());
    }

    #[test]
    fn unsorted_fragments_are_sorted_and_merged() {
        let planner = Runs::new(1, 10);
        // (0,40) and (40,40) abut into one run; the gap at 80..100 and the
        // unsorted input must not confuse the merge.
        assert_eq!(
            planner.planned_parts(&[(100, 40), (40, 40), (0, 40)]),
            vec![(0, 80), (100, 40)]
        );
    }

    #[test]
    fn abutting_fragments_merge_gapped_ones_do_not() {
        let planner = Runs::new(1, 1);
        assert_eq!(
            planner.planned_parts(&[(0, 100), (100, 100)]),
            vec![(0, 200)]
        );
        assert_eq!(
            planner.planned_parts(&[(0, 100), (101, 100)]),
            vec![(0, 100), (101, 100)]
        );
    }

    fn arb_buffer() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        // ~60% zero bytes: enough runs to make the property bite, enough
        // non-zero bytes to separate them.
        proptest::collection::vec(
            (proptest::bool::weighted(0.6), proptest::num::u8::ANY),
            0..=8192,
        )
        .prop_map(|bytes| {
            bytes
                .into_iter()
                .map(|(zero, b)| if zero { 0 } else { b | 1 })
                .collect()
        })
    }

    proptest! {
        /// The determinism guarantee: the same bytes yield the same runs
        /// no matter how the reader chunked them — and every surviving run
        /// is block-aligned and meets the threshold.
        #[test]
        fn runs_do_not_depend_on_buffer_splits(
            buf in arb_buffer(),
            bounds in proptest::collection::vec(0usize..=8192, 0..=8),
            block_size in proptest::sample::select(vec![1u64, 512, 4096, 65536]),
            min_hole_size in proptest::sample::select(vec![0u64, 1, 4096, 1 << 20]),
        ) {
            let planner = Runs::new(block_size, min_hole_size);
            let whole = planner.planned_parts(&scan_buf(&buf, 0));

            let mut bounds = bounds;
            bounds.sort_unstable();
            bounds.dedup();
            bounds.retain(|&b| b <= buf.len());
            let mut parts = Vec::new();
            let mut start = 0usize;
            for b in bounds.into_iter().chain(std::iter::once(buf.len())) {
                if b > start {
                    parts.extend(scan_buf(&buf[start..b], start as u64));
                }
                start = b;
            }
            prop_assert_eq!(planner.planned_parts(&parts), whole.clone());

            for (off, len) in &whole {
                prop_assert_eq!(off % block_size, 0);
                prop_assert_eq!(len % block_size, 0);
                prop_assert!(*len >= min_hole_size);
            }
        }
    }
}
