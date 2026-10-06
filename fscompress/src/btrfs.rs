//! The btrfs backend: the kernel does the work (`BTRFS_IOC_DEFRAG_RANGE`,
//! spec section 2.3). No userspace read/write, holes preserved by the
//! kernel; the documented cost — defragmentation breaks reflink sharing —
//! is counted, not hidden (spec section 2.6).

use std::io;
use std::os::unix::fs::MetadataExt;

use fs_core::fs::{ffi as core_ffi, Extent};

use crate::backend::{Backend, FileCtx, Outcome, SkipKind};
use crate::cli::Algo;
use crate::ffi;

/// The btrfs backend. Stateless: everything per-file travels in `FileCtx`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Btrfs;

/// Sum of extent lengths shared with other files: the sharing a rewrite
/// breaks (spec section 2.6).
fn shared_bytes(extents: &[Extent]) -> u64 {
    extents
        .iter()
        .filter(|e| e.flags.contains(core_ffi::FIEMAP_EXTENT_SHARED))
        .map(|e| e.len)
        .sum()
}

/// Extents that carry no data block of their own: inline tails live in
/// metadata, unwritten and delalloc ranges have no stored representation
/// yet. They neither block the compressed verdict nor carry its flag.
fn carries_no_data(e: &Extent) -> bool {
    const NO_DATA: u32 = core_ffi::FIEMAP_EXTENT_DATA_INLINE
        | core_ffi::FIEMAP_EXTENT_UNWRITTEN
        | core_ffi::FIEMAP_EXTENT_UNKNOWN
        | core_ffi::FIEMAP_EXTENT_DELALLOC;
    e.flags.0 & NO_DATA != 0
}

/// The idempotency check (spec section 2.5): a file whose every data extent
/// is already stored compressed must not be rewritten — this is what makes
/// a second run over the same tree a no-op.
///
/// btrfs marks its compressed extents with `FIEMAP_EXTENT_ENCODED`
/// (`filefrag` prints them as "encoded"; verified live in the tests below),
/// and honors the dedicated 2014-extension bit
/// `FIEMAP_EXTENT_DATA_COMPRESSED` where a kernel sets it. Holes and other
/// data-less extents do not block the verdict.
fn already_compressed(extents: &[Extent]) -> bool {
    extents.iter().all(|e| {
        carries_no_data(e)
            || e.flags.contains(core_ffi::FIEMAP_EXTENT_ENCODED)
            || e.flags.contains(core_ffi::FIEMAP_EXTENT_DATA_COMPRESSED)
    })
}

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
    fn process_file(&self, ctx: &FileCtx) -> io::Result<Outcome> {
        // Spec section 3 routes per file: idempotency first, then the
        // shared-extent policy, then the rewrite.
        if already_compressed(&ctx.extents) {
            return Ok(Outcome::AlreadyCompressed);
        }
        let shared = shared_bytes(&ctx.extents);
        if ctx.skip_shared && shared > 0 {
            return Ok(Outcome::Skipped(SkipKind::Shared));
        }
        let (flags, compress_word) = compress_args(ctx.algo)?;
        let allocated_before = allocated_bytes(&ctx.file)?;
        if !ctx.dry_run {
            ffi::defrag_range(&ctx.file, flags, compress_word)?;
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
            unshared: shared,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    use fs_core::fs::linux::LinuxBackend;
    use fs_core::fs::{ExtentFlags, FsBackend};

    use crate::fskind::{self, Kind};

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

    fn ctx(extents: Vec<Extent>, file: &std::fs::File) -> FileCtx {
        let size = extents.iter().map(|e| e.len).sum();
        FileCtx {
            file: file.try_clone().expect("fd clone"),
            size,
            extents,
            dry_run: false,
            algo: None,
            skip_shared: false,
        }
    }

    // --- the pure decision logic ---

    #[test]
    fn shared_bytes_sums_only_shared_extents() {
        let exts = vec![
            extent(4096, core_ffi::FIEMAP_EXTENT_SHARED),
            extent(8192, 0),
            extent(
                1024,
                core_ffi::FIEMAP_EXTENT_SHARED | core_ffi::FIEMAP_EXTENT_LAST,
            ),
        ];
        assert_eq!(shared_bytes(&exts), 5120);
        assert_eq!(shared_bytes(&[]), 0);
    }

    #[test]
    fn all_encoded_extents_mean_already_compressed() {
        let exts = vec![
            extent(4096, core_ffi::FIEMAP_EXTENT_ENCODED),
            extent(
                4096,
                core_ffi::FIEMAP_EXTENT_ENCODED | core_ffi::FIEMAP_EXTENT_LAST,
            ),
        ];
        assert!(already_compressed(&exts));
    }

    #[test]
    fn one_plain_extent_blocks_the_verdict() {
        let exts = vec![
            extent(4096, core_ffi::FIEMAP_EXTENT_ENCODED),
            extent(4096, core_ffi::FIEMAP_EXTENT_LAST),
        ];
        assert!(!already_compressed(&exts));
    }

    #[test]
    fn data_compressed_bit_is_honored() {
        let exts = vec![extent(4096, core_ffi::FIEMAP_EXTENT_DATA_COMPRESSED)];
        assert!(already_compressed(&exts));
    }

    #[test]
    fn dataless_extents_do_not_block_the_verdict() {
        let exts = vec![extent(
            4096,
            core_ffi::FIEMAP_EXTENT_DATA_INLINE | core_ffi::FIEMAP_EXTENT_LAST,
        )];
        assert!(already_compressed(&exts));
        assert!(already_compressed(&[]));
    }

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

        let exts = vec![extent(8192, core_ffi::FIEMAP_EXTENT_ENCODED)];
        let outcome = Btrfs.process_file(&ctx(exts, &f)).unwrap();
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

        let exts = vec![extent(8192, core_ffi::FIEMAP_EXTENT_SHARED)];
        let mut c = ctx(exts, &f);
        c.skip_shared = true;
        let outcome = Btrfs.process_file(&c).unwrap();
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
        let exts = vec![extent(8192, core_ffi::FIEMAP_EXTENT_LAST)];
        let mut c = ctx(exts, &f);
        c.dry_run = true;
        c.algo = Some((Algo::Zstd, Some(15)));
        match Btrfs.process_file(&c).unwrap() {
            Outcome::Compressed {
                logical,
                allocated_before,
                allocated_after,
                unshared,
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
        let exts = vec![extent(data.len() as u64, core_ffi::FIEMAP_EXTENT_LAST)];
        let mut c = ctx(exts, &f);
        c.algo = Some((Algo::Zstd, Some(15)));
        let outcome = Btrfs.process_file(&c).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), data, "content changed");
        match outcome {
            Outcome::Compressed {
                logical,
                allocated_before,
                allocated_after,
                unshared,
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
        let c = FileCtx {
            file: be.open_rw(&path).unwrap(),
            size: data.len() as u64,
            extents: exts,
            dry_run: false,
            algo: Some((Algo::Zstd, Some(15))),
            skip_shared: false,
        };
        assert_eq!(Btrfs.process_file(&c).unwrap(), Outcome::AlreadyCompressed);
        assert_eq!(std::fs::read(&path).unwrap(), data, "content changed");
    }
}
