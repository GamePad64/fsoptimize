//! The Windows VHD fixture (`diskpart` create/attach; `format` for the
//! filesystem). The parent `testsupport` module is `#![cfg(unix)]`, so
//! this child module carries the whole Windows harness: the fixture the
//! design (`2026-12-21-loop-fs-testing-design.md`) names via
//! `New-VHD`/`Mount-VHD`, implemented through `diskpart` scripts instead
//! — the Hyper-V PowerShell module is not present on every runner, while
//! diskpart ships with Windows itself. NTFS is the always-available case;
//! ReFS and exFAT are best-effort (`format` refuses what the edition
//! lacks) and the caller skips loudly on `available() == false`.

#![cfg(test)]

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::TempVolume;

/// Whether the VHD matrix can run here: diskpart present (always true on
/// Windows) and the filesystem is one `format` can produce.
pub fn available(fs: &str) -> bool {
    if !cfg!(target_os = "windows") {
        return false;
    }
    matches!(fs, "ntfs" | "refs" | "exfat" | "fat32")
}

/// Creates, formats, and attaches a VHD of `fs`. Returns the volume's
/// drive-letter mount path; Drop dismounts.
pub fn vhd_volume(fs: &str, size_mib: u64) -> io::Result<TempVolume> {
    if !available(fs) {
        return Err(io::Error::other(format!("no vhd fixture for {fs}")));
    }
    let image = std::env::temp_dir().join(format!("fsopt-test-{}-{}.vhdx", fs, std::process::id()));
    // diskpart takes a script file (no stdin scripting across UAC).
    let script = std::env::temp_dir().join(format!("fsopt-diskpart-{}.txt", std::process::id()));
    std::fs::write(
        &script,
        format!(
            "create vdisk file=\"{}\" maximum={}\r\nselect vdisk file=\"{}\"\r\nattach vdisk\r\n",
            image.display(),
            size_mib,
            image.display()
        ),
    )?;
    let cp = Command::new("diskpart").arg(&script).output()?;
    let _ = std::fs::remove_file(&script);
    if !cp.status.success() {
        let _ = std::fs::remove_file(&image);
        return Err(io::Error::other(format!(
            "diskpart attach failed: {}",
            String::from_utf8_lossy(&cp.stderr)
        )));
    }
    // Which letter did it land on? `diskpart` again: select the vdisk,
    // `detail vdisk` parses the mounted device. Simpler and stable:
    // unique label + wait for it in the volume enumeration.
    let label = format!("FSOPT{}", std::process::id() % 100_000);
    // Format the new volume (the LAST attached one — enumerate by label
    // failure then format by the freshly attached disk's only volume).
    let fmt_script = std::env::temp_dir().join(format!("fsopt-fmt-{}.txt", std::process::id()));
    std::fs::write(
        &fmt_script,
        format!(
            "select vdisk file=\"{}\"\r\nselect volume 0\r\n",
            image.display()
        ),
    )?;
    // The robust route: PowerShell's Get-Disk/Get-Volume by the image's
    // attached disk number — diskpart's `detail vdisk` prints it.
    let detail = Command::new("diskpart")
        .arg({
            let d = std::env::temp_dir().join(format!("fsopt-det-{}.txt", std::process::id()));
            std::fs::write(
                &d,
                format!(
                    "select vdisk file=\"{}\"\r\ndetail vdisk\r\n",
                    image.display()
                ),
            )?;
            d
        })
        .output()?;
    let det = String::from_utf8_lossy(&detail.stdout).to_string();
    let disk_no = det
        .lines()
        .find_map(|l| {
            l.split_once("Disk Number:")
                .map(|(_, v)| v.trim().to_string())
        })
        .ok_or_else(|| io::Error::other("detail vdisk gave no disk number"))?;
    // Assign a letter and format in one PowerShell pass (diskpart's
    // filesystem coverage is thinner; format.com handles exfat/fat32).
    let ps = format!(
        "$d = Get-Disk -Number {n}; $d | Initialize-Disk -PartitionStyle GPT -PassThru | \
         New-Partition -UseMaximumSize -AssignDriveLetter | Format-Volume -FileSystem {fs} \
         -NewFileSystemLabel {label} -Confirm:$false | Select-Object -ExpandProperty DriveLetter",
        n = disk_no,
        fs = fs.to_uppercase(),
        label = label
    );
    let fmt = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .output()?;
    if !fmt.status.success() {
        let _ = detach(&image);
        let _ = std::fs::remove_file(&image);
        return Err(io::Error::other(format!(
            "format-volume ({fs}) failed: {}",
            String::from_utf8_lossy(&fmt.stderr)
        )));
    }
    let letter = String::from_utf8_lossy(&fmt.stdout).trim().to_string();
    Ok(TempVolume {
        mount: PathBuf::from(format!("{letter}:\\")),
        loop_dev: None,
        image,
        mounted: true,
    })
}

/// The Windows Drop arm: dismount the VHD.
fn detach(image: &Path) -> io::Result<()> {
    let script = std::env::temp_dir().join(format!("fsopt-detach-{}.txt", std::process::id()));
    std::fs::write(
        &script,
        format!(
            "select vdisk file=\"{}\"\r\ndetach vdisk\r\n",
            image.display()
        ),
    )?;
    let out = Command::new("diskpart").arg(&script).output()?;
    let _ = std::fs::remove_file(&script);
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "diskpart detach failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(())
}
