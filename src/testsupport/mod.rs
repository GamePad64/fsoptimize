//! Volume-backed test fixtures (spec: `2026-12-21-loop-fs-testing-design.md`).
//!
//! Every phase × filesystem configuration runs against real volumes:
//! Linux uses loop devices over truncated images (`losetup`), Windows
//! VHDs, macOS `hdiutil` images. The harness self-skips when the
//! platform cannot provide volumes (no root, no mkfs binary) — the
//! eprintln convention the family uses, visible in nextest output.
//!
//! Cleanup contract: `TempVolume`'s Drop unmounts and detaches even on
//! test failure; a drop-failure prints a warning naming the device (a
//! leaked loop device survives until reboot — the operator must see it).

#![cfg(unix)]
#![cfg(test)]

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One mounted test volume and everything needed to tear it down.
pub struct TempVolume {
    /// The mount point (Linux/macOS) or drive letter path (Windows).
    pub mount: PathBuf,
    loop_dev: Option<String>,
    image: PathBuf,
    mounted: bool,
}

impl fmt::Debug for TempVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TempVolume")
            .field("mount", &self.mount)
            .field("loop_dev", &self.loop_dev)
            .finish()
    }
}

impl Drop for TempVolume {
    fn drop(&mut self) {
        // macOS images detach through hdiutil (no umount/loop device of
        // their own); the Linux path stays umount + losetup -d.
        #[cfg(target_os = "macos")]
        if self.mounted {
            if !dmg_detach(&self.image) {
                eprintln!(
                    "WARNING: failed to detach dmg {}; it stays mounted until reboot",
                    self.image.display()
                );
            }
            let _ = std::fs::remove_file(&self.image);
            return;
        }
        if self.mounted {
            let ok = linux_umount(&self.mount);
            if !ok {
                eprintln!(
                    "WARNING: failed to unmount test volume at {}; a loop device may be leaked",
                    self.mount.display()
                );
            }
        }
        if let Some(dev) = &self.loop_dev {
            let ok = linux_detach(dev);
            if !ok {
                eprintln!("WARNING: failed to detach loop device {dev}; it survives until reboot");
            }
        }
        let _ = std::fs::remove_file(&self.image);
    }
}

fn mkfs(fs: &str) -> Result<&'static str, io::Error> {
    Ok(match fs {
        "btrfs" => "mkfs.btrfs",
        "ext4" => "mkfs.ext4",
        "f2fs" => "mkfs.f2fs",
        "xfs" => "mkfs.xfs",
        "vfat" => "mkfs.vfat",
        "ntfs" => "mkfs.ntfs",
        _ => return Err(io::Error::other(format!("no fixture for {fs}"))),
    })
}

/// Which privilege helper reaches root on this machine, if any.
fn root_cmd() -> Option<&'static str> {
    // CI runners: passwordless sudo. Developer machines: pkexec (our
    // workstation convention) or plain sudo with cached credentials.
    for cmd in ["sudo -n", "pkexec"] {
        let ok = Command::new("sh")
            .arg("-c")
            .arg(format!("{cmd} true"))
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Some(match cmd {
                "sudo -n" => "sudo -n",
                _ => "pkexec",
            });
        }
    }
    None
}

fn sh(root: &str, script: &str) -> bool {
    let mut parts = root.split_whitespace();
    let Some(program) = parts.next() else {
        return false;
    };
    Command::new(program)
        .args(parts)
        .arg("sh")
        .arg("-c")
        .arg(script)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// POSIX single-quote escaping: close-quote, an escaped quote, reopen.
#[allow(dead_code)] // helper used by platform-gated tests
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn linux_umount(mount: &Path) -> bool {
    let Some(root) = root_cmd() else {
        return false;
    };
    sh(root, &format!("umount {}", mount.display()))
}

fn linux_detach(dev: &str) -> bool {
    let Some(root) = root_cmd() else {
        return false;
    };
    sh(root, &format!("losetup -d {dev}"))
}

/// Whether the volume matrix can run here: a root helper and the mkfs
/// binary for `fs` both present.
pub fn available(fs: &str) -> bool {
    match () {
        // macOS: hdiutil images, no root needed.
        () if cfg!(target_os = "macos") => {
            #[cfg(target_os = "macos")]
            {
                dmg_available(fs)
            }
            #[cfg(not(target_os = "macos"))]
            {
                false
            }
        }
        // Windows: the VHD harness lives in the cfg(windows) child module;
        // from this unix-gated parent the answer is simply no.
        () if cfg!(target_os = "windows") => false,
        () => {
            if root_cmd().is_none() {
                return false;
            }
            let mkfs = match fs {
                "btrfs" => "mkfs.btrfs",
                "ext4" => "mkfs.ext4",
                "f2fs" => "mkfs.f2fs",
                "xfs" => "mkfs.xfs",
                "vfat" => "mkfs.vfat",
                "ntfs" => "mkfs.ntfs",
                _ => return false,
            };
            Command::new("sh")
                .arg("-c")
                .arg(format!("command -v {mkfs}"))
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }
    }
}

/// Creates, formats, and mounts a loop-backed volume of `size_mib`.
///
/// `mount_opts` carries filesystem-specific mount options (e.g. f2fs's
/// `compress_algorithm=…,compress_mode=…`). Returns the mounted volume;
/// Drop tears everything down.
pub fn volume(fs: &str, size_mib: u64, mount_opts: Option<&str>) -> io::Result<TempVolume> {
    let Some(root) = root_cmd() else {
        return Err(io::Error::other("no root helper (sudo -n/pkexec)"));
    };
    // Unique per call (pid + counter): the CI walk runs tests in
    // parallel, and a fixed per-fs mount point made concurrent volumes
    // share (and delete under) each other's tempdirs — the
    // PermissionDenied/NotFound pair the first matrix run produced.
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static VOLUME_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = VOLUME_SEQ.fetch_add(1, Relaxed);
    let image = std::env::temp_dir().join(format!(
        "fsopt-test-{}-{}-{}.img",
        fs,
        std::process::id(),
        seq
    ));
    let mnt = std::env::temp_dir().join(format!("fsopt-mnt-{}-{}-{}", fs, std::process::id(), seq));
    // The inner script must keep its own $()/$L expansion: single-quote
    // it for the outer sh so the unprivileged shell does not expand
    // $(losetup …) before sudo runs it.
    // Diagnostic step markers: `volume setup failed (status 127)` with
    // empty stderr told us only WHICH command vanished — the markers
    // answer it in the next run's output.
    let inner = format!(
        "set -x; truncate -s {size_mib}M '{img}' && {mkfs} '{img}' && L=$(losetup --find --show '{img}') && mkdir -p '{mnt}' && mount -t {fs} \"$L\" '{mnt}' {opts} && chmod 777 '{mnt}' && echo \"{mnt}\\t\\$L\"",
        size_mib = size_mib,
        img = image.display(),
        mkfs = mkfs(fs)?,
        mnt = mnt.display(),
        opts = mount_opts.map(|o| format!("-o {o}")).unwrap_or_default(),
    );
    // root may be "sudo -n" (two words): split into program + args and
    // run the inner script via `sh -c` directly — no outer shell, so
    // $(...) and $L expand as root, and no quoting nests.
    let mut parts = root.split_whitespace();
    let program = parts
        .next()
        .ok_or_else(|| io::Error::other("empty root helper"))?;
    let mut cmd = Command::new(program);
    cmd.args(parts);
    cmd.arg("sh").arg("-c").arg(&inner);
    let out = cmd.output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&image);
        return Err(io::Error::other(format!(
            "volume setup failed (status {:?}): stderr={:?} stdout={:?}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout),
        )));
    }
    // The script echoes "<mount>\t<loopdev>" — but mkfs banners also go
    // to stdout, so take the LAST line (the echo is the final write) and
    // split that on the tab.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout.trim().lines().last().unwrap_or_default();
    let (mount, loop_dev) = match last.split_once('\t') {
        Some((m, l)) => (PathBuf::from(m), l.to_string()),
        // The pre-tab-echo shape (older scripts): derive both.
        None => (mnt, last.to_string()),
    };
    Ok(TempVolume {
        mount,
        loop_dev: Some(loop_dev),
        image,
        mounted: true,
    })
}

/// The loop-matrix opt-in gate: loop volumes are created only when this
/// env var is set (CI), never on a developer's machine by accident.
pub fn loop_matrix_enabled() -> bool {
    std::env::var_os("FSOPTIMIZE_LOOP_MATRIX").is_some()
}

/// Whether a live-FS test may run: either the host's own filesystem
/// serves (no ALLOW gate set), or the loop matrix will provision a real
/// volume. The skip fires only when the allow-gate is set AND the loop
/// fixture cannot run — so CI with the matrix on executes the test
/// against the loop volume instead of skipping it.
pub fn live_fs_skipped(allow_var: &str, fs: &str) -> bool {
    if std::env::var_os(allow_var).is_none() {
        return false;
    }
    if loop_matrix_enabled() && available(fs) {
        eprintln!("run: {allow_var} is set but the loop matrix can provision {fs}; running");
        return false;
    }
    true
}

/// The live-test directory for filesystem `fs`, resolved in one place
/// for every model's live tests. Order of preference:
///
/// 1. The loop matrix (`FSOPTIMIZE_LOOP_MATRIX=1`, root + mkfs present):
///    a fresh loop-backed volume of that filesystem — tests run against
///    the real kernel driver no matter what the host's own filesystem
///    is, and the volume is torn down on drop.
/// 2. The explicit env dir (`{PREFIX}_{FS-UPPER}_TEST_DIR`): a
///    developer-provided already-mounted volume (the pre-loop-matrix
///    convention, still honored).
/// 3. `None`: the caller skips the live test — the loud, honest skip.
///
/// `prefix` is the env family ("FSCOMPRESS", "FSDEDUP"); the btrfs
/// tests' bare `FSCOMPRESS_TEST_DIR` stays as the legacy spelling for
/// `fs = "btrfs"`, prefix `None`.
pub fn fs_dir(
    fs: &str,
    size_mib: u64,
    mount_opts: Option<&str>,
    prefix: Option<&str>,
) -> Option<PathBuf> {
    // 1. The volume matrix: create the real volume (loop on Linux,
    //    hdiutil image on macOS).
    if loop_matrix_enabled() && available(fs) {
        return match make_volume(fs, size_mib, mount_opts) {
            Ok(v) => {
                // Leak the volume deliberately: tests run in one process;
                // dropping early would unmount under a still-running
                // test. The OS reclaims images in /tmp; the loop device
                // is detached at process exit by the runner's cleanup
                // (losetup -D) — and leaked loops with no mount are
                // harmless.
                let mount = v.mount.clone();
                std::mem::forget(v);
                Some(mount)
            }
            Err(e) => {
                eprintln!("warn: loop volume for {fs} failed to set up: {e}; falling back");
                None
            }
        };
    }
    // 2. The explicit env dir.
    let env_name = match (prefix, fs) {
        (Some(p), f) => format!("{}_{}_TEST_DIR", p, f.to_uppercase()),
        (None, "btrfs") => "FSCOMPRESS_TEST_DIR".to_string(),
        (None, f) => format!("FSCOMPRESS_{}_TEST_DIR", f.to_uppercase()),
    };
    std::env::var_os(env_name).map(PathBuf::from)
}

/// The platform's volume factory behind [`fs_dir`]: loop+mkfs on Linux,
/// `hdiutil` image on macOS. (Windows VHDs live in the cfg(windows)
/// child module; this unix-only parent routes to them through the
/// windows build's own `available` override.)
#[allow(unused_variables)] // mount_opts is Linux-only
fn make_volume(fs: &str, size_mib: u64, mount_opts: Option<&str>) -> io::Result<TempVolume> {
    #[cfg(target_os = "macos")]
    {
        dmg_volume(fs, size_mib)
    }
    #[cfg(not(target_os = "macos"))]
    {
        volume(fs, size_mib, mount_opts)
    }
}

// ---------------------------------------------------------------------------
// The macOS route: `hdiutil` disk images (APFS, HFS+, exFAT). No root
// needed — an ordinary user can create and attach images; the mount
// appears under /Volumes.
// ---------------------------------------------------------------------------

/// Whether the macOS image matrix can run here: hdiutil present (always
/// true on a real macOS host).
#[cfg(target_os = "macos")]
pub fn dmg_available(fs: &str) -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    matches!(fs, "apfs" | "hfs" | "exfat")
}

/// Creates, formats, and attaches a `hdiutil` disk image of `fs`.
/// Returns the volume's mount point (under /Volumes); the caller leaks
/// or drops `TempVolume` like the Linux fixture — Drop detaches.
#[cfg(target_os = "macos")]
pub fn dmg_volume(fs: &str, size_mib: u64) -> io::Result<TempVolume> {
    let fs_name = match fs {
        "apfs" => "APFS",
        "hfs" => "HFS+",
        "exfat" => "ExFAT",
        other => return Err(io::Error::other(format!("no dmg fixture for {other}"))),
    };
    let image = std::env::temp_dir().join(format!("fsopt-test-{}-{}.dmg", fs, std::process::id()));
    let create = Command::new("hdiutil")
        .args([
            "create",
            "-size",
            &format!("{size_mib}m"),
            "-fs",
            fs_name,
            "-volname",
            &format!("fsopt-{fs}"),
            "-quiet",
            &image.to_string_lossy(),
        ])
        .output()?;
    if !create.status.success() {
        let _ = std::fs::remove_file(&image);
        return Err(io::Error::other(format!(
            "hdiutil create failed: {}",
            String::from_utf8_lossy(&create.stderr)
        )));
    }
    let attach = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-quiet", &image.to_string_lossy()])
        .output()?;
    if !attach.status.success() {
        let _ = std::fs::remove_file(&image);
        return Err(io::Error::other(format!(
            "hdiutil attach failed: {}",
            String::from_utf8_lossy(&attach.stderr)
        )));
    }
    // The mount point: hdiutil mounts under /Volumes/fsopt-<fs>; find it
    // from the attach output's last line (the documented stable shape).
    let out = String::from_utf8_lossy(&attach.stdout);
    let mount = out
        .lines()
        .filter_map(|l| l.split('\t').next_back())
        .find(|p| p.starts_with("/Volumes/"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/Volumes/fsopt-{fs}")));
    // Freshly formatted volumes mount root-owned: open the root to the
    // test user (the Linux fixture's `chmod 777` equivalent), or every
    // test's file creation answers EACCES.
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&mount, std::fs::Permissions::from_mode(0o777));
    }
    Ok(TempVolume {
        mount,
        loop_dev: None,
        image,
        mounted: true,
    })
}

/// The macOS Drop arm: `hdiutil detach` instead of umount+losetup -d.
#[cfg(target_os = "macos")]
fn dmg_detach(image: &Path) -> bool {
    Command::new("hdiutil")
        .args(["detach", "-force", &image.to_string_lossy()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// The Windows route: VHD disk images (`diskpart` create vdisk + attach;
// `New-VHD` needs the Hyper-V module, which not every runner has).
// Filesystems: NTFS always; ReFS/exFAT best-effort (format decides).
// Declared in the `windows` child module (this file is `#![cfg(unix)]`).
// ---------------------------------------------------------------------------

#[cfg(all(windows, test))]
pub mod windows_vhd;
