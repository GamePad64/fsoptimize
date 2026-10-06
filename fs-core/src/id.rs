//! File identity stable across renames, plus the portable stat helpers the
//! walk and the tools build it from.

use std::fs::Metadata;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

impl FileId {
    /// Identity of one file, from its metadata: dev/ino on Unix. On Windows
    /// this is `Err(Unsupported)` until the platform backend lands — std
    /// keeps the volume serial and file index behind an unstable feature,
    /// and a fabricated identity is worse than none (see below).
    ///
    /// A platform that cannot name a file's identity is an
    /// `Err(Unsupported)`, never a shared identity: the walk's hard-link
    /// guard collapses same-identity entries into one, so a fabricated
    /// `(0, 0)` would silently swallow every file after the first.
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
            "Windows file identity is not available yet: std offers the volume serial \
             number and file index only behind the unstable `windows_by_handle`, so the \
             real GetFileInformationByHandle answer lands with the platform backend \
             (os-port task 4)",
        ));
        id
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
