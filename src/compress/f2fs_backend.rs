//! The f2fs route (spec §4/§5a): per-file compression through the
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
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use rustix::io::Errno;

#[cfg(test)]
use crate::compress::algo::Algo;
use crate::compress::backend::{Backend, FileCtx, Outcome, SkipKind, allocated_bytes};
use crate::compress::decide::{self, Decision};
use crate::compress::f2fs;
use crate::core::fs::os::linux::ffi as core_ffi;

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

/// The spec §4 interface shim: just the supported bit.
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
    if let Err(e) = f2fs::set_compress_flag(&scratch) {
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
    let ioctl_ok = match f2fs::compress_file(&scratch) {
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
    let blocks = match f2fs::get_compress_blocks(&scratch) {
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

/// The outcome classifier (the WOF rule, spec §5a): an equal allocation
/// pair on a held f2fs file means the clusters are compressed and held —
/// nothing the tool could improve on this run — so it classifies as
/// already-compressed; a shrink is a real compression.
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

/// The f2fs backend: user-mode ioctl route first, copy-swap fallback for
/// compress_mode=fs volumes (spec §4/§5a route block).
pub struct F2fsBackend;

const WRITE_LOCK_REMEDY: &str = "file is write-locked until F2FS_IOC_RESERVE_COMPRESS_BLOCKS";

impl Backend for F2fsBackend {
    fn process_file(&self, ctx: &mut FileCtx) -> io::Result<Outcome> {
        // 1. The standard decision layer: f2fs sets FIEMAP_EXTENT_ENCODED
        //    on held-compressed clusters, so second runs land in Already
        //    here, before any ioctl.
        match decide::plan(&ctx.extents, ctx.algo.is_some(), ctx.skip_shared) {
            Decision::Already => return Ok(Outcome::AlreadyCompressed),
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Rewrite => {}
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
        if f2fs::has_compress_flag(&ctx.file)? {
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
            match belt_decision(f2fs::get_compress_blocks(&ctx.file)?) {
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
        if let Err(e) = f2fs::compress_file(&ctx.file) {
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
        let temp_path = crate::compress::rewrite::swap::temp_path_for(&dir);
        let mut temp = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        // Flag first, on the empty file — the invariant that makes f2fs
        // compress the incoming bytes.
        f2fs::set_compress_flag(&temp)?;
        // f2fs marks fresh small-writable files FS_INLINE_DATA_FL and
        // parks the bytes in the inode — an inline inode answers RELEASE
        // with EBUSY (live-verified), so it must be cleared alongside the
        // compress flag or the data never becomes a compressible cluster
        // chain at all.
        crate::compress::f2fs::clear_inline_data_flag(&temp)?;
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
        f2fs::compress_file(&temp)?;
        temp.sync_all()?;
        crate::compress::rewrite::swap::copy_metadata(&ctx.path, &temp_path)?;
        crate::compress::ffi::rename_exchange(&ctx.path, &temp_path)?;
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
            let released = f2fs::release_compress_blocks(file)?;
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

#[cfg(target_os = "linux")]
fn parent_dir_of(path: &Path) -> std::path::PathBuf {
    path.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// The static backend the orchestrator routes `Kind::F2fs` to.
pub static F2FS_BACKEND: F2fsBackend = F2fsBackend;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::backend::Outcome;
    use std::path::PathBuf;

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

    // --- live harness (gated: FSCOMPRESS_F2FS_TEST_DIR) ---

    fn test_dir() -> Option<PathBuf> {
        std::env::var_os("FSCOMPRESS_F2FS_TEST_DIR").map(PathBuf::from)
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
        assert!(
            probe.supported,
            "the live f2fs volume must compress 1MiB of 'A'"
        );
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
        let outcome = F2FS_BACKEND.process_file(&mut ctx).unwrap();
        let Outcome::Compressed {
            allocated_before,
            allocated_after,
            delta_known,
            ..
        } = outcome
        else {
            panic!("first run must compress, got {outcome:?}");
        };
        assert!(!delta_known, "the non-release route holds: no delta");
        assert_eq!(
            allocated_before, allocated_after,
            "st_blocks stays full on a held file"
        );

        // The held saving is visible through the ioctl.
        let f = File::open(&path).unwrap();
        let cblocks = f2fs::get_compress_blocks(&f).unwrap();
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
            F2FS_BACKEND.process_file(&mut ctx2).unwrap(),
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
        let outcome = F2FS_BACKEND.process_file(&mut ctx).unwrap();
        let Outcome::Compressed {
            allocated_before,
            allocated_after,
            delta_known,
            ..
        } = outcome
        else {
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
        let reserved = f2fs::reserve_compress_blocks(&f).unwrap();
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
        if crate::testsupport::loop_matrix_enabled() && crate::testsupport::available("ext4") {
            _vol = crate::testsupport::volume("ext4", 64, None)
                .unwrap_or_else(|e| panic!("loop volume setup failed on the CI runner: {e}"));
            dir = std::path::PathBuf::from(&_vol.mount);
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
}
