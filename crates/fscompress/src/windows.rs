//! The Windows NTFS route (spec §4.1/§4.2): LZNT1 via
//! `FSCTL_SET_COMPRESSION` and the WOF algorithms (xpress4k/8k/16k, lzx)
//! via `FSCTL_SET_EXTERNAL_BACKING` on the open file, in place — the
//! NTFS analog of the btrfs defrag.
//!
//! Module layout: the Windows-only primitives (`set_compression`,
//! `set_external_backing`, `GetCompressedFileSizeW`,
//! `GetFileAttributesW`) are cfg'd to `target_os = "windows"`; the pure
//! verdict logic below them is built everywhere so the unit tests run
//! (and are pinned) on Linux too — the same discipline as fs-core's
//! platform-free retrieval-map walk.
//!
//! Decisions worth writing down:
//! - The attribute check is the LZNT1 idempotency guard: a file whose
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
//! - The LZNT1 before/after metric is `GetCompressedFileSizeW` (the
//!   on-disk size), not `metadata().len()` — on a compressed NTFS file
//!   the logical length does not move; only the allocation shrinks.
//! - The WOF route's idempotency marker is the documented WOF query
//!   `WofIsExternalFile` (wofutil.dll — fs-core's `is_external_file`, the
//!   query compact.exe uses). FOUR markers were tried live on Windows 11
//!   26300 before this one held, and the failures are the documentation:
//!   the WOF filter hides the placeholder's state from every ordinary
//!   file query:
//!   1. the reparse tag — invisible: `FileAttributeTagInfo` keeps
//!      answering tag 0 on externally backed files (`fsutil reparsepoint
//!      query` errors 4390, no ReparsePoint attribute), so a tag check
//!      re-compressed already-WOF files every run;
//!   2. the `:WofCompressedData:$DATA` stream — hidden: the WOF filter
//!      intercepts stream enumeration, so FindFirstStreamW, `dir /r` and
//!      `Get-Item -Stream *` all show only `:$DATA` while `fsutil file
//!      layout` shows the ADS — a stream check also re-compressed;
//!   3. `FileCompressionInfo` — answers NONE even on an X-flagged WOF
//!      file (standalone probe: format=0, CompressedFileSize = logical),
//!      so a format check also re-compressed;
//!   4. `WofIsExternalFile` — THE documented query, and the only one of
//!      the four that sees the truth on this build.
//!   Because the query also reports the provider and, for the FILE
//!   provider (2), the algorithm and flags the file was compressed with,
//!   the notes can say which mechanism holds a given file — but algorithm
//!   conversion is out of scope (spec §2.5 as amended), so ANY external
//!   file answers AlreadyCompressed regardless of its recorded algorithm.
//!   The LZNT1 route keeps its own marker (the `FILE_ATTRIBUTE_COMPRESSED`
//!   attribute + `decide::plan`): the two routes have different markers
//!   because their mechanisms answer different queries — the attribute is
//!   the legacy NTFS compression flag compact.exe's checkbox shows, while
//!   `WofIsExternalFile` is the WOF-specific state query. The WOF route's
//!   before/after metric is `FILE_STANDARD_INFO.AllocationSize` — a WOF
//!   placeholder's logical length (and `GetCompressedFileSizeW` answer)
//!   stays the payload-free logical size while the allocation collapses
//!   to the compressed payload.
//! - The two mechanisms are mutually exclusive per file (spec §2 fact 1),
//!   and `--algo` names which one runs: lznt1 → the compression ioctl,
//!   the WOF names → the external-backing ioctl. The orchestrator's
//!   rejection table already refused non-NTFS algos, so an unmapped algo
//!   reaching the backend is defensive, not reachable.

use std::io;

use crate::backend::{Backend, FileCtx, Outcome, SkipKind};
use crate::cli::Algo;
use crate::decide::{self, Decision};

/// The WOF algorithm ids the pure mapping below needs — mirrored locally
/// because fs-core's `os::windows` module (where the re-exported
/// windows-sys constants live) is compiled on Windows only, while this
/// module and its tests build everywhere. The const-assert block pins the
/// mirrors to fs-core's constants on Windows, so the two cannot drift
/// apart: if a windows-sys upgrade or an fs-core edit moves a value, the
/// Windows build stops here (the asserts compare REAL distinct constants
/// — the mirror against the fs-core re-export — not a constant against
/// itself).
///
/// Values per winioctl.h as verified live on Windows: the FILE provider's
/// algorithm numbering is XPRESS4K=0, LZX=1, XPRESS8K=2, XPRESS16K=3
/// (`FILE_PROVIDER_COMPRESSION_*`).
const WOF_ALGO_XPRESS4K: u32 = 0;
const WOF_ALGO_XPRESS8K: u32 = 2;
const WOF_ALGO_XPRESS16K: u32 = 3;
const WOF_ALGO_LZX: u32 = 1;

#[cfg(target_os = "windows")]
const _: () = {
    assert!(WOF_ALGO_XPRESS4K == fs_core::fs::os::windows::FILE_PROVIDER_COMPRESSION_XPRESS4K);
    assert!(WOF_ALGO_XPRESS8K == fs_core::fs::os::windows::FILE_PROVIDER_COMPRESSION_XPRESS8K);
    assert!(WOF_ALGO_XPRESS16K == fs_core::fs::os::windows::FILE_PROVIDER_COMPRESSION_XPRESS16K);
    assert!(WOF_ALGO_LZX == fs_core::fs::os::windows::FILE_PROVIDER_COMPRESSION_LZX);
};

/// The pure idempotency verdict: does the `FILE_ATTRIBUTE_COMPRESSED`
/// attribute alone settle this file? True → already compressed (skip
/// unconditionally, spec §2.5 as amended — conversion is out of scope);
/// false → the decision layer and the ioctl take over. Windows-only
/// callers, pure function: unit-tested on every platform.
fn lznt1_verdict(attr_has_compressed: bool) -> bool {
    attr_has_compressed
}

/// The pure WOF idempotency verdict: does the `WofIsExternalFile` answer
/// settle this file? Any externally backed file is already compressed by
/// SOME mechanism, and algorithm conversion is out of scope (spec §2.5
/// as amended) — so the honest answer is AlreadyCompressed for any
/// external file, regardless of which provider or algorithm holds it.
/// Windows-only callers, pure function: unit-tested on every platform.
fn wof_verdict(is_external: bool) -> bool {
    is_external
}

/// The `--algo` → WOF algorithm-identifier mapping (spec §4.2): the four
/// XPRESS/LZX names map to their `FILE_PROVIDER_COMPRESSION_*` ids;
/// everything else (lznt1 has its own ioctl; zstd/zlib/lzo are not NTFS
/// names at all) is `None`. Pure function: unit-tested on every platform.
fn wof_algo(algo: Algo) -> Option<u32> {
    match algo {
        Algo::Xpress4k => Some(WOF_ALGO_XPRESS4K),
        Algo::Xpress8k => Some(WOF_ALGO_XPRESS8K),
        Algo::Xpress16k => Some(WOF_ALGO_XPRESS16K),
        Algo::Lzx => Some(WOF_ALGO_LZX),
        Algo::Lznt1 | Algo::Zstd | Algo::Zlib | Algo::Lzo => None,
    }
}

/// The backend for NTFS on Windows: one ioctl per file —
/// `FSCTL_SET_COMPRESSION` with `COMPRESSION_FORMAT_LZNT1` for `--algo
/// lznt1` (spec §4.1), `FSCTL_SET_EXTERNAL_BACKING` with the mapped
/// algorithm for the WOF names (spec §4.2; the kernel compresses the
/// file itself, no userspace codec).
pub struct NtfsBackend;

impl Backend for NtfsBackend {
    fn process_file(&self, ctx: &FileCtx) -> io::Result<Outcome> {
        // The orchestrator carries `--algo` into every context; on NTFS it
        // is mandatory (the no-algo files were skipped before the backend
        // ran), so this is a defensive arm, not a reachable one.
        let Some((algo, _level)) = ctx.algo else {
            return Ok(Outcome::Skipped(SkipKind::AlgoRejected {
                reason: "algo-required-ntfs",
                remedy: "pass --algo (lznt1, or xpress4k|xpress8k|xpress16k|lzx on Windows)",
            }));
        };
        match wof_algo(algo) {
            // The WOF route (spec §4.2).
            Some(algo_id) => self.process_wof(ctx, algo_id),
            // LZNT1 has its own ioctl; anything else was refused by the
            // orchestrator's rejection table before a backend was chosen
            // — landing here would mean a non-NTFS algo reached an NTFS
            // backend, so it is a named skip, not a silent rewrite.
            None if algo == Algo::Lznt1 => self.process_lznt1(ctx),
            None => Ok(Outcome::Skipped(SkipKind::AlgoRejected {
                reason: "algo-rejected-ntfs-lznt1-only",
                remedy: "use --algo lznt1 (or xpress4k|xpress8k|xpress16k|lzx on Windows)",
            })),
        }
    }
}

impl NtfsBackend {
    /// The LZNT1 route (spec §4.1): the compressed attribute as the
    /// idempotency guard, the shared decision layer, then
    /// `FSCTL_SET_COMPRESSION` in place.
    fn process_lznt1(&self, ctx: &FileCtx) -> io::Result<Outcome> {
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
                delta_known: true,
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
            delta_known: true,
            unshared: decide::shared_bytes(&ctx.extents),
        })
    }

    /// The WOF route (spec §4.2): `WofIsExternalFile` as the idempotency
    /// guard, the shared decision layer, then
    /// `FSCTL_SET_EXTERNAL_BACKING` — the kernel compresses the file
    /// itself and converts it to a WOF placeholder.
    fn process_wof(&self, ctx: &FileCtx, algo_id: u32) -> io::Result<Outcome> {
        // 1. Idempotency: an externally backed file is already compressed
        //    (see the module notes — the reparse tag, the WofCompressedData
        //    stream and the compression format are all invisible to their
        //    queries on Win11 26300; spec §2.5 as amended — conversion
        //    between algorithms is out of scope).
        let (is_external, _provider, info) = is_external_file(&ctx.path)?;
        if let Some((algorithm, _flags)) = info {
            tracing::debug!(
                path = %ctx.path.display(),
                provider = _provider,
                algorithm,
                "file is already externally backed"
            );
        }
        if wof_verdict(is_external) {
            return Ok(Outcome::AlreadyCompressed);
        }

        // 2. The same decision layer as every other route: shared-extent
        //    policy (moot on Windows — see the module notes) and rewrite.
        match decide::plan(&ctx.extents, ctx.algo.is_some(), ctx.skip_shared) {
            Decision::Already => return Ok(Outcome::AlreadyCompressed),
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Rewrite => {}
        }

        // 3. The allocation is the metric, before the ioctl (see the
        //    module notes: a WOF placeholder's allocation IS the payload,
        //    so the before/after pair is the honest delta).
        let allocated_before = allocated_size(&ctx.file)?;

        // 4. Dry-run: nothing is written; the sizes stay equal.
        if ctx.dry_run {
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                delta_known: true,
                unshared: 0,
            });
        }

        // 5. The route itself. A filesystem that refuses the control code
        //    (classified `Unsupported` by fs-core) is a loud skip, not an
        //    error (spec loud-skip rule).
        match set_external_backing(&ctx.file, algo_id) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                return Ok(Outcome::Skipped(SkipKind::CompressionUnsupported));
            }
            Err(e) => return Err(e),
        }

        let allocated_after = allocated_size(&ctx.file)?;
        // The ioctl converts in place and does not privatize sharing, and
        // the Windows extent map carries no SHARED flags — unshared is 0
        // by construction (see the module notes).
        Ok(Outcome::Compressed {
            logical: ctx.size,
            allocated_before,
            allocated_after,
            delta_known: true,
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

#[cfg(target_os = "windows")]
fn is_external_file(
    path: &std::path::Path,
) -> io::Result<(bool, u32, Option<(u32, u32)>)> {
    fs_core::fs::os::windows::is_external_file(path)
}

#[cfg(not(target_os = "windows"))]
fn is_external_file(
    _path: &std::path::Path,
) -> io::Result<(bool, u32, Option<(u32, u32)>)> {
    unreachable!("the NTFS backend is routed on Windows only")
}

#[cfg(target_os = "windows")]
fn allocated_size(file: &std::fs::File) -> io::Result<u64> {
    fs_core::fs::os::windows::allocated_size(file)
}

#[cfg(not(target_os = "windows"))]
fn allocated_size(_file: &std::fs::File) -> io::Result<u64> {
    unreachable!("the NTFS backend is routed on Windows only")
}

/// LZNT1 through `FSCTL_SET_COMPRESSION` on the open handle. The
/// algorithm is fixed by this route: the compression state
/// `COMPRESSION_FORMAT_LZNT1` is what NTFS's legacy compression mechanism
/// implements (spec §4.1).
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

/// The WOF route through `FSCTL_SET_EXTERNAL_BACKING` on the open handle
/// with `algo_id` (a `FILE_PROVIDER_COMPRESSION_*` constant): the kernel
/// compresses and converts to a WOF placeholder (spec §4.2).
#[cfg(target_os = "windows")]
fn set_external_backing(file: &std::fs::File, algo_id: u32) -> io::Result<()> {
    fs_core::fs::os::windows::set_external_backing(file, algo_id)
}

#[cfg(not(target_os = "windows"))]
fn set_external_backing(_file: &std::fs::File, _algo_id: u32) -> io::Result<()> {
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
    fn wof_already_compressed_by_wof_query() {
        // Any externally backed file settles the WOF route (conversion is
        // out of scope, whichever provider/algorithm holds it); a file
        // the WOF query calls non-external does not. (The underlying
        // WofIsExternalFile call is exercised live; this pins the
        // verdict's polarity.)
        assert!(wof_verdict(true));
        assert!(!wof_verdict(false));
    }

    #[test]
    fn wof_algorithm_mapping() {
        assert_eq!(
            wof_algo(Algo::Xpress4k),
            Some(WOF_ALGO_XPRESS4K)
        );
        assert_eq!(
            wof_algo(Algo::Xpress8k),
            Some(WOF_ALGO_XPRESS8K)
        );
        assert_eq!(
            wof_algo(Algo::Xpress16k),
            Some(WOF_ALGO_XPRESS16K)
        );
        assert_eq!(
            wof_algo(Algo::Lzx),
            Some(WOF_ALGO_LZX)
        );
        assert_eq!(wof_algo(Algo::Lznt1), None);
        assert_eq!(wof_algo(Algo::Zstd), None);
        assert_eq!(wof_algo(Algo::Zlib), None);
        assert_eq!(wof_algo(Algo::Lzo), None);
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
