//! Per-FS models (spec §3): one struct per filesystem, implementing the
//! per-tool contracts from [`traits`]. The single factory [`detect`] is
//! the only place cfg selection happens for FS routing.

#[cfg(target_os = "linux")]
pub mod btrfs;
#[cfg(target_os = "linux")]
pub mod f2fs;
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub mod ntfs;
// The ntfs3 empirical probe is a Linux mechanic; it travels with the
// Ntfs model (Task 7) and stays verbatim from `compress::ntfs_probe`.
pub mod generic;
#[cfg(target_os = "linux")]
pub mod ntfs_probe;
pub mod traits;

// Re-exported as the model API surface; unused until the per-FS structs
// (later tasks) and their consumers reference them.
#[allow(unused_imports)]
pub use traits::{
    CompressFs, CompressRoute, Granularity, ShareFs, ShareRoute, SparseFs, SparseRoute,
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
        // Windows detects NTFS by volume name (kind.rs); the model is the
        // same struct the Linux ntfs3 arm routes.
        Some(Kind::Ntfs) => (Some(&NTFS as &'static dyn CompressFs), None),
        _ => (None, None),
    };
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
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
        // tmpdir on the test host's FS. If the host FS maps to a Kind
        // other than btrfs, the compress/share axes are still None: no
        // other FS model is wired yet.
        let dir = tempfile::tempdir().unwrap();
        let d = super::detect(dir.path());
        if d.kind != Some(crate::core::fs::kind::Kind::Btrfs) {
            assert!(d.compress.is_none());
            assert!(d.share.is_none());
        }
        assert!(d.sparse.is_none());
    }
}
