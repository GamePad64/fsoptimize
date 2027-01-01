//! The per-file decision: rewrite, or leave alone. Pure logic over an
//! extent map — no syscalls, fully unit-tested (spec sections 2.5, 2.6, 3).
//!
//! Hard links: the walk collapses hard-link groups to one inode, so the
//! decision — and whichever route executes it — is per inode. Both routes
//! sever the grouping: the btrfs defrag rewrites extents in place (the
//! inode keeps its other names only while the kernel CoWs, which it does
//! not for defrag), and the copy-swap rename gives the file a brand-new
//! inode. The other names keep the old, still-shared inode: same content,
//! one less alias. The report counts files (inodes visited), not names.
// Platform arms and Linux-only routes are kept pub as the module API surface;
// the Windows build does not construct them.

use crate::core::fs::{
    Extent, FIEMAP_EXTENT_DATA_COMPRESSED, FIEMAP_EXTENT_DATA_INLINE, FIEMAP_EXTENT_DELALLOC,
    FIEMAP_EXTENT_ENCODED, FIEMAP_EXTENT_SHARED, FIEMAP_EXTENT_UNKNOWN, FIEMAP_EXTENT_UNWRITTEN,
};

/// What should happen to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The kernel rewrite should be applied (the backends' job). Note the
    /// name: a rewrite is REQUESTED here — whether bytes actually
    /// compress is only visible afterwards in the allocated delta. A
    /// no-algo plain defrag can legitimately rewrite without shrinking,
    /// so the report must keep "rewritten" (this decision) and
    /// "compressed" (verified by the delta) nameable and distinct.
    Rewrite,
    /// Every data extent already carries the filesystem's compressed
    /// marker. Skipped unconditionally in v1, regardless of the requested
    /// algorithm (spec section 2.5 as amended: converting an
    /// already-compressed file to a different algorithm is out of scope).
    Already,
    /// The file has shared extents and the run was told `--skip-shared`:
    /// rewriting would privatize `shared_bytes` of shared data (spec
    /// section 2.6).
    SkipShared {
        /// Total shared extent length in the PRE state.
        shared_bytes: u64,
    },
    /// The decompress pass (`--algo none`) found the filesystem's
    /// compressed marker: the stored representation should be rewritten
    /// plain. The mirror of [`Decision::Rewrite`] — same routes, inverse
    /// goal.
    Decompress,
}

/// Extents that carry no data block of their own: inline tails live in
/// metadata, unwritten and delalloc ranges have no stored representation
/// yet. They neither block the compressed verdict nor carry its flag.
fn carries_no_data(e: &Extent) -> bool {
    const NO_DATA: u32 = FIEMAP_EXTENT_DATA_INLINE
        | FIEMAP_EXTENT_UNWRITTEN
        | FIEMAP_EXTENT_UNKNOWN
        | FIEMAP_EXTENT_DELALLOC;
    e.flags.0 & NO_DATA != 0
}

/// The compressed marker: btrfs (the only per-file-algorithm filesystem in
/// v1) sets `FIEMAP_EXTENT_ENCODED` on its compressed extents (verified
/// live in Task 2; `filefrag` prints them as "encoded"); the dedicated
/// 2014-extension bit `FIEMAP_EXTENT_DATA_COMPRESSED` is honored for
/// filesystems that set it.
fn is_compressed(e: &Extent) -> bool {
    e.flags.contains(FIEMAP_EXTENT_ENCODED) || e.flags.contains(FIEMAP_EXTENT_DATA_COMPRESSED)
}

/// Sum of extent lengths shared with other files: the sharing a rewrite
/// breaks (spec section 2.6). Counted from the PRE state, whichever way
/// the decision falls — the report needs it either way.
pub fn shared_bytes(extents: &[Extent]) -> u64 {
    extents
        .iter()
        .filter(|e| e.flags.contains(FIEMAP_EXTENT_SHARED))
        .map(|e| e.len)
        .sum()
}

/// The `(offset, len)` ranges of extents that carry data: the rewrite
/// input of the copy-swap route. Holes stay holes because they are simply
/// not in the list; data-less extents (inline tails) are excluded with
/// them — the swap cannot rewrite what has no data block.
pub fn data_ranges(extents: &[Extent]) -> Vec<(u64, u64)> {
    extents
        .iter()
        .filter(|e| !carries_no_data(e))
        .map(|e| (e.logical, e.len))
        .collect()
}

/// The spec section 3 route order for one file: idempotency first (an
/// already-compressed file is skipped regardless of the algorithm — spec
/// section 2.5 as amended), then the shared-extent policy, then the
/// rewrite.
///
/// `algo_set` reports whether `--algo` was given. In v1 the verdict does
/// not read it: the skip is unconditional and conversion is out of scope
/// (spec section 2.5 as amended). The parameter stays in the signature for
/// decision-layer stability; what actually branches on the algorithm is
/// the orchestrator (it rejects `--algo` on filesystems without a per-file
/// knob) and the backends (they read `FileCtx.algo` to build the ioctl or
/// pick the ranges).
pub fn plan(extents: &[Extent], algo_set: bool, skip_shared: bool) -> Decision {
    let _ = algo_set;
    if extents
        .iter()
        .all(|e| carries_no_data(e) || is_compressed(e))
    {
        return Decision::Already;
    }
    let shared = shared_bytes(extents);
    if skip_shared && shared > 0 {
        return Decision::SkipShared {
            shared_bytes: shared,
        };
    }
    Decision::Rewrite
}

/// The decompress pass's decision (`--algo none`): the mirror of
/// [`plan`]. `compressed_marker` answers whether the PRE state carries
/// the filesystem's compressed marker (any data extent ENCODED or
/// DATA_COMPRESSED — the same predicate compress uses for Already). With
/// the marker the file wants the plain rewrite ([`Decision::Decompress`],
/// after the shared-extent policy); without it there is nothing to undo
/// ([`Decision::Already`]). `skip_shared` applies identically: the
/// decompress rewrite is a rewrite, it privatizes shared data the same
/// way.
pub fn plan_decompress(extents: &[Extent], skip_shared: bool) -> Decision {
    let compressed = extents.iter().copied().any(|e| is_compressed(&e));
    if !compressed {
        return Decision::Already;
    }
    let shared = shared_bytes(extents);
    if skip_shared && shared > 0 {
        return Decision::SkipShared {
            shared_bytes: shared,
        };
    }
    Decision::Decompress
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENCODED: u32 = FIEMAP_EXTENT_ENCODED;
    const COMPRESSED_BIT: u32 = FIEMAP_EXTENT_DATA_COMPRESSED;
    const SHARED: u32 = FIEMAP_EXTENT_SHARED;
    const INLINE: u32 = FIEMAP_EXTENT_DATA_INLINE;
    const UNWRITTEN: u32 = FIEMAP_EXTENT_UNWRITTEN;
    use crate::core::fs::FIEMAP_EXTENT_LAST;

    const LAST: u32 = FIEMAP_EXTENT_LAST;

    fn ext(len: u64, flags: u32) -> Extent {
        Extent {
            logical: 0,
            physical: 1 << 20,
            len,
            flags: ExtentFlags(flags),
        }
    }

    use crate::core::fs::ExtentFlags;

    /// The brief's table: extent map in, decision out.
    #[test]
    fn decompress_decision_mirrors_compress() {
        // Marker present -> decompress wanted.
        assert_eq!(
            plan_decompress(&[ext(4096, ENCODED | LAST)], true),
            Decision::Decompress
        );
        // Dedicated bit also counts as the marker.
        assert_eq!(
            plan_decompress(&[ext(4096, COMPRESSED_BIT | LAST)], true),
            Decision::Decompress
        );
        // No marker anywhere -> nothing to do.
        assert_eq!(plan_decompress(&[ext(4096, LAST)], true), Decision::Already);
        // Mixed: any compressed extent means there is something to undo.
        assert_eq!(
            plan_decompress(&[ext(4096, COMPRESSED_BIT), ext(4096, LAST)], true),
            Decision::Decompress
        );
        // Shared extents + --skip-shared: skip, with the total.
        assert_eq!(
            plan_decompress(&[ext(4096, ENCODED | SHARED), ext(8192, LAST)], true),
            Decision::SkipShared { shared_bytes: 4096 }
        );
        // Shared extents without --skip-shared: proceed.
        assert_eq!(
            plan_decompress(&[ext(4096, ENCODED | SHARED), ext(8192, LAST)], false),
            Decision::Decompress
        );
        // Inline tails carry no data: covered, not a decompress reason.
        assert_eq!(
            plan_decompress(&[ext(4096, INLINE), ext(4096, LAST)], true),
            Decision::Already
        );
    }

    #[test]
    fn table_of_extent_maps() {
        let cases: &[(&str, Vec<Extent>, bool, Decision)] = &[
            // All extents carry the live btrfs marker.
            (
                "all encoded",
                vec![ext(4096, ENCODED), ext(4096, ENCODED | LAST)],
                false,
                Decision::Already,
            ),
            // ... or the never-merged dedicated bit (future filesystems).
            (
                "all data-compressed",
                vec![ext(4096, COMPRESSED_BIT | LAST)],
                false,
                Decision::Already,
            ),
            // One plain extent among compressed ones: something to do.
            (
                "mixed",
                vec![ext(4096, ENCODED), ext(4096, LAST)],
                false,
                Decision::Rewrite,
            ),
            // Shared extents + --skip-shared: skip, with the total.
            (
                "shared and skip",
                vec![ext(4096, SHARED), ext(8192, LAST)],
                true,
                Decision::SkipShared { shared_bytes: 4096 },
            ),
            // Shared extents without --skip-shared: proceed and report.
            (
                "shared and proceed",
                vec![ext(4096, SHARED), ext(8192, LAST)],
                false,
                Decision::Rewrite,
            ),
            // Inline tails carry no data block: they are covered already,
            // not a rewrite reason.
            (
                "inline extent is already covered",
                vec![ext(4096, INLINE | LAST)],
                false,
                Decision::Already,
            ),
            // Same for unwritten ranges.
            (
                "unwritten extent is already covered",
                vec![ext(1 << 20, UNWRITTEN | LAST)],
                false,
                Decision::Already,
            ),
            // An empty (or fully data-less) map has nothing to rewrite.
            ("no extents", vec![], false, Decision::Already),
            // The plain file the tool exists for.
            (
                "plain file",
                vec![ext(1 << 20, LAST)],
                false,
                Decision::Rewrite,
            ),
        ];
        for (name, extents, skip_shared, want) in cases {
            assert_eq!(plan(extents, true, *skip_shared), *want, "case {name}");
        }
    }

    #[test]
    fn shared_bytes_counts_only_shared_extents() {
        let exts = vec![ext(4096, SHARED), ext(8192, 0), ext(1024, SHARED | LAST)];
        assert_eq!(shared_bytes(&exts), 5120);
        assert_eq!(shared_bytes(&[]), 0);
    }

    #[test]
    fn data_ranges_keep_data_and_drop_holes_and_tails() {
        let exts = vec![
            ext(4096, 0),
            ext(1 << 20, FIEMAP_EXTENT_UNWRITTEN),
            ext(8192, FIEMAP_EXTENT_DATA_INLINE | LAST),
            ext(2048, FIEMAP_EXTENT_ENCODED | FIEMAP_EXTENT_LAST),
        ];
        // The logical offsets in `ext` are all 0, so only the lengths are
        // distinguishable here.
        assert_eq!(data_ranges(&exts), vec![(0, 4096), (0, 2048)]);
        assert_eq!(data_ranges(&[]), vec![]);
    }

    #[test]
    fn the_verdict_does_not_depend_on_algo_set() {
        let plain = vec![ext(4096, LAST)];
        assert_eq!(plan(&plain, false, false), Decision::Rewrite);
        assert_eq!(plan(&plain, true, false), Decision::Rewrite);
        let encoded = vec![ext(4096, ENCODED)];
        assert_eq!(plan(&encoded, false, false), Decision::Already);
        assert_eq!(plan(&encoded, true, false), Decision::Already);
    }
}
