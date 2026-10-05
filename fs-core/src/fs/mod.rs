pub mod fake;
pub mod ffi;
pub mod linux;
pub mod probe;

use std::io;
use std::path::Path;

use crate::id::FileId;

/// Extent flags as reported by FIEMAP.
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
        const REJECT: u32 = ffi::FIEMAP_EXTENT_UNWRITTEN
            | ffi::FIEMAP_EXTENT_DATA_INLINE
            | ffi::FIEMAP_EXTENT_UNKNOWN
            | ffi::FIEMAP_EXTENT_DELALLOC
            | ffi::FIEMAP_EXTENT_DATA_ENCRYPTED
            | ffi::FIEMAP_EXTENT_NOT_ALIGNED;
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
