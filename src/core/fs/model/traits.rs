//! The per-tool FS contracts (spec §3). Semantically per-tool, physically
//! in core because the dependency arrow is single: tools → core.

use std::fs::File;
use std::io;
use std::path::Path;

/// Route mechanics for the fscompress tool (spec §3). Variants gain
/// payloads as the compress tasks move their mechanics in.
// `Unrouted` is temporary: Rust rejects a variant-less enum, so the
// skeleton needs one placeholder to compile. Tasks 6-10 replace it with
// the real route variants.
#[allow(dead_code)]
pub enum CompressRoute {
    /// Temporary placeholder; replaced by Tasks 6-10.
    Unrouted,
}
pub trait CompressFs: Sync {
    fn route(&self) -> Option<CompressRoute>;
}

/// Route + granularity for the fsdedup tool (spec §3).
// `Unrouted` is temporary: Rust rejects a variant-less enum, so the
// skeleton needs one placeholder to compile. Tasks 11-12 replace it with
// the real route variants.
#[allow(dead_code)]
pub enum ShareRoute {
    /// Temporary placeholder; replaced by Tasks 11-12.
    Unrouted,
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
