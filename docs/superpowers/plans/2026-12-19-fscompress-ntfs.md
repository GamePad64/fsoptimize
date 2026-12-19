# fscompress NTFS Compression Implementation Plan (Windows LZNT1/WOF, Linux ntfs3 LZNT1)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give fscompress two new routes — Windows NTFS (LZNT1 via `FSCTL_SET_COMPRESSION`, WOF via `FSCTL_SET_EXTERNAL_BACKING`) and Linux ntfs3 (LZNT1 via the copy-swap rewrite with the `system.ntfs_attrib` flag) — behind the existing `Kind`/`Backend` dispatch, per spec `docs/superpowers/specs/2026-12-19-fscompress-windows-ntfs-design.md`.

**Architecture:** Routing stays empirical (per-volume probe on a scratch file, never an allowlist). `fskind::Kind` gains `Ntfs`; a new cfg-gated `fscompress/src/windows.rs` implements `Backend` with two ioctl routes (the Windows kernel compresses for us — no userspace codec on Windows); on Linux the existing copy-swap machinery gets a flag-setter hook so ntfs3 compresses on write. `--algo` gains `lznt1|xpress4k|xpress8k|xpress16k|lzx`; NTFS without `--algo` skips `algo-required-ntfs` (the two mechanisms are too different to default).

**Tech Stack:** Rust 2021; existing `rustix` (Linux) and `windows-sys 0.61` (Windows, feature set extended); NO new runtime dependencies — ms-compress is NOT needed (the Windows kernel compresses WOF itself, spec §4.2); xattr crate already present under cfg(unix).

**Spec:** `docs/superpowers/specs/2026-12-19-fscompress-windows-ntfs-design.md`

## Global Constraints

- All new comments, doc comments, commit messages: **American English**.
- Linux behavior on non-NTFS filesystems is **byte-for-byte unchanged**: the existing suite is the regression net for every task.
- Platform gates every task: `cargo check --target x86_64-pc-windows-gnu --workspace`, `cargo check --target aarch64-apple-darwin --workspace`, `cargo check --workspace` (Linux), plus `cargo test --workspace` on Linux.
- No new runtime crate dependencies. (`xpress-huffman` may join as dev-dependency in the Windows-live-checklist task only if fixtures are generated there; not committed by default.)
- Windows constants verified against windows-sys 0.61.2 sources and winioctl.h; every arithmetic struct layout pinned with const-asserts (os-port plan verification-first rule, spec §2.2).
- Loud-skip rule: unsupported volume/mechanism → named skip reason in the report; never silent success, never a fabricated byte delta.
- Live-verified gotcha (spec §2 fact 4): on ntfs3, `st_blocks` reports allocated == logical even for compressed files — allocated-delta metrics on NTFS MUST NOT use `st_blocks`/`allocated_bytes`; Linux NTFS reports success without a byte delta (report key `compressed-no-delta`), Windows uses `GetCompressedFileSizeW` / `FileStandardInfo`.
- ntfs3 magic is `0x7366746e` (ASCII "ntfs"), **not** 0x5346544E (that is the old read-only ntfs driver). Verified live via `stat -f` on a mounted ntfs3 volume.
- Environment: per-session `--build-dir`/CARGO_BUILD_BUILD_DIR; no `cargo fmt` outside touched files.

## Review Focus

1. **Metric honesty** — a run on ntfs3 where the kernel compressed nothing (pre-6.15 kernel, or random data) must NOT report released bytes. Pinned by Task 5's probe-math test and Task 6's no-delta report test.
2. **No default mechanism on NTFS** — `--algo` absent on NTFS skips with `algo-required-ntfs`; never silently picks LZNT1 or WOF. Pinned in Task 2's routing tests.
3. **Idempotency** — a second run over compressed files reports `already-compressed`, regardless of which mechanism compressed them. Pinned in Task 4 (Windows decision logic) and Task 5 (Linux decision tests).
4. **Linux non-NTFS regression** — the btrfs defrag and copy-swap routes must be untouched by the flag-hook refactor. Pinned by the full suite in every task's verification step.
5. **WOF on non-NTFS / ReFS** — loud skip naming the volume, never an ioctl error surfaced as `io-error`. Pinned in Task 4's verdict-mapping tests.

---

### Task 1: `--algo` parsing — new algorithm names

**Files:**
- Modify: `crates/fscompress/src/cli.rs` (the `Algo` enum, `AlgoError::Unknown` message, `parse_algo` table)
- Test: `crates/fscompress/src/cli.rs` (existing `parse_algo` test module — find it with `grep -n "mod tests" crates/fscompress/src/cli.rs`)

**Interfaces:**
- Produces: `Algo::{Lznt1, Xpress4k, Xpress8k, Xpress16k, Lzx}` (all level-less — `parse_algo("lznt1:9")` returns `LevelNotAllowed`), `Algo` remains `Copy+Eq`.
- Produces: `impl Algo { pub fn name(self) -> &'static str }` returning `"lznt1"`, `"xpress4k"`, `"xpress8k"`, `"xpress16k"`, `"lzx"`, `"zstd"`, `"zlib"`, `"lzo"` — used by later tasks for report keys and debug output.
- Unchanged: `Zstd (-15..=15)`, `Zlib (1..=9)`, `Lzo` parsing.

- [ ] **Step 1: Write the failing tests** (in the existing tests module of `cli.rs`):

```rust
#[test]
fn ntfs_algorithms_parse_without_level() {
    for (s, want) in [
        ("lznt1", Algo::Lznt1),
        ("xpress4k", Algo::Xpress4k),
        ("xpress8k", Algo::Xpress8k),
        ("xpress16k", Algo::Xpress16k),
        ("lzx", Algo::Lzx),
    ] {
        let (algo, level) = parse_algo(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        assert_eq!(algo, want);
        assert_eq!(level, None, "{s} takes no level");
    }
}

#[test]
fn ntfs_algorithms_reject_levels() {
    for s in ["lznt1:9", "xpress8k:3", "lzx:1"] {
        assert!(
            matches!(parse_algo(s), Err(AlgoError::LevelNotAllowed { .. })),
            "{s} must be rejected as level-taking"
        );
    }
}

#[test]
fn algo_name_roundtrips() {
    for (algo, name) in [
        (Algo::Lznt1, "lznt1"),
        (Algo::Xpress4k, "xpress4k"),
        (Algo::Xpress8k, "xpress8k"),
        (Algo::Xpress16k, "xpress16k"),
        (Algo::Lzx, "lzx"),
        (Algo::Zstd, "zstd"),
        (Algo::Zlib, "zlib"),
        (Algo::Lzo, "lzo"),
    ] {
        assert_eq!(algo.name(), name);
    }
}

#[test]
fn unknown_message_names_the_new_set() {
    let err = parse_algo("brotli").unwrap_err();
    assert!(err.to_string().contains("lznt1"), "message: {err}");
}
```

- [ ] **Step 2: Run tests, verify failure** — `cargo test -p fscompress parse_algo` (and the new tests by name). Expected: FAIL — no variants `Lznt1`/`Xpress4k`/... and no `name` method.

- [ ] **Step 3: Implement** — extend the enum and table:

```rust
pub enum Algo {
    Zstd,
    Zlib,
    Lzo,
    Lznt1,
    Xpress4k,
    Xpress8k,
    Xpress16k,
    Lzx,
}

impl Algo {
    /// The `--algo` spelling, for report keys and messages.
    pub fn name(self) -> &'static str {
        match self {
            Algo::Zstd => "zstd",
            Algo::Zlib => "zlib",
            Algo::Lzo => "lzo",
            Algo::Lznt1 => "lznt1",
            Algo::Xpress4k => "xpress4k",
            Algo::Xpress8k => "xpress8k",
            Algo::Xpress16k => "xpress16k",
            Algo::Lzx => "lzx",
        }
    }
}
```

  In `parse_algo`'s match add (all `None` ranges):

```rust
        "lznt1" => (Algo::Lznt1, None),
        "xpress4k" => (Algo::Xpress4k, None),
        "xpress8k" => (Algo::Xpress8k, None),
        "xpress16k" => (Algo::Xpress16k, None),
        "lzx" => (Algo::Lzx, None),
```

  and update the `Unknown` error text to `expected zstd, zlib, lzo, lznt1, xpress4k, xpress8k, xpress16k or lzx`.

- [ ] **Step 4: Run tests** — `cargo test -p fscompress`. Expected: all PASS (including pre-existing algo tests).

- [ ] **Step 5: Commit** — `git commit -m "feat(fscompress): NTFS algorithm names in --algo (lznt1, xpress*, lzx)"`

### Task 2: Routing — `Kind::Ntfs`, detection, and the skip table

**Files:**
- Modify: `crates/fscompress/src/fskind.rs` (Kind variant, Linux magic table, off-Linux arm)
- Modify: `crates/fscompress/src/run.rs` (`algo_rejection`, `process_one` skip flow — only the routing lines)
- Test: `crates/fscompress/src/fskind.rs` (unit tests on `from_magic`), `crates/fscompress/src/run.rs` (if `algo_rejection` is testable as a pure function — it is)

**Interfaces:**
- Consumes: Task 1's `Algo` and `Algo::name()`.
- Produces: `Kind::Ntfs`; `#[cfg(target_os = "linux")] const NTFS3_MAGIC: i64 = 0x7366746e;` in the existing magic table with a comment citing the live verification (`stat -f` prints `0x7366746e` on a mounted ntfs3 volume; 0x5346544E is the OLD read-only ntfs driver — do not use it).
- Produces: `fn algo_rejection(kind: Kind, algo: &Algo) -> Option<(&'static str, SkipKind)>` — signature CHANGES from `(kind)` to `(kind, algo)`: per-algorithm rejection (NTFS rejects everything except `lznt1` on Windows; everything except `lznt1` is rejected on Linux-ntfs3 too; WOF algorithms rejected on Linux). `None` = the FS accepts this algo.
- Produces: skip reasons `"algo-required-ntfs"` (no `--algo` on NTFS), `"algo-rejected-ntfs"` with remedy text naming the accepted algorithms.

- [ ] **Step 1: Write failing tests** in `fskind.rs`:

```rust
#[test]
fn ntfs3_magic_maps_to_ntfs() {
    // Live-verified: stat -f on a mounted ntfs3 volume prints 0x7366746e
    // (ASCII "ntfs"). 0x5346544E is the old read-only ntfs driver.
    assert_eq!(Kind::from_magic(0x7366746e), Kind::Ntfs);
    #[cfg(target_os = "linux")]
    assert_eq!(Kind::from_magic(0x5346544e), Kind::Other);
}
```

  and in `run.rs` (next to `algo_rejection`):

```rust
#[test]
fn ntfs_without_algo_is_rejected_at_routing() {
    // The orchestrator checks algo presence separately; the table itself
    // must reject every named algo on the wrong platform.
    assert!(algo_rejection(Kind::Ntfs, &Algo::Xpress8k).is_some(), "WOF has no Linux route");
    assert!(algo_rejection(Kind::Ntfs, &Algo::Lzx).is_some());
    assert!(algo_rejection(Kind::Ntfs, &Algo::Zstd).is_some());
    assert!(algo_rejection(Kind::Ntfs, &Algo::Lznt1).is_none());
    assert!(algo_rejection(Kind::Zfs, &Algo::Lznt1).is_some());
    assert!(algo_rejection(Kind::Btrfs, &Algo::Lznt1).is_some());
}

#[test]
fn zfs_bcachefs_reject_ntfs_algorithms_with_remedy() {
    let (reason, _) = algo_rejection(Kind::Zfs, &Algo::Xpress4k).unwrap();
    assert!(reason.contains("xpress4k"));
}
```

- [ ] **Step 2: Verify failure** — `cargo test -p fscompress ntfs`. Expected: FAIL (`Kind::Ntfs` undefined, arity mismatch).

- [ ] **Step 3: Implement**:

  `fskind.rs`: add `Ntfs` to `Kind`, add `NTFS3_MAGIC: i64 = 0x7366746e` (Linux-cfg, cited) to the magic table and its match arm. Off-Linux `detect` keeps answering `Other` EXCEPT Windows, which adds (spec §3):

```rust
#[cfg(target_os = "windows")]
pub fn detect(path: &Path) -> io::Result<Kind> {
    // Empirical name check first; the per-volume capability probe runs
    // later, on the scratch file (Task 4). "NTFS" only: ReFS, exFAT, FAT
    // answer their own names and stay Other -> unsupported-fs.
    match fs_core::fs::os::windows::fs_type_name(path)?.as_str() {
        "NTFS" => Ok(Kind::Ntfs),
        _ => Ok(Kind::Other),
    }
}
```

  `run.rs`: change `algo_rejection` to `(kind, algo)` per the table in the Interfaces block; the NTFS rejection reason string embeds `algo.name()` (e.g. `"algo-rejected-ntfs-xpress8k (remedy: run on Windows, or use --algo lznt1)"`). Update the single call site in `process_one` to pass `&cfg.algo...0` — AND add the new `algo-required-ntfs` check right beside it:

```rust
    // NTFS carries two mutually exclusive mechanisms (spec §2 fact 1):
    // no default — an explicit --algo is the routing decision.
    if kind == Kind::Ntfs && cfg.algo.is_none() {
        tracing::warn!(path = %entry.path.display(), "NTFS needs an explicit --algo (lznt1, or xpress4k|xpress8k|xpress16k|lzx on Windows)");
        return skip("algo-required-ntfs");
    }
```

- [ ] **Step 4: Verify** — `cargo test -p fscompress` PASS; three-target gates PASS (`cargo check --target x86_64-pc-windows-gnu --workspace`, `cargo check --target aarch64-apple-darwin --workspace`, `cargo check --workspace`).

- [ ] **Step 5: Commit** — `git commit -m "feat(fscompress): route NTFS (Kind::Ntfs) with per-algorithm rejection table"`

### Task 3: Windows backend — LZNT1 route (`FSCTL_SET_COMPRESSION`)

**Files:**
- Create: `crates/fscompress/src/windows.rs` (cfg-gated module: probe, verdict mapping, the `NtfsBackend`)
- Modify: `crates/fscompress/src/lib.rs` (`#[cfg(target_os = "windows")] pub mod windows;`)
- Modify: `crates/fscompress/src/run.rs` (`backend_for` gains a Windows arm: `Kind::Ntfs => &windows::NTFS_BACKEND`, other kinds stay `Other`-skip)
- Modify: `crates/fs-core/src/fs/os/windows.rs` (add `set_compression` + `compressed_size` primitives near `set_sparse`/`zero_data`, citing winioctl.h; add the needed windows-sys features if the build says they are missing)
- Test: `crates/fscompress/src/windows.rs` (decision/verdict unit tests, Linux-runnable logic separated into pure functions)

**Interfaces:**
- Consumes: fs-core `PlatformBackend` (`open_rw`, `file_id`, `extents`), `fs_core::fs::os::windows::{fs_type_name, device_io_control, classify_ioctl, IoctlOutcome}` — check exact names with `grep -n "pub fn\|pub enum\|pub struct" crates/fs-core/src/fs/os/windows.rs`.
- Produces: `pub static NTFS_BACKEND: NtfsBackend;` implementing `Backend::process_file` per `FileCtx`/`Outcome` (crate types, `run.rs`).
- Produces in fs-core: `pub fn set_compression(file: &File, format: u16) -> io::Result<()>` (FSCTL_SET_COMPRESSION, input is a `u16` compression state — winioctl.h: `FSCTL_SET_COMPRESSION` takes a USHORT; `COMPRESSION_FORMAT_LZNT1 = 2`, `COMPRESSION_FORMAT_NONE = 0` — define these consts locally with a source citation, windows-sys does not export them) and `pub fn compressed_file_size(file: &File) -> io::Result<u64>` (`GetCompressedFileSizeW` wrapper — opens by handle is NOT available; take `&Path` instead: `pub fn compressed_file_size(path: &Path) -> io::Result<u64>`).
- Pure logic (unit-testable off-Windows, `#[cfg(any(target_os = "windows", test))]`): `fn lznt1_verdict(attr_has_compressed: bool) -> Outcome` (true → `AlreadyCompressed`) and the skip-kind mapping.

- [ ] **Step 1: Write failing unit tests** (pure logic only, they run on Linux):

```rust
#[test]
fn lznt1_already_compressed_by_attribute() {
    assert!(matches!(lznt1_verdict(true), Outcome::AlreadyCompressed));
    assert!(matches!(lznt1_verdict(false), Outcome::Compressed { .. } | Outcome::RewriteNeeded));
}
```

  (Adjust the second assertion to whatever state machine shape Step 3 lands on — the test pins only that `false` does NOT map to `AlreadyCompressed`.)

- [ ] **Step 2: Verify failure** — `cargo check -p fscompress` FAILS on Windows target only for module presence; on Linux the pure tests fail (`lznt1_verdict` undefined).

- [ ] **Step 3: Implement fs-core primitives** (`windows.rs` in fs-core, near the existing ioctl helpers — follow the module's existing citation style):

```rust
/// Compression states for `FSCTL_SET_COMPRESSION` (winioctl.h
/// `_COMPRESSION_FORMAT`): the input is a USHORT.
pub const COMPRESSION_FORMAT_NONE: u16 = 0;
pub const COMPRESSION_FORMAT_DEFAULT: u16 = 1;
pub const COMPRESSION_FORMAT_LZNT1: u16 = 2;

/// `FSCTL_SET_COMPRESSION` (winioctl.h): input `USHORT` compression
/// state, in-place; ntfs.sys recompresses the file's $DATA.
pub fn set_compression(file: &File, format: u16) -> io::Result<()> {
    let res = unsafe {
        device_io_control(
            file,
            FSCTL_SET_COMPRESSION, // 0x009C0640, windows-sys Ioctl feature
            std::ptr::from_ref(&format).cast(),
            size_of::<u16>() as u32,
            std::ptr::null_mut(),
            0,
        )
    };
    set_done(res).map_err(|e| classify_ioctl("FSCTL_SET_COMPRESSION", e))
}

/// Physical (compressed) size of a file on disk — `GetCompressedFileSizeW`
/// (fileapi.h). The NTFS analog of what `st_blocks` reports on Linux;
/// on compressed files it is BELOW `metadata().len()`.
pub fn compressed_file_size(path: &Path) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
    let wide = to_wide_path(path); // reuse the existing volume_root/to_wide helper style
    let mut high: u32 = 0;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((high as u64) << 32 | low as u64)
}
```

  Match the file's existing helper names (`to_wide_path` may be named differently — grep first). Extend the `windows-sys` feature list in fs-core's Cargo.toml only if the build errors demand it (expected: `Win32_Storage_FileSystem` already covers `GetCompressedFileSizeW`; `FSCTL_SET_COMPRESSION` is in `Win32_System_Ioctl`, already enabled).

- [ ] **Step 4: Implement `windows.rs` in fscompress** — `NtfsBackend::process_file` flow (spec §4.1):
  1. Attribute check: `GetFileAttributesW` (via std: `std::fs::metadata(path)?.file_type()` does NOT carry the compressed bit on Windows — use `windows_sys::Win32::Storage::FileSystem::GetFileAttributesW`) → `FILE_ATTRIBUTE_COMPRESSED` set → `Ok(Outcome::AlreadyCompressed)`.
  2. `decide::plan(&ctx.extents, algo.is_some(), ctx.skip_shared)` — same decision layer as the Linux backends (`Already` → `AlreadyCompressed`, `SkipShared` → `Skipped(Shared)`).
  3. `dry_run` → `Outcome::Compressed { allocated_before == allocated_after == compressed_file_size(&ctx.path)?, .. }` (the report phrases it "would compress"; spec §Outcome docs).
  4. Real run: `fs_core::fs::os::windows::set_compression(&ctx.file, COMPRESSION_FORMAT_LZNT1)?`; on `ErrorKind::Unsupported`-classified errors → `Ok(Outcome::Skipped(CompressionUnsupported))` (the volume refused: loud skip, spec loud-skip rule).
  5. Metrics: `allocated_before = compressed_file_size(&ctx.path)?` taken BEFORE the ioctl, `allocated_after` after; `unshared = decide::shared_bytes(&ctx.extents)` (the in-place ioctl does not privatize sharing — keep 0 semantics consistent with the btrfs route: it rewrites in place too; document in a comment which one applies and why).

- [ ] **Step 5: Verify** — pure tests PASS on Linux: `cargo test -p fscompress`; gates: `cargo check --target x86_64-pc-windows-gnu -p fscompress` PASS (this is the first Windows-only module — mingw link proves the new fs-core symbols), macOS gate unaffected, `cargo test --workspace` PASS.

- [ ] **Step 6: Commit** — `git commit -m "feat(fscompress): Windows NTFS LZNT1 route via FSCTL_SET_COMPRESSION"`

### Task 4: Windows backend — WOF route (`FSCTL_SET_EXTERNAL_BACKING`)

**Files:**
- Modify: `crates/fscompress/src/windows.rs` (extend `NtfsBackend::process_file` dispatch by algo; WOF branch)
- Modify: `crates/fs-core/src/fs/os/windows.rs` (`set_external_backing`, `reparse_tag` primitives)
- Test: `crates/fscompress/src/windows.rs` (pure routing tests), fs-core const-asserts

**Interfaces:**
- Consumes: Task 3's `NtfsBackend` shape and fs-core ioctl helpers.
- Produces in fs-core:

```rust
/// WOF file-compression provider (winioctl.h / wof.h): version 1 of the
/// external-file protocol; the provider id and GUID live in WOF docs.
pub const WOF_CURRENT_VERSION: u32 = 1;
// windows-sys exports WOF_PROVIDER_FILE (2); the FILE provider GUID is
// {B83B7E72-3E96-4E74-AAD7-9D981D1B67FF} but the SET_EXTERNAL_BACKING
// input uses the provider NUMBER, not the GUID — cite wof.h.
pub const FILE_EXTERNAL_BACKING_ALGO_XPRESS4K: u32 = 0;
pub const FILE_EXTERNAL_BACKING_ALGO_XPRESS8K: u32 = 1;
pub const FILE_EXTERNAL_BACKING_ALGO_XPRESS16K: u32 = 2;
pub const FILE_EXTERNAL_BACKING_ALGO_LZX: u32 = 3;
```

  (Verify all four against `wof.h` / windows-SDK headers before merge; discrepancy resolves IN FAVOR OF THE HEADERS, reported to the lead.)

```rust
/// `FSCTL_SET_EXTERNAL_BACKING`: input
/// [WOF_EXTERNAL_FILE_ID { FileId: FILE_ID_128 }] followed by
/// [WOF_FILE_COMPRESSION_INFO_V1 { Algorithm, Flags }]. The FileId comes
/// from GetFileInformationByHandleEx(FileIdInfo/FILE_ID_INFO) — NOT the
/// object-ID API. Windows compresses the file itself (spec §4.2).
pub fn set_external_backing(file: &File, algorithm: u32) -> io::Result<()>

/// The file's reparse tag (0 = not a reparse point) —
/// GetFileInformationByHandleEx(FileAttributeTagInfo).
pub fn reparse_tag(file: &File) -> io::Result<u32>
```

  Layout const-asserts (verification-first rule):

```rust
const _: () = assert!(size_of::<WOF_EXTERNAL_FILE_ID>() == 16);
const _: () = assert!(size_of::<WOF_EXTERNAL_INFO>() == 8);
const _: () = assert!(size_of::<WOF_FILE_COMPRESSION_INFO_V1>() == 8);
```

- Produces in fscompress: the WOF dispatch — `Algo::Xpress4k|8k|16k|Lzx` map to the algorithm consts; `Lznt1` stays on Task 3's route. Pure function `fn wof_algo(algo: Algo) -> Option<u32>` (`Lznt1`/`Zstd`/`Zlib`/`Lzo` → None).

- [ ] **Step 1: Failing tests** (pure):

```rust
#[test]
fn wof_algorithm_mapping() {
    assert_eq!(wof_algo(Algo::Xpress4k), Some(FILE_EXTERNAL_BACKING_ALGO_XPRESS4K));
    assert_eq!(wof_algo(Algo::Xpress8k), Some(FILE_EXTERNAL_BACKING_ALGO_XPRESS8K));
    assert_eq!(wof_algo(Algo::Xpress16k), Some(FILE_EXTERNAL_BACKING_ALGO_XPRESS16K));
    assert_eq!(wof_algo(Algo::Lzx), Some(FILE_EXTERNAL_BACKING_ALGO_LZX));
    assert_eq!(wof_algo(Algo::Lznt1), None);
    assert_eq!(wof_algo(Algo::Zstd), None);
}
```

  And fs-core-side verdict tests: `reparse_tag == IO_REPARSE_TAG_WOF (0x80000017)` → `AlreadyCompressed` (pure mapping test like Task 3's).

- [ ] **Step 2: Verify failure** — `cargo test -p fscompress wof` FAIL (`wof_algo` undefined); `cargo check --target x86_64-pc-windows-gnu -p fscore` FAIL (`set_external_backing` undefined).

- [ ] **Step 3: Implement fs-core** per the Interfaces block. `IO_REPARSE_TAG_WOF` is not exported by windows-sys — define `pub const IO_REPARSE_TAG_WOF: u32 = 0x8000_0017;` with a winioctl.h citation. The `FILE_ID_INFO` fetch: `GetFileInformationByHandleEx(handle, FileIdInfo, ...)` — check windows-sys exports `FileIdInfo` as a `FILE_INFO_BY_HANDLE_CLASS` variant; if the enum is gated behind a feature, extend the fs-core feature list.

- [ ] **Step 4: Implement the WOF branch** in `NtfsBackend::process_file` (spec §4.2 order):
  1. `wof_algo(algo)` None and algo was an NTFS algo → unreachable (routing rejected earlier); keep a defensive `Skipped(AlgoRejected { .. })` arm.
  2. `reparse_tag` == `IO_REPARSE_TAG_WOF` → `AlreadyCompressed`.
  3. `decide::plan` shared/skip gates as Task 3.
  4. `dry_run` → `Compressed` with equal before/after via `FileStandardInfo` allocation — add `pub fn allocated_size(file: &File) -> io::Result<u64>` to fs-core (`FILE_STANDARD_INFO.AllocationSize`) and use it here (WOF placeholder allocation = payload).
  5. Real run: `set_external_backing(&ctx.file, algo_id)?`; `Unsupported`-classified → `Skipped(CompressionUnsupported)`.
  6. Metrics: `allocated_before` from `allocated_size` BEFORE, after AFTER.

- [ ] **Step 5: Verify** — `cargo test -p fscompress` PASS; `cargo check --target x86_64-pc-windows-gnu --workspace` PASS; `cargo test --workspace` PASS.

- [ ] **Step 6: Commit** — `git commit -m "feat(fscompress): Windows WOF route via FSCTL_SET_EXTERNAL_BACKING (xpress4k/8k/16k, lzx)"`

### Task 5: Linux ntfs3 route — flag-setting hook in the copy-swap rewrite

**Files:**
- Modify: `crates/fscompress/src/rewrite/swap.rs` (new Step or pre-step hook — see below)
- Modify: `crates/fscompress/src/run.rs` (`SwapRewriteBackend` dispatch: `Kind::Ntfs` + `Algo::Lznt1` → a flag-set variant of the swap backend; the ntfs3 probe)
- Create: `crates/fscompress/src/ntfs_probe.rs` (the per-volume empirical probe, Linux-only)
- Test: `crates/fscompress/src/ntfs_probe.rs` (probe-math unit tests), `crates/fscompress/src/rewrite/swap.rs` (existing crash tests must stay green)

**Interfaces:**
- Consumes: `swap_rewrite_steps`/`Step` protocol (crate-internal), `xattr::set` (already a cfg(unix) dependency).
- Produces: `pub fn set_ntfs_compressed_flag(path: &Path) -> io::Result<()>` — `xattr::set(path, "system.ntfs_attrib", &0x800u32.to_ne_bytes())`. NOTE the live-verified format: ntfs3 accepts a 4-byte native-endian (little-endian on x86) u32; if a live test shows it wants ASCII hex, adjust with a citation comment. (Verification-first: the live session used `struct.pack('<I', 0x800)` — little-endian u32 — successfully.)
- Produces: probe function `pub fn ntfs3_supports_compress(dir: &Path) -> io::Result<bool>` — scratch empty file, set flag, write ~1 MiB of compressible data, read back + hash-compare, then measure REAL compression. Measurement (spec §5): compare `st_blocks`-based allocation of a FLAGGED write vs an UNFLAGGED control write of the same bytes in the same dir; ntfs3 < 6.15 writes both full-size → false. (st_blocks equality between the two files is the discriminator; content identity verified by hash.)
- Produces in `run.rs`: `Kind::Ntfs` on Linux routes to a swap-backend variant whose pipeline is: probe (once, cached in a `OnceLock`) → `decide` (unchanged) → `swap_rewrite` with the flag hook. Files where the decision says `Rewrite` but the probe said no → `Skipped(CompressionUnsupported)` with a warn naming the kernel-version requirement.

- [ ] **Step 1: Failing tests** (pure probe math — split `ntfs3_supports_compress` so the arithmetic is testable):

```rust
#[test]
fn probe_discriminates_compressing_from_not() {
    // flagged_alloc, control_alloc, logical
    assert!(probe_verdict(256 * 512, 2048 * 512, 1024 * 1024), "flagged write shrank");
    assert!(!probe_verdict(2048 * 512, 2048 * 512, 1024 * 1024), "both full-size: no compression");
    assert!(!probe_verdict(2048 * 512, 256 * 512, 1024 * 1024), "control smaller than flagged: nonsense, reject");
}

#[test]
fn flag_bytes_are_little_endian_u32() {
    let want = [0x00, 0x08, 0x00, 0x00]; // 0x800 LE
    assert_eq!(flag_value_bytes(), want);
}
```

- [ ] **Step 2: Verify failure** — `cargo test -p fscompress probe` FAIL.

- [ ] **Step 3: Implement** — `ntfs_probe.rs` with `flag_value_bytes()`, `probe_verdict(flagged: u64, control: u64, logical: u64) -> bool` (`flagged < control` and `flagged < logical`), `set_ntfs_compressed_flag`, and `ntfs3_supports_compress` doing the scratch dance with `tempfile` (already a dependency). In `swap.rs`: extend `swap_rewrite` with a flag-setting variant — cleanest shape per the existing protocol: add `Step::FlagSet` between `TempCreated` and `Cloned` ONLY when a flag-setter is supplied; change `swap_rewrite` signature to `swap_rewrite_with(orig, data_ranges, dry_run, pre_flags: Option<&dyn Fn(&Path) -> io::Result<()>>)` and keep `swap_rewrite` as the `None` wrapper (the crash tests exercise `ALL_STEPS` — update the array and its tests: the new step runs on the empty temporary before the clone, a crash there leaves only the temp, contract unchanged).

- [ ] **Step 4: Wire the backend** in `run.rs`:

```rust
#[cfg(target_os = "linux")]
struct NtfsSwapBackend;

#[cfg(target_os = "linux")]
impl Backend for NtfsSwapBackend {
    fn process_file(&self, ctx: &FileCtx) -> io::Result<Outcome> {
        // decision first (Already/SkipShared identical to SwapRewriteBackend)
        match decide::plan(&ctx.extents, ctx.algo.is_some(), ctx.skip_shared) {
            Decision::Already => return Ok(Outcome::AlreadyCompressed),
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Rewrite => {}
        }
        // ntfs3 metric gotcha (spec §2 fact 4): st_blocks stays constant
        // across a compressed rewrite on ntfs3 — report without a delta.
        let allocated_before = allocated_bytes(&ctx.file.metadata()?);
        if !ntfs_probe::ntfs3_supports_compress_cached(parent_dir_of(&ctx.path)) {
            return Ok(Outcome::Skipped(SkipKind::CompressionUnsupported));
        }
        let ranges = decide::data_ranges(&ctx.extents);
        crate::rewrite::swap::swap_rewrite_with(
            &ctx.path,
            &ranges,
            ctx.dry_run,
            Some(&|p: &Path| ntfs_probe::set_ntfs_compressed_flag(p)),
        )?;
        Ok(Outcome::Compressed {
            logical: ctx.size,
            allocated_before,
            allocated_after: allocated_before, // no delta available on ntfs3
            unshared: decide::shared_bytes(&ctx.extents),
        })
    }
}
```

  And route in `backend_for`: `Kind::Ntfs => &NtfsSwapBackend` (Linux cfg). The report layer must mark this outcome's delta as uninformative — emit report key `compressed-no-delta` for NTFS: check how `Counted::Rewritten` feeds the report section of `run.rs` and add a per-kind tag (simplest: `Counted::Rewritten` gains `delta_known: bool`; NTFS sets false; the report prints the file under `compressed (no size delta available on ntfs3)` instead of a byte figure — grep `Counted::Rewritten` in the report formatter for the exact site).

- [ ] **Step 5: Live ntfs3 harness test** (Linux-only, root-gated like the btrfs appliance tests — `FSCOMPRESS_ALLOW_NO_NTFS` env skips):

```rust
// In ntfs_probe.rs tests, #[ignore]-style gated:
// setup: truncate 64M image, mkfs.ntfs -f, losetup, mount -t ntfs3 (pkexec)
// file: 1 MiB of 'A'; run the flag+swap pipeline; verify:
//   - content hash unchanged, size unchanged
//   - getfattr system.ntfs_attrib == 0x800 (or 0x820 with archive)
//   - st_blocks-based assertion SKIPPED (the metric gotcha) — instead
//     verify via `ntfsinfo` absence: skip this assertion in CI, it is
//     covered by the Windows live checklist and the manual harness.
```

  Keep this test skippable and cheap: gate on `FSCOMPRESS_NTFS_TEST_DIR` (an already-mounted ntfs3 dir); absent → eprintln-skip (same convention as `FSDEDUP_TEST_DIR`).

- [ ] **Step 6: Verify** — `cargo test --workspace` PASS (full regression net: swap crash tests, btrfs live tests with appliance envs, decision tests); three-target gates PASS; the live harness test PASSes against `/tmp/ntfs-mnt` when mounted (loop0 is already set up on this machine — the plan executor can mount it with pkexec).

- [ ] **Step 7: Commit** — `git commit -m "feat(fscompress): Linux ntfs3 LZNT1 route — copy-swap with the compressed-flag hook"`

### Task 6: Report keys, README matrix, and the fsoptimize composition note

**Files:**
- Modify: `crates/fscompress/src/run.rs` (report formatter: new skip keys + `compressed-no-delta`)
- Modify: `README.md` (OS matrix rows for fscompress; the two live-verified facts cited)
- Test: existing report tests in `run.rs` (extend the formatter tests)

**Interfaces:**
- Consumes: everything above.
- Produces: report keys `algo-required-ntfs`, `algo-rejected-ntfs-*`, `compressed-no-delta`, plus the existing `unsupported-fs` covering non-NTFS on Windows/macOS.

- [ ] **Step 1: Failing report-format tests** — find the formatter tests with `grep -n "fn report\|mod tests" crates/fscompress/src/run.rs`; add:

```rust
#[test]
fn ntfs_skip_keys_render_with_names() {
    // algo-required-ntfs renders with the accepted-algorithm list;
    // compressed-no-delta renders without a byte figure.
}
```

  (fill the assertions to the existing formatter test style — match how `algo-rejected-zfs` is asserted today.)

- [ ] **Step 2: Verify failure, implement the format strings, verify PASS.**

- [ ] **Step 3: README** — update the fscompress row of the OS matrix (README.md line ~29) and the fscompress section: NTFS on Windows (`--algo lznt1`, `--algo xpress4k|xpress8k|xpress16k|lzx`; explicit algo required — no default), Linux ntfs3 ≥ 6.15 (`--algo lznt1` via copy-swap; no size delta in the report — `st_blocks` does not see NTFS compression), ReFS/exFAT/FAT loud skips, macOS NTFS unsupported. Cite the two live facts (mutual exclusivity; WOF compressed by the kernel).

- [ ] **Step 4: Verify** — full suite, three-target gates, `cargo build --release` (Linux).

- [ ] **Step 5: Commit** — `git commit -m "docs+report: fscompress NTFS matrix, algo-required-ntfs, no-delta reporting"`

### Task 7: Windows live checklist on the VM (manual, executes last)

**Files:** none (verification only; checklist recorded in the task report)

**Interfaces:** Consumes: the built `fsoptimize.exe`/`fscompress` binaries from the cross build; the win11 VM at 192.168.122.58 (SSH key auth already works).

- [ ] **Step 1:** `cargo build --release --target x86_64-pc-windows-gnu -p fscompress -p fsoptimize`; scp the binaries to the VM.
- [ ] **Step 2:** LZNT1 checklist: fixture with compressible content → `--algo lznt1` → attribute compressed (`attrib` / `compact /q`), `GetCompressedFileSize`-visible shrink, content hash identical, second run `already-compressed`.
- [ ] **Step 3:** WOF checklist: `--algo xpress8k` → `compact /q` reports XPRESS8K, file readable, hash identical; `--algo lzx` likewise (Phase 3 gate: if lzx fails the probe, record the finding — do not force).
- [ ] **Step 4:** Loud-skip checklist: ReFS/exFAT volume (create a small VHDx if ReFS is unavailable — or record NTFS-only findings), FAT→skip; `--algo` absent → `algo-required-ntfs`; `--algo zstd` on NTFS → `algo-rejected-ntfs`.
- [ ] **Step 5:** fsoptimize composition: `fsoptimize.exe -s -c -d --algo lznt1` on the NTFS tree — phases in canonical order, compress phase now active on Windows.
- [ ] **Step 6:** Record findings in the task report; commit any fix-ups they force with `fix(fscompress): ...`.
