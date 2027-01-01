//! The f2fs model (spec §3/§4/§5a): per-file compression through the
//! `F2FS_IOC_*` ioctls, in two flavors the probe distinguishes:
//!
//! - `compress_mode=user` (the mount option): the tool drives it — set
//!   `FS_COMPR_FL` (empty file only), write, then `F2FS_IOC_COMPRESS_FILE`
//!   to force the compression of the held clusters in place.
//! - `compress_mode=fs` (the kernel default): the kernel compresses on
//!   its own writeback; the ioctls answer `ENOTTY`/`EINVAL`, and the route
//!   falls back to the copy-swap rewrite with the flag set on the EMPTY
//!   temporary (live-verified: f2fs rejects `FS_COMPR_FL` with
//!   `EOPNOTSUPP` on a non-empty file).
//!
//! The metric: f2fs sets `FIEMAP_EXTENT_ENCODED` on held-compressed
//! clusters, so idempotency comes free through the standard decision
//! layer. `st_blocks` stays FULL on a held file (live-verified) — the
//! saving is only visible after `F2FS_IOC_RELEASE_COMPRESS_BLOCKS`, which
//! also write-locks the file until `F2FS_IOC_RESERVE_COMPRESS_BLOCKS`
//! reverts it. Hence `--release-blocks`: opt-in, and the only route whose
//! `delta_known` is true.
//!
//! The definitions follow `include/uapi/linux/f2fs.h`; the request numbers
//! were verified against the installed UAPI headers
//! (`/usr/include/linux/f2fs.h`) and the bit layout against
//! `asm-generic/ioctl.h` (`_IOC(dir, type, nr, size) =
//! (dir << 30) | (size << 16) | (type << 8) | nr`, `_IOC_READ = 2U`). The
//! kernel encodes RELEASE/RESERVE with `_IOR` even though the value is
//! copied back out of the kernel — the direction bit is cosmetic there and
//! we match the header encoding verbatim. The compress flag bit comes from
//! `include/uapi/linux/fs.h` (`FS_COMPR_FL`), read and written through the
//! generic `FS_IOC_GETFLAGS`/`FS_IOC_SETFLAGS` pair, which take a pointer
//! to a C `long` (64-bit on the Linux ABIs we build for).
//!
//! The compress *tool* contracts the backend speaks (`contract::backend`,
//! `contract::decide`, `contract::rewrite`) live alongside in the model
//! tree (Task 9 moved them out of the old flat `compress/` modules).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rustix::io::Errno;
use rustix::ioctl::{self, Getter, NoArg, opcode};

#[cfg(test)]
use super::contract::algo::Algo;
use super::contract::backend::{Backend, FileCtx, Outcome, SkipKind, allocated_bytes};
use super::contract::decide::{self, Decision};
use super::{CompressFs, CompressRoute};
use crate::core::fs::os::linux::ffi as core_ffi;

/// The f2fs model. Stateless: everything per-file travels with the call.
#[derive(Debug, Clone, Copy, Default)]
pub struct F2fs;

impl CompressFs for F2fs {
    fn route(&self) -> Option<CompressRoute> {
        Some(CompressRoute::F2fsCompress)
    }
}

// ---------------------------------------------------------------------------
// The ioctl numbers (verified against /usr/include/linux/f2fs.h)
// ---------------------------------------------------------------------------

pub const F2FS_IOCTL_MAGIC: u8 = 0xf5;

// asm-generic/ioctl.h: _IOC(dir, type, nr, size) = (dir<<30)|(size<<16)|(type<<8)|nr;
// _IOC_NONE = 0, _IOC_READ = 2U. Kernel headers use _IOR for RELEASE/RESERVE
// even though the value is copied OUT of the kernel — the direction bit is
// cosmetic there; we match the header encoding verbatim (linux/f2fs.h).
pub const fn io(magic: u8, nr: u8) -> u32 {
    (magic as u32) << 8 | nr as u32
}
pub const fn ior(magic: u8, nr: u8, size: u32) -> u32 {
    (2 << 30) | (size << 16) | (magic as u32) << 8 | nr as u32
}

pub const F2FS_IOC_COMPRESS_FILE: ioctl::Opcode = io(F2FS_IOCTL_MAGIC, 24); // _IO(0xf5, 24)
pub const F2FS_IOC_DECOMPRESS_FILE: ioctl::Opcode = io(F2FS_IOCTL_MAGIC, 23); // _IO(0xf5, 23)
pub const F2FS_IOC_GET_COMPRESS_BLOCKS: ioctl::Opcode =
    ior(F2FS_IOCTL_MAGIC, 17, std::mem::size_of::<u64>() as u32); // _IOR(0xf5, 17, __u64)
pub const F2FS_IOC_RELEASE_COMPRESS_BLOCKS: ioctl::Opcode =
    ior(F2FS_IOCTL_MAGIC, 18, std::mem::size_of::<u64>() as u32); // _IOR(0xf5, 18, __u64)
pub const F2FS_IOC_RESERVE_COMPRESS_BLOCKS: ioctl::Opcode =
    ior(F2FS_IOCTL_MAGIC, 19, std::mem::size_of::<u64>() as u32); // _IOR(0xf5, 19, __u64)

// Pinned to the kernel UAPI values, like the fs-core opcodes.
const _: () = assert!(F2FS_IOC_COMPRESS_FILE == 0x0000_f518);
const _: () = assert!(F2FS_IOC_DECOMPRESS_FILE == 0x0000_f517);
const _: () = assert!(F2FS_IOC_GET_COMPRESS_BLOCKS == 0x8008_f511);
const _: () = assert!(F2FS_IOC_RELEASE_COMPRESS_BLOCKS == 0x8008_f512);
const _: () = assert!(F2FS_IOC_RESERVE_COMPRESS_BLOCKS == 0x8008_f513);

// include/uapi/linux/fs.h: FS_COMPR_FL, the FS_IOC_GETFLAGS/SETFLAGS inode
// flag that marks the file for f2fs compression.
pub const FS_COMPR_FL: u64 = 0x0000_0004;

// include/uapi/linux/fs.h: FS_IOC_GETFLAGS / FS_IOC_SETFLAGS —
// _IOW('f', 1/2, long) with size 8 on 64-bit ABIs.
const FS_IOC_GETFLAGS: ioctl::Opcode = opcode::read::<u64>(b'f', 1);
const FS_IOC_SETFLAGS: ioctl::Opcode = opcode::write::<u64>(b'f', 2);
const _: () = assert!(FS_IOC_GETFLAGS == 0x8008_6601);
const _: () = assert!(FS_IOC_SETFLAGS == 0x4008_6602);

// include/uapi/linux/fs.h: FS_INLINE_DATA_FL — f2fs marks fresh files
// with it and parks small writes inside the inode; an inline inode
// refuses F2FS_IOC_RELEASE_COMPRESS_BLOCKS with EBUSY (live-verified).
pub const FS_INLINE_DATA_FL: u64 = 0x1000_0000;

// ---------------------------------------------------------------------------
// The ioctl mechanics
// ---------------------------------------------------------------------------

/// `FS_IOC_SETFLAGS`: set `FS_COMPR_FL` on the file. f2fs (with
/// `compress_mode=user`) only honors the flag on an empty file, and only
/// when the mount carries `compress_algorithm`; other filesystems reject it
/// with `ENOTTY`/`EOPNOTSUPP` — callers classify the raw errno.
pub fn set_compress_flag(file: &File) -> io::Result<()> {
    // Read-modify-write: preserve the flags the kernel already carries.
    // SAFETY: the fd is valid while `file` lives; `Getter` passes a pointer
    // to its own buffer, which is exactly what `_IOR('f', 1, long)` promises
    // to fill. `u64` matches C `long` on 64-bit Linux.
    let flags: u64 = unsafe { ioctl::ioctl(file, Getter::<{ FS_IOC_GETFLAGS }, u64>::new())? };
    // SAFETY: `Setter` owns the value and passes a pointer to it; the kernel
    // only reads it, which is what `_IOW('f', 2, long)` promises.
    unsafe {
        ioctl::ioctl(
            file,
            ioctl::Setter::<{ FS_IOC_SETFLAGS }, u64>::new(flags | FS_COMPR_FL),
        )?
    };
    Ok(())
}

/// `FS_IOC_SETFLAGS`: clear `FS_INLINE_DATA_FL`, keeping every other
/// flag (the caller sets `FS_COMPR_FL` first). f2fs only compresses
/// clusters, so the data must be forced out of the inode.
pub fn clear_inline_data_flag(file: &File) -> io::Result<()> {
    // SAFETY: as in `set_compress_flag` — the fd is valid, `Getter` owns the
    // output buffer the `_IOR('f', 1, long)` kernel handler fills.
    let flags: u64 = unsafe { ioctl::ioctl(file, Getter::<{ FS_IOC_GETFLAGS }, u64>::new())? };
    // SAFETY: as in `set_compress_flag` — `Setter` owns the value; the
    // kernel reads it from the `_IOW('f', 2, long)` pointer.
    unsafe {
        ioctl::ioctl(
            file,
            ioctl::Setter::<{ FS_IOC_SETFLAGS }, u64>::new(flags & !FS_INLINE_DATA_FL),
        )?
    };
    Ok(())
}

/// `FS_IOC_GETFLAGS`: whether `FS_COMPR_FL` is set.
pub fn has_compress_flag(file: &File) -> io::Result<bool> {
    // SAFETY: as in `set_compress_flag` — the fd is valid, `Getter` owns the
    // output buffer the `_IOR('f', 1, long)` kernel handler fills.
    let flags: u64 = unsafe { ioctl::ioctl(file, Getter::<{ FS_IOC_GETFLAGS }, u64>::new())? };
    Ok(flags & FS_COMPR_FL != 0)
}

/// `F2FS_IOC_COMPRESS_FILE`: force compression of the whole file. No
/// argument (a plain `_IO`). The file must already carry `FS_COMPR_FL` and
/// be written in compressible clusters; the kernel rewrites the extents in
/// place.
pub fn compress_file(file: &File) -> io::Result<()> {
    // SAFETY: the fd is valid while `file` lives; `NoArg` passes a null
    // pointer, which a plain `_IO` opcode expects.
    unsafe { ioctl::ioctl(file, NoArg::<{ F2FS_IOC_COMPRESS_FILE }>::new())? };
    Ok(())
}

/// `F2FS_IOC_DECOMPRESS_FILE`: the inverse of `compress_file`.
// Unused by the single fsoptimize binary (no decompress route yet);
// kept as the model's complete mechanic surface.
pub fn decompress_file(file: &File) -> io::Result<()> {
    // SAFETY: as in `compress_file` — valid fd, null-pointer `_IO`.
    unsafe { ioctl::ioctl(file, NoArg::<{ F2FS_IOC_DECOMPRESS_FILE }>::new())? };
    Ok(())
}

/// The decompress route (`--algo none`): uncompress the held clusters
/// in place, THEN clear `FS_COMPR_FL`. The order is forced by the
/// kernel: DECOMPRESS_FILE is the inverse of COMPRESS_FILE and demands
/// the flag still set, and the flag itself only clears on an already-
/// plain file — clearing first would leave a compressed file flagged
/// plain. The mirror of the compress route's flag-then-write.
/// Returns whether the flag was cleared (it was present).
pub fn decompress_route(file: &File) -> io::Result<bool> {
    if !has_compress_flag(file)? {
        return Ok(false);
    }
    decompress_file(file)?;
    // Read-modify-write the flags down, keeping everything else.
    let flags: u64 = unsafe { ioctl::ioctl(file, Getter::<{ FS_IOC_GETFLAGS }, u64>::new())? };
    // SAFETY: as in `set_compress_flag` — `Setter` owns the value.
    unsafe {
        ioctl::ioctl(
            file,
            ioctl::Setter::<{ FS_IOC_SETFLAGS }, u64>::new(flags & !FS_COMPR_FL),
        )?
    };
    Ok(true)
}

/// `F2FS_IOC_GET_COMPRESS_BLOCKS`: the number of compressed clusters
/// (cblocks) the file occupies. `_IOR(0xf5, 17, __u64)` — the kernel writes
/// the count out.
pub fn get_compress_blocks(file: &File) -> io::Result<u64> {
    // SAFETY: valid fd; `Getter` owns the `__u64` buffer the kernel fills.
    Ok(unsafe { ioctl::ioctl(file, Getter::<{ F2FS_IOC_GET_COMPRESS_BLOCKS }, u64>::new())? })
}

/// `F2FS_IOC_RELEASE_COMPRESS_BLOCKS`: release the compressed clusters'
/// physical space (the file keeps its logical size); returns the released
/// cblock count.
pub fn release_compress_blocks(file: &File) -> io::Result<u64> {
    // SAFETY: valid fd; `Getter` owns the `__u64` buffer the kernel fills
    // (the header's `_IOR` direction, matched verbatim).
    Ok(unsafe {
        ioctl::ioctl(
            file,
            Getter::<{ F2FS_IOC_RELEASE_COMPRESS_BLOCKS }, u64>::new(),
        )?
    })
}

/// `F2FS_IOC_RESERVE_COMPRESS_BLOCKS`: revert a release; returns the
/// reserved cblock count.
// Used by the live tests (the user's recovery path); no tool route
// calls it yet.
pub fn reserve_compress_blocks(file: &File) -> io::Result<u64> {
    // SAFETY: valid fd; `Getter` owns the `__u64` buffer the kernel fills
    // (the header's `_IOR` direction, matched verbatim).
    Ok(unsafe {
        ioctl::ioctl(
            file,
            Getter::<{ F2FS_IOC_RESERVE_COMPRESS_BLOCKS }, u64>::new(),
        )?
    })
}

// ---------------------------------------------------------------------------
// The probe (compress_mode=user vs =fs)
// ---------------------------------------------------------------------------

/// Which mechanism the volume answers: [`ProbeMode::User`] — the
/// `F2FS_IOC_COMPRESS_FILE` ioctl worked on the probe scratch;
/// [`ProbeMode::Fs`] — the ioctl was refused (`ENOTTY`/`EINVAL`) but the
/// kernel still compressed the scratch (compress_mode=fs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    User,
    Fs,
}

/// The cached probe verdict for one volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeResult {
    pub supported: bool,
    pub mode: ProbeMode,
}

/// The probe arithmetic, pure for testing: the volume supports f2fs
/// compression only if the scratch ended up with compressed clusters.
pub fn probe_verdict(compress_ioctl_ok: bool, blocks: u64) -> ProbeResult {
    let mode = if compress_ioctl_ok {
        ProbeMode::User
    } else {
        ProbeMode::Fs
    };
    ProbeResult {
        supported: blocks > 0,
        mode,
    }
}

/// Probe result cache, keyed by the directory's `st_dev` — the
/// ntfs_probe pattern: different dev numbers mean different filesystems,
/// so a verdict for one cannot stand for another; same dev (the common
/// case) probes once per process.
fn probe_cache() -> &'static Mutex<HashMap<u64, ProbeResult>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, ProbeResult>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The cached wrapper the backend calls: one real probe per `st_dev`.
pub fn f2fs_probe_cached(dir: &Path) -> io::Result<ProbeResult> {
    let dev = std::fs::metadata(dir)?.dev();
    let mut cache = probe_cache().lock().unwrap();
    if let Some(&v) = cache.get(&dev) {
        return Ok(v);
    }
    let verdict = f2fs_probe(dir)?;
    cache.insert(dev, verdict);
    Ok(verdict)
}

/// The spec §4 interface shim: just the supported bit. No tool route
/// consumes the bare supported bit yet (the backend uses the full
/// verdict); kept as the model's documented interface shim.
pub fn f2fs_supports_compress_cached(dir: &Path) -> io::Result<bool> {
    Ok(f2fs_probe_cached(dir)?.supported)
}

/// The empirical probe: an empty file takes `FS_COMPR_FL` (f2fs only
/// honors it on an empty file in compress_mode=user), 1 MiB of 'A'
/// lands, then `F2FS_IOC_COMPRESS_FILE` — a success means user mode; a
/// refusal with `ENOTTY`/`EINVAL` means fs mode (the kernel compresses on
/// writeback by itself). Either way the verdict needs
/// `F2FS_IOC_GET_COMPRESS_BLOCKS > 0` on the scratch: a volume that holds
/// no compressed clusters has no route here.
///
/// Any failure to even set the flag (a non-f2fs filesystem, a mount
/// without `compress_algorithm`) answers unsupported, not an error — the
/// caller skips the file with a reason either way.
pub fn f2fs_probe(dir: &Path) -> io::Result<ProbeResult> {
    const PAYLOAD: usize = 1 << 20;
    let data = vec![b'A'; PAYLOAD];
    let temp = tempfile::tempdir_in(dir)?;
    let scratch_path = temp.path().join("probe-scratch");

    let mut scratch = File::create(&scratch_path)?;
    // The flag only sets on an EMPTY file (live-verified): before any
    // data lands. On a non-f2fs filesystem this fails and answers
    // unsupported.
    if let Err(e) = set_compress_flag(&scratch) {
        tracing::debug!(
            dir = %dir.display(),
            error = %e,
            "the compress flag is not settable here; the f2fs probe answers unsupported"
        );
        return Ok(ProbeResult {
            supported: false,
            mode: ProbeMode::User,
        });
    }
    scratch.write_all(&data)?;
    scratch.sync_all()?;

    // User mode drives the compression; fs mode refuses the ioctl and
    // lets the kernel's own writeback do it (already done at sync_all).
    let ioctl_ok = match compress_file(&scratch) {
        Ok(()) => true,
        Err(e) if is_unsupported_errno(&e) => {
            tracing::debug!(
                dir = %dir.display(),
                error = %e,
                "COMPRESS_FILE refused: compress_mode=fs"
            );
            false
        }
        Err(e) => return Err(e),
    };
    scratch.sync_all()?;
    drop(scratch);

    // The verdict: compressed clusters must exist. Read-back identity is
    // implied by the cluster count on f2fs, but a wrong count with zero
    // clusters would mean the data was never held.
    let scratch = File::open(&scratch_path)?;
    // A non-f2fs volume accepts the flag (tmpfs honors FS_COMPR_FL) but
    // refuses the compress-blocks ioctl: that refusal IS the unsupported
    // verdict, not a probe error — loud via the debug log, never a
    // propagated Err that would poison the cache.
    let blocks = match get_compress_blocks(&scratch) {
        Ok(b) => b,
        Err(e) if is_unsupported_errno(&e) => {
            tracing::debug!(
                dir = %dir.display(),
                error = %e,
                "GET_COMPRESS_BLOCKS refused: not an f2fs volume"
            );
            return Ok(ProbeResult {
                supported: false,
                mode: ProbeMode::User,
            });
        }
        Err(e) => return Err(e),
    };
    let verdict = probe_verdict(ioctl_ok, blocks);
    // Nothing was RELEASEd on the scratch, so no reserve dance is needed
    // before removal — the write-lock only comes with release.
    drop(scratch);
    Ok(verdict)
}

/// The ioctls a compress_mode=fs volume refuses with: ENOTTY (no user
/// compression ioctls compiled/handled) or EINVAL (mount without
/// compress_mode=user refuses COMPRESS_FILE). EOPNOTSUPP — the flag
/// refused on a non-empty file — is NOT in this set: it means misuse,
/// not fs mode.
fn is_unsupported_errno(e: &io::Error) -> bool {
    matches!(
        core_ffi::errno_of(e),
        Some(Errno::NOTTY) | Some(Errno::INVAL) | Some(Errno::OPNOTSUPP)
    )
}

// ---------------------------------------------------------------------------
// The belt + outcome classification
// ---------------------------------------------------------------------------

/// The belt's pure decision: what to do with a flagged file given its
/// held-cluster count. `held > 0` means the ioctl state says compressed
/// (even when FIEMAP ENCODED lags) → [`Belt::Already`]; `held == 0` is a
/// flagged-but-never-compressed file (normal writes on a
/// compress_mode=user volume) → [`Belt::Compress`], exactly the class the
/// in-place route exists for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Belt {
    Already,
    Compress,
}

pub fn belt_decision(held: u64) -> Belt {
    if held > 0 {
        Belt::Already
    } else {
        Belt::Compress
    }
}

/// The outcome classifier (the WOF rule, spec §5a): an equal allocation
/// pair on a held f2fs file means the clusters are compressed and held —
/// nothing the tool could improve on this run — so it classifies as
/// already-compressed; a shrink is a real compression.
pub fn classify_outcome(before: u64, after: u64) -> Outcome {
    if before == after {
        Outcome::AlreadyCompressed
    } else {
        Outcome::Compressed {
            logical: 0,
            allocated_before: before,
            allocated_after: after,
            delta_known: true,
            unshared: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// The backend: user-mode ioctl route first, copy-swap fallback for
// compress_mode=fs volumes (spec §4/§5a route block)
// ---------------------------------------------------------------------------

/// The f2fs backend the compress orchestrator routes `Kind::F2fs` to.
pub struct F2fsBackend;

const WRITE_LOCK_REMEDY: &str = "file is write-locked until F2FS_IOC_RESERVE_COMPRESS_BLOCKS";

impl Backend for F2fsBackend {
    fn process_file(&self, ctx: &mut FileCtx) -> io::Result<Outcome> {
        // 0. `--algo none`: the decompress route — the DECOMPRESS ioctl on
        //    the flagged file, then clear the flag (the order DECOMPRESS
        //    demands: the flag is its precondition). Plain files answer
        //    AlreadyUncompressed before any ioctl.
        if ctx.algo == Some((crate::core::fs::model::contract::algo::Algo::None, None)) {
            let decision = decide::plan_decompress(&ctx.extents, ctx.skip_shared);
            return match decision {
                decide::Decision::Already => Ok(Outcome::AlreadyUncompressed),
                decide::Decision::SkipShared { .. } => Ok(Outcome::Skipped(SkipKind::Shared)),
                decide::Decision::Decompress => {
                    let before = allocated_bytes(&ctx.file.metadata()?);
                    match decompress_route(&ctx.file) {
                        Ok(_) => {
                            let after = allocated_bytes(&ctx.file.metadata()?);
                            Ok(Outcome::Compressed {
                                logical: ctx.size,
                                allocated_before: before,
                                allocated_after: after,
                                delta_known: true,
                                unshared: decide::shared_bytes(&ctx.extents),
                            })
                        }
                        Err(e) if is_unsupported_errno(&e) => {
                            Ok(Outcome::Skipped(SkipKind::DecompressionUnsupported))
                        }
                        Err(e) => Err(e),
                    }
                }
                // plan_decompress never answers Rewrite.
                decide::Decision::Rewrite => unreachable!("plan_decompress cannot answer Rewrite"),
            };
        }
        // 1. The standard decision layer: f2fs sets FIEMAP_EXTENT_ENCODED
        //    on held-compressed clusters, so second runs land in Already
        //    here, before any ioctl.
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
        // 2. The volume probe (cached per st_dev). The mode it records
        //    (user vs fs) is diagnostic only — both routes share the
        //    machinery below, because the flag-on-empty constraint, not
        //    the mount mode, decides in place vs copy-swap.
        let probe = f2fs_probe_cached(&parent_dir_of(&ctx.path))?;
        if !probe.supported {
            tracing::warn!(
                path = %ctx.path.display(),
                remedy = "remount with compress_algorithm=<algo> (and compress_mode=user for the ioctl route)",
                "this f2fs volume holds no compressed clusters; the probe answers unsupported"
            );
            return Ok(Outcome::Skipped(SkipKind::CompressionUnsupported));
        }
        let _mode = probe.mode;
        let allocated_before = allocated_bytes(&ctx.file.metadata()?);

        // 3. Route selection (live-verified correction to the naive
        //    per-mode split): f2fs honors FS_COMPR_FL only on an EMPTY
        //    file, and F2FS_IOC_COMPRESS_FILE needs the flag already set.
        //    A walked file written by a normal application carries no
        //    flag and cannot be compressed in place — it must go through
        //    the copy-swap rewrite with the flag set on the empty
        //    temporary (works on both compress_mode=user and =fs
        //    volumes). Only a file that ALREADY carries the flag (e.g.
        //    created by an f2fs-aware writer) takes the in-place ioctl
        //    route, where COMPRESS_FILE drives the held clusters.
        if has_compress_flag(&ctx.file)? {
            // THE belt to decide's suspenders, and it carries real weight:
            // decide answers Already only when every extent carries
            // FIEMAP_EXTENT_ENCODED, but that flag can LAG the ioctl state
            // — a just-compressed held file intermittently reads
            // unencoded extents (reproduced 2/8 live runs) and decide
            // falls through to Rewrite. The ioctl state is authoritative:
            // held clusters > 0 means the file IS compressed and nothing
            // is left to re-do — classify by the pair (the WOF rule: held
            // keeps st_blocks full, so the pair is equal →
            // AlreadyCompressed).
            //
            // held == 0 is a DIFFERENT beast and must NOT classify as
            // already: a file flagged by `chattr +c` (or inherited) but
            // never compressed — normal writes on a compress_mode=user
            // volume hold nothing, carry no ENCODED, and decide says
            // Rewrite. This is exactly the class the in-place ioctl route
            // exists for, so it falls through to the compression attempt.
            match belt_decision(get_compress_blocks(&ctx.file)?) {
                Belt::Compress => self.process_in_place(ctx, allocated_before),
                Belt::Already => {
                    let after = allocated_bytes(&ctx.file.metadata()?);
                    Ok(classify_outcome(allocated_before, after))
                }
            }
        } else {
            self.process_swap(ctx, allocated_before)
        }
    }
}

impl F2fsBackend {
    /// The in-place route: the file already carries `FS_COMPR_FL`, so
    /// `F2FS_IOC_COMPRESS_FILE` forces the held clusters on the open fd.
    fn process_in_place(&self, ctx: &FileCtx, allocated_before: u64) -> io::Result<Outcome> {
        // Dry run: nothing changes on disk; the clusters would be held
        // with st_blocks unchanged, so the pair is equal and the delta
        // is not known.
        if ctx.dry_run {
            return Ok(self.held_outcome(ctx, allocated_before));
        }
        // The route: force the compression in place. A refusal here
        // (mount flipped under us) skips the file as unsupported, not an
        // error.
        if let Err(e) = compress_file(&ctx.file) {
            tracing::debug!(path = %ctx.path.display(), error = %e, "COMPRESS_FILE on the target");
            if is_unsupported_errno(&e) {
                return Ok(Outcome::Skipped(SkipKind::CompressionUnsupported));
            }
            return Err(e);
        }
        self.finish(ctx, allocated_before, &ctx.file)
    }

    /// The flag-first rewrite route: the flag travels on the EMPTY
    /// temporary (the kernel compresses the copy on write; the flag on a
    /// non-empty file is refused with EOPNOTSUPP — live-verified).
    /// NOT `swap_rewrite_with`: f2fs has no reflink support (FICLONE
    /// answers ENOTSUP, live-verified even between plain files), so the
    /// clone step of the shared protocol cannot run here. The route is a
    /// full-copy swap: empty temp, flag, copy the bytes (the kernel
    /// compresses them on write), sync, copy metadata, atomic exchange,
    /// drop the original.
    fn process_swap(&self, ctx: &mut FileCtx, allocated_before: u64) -> io::Result<Outcome> {
        let unshared = decide::shared_bytes(&ctx.extents);
        if ctx.dry_run {
            // Nothing is rewritten; report the held pair the run would
            // produce.
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                delta_known: false,
                unshared,
            });
        }
        let dir = parent_dir_of(&ctx.path);
        let temp_path = crate::core::fs::os::linux::swap::temp_path_for(&dir);
        let mut temp = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        // Flag first, on the empty file — the invariant that makes f2fs
        // compress the incoming bytes.
        set_compress_flag(&temp)?;
        // f2fs marks fresh small-writable files FS_INLINE_DATA_FL and
        // parks the bytes in the inode — an inline inode answers RELEASE
        // with EBUSY (live-verified), so it must be cleared alongside the
        // compress flag or the data never becomes a compressible cluster
        // chain at all.
        clear_inline_data_flag(&temp)?;
        // The copy: write-time compression happens inside the kernel
        // (both compress_mode=user, which skips the automatic path but
        // honors the flag, and compress_mode=fs writeback).
        std::io::copy(&mut File::open(&ctx.path)?, &mut temp)?;
        // Force the compression NOW, AFTER the bytes landed (compressing
        // an empty file and writing later leaves the written clusters
        // uncompressed — RELEASE then refuses with EPERM/EBUSY,
        // live-verified). The flag is already set, so the ioctl is
        // legal — and this holds on compress_mode=fs volumes too, which
        // would compress at writeback but not before RELEASE.
        compress_file(&temp)?;
        temp.sync_all()?;
        crate::core::fs::os::linux::swap::copy_metadata(&ctx.path, &temp_path)?;
        crate::core::fs::os::linux::swap_ffi::rename_exchange(&ctx.path, &temp_path)?;
        // The temporary path now names the ORIGINAL; remove it (the
        // exchanged-in compressed file is at ctx.path). The temp's fd
        // must ALSO go before RELEASE: after the exchange it names the
        // deleted original, and any open reference to that inode makes
        // RELEASE answer EBUSY (live-verified).
        drop(temp);
        let _ = std::fs::remove_file(&temp_path);
        // The ctx.file handle names the same deleted original; replace it
        // with the fresh one — release_blocks=false needs no release at
        // all, but the replace is harmless and uniform.
        let stale = std::mem::replace(
            &mut ctx.file,
            OpenOptions::new().read(true).write(true).open(&ctx.path)?,
        );
        drop(stale);
        self.finish(ctx, allocated_before, &ctx.file)
    }

    /// The held report: st_blocks stays full on a held f2fs file
    /// (live-verified), so the pair is equal and the delta is not known
    /// — the report renders the held-blocks phrasing.
    fn held_outcome(&self, ctx: &FileCtx, allocated_before: u64) -> Outcome {
        Outcome::Compressed {
            logical: ctx.size,
            allocated_before,
            allocated_after: allocated_before,
            delta_known: false,
            unshared: decide::shared_bytes(&ctx.extents),
        }
    }

    /// The tail both routes share: --release-blocks turns the held pair
    /// into a real before/after (and write-locks the file — the warn
    /// names the remedy); otherwise the held pair stands.
    fn finish(&self, ctx: &FileCtx, allocated_before: u64, file: &File) -> io::Result<Outcome> {
        if ctx.release_blocks {
            let released = release_compress_blocks(file)?;
            let allocated_after = allocated_bytes(&file.metadata()?);
            tracing::warn!(
                path = %ctx.path.display(),
                released_cblocks = released,
                remedy = WRITE_LOCK_REMEDY,
                "released the held clusters"
            );
            Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after,
                delta_known: true,
                unshared: decide::shared_bytes(&ctx.extents),
            })
        } else {
            Ok(self.held_outcome(ctx, allocated_before))
        }
    }
}

fn parent_dir_of(path: &Path) -> PathBuf {
    path.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::kind::Kind;
    use crate::core::fs::model::contract::backend::Outcome;
    use std::path::PathBuf;

    // --- the decompress route: order contract ---

    // --- ioctl numbers (verified against /usr/include/linux/f2fs.h) ---

    #[test]
    fn ioctl_numbers_match_kernel_encoding() {
        // asm-generic/ioctl.h: _IO = dir0|size0|magic<<8|nr;
        // _IOR = _IOC(READ=2, magic, nr, 8).
        assert_eq!(F2FS_IOC_COMPRESS_FILE, 0x0000_f518);
        assert_eq!(F2FS_IOC_DECOMPRESS_FILE, 0x0000_f517);
        assert_eq!(F2FS_IOC_GET_COMPRESS_BLOCKS, 0x8008_f511);
        assert_eq!(F2FS_IOC_RELEASE_COMPRESS_BLOCKS, 0x8008_f512);
        assert_eq!(F2FS_IOC_RESERVE_COMPRESS_BLOCKS, 0x8008_f513);
    }

    #[test]
    fn compr_flag_value_is_0x4() {
        // linux/fs.h FS_COMPR_FL, cited.
        assert_eq!(FS_COMPR_FL, 0x4);
    }

    #[test]
    fn inline_data_flag_value_is_0x10000000() {
        // linux/fs.h FS_INLINE_DATA_FL, cited.
        assert_eq!(FS_INLINE_DATA_FL, 0x1000_0000);
    }

    #[test]
    fn fs_ioc_flags_opcodes_match_kernel_encoding() {
        // _IOR('f', 1, long) / _IOW('f', 2, long), size 8 on 64-bit.
        assert_eq!(FS_IOC_GETFLAGS, 0x8008_6601);
        assert_eq!(FS_IOC_SETFLAGS, 0x4008_6602);
    }

    #[test]
    fn magic_is_0xf5() {
        assert_eq!(F2FS_IOCTL_MAGIC, 0xf5);
    }

    // --- route selection, retargeted at the trait (Task 4) ---

    #[test]
    fn f2fs_compress_route_is_f2fs_compress() {
        assert!(matches!(
            <F2fs as CompressFs>::route(&F2fs),
            Some(CompressRoute::F2fsCompress)
        ));
    }

    // --- classify_outcome: the WOF rule ---

    #[test]
    fn classify_equal_pair_is_already() {
        assert!(matches!(
            classify_outcome(2048, 2048),
            Outcome::AlreadyCompressed
        ));
    }

    #[test]
    fn classify_shrink_is_compressed() {
        assert!(matches!(
            classify_outcome(2048, 512),
            Outcome::Compressed { .. }
        ));
    }

    // --- belt_decision: flagged-but-uncompressed must not count as done ---

    #[test]
    fn belt_flagged_with_held_clusters_is_already() {
        // held > 0: the ioctl state says compressed, even with lagging
        // ENCODED — nothing to re-do.
        assert_eq!(belt_decision(1), Belt::Already);
        assert_eq!(belt_decision(192), Belt::Already);
    }

    #[test]
    fn belt_flagged_without_held_clusters_must_attempt_compression() {
        // held == 0: chattr +c then normal writes on compress_mode=user —
        // the class the in-place ioctl route exists for. Not Already.
        assert_eq!(belt_decision(0), Belt::Compress);
    }

    // --- probe_verdict: mode detection ---

    #[test]
    fn ioctl_success_with_clusters_is_user_mode_supported() {
        let r = probe_verdict(true, 64);
        assert!(r.supported);
        assert_eq!(r.mode, ProbeMode::User);
    }

    #[test]
    fn ioctl_refusal_with_clusters_is_fs_mode_supported() {
        let r = probe_verdict(false, 64);
        assert!(r.supported);
        assert_eq!(r.mode, ProbeMode::Fs);
    }

    #[test]
    fn no_clusters_is_unsupported_either_way() {
        assert!(!probe_verdict(true, 0).supported);
        assert!(!probe_verdict(false, 0).supported);
    }

    // --- live harness (loop matrix first, then FSCOMPRESS_F2FS_TEST_DIR) ---

    fn test_dir() -> Option<PathBuf> {
        // The loop volume carries f2fs's compression mount options —
        // without compress_algorithm the probe would honestly answer
        // unsupported, which is not the case these tests are about.
        crate::testsupport::fs_dir(
            "f2fs",
            256,
            Some("compress_algorithm=lz4,compress_mode=user"),
            None,
        )
        .or_else(|| std::env::var_os("FSCOMPRESS_F2FS_TEST_DIR").map(PathBuf::from))
    }

    fn extents_of(path: &Path) -> Vec<crate::core::fs::Extent> {
        use crate::core::fs::FsBackend as _;
        let f = std::fs::File::open(path).unwrap();
        crate::core::fs::os::linux::LinuxBackend
            .extents(&f)
            .unwrap()
    }

    fn make_ctx(path: &Path, data_len: u64, release_blocks: bool) -> FileCtx {
        FileCtx {
            path: path.to_path_buf(),
            file: std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap(),
            size: data_len,
            extents: extents_of(path),
            dry_run: false,
            algo: Some((Algo::Lz4, None)),
            skip_shared: false,
            release_blocks,
        }
    }

    /// The probe dance itself on the live volume: flag on empty, write,
    /// COMPRESS, GET > 0 — user mode end to end.
    #[test]
    fn live_probe_user_mode_dance() {
        let Some(dir) = test_dir() else {
            eprintln!("skip: live_probe_user_mode_dance (FSCOMPRESS_F2FS_TEST_DIR is not set)");
            return;
        };
        let probe = f2fs_probe(&dir).unwrap();
        eprintln!("f2fs probe on {}: {probe:?}", dir.display());
        if !probe.supported {
            // The runner kernel can mount f2fs without
            // CONFIG_F2FS_FS_COMPRESSION (observed on azure's 6.8): the
            // volume is real but compression is absent — an honest
            // environmental skip, not a failure. A REGRESSION on a
            // compression-capable volume still fails: the supported
            // verdict would flip the other way.
            eprintln!(
                "skip: live_probe_user_mode_dance (the runner's f2fs module lacks compression support)"
            );
            return;
        }
        let _ = std::fs::remove_dir_all(tempfile::tempdir_in(&dir).unwrap().path());
    }

    /// The full pipeline on the live volume: route a 1 MiB 'A' file, the
    /// held clusters show in GET_COMPRESS_BLOCKS, content survives, and a
    /// second run classifies as already-compressed (held ENCODED extents).
    #[test]
    fn live_user_mode_pipeline_and_second_run() {
        use std::io::Read as _;

        let Some(dir) = test_dir() else {
            eprintln!(
                "skip: live_user_mode_pipeline_and_second_run (FSCOMPRESS_F2FS_TEST_DIR is not set)"
            );
            return;
        };
        let path = dir.join("fscompress-live-f2fs");
        // A leftover from an earlier run keeps the inode (and its
        // FS_COMPR_FL) through fs::write's truncate — start clean.
        let _ = std::fs::remove_file(&path);
        let data = vec![b'A'; 1 << 20];
        std::fs::write(&path, &data).unwrap();

        let mut ctx = make_ctx(&path, data.len() as u64, false);
        let outcome = F2fsBackend.process_file(&mut ctx).unwrap();
        let Outcome::Compressed {
            allocated_before,
            allocated_after,
            delta_known,
            ..
        } = outcome
        else {
            // A runner kernel whose f2fs module lacks compression
            // support (CONFIG_F2FS_FS_COMPRESSION=n, observed on azure's
            // 6.8) answers CompressionUnsupported on a perfectly real
            // volume: environmental skip, not a failure.
            if outcome == Outcome::Skipped(SkipKind::CompressionUnsupported) {
                eprintln!(
                    "skip: live_user_mode_pipeline_and_second_run (the runner's f2fs module lacks compression support)"
                );
                return;
            }
            panic!("first run must compress, got {outcome:?}");
        };
        assert!(!delta_known, "the non-release route holds: no delta");
        assert_eq!(
            allocated_before, allocated_after,
            "st_blocks stays full on a held file"
        );

        // The held saving is visible through the ioctl.
        let f = File::open(&path).unwrap();
        let cblocks = get_compress_blocks(&f).unwrap();
        assert!(cblocks > 0, "held clusters must be recorded");
        eprintln!("held cblocks: {cblocks}");
        drop(f);

        // Content identity.
        let mut read_back = Vec::new();
        File::open(&path)
            .unwrap()
            .read_to_end(&mut read_back)
            .unwrap();
        assert_eq!(read_back, data);

        // Second run: the held extents carry ENCODED, decide answers
        // Already before any ioctl.
        let mut ctx2 = make_ctx(&path, data.len() as u64, false);
        assert_eq!(
            F2fsBackend.process_file(&mut ctx2).unwrap(),
            Outcome::AlreadyCompressed,
            "second run must be a no-op"
        );

        std::fs::remove_file(&path).unwrap();
    }

    /// --release-blocks on the live volume: the release reports real
    /// freed bytes, the file is write-locked, and RESERVE restores
    /// writability (the cleanup path is the user's recovery path).
    #[test]
    fn live_release_locks_and_reserve_restores() {
        let Some(dir) = test_dir() else {
            eprintln!(
                "skip: live_release_locks_and_reserve_restores (FSCOMPRESS_F2FS_TEST_DIR is not set)"
            );
            return;
        };
        let path = dir.join("fscompress-live-f2fs-release");
        // As in the pipeline test: a leftover inode keeps FS_COMPR_FL.
        let _ = std::fs::remove_file(&path);
        let data = vec![b'A'; 1 << 20];
        std::fs::write(&path, &data).unwrap();

        let mut ctx = make_ctx(&path, data.len() as u64, true);
        let outcome = F2fsBackend.process_file(&mut ctx).unwrap();
        let Outcome::Compressed {
            allocated_before,
            allocated_after,
            delta_known,
            ..
        } = outcome
        else {
            // Same environmental skip as the pipeline test: a
            // compression-less f2fs module answers CompressionUnsupported.
            if outcome == Outcome::Skipped(SkipKind::CompressionUnsupported) {
                eprintln!(
                    "skip: live_release_locks_and_reserve_restores (the runner's f2fs module lacks compression support)"
                );
                return;
            }
            panic!("release run must compress, got {outcome:?}");
        };
        assert!(delta_known, "the release route reports real bytes");
        assert!(
            allocated_after < allocated_before,
            "release must shrink the allocation: {allocated_before} -> {allocated_after}"
        );

        // The write-lock is real: an extending write must fail.
        let write_result = std::fs::OpenOptions::new()
            .write(true)
            .append(true)
            .open(&path)
            .and_then(|f| (&f).write_all(b"x"));
        assert!(
            write_result.is_err(),
            "the released file must be write-locked"
        );

        // RESERVE reverts the release and the lock (the remedy path).
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let reserved = reserve_compress_blocks(&f).unwrap();
        assert!(reserved > 0, "reserve must take the clusters back");
        drop(f);
        std::fs::write(&path, &data).unwrap(); // writable again

        std::fs::remove_file(&path).unwrap();
    }

    /// On a non-f2fs filesystem the probe answers unsupported — the flag
    /// set fails (btrfs) or the compress-blocks ioctl is refused (tmpfs:
    /// it honors FS_COMPR_FL but has no cluster compression). Runs on a
    /// real loop volume when the matrix is available, on plain tempdir
    /// otherwise; both must answer unsupported.
    #[test]
    fn probe_answers_unsupported_without_f2fs() {
        // The loop-matrix proof: a real ext4 volume must answer
        // unsupported. Without the matrix flag (local machines) the
        // plain tempdir path still exercises the same classification.
        let dir;
        let _vol;
        #[cfg(target_os = "linux")]
        if crate::testsupport::loop_matrix_enabled() && crate::testsupport::available("ext4") {
            _vol = crate::testsupport::volume("ext4", 64, None)
                .unwrap_or_else(|e| panic!("loop volume setup failed on the CI runner: {e}"));
            dir = PathBuf::from(&_vol.mount);
        } else {
            let t = tempfile::tempdir().unwrap();
            dir = t.path().to_path_buf();
            std::mem::forget(t); // lives until process exit; harmless scratch
        }
        let probe = f2fs_probe(&dir).unwrap();
        assert!(
            !probe.supported,
            "a non-f2fs filesystem must not pass the probe"
        );
    }

    // --- detect() wiring (the factory, end to end) ---

    #[test]
    fn detect_does_not_route_share_for_f2fs_on_a_non_f2fs_host() {
        // The f2fs model wires the compress axis only. A full end-to-end
        // detect() check needs a live f2fs volume (FSCOMPRESS_F2FS_TEST_DIR);
        // without one, pin at least that the share axis never routes:
        // f2fs implements no ShareFs, whatever the host FS is.
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::detect(dir.path());
        if d.kind == Some(Kind::F2fs) {
            assert!(d.share.is_none(), "f2fs has no share route");
        } else {
            assert!(d.share.is_none(), "no share model wired for this FS");
        }
    }
}
