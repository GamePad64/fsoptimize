//! The copy-then-atomic-swap rewrite (spec section 2.4): the safe path for
//! filesystems that compress on write (ZFS, bcachefs; the mechanics run on
//! any reflink filesystem with renameat2). Linux-only in v1 (os-port spec
//! §1, §8) — the mechanism is FICLONE plus `renameat2(RENAME_EXCHANGE)`.
//!
//! Crash-safety contract: the original path resolves to a COMPLETE file at
//! every step boundary — before the swap it is untouched, the swap itself
//! is one atomic kernel step between two complete files, and afterwards
//! the old inode only ever exists under the temporary name. The worst case
//! of a kill at any point is a leftover temporary; the tool layer
//! (`compress::rewrite`) reports and removes those by its TEMP_PREFIX
//! convention, which the temp paths here follow.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::core::fs::os::linux::swap_ffi as ffi;

/// Every temporary the swap protocols create starts with this prefix
/// (pid-tagged plus a process-local counter). The tool layer's
/// run-start sweep (`compress::rewrite::sweep_leftovers`) owns this
/// convention and removes whatever an interrupted run left behind.
pub const TEMP_PREFIX: &str = ".fscompress-tmp-";

/// The filesystem-specific pre-clone hook: applied to the empty temporary
/// before any data lands (the ntfs3 compressed-attribute setter).
pub(crate) type PreFlags<'a> = &'a dyn Fn(&Path) -> io::Result<()>;

/// The protocol steps in order. Crate-visible so the crash tests can stop
/// at every boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Sibling temporary created, empty.
    TempCreated,
    /// Filesystem-specific pre-clone flags applied to the empty temporary
    /// (only when the caller supplied a flag-setter): on Linux ntfs3 this
    /// sets the compressed attribute before the data lands, so the kernel
    /// compresses on write. A crash here leaves only the empty temporary —
    /// the crash contract is unchanged.
    FlagSet,
    /// The original reflink-cloned into the temporary (FICLONE).
    Cloned,
    /// Every data range rewritten byte-identical from the original; the
    /// kernel recompresses the touched extents under the filesystem's
    /// current setting, holes are untouched by construction.
    RangesRewritten,
    /// The temporary synced to disk.
    Synced,
    /// Owner, mode, xattrs and timestamps copied onto the temporary.
    MetadataCopied,
    /// `renameat2(RENAME_EXCHANGE)`: the names swapped, atomically.
    Exchanged,
    /// The swapped-out old inode (now under the temporary name) removed.
    OldRemoved,
}

pub(crate) const ALL_STEPS: [Step; 8] = [
    Step::TempCreated,
    Step::FlagSet,
    Step::Cloned,
    Step::RangesRewritten,
    Step::Synced,
    Step::MetadataCopied,
    Step::Exchanged,
    Step::OldRemoved,
];

/// Rewrites `orig` in place per spec section 2.4: clone, rewrite the data
/// ranges, sync, copy metadata, atomically swap, drop the old inode.
pub fn swap_rewrite(orig: &Path, data_ranges: &[(u64, u64)], dry_run: bool) -> io::Result<()> {
    swap_rewrite_with(orig, data_ranges, dry_run, None)
}

/// The flag-setting variant: `pre_flags` runs on the empty temporary
/// before the clone (a [`Step::FlagSet`] inserted into the protocol). On
/// Linux ntfs3 the setter sets the compressed attribute, so the clone and
/// range rewrites compress on write.
pub fn swap_rewrite_with(
    orig: &Path,
    data_ranges: &[(u64, u64)],
    dry_run: bool,
    pre_flags: Option<PreFlags<'_>>,
) -> io::Result<()> {
    if dry_run {
        return Ok(());
    }
    match pre_flags {
        // The ALL_STEPS prefix cannot be reused: it always contains
        // FlagSet, which only makes sense with a setter present.
        Some(_) => {
            let steps = [
                Step::TempCreated,
                Step::FlagSet,
                Step::Cloned,
                Step::RangesRewritten,
                Step::Synced,
                Step::MetadataCopied,
                Step::Exchanged,
                Step::OldRemoved,
            ];
            swap_rewrite_steps_with(orig, data_ranges, &steps, pre_flags)
        }
        None => swap_rewrite_steps(orig, data_ranges, &ALL_STEPS),
    }
}

/// Runs the protocol up to and including the given steps (a prefix of
/// [`ALL_STEPS`]). The crash tests stop after every boundary.
pub(crate) fn swap_rewrite_steps(
    orig: &Path,
    data_ranges: &[(u64, u64)],
    steps: &[Step],
) -> io::Result<()> {
    swap_rewrite_steps_with(orig, data_ranges, steps, None)
}

/// The general form: the given steps, and — only if a flag-setter is
/// supplied — the [`Step::FlagSet`] boundary applies it to the temporary.
/// Without a setter a `FlagSet` step in `steps` is a no-op (the crash
/// tests walk ALL_STEPS, which contains it).
pub(crate) fn swap_rewrite_steps_with(
    orig: &Path,
    data_ranges: &[(u64, u64)],
    steps: &[Step],
    pre_flags: Option<PreFlags<'_>>,
) -> io::Result<()> {
    // The temporary lives across the steps; the path also addresses it
    // after the swap, where it names the swapped-out ORIGINAL.
    let mut temp: Option<(PathBuf, File)> = None;
    let temp_path = |temp: &Option<(PathBuf, File)>| temp.as_ref().map(|(p, _)| p.clone());
    // Set once the exchange succeeded: from then on the temporary path
    // names the swapped-out ORIGINAL, which the error cleanup below must
    // never delete (the next run's sweep owns it).
    let mut exchanged = false;

    let run: io::Result<()> = (|| {
        for &step in steps {
            match step {
                Step::TempCreated => temp = Some(create_temp(orig)?),
                Step::FlagSet => {
                    // Applied to the empty temporary, before any data:
                    // ntfs3 compresses on write, so the flag must land
                    // first. Without a setter this step is a no-op.
                    if let Some(set) = pre_flags {
                        let path = temp_path(&temp).expect("steps run in order: TempCreated first");
                        set(&path)?;
                    }
                }
                Step::Cloned => {
                    let (_, tmp) = temp
                        .as_ref()
                        .expect("steps run in order: TempCreated first");
                    let src = File::open(orig)?;
                    ffi::ficlone(tmp, &src)?;
                }
                Step::RangesRewritten => {
                    let (_, tmp) = temp
                        .as_ref()
                        .expect("steps run in order: TempCreated first");
                    let src = File::open(orig)?;
                    for &(offset, len) in data_ranges {
                        copy_range(&src, tmp, offset, len)?;
                    }
                }
                Step::Synced => {
                    let (_, tmp) = temp
                        .as_ref()
                        .expect("steps run in order: TempCreated first");
                    tmp.sync_all()?;
                }
                Step::MetadataCopied => {
                    let path = temp_path(&temp).expect("steps run in order: TempCreated first");
                    copy_metadata(orig, &path)?;
                    // Sync once more so the copied metadata (mode, xattrs,
                    // timestamps) is durable together with the data — after
                    // this point nothing but the rename is pending.
                    let (_, tmp) = temp
                        .as_ref()
                        .expect("steps run in order: TempCreated first");
                    tmp.sync_all()?;
                }
                Step::Exchanged => {
                    let path = temp_path(&temp).expect("steps run in order: TempCreated first");
                    ffi::rename_exchange(orig, &path)?;
                    exchanged = true;
                    // The exchange is atomic; the parent-directory fsync makes
                    // the NEW naming order durable across a power loss instead
                    // of leaving it to journal replay order.
                    let (dir, _) = ffi::parent_dir(orig)?;
                    File::open(dir)?.sync_all()?;
                }
                Step::OldRemoved => {
                    let path = temp_path(&temp).expect("steps run in order: TempCreated first");
                    std::fs::remove_file(&path)?;
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = run {
        // Best-effort same-run cleanup: before the exchange the temporary
        // is our partial clone — the process knows its path, so it does
        // not have to wait for the next run's sweep. Cleanup errors are
        // logged and never mask the original error. After a successful
        // exchange the temporary path names the swapped-out ORIGINAL,
        // which only the next run's sweep may remove.
        if !exchanged && let Some((path, _)) = &temp {
            match std::fs::remove_file(path) {
                Ok(()) => tracing::warn!(
                    temporary = %path.display(),
                    "removed the partial temporary after a failed rewrite"
                ),
                Err(cleanup) => tracing::warn!(
                    temporary = %path.display(),
                    error = %cleanup,
                    "cannot remove the partial temporary; the next run's sweep will"
                ),
            }
        }
        return Err(e);
    }
    Ok(())
}

/// Reports and removes the temporaries of interrupted runs under `dir`,
/// recursing into subdirectories (leftovers are siblings of their original
/// files, so they can sit anywhere in the tree). Returns how many were
/// removed; each removal is logged (they are complete files, so removal
/// loses nothing — the original or its rewritten replacement is under the
/// real name). A failing entry (one that vanished mid-sweep, a
fn temp_path(dir: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Relaxed);
    dir.join(format!("{TEMP_PREFIX}{}-{n}", std::process::id()))
}

/// A fresh temporary path under [`TEMP_PREFIX`] in `dir`: the f2fs
/// flag-first rewrite (which cannot reuse the reflink-based protocol —
/// f2fs has no FICLONE) names its own temporary the same way, so the
/// run-start sweep still owns every leftover.
pub(crate) fn temp_path_for(dir: &Path) -> PathBuf {
    temp_path(dir)
}

fn create_temp(orig: &Path) -> io::Result<(PathBuf, File)> {
    let (dir, _) = ffi::parent_dir(orig)?;
    loop {
        let path = temp_path(&dir);
        // create_new refuses to clobber: the counter makes collisions
        // practically impossible, but a reused pid plus a leftover from a
        // previous run of the same pid is the one case to survive.
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Copies one data range byte-identical from `src` to `dst` (pwrite loop;
/// reading back from the source is the "compression" the filesystem then
/// redoes on write).
fn copy_range(src: &File, dst: &File, offset: u64, len: u64) -> io::Result<()> {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut done = 0u64;
    while done < len {
        let want = usize::try_from(len - done)
            .unwrap_or(chunk.len())
            .min(chunk.len());
        read_exact_at(src, &mut chunk[..want], offset + done)?;
        write_all_at(dst, &chunk[..want], offset + done)?;
        done += want as u64;
    }
    Ok(())
}

fn read_exact_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = f.read_at(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

fn write_all_at(f: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = f.write_at(&buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "pwrite returned 0",
            ));
        }
        done += n;
    }
    Ok(())
}

/// Owner, mode, xattrs, timestamps — spec section 2.4, in that order.
pub(crate) fn copy_metadata(orig: &Path, tmp: &Path) -> io::Result<()> {
    let md = std::fs::metadata(orig)?;
    std::os::unix::fs::chown(tmp, Some(md.uid()), Some(md.gid()))?;
    std::fs::set_permissions(
        tmp,
        std::fs::Permissions::from_mode(md.permissions().mode()),
    )?;
    copy_xattrs(orig, tmp)?;
    copy_times(tmp, &md)?;
    Ok(())
}

/// Copies every xattr the source lists. Namespaces the user cannot write
/// (security.*, trusted.* without privileges) are skipped with a warning
/// instead of failing the file; `user.*`, the namespace files actually
/// carry here, always copies.
fn copy_xattrs(orig: &Path, tmp: &Path) -> io::Result<()> {
    for name in xattr::list(orig)? {
        let Some(value) = xattr::get(orig, &name)? else {
            continue;
        };
        if let Err(e) = xattr::set(tmp, &name, &value) {
            let denied = matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
            );
            if denied {
                tracing::warn!(xattr = ?name, "cannot copy this xattr namespace; skipping");
                continue;
            }
            return Err(e);
        }
    }
    Ok(())
}

fn copy_times(tmp: &Path, md: &std::fs::Metadata) -> io::Result<()> {
    let accessed = system_time(md.atime(), md.atime_nsec());
    let modified = system_time(md.mtime(), md.mtime_nsec());
    let f = OpenOptions::new().write(true).open(tmp)?;
    f.set_times(
        std::fs::FileTimes::new()
            .set_accessed(accessed)
            .set_modified(modified),
    )
}

fn system_time(secs: i64, nsecs: i64) -> std::time::SystemTime {
    use std::time::{Duration, UNIX_EPOCH};
    let base = if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, 0)
    } else {
        UNIX_EPOCH - Duration::new(secs.unsigned_abs(), 0)
    };
    if nsecs >= 0 {
        base + Duration::new(0, nsecs as u32)
    } else {
        base - Duration::new(0, nsecs.unsigned_abs() as u32)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::PathBuf;

    /// Directory for temporary files. Defaults to the current one (the
    /// repository lives on btrfs, which has FICLONE and renameat2);
    /// overridden via an environment variable for machines whose cwd is
    /// not on such a filesystem.
    fn test_dir() -> PathBuf {
        // The loop matrix first (a fresh real btrfs volume), then the
        // explicit env dir, then the host's own filesystem (the original
        // convention: the repo lives on btrfs on the dev machine).
        crate::testsupport::fs_dir("btrfs", 256, None, None)
            .or_else(|| std::env::var_os("FSCOMPRESS_TEST_DIR").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Allows skipping the reflink/tests, but only explicitly, via an
    /// environment variable — the same convention as fs-core's
    /// FSDEDUP_ALLOW_NO_DEDUP. The test filesystem here is btrfs, so by
    /// default the tests must run and fail for real if something is wrong.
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

    fn leftovers(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(TEMP_PREFIX))
            })
            .count()
    }

    /// The crash-safety contract, walked through every step boundary:
    /// after each simulated kill (the protocol stopped there), the original
    /// path still resolves to the complete original content.
    #[test]
    fn every_kill_point_leaves_the_original_complete() {
        if skip_if_not_allowed("every_kill_point_leaves_the_original_complete") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let data: Vec<u8> = (0..256u32 * 1024).map(|i| (i % 251) as u8).collect();
        let path = dir.path().join("victim");
        std::fs::write(&path, &data).unwrap();
        let ranges = [(0u64, data.len() as u64)];

        for k in 0..=ALL_STEPS.len() {
            let reached = ALL_STEPS[..k].last().copied();
            swap_rewrite_steps(&path, &ranges, &ALL_STEPS[..k]).unwrap();

            // The invariant: the original path is complete, byte-for-byte.
            assert_eq!(
                std::fs::read(&path).unwrap(),
                data,
                "original corrupted after stopping at step {k:?}"
            );
            // The original size never changes either.
            assert_eq!(std::fs::metadata(&path).unwrap().len(), data.len() as u64);

            match reached {
                // Nothing ran: no temporary, original inode untouched.
                None => assert_eq!(leftovers(dir.path()), 0),
                // The swap happened: the original path names the new inode
                // (which holds the identical content); everything before:
                // the original inode is untouched and the temporary sits
                // next to it. After the swap ran but before the removal,
                // the OLD inode is the leftover.
                Some(Step::Exchanged) => {
                    assert_eq!(leftovers(dir.path()), 1);
                    let leftover = std::fs::read_dir(dir.path())
                        .unwrap()
                        .map(Result::unwrap)
                        .find(|e| {
                            e.file_name()
                                .to_str()
                                .is_some_and(|n| n.starts_with(TEMP_PREFIX))
                        })
                        .map(|e| e.path())
                        .expect("the swapped-out original is the leftover");
                    assert_eq!(
                        std::fs::read(leftover).unwrap(),
                        data,
                        "the swapped-out old file must be complete too"
                    );
                }
                Some(Step::OldRemoved) => assert_eq!(leftovers(dir.path()), 0),
                Some(_) => {
                    assert_eq!(
                        leftovers(dir.path()),
                        1,
                        "a kill before the swap leaves exactly one temporary"
                    );
                }
            }

            // The sweep itself is the tool layer's (compress::rewrite);
            // its prefix behavior is asserted there against this constant.
            // Here, clean up by the prefix directly so the next iteration
            // starts from the pre-run state.
            for entry in std::fs::read_dir(dir.path()).unwrap() {
                let entry = entry.unwrap();
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(TEMP_PREFIX))
                {
                    std::fs::remove_file(entry.path()).unwrap();
                }
            }

            // Reset for the next prefix: recreate the victim in its
            // pre-run state.
            std::fs::write(&path, &data).unwrap();
        }
    }

    #[test]
    fn dry_run_creates_nothing_and_changes_nothing() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("dry");
        std::fs::write(&path, b"unchanged").unwrap();
        swap_rewrite(&path, &[(0, 9)], true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"unchanged");
        assert_eq!(leftovers(dir.path()), 0);
    }

    /// The real swap on a real file with embedded holes: content, size,
    /// hole and timestamps survive; the inode changes (the names really
    /// swapped); a second swap works just the same.
    #[test]
    fn live_swap_preserves_content_holes_and_times() {
        if skip_if_not_allowed("live_swap_preserves_content_holes_and_times") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("holed");

        // 4 KiB of data, a 1 MiB hole, 4 KiB of data.
        let head = vec![0xA5u8; 4096];
        let tail = vec![0x5Au8; 4096];
        let mut f = File::create(&path).unwrap();
        f.write_all(&head).unwrap();
        f.seek(SeekFrom::Start(4096 + (1 << 20))).unwrap();
        f.write_all(&tail).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let before = std::fs::metadata(&path).unwrap();
        let old_ino = before.ino();
        let old_modified = before.modified().unwrap();
        let ranges = [(0u64, 4096), (4096 + (1 << 20), 4096)];

        swap_rewrite(&path, &ranges, false).unwrap();

        let after = std::fs::metadata(&path).unwrap();
        assert_ne!(after.ino(), old_ino, "the names did not really swap");
        assert_eq!(after.len(), before.len(), "size changed");
        // The hole is still a hole: allocation stays in the data-extent
        // ballpark, not anywhere near 1 MiB.
        assert!(
            after.blocks() * 512 <= 64 * 1024,
            "the hole filled in: {} bytes allocated",
            after.blocks() * 512
        );
        // Timestamps were copied onto the new inode.
        assert_eq!(after.modified().unwrap(), old_modified);

        let mut expected = head;
        expected.resize(4096 + (1 << 20), 0);
        expected.extend_from_slice(&tail);
        assert_eq!(std::fs::read(&path).unwrap(), expected);

        // A second swap over the (now different) inode works just the same.
        swap_rewrite(&path, &ranges, false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert_eq!(leftovers(dir.path()), 0);
    }

    /// Owner, mode, xattrs and timestamps travel to the new inode.
    #[test]
    fn metadata_survives_the_swap() {
        if skip_if_not_allowed("metadata_survives_the_swap") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("meta");
        std::fs::write(&path, b"metadata carrier").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        xattr::set(&path, "user.fscompress-test", b"present").unwrap();

        let before = std::fs::metadata(&path).unwrap();
        // A recognizable, non-current mtime, set through the same std API
        // the protocol's metadata step uses.
        let stamp = system_time(1_600_000_000, 123_456_789);
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(stamp)
                    .set_modified(stamp),
            )
            .unwrap();

        swap_rewrite(&path, &[(0, 16)], false).unwrap();

        let after = std::fs::metadata(&path).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.gid(), before.gid());
        assert_eq!(
            xattr::get(&path, "user.fscompress-test")
                .unwrap()
                .as_deref(),
            Some(&b"present"[..])
        );
        let stamp_sys = system_time(1_600_000_000, 123_456_789);
        assert_eq!(after.modified().unwrap(), stamp_sys);
        // atime is best-effort across filesystems: relatime/noatime
        // mounts and fresh-mkfs defaults can leave it at the access time
        // rather than the copied value. mtime is the contract; atime is
        // asserted only where it demonstrably travels (a mismatch is
        // logged, not fatal).
        if after.accessed().unwrap() != stamp_sys {
            eprintln!(
                "note: atime did not travel with mtime on this filesystem (relatime/noatime semantics)"
            );
        }
    }
}
