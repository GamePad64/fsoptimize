use std::io;

use xxhash_rust::xxh3::xxh3_64;

use crate::core::fs::cursor::ForwardCursor;
use crate::core::fs::{Extent, FsBackend};
use crate::dedup::types::{Anchor, FileRef, Location};

#[derive(Debug, Clone, Copy)]
pub struct HashParams {
    pub block_size: u32,
    /// `hash & anchor_mask == 0` — the block goes into the index.
    pub anchor_mask: u64,
}

/// Reads dedup-suitable extents in blocks and returns the blocks that
/// passed the content filter.
///
/// `size` is the actual file size. It is needed separately because an extent
/// on btrfs may claim a length past EOF, and reading from there is not allowed.
pub fn anchors<B: FsBackend>(
    backend: &B,
    h: &B::Handle,
    file: &FileRef,
    extents: &[Extent],
    size: u64,
    params: &HashParams,
) -> io::Result<Vec<Anchor>> {
    let bs = params.block_size as u64;
    let mut buf = vec![0u8; bs as usize];
    let mut out = Vec::new();

    // The cursor reads in windows and prefetches the next one along the
    // way — one syscall per WINDOW bytes instead of one per block.
    let mut cur = ForwardCursor::new(backend, h);

    for ex in extents {
        if !ex.flags.is_dedupable() {
            continue;
        }
        // Blocks are cut from the start of the file, not the start of the
        // extent; otherwise identical content in different files would land
        // on different boundaries.
        let start = ex.logical.next_multiple_of(bs);
        let end = ex.logical.saturating_add(ex.len).min(size);

        let mut off = start;
        while off + bs <= end {
            cur.read_exact_at(&mut buf, off)?;
            let hash = xxh3_64(&buf);
            if hash & params.anchor_mask == 0 {
                out.push(Anchor {
                    hash,
                    loc: Location {
                        file: file.clone(),
                        offset: off,
                    },
                    phys: ex.physical.saturating_add(off - ex.logical),
                });
            }
            off += bs;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::fake::FakeBackend;
    use crate::core::fs::{
        Extent, ExtentFlags, FIEMAP_EXTENT_DATA_INLINE, FIEMAP_EXTENT_LAST,
        FIEMAP_EXTENT_UNWRITTEN, FsBackend,
    };
    use crate::dedup::types::{FileId, FileRef};

    const BS: u32 = 4096;

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    fn setup(data: Vec<u8>) -> (FakeBackend, FileRef) {
        let be = FakeBackend::new();
        let id = FileId { dev: 1, ino: 1 };
        be.add_file("/a", data, id);
        (be, FileRef::new(id, "/a"))
    }

    fn run(be: &FakeBackend, file: &FileRef, mask: u64) -> Vec<crate::dedup::types::Anchor> {
        let h = be.open_ro(file.path.as_ref()).unwrap();
        let exts = be.extents(&h).unwrap();
        let size = be.size(&h).unwrap();
        anchors(
            be,
            &h,
            file,
            &exts,
            size,
            &HashParams {
                block_size: BS,
                anchor_mask: mask,
            },
        )
        .unwrap()
    }

    #[test]
    fn mask_zero_indexes_every_block() {
        let (be, file) = setup(pattern(0, 8 * BS as usize));
        let got = run(&be, &file, 0);
        assert_eq!(got.len(), 8);
        let offsets: Vec<u64> = got.iter().map(|a| a.loc.offset).collect();
        assert_eq!(offsets, (0..8).map(|i| i * BS as u64).collect::<Vec<_>>());
    }

    #[test]
    fn every_returned_anchor_passes_the_filter() {
        let (be, file) = setup(pattern(3, 512 * BS as usize));
        let got = run(&be, &file, 31);
        assert!(
            !got.is_empty(),
            "with 512 blocks at 1/32 there must be anchors"
        );
        for a in &got {
            assert_eq!(a.hash & 31, 0);
        }
    }

    #[test]
    fn identical_content_yields_identical_anchor_sets() {
        // The key property of the content filter: anchor selection is
        // consistent across files. In file B the same data sits shifted by
        // 2 blocks, and the anchors must be found at the same positions
        // within the content.
        let payload = pattern(9, 64 * BS as usize);

        let be = FakeBackend::new();
        let ida = FileId { dev: 1, ino: 1 };
        let idb = FileId { dev: 1, ino: 2 };
        be.add_file("/a", payload.clone(), ida);
        let mut shifted = pattern(200, 2 * BS as usize);
        shifted.extend_from_slice(&payload);
        be.add_file("/b", shifted, idb);

        let fa = FileRef::new(ida, "/a");
        let fb = FileRef::new(idb, "/b");
        let aa = run(&be, &fa, 31);
        let ab = run(&be, &fb, 31);

        let ha: Vec<u64> = aa.iter().map(|a| a.hash).collect();
        let hb: Vec<u64> = ab.iter().map(|a| a.hash).collect();
        for h in &ha {
            assert!(hb.contains(h), "anchor {h:#x} from A not found in B");
        }
    }

    #[test]
    fn unwritten_and_inline_extents_are_skipped() {
        let (be, file) = setup(pattern(1, 8 * BS as usize));
        be.set_extents(
            "/a",
            vec![
                Extent {
                    logical: 0,
                    physical: 1 << 20,
                    len: 4 * BS as u64,
                    flags: ExtentFlags(FIEMAP_EXTENT_UNWRITTEN),
                },
                Extent {
                    logical: 4 * BS as u64,
                    physical: 1 << 21,
                    len: 2 * BS as u64,
                    flags: ExtentFlags(FIEMAP_EXTENT_DATA_INLINE),
                },
                Extent {
                    logical: 6 * BS as u64,
                    physical: 1 << 22,
                    len: 2 * BS as u64,
                    flags: ExtentFlags(FIEMAP_EXTENT_LAST),
                },
            ],
        );
        let got = run(&be, &file, 0);
        assert_eq!(
            got.len(),
            2,
            "only the two blocks of the last extent should remain"
        );
        assert_eq!(got[0].loc.offset, 6 * BS as u64);
        assert_eq!(got[1].loc.offset, 7 * BS as u64);
    }

    #[test]
    fn partial_tail_block_is_not_hashed() {
        let (be, file) = setup(pattern(2, 2 * BS as usize + 100));
        let got = run(&be, &file, 0);
        assert_eq!(got.len(), 2, "a 100-byte tail does not form a block");
    }

    #[test]
    fn extent_running_past_eof_is_clamped() {
        let (be, file) = setup(pattern(4, 2 * BS as usize));
        // The extent claims 8 blocks; the file has 2. This happens on btrfs.
        be.set_extents(
            "/a",
            vec![Extent {
                logical: 0,
                physical: 1 << 20,
                len: 8 * BS as u64,
                flags: ExtentFlags(FIEMAP_EXTENT_LAST),
            }],
        );
        let got = run(&be, &file, 0);
        assert_eq!(got.len(), 2, "must not hash past the end of the file");
    }

    #[test]
    fn physical_address_tracks_offset_within_extent() {
        let (be, file) = setup(pattern(5, 4 * BS as usize));
        be.set_extents(
            "/a",
            vec![Extent {
                logical: 0,
                physical: 4096 * 1000,
                len: 4 * BS as u64,
                flags: ExtentFlags(FIEMAP_EXTENT_LAST),
            }],
        );
        let got = run(&be, &file, 0);
        assert_eq!(got[0].phys, 4096 * 1000);
        assert_eq!(got[2].phys, 4096 * 1000 + 2 * BS as u64);
    }

    #[test]
    fn blocks_are_cut_from_file_start_not_extent_start() {
        // The extent does not start on a block boundary (logical offset
        // 1000, not a multiple of 4096). If blocks were cut from the start
        // of the extent rather than the start of the file, the first anchor
        // would land at offset 1000. The correct behavior is to round up to
        // the nearest block boundary from the start of the file, i.e. 4096.
        let (be, file) = setup(pattern(6, 8 * BS as usize));
        be.set_extents(
            "/a",
            vec![Extent {
                logical: 1000,
                physical: 1 << 20,
                len: 8 * BS as u64 - 1000,
                flags: ExtentFlags(FIEMAP_EXTENT_LAST),
            }],
        );
        let got = run(&be, &file, 0);
        assert!(!got.is_empty());
        for a in &got {
            assert_eq!(
                a.loc.offset % BS as u64,
                0,
                "anchor offset must be a multiple of block_size"
            );
        }
        assert_eq!(
            got[0].loc.offset, 4096,
            "the first block must start on a block boundary from the file start"
        );
    }
}
