# Loop-device/VHD FS-matrix testing — implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** rstest-parametrized volume fixtures (Linux loop devices, Windows VHDs, macOS hdiutil images) so every phase × filesystem configuration runs against real volumes in tests, replacing the scattered env-var harnesses.

**Architecture:** One `testsupport` module per platform (cfg-gated) exposing `volume(fs, mount_options) -> TempVolume` fixtures with Drop cleanup; `#[rstest]` matrixes parametrize the FS names; gate convention unchanged (tool/root absent → eprintln-skip). Existing live tests migrate onto the fixtures.

**Tech Stack:** rstest 0.29 (new dev-dependency), std::process driving mkfs/losetup/diskpart/hdiutil; no other new crates.

**Spec:** `docs/superpowers/specs/2026-12-21-loop-fs-testing-design.md`

## Global Constraints

- Zero warnings on plain Linux check; three-target gates per task.
- Root/tooling absent → eprintln-skip, never fail (existing convention).
- Volume cleanup in Drop + explicit failure warning with device path.
- Linux suite regression net stays green (env-gated).
- CI: ubuntu job gains a mkfs-tools prep step; windows job best-effort ReFS; macos job APFS/HFS+ always.

## Review Focus

1. Volume cleanup on panic/drop-failure must warn with the device path (loop leak visibility).
2. Skips must be distinguishable in nextest output (eprintln, not silent pass).
3. No test may depend on mount order or shared state between volumes.
4. The env-var overrides (FSCOMPRESS_F2FS_TEST_DIR etc.) keep working.

---

### Task 1: `testsupport` Linux module + rstest wiring

**Files:** Create `src/testsupport/mod.rs` (cfg(target_os="linux")), mod declaration in main.rs (cfg(test)); dev-dependencies: rstest.
- `TempVolume { mount_path: PathBuf, loop_dev: PathBuf, image: PathBuf }` + Drop (umount, losetup -d, warn on failure).
- `pub fn volume(fs: &str, mount_opts: Option<&str>) -> io::Result<TempVolume>` — pkexec/sudo detection, truncate → mkfs → losetup → mount.
- `pub fn skip_if_unavailable(fs: &str) -> bool` — mkfs binary + root presence.
- rstest fixture examples in the module tests.

### Task 2: Migrate Linux live harnesses onto fixtures

**Files:** Modify `src/compress/f2fs_backend.rs` (user/fs volume fixtures via `volume("f2fs", "compress_algorithm=lz4:7,compress_mode=user|fs")`), `src/compress/ntfs_probe.rs` (loop ntfs3), `src/compress/rewrite/swap.rs` (btrfs fixture), `src/compress/btrfs.rs` (btrfs fixture), `src/sparse/process.rs` (btrfs), `src/core/fs/os/linux.rs` (btrfs/xfs).
- Each migrated test drops its env-var dependency for the CI path; env override still wins when set.
- rstest matrix: `#[rstest] #[case::btrfs("btrfs")] #[case::ext4("ext4")]` where the phase is FS-agnostic (punch).

### Task 3: Windows VHD + macOS dmg fixtures

**Files:** Create `src/testsupport/windows.rs` (cfg(windows): diskpart/VHD), `src/testsupport/macos.rs` (cfg(macos): hdiutil); wire into the macOS tests (fsdedup/macos.rs, fscompress/macos_backend.rs live tests).
- Windows: ntfs always; refs best-effort probe-decided.
- macOS: apfs, hfs+ via hdiutil.
- Wire CI env: prep steps in build.yml (ubuntu apt mkfs tools; windows ReFS attempt).

### Task 4: CI green + docs

**Files:** Modify `.github/workflows/build.yml` (apt prep step for ubuntu), README (testing section mentions the FS matrix).
- Branch-closing: full suite, three gates, franklin native, CI run green on all 8 targets.
