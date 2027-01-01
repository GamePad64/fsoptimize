//! The Linux backend: FIEMAP for the extent map, FIDEDUPERANGE for dedup.
//! The ioctl layer it sits on lives in the [`ffi`] submodule.

pub mod btrfs_ffi;
pub mod ffi;
pub mod swap;
pub mod swap_ffi;

use std::fs::{File, OpenOptions};
use std::io;
use std::os::linux::fs::MetadataExt;
use std::os::unix::fs::FileExt;
use std::path::Path;

use rustix::io::Errno;

use crate::core::fs::{DedupOutcome, Extent, ExtentFlags, FsBackend};
use crate::core::id::FileId;

/// A backend on top of the Linux VFS: FIEMAP for the extent map,
/// FIDEDUPERANGE for dedup. Works on any filesystem where these ioctls
/// are supported.
#[derive(Debug, Clone, Copy, Default)]
pub struct LinuxBackend;

impl FsBackend for LinuxBackend {
    type Handle = File;

    fn open_ro(&self, path: &Path) -> io::Result<File> {
        File::open(path)
    }

    fn open_rw(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(path)
    }

    fn file_id(&self, h: &File) -> io::Result<FileId> {
        let md = h.metadata()?;
        Ok(FileId {
            dev: md.st_dev(),
            ino: md.st_ino(),
        })
    }

    fn size(&self, h: &File) -> io::Result<u64> {
        Ok(h.metadata()?.len())
    }

    fn extents(&self, h: &File) -> io::Result<Vec<Extent>> {
        // The kernel rounds the last extent's `fe_length` up to the block
        // size, so a file whose size is not a multiple of the block size
        // gets an extent reaching past EOF (verified live on btrfs: a
        // 144 849 192-byte file reported as 144 850 944). Any consumer
        // reading over `fe_length` then hits EOF mid-read — the reason
        // fsparse skipped every unaligned file with "unexpected end of
        // file". Capped here, at the boundary, so every `Extent` consumer
        // sees the same EOF-honest lengths the Windows backend already
        // documents for its retrieval-pointer walk (`os::retrieval_extents`).
        let size = self.size(h)?;
        Ok(ffi::fiemap_all(h)?
            .into_iter()
            .map(|e| {
                let len = e.fe_length.min(size.saturating_sub(e.fe_logical));
                Extent {
                    logical: e.fe_logical,
                    physical: e.fe_physical,
                    len,
                    flags: ExtentFlags(e.fe_flags),
                }
            })
            .filter(|e| e.len > 0)
            .collect())
    }

    fn read_at(&self, h: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        h.read_at(buf, offset)
    }

    fn advise_willneed(&self, h: &File, offset: u64, len: u64) -> io::Result<()> {
        use rustix::fd::AsFd;
        use std::num::NonZeroU64;
        // The hint is advisory by definition: a failure (e.g. the range is
        // past EOF) must not break the working pass — we hand the
        // io::Error up as-is and the cursors swallow it.
        let len = NonZeroU64::new(len);
        rustix::fs::fadvise(h.as_fd(), offset, len, rustix::fs::Advice::WillNeed)
            .map_err(io::Error::from)
    }

    fn dedup(
        &self,
        src: &File,
        src_off: u64,
        dst: &File,
        dst_off: u64,
        len: u64,
    ) -> io::Result<DedupOutcome> {
        match ffi::dedupe_one(src, src_off, len, dst, dst_off) {
            Ok((ffi::FILE_DEDUPE_RANGE_SAME, n)) => Ok(DedupOutcome::Deduped(n)),
            Ok((ffi::FILE_DEDUPE_RANGE_DIFFERS, _)) => Ok(DedupOutcome::Differs),
            Ok((other, _)) => Err(io::Error::other(format!(
                "FIDEDUPERANGE returned unknown status {other}"
            ))),
            Err(e) if ffi::errno_of(&e) == Some(Errno::OPNOTSUPP) => Ok(DedupOutcome::Unsupported),
            Err(e) if ffi::errno_of(&e) == Some(Errno::NOTTY) => Ok(DedupOutcome::Unsupported),
            // The kernel returns EBADE when the length is unaligned and the
            // range does not reach the end of the target file. That is a
            // caller bug, not a filesystem problem.
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Directory for temporary files. Defaults to the current one (the
    /// repository lives on btrfs); overridden via an environment variable
    /// when the tests run on a machine whose cwd is not on a reflink fs.
    fn test_dir() -> std::path::PathBuf {
        // The loop matrix first (a fresh real btrfs volume), then the
        // explicit env dir, then the host's own filesystem.
        crate::testsupport::fs_dir("btrfs", 256, None, Some("FSDEDUP"))
            .or_else(|| {
                std::env::var("FSDEDUP_TEST_DIR")
                    .map(std::path::PathBuf::from)
                    .ok()
            })
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    }

    fn write_file(dir: &std::path::Path, name: &str, data: &[u8]) -> std::path::PathBuf {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(data).unwrap();
        f.sync_all().unwrap();
        p
    }

    #[test]
    fn extents_cover_a_plain_file() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let data = vec![7u8; 1 << 20]; // 1 MiB
        let path = write_file(dir.path(), "plain", &data);

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let exts = be.extents(&h).unwrap();

        assert!(!exts.is_empty(), "FIEMAP returned no extents");
        assert_eq!(exts[0].logical, 0);
        let covered: u64 = exts.iter().map(|e| e.len).sum();
        assert!(
            covered >= data.len() as u64,
            "extents cover {covered} bytes for a file of size {}",
            data.len()
        );
    }

    #[test]
    fn sparse_hole_is_not_reported_as_an_extent() {
        use std::io::Seek;

        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("sparse");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&[1u8; 4096]).unwrap();
        // A 1 MiB hole, then another data block.
        f.seek(std::io::SeekFrom::Start(4096 + (1 << 20))).unwrap();
        f.write_all(&[2u8; 4096]).unwrap();
        f.sync_all().unwrap();

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let exts = be.extents(&h).unwrap();

        let covered: u64 = exts.iter().map(|e| e.len).sum();
        assert!(
            exts.len() >= 2,
            "expected two data extents, got {}",
            exts.len()
        );
        assert!(
            exts.iter().any(|e| e.logical >= 4096 + (1 << 20)),
            "the second data extent was not found"
        );
        assert!(
            covered <= 16 * 4096,
            "the hole leaked into the extent map: {covered} bytes covered"
        );
    }

    #[test]
    fn file_id_and_size_match_metadata() {
        use std::os::linux::fs::MetadataExt;

        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = write_file(dir.path(), "meta", &[0u8; 8192]);
        let md = std::fs::metadata(&path).unwrap();

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let id = be.file_id(&h).unwrap();

        assert_eq!(id.dev, md.st_dev());
        assert_eq!(id.ino, md.st_ino());
        assert_eq!(be.size(&h).unwrap(), 8192);
    }

    #[test]
    fn read_at_returns_the_written_bytes() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let mut data = vec![0u8; 8192];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 256) as u8;
        }
        let path = write_file(dir.path(), "read", &data);

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let mut buf = vec![0u8; 4096];
        crate::core::fs::read_exact_at(&be, &h, &mut buf, 4096).unwrap();
        assert_eq!(buf, &data[4096..8192]);
    }

    /// The kernel rounds the last extent's `fe_length` up to the block size,
    /// so on a file whose size is not a multiple of the block size FIEMAP
    /// reports an extent reaching past EOF (btrfs: verified live — a
    /// 144 849 192-byte .deb came back as one extent of 144 850 944). A
    /// consumer that trusts `fe_length` and does `read_exact_at` over the
    /// extent then hits EOF on the final chunk — fsparse skipped every such
    /// file with "unexpected end of file". `extents()` caps at the size:
    /// the same EOF-honest contract the Windows backend documents for its
    /// retrieval-pointer walk (`os::retrieval_extents`).
    #[test]
    fn extents_are_capped_at_the_file_size() {
        // 4097 bytes: the last extent claims a full second block; only the
        // first byte of it is inside the file.
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = write_file(dir.path(), "tail", &[0xABu8; 4097]);

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let size = be.size(&h).unwrap();
        let exts = be.extents(&h).unwrap();

        assert!(!exts.is_empty(), "FIEMAP returned no extents");
        for e in &exts {
            assert!(
                e.logical + e.len <= size,
                "extent [{}, {}) reaches past the file size {size}",
                e.logical,
                e.logical + e.len
            );
        }
        let covered: u64 = exts.iter().map(|e| e.len).sum();
        assert_eq!(
            covered, size,
            "the capped extents must cover exactly the file"
        );
    }

    /// The cap must not eat real data on an aligned file: extents still
    /// cover the whole size, and the multi-extent case (a hole splitting
    /// the map) keeps its per-extent bounds.
    #[test]
    fn capping_keeps_aligned_files_whole() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = write_file(dir.path(), "aligned", &vec![7u8; 3 * 4096]);

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let size = be.size(&h).unwrap();
        let exts = be.extents(&h).unwrap();

        let covered: u64 = exts.iter().map(|e| e.len).sum();
        assert_eq!(covered, size, "an aligned file keeps its full coverage");
        for e in &exts {
            assert!(e.logical + e.len <= size);
        }
    }

    /// Allows skipping the dedup tests, but only explicitly, via an
    /// environment variable — not by asking `dedupe_one`. The previous gate
    /// called the very function these tests are supposed to check: any
    /// regression in `dedupe_one` (not in the fs) would make the gate
    /// return `false`, and all three tests would silently and greenly
    /// finish early, never noticing the breakage. The test filesystem here
    /// is btrfs with working unprivileged dedup, so by default the tests
    /// must run and fail for real if something is wrong.
    fn skip_if_dedup_not_allowed(test: &str) -> bool {
        if crate::testsupport::live_fs_skipped("FSDEDUP_ALLOW_NO_DEDUP", "btrfs") {
            eprintln!(
                "skip: {test} (FSDEDUP_ALLOW_NO_DEDUP is set; this filesystem is assumed to lack dedup support)"
            );
            true
        } else {
            false
        }
    }

    #[test]
    fn identical_files_are_deduped_and_content_survives() {
        if skip_if_dedup_not_allowed("identical_files_are_deduped_and_content_survives") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();

        let mut data = vec![0u8; 1 << 20];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let a = write_file(dir.path(), "a", &data);
        let b = write_file(dir.path(), "b", &data);

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();

        match be.dedup(&src, 0, &dst, 0, 1 << 20).unwrap() {
            DedupOutcome::Deduped(n) => assert!(n > 0, "the kernel shared 0 bytes"),
            other => panic!("expected Deduped, got {other:?}"),
        }

        // The main invariant: the data is unchanged.
        assert_eq!(std::fs::read(&a).unwrap(), data);
        assert_eq!(std::fs::read(&b).unwrap(), data);
    }

    #[test]
    fn different_content_reports_differs() {
        if skip_if_dedup_not_allowed("different_content_reports_differs") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();

        let a = write_file(dir.path(), "a", &vec![1u8; 1 << 20]);
        let b = write_file(dir.path(), "b", &vec![2u8; 1 << 20]);

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();

        match be.dedup(&src, 0, &dst, 0, 1 << 20).unwrap() {
            DedupOutcome::Differs => {}
            other => panic!("different content produced {other:?}"),
        }
        assert_eq!(std::fs::read(&a).unwrap(), vec![1u8; 1 << 20]);
        assert_eq!(std::fs::read(&b).unwrap(), vec![2u8; 1 << 20]);
    }

    #[test]
    fn dedup_makes_physical_addresses_converge() {
        if skip_if_dedup_not_allowed("dedup_makes_physical_addresses_converge") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();

        let mut data = vec![0u8; 1 << 20];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 241) as u8;
        }
        let a = write_file(dir.path(), "a", &data);
        let b = write_file(dir.path(), "b", &data);

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();
        match be.dedup(&src, 0, &dst, 0, 1 << 20).unwrap() {
            DedupOutcome::Deduped(_) => {}
            other => panic!("expected Deduped, got {other:?}"),
        }

        let ea = be.extents(&be.open_ro(&a).unwrap()).unwrap();
        let eb = be.extents(&be.open_ro(&b).unwrap()).unwrap();
        assert_eq!(
            ea[0].physical, eb[0].physical,
            "the extents did not converge physically"
        );
    }
}
