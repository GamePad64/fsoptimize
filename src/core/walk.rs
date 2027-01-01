use std::collections::HashSet;
use std::path::PathBuf;

use globset::{Glob, GlobSet, GlobSetBuilder};
use walkdir::WalkDir;

use crate::core::id::FileId;

/// A file selected for scanning.
#[derive(Debug, Clone)]
pub struct WalkEntry {
    pub path: PathBuf,
    pub id: FileId,
    pub size: u64,
    /// Modification time in nanoseconds — the incremental-skip key: a match
    /// against the hashfile row means the content is not re-read.
    pub mtime_ns: i64,
}

#[derive(Clone)]
pub struct WalkParams {
    pub excludes: GlobSet,
    pub one_file_system: bool,
    pub min_size: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WalkStats {
    pub too_small: u64,
    pub excluded: u64,
    pub not_regular: u64,
    pub hardlink_dups: u64,
    pub errors: u64,
}

pub fn build_globset(patterns: &[String]) -> Result<GlobSet, globset::Error> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        b.add(Glob::new(p)?);
    }
    b.build()
}

/// Streaming walk over the given roots: an `Iterator<Item = WalkEntry>` that
/// hands out files as they are discovered, with no intermediate vector.
///
/// Symlinks are not followed, directories are not returned, hard links
/// collapse into a single entry by `FileId` — the set of yielded entries and
/// the counters match the old `walk()` exactly. Statistics accumulate as the
/// walk proceeds and are available via [`WalkStream::stats`], including after
/// the iterator is drained.
pub struct WalkStream {
    /// Roots not yet started; each root's walker is created lazily, when the
    /// previous one is exhausted.
    roots: std::vec::IntoIter<PathBuf>,
    /// Walk over the current root.
    current: Option<walkdir::IntoIter>,
    params: WalkParams,
    /// Inodes already yielded in this walk: the hard-link duplicate guard.
    seen: HashSet<FileId>,
    stats: WalkStats,
}

impl WalkStream {
    pub fn new(roots: &[PathBuf], params: &WalkParams) -> WalkStream {
        WalkStream {
            roots: Vec::from(roots).into_iter(),
            current: None,
            params: params.clone(),
            seen: HashSet::new(),
            stats: WalkStats::default(),
        }
    }

    /// Filtering counters accumulated so far.
    pub fn stats(&self) -> &WalkStats {
        &self.stats
    }
}

impl Iterator for WalkStream {
    type Item = WalkEntry;

    fn next(&mut self) -> Option<WalkEntry> {
        loop {
            let entry = loop {
                match self.current.as_mut().and_then(|w| w.next()) {
                    Some(e) => break e,
                    None => {
                        let root = self.roots.next()?;
                        self.current = Some(
                            WalkDir::new(root)
                                .follow_links(false)
                                .same_file_system(self.params.one_file_system)
                                .into_iter(),
                        );
                    }
                }
            };

            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::debug!(error = %e, "walk error");
                    self.stats.errors += 1;
                    continue;
                }
            };

            let ft = entry.file_type();
            if ft.is_dir() {
                continue;
            }
            if !ft.is_file() {
                self.stats.not_regular += 1;
                continue;
            }
            if self.params.excludes.is_match(entry.path()) {
                self.stats.excluded += 1;
                continue;
            }

            // walkdir 3 returns its own opaque Metadata; our identity
            // helpers need std's (dev/ino/mtime_ns), so stat via the path.
            let md = match std::fs::metadata(entry.path()) {
                Ok(m) => m,
                Err(e) => {
                    tracing::debug!(path = %entry.path().display(), error = %e, "stat failed");
                    self.stats.errors += 1;
                    continue;
                }
            };
            if md.len() < self.params.min_size {
                self.stats.too_small += 1;
                continue;
            }

            let id = match FileId::from_walk(&md, entry.path()) {
                Ok(id) => id,
                Err(e) => {
                    tracing::debug!(path = %entry.path().display(), error = %e, "no file identity");
                    self.stats.errors += 1;
                    continue;
                }
            };
            if !self.seen.insert(id) {
                // A hard link to an already-counted inode: the data is the same.
                self.stats.hardlink_dups += 1;
                continue;
            }

            return Some(WalkEntry {
                path: entry.path().to_path_buf(),
                id,
                size: md.len(),
                mtime_ns: crate::core::id::mtime_ns(&md),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[cfg(target_os = "linux")]
    fn test_root() -> std::path::PathBuf {
        crate::testsupport::fs_dir("btrfs", 256, None, Some("FSDEDUP"))
            .or_else(|| {
                std::env::var("FSDEDUP_TEST_DIR")
                    .map(std::path::PathBuf::from)
                    .ok()
            })
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    }
    #[cfg(not(target_os = "linux"))]
    fn test_root() -> std::path::PathBuf {
        std::env::var("FSDEDUP_TEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
    }

    fn write(dir: &std::path::Path, name: &str, len: usize) -> std::path::PathBuf {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&vec![0u8; len]).unwrap();
        p
    }

    fn params(min_size: u64, excludes: &[&str]) -> WalkParams {
        let pats: Vec<String> = excludes.iter().map(|s| s.to_string()).collect();
        WalkParams {
            excludes: build_globset(&pats).unwrap(),
            one_file_system: false,
            min_size,
        }
    }

    // Reads st_mtime_nsec straight from the stat — unix semantics.
    #[cfg(unix)]
    #[test]
    fn stream_yields_every_file_exactly_once_with_mtime() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.bin", 8192);
        let mut st = WalkStream::new(&[dir.path().to_path_buf()], &params(0, &[]));
        let got: Vec<WalkEntry> = st.by_ref().collect();
        assert_eq!(got.len(), 1);
        let md = std::fs::metadata(&got[0].path).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(got[0].mtime_ns, md.mtime_nsec());
        assert_eq!(got[0].size, 8192);
        assert_eq!(st.stats().hardlink_dups, 0);
    }

    #[test]
    fn collects_regular_files_recursively() {
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        write(dir.path(), "a.bin", 8192);
        write(&dir.path().join("sub"), "b.bin", 8192);

        let got: Vec<WalkEntry> =
            WalkStream::new(&[dir.path().to_path_buf()], &params(0, &[])).collect();
        let mut names: Vec<String> = got
            .iter()
            .map(|c| c.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["a.bin", "b.bin"]);
    }

    #[test]
    fn files_below_min_size_are_skipped() {
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        write(dir.path(), "small.bin", 100);
        write(dir.path(), "big.bin", 100_000);

        let mut st = WalkStream::new(&[dir.path().to_path_buf()], &params(65536, &[]));
        let got: Vec<WalkEntry> = st.by_ref().collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path.file_name().unwrap(), "big.bin");
        assert_eq!(st.stats().too_small, 1);
    }

    #[test]
    fn excluded_globs_are_skipped() {
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        write(dir.path(), "keep.bin", 8192);
        write(dir.path(), "drop.tmp", 8192);

        let mut st = WalkStream::new(&[dir.path().to_path_buf()], &params(0, &["*.tmp"]));
        let got: Vec<WalkEntry> = st.by_ref().collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path.file_name().unwrap(), "keep.bin");
        assert_eq!(st.stats().excluded, 1);
    }

    // std's symlink creation is unix-only (Windows needs the unstable
    // symlink_permutation); the walk behavior it pins is the family's
    // unix contract.
    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed_and_not_collected() {
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        let target = write(dir.path(), "real.bin", 8192);
        std::os::unix::fs::symlink(&target, dir.path().join("link.bin")).unwrap();

        let mut st = WalkStream::new(&[dir.path().to_path_buf()], &params(0, &[]));
        let got: Vec<WalkEntry> = st.by_ref().collect();
        assert_eq!(got.len(), 1, "a symlink must not yield a second candidate");
        assert_eq!(got[0].path.file_name().unwrap(), "real.bin");
        assert_eq!(st.stats().not_regular, 1);
    }

    #[test]
    fn hardlinks_are_collected_once() {
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        let target = write(dir.path(), "orig.bin", 8192);
        std::fs::hard_link(&target, dir.path().join("same.bin")).unwrap();

        let mut st = WalkStream::new(&[dir.path().to_path_buf()], &params(0, &[]));
        let got: Vec<WalkEntry> = st.by_ref().collect();
        assert_eq!(
            got.len(),
            1,
            "a hard link is the same inode, not a second file"
        );
        assert_eq!(st.stats().hardlink_dups, 1);
    }

    // Compares against st_dev/st_ino from the stat — unix semantics.
    #[cfg(unix)]
    #[test]
    fn each_entry_carries_its_id_and_size() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir_in(test_root()).unwrap();
        let p = write(dir.path(), "x.bin", 12345);
        let md = std::fs::metadata(&p).unwrap();

        let got: Vec<WalkEntry> =
            WalkStream::new(&[dir.path().to_path_buf()], &params(0, &[])).collect();
        assert_eq!(got[0].id.dev, md.dev());
        assert_eq!(got[0].id.ino, md.ino());
        assert_eq!(got[0].size, 12345);
    }

    #[test]
    fn empty_globset_excludes_nothing() {
        let set = build_globset(&[]).unwrap();
        assert!(!set.is_match("/anything/at/all.bin"));
    }
}
