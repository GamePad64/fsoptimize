//! Filesystem kind of a path: the backend route (spec section 3). No
//! catch-all: an unknown filesystem answers `None` from [`detect`], which
//! the orchestrator turns into the per-file `unsupported-fs` skip.
// Platform arms and Linux-only routes are kept pub as the module API surface;
// the Windows build does not construct them.
#![allow(dead_code)]

use std::io;
use std::path::Path;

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

/// The filesystems fscompress can rewrite. Every variant has a route;
/// there is no `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Btrfs,
    Zfs,
    Bcachefs,
    Ntfs,
    /// ReFS — Windows block cloning (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`,
    /// spec §3.3). Detected on Windows by the volume's fs name; the
    /// dedup axis routes it to `model::refs`, the compress axis has no
    /// route (a ReFS volume answers no compression mechanism).
    Refs,
    F2fs,
    /// APFS — the macOS decmpfs route (wave 2). Detected on macOS by
    /// `statfs(2)` `f_fstypename` (case-insensitive: the kernel returns
    /// lowercase "apfs" on macOS 27.2 — live-verified via the E2E run,
    /// where an exact-case "APFS" match would have classified every
    /// volume as unknown).
    Apfs,
}

impl Kind {
    /// Maps a `statfs(2)` `f_type` magic to a Kind; unknown magics answer
    /// `None`.
    #[cfg(target_os = "linux")]
    fn from_magic(magic: i64) -> Option<Self> {
        match magic {
            BTRFS_SUPER_MAGIC => Some(Self::Btrfs),
            ZFS_SUPER_MAGIC => Some(Self::Zfs),
            BCACHEFS_SUPER_MAGIC => Some(Self::Bcachefs),
            F2FS_SUPER_MAGIC => Some(Self::F2fs),
            NTFS3_MAGIC => Some(Self::Ntfs),
            _ => None,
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
            Self::Btrfs | Self::Zfs | Self::Bcachefs | Self::Refs => "no size delta available",
        }
    }
}

/// Detects the filesystem `path` lives on. One `cfg_select!`, one arm
/// per platform: Linux does one `statfs(2)` whose `f_type` magic routes
/// the file to its backend — bind mounts of several filesystems under one
/// path tree each get their own stat, so a path routes by the mount it
/// actually lives on, and unknown magics answer `Ok(None)` (the caller
/// skips them like every other unsupported filesystem; a failing stat —
/// missing path, EACCES — is an `Err` and a per-file skip). Windows
/// detects by name (spec §3): NTFS routes the compression ioctls, ReFS
/// routes only the dedup axis (`model::refs`); exFAT and FAT stay
/// `None` -> `unsupported-fs` (the per-volume capability probe runs
/// later, on the scratch file). macOS routes APFS via
/// the `f_fstypename` name check (spec §4.2): every other name answers
/// `Ok(None)`, which the orchestrator turns into the per-file
/// `unsupported-fs` skip.
pub fn detect(path: &Path) -> io::Result<Option<Kind>> {
    core::cfg_select! {
        target_os = "linux" => {
            #[cfg(target_os = "linux")]
            use rustix::fs::statfs;

            let fs = statfs(path)?;
            Ok(Kind::from_magic(fs.f_type as i64))
        }
        target_os = "windows" => {
            Ok(from_type_name(&crate::core::fs::os::windows::fs_type_name(path)?))
        }
        _ => {
            Ok(from_type_name(&crate::core::fs::os::macos::fs_type_name(path)?))
        }
    }
}

/// The name→Kind map for the name-reporting platforms, pure for tests:
/// APFS and NTFS are matched case-insensitively because both names are
/// the kernel's own string, not an API contract — Darwin reports
/// lowercase "apfs" (E2E-live-verified on macOS 27.2, where an
/// exact-case "APFS" match would have classified every real APFS volume
/// as unknown). Dead on a plain Linux build (both detect arms cfg'd out
/// there), so the gate keeps `cargo check` warning-clean.
#[cfg(any(
    not(any(target_os = "linux", target_os = "windows")),
    target_os = "windows",
    test
))]
fn from_type_name(name: &str) -> Option<Kind> {
    if name.eq_ignore_ascii_case("apfs") {
        Some(Kind::Apfs)
    } else if name.eq_ignore_ascii_case("ntfs") {
        Some(Kind::Ntfs)
    } else if name.eq_ignore_ascii_case("refs") {
        // The volume fs name on ReFS (the detect doc above says the name
        // answers its own kind now, not `None` — spec §3.3 wires the dedup
        // axis to `model::refs`).
        Some(Kind::Refs)
    } else {
        None
    }
}

// Live statfs tests: the magic table they pin is Linux's `f_type`; the
// name-map tests run everywhere.
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Directory for temporary files. Defaults to the current one (the
    /// repository lives on btrfs); overridden via an environment variable
    /// when the tests run on a machine whose cwd is not on btrfs.
    #[cfg(target_os = "linux")]
    fn test_dir() -> PathBuf {
        // The loop matrix first (a fresh real btrfs volume), then the
        // explicit env dir, then the host's own filesystem (the original
        // convention: the repo lives on btrfs on the dev machine).
        #[cfg(target_os = "linux")]
        {
            crate::testsupport::fs_dir("btrfs", 256, None, None)
                .or_else(|| std::env::var_os("FSCOMPRESS_TEST_DIR").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("."))
        }
        #[cfg(not(target_os = "linux"))]
        {
            std::env::var_os("FSCOMPRESS_TEST_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
        }
    }

    /// Allows skipping the btrfs-dependent tests, but only explicitly, via
    /// an environment variable — the same convention as fs-core's
    /// FSDEDUP_ALLOW_NO_DEDUP. The test filesystem here is btrfs, so by
    /// default the tests must run and fail for real if something is wrong.
    #[cfg(target_os = "linux")]
    fn skip_if_not_allowed(test: &str) -> bool {
        if crate::testsupport::live_fs_skipped("FSCOMPRESS_ALLOW_NO_BTRFS", "btrfs") {
            eprintln!(
                "skip: {test} (FSCOMPRESS_ALLOW_NO_BTRFS is set; this machine is assumed to lack btrfs)"
            );
            true
        } else {
            false
        }
    }

    // --- from_type_name: the name-reporting platforms' map ---

    #[test]
    fn apfs_matches_case_insensitively() {
        // The live finding: Darwin's f_fstypename returns lowercase.
        assert_eq!(from_type_name("apfs"), Some(Kind::Apfs));
        assert_eq!(from_type_name("APFS"), Some(Kind::Apfs));
        assert_eq!(from_type_name("Apfs"), Some(Kind::Apfs));
        assert_eq!(from_type_name("hfs"), None);
        assert_eq!(from_type_name("exfat"), None);
        assert_eq!(from_type_name(""), None);
    }

    #[test]
    fn ntfs_matches_case_insensitively() {
        assert_eq!(from_type_name("NTFS"), Some(Kind::Ntfs));
        assert_eq!(from_type_name("ntfs"), Some(Kind::Ntfs));
        // ReFS answers its own kind now (spec §3.3): the dedup axis
        // routes it, the compress axis has no route for it.
        assert_eq!(from_type_name("refs"), Some(Kind::Refs));
        assert_eq!(from_type_name("REFS"), Some(Kind::Refs));
        assert_eq!(from_type_name("fat32"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_tmp_detects_as_apfs() {
        let Some(dir) = std::env::var_os("FSCOMPRESS_MACOS_TEST_DIR").map(PathBuf::from) else {
            eprintln!("skip: live_tmp_detects_as_apfs (FSCOMPRESS_MACOS_TEST_DIR is not set)");
            return;
        };
        // The real statfs on the live APFS volume, through the real
        // detect: this is the check the exact-case bug slipped past.
        assert_eq!(
            detect(&dir).unwrap(),
            Some(Kind::Apfs),
            "f_fstypename must route to Apfs"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn magics_route_to_kinds() {
        assert_eq!(Kind::from_magic(0x9123_683E), Some(Kind::Btrfs));
        assert_eq!(Kind::from_magic(0x2FC1_2FC1), Some(Kind::Zfs));
        assert_eq!(Kind::from_magic(0xCA45_1A4E), Some(Kind::Bcachefs));
        // ext4's magic, and no magic at all: unknown, not Other.
        assert_eq!(Kind::from_magic(0xEF53), None);
        assert_eq!(Kind::from_magic(0), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn ntfs3_magic_maps_to_ntfs() {
        // Live-verified: stat -f on a mounted ntfs3 volume prints 0x7366746e
        // (ASCII "ntfs"). 0x5346544E is the old read-only ntfs driver.
        assert_eq!(Kind::from_magic(0x7366746e), Some(Kind::Ntfs));
        assert_eq!(Kind::from_magic(0x5346544e), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn f2fs_magic_maps_to_f2fs() {
        // uapi/linux/magic.h: F2FS_SUPER_MAGIC 0xF2F52010.
        assert_eq!(Kind::from_magic(0xF2F5_2010), Some(Kind::F2fs));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_tempdir_on_the_repo_is_btrfs() {
        if skip_if_not_allowed("a_tempdir_on_the_repo_is_btrfs") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Some(Kind::Btrfs));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn proc_paths_are_unknown() {
        // procfs is a filesystem, just not one of ours.
        assert_eq!(detect(Path::new("/proc")).unwrap(), None);
    }
}
