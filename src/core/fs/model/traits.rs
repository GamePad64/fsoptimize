//! The per-tool FS contracts (spec §3). Semantically per-tool, physically
//! in core because the dependency arrow is single: tools → core.

use std::fs::File;
use std::io;
use std::path::Path;

/// Route mechanics for the fscompress tool (spec §3). Variants gain
/// payloads as the compress tasks move their mechanics in.
pub enum CompressRoute {
    /// btrfs: the kernel rewrites in place via the compressing defrag.
    BtrfsDefrag,
    /// f2fs: per-file compression via `F2FS_IOC_*` (spec §5a).
    F2fsCompress,
    /// Linux ntfs3: the flag-setting copy-swap rewrite, gated by the
    /// empirical probe (spec section 5).
    Ntfs3Write,
    /// Windows: `FSCTL_SET_COMPRESSION` (lznt1) / `FSCTL_SET_EXTERNAL_BACKING`
    /// (WOF) on the open file (spec §4.1/§4.2).
    WindowsCompression,
}
pub trait CompressFs: Sync {
    fn route(&self) -> Option<CompressRoute>;
}

/// Route + granularity for the fsdedup tool (spec §3).
pub enum ShareRoute {
    /// Range-wise sharing through `FIDEDUPERANGE`.
    Fideduperange,
}
pub enum Granularity {
    /// Range-granular sharing with the FS's minimum block.
    Range { min_block: u64 },
    /// Whole-file only.
    WholeFile,
}
pub trait ShareFs: Sync {
    fn route(&self) -> Option<ShareRoute>;
    fn granularity(&self) -> Granularity;
    fn share_range(&self, a: &File, a_off: u64, b: &File, b_off: u64, len: u64) -> io::Result<()>;
    fn clone_file(&self, src: &Path, dst: &Path) -> io::Result<()>;
}

/// Route + alignment for the fsparse tool (spec §3). The empirical
/// `PunchSupport` probe stays the truth source; this trait is the formal
/// seam (plan note, Global Constraints).
pub enum SparseRoute {
    /// Punch holes through the platform's punch primitives.
    PunchHole,
}
pub trait SparseFs: Sync {
    fn route(&self) -> Option<SparseRoute>;
    fn alignment(&self, path: &Path) -> io::Result<u64>;
}
