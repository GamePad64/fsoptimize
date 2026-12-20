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
