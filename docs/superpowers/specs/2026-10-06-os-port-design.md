# OS port — fsparse (macOS, Windows) and fsdedup (Windows-ReFS) — design

Date: 2026-10-06
Status: design approved in discussion, pending spec review
Prerequisite for implementation: the cfg-split of fs-core described in §4
 lands first (small refactor; no behavior change on Linux).
Wave 2 (fscompress on macOS/Windows, macOS whole-file dedup via clonefile)
 is recorded in §7 and is explicitly not part of v1.

## 1. Context and goal

The family is Linux-only today: fs-core's syscall layer (FIEMAP,
FIDEDUPERANGE, fallocate, statx) has no portability seam. The owner wants
the tools on macOS (hardware available for native testing) and Windows
(NTFS/ReFS via a VM). Per-platform API research (2026-10-06) established
what each OS can actually offer:

| Tool | macOS (APFS) | Windows NTFS | Windows ReFS |
|---|---|---|---|
| fsdedup | whole-file mode via `clonefile` (wave 2) | no userspace API → `Unsupported` | **yes** — `FSCTL_DUPLICATE_EXTENTS_TO_FILE` (range-granular block clone) |
| fsparse | `fcntl F_PUNCHHOLE` | `FSCTL_SET_ZERO_DATA` | same |
| fscompress | decmpfs (wave 2) | `FSCTL_SET_COMPRESSION` (wave 2) | same |

v1 scope (user decision): **fsparse on macOS and Windows, fsdedup on
Windows-ReFS**. Everything else is wave 2 (§7).

Success criteria:

- `cargo check --target aarch64-apple-darwin` and
  `cargo check --target x86_64-pc-windows-gnu` pass for fs-core and the
  v1 crates on the Linux host; fsparse builds natively on macOS and
  (cross-)for Windows.
- fsparse on macOS punches `F_PUNCHHOLE` holes in zero runs on APFS;
  fsparse on Windows converts zero runs to sparse holes via
  `FSCTL_SET_ZERO_DATA` on NTFS and ReFS.
- fsdedup on Windows deduplicates on ReFS volumes via
  `FSCTL_DUPLICATE_EXTENTS_TO_FILE`; NTFS and other filesystems report a
  clean `Unsupported` skip.
- Linux behavior is byte-for-byte unchanged (the existing suite is the
  regression net).

## 2. Decisions and rationale

### 2.1 One crate, cfg-gated OS modules (approach A)

Platform code lives in `fs-core/src/fs/os/{linux,macos,windows}.rs`,
selected by `#[cfg(target_os = ...)]`; shared portable code (extent types
and flag constants, the `FsBackend` contract, zero-run detection, reporting,
the SQLite cache) stays common. Separate platform crates were rejected:
three crates re-exporting near-identical types is coordination overhead
with no isolation benefit for a single-repo family. (The routing-level
cfg this section describes has since converged into the per-FS model
factory — see `2026-12-21-fs-cohesion-design.md`.)

Dependency policy follows the platform: `windows-sys` (Microsoft's
official crate; works with the GNU toolchain) is cfg-gated to Windows;
`libc` is cfg-gated to macOS — the no-libc rule was a Linux decision
against hand-rolled raw bindings, and on macOS libc is the system
interface. `windows-sys` is chosen over a hand-rolled `extern "C"` to
kernel32 for the same reason the hashfile plan chose rustix's own API:
prefer the maintained typed binding; verify constants against Microsoft's
headers at implementation time.

### 2.2 Verification-first discipline (the Task 2 precedent)

Every platform constant, struct layout, and request number is verified
against the platform's own headers/documentation before use and pinned
with const-asserts where arithmetic is involved — the discipline that
caught FICLONE nr 9 and the 6.15 defrag UAPI on Linux. Windows constants
are checked against `winioctl.h`/`windows-sys` sources; macOS fcntl
commands against `fcntl.h` and the BSD man pages.

### 2.3 Per-tool predicates stay per-tool

`is_dedupable()` (fsdedup) and `punchable()` (fsparse) are semantic
predicates, not extent filters: the same UNWRITTEN extent is "nothing to
hash" for dedup and "pure savings" for fsparse. The OS port does not
touch these predicates; each platform backend reports extents with flags
as its filesystem defines them, and the tools keep their own filtering.
fsparse's punchable() already accepts UNWRITTEN; on APFS the equivalent
of "unwritten" surfaces through the same FIEMAP-style flags where
available, or simply as data extents reading zeros.

### 2.4 Where a filesystem lacks an API, it skips — loudly

The family rule (empirical probe → per-file `Unsupported` skip, never a
wrong answer): fsdedup on NTFS and every non-ReFS volume reports
`Unsupported` per file; fsparse on filesystems without hole support is
probed and skipped as today. Platform ports add *capability*, never
semantic special cases that could corrupt or misreport.

## 3. Per-platform behavior

### 3.1 fsparse on macOS

- **Hole punching**: `fcntl(fd, F_PUNCHHOLE, &fpunchhole_t)` with
  `FP_PUNCHHOLE | F_KEEP_SIZE` semantics (macOS `fcntl.h`; APFS and
  HFS+). One call per run, like Linux fallocate.
- **Extent/hole discovery**: try `lseek(fd, offset, SEEK_DATA /
  SEEK_HOLE)` — availability on APFS is verified at implementation time
  on the owner's Mac. Fallback if absent: for the fsparse use case, scan
  the whole file (holes read back as zeros and punch to nothing —
  correct, at the cost of reading hole ranges; documented).
- **Filesystem detection**: `statfs` f_type / `strfstype` — APFS, HFS+.
  Unknown filesystems → probe decides (§2.4).
- Probe convention and scratch file match the fsparse spec §3.

### 3.2 fsparse on Windows

- **Hole punching**: `DeviceIoControl(FSCTL_SET_ZERO_DATA)` on a sparse
  file handle. Requires the file to be sparse (`FILE_SUPPORTS_SPARSE_FILES`
  on the volume; NTFS/ReFS qualify) and the file marked sparse via
  `DeviceIoControl(FSCTL_SET_SPARSE)` first — an extra step vs Linux,
  documented in the backend.
- **Extent/hole discovery**: `FSCTL_GET_RETRIEVAL_POINTERS` (the
  NTFS/ReFS analog of FIEMAP: VCN/LCN pairs; LCN == -1 means hole).
- **Filesystem detection**: `GetVolumeInformationByHandleW` →
  `FILE_SUPPORTS_SPARSE_FILES` flag + volume name (NTFS/ReFS).

### 3.3 fsdedup on Windows (ReFS)

- **Dedup**: `DeviceIoControl(FSCTL_DUPLICATE_EXTENTS_TO_FILE)` with
  `DUPLICATE_EXTENTS_DATA{FileHandle of source, ByteCount,
  SourceFileOffset, TargetFileOffset}` — range-granular, so the existing
  anchor flow (decide → plan → execute) maps without semantic change;
  only the execute call differs from FIDEDUPERANGE.
- **ReFS alignment**: block clone requires offsets aligned to the ReFS
  clone granularity (verify the value at implementation time; the
  pipeline already aligns to filesystem block size, which on ReFS is the
  same order) — verify, don't assume.
- **NTFS and everything else**: `Unsupported` skip (the ioctl returns
  STATUS_NOT_SUPPORTED / ERROR_NOT_SUPPORTED → mapped to the existing
  `SkipReason::Unsupported`).
- **Extent discovery** (for the plan's alignment): same
  `FSCTL_GET_RETRIEVAL_POINTERS` as §3.2.
- **The hashfile and cache** (rusqlite bundled) work on Windows as-is.

## 4. Prerequisite refactor: cfg-split of fs-core

`fs-core/src/fs/` splits into:

```
fs-core/src/fs/
├── mod.rs        # shared: Extent, ExtentFlags, flag constants,
│                 # FsBackend contract, capability types (portable)
├── ffi.rs        # Linux-only today → becomes ffi/linux.rs under
│                 # #[cfg(target_os = "linux")]
├── os/{linux,macos,windows}.rs  # per-OS backend implementations
```

- Linux behavior is unchanged; the existing test suite is the regression
  net (this refactor ships before any new platform code).
- Portable subsystems walk (`walkdir`), zero-scan, decision predicates,
  the SQLite cache, and reporting move out from under Linux-only cfgs.
- Platform gates join CI-prep: `cargo check --target <triple>` for
  aarch64-apple-darwin and x86_64-pc-windows-gnu must pass on every
  change to fs-core (no target toolchain needed for `check`).

## 5. Testing

- **Linux**: existing suites remain the regression net; nothing changes.
- **macOS (owner's Mac)**: native build (`cargo build` + `cargo test`);
  live smoke per the fsparse spec §3 shape — synthetic file with zero
  runs, holes appear, `du` drops, content/size unchanged; probe verdict
  per volume; a run over an unsupported volume skips cleanly.
- **Windows (Vagrant + libvirt)**: `vagrant-libvirt` provider with a
  Windows box (e.g. `gusztavvargadr/windows-*`; licensing is the owner's);
  the lean loop is **cross-compile on the Linux host**
  (`cargo build --target x86_64-pc-windows-gnu`) and copy the exe into
  the guest over the Vagrant share/ssh — no MSVC toolchain needed in the
  guest for the GNU target. Fixtures: NTFS (system/primary volume) and a
  ReFS volume (Server box, or Dev Drive on Windows 11 — ReFS with block
  cloning as a first-class feature). Smoke mirrors the macOS list.
- **The KNOWN-ISSUES testing rule** (positive tests proven able to fail)
  applies to all new platform tests.

## 6. Documentation

README gains an "Operating systems" section: the per-tool per-OS matrix
(§1), the ReFS requirement for fsdedup-Windows, the macOS APFS notes
(SEEK_HOLE availability), the Vagrant loop for Windows testing, and the
wave-2 preview.

## 7. Wave 2 (recorded, not built)

- **fscompress on Windows**: `FSCTL_SET_COMPRESSION` (LZNT1) + rewrite
  under the compression attribute; same swap-safety analysis as Linux
  (the copy-swap path is portable once the per-OS file ops exist).
- **fscompress on macOS**: decmpfs xattr + compressed resource fork
  (zlib/lzfse/lzvn — the afsctool mechanism); its own sizable spec.
- **fsdedup on macOS (whole-file mode)**: identical-file detection →
  `clonefile` + rename swap; a different decision layer (whole-file
  identity, not anchors) sharing the report and cache; its own spec.

## 8. Explicit non-goals (v1)

fsdedup on NTFS/macOS-range; fscompress on any non-Linux OS; SMB/network
volumes; CI runners (local VM/Mac loops only); installers/packages;
fat/exFAT support; changing any Linux behavior.
