//! The ReFS model (spec §3.3): sharing routed through ReFS block cloning
//! (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`). The routing answer lives here;
//! the ioctl itself is the OS primitive in
//! [`crate::core::fs::os::windows::duplicate_extents`], and the volume
//! cluster size — the route's clone granularity — is what the Windows
//! capability probe already measures (`caps.block_size`).
//!
//! Windows-gated: ReFS block cloning is a Windows-only control code.

use std::fs::File;
use std::io;
use std::path::Path;

use super::{Granularity, ShareFs, ShareRoute};

/// The ReFS model. Stateless: everything per-file travels with the call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Refs;

impl ShareFs for Refs {
    fn route(&self) -> Option<ShareRoute> {
        Some(ShareRoute::RefsBlockClone)
    }

    /// Range-granular sharing; the FS's minimum block is the volume
    /// cluster size (4 KiB default, 64 KiB at format time) — the same
    /// `caps.block_size` the Windows capability probe reports. The
    /// constant below is the static answer only: the volume's runtime
    /// cluster size (`caps.block_size`) is the truth the conveyor uses.
    fn granularity(&self) -> Granularity {
        Granularity::Range { min_block: 4096 }
    }

    /// One `FSCTL_DUPLICATE_EXTENTS_TO_FILE` call, delegating to the
    /// Windows OS primitive. The trait's contract is "share these
    /// ranges"; the ioctl shares-or-errors — a volume without block
    /// cloning surfaces the raw Win32 verdict the primitive's consumers
    /// already classify.
    fn share_range(&self, a: &File, a_off: u64, b: &File, b_off: u64, len: u64) -> io::Result<()> {
        crate::core::fs::os::windows::duplicate_extents(a, a_off, b, b_off, len)
    }

    /// ReFS shares only range-wise; a whole-file clone has no route here.
    fn clone_file(&self, _src: &Path, _dst: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ReFS has no whole-file clone",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_share_route_is_block_clone_range_granular() {
        assert!(matches!(
            <Refs as ShareFs>::route(&Refs),
            Some(ShareRoute::RefsBlockClone)
        ));
        assert!(matches!(
            Refs.granularity(),
            Granularity::Range { min_block: 4096 }
        ));
    }

    #[test]
    fn refs_has_no_whole_file_clone() {
        let err = Refs
            .clone_file(Path::new("/nonexistent-src"), Path::new("/nonexistent-dst"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
