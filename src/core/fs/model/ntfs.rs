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
//! - The WOF route does NOT try to detect an already-WOF file before the
//!   ioctl — every user-mode query returns the DECOMPRESSED view on this
//!   Windows build (11 26300), live-verified with a standalone probe
//!   against a compact-verified WOF file (X flag, WofCompressedData ADS
//!   in raw MFT, allocated 176K < logical 276K):
//!   1. the reparse tag — `FileAttributeTagInfo` answers tag 0, even with
//!      the handle opened OPEN_REPARSE_POINT|BACKUP_SEMANTICS
//!      (`fsutil reparsepoint query` errors 4390);
//!   2. the `:WofCompressedData:$DATA` stream — FindFirstStreamW, `dir /r`
//!      and `Get-Item -Stream *` show only `:$DATA` while `fsutil file
//!      layout` shows the ADS;
//!   3. `GetFileInformationByHandleEx(FileCompressionInfo)` — answers
//!      format NONE with the logical size;
//!   4. `WofIsExternalFile` — S_OK with is_external=FALSE (wofutil.dll is
//!      stubbed on this build);
//!   5. `NtQueryInformationFile` classes 60-78 — all masked.
//!      Only fsutil's raw-MFT layout sees the truth — nothing in-process
//!      does, including this route's OWN metric queries: on these insider
//!      builds `GetCompressedFileSizeW` and the pre-ioctl `allocated_size`
//!      reading are masked too (they answer the decompressed view — live:
//!      320K and 276K read where the true allocation is 176K).
//!      So the design is POST-hoc: `FSCTL_SET_EXTERNAL_BACKING` is
//!      idempotent at the FS level (live-verified: re-running it on an
//!      already-WOF file succeeds and changes nothing, allocation stable),
//!      so the route measures the allocation before and after and lets
//!      [`classify_outcome`] decide — an EQUAL pair means the call was a
//!      no-op and the honest outcome is AlreadyCompressed; a shrink is real
//!      work. Metric honesty: on masking builds the pre-ioctl `allocated_size`
//!      reads the decompressed view, so an already-WOF file can be
//!      classified `Compressed` with an INFLATED before/after pair there —
//!      the file itself is untouched (the no-op ioctl is byte-safe), only
//!      the report overstates; on builds where the queries are honest (all
//!      stable Windows builds to date) the equal→already rule is exact, and
//!      re-running is byte-safe either way (see docs/KNOWN-ISSUES.md).
//!      fs-core keeps `is_external_file`
//!      (correct per MS docs and the right answer on builds where wofutil
//!      works — known-stubbed on 26300 insider builds; verified returning
//!      FALSE on confirmed-WOF files, see above) but the route no longer
//!      calls it. The LZNT1 route keeps its own marker (the
//!      `FILE_ATTRIBUTE_COMPRESSED` attribute + `decide::plan`) — the legacy
//!      attribute query is not masked by the WOF filter. The WOF route's
//!      before/after metric is `FILE_STANDARD_INFO.AllocationSize` — a WOF
//!      placeholder's logical length (and `GetCompressedFileSizeW` answer)
//!      stays the payload-free logical size while the allocation collapses
//!      to the compressed payload.
//! - The two mechanisms are mutually exclusive per file (spec §2 fact 1),
//!   and `--algo` names which one runs: lznt1 → the compression ioctl,
//!   the WOF names → the external-backing ioctl. The orchestrator's
//!   rejection table already refused non-NTFS algos, so an unmapped algo
//!   reaching the backend is defensive, not reachable.

//!
//! Physical home: the per-FS model layer (spec §3) — `Ntfs` is the model
//! struct, `NtfsBackend` its backend mechanics. Documented temporary debt
//! (plan note, mirrored after the btrfs/f2fs models): the compress *tool*
//! contracts (`contract::backend`, `contract::decide`, the run module's
//! rejection table — all in this model tree since Task 9) are spoken
//! here.

use std::io;

use super::contract::algo::Algo;
use super::contract::backend::{Backend, FileCtx, Outcome, SkipKind};
use super::contract::decide::{self, Decision};
use super::{CompressFs, CompressRoute};

/// The NTFS model. Stateless: everything per-file travels with the call.
/// One struct, two cfg arms: Linux serves ntfs3 (the flag-setting
/// copy-swap rewrite, gated by the empirical probe — spec section 5);
/// Windows serves NTFS compression (`FSCTL_SET_COMPRESSION` /
/// `FSCTL_SET_EXTERNAL_BACKING`, spec §4.1/§4.2).
#[derive(Debug, Clone, Copy, Default)]
pub struct Ntfs;

impl CompressFs for Ntfs {
    #[cfg(target_os = "linux")]
    fn route(&self) -> Option<CompressRoute> {
        Some(CompressRoute::Ntfs3Write)
    }
    #[cfg(target_os = "windows")]
    fn route(&self) -> Option<CompressRoute> {
        Some(CompressRoute::WindowsCompression)
    }
}

/// The pure idempotency verdict: does the `FILE_ATTRIBUTE_COMPRESSED`
/// attribute alone settle this file? True → already compressed (skip
/// unconditionally, spec §2.5 as amended — conversion is out of scope);
/// false → the decision layer and the ioctl take over. Windows-only
/// callers, pure function: unit-tested on every platform.
fn lznt1_verdict(attr_has_compressed: bool) -> bool {
    attr_has_compressed
}

/// The `--algo` → WOF algorithm-identifier mapping (spec §4.2): the four
/// XPRESS/LZX names map to their `FILE_PROVIDER_COMPRESSION_*` ids;
/// everything else (lznt1 has its own ioctl; zstd/zlib/lzo are not NTFS
/// names at all) is `None`. The table lives in [`Algo::
/// wof_provider_algorithm`] (algo.rs — the single place for per-platform
/// algorithm parameters); this thin alias keeps the module's call sites
/// and tests reading naturally.
fn wof_algo(algo: Algo) -> Option<u32> {
    algo.wof_provider_algorithm()
}

/// The backend for NTFS on Windows: one ioctl per file —
/// `FSCTL_SET_COMPRESSION` with `COMPRESSION_FORMAT_LZNT1` for `--algo
/// lznt1` (spec §4.1), `FSCTL_SET_EXTERNAL_BACKING` with the mapped
/// algorithm for the WOF names (spec §4.2; the kernel compresses the
/// file itself, no userspace codec).
pub struct NtfsBackend;

impl Backend for NtfsBackend {
    fn process_file(&self, ctx: &mut FileCtx) -> io::Result<Outcome> {
        // The orchestrator carries `--algo` into every context; on NTFS it
        // is mandatory (the no-algo files were skipped before the backend
        // ran), so this is a defensive arm, not a reachable one.
        let Some((algo, _level)) = ctx.algo else {
            return Ok(Outcome::Skipped(SkipKind::AlgoRejected {
                reason: "algo-required-ntfs",
                remedy: "pass --algo (lznt1, or xpress4k|xpress8k|xpress16k|lzx on Windows)",
            }));
        };
        // `--algo none`: the decompress request. NTFS has two inverse
        // routes, one per compression mechanism: the LZNT1 attribute
        // switches off in place (the same ioctl, format NONE), and a
        // WOF-backed file un-backs through a plain rewrite — external
        // backing is set-only, there is no inverse ioctl.
        if algo == Algo::None {
            return if wof_is_backed(&ctx.path)? {
                self.process_wof_unback(ctx)
            } else {
                self.process_lznt1_off(ctx)
            };
        }
        match wof_algo(algo) {
            // The WOF route (spec §4.2).
            Some(algo_id) => self.process_wof(ctx, algo_id),
            // LZNT1 has its own ioctl; anything else was refused by the
            // orchestrator's rejection table before a backend was chosen
            // — landing here would mean a non-NTFS algo reached an NTFS
            // backend, so it is a named skip, not a silent rewrite.
            None if algo == Algo::Lznt1 => self.process_lznt1(ctx),
            None => Ok(Outcome::Skipped(SkipKind::AlgoRejected {
                reason: crate::core::fs::model::contract::algo::rejected_reason("ntfs", &algo),
                remedy: "use --algo lznt1 (or xpress4k|xpress8k|xpress16k|lzx on Windows)",
            })),
        }
    }
}

impl NtfsBackend {
    /// The LZNT1 decompress route (`--algo none` on a non-WOF file): the
    /// same `FSCTL_SET_COMPRESSION` control code with
    /// `COMPRESSION_FORMAT_NONE` — the kernel decompresses in place. The
    /// idempotency guard mirrors compress: an already-uncompressed file
    /// (attribute absent) answers AlreadyUncompressed before the ioctl.
    fn process_lznt1_off(&self, ctx: &FileCtx) -> io::Result<Outcome> {
        // 1. Idempotency: no compressed attribute -> nothing to undo.
        if !lznt1_verdict(attr_compressed(&ctx.path)?) {
            return Ok(Outcome::AlreadyUncompressed);
        }
        // 2. The shared decision layer: shared-extent policy (moot on
        //    Windows — the extent map carries no SHARED flags) and go.
        match decide::plan(&ctx.extents, true, ctx.skip_shared) {
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Already => return Ok(Outcome::AlreadyUncompressed),
            _ => {}
        }
        // 3. The metric, before the ioctl.
        let allocated_before = compressed_size(&ctx.path)?;
        if ctx.dry_run {
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                delta_known: true,
                unshared: 0,
            });
        }
        // 4. The route: the off-switch. Refused -> loud skip.
        match set_compression_format(&ctx.file, COMPRESSION_FORMAT_NONE) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                return Ok(Outcome::Skipped(SkipKind::DecompressionUnsupported));
            }
            Err(e) => return Err(e),
        }
        let allocated_after = compressed_size(&ctx.path)?;
        Ok(classify_outcome(
            allocated_before,
            allocated_after,
            ctx.size,
            0,
        ))
    }

    /// The WOF un-backing route (`--algo none` on an externally backed
    /// file): a plain rewrite. `FSCTL_SET_EXTERNAL_BACKING` is set-only —
    /// there is no un-back ioctl — so the route copies the file plain
    /// (the copy reads the DECOMPRESSED view the WOF filter serves) and
    /// replaces the original; the replacement carries no backing. The
    /// decision layer runs before the copy: a file with shared extents
    /// and `--skip-shared` skips (the rewrite privatizes them).
    fn process_wof_unback(&self, ctx: &FileCtx) -> io::Result<Outcome> {
        // 1. The decision layer: shared policy; the compressed marker is
        //    the backing itself, so plan_decompress's marker question is
        //    answered by is_external_file before we got here.
        match decide::plan_decompress(&ctx.extents, ctx.skip_shared) {
            decide::Decision::Already => return Ok(Outcome::AlreadyUncompressed),
            decide::Decision::SkipShared { .. } => {
                return Ok(Outcome::Skipped(SkipKind::Shared));
            }
            _ => {}
        }
        // 2. The metric, before the rewrite.
        let allocated_before = allocated_size(&ctx.file)?;
        if ctx.dry_run {
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                delta_known: true,
                unshared: 0,
            });
        }
        // 3. The route: plain copy + replace. Windows `fs::copy` reads
        //    through the WOF filter and writes an ordinary file; the
        //    replace is atomic (same volume, same directory).
        let dir = ctx
            .path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no parent directory"))?;
        // Unique per call (pid + a process-wide counter): the walk is
        // parallel, and a fixed per-process name would collide when two
        // WOF files in the same directory un-back concurrently — the
        // rename could land the wrong bytes over a file. Same scheme as
        // the macOS route's temp_path_for.
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static UNBACK_COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = UNBACK_COUNTER.fetch_add(1, Relaxed);
        let temp_path = dir.join(format!(
            "{}none-{}-{}",
            crate::compress::rewrite::TEMP_PREFIX,
            std::process::id(),
            n
        ));
        std::fs::copy(&ctx.path, &temp_path).inspect_err(|_e| {
            let _ = std::fs::remove_file(&temp_path);
        })?;
        if let Err(e) = std::fs::rename(&temp_path, &ctx.path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(e);
        }
        // 4. The metric after: the plain file's allocation.
        let reopened = std::fs::File::open(&ctx.path)?;
        let allocated_after = allocated_size(&reopened)?;
        Ok(classify_outcome(
            allocated_before,
            allocated_after,
            ctx.size,
            decide::shared_bytes(&ctx.extents),
        ))
    }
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
            // The decompress routes land task-by-task (plan tasks 4-8);
            // until each backend's own task, Decompress answers an honest
            // unsupported skip rather than a silent no-op.
            Decision::Decompress => {
                return Ok(Outcome::Skipped(SkipKind::DecompressionUnsupported));
            }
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

    /// The WOF route (spec §4.2): the shared decision layer, then
    /// `FSCTL_SET_EXTERNAL_BACKING`, with the idempotency answer taken
    /// POST-hoc from the allocation delta — see [`classify_outcome`] and
    /// the module notes for why no pre-ioctl query can be trusted.
    fn process_wof(&self, ctx: &FileCtx, algo_id: u32) -> io::Result<Outcome> {
        // 1. The same decision layer as every other route: shared-extent
        //    policy (moot on Windows — see the module notes) and rewrite.
        match decide::plan(&ctx.extents, ctx.algo.is_some(), ctx.skip_shared) {
            Decision::Already => return Ok(Outcome::AlreadyCompressed),
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Rewrite => {}
            // The decompress routes land task-by-task (plan tasks 4-8);
            // until each backend's own task, Decompress answers an honest
            // unsupported skip rather than a silent no-op.
            Decision::Decompress => {
                return Ok(Outcome::Skipped(SkipKind::DecompressionUnsupported));
            }
        }

        // 2. The allocation is the metric, before the ioctl (see the
        //    module notes: on builds where the WOF filter masks every
        //    query this reads the DECOMPRESSED view of a previously-WOF
        //    file — the equal-before/after rule below sidesteps that).
        let allocated_before = allocated_size(&ctx.file)?;

        // 3. Dry-run: nothing is written; the sizes stay equal.
        if ctx.dry_run {
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                delta_known: true,
                unshared: 0,
            });
        }

        // 4. The route itself. A filesystem that refuses the control code
        //    (classified `Unsupported` by fs-core) is a loud skip, not an
        //    error (spec loud-skip rule). On an already-WOF file the
        //    ioctl SUCCEEDS and changes nothing (live-verified) — the
        //    classification below reports that honestly.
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
        Ok(classify_outcome(
            allocated_before,
            allocated_after,
            ctx.size,
            decide::shared_bytes(&ctx.extents),
        ))
    }
}

/// The pure post-hoc classification: an ioctl whose before/after
/// allocation pair is EQUAL moved nothing — the file was already
/// externally backed (the ioctl is idempotent at the FS level,
/// live-verified) and the honest outcome is AlreadyCompressed, not a
/// fabricated zero-delta "compress". A shrink means real work happened.
/// Pure function: unit-tested on every platform.
fn classify_outcome(
    allocated_before: u64,
    allocated_after: u64,
    logical: u64,
    unshared: u64,
) -> Outcome {
    if allocated_after == allocated_before {
        Outcome::AlreadyCompressed
    } else {
        Outcome::Compressed {
            logical,
            allocated_before,
            allocated_after,
            delta_known: true,
            unshared,
        }
    }
}

pub static NTFS_BACKEND: NtfsBackend = NtfsBackend;

// Windows-only primitives: the syscalls and their fs-core wrappers do not
// exist (and must not be compiled) on other platforms. The stubs below
// keep the module (and its pure-logic tests) compiling on every platform;
// they are never called there — the only caller, `NtfsBackend`, is routed
// on Windows alone.
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn attr_compressed(path: &std::path::Path) -> io::Result<bool> {
    core::cfg_select! {
        target_os = "windows" => crate::core::fs::os::windows::is_compressed(path),
        _ => unreachable!("the NTFS backend is routed on Windows only"),
    }
}

#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn compressed_size(path: &std::path::Path) -> io::Result<u64> {
    core::cfg_select! {
        target_os = "windows" => crate::core::fs::os::windows::compressed_file_size(path),
        _ => unreachable!("the NTFS backend is routed on Windows only"),
    }
}

#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn allocated_size(file: &std::fs::File) -> io::Result<u64> {
    core::cfg_select! {
        target_os = "windows" => crate::core::fs::os::windows::allocated_size(file),
        _ => unreachable!("the NTFS backend is routed on Windows only"),
    }
}

/// LZNT1 through `FSCTL_SET_COMPRESSION` on the open handle. The
/// algorithm is fixed by this route: the compression state
/// `COMPRESSION_FORMAT_LZNT1` is what NTFS's legacy compression mechanism
/// implements (spec §4.1).
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn set_compression(file: &std::fs::File) -> io::Result<()> {
    set_compression_format(file, COMPRESSION_FORMAT_LZNT1)
}

/// `FSCTL_SET_COMPRESSION` with an explicit format: `COMPRESSION_FORMAT_LZNT1`
/// compresses (the §4.1 route), `COMPRESSION_FORMAT_NONE` decompresses (the
/// `--algo none` off-switch) — one control code, the format byte decides.
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn set_compression_format(file: &std::fs::File, format: u16) -> io::Result<()> {
    core::cfg_select! {
        target_os = "windows" => {
            crate::core::fs::os::windows::set_compression(file, format)
        }
        _ => unreachable!("the NTFS backend is routed on Windows only"),
    }
}

/// The format constants, re-aliased so the routes read against one table.
#[cfg(target_os = "windows")]
const COMPRESSION_FORMAT_LZNT1: u16 = crate::core::fs::os::windows::COMPRESSION_FORMAT_LZNT1;
#[cfg(target_os = "windows")]
const COMPRESSION_FORMAT_NONE: u16 = crate::core::fs::os::windows::COMPRESSION_FORMAT_NONE;
// Off Windows the stubs keep the pure logic compiling; the routes using
// them are unreachable there (the backend is routed on Windows alone).
#[cfg(not(target_os = "windows"))]
const COMPRESSION_FORMAT_LZNT1: u16 = 2;
#[cfg(not(target_os = "windows"))]
const COMPRESSION_FORMAT_NONE: u16 = 0;

/// Whether the file carries WOF external backing: `WofIsExternalFile` is
/// the authoritative query (the compressed-attribute query cannot see
/// WOF state — see the module notes on the decompressed view).
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn wof_is_backed(path: &std::path::Path) -> io::Result<bool> {
    core::cfg_select! {
        target_os = "windows" => {
            crate::core::fs::os::windows::is_external_file(path)
                .map(|(external, _provider, _info)| external)
        }
        _ => unreachable!("the NTFS backend is routed on Windows only"),
    }
}

/// The WOF route through `FSCTL_SET_EXTERNAL_BACKING` on the open handle
/// with `algo_id` (a `FILE_PROVIDER_COMPRESSION_*` constant): the kernel
/// compresses and converts to a WOF placeholder (spec §4.2).
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn set_external_backing(file: &std::fs::File, algo_id: u32) -> io::Result<()> {
    core::cfg_select! {
        target_os = "windows" => crate::core::fs::os::windows::set_external_backing(file, algo_id),
        _ => unreachable!("the NTFS backend is routed on Windows only"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::Extent;

    // --- route selection, retargeted at the trait (Task 7) ---

    #[cfg(target_os = "linux")]
    #[test]
    fn ntfs_compress_route_is_ntfs3_write_on_linux() {
        assert!(matches!(
            <Ntfs as CompressFs>::route(&Ntfs),
            Some(CompressRoute::Ntfs3Write)
        ));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn ntfs_compress_route_is_windows_compression() {
        assert!(matches!(
            <Ntfs as CompressFs>::route(&Ntfs),
            Some(CompressRoute::WindowsCompression)
        ));
    }

    #[test]
    fn lznt1_already_compressed_by_attribute() {
        assert!(lznt1_verdict(true));
        assert!(!lznt1_verdict(false));
    }

    // --- the decompress routes (`--algo none`) ---

    /// The off-switch's idempotency predicate: no compressed attribute ->
    /// AlreadyUncompressed, before any ioctl. Pure: reads the same
    /// `lznt1_verdict` guard the compress route uses, inverted.
    #[test]
    fn lznt1_off_plain_attribute_is_already_uncompressed() {
        // The route answers AlreadyUncompressed exactly when the verdict
        // is false; a compressed attribute falls through to the ioctl.
        let falls_through = |attr_compressed: bool| !lznt1_verdict(attr_compressed);
        assert!(falls_through(false));
        assert!(!falls_through(true));
    }

    /// The off-switch's format constant: the route must pass
    /// COMPRESSION_FORMAT_NONE (0), not the LZNT1 compress value — a
    /// transposed constant would compress instead of decompress. Pinned
    /// against the os primitive's value.
    #[test]
    fn compression_format_none_is_zero() {
        assert_eq!(COMPRESSION_FORMAT_NONE, 0);
        assert_ne!(COMPRESSION_FORMAT_NONE, COMPRESSION_FORMAT_LZNT1);
    }

    /// The un-back route's decision layer: plan_decompress with the
    /// backing's extent map — a shared-extent map under --skip-shared
    /// must skip, not copy (the plain copy privatizes sharing).
    #[test]
    fn wof_unback_respects_skip_shared() {
        let shared_map = vec![Extent {
            logical: 0,
            physical: 1 << 20,
            len: 4096,
            flags: crate::core::fs::ExtentFlags(
                crate::core::fs::FIEMAP_EXTENT_SHARED | crate::core::fs::FIEMAP_EXTENT_ENCODED,
            ),
        }];
        assert!(matches!(
            decide::plan_decompress(&shared_map, true),
            decide::Decision::SkipShared { .. }
        ));
    }

    #[test]
    fn wof_noop_ioctl_classifies_as_already_compressed() {
        // Live-verified: re-running set_external_backing on an already-WOF
        // file succeeds and changes nothing — the allocation pair is
        // equal, and the honest outcome is AlreadyCompressed, not a
        // fabricated zero-delta compress.
        assert!(matches!(
            classify_outcome(176 * 1024, 176 * 1024, 276 * 1024, 0),
            Outcome::AlreadyCompressed
        ));
    }

    #[test]
    fn wof_shrinking_ioctl_classifies_as_compressed() {
        // A real conversion shrinks the allocation; the outcome carries
        // the exact before/after pair.
        assert!(matches!(
            classify_outcome(320 * 1024, 176 * 1024, 276 * 1024, 0),
            Outcome::Compressed {
                allocated_before: 327_680,
                allocated_after: 180_224,
                delta_known: true,
                ..
            }
        ));
    }

    #[test]
    fn wof_algorithm_mapping() {
        assert_eq!(
            wof_algo(Algo::Xpress4k),
            Some(crate::core::fs::model::contract::algo::WOF_ALGO_XPRESS4K)
        );
        assert_eq!(
            wof_algo(Algo::Xpress8k),
            Some(crate::core::fs::model::contract::algo::WOF_ALGO_XPRESS8K)
        );
        assert_eq!(
            wof_algo(Algo::Xpress16k),
            Some(crate::core::fs::model::contract::algo::WOF_ALGO_XPRESS16K)
        );
        assert_eq!(
            wof_algo(Algo::Lzx),
            Some(crate::core::fs::model::contract::algo::WOF_ALGO_LZX)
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
        let exts = vec![crate::core::fs::Extent {
            logical: 0,
            physical: 0,
            len: 4096,
            flags: crate::core::fs::ExtentFlags(0),
        }];
        assert_eq!(decide::shared_bytes(&exts), 0);
    }
}
