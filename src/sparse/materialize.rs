//! The sparse phase's inverse: materialize punched holes back into real
//! allocated space (un-sparse). Linux does it with one
//! `fallocate(mode=0)` over the whole file — the kernel allocates every
//! hole and unwritten range, content (zeros) unchanged. The dry run's
//! number comes from [`required_bytes`]: the sum of the hole lengths in
//! the extent map — the allocation the real run would request.
//!
//! Windows and macOS punch with set-only mechanisms (`FSCTL_SET_SPARSE`,
//! `F_PUNCHHOLE`) that cannot be undone in place: their route is a plain
//! rewrite (a fresh file with every byte written materializes), layered
//! on the existing copy-swap mechanics of the compress phase.
//!
//! The ENOSPC contract: a hole sum larger than the free space fails the
//! file with the original untouched — `fallocate` reserves before it
//! writes, so a failed call leaves the file exactly as it was. The walk
//! continues with a per-file error, like the punch phase's failures.

use std::io;

use crate::core::fs::Extent;

/// The bytes a materialize run would allocate on this file: the total
/// length of its holes. Holes are the extents that are neither data
/// ranges (no FIEMAP data flags) nor unwritten; the walk reports them as
/// logical gaps — this function takes the sorted extent list and sums
/// the gaps between data extents (plus any leading gap before the first
/// extent). Pure: unit-tested everywhere.
pub fn required_bytes(size: u64, extents: &[Extent]) -> u64 {
    // The holes are the logical gaps: before the first extent, between
    // adjacent extents, and after the last one up to the file size.
    let mut holes = 0u64;
    let mut cursor = 0u64;
    for e in extents {
        if e.logical > cursor {
            holes += e.logical - cursor;
        }
        cursor = cursor.max(e.logical.saturating_add(e.len));
    }
    if size > cursor {
        holes += size - cursor;
    }
    holes
}

/// The Linux materialize: one `fallocate(fd, 0, 0, len)` — mode 0
/// allocates every hole and converts unwritten extents to written,
/// leaving the file's bytes (zeros in the holes) untouched. ENOSPC
/// propagates: the reservation failed, the file is unchanged.
#[cfg(target_os = "linux")]
pub fn materialize_range(file: &std::fs::File, len: u64) -> io::Result<()> {
    use rustix::fs::{FallocateFlags, fallocate};
    fallocate(file, FallocateFlags::empty(), 0, len).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::{Extent, ExtentFlags, FIEMAP_EXTENT_LAST};

    fn ext(logical: u64, len: u64, flags: u32) -> Extent {
        Extent {
            logical,
            physical: 1 << 20,
            len,
            flags: ExtentFlags(flags),
        }
    }

    #[test]
    fn fully_dense_file_needs_nothing() {
        let map = vec![ext(0, 4096, FIEMAP_EXTENT_LAST)];
        assert_eq!(required_bytes(4096, &map), 0);
    }

    #[test]
    fn one_middle_hole_sums_its_length() {
        // data [0,4K), hole [4K,16K), data [16K,20K): 12K of hole.
        let map = vec![ext(0, 4096, 0), ext(16 * 1024, 4096, FIEMAP_EXTENT_LAST)];
        assert_eq!(required_bytes(20 * 1024, &map), 12 * 1024);
    }

    #[test]
    fn leading_and_trailing_holes_count() {
        // hole [0,8K), data [8K,12K), hole beyond to size 20K.
        let map = vec![ext(8 * 1024, 4096, FIEMAP_EXTENT_LAST)];
        assert_eq!(required_bytes(20 * 1024, &map), 16 * 1024);
    }

    #[test]
    fn empty_map_is_one_big_hole() {
        assert_eq!(required_bytes(1 << 20, &[]), 1 << 20);
    }
}
