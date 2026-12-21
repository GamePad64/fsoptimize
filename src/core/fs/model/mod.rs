//! Per-FS models (spec §3): one struct per filesystem, implementing the
//! per-tool contracts from [`traits`]. The single factory [`detect`] is
//! the only place cfg selection happens for FS routing.

pub mod generic;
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

pub fn detect(path: &Path) -> DetectedFs {
    DetectedFs {
        // A failing stat (missing path, EACCES) degrades to `kind: None`
        // — same per-file unsupported-fs skip the kind factory implies.
        kind: kind::detect(path).unwrap_or(None),
        compress: None,
        share: None,
        sparse: None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn detect_unknown_fs_is_unsupported_everywhere() {
        // tmpdir on the test host's FS. If the host FS maps to a Kind,
        // this still passes: no FS model implements any trait yet, so all
        // axes are None regardless of kind.
        let dir = tempfile::tempdir().unwrap();
        let d = super::detect(dir.path());
        assert!(d.compress.is_none());
        assert!(d.share.is_none());
        assert!(d.sparse.is_none());
    }
}
