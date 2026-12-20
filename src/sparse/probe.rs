//! Empirical per-device punch support probe (spec §3): does *this*
//! filesystem actually implement `FALLOC_FL_PUNCH_HOLE`? The verdict comes
//! from one real attempt, not from a filesystem-type allowlist — the same
//! principle as fsdedup's capability probe, for the same reason (ZFS and
//! others gain the ioctl without a change on our side).

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Mutex;

#[cfg(target_os = "linux")]
use rustix::io::Errno;

use crate::sparse::punch::punch_range;

/// Per-device cache of probe verdicts. Only successful probes are cached:
/// a failed probe is often specific to the directory (permissions), not to
/// the whole device, and must not poison the device's entry — the error
/// goes to the caller and lands in the regular skip accounting. Same shape
/// and same reasoning as fsdedup's `CapsCache`.
pub struct PunchSupport {
    cache: Mutex<HashMap<u64, bool>>,
    /// The probe itself, swappable so tests can count invocations.
    probe: fn(&Path) -> io::Result<bool>,
}

impl PunchSupport {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            probe: probe_once,
        }
    }

    /// A `PunchSupport` with the probe swapped — the test seam, same shape
    /// as the pipeline's `Punch` trait: tests inject a stub verdict to pin
    /// the skip accounting without needing a real unsupported filesystem.
    #[cfg(test)]
    pub(crate) fn with_probe(probe: fn(&Path) -> io::Result<bool>) -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            probe,
        }
    }

    /// Whether the filesystem holding `dir` supports punching holes. The
    /// verdict is decided once per device: the first call creates a scratch
    /// file in `dir` and punches it for real; later calls for the same
    /// device are answered from the cache without touching the filesystem.
    pub fn supported(&self, dir: &Path) -> io::Result<bool> {
        #[cfg(target_os = "windows")]
        let dev = crate::core::fs::os::windows::volume_serial(dir)? as u64;
        #[cfg(not(target_os = "windows"))]
        let dev = std::fs::metadata(dir)
            .and_then(|md| crate::core::id::FileId::from_metadata(&md))
            .map(|id| id.dev)?;
        if let Some(supported) = self.cache.lock().unwrap().get(&dev) {
            return Ok(*supported);
        }
        // Probe without holding the lock: it creates a temp file and issues
        // an ioctl, and another worker may be asking about a different
        // device meanwhile. The race simply probes twice.
        let supported = (self.probe)(dir)?;
        self.cache.lock().unwrap().entry(dev).or_insert(supported);
        Ok(supported)
    }
}

impl Default for PunchSupport {
    fn default() -> Self {
        Self::new()
    }
}

/// The volume's filesystem name, where the platform reports one (macOS:
/// `statfs` `f_fstypename`; Windows: `GetVolumeInformationW`, the
/// kernel's own string). `None` where it does not — on Linux the
/// empirical probe alone decides, as always. Informational only: it
/// enriches the unsupported skip's diagnosis; the probe, never this name,
/// decides support (spec §3.1: unknown filesystems are probed like any
/// other).
pub fn filesystem_name(dir: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    return crate::core::fs::os::macos::fs_type_name(dir).ok();
    #[cfg(target_os = "windows")]
    return crate::core::fs::os::windows::fs_type_name(dir).ok();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = dir;
        None
    }
}

/// One real probe: an unnamed scratch file in `dir`, one real punch across
/// the whole file. The entry is unnamed (`tempfile_in` removes it right
/// away), so nothing is left behind even on failure. The range spans 1 MiB
/// so the punch stays block-aligned on any filesystem that has a block
/// size dividing 1 MiB.
fn probe_once(dir: &Path) -> io::Result<bool> {
    const RANGE: u64 = 1 << 20;

    let file = tempfile::tempfile_in(dir)?;
    // No bytes are written: `set_len` maps no blocks, and a filesystem
    // without punch support rejects the ioctl regardless of mapping state.
    // Zero allocation matters on exactly the nearly-full filesystems where
    // fsparse is most wanted.
    file.set_len(RANGE)?;

    match punch_range(&file, 0, RANGE) {
        Ok(()) => Ok(true),
        // ErrorKind::Unsupported covers filesystems whose punch answers
        // EOPNOTSUPP — macOS decodes that to the same kind — and the
        // Windows ioctl layer's "this volume cannot hold sparse files"
        // classification (std alone would leave ERROR_NOT_SUPPORTED
        // uncategorized). "Not available here" is exactly what this
        // probe reports as `false` — the unsupported-class skip the
        // report owes the user, never a fake verdict about the fs.
        Err(e) if e.kind() == io::ErrorKind::Unsupported => Ok(false),
        // Only "this ioctl is not available here" counts as missing
        // support. (EINVAL is malformed arguments — misalignment, a zero
        // length, a non-regular file — that is, our bug or a stat lie, not
        // a filesystem property; swallowing it into `false` would quietly
        // turn the tool into a no-op on a healthy fs. The fsdedup probe
        // deliberately does the same for its ioctl.)
        #[cfg(target_os = "linux")]
        Err(e)
            if matches!(
                Errno::from_io_error(&e),
                Some(Errno::OPNOTSUPP | Errno::NOTTY)
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io;
    use std::path::{Path, PathBuf};

    use super::*;

    fn test_dir() -> PathBuf {
        std::env::var("FSPARSE_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    }

    /// Probe invocations made through `counting_probe` in this process.

    thread_local! {
        /// Per-thread probe counter: tests run in parallel threads, and a
        /// process-wide static is racy across sibling tests (each test
        /// resets and asserts its own count).
        static PROBE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Counts probe invocations; answers `Ok(true)` unconditionally —
    /// these tests target CACHE behavior, and a real punch probe makes
    /// them hostage to the runner's filesystem (macOS-26 CI runners
    /// error the F_PUNCHHOLE probe on unmapped files; live-verified
    /// 2026-12-20). The real probe's verdict is irrelevant here.
    fn counting_probe(_dir: &Path) -> io::Result<bool> {
        PROBE_CALLS.with(|c| c.set(c.get() + 1));
        Ok(true)
    }

    fn failing_probe(_dir: &Path) -> io::Result<bool> {
        Err(io::Error::other("boom"))
    }

    fn prober(probe: fn(&Path) -> io::Result<bool>) -> PunchSupport {
        PunchSupport::with_probe(probe)
    }

    #[test]
    fn second_call_is_served_from_the_cache() {
        // Reset the shared counter: sibling tests in this module also
        // invoke probes (tests run in parallel threads).
        PROBE_CALLS.with(|c| c.set(0));
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let ps = prober(counting_probe);

        let first = ps.supported(dir.path()).unwrap();
        PROBE_CALLS.with(|c| assert_eq!(c.get(), 1, "the first call must probe"));

        let second = ps.supported(dir.path()).unwrap();
        assert_eq!(second, first);
        PROBE_CALLS.with(|c| {
            assert_eq!(
                c.get(),
                1,
                "the second call must not re-probe: the verdict is cached per device"
            )
        });
    }

    #[test]
    fn probe_errors_are_not_cached() {
        // An error is often specific to the directory (permissions), not to
        // the whole device: it must propagate without poisoning the cache
        // entry — the next call probes again.
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let mut ps = prober(failing_probe);
        assert!(ps.supported(dir.path()).is_err());

        ps.probe = counting_probe;
        assert!(
            ps.supported(dir.path()).is_ok(),
            "a failed probe must not have been cached for the device"
        );
    }

    #[test]
    fn probe_does_not_leave_files_behind() {
        // Stub probe: the assertion targets the unnamed-scratch cleanup,
        // not the real punch ioctl (whose availability varies by runner —
        // see counting_probe).
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let _ = prober(|d| probe_once(d)).supported(dir.path()).ok();
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "the probe left debris behind: {left:?}");
    }
}
