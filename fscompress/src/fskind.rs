//! Filesystem kind of a path: the backend route (spec section 3).

use std::io::{self, BufRead};
use std::path::Path;

use rustix::fs::{statx, AtFlags, StatxFlags};

/// The filesystems fscompress can rewrite, and the catch-all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Btrfs,
    Zfs,
    Bcachefs,
    Other,
}

impl Kind {
    /// Maps the fstype string of `/proc/self/mountinfo` to a Kind.
    /// "zfs_member" is blkid's name for the on-disk member format; it shows
    /// up as an fstype string on some setups and means the same filesystem.
    fn from_fstype(fstype: &str) -> Self {
        match fstype {
            "btrfs" => Self::Btrfs,
            "zfs" | "zfs_member" => Self::Zfs,
            "bcachefs" => Self::Bcachefs,
            _ => Self::Other,
        }
    }
}

/// Detects the filesystem `path` lives on. rustix wraps neither `statfs(2)`
/// nor a statx fstype field (the kernel's statx has none), so the type
/// travels through `/proc/self/mountinfo`, keyed by the mount id statx
/// reports in `stx_mnt_id` (Linux 5.8+). One mount can hold several
/// filesystems via bind mounts, and each of those mounts has its own id, so
/// a path routes by the mount it actually lives on. A mount our mountinfo
/// does not list (a different mount namespace) routes as [`Kind::Other`] —
/// the caller skips it with the other unsupported filesystems.
pub fn detect(path: &Path) -> io::Result<Kind> {
    let st = statx(rustix::fs::CWD, path, AtFlags::empty(), StatxFlags::MNT_ID)?;
    // stx_mask comes back as the raw bits, not the bitflags type.
    if st.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::Error::other(
            "kernel did not report stx_mnt_id (Linux 5.8+ required)",
        ));
    }
    Ok(fstype_of_mount(st.stx_mnt_id)?.map_or(Kind::Other, |fs| Kind::from_fstype(&fs)))
}

/// The fstype string of the given mount id, or `None` if no mount with this
/// id is visible to this process.
fn fstype_of_mount(mnt_id: u64) -> io::Result<Option<String>> {
    let f = std::fs::File::open("/proc/self/mountinfo")?;
    for line in std::io::BufReader::new(f).lines() {
        let line = line?;
        // `36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,...`
        // Field values never contain raw spaces (the kernel escapes them as
        // \040), so " - " separates the mount fields from the fs fields.
        let Some((head, tail)) = line.split_once(" - ") else {
            continue;
        };
        let Some(id) = head.split_whitespace().next() else {
            continue;
        };
        if id.parse::<u64>() == Ok(mnt_id) {
            return Ok(tail.split_whitespace().next().map(str::to_owned));
        }
    }
    Ok(None)
}

#[cfg(test)]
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

    #[test]
    fn fstype_strings_route_to_kinds() {
        assert_eq!(Kind::from_fstype("btrfs"), Kind::Btrfs);
        assert_eq!(Kind::from_fstype("zfs"), Kind::Zfs);
        assert_eq!(Kind::from_fstype("zfs_member"), Kind::Zfs);
        assert_eq!(Kind::from_fstype("bcachefs"), Kind::Bcachefs);
        assert_eq!(Kind::from_fstype("ext4"), Kind::Other);
        assert_eq!(Kind::from_fstype(""), Kind::Other);
    }

    #[test]
    fn a_tempdir_on_the_repo_is_btrfs() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Kind::Btrfs);
    }

    #[test]
    fn proc_paths_are_other() {
        // procfs is a filesystem, just not one of ours.
        assert_eq!(detect(Path::new("/proc")).unwrap(), Kind::Other);
    }

    #[test]
    fn mountinfo_lookup_finds_the_root_fstype() {
        // The id of the mount "/" comes from statx itself; the lookup must
        // answer the same filesystem `detect` routed the tempdir to.
        let st = statx(
            rustix::fs::CWD,
            test_dir(),
            AtFlags::empty(),
            StatxFlags::MNT_ID,
        )
        .unwrap();
        let fstype = fstype_of_mount(st.stx_mnt_id).unwrap();
        assert_eq!(fstype.as_deref(), Some("btrfs"));
    }
}
