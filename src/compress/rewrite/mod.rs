//! The rewrite subsystem: temporaries under [`TEMP_PREFIX`] and the sweep
//! that reports and removes the ones an interrupted run left behind.
//! Tool-side mechanics (spec §2): the orchestrator sweeps at run start;
//! the f2fs and ntfs3 model backends in core call the Linux helpers
//! across the arrow for the shared temp-prefix convention.
//!
//! The Linux rewrite itself (clone, rewrite, atomic swap — spec section
//! 2.4) is an OS primitive: it lives in
//! `core::fs::os::linux::swap` (fix round 2 of Task 9 — generic Linux
//! VFS plumbing beside `swap_ffi`). Off Linux no compression backend
//! exists in v1 (os-port spec §1, §8), so every file reports the
//! `unsupported-fs` skip before any rewrite could be chosen.

use std::io;
use std::path::Path;

/// Every temporary this backend creates starts with this prefix; a later
/// run's [`sweep_leftovers`] reports and removes them. Owned by the OS
/// primitive (`core::fs::os::linux::swap::TEMP_PREFIX`); re-exported so
/// the macOS route (no `swap` there) and the sweep share the convention.
#[cfg(target_os = "linux")]
pub use crate::core::fs::os::linux::swap::TEMP_PREFIX;

/// The same prefix, restated for the non-Linux builds (the macOS route
/// uses it; the value is pinned by the Linux primitive's tests).
#[cfg(not(target_os = "linux"))]
pub const TEMP_PREFIX: &str = ".fscompress-tmp-";

/// Reports and removes the temporaries of interrupted runs under `dir`,
/// recursing into subdirectories (leftovers are siblings of their original
/// files, so they can sit anywhere in the tree). Returns how many were
/// removed; each removal is logged (they are complete files, so removal
/// loses nothing — the original or its rewritten replacement is under the
/// real name). A failing entry (one that vanished mid-sweep, a
/// prefix-named directory) is logged and skipped, never allowed to stop
/// the sweep.
pub fn sweep_leftovers(dir: &Path) -> io::Result<usize> {
    let mut removed = 0;
    sweep_inner(dir, &mut removed)?;
    Ok(removed)
}

fn sweep_inner(dir: &Path, removed: &mut usize) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "cannot read a sweep entry");
                continue;
            }
        };
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            // A subdirectory that cannot be read is logged and skipped —
            // like every other sweep failure, it never stops the sweep.
            if let Err(e) = sweep_inner(&entry.path(), removed) {
                tracing::warn!(
                    dir = %entry.path().display(),
                    error = %e,
                    "cannot sweep a subdirectory"
                );
            }
            continue;
        }
        let is_temp = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(TEMP_PREFIX));
        if !is_temp {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => {
                tracing::warn!(
                    leftover = %entry.path().display(),
                    "removed a temporary left by an interrupted run"
                );
                *removed += 1;
            }
            Err(e) => tracing::warn!(
                leftover = %entry.path().display(),
                error = %e,
                "cannot remove a leftover temporary"
            ),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Directory for temporary files. Defaults to the current one (the
    /// repository lives on btrfs); overridden via an environment variable
    /// for machines whose cwd is not on such a filesystem.
    fn test_dir() -> PathBuf {
        std::env::var_os("FSCOMPRESS_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    #[test]
    fn the_sweep_removes_only_its_own_prefix() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        std::fs::write(dir.path().join(".fscompress-tmp-999-7"), b"leftover").unwrap();
        std::fs::write(dir.path().join("real-file"), b"keep").unwrap();
        // Not our prefix: ".fscompress-tmp2-..." has no dash before the 2.
        std::fs::write(dir.path().join(".fscompress-tmp2-1"), b"keep too").unwrap();
        let removed = sweep_leftovers(dir.path()).unwrap();
        assert_eq!(removed, 1);
        assert!(!dir.path().join(".fscompress-tmp-999-7").exists());
        assert!(dir.path().join("real-file").exists());
        assert!(dir.path().join(".fscompress-tmp2-1").exists());
    }
}
