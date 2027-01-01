//! Probes filesystem capabilities empirically rather than by the fs type.
//!
//! The verdict always comes from one real share attempt on a scratch file —
//! FIDEDUPERANGE on Linux, FSCTL_DUPLICATE_EXTENTS_TO_FILE on Windows
//! (os-port task 4). No filesystem allowlist: the measurement decides,
//! exactly as the fsparse punch probe does.

use std::io;
use std::path::Path;

#[cfg(target_os = "linux")]
use std::os::unix::fs::FileExt;

use crate::core::fs::Capabilities;

/// Probes filesystem capabilities empirically rather than by the fs type.
///
/// Creates an unnamed temporary file in `dir`, writes two identical blocks,
/// and tries to share them with each other. This settles, in one stroke,
/// whether the fs supports block sharing (FIDEDUPERANGE / ReFS block
/// cloning), whether our privileges suffice, and whether the kernel is too
/// old — with no assumptions and no filesystem list in the code.
pub fn probe(dir: &Path) -> io::Result<Capabilities> {
    #[cfg(target_os = "linux")]
    {
        probe_linux(dir)
    }
    #[cfg(target_os = "windows")]
    {
        probe_windows(dir)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = dir;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the capability probe is not implemented on this platform yet; \
             it lands with the platform backend (os-port)",
        ))
    }
}

#[cfg(target_os = "linux")]
fn probe_linux(dir: &Path) -> io::Result<Capabilities> {
    use crate::core::fs::os::linux::ffi;

    let block_size = ffi::fs_block_size(dir)?;
    // A 0 in `stx_blksize` would divide by zero in downstream alignment
    // arithmetic, and a non-power-of-two value would misalign the very probe
    // request below (and everything built on `block_size` afterwards), so
    // reject both right away instead of letting a bogus statx answer travel
    // further.
    if block_size == 0 || !block_size.is_power_of_two() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("filesystem reported an unusable block size: {block_size}"),
        ));
    }
    let bs = (block_size.max(4096)) as usize;

    // The file is unnamed: tempfile_in removes the directory entry right
    // away, so nothing is left behind after the function returns, even on
    // a panic.
    let file = tempfile::tempfile_in(dir)?;

    let mut data = vec![0u8; bs];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    file.write_all_at(&data, 0)?;
    file.write_all_at(&data, bs as u64)?;
    file.sync_all()?;

    let dedup = match ffi::dedupe_one(&file, 0, bs as u64, &file, bs as u64) {
        Ok((ffi::FILE_DEDUPE_RANGE_SAME, n)) => n > 0,
        Ok(_) => false,
        // Only "this ioctl is not available here" counts as missing support.
        // EINVAL is malformed args (a bogus block size, a short write,
        // overlapping ranges within one file, a non-regular file), that is,
        // a probe bug, not a filesystem property. Swallowing it into
        // `dedup: false` would quietly turn the whole tool into a no-op on
        // a healthy fs — we deliberately do not add it back here.
        Err(e)
            if matches!(
                ffi::errno_of(&e),
                Some(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOTTY)
            ) =>
        {
            false
        }
        Err(e) => return Err(e),
    };

    Ok(Capabilities { dedup, block_size })
}

/// Windows: one real `FSCTL_DUPLICATE_EXTENTS_TO_FILE` attempt between two
/// blocks of a scratch file. The regions `[0, bs)` and `[bs, 2bs)` share a
/// file without overlapping — legal per the Block Cloning restrictions —
/// so a ReFS volume answers success and NTFS (or anything else without
/// block cloning) answers the unsupported class. `bs` is the volume
/// cluster size (`fs_block_size`), which on ReFS *is* the clone
/// granularity; the probe request is aligned to it by construction.
#[cfg(target_os = "windows")]
fn probe_windows(dir: &Path) -> io::Result<Capabilities> {
    use crate::core::fs::os::windows as win;
    use std::os::windows::fs::FileExt;

    let block_size = win::fs_block_size(dir)?;
    // Same refusal as the Linux arm: a bogus cluster size would misalign
    // the probe request and everything built on `block_size` afterwards.
    if block_size == 0 || !block_size.is_power_of_two() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("filesystem reported an unusable block size: {block_size}"),
        ));
    }
    let bs = (block_size.max(4096)) as usize;

    // Unnamed, so nothing is left behind even on a panic.
    let file = tempfile::tempfile_in(dir)?;

    let mut data = vec![0u8; bs];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    file.seek_write(&data, 0)?;
    file.seek_write(&data, bs as u64)?;
    file.sync_all()?;

    let dedup = match win::duplicate_extents(&file, 0, &file, bs as u64, bs as u64) {
        Ok(()) => true,
        // Only "block cloning is not available here" counts as missing
        // support — the same discipline as the Linux arm's OPNOTSUPP.
        // The volume's own flag word goes to the log with the verdict:
        // a false FILE_SUPPORTS_BLOCK_REFCOUNTING confirms NTFS-shaped
        // refusals, a true one next to a refusal is worth reading twice.
        Err(e) if crate::core::fs::os::win32_unsupported_volume_error(&e) => {
            tracing::warn!(
                block_refcounting = ?win::volume_block_refcounting(&file).ok(),
                "block clone refused by the volume; marking dedup unsupported"
            );
            false
        }
        Err(e) => return Err(e),
    };

    Ok(Capabilities { dedup, block_size })
}

// Live-FIDEDUPERANGE tests: the empirical probe they exercise exists on
// Linux only (off-Linux targets answer Err(Unsupported) by design, which
// is exactly what `expect` here must not swallow).
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_dedup_support_and_block_size() {
        let dir = crate::testsupport::fs_dir("btrfs", 256, None, Some("FSDEDUP"))
            .or_else(|| {
                std::env::var("FSDEDUP_TEST_DIR")
                    .map(std::path::PathBuf::from)
                    .ok()
            })
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let caps = probe(&dir).expect("the probe must not return an error");

        assert!(caps.block_size > 0);
        assert!(
            caps.block_size.is_power_of_two(),
            "block_size {} is not a power of two",
            caps.block_size
        );
        // On btrfs/XFS/bcachefs dedup must be available unprivileged.
        // On other filesystems the test merely records that the probe ran
        // without panicking.
        eprintln!("dedup supported: {}", caps.dedup);
    }

    #[test]
    fn probe_does_not_leave_files_behind() {
        let base = crate::testsupport::fs_dir("btrfs", 256, None, Some("FSDEDUP"))
            .or_else(|| {
                std::env::var("FSDEDUP_TEST_DIR")
                    .map(std::path::PathBuf::from)
                    .ok()
            })
            .unwrap_or_else(|| ".".into());
        let dir = tempfile::tempdir_in(base).unwrap();
        let _ = probe(dir.path()).unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "the probe left debris behind: {left:?}");
    }
}
