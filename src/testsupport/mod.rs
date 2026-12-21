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
    if !cfg!(target_os = "linux") {
        return false;
    }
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

/// Creates, formats, and mounts a loop-backed volume of `size_mib`.
///
/// `mount_opts` carries filesystem-specific mount options (e.g. f2fs's
/// `compress_algorithm=…,compress_mode=…`). Returns the mounted volume;
/// Drop tears everything down.
pub fn volume(fs: &str, size_mib: u64, mount_opts: Option<&str>) -> io::Result<TempVolume> {
    let Some(root) = root_cmd() else {
        return Err(io::Error::other("no root helper (sudo -n/pkexec)"));
    };
    let image = std::env::temp_dir().join(format!("fsopt-test-{}-{}.img", fs, std::process::id()));
    // The inner script must keep its own $()/$L expansion: single-quote
    // it for the outer sh so the unprivileged shell does not expand
    // $(losetup …) before sudo runs it.
    // Diagnostic step markers: `volume setup failed (status 127)` with
    // empty stderr told us only WHICH command vanished — the markers
    // answer it in the next run's output.
    let inner = format!(
        "set -x; truncate -s {size_mib}M '{img}' && {mkfs} '{img}' && L=$(losetup --find --show '{img}') && mkdir -p '{mnt}' && mount -t {fs} \"$L\" '{mnt}' {opts} && chmod 777 '{mnt}' && echo \"$L\"",
        size_mib = size_mib,
        img = image.display(),
        mkfs = mkfs(fs)?,
        mnt = mount_point(fs)?.display(),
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
    let loop_dev = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(TempVolume {
        mount: mount_point(fs)?,
        loop_dev: Some(loop_dev),
        image,
        mounted: true,
    })
}

/// Stable per-fs mount point under the system temp dir.
fn mount_point(fs: &str) -> io::Result<PathBuf> {
    let p = std::env::temp_dir().join(format!("fsopt-mnt-{fs}"));
    std::fs::create_dir_all(&p)?;
    Ok(p)
}

/// The loop-matrix opt-in gate: loop volumes are created only when this
/// env var is set (CI), never on a developer's machine by accident.
pub fn loop_matrix_enabled() -> bool {
    std::env::var_os("FSOPTIMIZE_LOOP_MATRIX").is_some()
}
