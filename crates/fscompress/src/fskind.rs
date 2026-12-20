//! Filesystem kind of a path: the backend route (spec section 3).

use std::io;
use std::path::Path;

#[cfg(target_os = "linux")]
use rustix::fs::statfs;

/// `statfs(2)` `f_type` magics: btrfs, bcachefs and f2fs from
/// `include/uapi/linux/magic.h`, ZFS from OpenZFS's `include/sys/fs/zfs.h`
/// (the module is out of tree, so its magic is not in the UAPI headers).
#[cfg(target_os = "linux")]
const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
#[cfg(target_os = "linux")]
const ZFS_SUPER_MAGIC: i64 = 0x2FC1_2FC1;
#[cfg(target_os = "linux")]
const BCACHEFS_SUPER_MAGIC: i64 = 0xCA45_1A4E;
/// uapi/linux/magic.h: `#define F2FS_SUPER_MAGIC 0xF2F52010`.
#[cfg(target_os = "linux")]
const F2FS_SUPER_MAGIC: i64 = 0xF2F5_2010;
/// Live-verified: `stat -f` on a mounted ntfs3 volume prints 0x7366746e
/// (ASCII "ntfs"). 0x5346544E is the OLD read-only ntfs driver — do not
/// use it.
#[cfg(target_os = "linux")]
const NTFS3_MAGIC: i64 = 0x7366746e;

/// The filesystems fscompress can rewrite, and the catch-all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Btrfs,
    Zfs,
    Bcachefs,
    Ntfs,
    F2fs,
    /// APFS — the macOS decmpfs route (wave 2). Detected on macOS by
    /// `statfs(2)` `f_fstypename == "APFS"`.
    Apfs,
    Other,
}

impl Kind {
    /// Maps a `statfs(2)` `f_type` magic to a Kind.
    #[cfg(target_os = "linux")]
    fn from_magic(magic: i64) -> Self {
        match magic {
            BTRFS_SUPER_MAGIC => Self::Btrfs,
            ZFS_SUPER_MAGIC => Self::Zfs,
            BCACHEFS_SUPER_MAGIC => Self::Bcachefs,
            F2FS_SUPER_MAGIC => Self::F2fs,
            NTFS3_MAGIC => Self::Ntfs,
            _ => Self::Other,
        }
    }

    /// The no-delta class's phrasing for a filesystem whose rewritten
    /// files do not show an allocation delta: ntfs3's `st_blocks` gotcha
    /// (spec §2 fact 4) and f2fs's held clusters (spec §5a). Only called
    /// for a `delta_known: false` outcome; the backend that answers
    /// false owns the phrasing, so this stays a per-kind constant.
    pub fn no_delta_reason(self) -> &'static str {
        match self {
            Self::Ntfs => "no size delta available on ntfs3",
            Self::F2fs => "blocks held; space visible after F2FS_IOC_RELEASE_COMPRESS_BLOCKS",
            Self::Apfs => "no size delta available on APFS",
            _ => "no size delta available",
        }
    }
}

/// Detects the filesystem `path` lives on: one `statfs(2)`, whose `f_type`
/// magic routes the file to its backend. Bind mounts of several filesystems
/// under one path tree each get their own stat, so a path routes by the
/// mount it actually lives on. Unknown magics are [`Kind::Other`] — the
/// caller skips them like every other unsupported filesystem; a failing
/// stat (missing path, EACCES) is an `Err` and a per-file skip for the
/// orchestrator.
#[cfg(target_os = "linux")]
pub fn detect(path: &Path) -> io::Result<Kind> {
    let fs = statfs(path)?;
    Ok(Kind::from_magic(fs.f_type as i64))
}

/// Off Linux, macOS routes APFS (the `f_fstypename` name check, spec
/// §4.2): every other name answers [`Kind::Other`], which the orchestrator
/// turns into the per-file `unsupported-fs` skip. Windows
/// detects NTFS by name (spec §3); ReFS, exFAT and FAT answer their own
/// names and stay [`Kind::Other`] -> `unsupported-fs`.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn detect(path: &Path) -> io::Result<Kind> {
    match fs_core::fs::os::macos::fs_type_name(path)?.as_str() {
        "APFS" => Ok(Kind::Apfs),
        _ => Ok(Kind::Other),
    }
}
#[cfg(target_os = "windows")]
pub fn detect(path: &Path) -> io::Result<Kind> {
    // Empirical name check first; the per-volume capability probe runs
    // later, on the scratch file (Task 4). "NTFS" only: ReFS, exFAT, FAT
    // answer their own names and stay Other -> unsupported-fs.
    match fs_core::fs::os::windows::fs_type_name(path)?.as_str() {
        "NTFS" => Ok(Kind::Ntfs),
        _ => Ok(Kind::Other),
    }
}

// Live statfs tests: the magic table they pin is Linux's `f_type`.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Directory for temporary files. Defaults to the current one (the
    /// repository lives on btrfs); overridden via an environment variable
    /// when the tests run on a machine whose cwd is not on btrfs.
    fn test_dir() -> PathBuf {
        std::env::var_os("FSCOMPRESS_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Allows skipping the btrfs-dependent tests, but only explicitly, via
    /// an environment variable — the same convention as fs-core's
    /// FSDEDUP_ALLOW_NO_DEDUP. The test filesystem here is btrfs, so by
    /// default the tests must run and fail for real if something is wrong.
    fn skip_if_not_allowed(test: &str) -> bool {
        if std::env::var_os("FSCOMPRESS_ALLOW_NO_BTRFS").is_some() {
            eprintln!(
                "skip: {test} (FSCOMPRESS_ALLOW_NO_BTRFS is set; this machine is assumed to lack btrfs)"
            );
            true
        } else {
            false
        }
    }

    #[test]
    fn magics_route_to_kinds() {
        assert_eq!(Kind::from_magic(0x9123_683E), Kind::Btrfs);
        assert_eq!(Kind::from_magic(0x2FC1_2FC1), Kind::Zfs);
        assert_eq!(Kind::from_magic(0xCA45_1A4E), Kind::Bcachefs);
        // ext4's magic, and no magic at all.
        assert_eq!(Kind::from_magic(0xEF53), Kind::Other);
        assert_eq!(Kind::from_magic(0), Kind::Other);
    }

    #[test]
    fn ntfs3_magic_maps_to_ntfs() {
        // Live-verified: stat -f on a mounted ntfs3 volume prints 0x7366746e
        // (ASCII "ntfs"). 0x5346544E is the old read-only ntfs driver.
        assert_eq!(Kind::from_magic(0x7366746e), Kind::Ntfs);
        assert_eq!(Kind::from_magic(0x5346544e), Kind::Other);
    }

    #[test]
    fn f2fs_magic_maps_to_f2fs() {
        // uapi/linux/magic.h: F2FS_SUPER_MAGIC 0xF2F52010.
        assert_eq!(Kind::from_magic(0xF2F5_2010), Kind::F2fs);
    }

    #[test]
    fn a_tempdir_on_the_repo_is_btrfs() {
        if skip_if_not_allowed("a_tempdir_on_the_repo_is_btrfs") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Kind::Btrfs);
    }

    #[test]
    fn proc_paths_are_other() {
        // procfs is a filesystem, just not one of ours.
        assert_eq!(detect(Path::new("/proc")).unwrap(), Kind::Other);
    }
}
