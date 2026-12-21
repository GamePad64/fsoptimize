//! The APFS model (spec §4.2): compression routed through the
//! `com.apple.decmpfs` xattr + libcompression primitives (Task 6's
//! [`crate::core::fs::os::macos`]), sharing routed through the
//! whole-file `clonefile(2)` clone. The routing answer and the static
//! per-file policy live here; the staged-commit mechanic (temp, verify,
//! rename) stays in the sibling `macos_backend` module — it is
//! orchestration over run results, not a routing decision.

use std::fs::File;
use std::io;
use std::path::Path;

use super::contract::algo::Algo;
use crate::core::fs::os::macos;

use super::{CompressFs, CompressRoute, Granularity, Policy, ShareFs, ShareRoute};

/// The named-skip floor: below this the decmpfs bookkeeping (an xattr,
/// often a resource fork) costs more than the saving on anything the
/// tool would produce. Mirrored verbatim from
/// `macos_backend::MIN_COMPRESSIBLE_SIZE` (const-asserted).
pub const MIN_COMPRESSIBLE_SIZE: u64 = 60 * 1024;

/// The inline-limit arithmetic the zlib policy is built on (the zlib
/// inline threshold and the 16-byte decmpfs head): 3786 bytes of zlib
/// payload fit inline. Whether a GIVEN payload fits is decided over the
/// compressed length — a run result — so the check stays tool-side
/// (`route_for` in `macos_backend`); the model owns the bound.
/// The format originals live in `os::macos::decmpfs` and are re-exported.
pub use macos::decmpfs::{DECMPFS_HEADER_SIZE, MAX_DECMPFS_XATTR_SIZE};

/// The APFS model. Stateless: everything per-file travels with the call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Apfs;

impl CompressFs for Apfs {
    fn route(&self) -> Option<CompressRoute> {
        Some(CompressRoute::MacosDecmpfs)
    }

    /// The macOS route's static policy (moved from
    /// `macos_backend`, task 8): the 60 KiB floor. The
    /// inline-xattr bound (3786 bytes of zlib payload →
    /// `TooLargeForInline`) is NOT movable here: it is decided over the
    /// COMPRESSED length (`route_for(algo, compressed_len)` in
    /// macos_backend), a run result — the brief's own criterion puts it
    /// tool-side. What the model owns is the limit arithmetic itself
    /// (the re-exported consts), which the tool checks against.
    fn per_file_policy(&self, file: &File, _algo: Algo) -> Policy {
        let size = file.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
        if size < MIN_COMPRESSIBLE_SIZE {
            return Policy::TooSmall;
        }
        Policy::Proceed
    }
}

#[cfg(target_os = "macos")]
impl ShareFs for Apfs {
    fn route(&self) -> Option<ShareRoute> {
        Some(ShareRoute::ApfsClonefile)
    }

    fn granularity(&self) -> Granularity {
        Granularity::WholeFile
    }

    /// APFS sharing is whole-file only (`clonefile(2)`); there is no
    /// range-sharing route, so the trait's range contract is unsupported.
    fn share_range(
        &self,
        _a: &File,
        _a_off: u64,
        _b: &File,
        _b_off: u64,
        _len: u64,
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "APFS has no range sharing: clonefile is a whole-file operation",
        ))
    }

    /// The whole-file clone, delegating to the OS primitive (Task 6).
    fn clone_file(&self, src: &Path, dst: &Path) -> io::Result<()> {
        macos::clone_file(src, dst)
    }
}

#[cfg(target_os = "macos")]
impl Apfs {
    /// The startup probe: one real clonefile(2) between two scratch files
    /// in `dir`. Answers, in one stroke, whether the volume clones at all
    /// and whether our privileges suffice — no filesystem name table.
    /// Moved here from the old `dedup::macos` act (Task 10): a probe of
    /// the share route is the model's knowledge, not the tool's.
    pub fn probe(&self, dir: &Path) -> io::Result<()> {
        use std::io::Write;
        let a = tempfile::NamedTempFile::new_in(dir)?;
        a.as_file().write_all(b"fsdedup clonefile probe")?;
        a.as_file().sync_all()?;
        // clonefile demands a nonexistent dst — the path form does that
        // naturally; the caller's temp file takes care of its own cleanup.
        let b = a.path().with_extension("probe-dst");
        let r = macos::clone_file(a.path(), &b);
        let _ = std::fs::remove_file(&b);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CompressFs, ShareFs};
    use super::*;

    #[test]
    fn apfs_compress_route_is_macos_decmpfs() {
        assert!(matches!(
            <Apfs as CompressFs>::route(&Apfs),
            Some(crate::core::fs::model::CompressRoute::MacosDecmpfs)
        ));
    }

    #[test]
    fn apfs_share_route_is_clonefile_whole_file() {
        assert!(matches!(
            <Apfs as ShareFs>::route(&Apfs),
            Some(crate::core::fs::model::ShareRoute::ApfsClonefile)
        ));
        assert!(matches!(
            Apfs.granularity(),
            crate::core::fs::model::Granularity::WholeFile
        ));
    }

    #[test]
    fn below_60k_is_too_small() {
        // The floor moved here from macos_backend (task 8); the boundary
        // is strict: 60 KiB exactly passes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small");
        std::fs::write(&path, vec![b'A'; 60 * 1024 - 1]).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(
            <Apfs as CompressFs>::per_file_policy(&Apfs, &f, Algo::Lzfse),
            Policy::TooSmall
        );
        std::fs::write(&path, vec![b'A'; 60 * 1024]).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        assert_eq!(
            <Apfs as CompressFs>::per_file_policy(&Apfs, &f, Algo::Lzfse),
            Policy::Proceed
        );
    }

    #[test]
    fn inline_limit_arithmetic_matches_the_backend_mirror() {
        // 3802 - 16 = 3786 bytes of zlib payload fit inline; the policy
        // re-exports the same consts the backend const-asserts.
        assert_eq!(MAX_DECMPFS_XATTR_SIZE - DECMPFS_HEADER_SIZE, 3786);
    }

    #[test]
    fn apfs_clone_file_refuses_off_macos_paths_gracefully() {
        // On any host the clone of a nonexistent path must be an error,
        // never a panic (on macOS: ENOENT via clonefile(2); off macOS the
        // ShareFs impl is not compiled and this test exercises only the
        // route/granularity assertions above).
        #[cfg(target_os = "macos")]
        {
            let err = Apfs
                .clone_file(Path::new("/nonexistent-src"), Path::new("/nonexistent-dst"))
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
        }
    }
}
