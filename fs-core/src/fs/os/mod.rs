//! The per-OS backends: one submodule per target platform, cfg-selected
//! (os-port spec §2.1). The portable code names [`PlatformBackend`] when it
//! needs "the backend of whatever we are running on" — the cfg lives here,
//! once, not in every consumer.
//!
//! Windows is a loud placeholder until os-port task 3-4: every operation
//! answers `Err(Unsupported)`, which the tools surface as their
//! unsupported-class skips. macOS carries the real fsparse backend (task
//! 2): `SEEK_DATA`/`SEEK_HOLE` extents, and — in the tool's punch
//! primitive — `fcntl(F_PUNCHHOLE)`; its dedup stays `Err(Unsupported)`
//! until the wave-2 `clonefile` mode. Nothing here pretends to work where
//! it does not.
//!
//! [`seek_data_extents`] lives here rather than in the macOS module
//! because it is the shared SEEK pair algorithm — pure over a closure,
//! so its decision logic is unit-tested on every platform while only the
//! adapter knows the platform's whence numbers.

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

use super::{Extent, ExtentFlags, FIEMAP_EXTENT_LAST};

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
                Err(io::Error::from_raw_os_error(22)) // EINVAL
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
                _ => Err(io::Error::from_raw_os_error(22)),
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
}
