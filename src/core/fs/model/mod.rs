//! Per-FS models (spec §3): one struct per filesystem, implementing the
//! per-tool contracts from [`traits`]. The single factory [`detect`] is
//! the only place cfg selection happens for FS routing.
//!
//! [`contract`] holds the shared per-file contracts (algorithm table,
//! backend vocabulary, pure decision) the models' backends speak. The
//! compress TOOL layer — the orchestrator, the macOS route executor, the
//! module docs — lives in `src/compress/` and consumes these models only
//! through [`traits`] and [`detect`] (the arrow is tools -> core; fix
//! round 1 of Task 9 restored it).

#[cfg(target_os = "macos")]
pub mod apfs;
#[cfg(target_os = "linux")]
pub mod btrfs;
pub mod contract;
#[cfg(target_os = "linux")]
pub mod f2fs;
pub mod generic;
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub mod ntfs;
// The ntfs3 empirical probe is a Linux mechanic; it travels with the
// Ntfs model (Task 7), verbatim from the old flat `compress/ntfs_probe.rs`.
#[cfg(target_os = "linux")]
pub mod ntfs_probe;
// ReFS block cloning (spec §3.3): a Windows-only control code, routed
// on the dedup axis only — the compress axis has no ReFS route.
#[cfg(target_os = "windows")]
pub mod refs;
pub mod traits;

// Re-exported as the model API surface; unused until the per-FS structs
// (later tasks) and their consumers reference them.
#[allow(unused_imports)]
pub use traits::{
    CompressFs, CompressRoute, Granularity, Policy, ProbeVerdict, ShareFs, ShareRoute, SparseFs,
    SparseRoute,
};

use std::path::Path;

use crate::core::fs::kind::{self, Kind};

/// What the factory found under `path`. `kind: None` = unknown FS; a
/// per-axis `None` = this FS has no route for that tool.
pub struct DetectedFs {
    pub kind: Option<Kind>,
    pub compress: Option<&'static dyn CompressFs>,
    pub share: Option<&'static dyn ShareFs>,
    pub sparse: Option<&'static dyn SparseFs>,
}

/// btrfs is the first wired model: on Linux its kind routes both the
/// compress and the share axis to the same stateless struct.
#[cfg(target_os = "linux")]
static BTRFS: btrfs::Btrfs = btrfs::Btrfs;
#[cfg(target_os = "linux")]
static F2FS: f2fs::F2fs = f2fs::F2fs;
/// NTFS: ntfs3 on Linux (probe-gated), the Windows compression ioctls
/// on Windows — the same model on both platform arms.
#[cfg(any(target_os = "linux", target_os = "windows"))]
static NTFS: ntfs::Ntfs = ntfs::Ntfs;
/// APFS: both axes on macOS — decmpfs compression and whole-file
/// clonefile sharing.
#[cfg(target_os = "macos")]
static APFS: apfs::Apfs = apfs::Apfs;
/// ReFS: the dedup axis only (spec §3.3). The `min_block` in the model's
/// `granularity` is the static default — the volume's real cluster size
/// (`caps.block_size`, measured by the Windows capability probe) is the
/// runtime truth the conveyor uses.
#[cfg(target_os = "windows")]
static REFS: refs::Refs = refs::Refs;

pub fn detect(path: &Path) -> DetectedFs {
    // A failing stat (missing path, EACCES) degrades to `kind: None`
    // — same per-file unsupported-fs skip the kind factory implies.
    let kind_found = kind::detect(path).unwrap_or(None);
    // Per-axis selection stays inside one cfg block so a non-Linux build
    // sees a single `None` per axis, no dead arms.
    #[cfg(target_os = "linux")]
    let (compress, share) = match kind_found {
        // btrfs routes both axes; f2fs and ntfs3 have no share route —
        // compress only.
        Some(Kind::Btrfs) => (
            Some(&BTRFS as &'static dyn CompressFs),
            Some(&BTRFS as &'static dyn ShareFs),
        ),
        Some(Kind::F2fs) => (Some(&F2FS as &'static dyn CompressFs), None),
        Some(Kind::Ntfs) => (Some(&NTFS as &'static dyn CompressFs), None),
        _ => (None, None),
    };
    #[cfg(target_os = "windows")]
    let (compress, share) = match kind_found {
        // Windows detects by volume name (kind.rs); NTFS is the same
        // struct the Linux ntfs3 arm routes, ReFS shares range-wise
        // through block cloning — dedup only, no compress route.
        Some(Kind::Ntfs) => (Some(&NTFS as &'static dyn CompressFs), None),
        Some(Kind::Refs) => (None, Some(&REFS as &'static dyn ShareFs)),
        _ => (None, None),
    };
    #[cfg(target_os = "macos")]
    let (compress, share) = match kind_found {
        // macOS detects APFS by f_fstypename (kind.rs); the model routes
        // both axes — decmpfs compression and clonefile sharing.
        Some(Kind::Apfs) => (
            Some(&APFS as &'static dyn CompressFs),
            Some(&APFS as &'static dyn ShareFs),
        ),
        _ => (None, None),
    };
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    let (compress, share) = (None, None);
    DetectedFs {
        kind: kind_found,
        compress,
        share,
        // Sparse stays probe-first (spec §3); the punch model is wired by
        // the sparse tasks, not here.
        sparse: None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn detect_unknown_fs_is_unsupported_everywhere() {
        // tmpdir on the test host's FS. If the host FS maps to no Kind at
        // all, every axis is None — the unknown-fs contract. Known kinds
        // (btrfs here, NTFS/APFS on their native runners) route their
        // models, so the assertion is scoped to the unknown case.
        let dir = tempfile::tempdir().unwrap();
        let d = super::detect(dir.path());
        if d.kind.is_none() {
            assert!(d.compress.is_none());
            assert!(d.share.is_none());
            assert!(d.sparse.is_none());
        }
    }
}
