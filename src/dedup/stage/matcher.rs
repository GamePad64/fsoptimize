use std::io;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::core::fs::cursor::{BackwardCursor, ForwardCursor};
use crate::core::fs::{FsBackend, read_exact_at};
use crate::dedup::types::{Location, Match};

/// Portion size for the byte-by-byte comparison. Reading one byte at a time
/// would be catastrophically slow; reading everything at once wastes memory.
const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct MatchParams {
    pub block_size: u32,
    /// Shorter matches are dropped: the gain does not pay for the fragmentation.
    pub min_match: u64,
}

/// Length of the common prefix of two equal-length slices.
///
/// The kernel is wide (32 bytes per iteration). `multiversion` compiles the
/// function in two versions and picks one at runtime: on AVX2 machines
/// `u8x32` fits into a single 256-bit `vpcmpeqb`, elsewhere into two
/// 128-bit compares; either way the binary stays portable.
#[multiversion::multiversion(targets("x86_64+avx+avx2", "aarch64+neon"))]
pub fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 32 <= n {
        let x = wide::u8x32::from_array(a[i..i + 32].try_into().unwrap());
        let y = wide::u8x32::from_array(b[i..i + 32].try_into().unwrap());
        let mask = x.simd_eq(y).to_bitmask();
        if mask != 0xFFFF_FFFF {
            // Bit N of the mask corresponds to byte N of the window: the
            // matching prefix length within the window is the number of
            // consecutive set bits from the least significant, i.e.
            // trailing_ones (the first clear bit is the first mismatch).
            return i + mask.trailing_ones() as usize;
        }
        i += 32;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

/// Length of the common suffix of two equal-length slices.
#[multiversion::multiversion(targets("x86_64+avx+avx2", "aarch64+neon"))]
pub fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 32 <= n {
        let s = n - i - 32;
        let x = wide::u8x32::from_array(a[s..s + 32].try_into().unwrap());
        let y = wide::u8x32::from_array(b[s..s + 32].try_into().unwrap());
        let mask = x.simd_eq(y).to_bitmask();
        if mask != 0xFFFF_FFFF {
            // The window is read from the end of the slice, so byte N of the
            // window is byte (N-31) from the end: the common suffix length
            // is the number of set bits before the first clear one, i.e.
            // leading_ones.
            return i + mask.leading_ones() as usize;
        }
        i += 32;
    }
    while i < n && a[n - 1 - i] == b[n - 1 - i] {
        i += 1;
    }
    i
}

/// Extends a match of anchor blocks to the maximal matching region.
///
/// Returns `None` if the anchor blocks actually differ (the hash collided)
/// or if the resulting region is shorter than `min_match`.
///
/// `stop` is checked on every iteration of both extension loops: on a pair
/// of multi-gigabyte duplicates one anchor can yield a whole-file match, and
/// without this check an interrupt would wait until the extension ran into
/// a file boundary. Stopping on `stop` is not an error: the extension just
/// halts where it was and returns what it already found (or `None` if that
/// is less than `min_match`) rather than signaling a failure.
#[allow(clippy::too_many_arguments)]
pub fn extend_match<B: FsBackend>(
    backend: &B,
    src_h: &B::Handle,
    src: &Location,
    src_size: u64,
    dst_h: &B::Handle,
    dst: &Location,
    dst_size: u64,
    params: &MatchParams,
    stop: &AtomicBool,
) -> io::Result<Option<Match>> {
    let bs = params.block_size as u64;
    if src.offset + bs > src_size || dst.offset + bs > dst_size {
        return Ok(None);
    }

    // Step 1: make sure the anchor blocks are really identical. Matching
    // hashes do not guarantee that, and all the arithmetic below relies on
    // equality.
    let mut ba = vec![0u8; bs as usize];
    let mut bb = vec![0u8; bs as usize];
    read_exact_at(backend, src_h, &mut ba, src.offset)?;
    read_exact_at(backend, dst_h, &mut bb, dst.offset)?;
    if ba != bb {
        return Ok(None);
    }

    // The right and left extensions go in opposite directions — each side
    // gets its own directional cursor: the forward one moves ahead in
    // windows and prefetches the next, the backward one moves back in
    // windows. Direct preads in the loops became one syscall per 512 KiB
    // window.
    let mut fwd_src = ForwardCursor::new(backend, src_h);
    let mut fwd_dst = ForwardCursor::new(backend, dst_h);
    let mut bwd_src = BackwardCursor::new(backend, src_h);
    let mut bwd_dst = BackwardCursor::new(backend, dst_h);

    // Step 2: to the right, until the first mismatch, the EOF of either
    // file, or the stop signal.
    let mut right = 0u64;
    loop {
        if stop.load(Relaxed) {
            break;
        }
        let pa = src.offset + bs + right;
        let pb = dst.offset + bs + right;
        let avail = (src_size - pa).min(dst_size - pb).min(CHUNK as u64);
        if avail == 0 {
            break;
        }
        let n = avail as usize;
        let mut ca = vec![0u8; n];
        let mut cb = vec![0u8; n];
        fwd_src.read_exact_at(&mut ca, pa)?;
        fwd_dst.read_exact_at(&mut cb, pb)?;
        let eq = common_prefix(&ca, &cb);
        right += eq as u64;
        if eq < n {
            break;
        }
    }

    // Step 3: to the left, until the first mismatch, the start of either
    // file, or the stop signal.
    let mut left = 0u64;
    loop {
        if stop.load(Relaxed) {
            break;
        }
        let avail = (src.offset - left).min(dst.offset - left).min(CHUNK as u64);
        if avail == 0 {
            break;
        }
        let n = avail as usize;
        let mut ca = vec![0u8; n];
        let mut cb = vec![0u8; n];
        bwd_src.read_exact_before(&mut ca, src.offset - left)?;
        bwd_dst.read_exact_before(&mut cb, dst.offset - left)?;
        let eq = common_suffix(&ca, &cb);
        left += eq as u64;
        if eq < n {
            break;
        }
    }

    let start_src = src.offset - left;
    let start_dst = dst.offset - left;
    let mut len = left + bs + right;

    // Within one file the ranges must not overlap: the kernel would reject
    // such a FIDEDUPERANGE with EINVAL. Trim to the junction.
    if src.file.id == dst.file.id {
        let lo = start_src.min(start_dst);
        let hi = start_src.max(start_dst);
        if lo + len > hi {
            len = hi - lo;
        }
    }

    // The clamp within one file can degrade the region to zero length (the
    // anchors match): the "never return an empty Match" invariant must hold
    // on its own, not just because `min_match` is greater than 0.
    if len == 0 {
        return Ok(None);
    }

    if len < params.min_match {
        return Ok(None);
    }

    Ok(Some(Match {
        src: Location {
            file: src.file.clone(),
            offset: start_src,
        },
        dst: Location {
            file: dst.file.clone(),
            offset: start_dst,
        },
        len,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::FsBackend;
    use crate::core::fs::fake::FakeBackend;
    use crate::dedup::types::{FileId, FileRef, Location};

    const BS: u32 = 4096;

    fn params(min_match: u64) -> MatchParams {
        MatchParams {
            block_size: BS,
            min_match,
        }
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    struct Env {
        be: FakeBackend,
        a: FileRef,
        b: FileRef,
    }

    fn env(da: Vec<u8>, db: Vec<u8>) -> Env {
        let be = FakeBackend::new();
        let ia = FileId { dev: 1, ino: 1 };
        let ib = FileId { dev: 1, ino: 2 };
        be.add_file("/a", da, ia);
        be.add_file("/b", db, ib);
        Env {
            be,
            a: FileRef::new(ia, "/a"),
            b: FileRef::new(ib, "/b"),
        }
    }

    fn run(e: &Env, off_a: u64, off_b: u64, min_match: u64) -> Option<crate::dedup::types::Match> {
        let ha = e.be.open_ro(e.a.path.as_ref()).unwrap();
        let hb = e.be.open_ro(e.b.path.as_ref()).unwrap();
        let sa = e.be.size(&ha).unwrap();
        let sb = e.be.size(&hb).unwrap();
        extend_match(
            &e.be,
            &ha,
            &Location {
                file: e.a.clone(),
                offset: off_a,
            },
            sa,
            &hb,
            &Location {
                file: e.b.clone(),
                offset: off_b,
            },
            sb,
            &params(min_match),
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn common_prefix_and_suffix_are_correct() {
        assert_eq!(common_prefix(b"abcd", b"abxd"), 2);
        assert_eq!(common_prefix(b"abcd", b"abcd"), 4);
        assert_eq!(common_prefix(b"", b""), 0);
        assert_eq!(common_suffix(b"abcd", b"xxcd"), 2);
        assert_eq!(common_suffix(b"abcd", b"abcd"), 4);
        assert_eq!(common_suffix(b"abcd", b"abcx"), 0);
    }

    #[test]
    fn identical_files_match_entirely() {
        let data = pattern(1, 16 * BS as usize);
        let e = env(data.clone(), data.clone());
        let m = run(&e, 8 * BS as u64, 8 * BS as u64, BS as u64).expect("match");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.dst.offset, 0);
        assert_eq!(m.len, data.len() as u64);
    }

    #[test]
    fn extension_stops_at_differing_bytes() {
        let mut da = pattern(1, 16 * BS as usize);
        let mut db = da.clone();
        // Corrupt a byte before the anchor and one after.
        da[3 * BS as usize] ^= 0xFF;
        db[13 * BS as usize] ^= 0xFF;
        let e = env(da, db);
        let m = run(&e, 8 * BS as u64, 8 * BS as u64, BS as u64).expect("match");
        assert_eq!(m.src.offset, 3 * BS as u64 + 1);
        assert_eq!(m.src.offset + m.len, 13 * BS as u64);
    }

    #[test]
    fn hash_collision_is_caught_by_byte_comparison() {
        // The anchor blocks differ — the extension must return None, not
        // rely on the hashes having matched.
        let da = pattern(1, 4 * BS as usize);
        let db = pattern(2, 4 * BS as usize);
        let e = env(da, db);
        assert!(run(&e, 0, 0, BS as u64).is_none());
    }

    #[test]
    fn match_shorter_than_min_match_is_rejected() {
        let mut da = pattern(1, 8 * BS as usize);
        let db = da.clone();
        // Leave exactly two blocks around the anchor matching.
        da[3 * BS as usize] ^= 0xFF;
        da[6 * BS as usize] ^= 0xFF;
        let e = env(da, db);
        assert!(run(&e, 4 * BS as u64, 4 * BS as u64, 64 * 1024).is_none());
        assert!(run(&e, 4 * BS as u64, 4 * BS as u64, BS as u64).is_some());
    }

    #[test]
    fn anchor_at_file_start_extends_right_only() {
        let data = pattern(7, 4 * BS as usize);
        let e = env(data.clone(), data);
        let m = run(&e, 0, 0, BS as u64).expect("match");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.len, 4 * BS as u64);
    }

    #[test]
    fn extension_spans_multiple_chunks() {
        // The file is larger than 2*CHUNK: both sides of the extension must
        // go through the loop more than once, otherwise cursor advancement
        // inside the loop (`+ right` / `- left`) is never exercised.
        let data = pattern(1, 3 * CHUNK);
        let e = env(data.clone(), data.clone());
        let anchor = (data.len() / 2) as u64;
        let m = run(&e, anchor, anchor, BS as u64).expect("match");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.len, data.len() as u64);
    }

    #[test]
    fn files_of_different_length_stop_at_the_shorter_eof() {
        let long = pattern(3, 16 * BS as usize);
        let short = long[..6 * BS as usize].to_vec();
        let e = env(long, short);
        let m = run(&e, 2 * BS as u64, 2 * BS as u64, BS as u64).expect("match");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.len, 6 * BS as u64);
    }

    #[test]
    fn ranges_within_one_file_never_overlap() {
        // The same block repeated 8 times: naive extension would produce
        // overlapping ranges, which the kernel rejects with EINVAL.
        let block = pattern(11, BS as usize);
        let data: Vec<u8> = std::iter::repeat_n(block, 8).flatten().collect();

        let be = FakeBackend::new();
        let id = FileId { dev: 1, ino: 1 };
        be.add_file("/a", data, id);
        let f = FileRef::new(id, "/a");
        let h = be.open_ro(f.path.as_ref()).unwrap();
        let size = be.size(&h).unwrap();

        let m = extend_match(
            &be,
            &h,
            &Location {
                file: f.clone(),
                offset: 0,
            },
            size,
            &h,
            &Location {
                file: f.clone(),
                offset: BS as u64,
            },
            size,
            &params(BS as u64),
            &AtomicBool::new(false),
        )
        .unwrap()
        .expect("match");

        let (lo, hi) = if m.src.offset < m.dst.offset {
            (m.src.offset, m.dst.offset)
        } else {
            (m.dst.offset, m.src.offset)
        };
        assert!(lo + m.len <= hi, "ranges overlap: {m:?}");
    }

    #[test]
    fn stop_flag_prevents_extension_beyond_the_anchor_block() {
        // Without the stop the extension would find the whole file, exactly
        // as in `identical_files_match_entirely` below. With the flag raised
        // in advance (emulating a SIGINT that arrived before the extension),
        // both loops must stop on the very first iteration — the extension
        // must not go beyond the already-validated anchor block.
        let data = pattern(1, 16 * BS as usize);
        let e = env(data.clone(), data);
        let ha = e.be.open_ro(e.a.path.as_ref()).unwrap();
        let hb = e.be.open_ro(e.b.path.as_ref()).unwrap();
        let sa = e.be.size(&ha).unwrap();
        let sb = e.be.size(&hb).unwrap();
        let stop = AtomicBool::new(true);

        let m = extend_match(
            &e.be,
            &ha,
            &Location {
                file: e.a.clone(),
                offset: 8 * BS as u64,
            },
            sa,
            &hb,
            &Location {
                file: e.b.clone(),
                offset: 8 * BS as u64,
            },
            sb,
            &params(BS as u64),
            &stop,
        )
        .unwrap()
        .expect("the anchor block on its own still matches");

        assert_eq!(
            m.len, BS as u64,
            "the extension continued despite the raised stop"
        );
    }
}

#[cfg(test)]
mod props {
    use super::*;
    use crate::core::fs::FsBackend;
    use crate::core::fs::fake::FakeBackend;
    use crate::dedup::types::{FileId, FileRef, Location};
    use proptest::prelude::*;

    const BS: u32 = 64;

    proptest! {
        #[test]
        fn extension_is_maximal(
            head_a in prop::collection::vec(any::<u8>(), 0..256),
            head_b in prop::collection::vec(any::<u8>(), 0..256),
            common in prop::collection::vec(any::<u8>(), 64..512),
            tail_a in prop::collection::vec(any::<u8>(), 0..256),
            tail_b in prop::collection::vec(any::<u8>(), 0..256),
        ) {
            // Align the heads to a block boundary so the anchor is
            // block-aligned in both files — just as the hashing stage does.
            let pad = |mut v: Vec<u8>| {
                while !v.len().is_multiple_of(BS as usize) { v.push(0xAA); }
                v
            };
            let head_a = pad(head_a);
            let head_b = pad(head_b);

            let mut da = head_a.clone(); da.extend_from_slice(&common); da.extend_from_slice(&tail_a);
            let mut db = head_b.clone(); db.extend_from_slice(&common); db.extend_from_slice(&tail_b);

            let be = FakeBackend::new();
            let ia = FileId { dev: 1, ino: 1 };
            let ib = FileId { dev: 1, ino: 2 };
            be.add_file("/a", da.clone(), ia);
            be.add_file("/b", db.clone(), ib);
            let fa = FileRef::new(ia, "/a");
            let fb = FileRef::new(ib, "/b");
            let ha = be.open_ro(fa.path.as_ref()).unwrap();
            let hb = be.open_ro(fb.path.as_ref()).unwrap();

            let res = extend_match(
                &be,
                &ha, &Location { file: fa, offset: head_a.len() as u64 }, da.len() as u64,
                &hb, &Location { file: fb, offset: head_b.len() as u64 }, db.len() as u64,
                &MatchParams { block_size: BS, min_match: BS as u64 },
                &AtomicBool::new(false),
            ).unwrap();

            let m = res.expect("the common block is longer than BS, a match must be found");
            let (s, d, l) = (m.src.offset as usize, m.dst.offset as usize, m.len as usize);

            // The found range really matches...
            prop_assert_eq!(&da[s..s + l], &db[d..d + l]);
            // ...and cannot be extended left or right.
            if s > 0 && d > 0 {
                prop_assert_ne!(da[s - 1], db[d - 1]);
            }
            if s + l < da.len() && d + l < db.len() {
                prop_assert_ne!(da[s + l], db[d + l]);
            }
        }
    }
}
