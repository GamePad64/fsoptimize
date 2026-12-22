// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]
pub mod cursor;
pub mod fake;
pub mod kind;
pub mod model;
pub mod os;
pub mod probe;

use std::io;
use std::path::Path;

use crate::core::id::FileId;

/// Extent-flag bits, spoken by every backend of the family.
///
/// The values are FIEMAP's (`include/uapi/linux/fiemap.h`), but the
/// vocabulary is portable: the Linux backend passes the kernel's bits
/// through, and the macOS and Windows backends (os-port tasks 2-4) map
/// their filesystems' own extent state onto these same bits, so the
/// shared predicates below — and each tool's `is_dedupable`/`punchable` —
/// read extents identically on every platform.
pub const FIEMAP_EXTENT_LAST: u32 = 0x0001;
pub const FIEMAP_EXTENT_UNKNOWN: u32 = 0x0002;
pub const FIEMAP_EXTENT_DELALLOC: u32 = 0x0004;
pub const FIEMAP_EXTENT_ENCODED: u32 = 0x0008;
pub const FIEMAP_EXTENT_DATA_ENCRYPTED: u32 = 0x0080;
pub const FIEMAP_EXTENT_NOT_ALIGNED: u32 = 0x0100;
pub const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0200;
pub const FIEMAP_EXTENT_DATA_TAIL: u32 = 0x0400;
pub const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x0800;
pub const FIEMAP_EXTENT_MERGED: u32 = 0x1000;
pub const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
/// The 2014 fiemap extension "the extent data is stored compressed"
/// (ocfs2-devel patch series; not in mainline `include/uapi/linux/fiemap.h`
/// today, where this table stops at 0x2000). btrfs marks its compressed
/// extents with `FIEMAP_EXTENT_ENCODED` instead — fscompress honors both.
pub const FIEMAP_EXTENT_DATA_COMPRESSED: u32 = 0x0040;

/// Extent flags as reported by the platform backend (see the constants
/// above for the shared vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtentFlags(pub u32);

impl ExtentFlags {
    pub fn contains(self, bit: u32) -> bool {
        self.0 & bit != 0
    }

    /// Whether the extent is usable for hashing and dedup.
    ///
    /// We exclude: unwritten preallocations (no data there), inline data
    /// (it lives in metadata, there is nothing to share), unknown location,
    /// delayed writes, and encrypted or unaligned extents.
    pub fn is_dedupable(self) -> bool {
        const REJECT: u32 = FIEMAP_EXTENT_UNWRITTEN
            | FIEMAP_EXTENT_DATA_INLINE
            | FIEMAP_EXTENT_UNKNOWN
            | FIEMAP_EXTENT_DELALLOC
            | FIEMAP_EXTENT_DATA_ENCRYPTED
            | FIEMAP_EXTENT_NOT_ALIGNED;
        self.0 & REJECT == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub logical: u64,
    pub physical: u64,
    pub len: u64,
    pub flags: ExtentFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub dedup: bool,
    pub block_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupOutcome {
    /// The kernel shared the given number of bytes.
    Deduped(u64),
    /// The ranges differ — a normal outcome, not an error.
    Differs,
    /// The filesystem does not support dedup.
    Unsupported,
}

/// Filesystem access. The single point through which the stages touch the
/// outside world.
pub trait FsBackend: Send + Sync {
    type Handle: Send + Sync;

    fn open_ro(&self, path: &Path) -> io::Result<Self::Handle>;
    /// Opens the file for writing. Only needed for the dedup target file.
    fn open_rw(&self, path: &Path) -> io::Result<Self::Handle>;

    fn file_id(&self, h: &Self::Handle) -> io::Result<FileId>;
    fn size(&self, h: &Self::Handle) -> io::Result<u64>;
    fn extents(&self, h: &Self::Handle) -> io::Result<Vec<Extent>>;
    fn read_at(&self, h: &Self::Handle, buf: &mut [u8], offset: u64) -> io::Result<usize>;

    /// Hints to the kernel that the range `[offset, offset+len)` will be
    /// needed soon: Linux — `POSIX_FADV_WILLNEED` (starts readahead into
    /// the page cache), macOS — `fcntl(F_RDADVISE)`, other platforms and
    /// backends without support — a no-op. A hint failure is not
    /// necessarily fatal (e.g. the range is past EOF), so the caller is
    /// free to ignore the error; the cursors do.
    fn advise_willneed(&self, h: &Self::Handle, offset: u64, len: u64) -> io::Result<()> {
        let _ = (h, offset, len);
        Ok(())
    }

    /// A single `FIDEDUPERANGE` call. Splitting long ranges into chunks is
    /// the caller's job, not the backend's.
    ///
    /// `DedupOutcome::Deduped(0)` is a legitimate outcome: a zero-length
    /// request gets `status == SAME` with `bytes_deduped == 0` from the
    /// kernel; this is neither a lie nor an error. The calling code that
    /// loops over range chunks (`remaining -= n`) must treat `n == 0` as a
    /// signal to stop rather than to retry — otherwise the loop hangs.
    fn dedup(
        &self,
        src: &Self::Handle,
        src_off: u64,
        dst: &Self::Handle,
        dst_off: u64,
        len: u64,
    ) -> io::Result<DedupOutcome>;
}

/// Reads exactly `buf.len()` bytes or returns `UnexpectedEof`.
/// Needed because `read_at` is allowed to return less than requested.
pub fn read_exact_at<B: FsBackend>(
    backend: &B,
    h: &B::Handle,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = backend.read_at(h, &mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}
