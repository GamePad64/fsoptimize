//! File identity stable across renames, plus the portable stat helpers the
//! walk and the tools build it from.

use std::fs::Metadata;
use std::io;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

impl FileId {
    /// Identity of one file, from its metadata: dev/ino on Unix. On Windows
    /// this is `Err(Unsupported)` — std's metadata carries neither the
    /// volume serial nor the file index (both sit behind the unstable
    /// `windows_by_handle` feature), and a fabricated identity is worse
    /// than none: the walk's hard-link guard collapses same-identity
    /// entries into one, so a fabricated `(0, 0)` would silently swallow
    /// every file after the first. Windows callers use [`FileId::from_walk`]
    /// or the backend's `file_id` (a real handle query).
    #[cfg_attr(windows, allow(unused_variables))] // the Windows arm answers before statting
    pub fn from_metadata(md: &Metadata) -> io::Result<FileId> {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt;
            Ok(FileId {
                dev: md.dev(),
                ino: md.ino(),
            })
        };
        #[cfg(windows)]
        let id = Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "std's Windows metadata carries no file identity; use \
             FileId::from_walk or the platform backend's file_id \
             (GetFileInformationByHandle, os-port task 3)",
        ));
        id
    }

    /// Identity of a filesystem path whose stat is already in hand — the
    /// walk's per-entry shape. Unix reads it straight from the stat (the
    /// `path` argument is unused there); Windows std metadata has nothing
    /// to read, so the platform layer opens a read handle and queries
    /// `GetFileInformationByHandle` (`fs::os::windows::file_id_from_path`).
    pub fn from_walk(md: &Metadata, path: &Path) -> io::Result<FileId> {
        #[cfg(unix)]
        {
            let _ = path;
            Self::from_metadata(md)
        }
        #[cfg(windows)]
        {
            let _ = md;
            crate::core::fs::os::windows::file_id_from_path(path)
        }
    }
}

/// Modification time in nanoseconds since the Unix epoch — the
/// incremental-skip key the walk and the tools' caches stat against.
/// Unix reads `st_mtime_nsec`; Windows converts `modified()` (pre-epoch
/// times clamp to 0, an unreachable past that always re-reads).
pub fn mtime_ns(md: &Metadata) -> i64 {
    #[cfg(unix)]
    let ns = {
        use std::os::unix::fs::MetadataExt;
        md.mtime_nsec()
    };
    #[cfg(windows)]
    let ns = {
        md.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i64)
    };
    ns
}
