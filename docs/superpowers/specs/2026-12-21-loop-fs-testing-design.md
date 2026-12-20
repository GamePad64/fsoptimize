# Loop-device/VHD filesystem-matrix testing — design

Date: 2026-12-21
Status: design approved in discussion (abbreviated — extends the
existing testing conventions; no new subsystem outside the test harness)

## Goal

Test every tool × phase × filesystem × platform configuration against
**real filesystem volumes created in tests** — loop devices (Linux) and
VHDs (Windows/macOS) — instead of relying on whatever filesystem the
host cwd happens to have. Parametrized with `rstest`.

## Matrix

| Platform | Volume source | Filesystems |
|---|---|---|
| Linux (CI + local root) | loop device (`losetup`) over a truncated image | btrfs, ext4, f2fs (`-O compression,extra_attr`), xfs, vfat, ntfs (ntfs3), tmpfs (control: must skip) |
| Windows (CI, native runners) | VHD via `New-VHD`/`diskpart` + `Mount-VHD`, or `New-VHD` Hyper-V module on windows-latest | ntfs (default), refs (Dev Drive — windows-11-arm/windows-latest support varies: probe-decided), exfat, fat32 |
| macOS (CI + franklin) | disk image via `hdiutil create -size … -fs …` | apfs (default), hfs+, exfat |
| Non-Linux CI Linux runners | — | the suite self-skips when loop devices are unavailable (no root in CI containers) |

## Mechanics

- New dev-dependency `rstest` (parametrized fixtures); volumes created
  lazily per-filesystem via a shared harness module per platform:
  - Linux: `testsupport::loop_volume("btrfs") -> TempVolume` —
    truncate image → mkfs.<fs> → losetup → mount at a tempdir → yield
    mount path; drop = umount + losetup -d + remove image. Requires
    root: locally via `pkexec`/`sudo` presence detection, in CI via
    `sudo` (GitHub hosted ubuntu runners have passwordless sudo —
    native runner runs work; container runs skip).
  - Windows: `testsupport::vhd_volume("ntfs")` — PowerShell
    `New-VHD`/diskpart script + assign letter; drop = dismount.
    windows-latest runners have Hyper-V PowerShell available.
  - macOS: `testsupport::dmg_volume("apfs")` — `hdiutil create …
    -fs APFS` + attach; drop = detach.
- Fixtures are `#[rstest]`-parametrized `[btrfs, ext4, f2fs, …]`,
  each case gated: root/tooling absent → eprintln-skip (existing
  convention), mkfs binary missing → skip.
- Every current live harness test (f2fs user/fs routes, ntfs3
  flag-first swap, punch/defrag on btrfs, clonefile on APFS, decmpfs)
  migrates onto the volume fixtures — the per-volume env vars
  (`FSCOMPRESS_F2FS_TEST_DIR`, `FSPARSE_TEST_DIR`, …) remain as
  overrides for developer machines with pre-mounted volumes.
- Cross-platform phase assertions stay in the existing tests; the
  fixture layer only supplies the volume.

## CI integration

- ubuntu runners: passwordless sudo → full Linux FS matrix runs natively
  (mkfs tools installed via apt in a prep step: btrfs-progs, f2fs-tools,
  xfsprogs, ntfs-3g, dosfstools, e2fsprogs).
- windows runners: Dev Drive/ReFS best-effort (probe-decided; skip on
  refusal), NTFS/exFAT/FAT always.
- macos runners: APFS/HFS+ via hdiutil always; new child images are
  cheap (sparse bundle).
- The 8-target cross-compile matrix stays build-only; volume tests run
  on host-target jobs only (already the workflow's shape).

## Out of scope

- Network filesystems (NFS/CIFS) — the tools skip them by design.
- f2fs compress_mode=fs vs user split needs two f2fs volumes (two
  mounts of one image with different options — supported by the
  harness taking mount options).

## KNOWN-ISSUES

- Losetup images hold file-backed state; a crashed test can leak loop
  devices until reboot — the harness prints a warning with the device
  path on drop-failure.
