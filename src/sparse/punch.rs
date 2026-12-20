//! The punch primitive: turn a byte range of an existing file into a hole
//! without changing content or size (spec §2.4).
//!
//! Linux punches with one `fallocate(FALLOC_FL_PUNCH_HOLE | KEEP_SIZE)`
//! call; macOS with one `fcntl(F_PUNCHHOLE)` on an `fpunchhole_t` (os-port
//! task 2) — same shape, same one-call contract (spec §3.1). Windows
//! (task 3) is the same one-call contract at this layer: mark sparse
//! (`FSCTL_SET_SPARSE`), then deallocate (`FSCTL_SET_ZERO_DATA`) — the
//! two-step order the spec §3.2 documents, kept visible here rather than
//! folded into the backend. Filesystems without punch support answer the
//! unsupported class, which the empirical probe reads as "punch is not
//! available here" and every file reports the unsupported skip: loud,
//! never a fake success.

use std::io;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsFd;
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;

/// Punches a hole in `[offset, offset + len)` of `file`.
///
/// One atomic metadata call, no temp-file dance (spec §2.4): the range
/// reads back as zeros and the filesystem frees its blocks, while the
/// file's size and every byte outside the range stay as they were. The
/// callers own two invariants from the design (spec §2.2): the range is
/// block-aligned, and only all-zero runs are ever punched.
#[cfg(target_os = "linux")]
pub fn punch_range<F: AsFd>(file: &F, offset: u64, len: u64) -> io::Result<()> {
    use rustix::fs::{fallocate, FallocateFlags};

    fallocate(
        file,
        FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
        offset,
        len,
    )
    .map_err(io::Error::from)
}

// The macOS flags are not in the vendored libc (`fpunchhole_t` is);
// values from the macOS SDK's <sys/fcntl.h> as documented by fcntl(2)
// ("F_PUNCHHOLE ... fp_flags: FP_PUNCHHOLE — deallocate the range;
// FP_KEEP_SIZE — do not truncate when the hole reaches EOF"). Without
// FP_PUNCHHOLE the call is a no-op probe of the filesystem; we always
// punch for real.
#[cfg(target_os = "macos")]
const FP_PUNCHHOLE: libc::c_uint = 0x01;
#[cfg(target_os = "macos")]
const FP_KEEP_SIZE: libc::c_uint = 0x02;

/// macOS: one `fcntl(fd, F_PUNCHHOLE, &fpunchhole_t)` — the F_PUNCHHOLE
/// | FP_KEEP_SIZE pair's answer to Linux's punch-hole fallocate (spec
/// §3.1). APFS and HFS+ service it; filesystems without punch support
/// answer `EOPNOTSUPP`, which std decodes to `ErrorKind::Unsupported` —
/// exactly what the probe classifies as "no punch here".
#[cfg(target_os = "macos")]
pub fn punch_range<F: AsFd>(file: &F, offset: u64, len: u64) -> io::Result<()> {
    let fp = libc::fpunchhole_t {
        fp_flags: FP_PUNCHHOLE | FP_KEEP_SIZE,
        reserved: 0,
        fp_offset: offset as libc::off_t,
        fp_length: len as libc::off_t,
    };
    let r = unsafe { libc::fcntl(file.as_fd().as_raw_fd(), libc::F_PUNCHHOLE, &fp) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Windows (os-port task 3): mark sparse, then deallocate — spec §3.2's
/// documented order. `FSCTL_SET_SPARSE` rides along with every call: it is
/// an idempotent metadata flip (no I/O), the punch calls are already
/// batched per file, and the plan's "once per file" mark is not worth a
/// once-per-handle cache — Windows recycles HANDLE values, so a cached
/// "already sparse" could skip the mark for a *different* file, and
/// `FSCTL_SET_ZERO_DATA` on a non-sparse file writes and allocates real
/// zeros (see the backend's module notes): the one failure mode that
/// turns a punch into a lie about released bytes. A concrete `&File`, not
/// the Unix arm's generic `AsFd`: the fs-core primitives are handle-based
/// and `File` is all the pipeline ever holds.
#[cfg(target_os = "windows")]
pub fn punch_range(file: &std::fs::File, offset: u64, len: u64) -> io::Result<()> {
    use crate::core::fs::os::windows;

    windows::set_sparse(file)?;
    windows::zero_data(file, offset, len)
}

/// Any other target: a loud refusal, never a fake punch.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn punch_range<F>(_file: &F, _offset: u64, _len: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "hole punching is not implemented on this platform",
    ))
}

// Live-fallocate tests: they exist to prove a real punch on a real
// filesystem, which only exists on Linux today.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::linux::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    const MIB: u64 = 1 << 20;

    /// Directory for live filesystem tests. Defaults to the current one
    /// (the repository lives on btrfs); overridden via an environment
    /// variable when the tests run where the cwd is not on a punch-capable
    /// filesystem.
    fn test_dir() -> PathBuf {
        std::env::var("FSPARSE_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    }

    /// Allows skipping the live punch tests, but only explicitly, via an
    /// environment variable — not by asking the probe. A gate that called
    /// the very code these tests are supposed to check would green-skip
    /// them all on any regression in that code (fsdedup's
    /// `FSDEDUP_ALLOW_NO_DEDUP` rationale, spec §6 / KNOWN-ISSUES).
    fn skip_if_punch_not_allowed(test: &str) -> bool {
        if std::env::var_os("FSPARSE_ALLOW_NO_PUNCH").is_some() {
            eprintln!(
                "skip: {test} (FSPARSE_ALLOW_NO_PUNCH is set; this \
                 filesystem is assumed to lack punch support)"
            );
            true
        } else {
            false
        }
    }

    /// head block + 1 MiB of zeros + tail block: the head and tail make
    /// both "content unchanged" and "blocks released" observable at the
    /// edges of the punched middle.
    fn three_part_file(dir: &Path) -> (PathBuf, Vec<u8>) {
        let mut data = vec![0u8; 3 * MIB as usize];
        data[..4096].fill(b'A');
        let tail = data.len() - 4096;
        data[tail..].fill(b'B');
        let path = dir.join("punched");
        let mut f = File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
        (path, data)
    }

    /// PUNCH_HOLE needs a writable descriptor.
    fn open_rw(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    /// What `du` reports: `st_blocks` (in 512-byte units) times 512.
    fn allocated_bytes(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().st_blocks() as u64 * 512
    }

    #[test]
    fn punch_releases_blocks_and_keeps_content_and_size() {
        if skip_if_punch_not_allowed("punch_releases_blocks_and_keeps_content_and_size") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = three_part_file(dir.path());

        let before = allocated_bytes(&path);
        let f = open_rw(&path);
        punch_range(&f, MIB, MIB).expect("a real punch on a punch-capable fs");
        f.sync_all().unwrap();
        drop(f);

        let after = allocated_bytes(&path);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            data.len() as u64,
            "punch must not change the file size"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            data,
            "punch must not change the content"
        );
        assert!(
            before >= 2 * MIB,
            "fixture was not fully allocated: {before}"
        );
        assert!(
            after < before,
            "du must see the blocks go: {before} -> {after}"
        );
        assert!(
            before - after >= MIB - 64 * 1024,
            "the punched range must give up its blocks: {before} -> {after}"
        );
    }

    #[test]
    fn punching_a_whole_zero_file_releases_all_of_it() {
        if skip_if_punch_not_allowed("punching_a_whole_zero_file_releases_all_of_it") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("all-zero");
        let data = vec![0u8; MIB as usize];
        let mut f = File::create(&path).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
        drop(f);
        let before = allocated_bytes(&path);

        let f = open_rw(&path);
        punch_range(&f, 0, MIB).expect("a real punch at offset 0");
        f.sync_all().unwrap();
        drop(f);

        assert!(before >= 512 * 1024, "fixture not allocated: {before}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MIB);
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert!(
            allocated_bytes(&path) <= 64 * 1024,
            "an all-zero file must be nearly empty after the punch: {before} -> {}",
            allocated_bytes(&path)
        );
    }

    #[test]
    fn second_punch_of_the_same_range_is_a_no_op() {
        if skip_if_punch_not_allowed("second_punch_of_the_same_range_is_a_no_op") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let (path, data) = three_part_file(dir.path());
        let f = open_rw(&path);

        punch_range(&f, MIB, MIB).unwrap();
        f.sync_all().unwrap();
        let once = allocated_bytes(&path);

        punch_range(&f, MIB, MIB).expect("repunching a hole must not fail");
        f.sync_all().unwrap();

        assert_eq!(
            allocated_bytes(&path),
            once,
            "the second punch must free nothing new"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), data.len() as u64);
    }
}
