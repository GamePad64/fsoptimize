//! The macOS backend: a loud placeholder.
//!
//! Every operation answers `Err(Unsupported)` — the tools turn that into
//! their unsupported-class skips, so a run on macOS reports, per file, that
//! nothing can be done here yet. It never answers success: a placeholder
//! that opened files or faked extents would misreport exactly where the
//! family's contract demands honesty.
//!
//! The real backend — `fcntl(F_PUNCHHOLE)` punching, `SEEK_HOLE` discovery,
//! APFS-aware probing, and (wave 2) `clonefile` whole-file dedup — lands in
//! os-port task 2, verified against `fcntl.h` and the BSD man pages per the
//! spec's verification-first discipline (§2.2).

use std::fs::File;
use std::io;
use std::path::Path;

use crate::fs::{DedupOutcome, Extent, FsBackend};
use crate::id::FileId;

/// The macOS backend. Every operation is `Err(Unsupported)` until task 2.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacosBackend;

impl FsBackend for MacosBackend {
    type Handle = File;

    fn open_ro(&self, _path: &Path) -> io::Result<File> {
        unsupported()
    }

    fn open_rw(&self, _path: &Path) -> io::Result<File> {
        unsupported()
    }

    fn file_id(&self, _h: &File) -> io::Result<FileId> {
        unsupported()
    }

    fn size(&self, _h: &File) -> io::Result<u64> {
        unsupported()
    }

    fn extents(&self, _h: &File) -> io::Result<Vec<Extent>> {
        unsupported()
    }

    fn read_at(&self, _h: &File, _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
        unsupported()
    }

    fn dedup(
        &self,
        _src: &File,
        _src_off: u64,
        _dst: &File,
        _dst_off: u64,
        _len: u64,
    ) -> io::Result<DedupOutcome> {
        unsupported()
    }
}

/// Block size: task 2 wires the APFS/HFS+ answer here (`statfs`).
pub fn fs_block_size(_path: &Path) -> io::Result<u32> {
    unsupported()
}

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the macOS backend is not implemented yet; the real one lands in os-port task 2",
    ))
}
