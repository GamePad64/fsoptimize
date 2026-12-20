//! The btrfs backend: the kernel does the work (`BTRFS_IOC_DEFRAG_RANGE`,
//! spec section 2.3). No userspace read/write, holes preserved by the
//! kernel; the documented cost — defragmentation breaks reflink sharing —
//! is counted, not hidden (spec section 2.6).

use std::io;
use std::os::unix::fs::MetadataExt;

use crate::core::fs::os::linux::ffi as core_ffi;
use rustix::io::Errno;

use crate::compress::backend::{Backend, FileCtx, Outcome, SkipKind};
use crate::compress::cli::Algo;
use crate::compress::decide::{self, Decision};
use crate::compress::ffi;

/// The btrfs backend. Stateless: everything per-file travels in `FileCtx`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Btrfs;

/// The ioctl flags and the `compress_type` union word for the `--algo`
/// choice. Without `--algo` the COMPRESS flag is omitted entirely: the
/// kernel rewrites under whatever the inode property or mount default
/// selects — the ioctl parameter is omitted (spec section 2.2). The level
/// rides in the union's `__s8` byte behind the COMPRESS_LEVEL flag; an
/// older kernel rejects that flag, which is the clean per-file error the
/// spec promises for pre-6.15 kernels.
fn compress_args(algo: Option<(Algo, Option<i8>)>) -> io::Result<(u64, u32)> {
    let Some((kind, level)) = algo else {
        return Ok((0, 0));
    };
    let kind_byte: u8 = match kind {
        Algo::Zstd => ffi::BTRFS_COMPRESS_ZSTD,
        Algo::Zlib => ffi::BTRFS_COMPRESS_ZLIB,
        Algo::Lzo => ffi::BTRFS_COMPRESS_LZO,
        // NTFS-only algorithms never reach this backend: routing rejects
        // them on btrfs before any per-file work starts.
        Algo::Lznt1
        | Algo::Xpress4k
        | Algo::Xpress8k
        | Algo::Xpress16k
        | Algo::Lzx
        | Algo::Lz4
        | Algo::Lzfse => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("algorithm {} is not supported on btrfs", kind.name()),
            ));
        }
    };
    match level {
        None => Ok((ffi::BTRFS_DEFRAG_RANGE_COMPRESS, u32::from(kind_byte))),
        // The CLI parse rejects a level on lzo; a programmatically built
        // FileCtx can still carry one, and must not have it dropped
        // silently.
        Some(_) if kind == Algo::Lzo => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "lzo takes no level",
        )),
        Some(level) => Ok((
            ffi::BTRFS_DEFRAG_RANGE_COMPRESS | ffi::BTRFS_DEFRAG_RANGE_COMPRESS_LEVEL,
            ffi::compress_word(kind_byte, Some(level)),
        )),
    }
}

/// On-disk usage of the file the fd points at: `st_blocks` counts 512-byte
/// sectors, and on btrfs it reflects the compressed allocation.
fn allocated_bytes(file: &std::fs::File) -> io::Result<u64> {
    Ok(file.metadata()?.blocks() * 512)
}

impl Backend for Btrfs {
    fn process_file(&self, ctx: &mut FileCtx) -> io::Result<Outcome> {
        // Spec section 3 routes per file; `plan` owns that order.
        let shared = decide::shared_bytes(&ctx.extents);
        match decide::plan(&ctx.extents, ctx.algo.is_some(), ctx.skip_shared) {
            Decision::Already => return Ok(Outcome::AlreadyCompressed),
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Rewrite => {}
        }
        let (flags, compress_word) = compress_args(ctx.algo)?;
        let allocated_before = allocated_bytes(&ctx.file)?;
        if !ctx.dry_run {
            match ffi::defrag_range(&ctx.file, flags, compress_word) {
                Ok(()) => {}
                // An inode with the `compression=no` property refuses the
                // compressing defrag with EOPNOTSUPP (verified live in
                // Task 2): that file is skipped with its own reason, not
                // failed. Only the compressing request maps — a plain
                // defrag reporting EOPNOTSUPP would be something else.
                Err(e)
                    if flags & ffi::BTRFS_DEFRAG_RANGE_COMPRESS != 0
                        && core_ffi::errno_of(&e) == Some(Errno::OPNOTSUPP) =>
                {
                    return Ok(Outcome::Skipped(SkipKind::CompressionUnsupported));
                }
                Err(e) => return Err(e),
            }
        }
        // In dry-run nothing changed, so the allocation cannot have.
        let allocated_after = if ctx.dry_run {
            allocated_before
        } else {
            allocated_bytes(&ctx.file)?
        };
        Ok(Outcome::Compressed {
            logical: ctx.size,
            allocated_before,
            allocated_after,
            delta_known: true,
            unshared: shared,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    use crate::core::fs::os::linux::LinuxBackend;
    use crate::core::fs::{Extent, ExtentFlags, FsBackend};

    use crate::compress::fskind::{self, Kind};

    fn test_dir() -> PathBuf {
        std::env::var_os("FSCOMPRESS_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn extent(len: u64, flags: u32) -> Extent {
        Extent {
            logical: 0,
            physical: 1 << 20,
            len,
            flags: ExtentFlags(flags),
        }
    }

    fn ctx(extents: Vec<Extent>, file: &std::fs::File, path: &std::path::Path) -> FileCtx {
        let size = extents.iter().map(|e| e.len).sum();
        FileCtx {
            path: path.to_path_buf(),
            file: file.try_clone().expect("fd clone"),
            size,
            extents,
            dry_run: false,
            algo: None,
            skip_shared: false,
            release_blocks: false,
        }
    }

    // --- the decision logic moved to `decide`; these pin its integration ---

    #[test]
    fn compress_args_without_algo_omit_the_compress_flag() {
        assert_eq!(compress_args(None).unwrap(), (0, 0));
    }

    #[test]
    fn compress_args_map_algo_and_level() {
        let zstd = Some((Algo::Zstd, None));
        assert_eq!(
            compress_args(zstd).unwrap(),
            (ffi::BTRFS_DEFRAG_RANGE_COMPRESS, 3)
        );

        let zstd15 = Some((Algo::Zstd, Some(15)));
        assert_eq!(
            compress_args(zstd15).unwrap(),
            (
                ffi::BTRFS_DEFRAG_RANGE_COMPRESS | ffi::BTRFS_DEFRAG_RANGE_COMPRESS_LEVEL,
                0x0000_0F03
            )
        );

        let zstd_neg = Some((Algo::Zstd, Some(-1)));
        assert_eq!(
            compress_args(zstd_neg).unwrap(),
            (
                ffi::BTRFS_DEFRAG_RANGE_COMPRESS | ffi::BTRFS_DEFRAG_RANGE_COMPRESS_LEVEL,
                0x0000_FF03
            )
        );

        let zlib9 = Some((Algo::Zlib, Some(9)));
        assert_eq!(
            compress_args(zlib9).unwrap(),
            (
                ffi::BTRFS_DEFRAG_RANGE_COMPRESS | ffi::BTRFS_DEFRAG_RANGE_COMPRESS_LEVEL,
                0x0000_0901
            )
        );

        let lzo = Some((Algo::Lzo, None));
        assert_eq!(
            compress_args(lzo).unwrap(),
            (ffi::BTRFS_DEFRAG_RANGE_COMPRESS, 2)
        );
    }

    #[test]
    fn compress_args_reject_a_level_on_lzo() {
        let lzo3 = Some((Algo::Lzo, Some(3)));
        let err = compress_args(lzo3).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    // --- process_file classification (no ioctl needed) ---

    #[test]
    fn an_already_compressed_file_is_skipped_without_the_ioctl() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("already");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&[7u8; 8192])
            .unwrap();
        let f = std::fs::File::open(&path).unwrap();

        let exts = vec![extent(8192, crate::core::fs::FIEMAP_EXTENT_ENCODED)];
        let outcome = Btrfs.process_file(&mut ctx(exts, &f, &path)).unwrap();
        assert_eq!(outcome, Outcome::AlreadyCompressed);
    }

    #[test]
    fn skip_shared_wins_over_the_rewrite() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("shared");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&[7u8; 8192])
            .unwrap();
        let f = std::fs::File::open(&path).unwrap();

        let exts = vec![extent(8192, crate::core::fs::FIEMAP_EXTENT_SHARED)];
        let mut c = ctx(exts, &f, &path);
        c.skip_shared = true;
        let outcome = Btrfs.process_file(&mut c).unwrap();
        assert_eq!(outcome, Outcome::Skipped(SkipKind::Shared));
    }

    #[test]
    fn dry_run_reports_the_change_without_making_it() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("dry");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&[7u8; 8192])
            .unwrap();
        let f = std::fs::File::open(&path).unwrap();

        // Plain extents: the classifier must want to compress, and the
        // dry-run must not change the file.
        let exts = vec![extent(8192, crate::core::fs::FIEMAP_EXTENT_LAST)];
        let mut c = ctx(exts, &f, &path);
        c.dry_run = true;
        c.algo = Some((Algo::Zstd, Some(15)));
        match Btrfs.process_file(&mut c).unwrap() {
            Outcome::Compressed {
                logical,
                allocated_before,
                allocated_after,
                unshared,
                ..
            } => {
                assert_eq!(logical, 8192);
                assert_eq!(allocated_after, allocated_before);
                assert_eq!(unshared, 0);
                assert!(allocated_before > 0);
            }
            other => panic!("dry-run of a plain file produced {other:?}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), vec![7u8; 8192]);
    }

    // --- the live ioctl (runs here: the repo lives on btrfs) ---

    /// Allows skipping the live-btrfs tests, but only explicitly, via an
    /// environment variable — the same convention as fs-core's
    /// FSDEDUP_ALLOW_NO_DEDUP. The test filesystem here is btrfs, so by
    /// default the tests must run and fail for real if something is wrong.
    fn skip_if_not_allowed(test: &str) -> bool {
        if std::env::var_os("FSCOMPRESS_ALLOW_NO_BTRFS").is_some() {
            eprintln!(
                "skip: {test} (FSCOMPRESS_ALLOW_NO_BTRFS is set; this machine is assumed to lack btrfs)"
            );
            return true;
        }
        false
    }

    #[test]
    fn defrag_zstd15_rewrites_a_plain_file_in_place() {
        if skip_if_not_allowed("defrag_zstd15_rewrites_a_plain_file_in_place") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        assert_eq!(
            fskind::detect(dir.path()).unwrap(),
            Kind::Btrfs,
            "the test dir must be on btrfs"
        );

        // 1 MiB of one byte: maximally compressible, and the pattern
        // survives any content-preserving rewrite.
        let data = vec![7u8; 1 << 20];
        let path = dir.path().join("live");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        std::fs::File::open(&path).unwrap().sync_all().unwrap();

        // Synthetic plain extents force the rewrite path regardless of what
        // the mount marks fresh files with (a compress-force mount already
        // marks fresh files encoded; the classification contract itself is
        // pinned by the unit tests above). This test is about the ioctl:
        // the request is accepted, the file survives byte-identical, and
        // the counters are sane.
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let exts = vec![extent(
            data.len() as u64,
            crate::core::fs::FIEMAP_EXTENT_LAST,
        )];
        let mut c = ctx(exts, &f, &path);
        c.algo = Some((Algo::Zstd, Some(15)));
        let outcome = Btrfs.process_file(&mut c).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), data, "content changed");
        match outcome {
            Outcome::Compressed {
                logical,
                allocated_before,
                allocated_after,
                unshared,
                ..
            } => {
                assert_eq!(logical, data.len() as u64);
                assert_eq!(unshared, 0);
                assert!(allocated_before > 0);
                // A compression-capable kernel shrinks the file. Kernels
                // that mark compressed extents but save no space (observed
                // on the devenv appliance: even `btrfs filesystem defrag
                // -czstd -L15` leaves st_blocks unchanged) skip only this
                // assertion, explicitly.
                if std::env::var_os("FSCOMPRESS_ALLOW_NO_COMPRESSION").is_some() {
                    eprintln!(
                        "note: allocated-shrink assertion skipped (FSCOMPRESS_ALLOW_NO_COMPRESSION: {allocated_before} -> {allocated_after})"
                    );
                } else {
                    assert!(
                        allocated_after < allocated_before,
                        "defrag -czstd -L15 did not shrink the file: \
                         {allocated_before} -> {allocated_after}"
                    );
                }
            }
            other => panic!("expected Compressed, got {other:?}"),
        }

        // Whatever the kernel produced, its extent map now reads as
        // compressed — the second run must be a no-op (spec section 2.5).
        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let exts = be.extents(&h).unwrap();
        let mut c = FileCtx {
            path: path.clone(),
            file: be.open_rw(&path).unwrap(),
            size: data.len() as u64,
            extents: exts,
            dry_run: false,
            algo: Some((Algo::Zstd, Some(15))),
            skip_shared: false,
            release_blocks: false,
        };
        assert_eq!(
            Btrfs.process_file(&mut c).unwrap(),
            Outcome::AlreadyCompressed
        );
        assert_eq!(std::fs::read(&path).unwrap(), data, "content changed");
    }
}
