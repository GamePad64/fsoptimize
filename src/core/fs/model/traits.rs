//! The per-tool FS contracts (spec §3). Semantically per-tool, physically
//! in core because the dependency arrow is single: tools → core.

use std::fs::File;
use std::io;
use std::path::Path;

use super::contract::algo::Algo;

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
    /// macOS APFS: `com.apple.decmpfs` xattr (+ resource fork above the
    /// inline limit), compressed with libcompression (spec §4.2).
    MacosDecmpfs,
}

/// The per-file compress policy verdict: whether the model's route
/// applies to THIS file at all, before any bytes are touched. Decisions
/// over static file properties (size thresholds, algorithm tables)
/// belong here; decisions over actual compression RUN results
/// (compression-grew, inline-fit of the compressed payload) stay
/// tool-side where the run happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// The route applies; the tool proceeds.
    Proceed,
    /// Below the FS's compress floor: the route's bookkeeping costs more
    /// than the saving (report key `too-small`).
    TooSmall,
    /// A payload of this class cannot fit the route's inline container —
    /// an a-priori bound of the algorithm/route pair (report key
    /// `too-large-for-inline`).
    TooLargeForInline,
    /// The algorithm has no route on this filesystem (report vocabulary
    /// `algo-rejected-*`; the reason/repair strings stay tool-side).
    CompressionUnsupported,
}
pub trait CompressFs: Sync {
    fn route(&self) -> Option<CompressRoute>;

    /// Per-file policy: static-threshold decisions over (file, algo).
    /// Default: the route applies to every file.
    fn per_file_policy(&self, _file: &File, _algo: Algo) -> Policy {
        Policy::Proceed
    }
}

/// The empirical probe's answer, shared by the models whose routes need
/// a capability check before the first real rewrite (f2fs's ioctl probe,
/// ntfs3's allocation probe). Pure inputs in, verdict out — the probe
/// mechanics and caching stay with each model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVerdict {
    /// The FS proved the route works (probe allocation moved).
    Supported,
    /// The FS proved the route does nothing (probe allocation static).
    Unsupported,
}

/// Route + granularity for the fsdedup tool (spec §3).
pub enum ShareRoute {
    /// Range-wise sharing through `FIDEDUPERANGE`.
    Fideduperange,
    /// Range-wise ReFS block cloning
    /// (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`, spec §3.3).
    RefsBlockClone,
    /// Whole-file copy-on-write clone (`clonefile(2)` on APFS).
    ApfsClonefile,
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
