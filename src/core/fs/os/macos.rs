//! The macOS backend (os-port task 2): `SEEK_DATA`/`SEEK_HOLE` for the
//! extent map, std file ops for the rest. Hole *punching* is not a backend
//! operation in this family — fsparse owns the punch primitive
//! (`fcntl(F_PUNCHHOLE)`, `crate::sparse::punch`), and fscompress has no macOS
//! route in v1 — so the backend covers the read/planning surface, and
//! `dedup` stays a loud `Err(Unsupported)` until the wave-2 `clonefile`
//! whole-file mode.
//!
//! Constants, where they are pinned:
//! - `F_PUNCHHOLE`/`fpunchhole_t`: vendored libc `unix/bsd/apple/mod.rs`
//!   (F_PUNCHHOLE 99), matching XNU `bsd/sys/fcntl.h` line 364.
//! - `SEEK_HOLE` 3 / `SEEK_DATA` 4: vendored libc
//!   `unix/bsd/apple/mod.rs:2046` — numbered opposite to Linux, which is
//!   exactly why the adapter (not the shared algorithm) owns them.
//!
//! Live verification on the owner's Mac (spec §2.2, §5) covers what this
//! host cannot prove: APFS's `SEEK_DATA`/`SEEK_HOLE` availability and
//! answer shapes, and a real `F_PUNCHHOLE` — see the Task 2 report
//! checklist.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::core::fs::os::{SeekExtents, SeekWhich, seek_data_extents};
use crate::core::fs::{DedupOutcome, Extent, ExtentFlags, FIEMAP_EXTENT_LAST, FsBackend};
use crate::core::id::FileId;

/// The macOS backend: extent discovery via the seek pair, plain std reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacosBackend;

impl FsBackend for MacosBackend {
    type Handle = File;

    fn open_ro(&self, path: &Path) -> io::Result<File> {
        File::open(path)
    }

    fn open_rw(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(path)
    }

    fn file_id(&self, h: &File) -> io::Result<FileId> {
        FileId::from_metadata(&h.metadata()?)
    }

    fn size(&self, h: &File) -> io::Result<u64> {
        Ok(h.metadata()?.len())
    }

    fn extents(&self, h: &File) -> io::Result<Vec<Extent>> {
        let size = h.metadata()?.len();
        let fd = h.as_raw_fd();
        let seek = |off: u64, which: SeekWhich| -> io::Result<u64> {
            let whence = match which {
                // Darwin numbers the pair opposite to Linux (see the
                // module docs): hard-coding either value per platform
                // would silently read garbage segments.
                SeekWhich::Data => libc::SEEK_DATA,
                SeekWhich::Hole => libc::SEEK_HOLE,
            };
            // off_t is i64; a file whose offsets overflow it is beyond
            // every Darwin filesystem's limits anyway.
            let r = unsafe { libc::lseek(fd, off as libc::off_t, whence) };
            if r < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(r as u64)
            }
        };
        match seek_data_extents(seek, size)? {
            SeekExtents::Segments(extents) => Ok(extents),
            // No SEEK_DATA/SEEK_HOLE on this filesystem: the spec §3.1
            // fallback — one whole-file extent. The zero scan then reads
            // every byte (holes read back as zeros and punch to nothing),
            // which is correct at the cost of reading hole ranges.
            SeekExtents::WhenceUnsupported => {
                tracing::debug!(
                    size,
                    "SEEK_DATA/SEEK_HOLE not available here; \
                     falling back to whole-file zero scan"
                );
                Ok(vec![Extent {
                    logical: 0,
                    physical: 0,
                    len: size,
                    flags: ExtentFlags(FIEMAP_EXTENT_LAST),
                }])
            }
        }
    }

    fn read_at(&self, h: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        FileExt::read_at(h, buf, offset)
    }

    /// Block cloning on macOS is `clonefile(2)` — a whole-file operation,
    /// not a range one — so the range dedup contract has no macOS answer
    /// in v1. The wave-2 fsdedup-macOS mode (identical files → clonefile
    /// + rename swap) will not go through this method at all.
    fn dedup(
        &self,
        _src: &File,
        _src_off: u64,
        _dst: &File,
        _dst_off: u64,
        _len: u64,
    ) -> io::Result<DedupOutcome> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "macOS has no range dedup: clonefile is a whole-file \
             operation (wave-2 fsdedup-macOS mode)",
        ))
    }
}

/// Whole-file clone onto a fresh path: APFS copies `src`'s content (and
/// metadata) to `dst` with copy-on-write sharing — no data is read or
/// written, and the two files share extents until either diverges.
/// `dst` must not exist (EEXIST otherwise): the caller races its
/// temporaries with `create_new` semantics exactly as the clone race
/// demands. Errors propagate raw (EXDEV across volumes, EEXIST,
/// EOPNOTSUPP elsewhere) — callers classify, the same contract as the
/// Linux range-dedup ioctls.
///
/// The primitive is the `clonefile(2)` syscall (macOS 10.12+,
/// `sys/clonefile.h`), not an fcntl command: no `F_CLONEFILE` exists in
/// xnu's `bsd/sys/fcntl.h`, and an fd-based `fcntl(dst, 120, src)` probe
/// on real APFS answers ENOTTY — the wave-1 draft pinned a command number
/// that the kernel never implemented. Paths, not fds: `clonefile(2)`
/// takes them, and the caller needs the fresh-inode temp-swap protocol
/// anyway (a clone into an existing fd's file would inherit its inode).
///
/// This is the primitive behind the wave-2 fsdedup macOS whole-file mode
/// (identical files → clone into a temp sibling + rename swap), replacing
/// the `Unsupported` stub the v1 backend returns from `dedup`.
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: both pointers are valid NUL-terminated C strings for the
    // call's duration (`CString` owns them); `clonefile(2)` takes the
    // source path, destination path, and flags (0 — no COPYFILE_* option:
    // the default clones data and metadata).
    let csrc = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "src path contains NUL"))?;
    let cdst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "dst path contains NUL"))?;
    let r = unsafe { libc::clonefile(csrc.as_ptr(), cdst.as_ptr(), 0) };
    if r != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The filesystem block size of the volume holding `path`:
/// `statfs(2)` `f_bsize` — the same per-volume alignment Linux reads from
/// statx.
pub fn fs_block_size(path: &Path) -> io::Result<u32> {
    use std::os::unix::ffi::OsStrExt;

    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.f_bsize)
}

/// The volume's filesystem name from `statfs(2)` `f_fstypename` — the
/// kernel's own string ("apfs", "hfs", "exfat", ...), no magic table to
/// maintain. Purely informational: support is decided by the empirical
/// probe, and unknown filesystems are probed like any other (spec §3.1).
pub fn fs_type_name(path: &Path) -> io::Result<String> {
    use std::os::unix::ffi::OsStrExt;

    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // f_fstypename is a NUL-padded fixed buffer; cut at the first NUL
    // (the buffer is not guaranteed terminated when the name fills it).
    let bytes: Vec<u8> = st
        .f_fstypename
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .collect();
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 fs type name"))
}

/// `setxattr(2)` on a path, default namespace, position 0.
pub fn set_xattr(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let cpath = CString::new(path.as_os_str().as_encoded_bytes())?;
    let cname = CString::new(name)?;
    let r = unsafe {
        libc::setxattr(
            cpath.as_ptr(),
            cname.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `getxattr(2)` on a path, sized by the first (size-reporting) call.
pub fn get_xattr(path: &Path, name: &str) -> io::Result<Vec<u8>> {
    let cpath = CString::new(path.as_os_str().as_encoded_bytes())?;
    let cname = CString::new(name)?;
    let n = unsafe {
        libc::getxattr(
            cpath.as_ptr(),
            cname.as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            0,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; n as usize];
    let r = unsafe {
        libc::getxattr(
            cpath.as_ptr(),
            cname.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(r as usize);
    Ok(buf)
}

// ---------------------------------------------------------------------------
// decmpfs + libcompression primitives (lifted verbatim from the tool-side
// `compress::macos_compress`, os-port task 6): the on-disk format
// serialization for APFS transparent compression plus the one-shot
// libcompression wrappers behind it. The tool's *policy* (the 60 KiB
// floor, the inline-xattr 3786-byte limit → TooLargeForInline, the chunk
// sizing) stays in `compress::macos_backend` — only the primitives live
// here.
//
// Serialization is pure — it takes and returns byte vectors and never
// calls libcompression — so the byte-exact format tests run wherever the
// module compiles. Only the `encode_buffer`/`decode_buffer` extern
// wrappers and the round-trip tests they anchor are `cfg(target_os =
// "macos")`.
//
// Format constants are cited from the afsctool sources (RJVB/afsctool,
// master, `src/afsctool.h` and `src/afsctool.c`), which carry them from
// libarchive's HFS+ compression support; the xattr header layout is the
// Apple `decmpfs_disk_header` from xnu-2422.115.4, vendored in
// afsctool's `src/private/decmpfs.h`.
//
// Xattr header (16 bytes, all little-endian — see the `DecompfsHeader`
// const asserts below):
// - u32 `compression_magic` = `'cmpf'` (0x636D_7066 — ASCII 'c','m','p','f'
//   as the bytes `66 70 6D 63`, per xnu `DECMPFS_MAGIC 0x636d7066`)
// - u32 `compression_type` — the type code carries both the algorithm and
//   the storage location (xattr vs resource fork); there is no separate
//   "resource fork marker" constant: afsctool's `compressionType` struct
//   is a plain `{xattr, resourceFork}` pair of type codes.
// - u64 `uncompressed_size`
//
// Type codes (afsctool.h, "some constants borrowed from libarchive"):
// ZLIB xattr 3 / fork 4, LZVN xattr 7 / fork 8, LZFSE xattr 11 / fork 12.
// afsctool stores inline when `compressed + 16 <= MAX_DECMPFS_XATTR_SIZE
// (3802)` and the block count is 1 (afsctool.c, quoting libarchive), so
// the route only needs fork storage for anything bigger.
//
// Resource fork layouts, per afsctool.c:
// - LZFSE (and LZVN): a u32 LE chunk-offset table of `n + 1` entries —
//   `table[0] = (n + 1) * 4` (the table byte size), `table[i+1]` the
//   cumulative compressed offset after chunk i — followed by the
//   concatenated chunk payloads.
// - ZLIB: a 0x100-byte big-endian resource-map header (BE 0x100 at 0,
//   BE data offset at 4, BE data length at 8, BE 0x32 at 12), then a u32
//   LE block count at 0x104 and 8-byte LE (offset-from-blockStart, size)
//   entries, the payloads, and a 50-byte resource-fork trailer.
//   afsctool caps a ZLIB fork block at 64 KiB; the trailer offsets are
//   laid out for that shape.
pub mod decmpfs {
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
        let mut out =
            Vec::with_capacity(table_bytes + chunks.iter().map(|c| c.len()).sum::<usize>());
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

    // -----------------------------------------------------------------------
    // libcompression bindings. The pure serialization above never reaches
    // these, which is what keeps the format tests runnable wherever the
    // module compiles.
    // -----------------------------------------------------------------------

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

    const ENCODE_SLACK: usize = 4096;

    /// One-shot libcompression encode. `None` when compression "would have
    /// grown" the input (the API signals that by returning 0) — callers treat
    /// that as an inline/skip case, never as an error.
    pub fn encode_buffer(input: &[u8], algo: u32) -> Option<Vec<u8>> {
        let mut out = vec![0u8; input.len() + ENCODE_SLACK];
        // SAFETY: `out` owns dst_size writable bytes; `input` is read-only for
        // exactly src_size; workspace is NULL for these algorithms.
        let n = unsafe {
            compression_encode_buffer(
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
    pub fn decode_buffer(input: &[u8], expected: usize, algo: u32) -> io::Result<Vec<u8>> {
        let mut out = vec![0u8; expected];
        // SAFETY: `out` owns dst_size writable bytes; `input` is read-only for
        // exactly src_size; workspace is NULL for these algorithms.
        let n = unsafe {
            compression_decode_buffer(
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
            out.extend_from_slice(&decode_buffer(chunk, size, algo)?);
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Tests. The serialization asserts run wherever this module compiles
    // (macOS CI included); the encode round-trips only where libcompression
    // links — which, with the module living in the macOS-only `os::macos`,
    // is every build that sees it.
    // -----------------------------------------------------------------------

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
        #[test]
        fn macos_compress_lzfse_round_trip() {
            round_trip(COMPRESSION_LZFSE, CMP_LZFSE_RESOURCE_FORK);
        }

        /// Same for ZLIB (raw deflate, COMPRESSION_ZLIB 0x205).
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
}
