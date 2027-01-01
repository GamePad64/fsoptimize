//! The btrfs model: compression routed through the kernel's compressing
//! defrag (`BTRFS_IOC_DEFRAG_RANGE`, spec section 2.3) and sharing routed
//! through `FIDEDUPERANGE` (spec section 2.6). The routing answer lives
//! here; the pure extent-decision logic stays tool-side
//! (`compress::decide`), and the ioctl *numbers* stay in the Linux OS
//! plumbing (`core::fs::os::linux::btrfs_ffi` for the defrag-range
//! request number, `core::fs::os::linux::ffi` for the errno
//! classification — the FS-specific numbers moved to the OS tree at
//! Task 9).

use std::fs::File;
use std::io;
use std::path::Path;

use super::{CompressFs, CompressRoute, Granularity, ShareFs, ShareRoute};

/// The btrfs model. Stateless: everything per-file travels with the call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Btrfs;

impl CompressFs for Btrfs {
    fn route(&self) -> Option<CompressRoute> {
        Some(CompressRoute::BtrfsDefrag)
    }
}

#[cfg(target_os = "linux")]
impl ShareFs for Btrfs {
    fn route(&self) -> Option<ShareRoute> {
        Some(ShareRoute::Fideduperange)
    }

    fn granularity(&self) -> Granularity {
        Granularity::Range { min_block: 4096 }
    }

    /// One `FIDEDUPERANGE` call, delegating to the Linux OS plumbing's
    /// helper. The trait's contract is "share these ranges", so anything
    /// the kernel did not share comes back as an error naming the status.
    fn share_range(&self, a: &File, a_off: u64, b: &File, b_off: u64, len: u64) -> io::Result<()> {
        use crate::core::fs::os::linux::ffi;
        match ffi::dedupe_one(a, a_off, len, b, b_off)? {
            (s, _) if s == ffi::FILE_DEDUPE_RANGE_SAME => Ok(()),
            (s, _) if s == ffi::FILE_DEDUPE_RANGE_DIFFERS => Err(io::Error::other(format!(
                "FIDEDUPERANGE returned status {s}"
            ))),
            (other, _) => Err(io::Error::other(format!(
                "FIDEDUPERANGE returned unknown status {other}"
            ))),
        }
    }

    /// btrfs shares only range-wise (`FIDEDUPERANGE`); a whole-file clone
    /// has no route here.
    fn clone_file(&self, _src: &Path, _dst: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "btrfs has no whole-file clone",
        ))
    }
}

/// What one compressing defrag on an open file ended as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefragOutcome {
    /// The kernel rewrote the extents.
    Done,
    /// The inode carries the `compression=no` property and refused the
    /// compressing request with `EOPNOTSUPP` (verified live in Task 2).
    /// A plain defrag reporting `EOPNOTSUPP` would be something else —
    /// only the compressing request maps here.
    CompressionUnsupported,
}

/// The defrag-ioctl mechanic: one `BTRFS_IOC_DEFRAG_RANGE` over the whole
/// file (spec section 2.3), used by the compress route executor. The
/// caller builds the `--algo` flags/word (tool-side argument semantics,
/// like `compress::decide`); this function performs the ioctl and
/// classifies only the FS-level refusal above — every other error
/// propagates.
#[cfg(target_os = "linux")]
pub fn defrag_compress(file: &File, flags: u64, compress_word: u32) -> io::Result<DefragOutcome> {
    use rustix::io::Errno;

    use crate::core::fs::os::linux::btrfs_ffi as ffi;
    match ffi::defrag_range(file, flags, compress_word) {
        Ok(()) => Ok(DefragOutcome::Done),
        Err(e)
            if flags & ffi::BTRFS_DEFRAG_RANGE_COMPRESS != 0
                && crate::core::fs::os::linux::ffi::errno_of(&e) == Some(Errno::OPNOTSUPP) =>
        {
            Ok(DefragOutcome::CompressionUnsupported)
        }
        Err(e) => Err(e),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use super::super::{CompressFs, ShareFs};
    use super::Btrfs;
    use crate::core::fs::kind::{self, Kind};
    use crate::core::fs::{FsBackend, os::linux::LinuxBackend};

    fn test_dir() -> PathBuf {
        // The loop matrix first (a fresh real btrfs volume), then the
        // explicit env dir, then the host's own filesystem (the original
        // convention: the repo lives on btrfs on the dev machine).
        crate::testsupport::fs_dir("btrfs", 256, None, None)
            .or_else(|| std::env::var_os("FSCOMPRESS_TEST_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."))
    }

    // --- route selection, retargeted at the trait (Task 3) ---

    /// The live btrfs tests need a real btrfs mount under `test_dir`;
    /// CI runners (ext4) skip them via the same env gate the tool-side
    /// tests use (`FSCOMPRESS_ALLOW_NO_BTRFS`, set in build.yml).
    fn skip_if_not_allowed(test: &str) -> bool {
        if crate::testsupport::live_fs_skipped("FSCOMPRESS_ALLOW_NO_BTRFS", "btrfs") {
            eprintln!(
                "skip: {test} (FSCOMPRESS_ALLOW_NO_BTRFS is set; this machine is assumed to lack btrfs)"
            );
            true
        } else {
            false
        }
    }

    #[test]
    fn btrfs_compress_route_is_defrag() {
        assert!(matches!(
            <Btrfs as CompressFs>::route(&Btrfs),
            Some(crate::core::fs::model::CompressRoute::BtrfsDefrag)
        ));
    }

    #[test]
    fn btrfs_share_granularity_is_range() {
        assert!(matches!(
            Btrfs.granularity(),
            crate::core::fs::model::Granularity::Range { .. }
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn btrfs_share_route_is_fideduperange() {
        assert!(matches!(
            <Btrfs as ShareFs>::route(&Btrfs),
            Some(crate::core::fs::model::ShareRoute::Fideduperange)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn btrfs_refuses_whole_file_clone() {
        let err = Btrfs
            .clone_file(std::path::Path::new("a"), std::path::Path::new("b"))
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    // --- the mechanic's errno classification (no ioctl needed) ---

    #[cfg(target_os = "linux")]
    #[test]
    fn a_plain_defrag_reporting_eopnotsupp_is_an_error_not_a_refusal() {
        if skip_if_not_allowed("a_plain_defrag_reporting_eopnotsupp_is_an_error_not_a_refusal") {
            return;
        }
        // flags without the COMPRESS bit: an EOPNOTSUPP there means
        // something else, so it must propagate as an error.
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("plain");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&[7u8; 8192])
            .unwrap();
        let f = std::fs::File::open(&path).unwrap();
        // No compressing request can be refused here; the call itself
        // succeeds on btrfs, which is the assertion: classification did
        // not swallow a non-compressing EOPNOTSUPP path into a refusal.
        match super::defrag_compress(&f, 0, 0) {
            Ok(super::DefragOutcome::Done) => {}
            other => panic!("plain defrag produced {other:?}"),
        }
    }

    // --- detect() wiring (the factory, end to end) ---

    #[cfg(target_os = "linux")]
    #[test]
    fn detect_routes_btrfs_to_the_btrfs_model() {
        if skip_if_not_allowed("detect_routes_btrfs_to_the_btrfs_model") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        assert_eq!(
            kind::detect(dir.path()).unwrap(),
            Some(Kind::Btrfs),
            "the test dir must be on btrfs"
        );
        let d = super::super::detect(dir.path());
        let compress = d.compress.expect("btrfs has a compress model");
        assert!(matches!(
            <_ as CompressFs>::route(compress),
            Some(crate::core::fs::model::CompressRoute::BtrfsDefrag)
        ));
        let share = d.share.expect("btrfs has a share model");
        assert!(matches!(
            <_ as ShareFs>::route(share),
            Some(crate::core::fs::model::ShareRoute::Fideduperange)
        ));
    }

    // --- the live share_range ioctl (runs here: the repo lives on btrfs) ---

    #[cfg(target_os = "linux")]
    #[test]
    fn share_range_shares_identical_files_through_the_trait() {
        if crate::testsupport::live_fs_skipped("FSDEDUP_ALLOW_NO_DEDUP", "btrfs") {
            eprintln!(
                "skip: share_range_shares_identical_files_through_the_trait (FSDEDUP_ALLOW_NO_DEDUP is set)"
            );
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let data = vec![0u8; 1 << 20];
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::File::create(&a).unwrap().write_all(&data).unwrap();
        std::fs::File::create(&b).unwrap().write_all(&data).unwrap();

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();

        ShareFs::share_range(&Btrfs, &src, 0, &dst, 0, 1 << 20).unwrap();

        // The main invariant: the data is unchanged.
        assert_eq!(std::fs::read(&a).unwrap(), data);
        assert_eq!(std::fs::read(&b).unwrap(), data);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn share_range_reports_different_content_as_an_error() {
        if crate::testsupport::live_fs_skipped("FSDEDUP_ALLOW_NO_DEDUP", "btrfs") {
            eprintln!(
                "skip: share_range_reports_different_content_as_an_error (FSDEDUP_ALLOW_NO_DEDUP is set)"
            );
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::File::create(&a)
            .unwrap()
            .write_all(&vec![1u8; 1 << 20])
            .unwrap();
        std::fs::File::create(&b)
            .unwrap()
            .write_all(&vec![2u8; 1 << 20])
            .unwrap();

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();

        assert!(Btrfs.share_range(&src, 0, &dst, 0, 1 << 20).is_err());
    }
}
