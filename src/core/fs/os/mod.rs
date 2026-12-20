//! The per-OS backends: one submodule per target platform, cfg-selected
//! (os-port spec §2.1). The portable code names [`PlatformBackend`] when it
//! needs "the backend of whatever we are running on" — the cfg lives here,
//! once, not in every consumer.
//!
//! macOS carries the fsparse backend (task 2): `SEEK_DATA`/`SEEK_HOLE`
//! extents, and — in the tool's punch primitive — `fcntl(F_PUNCHHOLE)`;
//! its dedup stays `Err(Unsupported)` until the wave-2 `clonefile` mode.
//! Windows carries the fsparse backend (task 3): retrieval-pointer
//! extents and the sparse-file punch pair (`FSCTL_SET_SPARSE` +
//! `FSCTL_SET_ZERO_DATA`, composed in the tool's punch primitive); its
//! dedup waits for task 4's ReFS block cloning. Nothing pretends to work
//! where it does not.
//!
//! [`seek_data_extents`] and [`retrieval_extents`] live here rather than
//! in their platform modules because both are shared algorithms — pure
//! over a closure, so their decision logic is unit-tested on every
//! platform while only the adapter knows the platform's whence numbers
//! and ioctl buffers.
// crate-level API surface: items here serve other platform routes,
// alternate frontends, or tests that the single fsoptimize binary does not
// construct in its own build. Kept pub deliberately (family convention: the
// module tree is the public contract).
#![allow(dead_code)]

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

/// The backend of the running platform.
#[cfg(target_os = "linux")]
pub use linux::LinuxBackend as PlatformBackend;
#[cfg(target_os = "macos")]
pub use macos::MacosBackend as PlatformBackend;
#[cfg(target_os = "windows")]
pub use windows::WindowsBackend as PlatformBackend;

/// The filesystem block size of the volume holding `path` — the per-volume
/// alignment every tool aligns its requests to. Linux reads it from statx;
/// the stub platforms answer `Err(Unsupported)` until their backends land.
#[cfg(target_os = "linux")]
pub use linux::ffi::fs_block_size;
#[cfg(target_os = "macos")]
pub use macos::fs_block_size;
#[cfg(target_os = "windows")]
pub use windows::fs_block_size;

use std::io;

use super::{Extent, ExtentFlags, FIEMAP_EXTENT_ENCODED, FIEMAP_EXTENT_LAST};

/// Which member of the `SEEK_DATA`/`SEEK_HOLE` lseek pair to probe.
///
/// The raw whence numbers are the platform's business — Darwin numbers the
/// pair opposite to Linux (`SEEK_HOLE` 3, `SEEK_DATA` 4; Linux the other
/// way round, `unix/bsd/apple/mod.rs` vs `include/uapi/linux/unistd.h` in
/// the vendored libc) — so this enum keeps that detail out of the shared
/// algorithm below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekWhich {
    Data,
    Hole,
}

/// `ENXIO`, the seek pair's "nothing at or beyond this offset" answer: 6 in
/// the errno tables of both platforms this family runs on (Linux
/// `errno.h`, Darwin `sys/errno.h`); std gives it no [`io::ErrorKind`],
/// so the raw value is pinned here once, named, instead of being matched
/// as a bare literal.
const ENXIO: i32 = 6;

// --- Windows retrieval-pointer decision logic --------------------------------
//
// `FSCTL_GET_RETRIEVAL_POINTERS` (winioctl.h) is the NTFS/ReFS analog of
// FIEMAP: the kernel answers a starting VCN (virtual cluster number — an
// offset in clusters) with (NextVcn, Lcn) run pairs, where `Lcn == -1`
// marks an unallocated run. The algorithm below is pure over a closure
// exactly like [`seek_data_extents`], so its VCN math and hole-run
// extraction are unit-tested on every platform while only the Windows
// adapter (which owns the ioctl and its buffers) is compiled there.
//
// Layout pinned against the vendored windows-sys 0.61.2
// (`Win32::System::Ioctl`) and the winioctl.h definitions it mirrors:
// the answer is a 16-byte header — `DWORD ExtentCount`, 4 bytes padding,
// `LARGE_INTEGER StartingVcn` — followed by `ExtentCount` 16-byte
// `Extents[i] = { LARGE_INTEGER NextVcn; LARGE_INTEGER Lcn; }` entries.
// The Windows module const-asserts these offsets against the crate's own
// struct definitions, so a layout drift cannot pass a build silently.

/// Bytes before the first `Extents` entry in a retrieval-pointers answer.
pub const RETRIEVAL_HEADER_LEN: usize = 16;
/// Bytes per `Extents` entry (`NextVcn`, `Lcn` — two `LARGE_INTEGER`s).
pub const RETRIEVAL_PAIR_LEN: usize = 16;

/// `Lcn == (LONGLONG) -1`: on NTFS this marks either an unallocated region
/// of a sparse file or a partially allocated compression unit — both are
/// holes to this family, the same gap a FIEMAP map simply leaves out
/// (RETRIEVAL_POINTERS_BUFFER docs, `Lcn` member).
pub const LCN_HOLE: i64 = -1;

/// `FILE_SUPPORTS_SPARSE_FILES`, the `GetVolumeInformationByHandleW`
/// flag that says a volume can hold sparse files at all (0x40 in the
/// flag table of fileapi.h; windows-sys pins the same 64 in
/// `Win32::System::SystemServices`). Informational in this family — the
/// empirical punch probe, never a flag table, decides support — but it
/// turns an unsupported-class punch failure into a diagnosable one.
pub const FILE_SUPPORTS_SPARSE_FILES: u32 = 0x40;

/// `FILE_SUPPORTS_BLOCK_REFCOUNTING` (0x08000000), the same flag table's
/// marker that a volume shares clusters between files — the docs' own
/// "indicates that FSCTL_DUPLICATE_EXTENTS_TO_FILE is a supported
/// operation" (os-port task 4; windows-sys pins 134217728). Diagnostic
/// like the sparse flag: the empirical dedup probe decides.
pub const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;

/// Whether a `GetVolumeInformation*` flag word reports sparse-file
/// support ([`FILE_SUPPORTS_SPARSE_FILES`]).
pub fn flags_support_sparse_files(flags: u32) -> bool {
    flags & FILE_SUPPORTS_SPARSE_FILES != 0
}

/// Win32 error codes that mean "this volume or filesystem cannot serve
/// the sparse/retrieval operation at all" — the unsupported class the
/// probe and the tools' skip accounting expect behind
/// `ErrorKind::Unsupported` (spec §2.4's loud skip). Windows-only
/// semantics behind Linux-shaped errno values: std maps only
/// `ERROR_CALL_NOT_IMPLEMENTED` (120) to [`io::ErrorKind::Unsupported`]
/// (`library/std/src/sys/io/error/windows.rs`), while the filesystem
/// drivers answer `ERROR_NOT_SUPPORTED` (50) or the NTSTATUS-borne
/// `ERROR_INVALID_FUNCTION` (1) — both must be reclassified explicitly,
/// never left to fall through as generic I/O errors. The values are Win32
/// codes; callers are the Windows FFI error paths, nothing else.
pub fn win32_unsupported_volume_error(e: &io::Error) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    matches!(
        e.raw_os_error(),
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
    )
}

/// The largest region one block-clone call may carry: "The cloned region
/// must be less than 4GB in length" (Block Cloning docs, Restrictions —
/// ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE`). The dedup pipeline chunks at
/// 16 MiB, three orders below; hitting this refusal is a chunking bug,
/// not a filesystem answer.
pub const MAX_CLONE_REGION: u64 = 4 << 30;

/// Whether one block-clone request is legal by the backend's own
/// constraints ([`MAX_CLONE_REGION`]). The rest of the Block Cloning
/// restrictions — cluster-aligned start and end (the plan aligns to
/// `caps.block_size`, which on ReFS *is* the clone granularity: the
/// volume cluster size), destination within EOF, same-file non-overlap,
/// same volume — are kernel-enforced and kernel-explained; duplicating
/// them here would only risk disagreeing with the driver.
pub fn clone_region_legal(len: u64) -> bool {
    len < MAX_CLONE_REGION
}

/// The dedup verdict for one failed block-clone call: the "not available
/// on this volume/filesystem" class ([`win32_unsupported_volume_error`])
/// is the [`DedupOutcome::Unsupported`] skip — NTFS, and any volume
/// without block cloning, is a normal outcome, never an error the user
/// has to diagnose. Every other error surfaces unchanged (the raw code
/// stays intact for the skip accounting and the logs).
pub fn win32_dedup_verdict(e: io::Error) -> io::Result<crate::core::fs::DedupOutcome> {
    if win32_unsupported_volume_error(&e) {
        Ok(crate::core::fs::DedupOutcome::Unsupported)
    } else {
        Err(e)
    }
}

/// One parsed `FSCTL_GET_RETRIEVAL_POINTERS` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrievalMap {
    /// The VCN the answer actually starts at — the kernel may round the
    /// requested VCN down to the first VCN of the extent containing it
    /// (RETRIEVAL_POINTERS_BUFFER `StartingVcn`).
    pub starting_vcn: i64,
    /// The `(NextVcn, Lcn)` run pairs, in answer order. Run `i` covers
    /// `[StartingVcn (for i = 0) | pairs[i-1].0, pairs[i].0)` at `Lcn`.
    pub pairs: Vec<(i64, i64)>,
}

/// Parses one raw retrieval-pointers answer — the bytes the kernel wrote
/// into the output buffer, as told by `DeviceIoControl`'s
/// `lpBytesReturned` — into a [`RetrievalMap`]. Bounds-checked: a truncated
/// header, a declared extent count that does not fit the buffer, or a
/// count whose byte math would overflow are all hard errors (a corrupt
/// kernel answer is never reinterpreted as a shorter one).
pub fn parse_retrieval_pointers(buf: &[u8]) -> io::Result<RetrievalMap> {
    if buf.len() < RETRIEVAL_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "retrieval-pointers answer shorter than its header: {} bytes",
                buf.len()
            ),
        ));
    }
    let rd_u32 = |off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
    let rd_i64 = |off: usize| i64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
    let extent_count = rd_u32(0) as u64;
    let starting_vcn = rd_i64(8);
    let needed = RETRIEVAL_HEADER_LEN as u64
        + extent_count
            .checked_mul(RETRIEVAL_PAIR_LEN as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "retrieval-pointers extent count {extent_count} overflows the byte math"
                    ),
                )
            })?;
    if (buf.len() as u64) < needed {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "retrieval-pointers answer holds {} bytes but declares {extent_count} extents ({needed} needed)",
                buf.len()
            ),
        ));
    }
    let mut pairs = Vec::with_capacity(extent_count as usize);
    for i in 0..extent_count as usize {
        let off = RETRIEVAL_HEADER_LEN + i * RETRIEVAL_PAIR_LEN;
        pairs.push((rd_i64(off), rd_i64(off + 8)));
    }
    Ok(RetrievalMap {
        starting_vcn,
        pairs,
    })
}

/// Collects a file's allocated extents from its retrieval-pointer map —
/// the Windows analog of the seek pair's segment walk — pure over `fetch`,
/// which performs one `FSCTL_GET_RETRIEVAL_POINTERS` call for a requested
/// VCN (partial `ERROR_MORE_DATA` answers included: the protocol resumes
/// from the last `NextVcn` either way) and answers the parsed map.
///
/// `cluster_bytes` is the volume's cluster size (VCN/LCN count clusters);
/// `size` is the file length in bytes, bounding the walk. Holes
/// ([`LCN_HOLE`] runs) are dropped — they are the gaps between the
/// returned [`Extent`]s, matching FIEMAP's map — and run lengths are
/// capped at EOF, because the final `NextVcn` is cluster-rounded and a
/// consumer reading an extent past the file's size would hit EOF
/// mid-read. LCN values below [`LCN_HOLE`] are not defined by the
/// RETRIEVAL_POINTERS_BUFFER documentation; the safe reading ("not a
/// plain allocation" — compressed encodings) is an extent flagged
/// [`FIEMAP_EXTENT_ENCODED`] with no physical address, which the zero
/// scan then reads like any other data.
pub fn retrieval_extents(
    mut fetch: impl FnMut(i64) -> io::Result<RetrievalMap>,
    cluster_bytes: u64,
    size: u64,
) -> io::Result<Vec<Extent>> {
    fn broken(what: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("retrieval-pointer map is inconsistent: {what}"),
        )
    }
    /// VCN → byte offset, refusing to wrap.
    fn vcn_bytes(vcn: u64, cluster_bytes: u64) -> io::Result<u64> {
        vcn.checked_mul(cluster_bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("VCN {vcn} overflows the cluster byte math"),
            )
        })
    }

    if size == 0 {
        return Ok(Vec::new());
    }
    let mut extents: Vec<Extent> = Vec::new();
    // The VCN the next fetch starts from: 0, then each answer's chain end.
    let mut mapped_to: i64 = 0;
    loop {
        let map = fetch(mapped_to)?;
        if map.starting_vcn < 0 {
            return Err(broken("negative StartingVcn"));
        }
        let mut run_start = map.starting_vcn;
        for &(next_vcn, lcn) in &map.pairs {
            if next_vcn <= run_start {
                return Err(broken("a run does not advance past its start"));
            }
            // The kernel may round the request down into a run we already
            // mapped (documented `StartingVcn` behavior); skip the part of
            // the run below our cursor — the LCN covers the whole run, so
            // the un-mapped tail keeps it.
            let from = run_start.max(mapped_to);
            if from < next_vcn {
                let from_u = u64::try_from(from).map_err(|_| broken("negative run start"))?;
                let logical = vcn_bytes(from_u, cluster_bytes)?;
                if logical >= size {
                    return Err(broken("a run begins past the file's end"));
                }
                let runs = u64::try_from(next_vcn - from).map_err(|_| broken("run length"))?;
                let len = vcn_bytes(runs, cluster_bytes)?.min(size - logical);
                if lcn == LCN_HOLE {
                    // A hole is a gap in the map, not an extent.
                } else if lcn < LCN_HOLE {
                    tracing::debug!(logical, len, lcn, "encoded retrieval run");
                    extents.push(Extent {
                        logical,
                        physical: 0,
                        len,
                        flags: ExtentFlags(FIEMAP_EXTENT_ENCODED),
                    });
                } else {
                    let physical = vcn_bytes(
                        u64::try_from(lcn).map_err(|_| broken("negative Lcn"))?,
                        cluster_bytes,
                    )?;
                    extents.push(Extent {
                        logical,
                        physical,
                        len,
                        flags: ExtentFlags(0),
                    });
                }
            }
            run_start = next_vcn;
        }
        let reached = run_start.max(mapped_to);
        // Nothing new mapped (an empty answer — resident streams carry no
        // extent locations at all — or an answer consumed below the
        // cursor): the walk ends here rather than re-asking.
        let reached_u = u64::try_from(reached).map_err(|_| broken("negative chain end"))?;
        if reached <= mapped_to || vcn_bytes(reached_u, cluster_bytes)? >= size {
            break;
        }
        mapped_to = reached;
    }
    if let Some(last) = extents.last_mut() {
        last.flags.0 |= FIEMAP_EXTENT_LAST;
    }
    Ok(extents)
}

/// What [`seek_data_extents`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeekExtents {
    /// The data segments, in file order; the last carries
    /// [`FIEMAP_EXTENT_LAST`]. Empty means no data segment at all — the
    /// file reads as one hole.
    Segments(Vec<Extent>),
    /// The first `SEEK_DATA` answered `EINVAL`: this filesystem does not
    /// implement the whence pair. The caller decides the fallback
    /// (fsparse: one whole-file extent, so the zero scan reads everything).
    WhenceUnsupported,
}

/// Collects a file's data segments with the `SEEK_DATA`/`SEEK_HOLE` lseek
/// pair — the portable stand-in for Linux's FIEMAP on platforms that
/// expose only the data/hole structure. `seek` is the raw lseek-shaped
/// call on the open file (the adapter owns the platform's whence numbers
/// and errno translation); `size` is the file length the offsets are
/// bounded by.
///
/// Per lseek(2) semantics: `SEEK_DATA` past the last data answers `ENXIO`
/// (end of iteration — including the all-hole file), `SEEK_HOLE` answers
/// the next hole's offset or EOF, and a platform that does not know the
/// whences answers `EINVAL` on the very first probe. `EINVAL` answered
/// mid-iteration is a contract violation, not a discovery, and stays a
/// hard error.
pub fn seek_data_extents(
    mut seek: impl FnMut(u64, SeekWhich) -> io::Result<u64>,
    size: u64,
) -> io::Result<SeekExtents> {
    let mut extents: Vec<Extent> = Vec::new();
    let mut off = 0u64;
    loop {
        let data = match seek(off, SeekWhich::Data) {
            Ok(d) => d,
            Err(e) if e.raw_os_error() == Some(ENXIO) => break,
            // std decodes EINVAL to InvalidInput.
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                if off == 0 {
                    return Ok(SeekExtents::WhenceUnsupported);
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if data >= size {
            break;
        }
        let hole = match seek(data, SeekWhich::Hole) {
            Ok(h) => h,
            // Filesystems that answer ENXIO for SEEK_HOLE where Linux
            // would answer EOF: the segment then simply runs to EOF.
            Err(e) if e.raw_os_error() == Some(ENXIO) => size,
            Err(e) => return Err(e),
        };
        if hole <= data {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SEEK_HOLE did not advance past SEEK_DATA; kernel answer or adapter is wrong",
            ));
        }
        // `physical` is not knowable through lseek; nothing in the family
        // reads it off the seek path (fsdedup's FIEMAP-based planning is
        // Linux-only).
        extents.push(Extent {
            logical: data,
            physical: 0,
            len: hole - data,
            flags: ExtentFlags(0),
        });
        off = hole;
        if off >= size {
            break;
        }
    }
    if let Some(last) = extents.last_mut() {
        last.flags.0 |= FIEMAP_EXTENT_LAST;
    }
    Ok(SeekExtents::Segments(extents))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ENXIO as the fakes raise it.
    fn enxio() -> io::Error {
        io::Error::from_raw_os_error(ENXIO)
    }

    /// A fake lseek over `segs` (data segments as `(start, end)` pairs,
    /// sorted, non-adjacent) on a file of `size` bytes, with the kernel's
    /// answer semantics: SEEK_DATA = start of the first data at or after
    /// the offset (ENXIO when none), SEEK_HOLE = start of the first hole
    /// at or after the offset, or EOF when the data runs to the end.
    fn fake<'a>(
        segs: &'a [(u64, u64)],
        size: u64,
    ) -> impl FnMut(u64, SeekWhich) -> io::Result<u64> + 'a {
        move |off, which| match which {
            SeekWhich::Data => match segs.iter().find(|&&(_, end)| end > off) {
                Some(&(start, _)) => Ok(start.max(off)),
                None => Err(enxio()),
            },
            SeekWhich::Hole => Ok({
                // Asked from within a data segment: the first hole at or
                // after the offset is that segment's end (the fakes'
                // segments are never adjacent). A trailing segment ends at
                // EOF, which is the correct "next hole" answer then, too.
                segs.iter()
                    .find(|&&(_, seg_end)| seg_end > off)
                    .map(|&(_, seg_end)| seg_end.min(size))
                    .expect("fake: SEEK_HOLE only asked inside a segment")
            }),
        }
    }

    #[test]
    fn segments_are_collected_in_order_with_last_marked() {
        let got = seek_data_extents(fake(&[(4096, 8192), (16384, 20480)], 24576), 24576).unwrap();
        let SeekExtents::Segments(exts) = got else {
            panic!("expected segments");
        };
        assert_eq!(exts.len(), 2);
        assert_eq!(exts[0].logical, 4096);
        assert_eq!(exts[0].len, 4096);
        assert_eq!(exts[0].flags.0, 0, "only the last extent is marked");
        assert_eq!(exts[1].logical, 16384);
        assert_eq!(exts[1].len, 4096);
        assert!(
            exts[1].flags.contains(FIEMAP_EXTENT_LAST),
            "the final segment carries LAST"
        );
    }

    #[test]
    fn an_all_hole_file_yields_no_segments() {
        let got = seek_data_extents(fake(&[], 1 << 20), 1 << 20).unwrap();
        assert_eq!(got, SeekExtents::Segments(vec![]));
    }

    #[test]
    fn a_leading_hole_is_skipped_not_reported() {
        // The hole [0, 4096) must not become an extent; data starts at 4096.
        let got = seek_data_extents(fake(&[(4096, 8192)], 8192), 8192).unwrap();
        let SeekExtents::Segments(exts) = got else {
            panic!("expected segments");
        };
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].logical, 4096);
    }

    #[test]
    fn trailing_data_runs_to_eof_when_seek_hole_says_enxio() {
        let mut called = Vec::new();
        let got = seek_data_extents(
            |off, which| {
                called.push((off, which));
                match which {
                    SeekWhich::Data => Ok(4096),
                    // Some filesystems answer ENXIO here instead of EOF.
                    SeekWhich::Hole => Err(enxio()),
                }
            },
            8192,
        )
        .unwrap();
        let SeekExtents::Segments(exts) = got else {
            panic!("expected segments");
        };
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].logical, 4096);
        assert_eq!(exts[0].len, 4096, "the segment runs to EOF");
        assert!(exts[0].flags.contains(FIEMAP_EXTENT_LAST));
    }

    #[test]
    fn whence_unsupported_is_reported_not_fatal() {
        let got = seek_data_extents(
            |_off, which| {
                assert_eq!(which, SeekWhich::Data, "must give up after the first probe");
                // Portable EINVAL: from_raw_os_error(22) classifies as
                // Uncategorized on Windows (22 is not a Windows code).
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "EINVAL from the platform's whence probe",
                ))
            },
            4096,
        )
        .unwrap();
        assert_eq!(got, SeekExtents::WhenceUnsupported);
    }

    #[test]
    fn einval_mid_iteration_is_a_hard_error() {
        let got = seek_data_extents(
            |off, which| match (off, which) {
                (0, SeekWhich::Data) => Ok(0),
                (0, SeekWhich::Hole) => Ok(4096),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "EINVAL mid-iteration",
                )),
            },
            16384,
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_data_answer_past_eof_ends_the_walk() {
        let got = seek_data_extents(
            |_off, which| match which {
                SeekWhich::Data => Ok(1 << 20), // at EOF, not before it
                SeekWhich::Hole => unreachable!("never asked"),
            },
            4096,
        )
        .unwrap();
        assert_eq!(got, SeekExtents::Segments(vec![]));
    }

    #[test]
    fn a_non_advancing_hole_is_refused() {
        let got = seek_data_extents(
            |_off, which| match which {
                SeekWhich::Data => Ok(4096),
                SeekWhich::Hole => Ok(4096), // kernel lie: hole == data
            },
            16384,
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn other_errors_pass_through() {
        let got = seek_data_extents(
            |_off, _which| Err(io::Error::from_raw_os_error(5)), // EIO
            4096,
        );
        // EIO has no stable ErrorKind; the point is that the raw error
        // surfaces unchanged, not reclassified.
        assert_eq!(got.unwrap_err().raw_os_error(), Some(5));
    }

    // --- retrieval pointers (Windows decision logic) ----------------------

    use super::{
        LCN_HOLE, RETRIEVAL_HEADER_LEN, RETRIEVAL_PAIR_LEN, RetrievalMap, parse_retrieval_pointers,
        retrieval_extents, win32_unsupported_volume_error,
    };
    use crate::core::fs::{FIEMAP_EXTENT_ENCODED, FIEMAP_EXTENT_LAST};

    /// Serializes one retrieval-pointers answer the way the kernel writes
    /// it: header (count, pad, StartingVcn) then 16-byte run pairs.
    fn answer(starting_vcn: i64, pairs: &[(i64, i64)]) -> Vec<u8> {
        let mut buf = vec![0u8; RETRIEVAL_HEADER_LEN + pairs.len() * RETRIEVAL_PAIR_LEN];
        buf[0..4].copy_from_slice(&(pairs.len() as u32).to_le_bytes());
        buf[8..16].copy_from_slice(&starting_vcn.to_le_bytes());
        for (i, &(next, lcn)) in pairs.iter().enumerate() {
            let off = RETRIEVAL_HEADER_LEN + i * RETRIEVAL_PAIR_LEN;
            buf[off..off + 8].copy_from_slice(&next.to_le_bytes());
            buf[off + 8..off + 16].copy_from_slice(&lcn.to_le_bytes());
        }
        buf
    }

    #[test]
    fn a_parsed_answer_carries_the_header_and_pairs() {
        let map = parse_retrieval_pointers(&answer(8, &[(16, 10), (20, LCN_HOLE)])).unwrap();
        assert_eq!(map.starting_vcn, 8);
        assert_eq!(map.pairs, vec![(16, 10), (20, LCN_HOLE)]);
    }

    #[test]
    fn a_truncated_answer_is_refused() {
        let full = answer(0, &[(8, 1)]);
        assert!(parse_retrieval_pointers(&full[..15]).is_err());
        // A declared extent count that does not fit the buffer, too.
        let mut lying = answer(0, &[(8, 1)]);
        lying[0..4].copy_from_slice(&3u32.to_le_bytes());
        assert!(parse_retrieval_pointers(&lying).is_err());
        // An absurd count must overflow-guard, not panic or allocate.
        let mut absurd = answer(0, &[]);
        absurd[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_retrieval_pointers(&absurd).is_err());
    }

    /// One fetch answer per call, from a fixed list.
    fn scripted(maps: Vec<RetrievalMap>) -> impl FnMut(i64) -> io::Result<RetrievalMap> {
        let mut calls = 0;
        move |_vcn| {
            let map = maps.get(calls).cloned().ok_or_else(|| {
                io::Error::other("scripted fetch exhausted — the walk did not stop")
            })?;
            calls += 1;
            Ok(map)
        }
    }

    const K: u64 = 4096;

    #[test]
    fn data_runs_become_extents_and_holes_become_gaps() {
        // [0..2)@LCN10 data, [2..5) hole, [5..8)@LCN40 data — one answer.
        let exts = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: 0,
                pairs: vec![(2, 10), (5, LCN_HOLE), (8, 40)],
            }]),
            K,
            8 * K,
        )
        .unwrap();
        assert_eq!(exts.len(), 2, "the hole is a gap, not an extent");
        assert_eq!(
            (exts[0].logical, exts[0].physical, exts[0].len),
            (0, 10 * K, 2 * K)
        );
        assert_eq!(
            (exts[1].logical, exts[1].physical, exts[1].len),
            (5 * K, 40 * K, 3 * K)
        );
        assert!(!exts[0].flags.contains(FIEMAP_EXTENT_LAST));
        assert!(
            exts[1].flags.contains(FIEMAP_EXTENT_LAST),
            "the final extent is marked"
        );
    }

    #[test]
    fn an_all_hole_map_yields_no_extents() {
        let exts = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: 0,
                pairs: vec![(1 << 20, LCN_HOLE)],
            }]),
            K,
            (1 << 20) * K,
        )
        .unwrap();
        assert!(exts.is_empty());
    }

    #[test]
    fn the_last_run_is_capped_at_the_file_size() {
        // A 5000-byte file occupies 2 clusters; the final run must report
        // 5000 bytes, not 8192 — a consumer reads extents, and EOF would
        // cut it mid-read.
        let exts = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: 0,
                pairs: vec![(2, 7)],
            }]),
            K,
            5000,
        )
        .unwrap();
        assert_eq!(exts.len(), 1);
        assert_eq!(exts[0].len, 5000);
    }

    #[test]
    fn an_empty_file_is_never_queried() {
        let exts =
            retrieval_extents(|_vcn| panic!("an empty file needs no mapping"), K, 0).unwrap();
        assert!(exts.is_empty());
    }

    #[test]
    fn a_resident_answer_ends_the_walk_without_a_hang() {
        // Small resident NTFS streams carry no extent locations at all:
        // one empty answer, walk over. Count the fetches to pin it.
        let mut calls = 0u32;
        let exts = retrieval_extents(
            |_vcn| {
                calls += 1;
                Ok(RetrievalMap {
                    starting_vcn: 0,
                    pairs: vec![],
                })
            },
            K,
            100,
        )
        .unwrap();
        assert!(exts.is_empty());
        assert_eq!(calls, 1, "the walk must not go back for a second opinion");
    }

    #[test]
    fn a_partial_answer_resumes_at_its_chain_end() {
        // ERROR_MORE_DATA: first answer holds one pair, the walk resumes at
        // its NextVcn and the second call covers the rest. The result must
        // equal a single full answer's.
        let full = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: 0,
                pairs: vec![(2, 10), (4, LCN_HOLE), (8, 40)],
            }]),
            K,
            8 * K,
        )
        .unwrap();
        let resumed = retrieval_extents(
            scripted(vec![
                RetrievalMap {
                    starting_vcn: 0,
                    pairs: vec![(2, 10)],
                },
                RetrievalMap {
                    starting_vcn: 2,
                    pairs: vec![(4, LCN_HOLE), (8, 40)],
                },
            ]),
            K,
            8 * K,
        )
        .unwrap();
        assert_eq!(full, resumed);
    }

    #[test]
    fn a_rounded_down_answer_skips_the_already_mapped_head() {
        // The kernel may answer a resume request with a StartingVcn below
        // the cursor (round down to the containing run's first VCN); the
        // re-described part must not duplicate what was already reported.
        // Consistent fixture: the run [0..8)@LCN1 was cut mid-run by a
        // partial first answer at VCN 4, and the resume re-describes the
        // whole run from 0.
        let exts = retrieval_extents(
            scripted(vec![
                RetrievalMap {
                    starting_vcn: 0,
                    pairs: vec![(4, 1)],
                },
                RetrievalMap {
                    starting_vcn: 0,
                    pairs: vec![(8, 1), (16, 9)],
                },
            ]),
            K,
            16 * K,
        )
        .unwrap();
        assert_eq!(
            exts.len(),
            3,
            "no duplicate extent for the re-described head"
        );
        assert_eq!(
            exts[0],
            crate::core::fs::Extent {
                logical: 0,
                physical: K,
                len: 4 * K,
                flags: crate::core::fs::ExtentFlags(0),
            }
        );
        // The re-described continuation of the same run keeps its LCN.
        assert_eq!(
            (exts[1].logical, exts[1].physical, exts[1].len),
            (4 * K, K, 4 * K)
        );
        assert_eq!(
            (exts[2].logical, exts[2].physical, exts[2].len),
            (8 * K, 9 * K, 8 * K)
        );
        assert!(exts[2].flags.contains(FIEMAP_EXTENT_LAST));
    }

    #[test]
    fn an_encoded_run_keeps_its_bytes_unread_location_unknown() {
        // LCN values below -1 are not defined by the docs; they must not be
        // taken as holes (the data is real) nor given a fabricated address.
        let exts = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: 0,
                pairs: vec![(2, -5), (4, 6)],
            }]),
            K,
            4 * K,
        )
        .unwrap();
        assert_eq!(exts.len(), 2);
        assert!(exts[0].flags.contains(FIEMAP_EXTENT_ENCODED));
        assert_eq!(exts[0].physical, 0, "no fabricated physical address");
        assert_eq!(exts[1].physical, 6 * K);
    }

    #[test]
    fn an_inconsistent_map_is_a_hard_error() {
        // A run that does not advance past its start: a kernel lie, never
        // an empty loop to spin in.
        let got = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: 0,
                pairs: vec![(4, 1), (4, 2)],
            }]),
            K,
            8 * K,
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::InvalidData);

        // A negative StartingVcn is unrepresentable in the byte math.
        let got = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: -1,
                pairs: vec![(4, 1)],
            }]),
            K,
            8 * K,
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::InvalidData);

        // A run beginning past EOF is the same class of lie. (A run that
        // merely EXTENDS past EOF is not: the final NextVcn is
        // cluster-rounded, and the cap-at-size test above covers it.)
        let got = retrieval_extents(
            scripted(vec![RetrievalMap {
                starting_vcn: 0,
                pairs: vec![(8, 1), (16, 2)],
            }]),
            K,
            8 * K,
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn win32_unsupported_errors_are_classified() {
        // ERROR_INVALID_FUNCTION (1) and ERROR_NOT_SUPPORTED (50): the
        // "not here" answers filesystem drivers give. Everything else —
        // access denied, a bad parameter — stays an honest error.
        assert!(win32_unsupported_volume_error(
            &io::Error::from_raw_os_error(1)
        ));
        assert!(win32_unsupported_volume_error(
            &io::Error::from_raw_os_error(50)
        ));
        assert!(!win32_unsupported_volume_error(
            &io::Error::from_raw_os_error(87)
        ));
        assert!(!win32_unsupported_volume_error(
            &io::Error::from_raw_os_error(5)
        ));
    }

    #[test]
    fn the_sparse_volume_flag_is_a_single_bit_test() {
        assert!(super::flags_support_sparse_files(0x40));
        assert!(super::flags_support_sparse_files(0x42 | 0x40));
        assert!(!super::flags_support_sparse_files(0x01));
        assert!(!super::flags_support_sparse_files(0x80 | 0x01));
        assert!(!super::flags_support_sparse_files(0));
    }

    // --- block cloning (task 4 decision logic) ----------------------------

    use super::{MAX_CLONE_REGION, clone_region_legal, win32_dedup_verdict};
    use crate::core::fs::DedupOutcome;

    #[test]
    fn clone_regions_below_4gib_are_legal() {
        // The docs' own cap: "The cloned region must be less than 4GB".
        assert!(clone_region_legal(0));
        assert!(clone_region_legal(16 << 20), "the pipeline's chunk size");
        assert!(clone_region_legal(MAX_CLONE_REGION - 1));
        assert!(
            !clone_region_legal(MAX_CLONE_REGION),
            "less than 4GB, not equal"
        );
        assert!(!clone_region_legal(MAX_CLONE_REGION + 1));
    }

    #[test]
    fn a_refused_clone_volume_is_unsupported_not_an_error() {
        // NTFS answers ERROR_NOT_SUPPORTED (50); drivers without the
        // operation answer the NTSTATUS-borne ERROR_INVALID_FUNCTION (1).
        // Both are the unsupported skip — a normal outcome, exactly what
        // the pipeline's accounting expects.
        for code in [1, 50] {
            let verdict = win32_dedup_verdict(io::Error::from_raw_os_error(code)).unwrap();
            assert_eq!(
                verdict,
                DedupOutcome::Unsupported,
                "Win32 error {code} must classify as the unsupported skip"
            );
        }
    }

    #[test]
    fn a_failed_clone_with_other_errors_surfaces_them_unchanged() {
        // Access denied, bad parameters: real errors, not skips — the
        // error must travel through untouched. (The kind assertion uses a
        // custom-built error because from_raw_os_error's kind comes from
        // whichever platform's decode table the test runs on — code 5 is
        // ERROR_ACCESS_DENIED on Windows and EIO on Linux.)
        let denied = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let err = win32_dedup_verdict(denied).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(err.to_string(), "denied");

        // A raw OS error keeps its raw code for the skip accounting.
        let bad = io::Error::from_raw_os_error(87);
        let err = win32_dedup_verdict(bad).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(87));
    }
}
