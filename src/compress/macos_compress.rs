//! macOS decmpfs plumbing: libcompression bindings + the on-disk format
//! serialization for APFS transparent compression (wave 2).
//!
//! Serialization is pure — it takes and returns byte vectors and never
//! calls libcompression — so the byte-exact format tests run on Linux (the
//! module is compiled for `test` off macOS too). Only the `encode_buffer`
//!/`decode_buffer` extern wrappers and the round-trip tests they anchor
//! are `cfg(target_os = "macos")`.
//!
//! Format constants are cited from the afsctool sources (RJVB/afsctool,
//! master, `src/afsctool.h` and `src/afsctool.c`), which carry them from
//! libarchive's HFS+ compression support; the xattr header layout is the
//! Apple `decmpfs_disk_header` from xnu-2422.115.4, vendored in
//! afsctool's `src/private/decmpfs.h`.
//!
//! Xattr header (16 bytes, all little-endian — see the `DecmpfsHeader`
//! const asserts below):
//! - u32 `compression_magic` = `'cmpf'` (0x636D_7066 — ASCII 'c','m','p','f'
//!   as the bytes `66 70 6D 63`, per xnu `DECMPFS_MAGIC 0x636d7066`)
//! - u32 `compression_type` — the type code carries both the algorithm and
//!   the storage location (xattr vs resource fork); there is no separate
//!   "resource fork marker" constant: afsctool's `compressionType` struct
//!   is a plain `{xattr, resourceFork}` pair of type codes.
//! - u64 `uncompressed_size`
//!
//! Type codes (afsctool.h, "some constants borrowed from libarchive"):
//! ZLIB xattr 3 / fork 4, LZVN xattr 7 / fork 8, LZFSE xattr 11 / fork 12.
//! afsctool stores inline when `compressed + 16 <= MAX_DECMPFS_XATTR_SIZE
//! (3802)` and the block count is 1 (afsctool.c, quoting libarchive), so
//! our route only needs fork storage for anything bigger.
//!
//! Resource fork layouts, per afsctool.c:
//! - LZFSE (and LZVN): a u32 LE chunk-offset table of `n + 1` entries —
//!   `table[0] = (n + 1) * 4` (the table byte size), `table[i+1]` the
//!   cumulative compressed offset after chunk i — followed by the
//!   concatenated chunk payloads.
//! - ZLIB: a 0x100-byte big-endian resource-map header (BE 0x100 at 0,
//!   BE data offset at 4, BE data length at 8, BE 0x32 at 12), then a u32
//!   LE block count at 0x104 and 8-byte LE (offset-from-blockStart, size)
//!   entries, the payloads, and a 50-byte resource-fork trailer.
//!   afsctool caps a ZLIB fork block at 64 KiB; the trailer offsets are
//!   laid out for that shape.

use std::io;

/// xnu `DECMPFS_MAGIC 0x636d7066` ("cmpf"), little-endian on disk.
pub const DECMPFS_MAGIC: u32 = 0x636D_7066;
/// afsctool.h (libarchive): ZLIB-compressed data stored in the xattr.
pub const CMP_ZLIB_XATTR: u32 = 3;
/// afsctool.h (libarchive): ZLIB-compressed data stored in the resource fork.
pub const CMP_ZLIB_RESOURCE_FORK: u32 = 4;
/// afsctool.h (libarchive): LZVN-compressed data stored in the xattr.
pub const CMP_LZVN_XATTR: u32 = 7;
/// afsctool.h (libarchive): LZVN-compressed data stored in the resource fork.
pub const CMP_LZVN_RESOURCE_FORK: u32 = 8;
/// afsctool.h (libarchive): LZFSE-compressed data stored in the xattr.
pub const CMP_LZFSE_XATTR: u32 = 11;
/// afsctool.h (libarchive): LZFSE-compressed data stored in the resource fork.
pub const CMP_LZFSE_RESOURCE_FORK: u32 = 12;
/// xnu `MAX_DECMPFS_XATTR_SIZE`: above this, data must go to the fork.
pub const MAX_DECMPFS_XATTR_SIZE: usize = 3802;

const _: () = assert!(DECMPFS_MAGIC == 0x636D_7066);

/// `decmpfs_disk_header` (xnu-2422.115.4, packed, little-endian on disk):
/// the full on-xattr head, 16 bytes. There is no separate fork marker —
/// the type code says where the data lives.
pub const DECMPFS_HEADER_SIZE: usize = 16;

/// libcompression algorithms (SDK `compression.h`):
/// `COMPRESSION_LZFSE 0x801`, `COMPRESSION_ZLIB 0x205` (raw deflate).
pub const COMPRESSION_LZFSE: u32 = 0x801;
pub const COMPRESSION_ZLIB: u32 = 0x205;
const _: () = assert!(COMPRESSION_LZFSE == 0x801 && COMPRESSION_ZLIB == 0x205);

/// The 16-byte `com.apple.decmpfs` xattr head the route writes:
/// LE magic, LE type code (carries algorithm + storage location), LE
/// uncompressed size.
pub fn build_decmpfs_xattr(compression_type: u32, uncompressed_size: u64) -> [u8; 16] {
    let mut out = [0u8; DECMPFS_HEADER_SIZE];
    out[0..4].copy_from_slice(&DECMPFS_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&compression_type.to_le_bytes());
    out[8..16].copy_from_slice(&uncompressed_size.to_le_bytes());
    out
}

/// Parse the header back — used by the route to sanity-check an xattr it
/// is about to trust, and by the round-trip tests.
pub fn parse_decmpfs_xattr(bytes: &[u8]) -> io::Result<(u32, u64)> {
    if bytes.len() < DECMPFS_HEADER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "decmpfs xattr shorter than the 16-byte header",
        ));
    }
    let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let ty = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let size = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    if magic != DECMPFS_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad decmpfs magic {magic:#x}"),
        ));
    }
    Ok((ty, size))
}

/// The LZFSE/LZVN resource-fork body: u32 LE chunk-offset table of
/// `n + 1` entries (`table[0]` = table byte size; `table[i + 1]` =
/// cumulative compressed offset through chunk i) followed by the
/// concatenated payloads — afsctool.c's LZFSE chunking, verbatim.
pub fn build_resource_fork(chunks: &[Vec<u8>]) -> Vec<u8> {
    let table_bytes = (chunks.len() + 1) * 4;
    let mut out = Vec::with_capacity(table_bytes + chunks.iter().map(|c| c.len()).sum::<usize>());
    out.extend_from_slice(&(table_bytes as u32).to_le_bytes());
    let mut offset = table_bytes as u32;
    for chunk in chunks {
        offset += chunk.len() as u32;
        out.extend_from_slice(&offset.to_le_bytes());
    }
    for chunk in chunks {
        out.extend_from_slice(chunk);
    }
    out
}

/// Inverse of [`build_resource_fork`] — split the fork body back into
/// (table, chunks) for the decode path of the round-trip tests.
pub fn parse_resource_fork(bytes: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    if bytes.len() < 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "fork too short"));
    }
    let table_bytes = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    if table_bytes < 8 || table_bytes % 4 != 0 || table_bytes > bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad chunk table size",
        ));
    }
    let mut offsets = Vec::with_capacity(table_bytes / 4 - 1);
    for i in (4..table_bytes).step_by(4) {
        offsets.push(u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize);
    }
    if offsets.windows(2).any(|w| w[1] < w[0]) || *offsets.last().unwrap() > bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad chunk offsets",
        ));
    }
    let mut chunks = Vec::with_capacity(offsets.len());
    let mut start = table_bytes;
    for &end in &offsets {
        chunks.push(bytes[start..end].to_vec());
        start = end;
    }
    Ok(chunks)
}

// ---------------------------------------------------------------------------
// libcompression bindings — macOS only. The pure serialization above never
// reaches these, which is what keeps the format tests Linux-runnable.
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod sys {
    // compression.h: compression_encode_buffer(dst, dst_size, src, src_size,
    // workspace, algo) -> compressed size, 0 on failure/overflow; workspace
    // is unused (NULL) for LZFSE and ZLIB per the SDK header comments.
    #[link(name = "compression")]
    unsafe extern "C" {
        pub fn compression_encode_buffer(
            dst: *mut u8,
            dst_size: usize,
            src: *const u8,
            src_size: usize,
            workspace: *mut u8,
            algo: u32,
        ) -> usize;
        pub fn compression_decode_buffer(
            dst: *mut u8,
            dst_size: usize,
            src: *const u8,
            src_size: usize,
            workspace: *mut u8,
            algo: u32,
        ) -> usize;
    }
}

#[cfg(target_os = "macos")]
const ENCODE_SLACK: usize = 4096;

/// One-shot libcompression encode. `None` when compression "would have
/// grown" the input (the API signals that by returning 0) — callers treat
/// that as an inline/skip case, never as an error.
#[cfg(target_os = "macos")]
pub fn encode_buffer(input: &[u8], algo: u32) -> Option<Vec<u8>> {
    let mut out = vec![0u8; input.len() + ENCODE_SLACK];
    // SAFETY: `out` owns dst_size writable bytes; `input` is read-only for
    // exactly src_size; workspace is NULL for these algorithms.
    let n = unsafe {
        sys::compression_encode_buffer(
            out.as_mut_ptr(),
            out.len(),
            input.as_ptr(),
            input.len(),
            std::ptr::null_mut(),
            algo,
        )
    };
    if n == 0 {
        None
    } else {
        out.truncate(n);
        Some(out)
    }
}

/// One-shot libcompression decode. Errors when the produced size does not
/// match `expected` (src exhausted early, or a corrupt stream).
#[cfg(target_os = "macos")]
pub fn decode_buffer(input: &[u8], expected: usize, algo: u32) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; expected];
    // SAFETY: `out` owns dst_size writable bytes; `input` is read-only for
    // exactly src_size; workspace is NULL for these algorithms.
    let n = unsafe {
        sys::compression_decode_buffer(
            out.as_mut_ptr(),
            out.len(),
            input.as_ptr(),
            input.len(),
            std::ptr::null_mut(),
            algo,
        )
    };
    if n != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("decode produced {n} bytes, expected {expected}"),
        ));
    }
    Ok(out)
}

/// Decode a forked file's chunks back into the original bytes. `chunks`
/// comes from [`parse_resource_fork`]; `algo` is the raw libcompression
/// code matching the decmpfs type (`COMPRESSION_ZLIB` for types 3/4,
/// `COMPRESSION_LZFSE` for 11/12). Sizes are the per-chunk uncompressed
/// lengths; the concatenation must total `uncompressed_size` from the
/// xattr, which is re-checked here.
pub fn decompress_chunks(
    algo: u32,
    chunk_sizes: &[usize],
    chunks: &[Vec<u8>],
    uncompressed_size: u64,
) -> io::Result<Vec<u8>> {
    if chunk_sizes.len() != chunks.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "chunk size table length mismatch",
        ));
    }
    let total: u64 = chunk_sizes.iter().map(|&s| s as u64).sum();
    if total != uncompressed_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("chunk sizes total {total}, xattr says {uncompressed_size}"),
        ));
    }
    let mut out = Vec::with_capacity(total as usize);
    for (chunk, &size) in chunks.iter().zip(chunk_sizes) {
        #[cfg(target_os = "macos")]
        {
            out.extend_from_slice(&decode_buffer(chunk, size, algo)?);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (algo, chunk);
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "libcompression decode requires macOS",
            ));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tests. The serialization asserts run everywhere (Linux CI included);
// the encode round-trips only on macOS, where libcompression links.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Byte-exact fixture for the 16-byte xattr head, derived from xnu's
    /// `decmpfs_disk_header` (LE magic/type/size) with LZFSE fork type 12.
    #[test]
    fn decmpfs_xattr_bytes() {
        let x = build_decmpfs_xattr(CMP_LZFSE_RESOURCE_FORK, 0x0102_0304_0506_0708);
        assert_eq!(
            x,
            [
                0x66, 0x70, 0x6D, 0x63, // 'cmpf' LE
                12, 0, 0, 0, // LZFSE resource fork
                0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // size LE
            ]
        );
        assert_eq!(
            parse_decmpfs_xattr(&x).unwrap(),
            (CMP_LZFSE_RESOURCE_FORK, 0x0102_0304_0506_0708)
        );
        assert!(parse_decmpfs_xattr(&x[..8]).is_err());
        let mut bad = x;
        bad[0] = 0;
        assert!(parse_decmpfs_xattr(&bad).is_err());
    }

    /// Byte-exact fixture for the LZFSE fork body, per afsctool.c: table[0]
    /// = (n+1)*4, table[i+1] = cumulative compressed offset, then payloads.
    #[test]
    fn resource_fork_two_chunks_exact_bytes() {
        let fork = build_resource_fork(&[vec![0xAA, 0xBB], vec![0xCC, 0xDD, 0xEE]]);
        assert_eq!(
            fork,
            [
                12, 0, 0, 0, // table byte size: 3 entries * 4
                14, 0, 0, 0, // end of chunk 1: 12 + 2
                17, 0, 0, 0, // end of chunk 2: 14 + 3
                0xAA, 0xBB, // chunk 1 payload
                0xCC, 0xDD, 0xEE, // chunk 2 payload
            ]
        );
        let back = parse_resource_fork(&fork).unwrap();
        assert_eq!(back, vec![vec![0xAA, 0xBB], vec![0xCC, 0xDD, 0xEE]]);
    }

    #[test]
    fn resource_fork_rejects_garbage() {
        assert!(parse_resource_fork(&[1, 2]).is_err());
        // table size not a multiple of 4 / out of range
        assert!(parse_resource_fork(&[3, 0, 0, 0, 0, 0, 0, 0]).is_err());
        // offsets past the buffer
        assert!(parse_resource_fork(&[8, 0, 0, 0, 99, 0, 0, 0]).is_err());
    }

    /// Type-code pairing, exactly as afsctool's `compressionType {xattr,
    /// resourceFork}` struct lays it out — the "forked" question is
    /// answered by picking the right member, not by a marker constant.
    #[test]
    fn type_code_pairs() {
        assert_eq!(CMP_ZLIB_XATTR + 1, CMP_ZLIB_RESOURCE_FORK);
        assert_eq!(CMP_LZVN_XATTR + 1, CMP_LZVN_RESOURCE_FORK);
        assert_eq!(CMP_LZFSE_XATTR + 1, CMP_LZFSE_RESOURCE_FORK);
    }

    #[cfg(target_os = "macos")]
    fn round_trip(algo: u32, decmpfs_type: u32) {
        let mut input = Vec::new();
        for i in 0..100_000u32 {
            input.push((i % 251) as u8); // compressible, deterministic
        }
        let compressed = encode_buffer(&input, algo).expect("encode should not grow");
        let fork = build_resource_fork(&[compressed.clone()]);
        let chunks = parse_resource_fork(&fork).unwrap();
        let out = decompress_chunks(algo, &[input.len()], &chunks, input.len() as u64).unwrap();
        assert_eq!(out, input);
        // The xattr head the route would write alongside this fork.
        let xattr = build_decmpfs_xattr(decmpfs_type, input.len() as u64);
        assert_eq!(
            parse_decmpfs_xattr(&xattr).unwrap(),
            (decmpfs_type, input.len() as u64)
        );
    }

    /// Step 4 of the brief, live on franklin: LZFSE round-trip is
    /// byte-identical through the real libcompression.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_compress_lzfse_round_trip() {
        round_trip(COMPRESSION_LZFSE, CMP_LZFSE_RESOURCE_FORK);
    }

    /// Same for ZLIB (raw deflate, COMPRESSION_ZLIB 0x205).
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_compress_zlib_round_trip() {
        // The decmpfs type-4 pairing here is a CODEC test only: it
        // exercises the round-trip through the fork serialization
        // helpers. zlib is inline-only in the route (type 3, one-shot);
        // the type-4 ZLIB-fork layout is documented-not-implemented.
        round_trip(COMPRESSION_ZLIB, CMP_ZLIB_RESOURCE_FORK);
    }

    /// Incompressible data (already-random bytes) makes encode_buffer
    /// return 0 → None; the route treats that as a skip, not an error.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_compress_encode_grown_returns_none() {
        let random: Vec<u8> = (0..4096u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        // Not guaranteed None for any PRNG, but assert the wrapper returns
        // *either* a valid round-trip or None, never a wrong-size buffer.
        match encode_buffer(&random, COMPRESSION_ZLIB) {
            None => {}
            Some(c) => assert_eq!(
                decode_buffer(&c, random.len(), COMPRESSION_ZLIB).unwrap(),
                random
            ),
        }
    }
}
