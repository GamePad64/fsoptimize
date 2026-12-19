//! The Windows NTFS route (spec §4.1): LZNT1 via `FSCTL_SET_COMPRESSION`
//! on the open file, in place — the NTFS analog of the btrfs defrag.
//!
//! Module layout: the Windows-only primitives (`set_compression`,
//! `GetCompressedFileSizeW`, `GetFileAttributesW`) are cfg'd to
//! `target_os = "windows"`; the pure verdict logic below them is built
//! everywhere so the unit tests run (and are pinned) on Linux too — the
//! same discipline as fs-core's platform-free retrieval-map walk.
//!
//! Decisions worth writing down:
//! - The attribute check is the idempotency guard: a file whose
//!   `FILE_ATTRIBUTE_COMPRESSED` bit is set is already compressed — the
//!   decision layer's extent-flag route (FIEMAP ENCODED) does not exist
//!   on Windows, because the retrieval-pointer map carries no
//!   compressed/sharing flags at all.
//! - `FSCTL_SET_COMPRESSION` is an in-place rewrite, like the btrfs
//!   defrag. Sharing: extent sharing is a Linux FIEMAP concept; the
//!   Windows extent maps fs-core builds carry no SHARED flag, so
//!   `decide::shared_bytes` answers 0 and the unshared metric reports
//!   honestly that this route observed (and could not break) no sharing —
//!   it does not privatize blocks the way the copy-swap rewrite does.
//! - The before/after metric is `GetCompressedFileSizeW` (the on-disk
//!   size), not `metadata().len()` — on a compressed NTFS file the
//!   logical length does not move; only the allocation shrinks.
//!
//! The WOF algorithms (xpress4k/8k/16k, lzx) are Task 4.

use std::io;

use crate::backend::{Backend, FileCtx, Outcome, SkipKind};
use crate::decide::{self, Decision};

/// The pure idempotency verdict: does the `FILE_ATTRIBUTE_COMPRESSED`
/// attribute alone settle this file? True → already compressed (skip
/// unconditionally, spec §2.5 as amended — conversion is out of scope);
/// false → the decision layer and the ioctl take over. Windows-only
/// callers, pure function: unit-tested on every platform.
fn lznt1_verdict(attr_has_compressed: bool) -> bool {
    attr_has_compressed
}

/// The backend for NTFS on Windows: one `FSCTL_SET_COMPRESSION` with
/// `COMPRESSION_FORMAT_LZNT1` per file (spec §4.1).
pub struct NtfsBackend;

impl Backend for NtfsBackend {
    fn process_file(&self, ctx: &FileCtx) -> io::Result<Outcome> {
        // 1. Idempotency: the compressed attribute settles it before any
        //    extent work (see the module notes — no FIEMAP-style flag
        //    exists on Windows).
        if lznt1_verdict(attr_compressed(&ctx.path)?) {
            return Ok(Outcome::AlreadyCompressed);
        }

        // 2. The same decision layer as the Linux backends: shared-extent
        //    policy (moot on Windows — see the module notes) and rewrite.
        match decide::plan(&ctx.extents, ctx.algo.is_some(), ctx.skip_shared) {
            Decision::Already => return Ok(Outcome::AlreadyCompressed),
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Rewrite => {}
        }

        // 3. The on-disk size is the metric, before the ioctl so the
        //    delta is the honest before/after pair.
        let allocated_before = compressed_size(&ctx.path)?;

        // 4. Dry-run: nothing is written; the sizes stay equal.
        if ctx.dry_run {
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                unshared: 0,
            });
        }

        // 5. The route itself. A volume/filesystem that refuses the
        //    control code (classified `Unsupported` by fs-core) is a loud
        //    skip, not an error — the user asked for compression on
        //    storage that cannot do it (spec loud-skip rule).
        match set_compression(&ctx.file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                return Ok(Outcome::Skipped(SkipKind::CompressionUnsupported));
            }
            Err(e) => return Err(e),
        }

        let allocated_after = compressed_size(&ctx.path)?;
        // The in-place ioctl does not privatize sharing, and the Windows
        // extent map carries no SHARED flags — unshared is 0 by
        // construction (see the module notes).
        Ok(Outcome::Compressed {
            logical: ctx.size,
            allocated_before,
            allocated_after,
            unshared: decide::shared_bytes(&ctx.extents),
        })
    }
}

pub static NTFS_BACKEND: NtfsBackend = NtfsBackend;

// Windows-only primitives: the syscalls and their fs-core wrappers do not
// exist (and must not be compiled) on other platforms. The stubs below
// keep the module (and its pure-logic tests) compiling on every platform;
// they are never called there — the only caller, `NtfsBackend`, is routed
// on Windows alone.
#[cfg(target_os = "windows")]
fn attr_compressed(path: &std::path::Path) -> io::Result<bool> {
    fs_core::fs::os::windows::is_compressed(path)
}

#[cfg(not(target_os = "windows"))]
fn attr_compressed(_path: &std::path::Path) -> io::Result<bool> {
    unreachable!("the NTFS backend is routed on Windows only")
}

#[cfg(target_os = "windows")]
fn compressed_size(path: &std::path::Path) -> io::Result<u64> {
    fs_core::fs::os::windows::compressed_file_size(path)
}

#[cfg(not(target_os = "windows"))]
fn compressed_size(_path: &std::path::Path) -> io::Result<u64> {
    unreachable!("the NTFS backend is routed on Windows only")
}

/// LZNT1 through `FSCTL_SET_COMPRESSION` on the open handle. The
/// algorithm is fixed by this route: `--algo lznt1` is the only NTFS
/// algorithm that reaches this backend (the orchestrator's rejection
/// table routes the rest; Task 4 adds the WOF backends).
#[cfg(target_os = "windows")]
fn set_compression(file: &std::fs::File) -> io::Result<()> {
    fs_core::fs::os::windows::set_compression(
        file,
        fs_core::fs::os::windows::COMPRESSION_FORMAT_LZNT1,
    )
}

#[cfg(not(target_os = "windows"))]
fn set_compression(_file: &std::fs::File) -> io::Result<()> {
    unreachable!("the NTFS backend is routed on Windows only")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lznt1_already_compressed_by_attribute() {
        assert!(lznt1_verdict(true));
        assert!(!lznt1_verdict(false));
    }

    #[test]
    fn the_ntfs_backend_is_the_static_the_router_names() {
        // The router (`run::backend_for`) hands out `&'static dyn Backend`;
        // the static must exist and coerce on every platform the module
        // compiles on.
        let backend: &'static dyn Backend = &NTFS_BACKEND;
        let _ = backend;
    }

    #[test]
    fn shared_bytes_of_a_windows_map_is_zero() {
        // The Windows extent map carries no FIEMAP flags (fs-core's
        // retrieval walk has no sharing concept) — the unshared metric is
        // 0 by construction, never a fabricated number.
        let exts = vec![fs_core::fs::Extent {
            logical: 0,
            physical: 0,
            len: 4096,
            flags: fs_core::fs::ExtentFlags(0),
        }];
        assert_eq!(decide::shared_bytes(&exts), 0);
    }
}
