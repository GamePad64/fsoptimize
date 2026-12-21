# FS Cohesion Refactor Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Split OS-specific from FS-specific knowledge: per-FS structs in `core/fs/model/` implementing per-tool traits, one `detect()` factory, OS primitives lifted into `core/fs/os/`.

**Architecture:** Three axes — OS primitives (`core/fs/os/`, platform numbers), FS models (`core/fs/model/<fs>.rs`, dialect knowledge implementing per-tool traits), tool logic (orchestration, knows neither). Single dependency arrow tools → core. All `#[cfg(target_os)]` selection converges into the factory and `os/` modules.

**Tech Stack:** Rust, stable; `rustix` (Linux), `libc` (macOS, cfg-gated), `windows-sys` (cfg-gated); existing test suite as regression net.

**Spec:** `docs/superpowers/specs/2026-12-21-fs-cohesion-design.md`

## Global Constraints

- No behavior change on any platform: reports, skip keys, messages byte-for-byte identical (spec §8).
- No new crates; single-crate layout stands.
- `cargo test` green after EVERY task; `cargo check --target aarch64-apple-darwin` and `cargo check --target x86_64-pc-windows-gnu` green after every task that touches cfg-gated code.
- Verification-first discipline (os-port §2.2): every moved ioctl constant re-verified against its header before the move; const-asserts preserved.
- Unsupported = loud skip naming the FS, never silent success (spec §5).
- `None` from a trait's `route()` is the single source of unsupported skips.
- sparse stays probe-first: the empirical `PunchSupport` verdict remains the truth source; `SparseFs` is a thin formal seam over it (plan Task 4 note).
- Commit after every task, conventional-commit style (`refactor(core): ...`).

## Review Focus

1. **Unknown filesystem path** (e.g. ext4, xfs): `detect()` must yield `None` routes for every axis → tool reports `unsupported-fs`, never panics. Pinned by Task 1 test `detect_unknown_fs_is_unsupported_everywhere` (needs an unsupported FS at test time — test uses the `FakeBackend`/tmpfs route seam; if tmpfs maps to a Kind, pin with a mock `statfs` seam as the existing `kind.rs` tests do).
2. **Skip-key drift during moves**: every rename/move risks changing a report key like `unsupported-fs` or `compression-unsupported`. Each move task ends with `cargo test` — the existing report tests are the pin; a reviewer must diff any touched user-visible string.
3. **Cross-compilation breakage**: moving `FSCTL_*` into `os/windows.rs` or libcompression into `os/macos.rs` with wrong cfg gates breaks the *other* platform's build in ways Linux tests can't see. Every cfg-touching task runs both `cargo check --target` lines.
4. **dedup macOS whole-file mode regression**: the `engine.rs` cfg_select swap to `ShareFs` must keep the macOS dedup phase routing to the whole-file path. Pinned by Task 11 test `dedup_phase_selects_route_by_granularity` (pure routing test) + existing macOS cfg-gated tests.
5. **ntfs3 probe caching semantics**: moving `ntfs_probe.rs` must preserve the "cache only successful probes, never poison a device on a failed probe" rule (`sparse/probe.rs` precedent, `ntfs_probe.rs` OnceLock). Pinned by Task 8 moving the existing probe tests verbatim.

---

### Task 1: Skeleton — `core/fs/model/` with `detect()` and `DetectedFs`

**Files:**
- Create: `src/core/fs/model/mod.rs`
- Create: `src/core/fs/model/traits.rs`
- Modify: `src/core/fs/mod.rs` (add `pub mod model;`)

**Interfaces:**
- Consumes: `crate::core::fs::kind::Kind` (existing `detect(path) -> Option<Kind>` in `src/core/fs/kind.rs`).
- Produces:
  - `pub struct DetectedFs { pub kind: Option<Kind>, pub compress: Option<&'static dyn CompressFs>, pub share: Option<&'static dyn ShareFs>, pub sparse: Option<&'static dyn SparseFs> }`
  - `pub fn detect(path: &Path) -> DetectedFs`
  - Traits `CompressFs`, `ShareFs`, `SparseFs` (definitions below — later tasks fill implementations).

- [ ] **Step 1: Write the failing test** (in `src/core/fs/model/mod.rs`, `#[cfg(test)]`)

```rust
#[test]
fn detect_unknown_fs_is_unsupported_everywhere() {
    // tmpdir on the test host's FS. If the host FS maps to a Kind,
    // this still passes: no FS model implements any trait yet, so all
    // axes are None regardless of kind.
    let dir = tempfile::tempdir().unwrap();
    let d = super::detect(dir.path());
    assert!(d.compress.is_none());
    assert!(d.share.is_none());
    assert!(d.sparse.is_none());
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test detect_unknown_fs --lib`
Expected: FAIL — module `model` does not exist.

- [ ] **Step 3: Write the skeleton** — `src/core/fs/model/traits.rs`:

```rust
//! The per-tool FS contracts (spec §3). Semantically per-tool, physically
//! in core because the dependency arrow is single: tools → core.

use std::fs::File;
use std::io;
use std::path::Path;

/// Route mechanics for the fscompress tool (spec §3). Variants gain
/// payloads as the compress tasks move their mechanics in.
pub enum CompressRoute { /* filled by Tasks 6-10 */ }
pub trait CompressFs: Sync {
    fn route(&self) -> Option<CompressRoute>;
}

/// Route + granularity for the fsdedup tool (spec §3).
pub enum ShareRoute { /* filled by Tasks 11-12 */ }
pub enum Granularity {
    /// Range-granular sharing with the FS's minimum block.
    Range { min_block: u64 },
    /// Whole-file only.
    WholeFile,
}
pub trait ShareFs: Sync {
    fn route(&self) -> Option<ShareRoute>;
    fn granularity(&self) -> Granularity;
    fn share_range(&self, a: &File, a_off: u64, b: &File, b_off: u64, len: u64) -> io::Result<()>;
    fn clone_file(&self, src: &Path, dst: &Path) -> io::Result<()>;
}

/// Route + alignment for the fsparse tool (spec §3). The empirical
/// `PunchSupport` probe stays the truth source; this trait is the formal
/// seam (plan note, Global Constraints).
pub enum SparseRoute {
    /// Punch holes through the platform's punch primitives.
    PunchHole,
}
pub trait SparseFs: Sync {
    fn route(&self) -> Option<SparseRoute>;
    fn alignment(&self, path: &Path) -> io::Result<u64>;
}
```

`src/core/fs/model/mod.rs`:

```rust
//! Per-FS models (spec §3): one struct per filesystem, implementing the
//! per-tool contracts from [`traits`]. The single factory [`detect`] is
//! the only place cfg selection happens for FS routing.

pub mod traits;

pub use traits::{CompressFs, CompressRoute, Granularity, ShareFs, ShareRoute, SparseFs, SparseRoute};

use std::path::Path;

use crate::core::fs::kind::{self, Kind};

/// What the factory found under `path`. `kind: None` = unknown FS; a
/// per-axis `None` = this FS has no route for that tool.
pub struct DetectedFs {
    pub kind: Option<Kind>,
    pub compress: Option<&'static dyn CompressFs>,
    pub share: Option<&'static dyn ShareFs>,
    pub sparse: Option<&'static dyn SparseFs>,
}

pub fn detect(path: &Path) -> DetectedFs {
    DetectedFs {
        kind: kind::detect(path),
        compress: None,
        share: None,
        sparse: None,
    }
}
```

Add to `src/core/fs/mod.rs`: `pub mod model;`.

- [ ] **Step 4: Run tests, check cross-targets**

Run: `cargo test detect_unknown_fs --lib && cargo check --target aarch64-apple-darwin && cargo check --target x86_64-pc-windows-gnu`
Expected: PASS, both checks green.

- [ ] **Step 5: Commit**

```bash
git add src/core/fs/model src/core/fs/mod.rs
git commit -m "refactor(core): model skeleton — traits + detect() factory"
```

---

### Task 2: sparse — first consumer of the factory

**Files:**
- Modify: `src/sparse/run.rs` (route through `detect()`)
- Modify: `src/sparse/probe.rs` (stays; probe remains truth source)
- Create: `src/core/fs/model/generic.rs` (the "generic punch" model any FS passes the probe on)

**Interfaces:**
- Consumes: `SparseFs`, `SparseRoute`, `DetectedFs` from Task 1; `punch_range` (`sparse/punch.rs:24`); `PunchSupport::supported` (`sparse/probe.rs:51`).
- Produces: `GenericPunch` struct implementing `SparseFs` with `alignment(path)` = `crate::core::fs::os::fs_block_size(path)`; `sparse/run.rs` gate changes from `PunchSupport` alone to `detect(path).sparse.is_some()` AND the cached probe.

**Design note (spec §3 + Global Constraints):** sparse's real verdict comes from the empirical probe. The model's job is only to expose route+alignment through the same seam the other tools use. The probe result gates the actual punch as before.

- [ ] **Step 1: Write the failing test** (in `src/core/fs/model/generic.rs`)

```rust
#[test]
fn generic_punch_reports_punch_hole_route() {
    let g = super::GenericPunch;
    assert!(matches!(g.route(), Some(crate::core::fs::model::SparseRoute::PunchHole)));
}
```

- [ ] **Step 2: Run to verify fail** — `cargo test generic_punch --lib`; expected FAIL (no `generic` module).

- [ ] **Step 3: Implement** `src/core/fs/model/generic.rs`:

```rust
//! The generic-punch model: every filesystem that answers the empirical
//! probe affirmatively can punch holes through the platform primitives
//! (spec §3; sparse stays probe-first — see plan Global Constraints).

pub struct GenericPunch;

impl super::SparseFs for GenericPunch {
    fn route(&self) -> Option<super::SparseRoute> {
        Some(super::SparseRoute::PunchHole)
    }
    fn alignment(&self, path: &std::path::Path) -> std::io::Result<u64> {
        crate::core::fs::os::fs_block_size(path)
    }
}
```

Wire into `detect()`: `sparse: Some(&generic::GenericPunch)` for every *known-or-unknown* path? No — spec §8 forbids behavior change: keep `detect().sparse` populated only when the existing `filesystem_name()` lookup succeeds (mirror `kind::detect`; unknown FS → `None`). The probe still decides per-device.

- [ ] **Step 4: Convert `sparse/run.rs` gate** — replace the direct `PunchSupport` call site where it decides skip-vs-process: first consult `crate::core::fs::model::detect(path).sparse.is_some()`; if `None`, skip `UnsupportedFs` without probing (same skip key `unsupported-fs`); if `Some`, probe as before. Existing `sparse/run.rs` tests must pass unchanged.
- [ ] **Step 5: Run full test suite + cross-checks** (see Global Constraints commands). Expected: green.
- [ ] **Step 6: Commit** — `refactor(sparse): route punch through the model factory`

---

### Task 3: compress — btrfs

**Files:**
- Create: `src/core/fs/model/btrfs.rs` (struct + `CompressFs` impl + `ShareFs` impl)
- Move: mechanics from `src/compress/btrfs.rs` (the defrag-ioctl caller, `src/compress/ffi.rs` ioctl numbers stay in place for now — they are Linux-OS plumbing feeding FS models; a follow-up decision at Task 13 moves them under the model or keeps them as `os/linux` helpers)
- Modify: `src/core/fs/model/mod.rs` (`mod btrfs;` + wire `detect`: on Linux, `Kind::Btrfs` → `compress: Some(&btrfs::Btrfs)`, `share: Some(&btrfs::Btrfs)`)
- Modify: `src/compress/run.rs` + `src/dedup/pipeline.rs` call sites for btrfs to consult the factory instead of FS-type checks

**Interfaces:**
- Consumes: `CompressFs`/`ShareFs` (Task 1), `crate::compress::decide::Decision` (pure logic, stays).
- Produces: `pub struct Btrfs;` with `impl CompressFs` whose `route()` returns `Some(CompressRoute::BtrfsDefrag)`; `impl ShareFs` with `granularity() = Range { min_block: 4096 }` and `share_range` delegating to the existing FIDEDUPERANGE helper in `core/fs/os/linux.rs`.

- [ ] **Step 1: Write failing tests** — move the existing btrfs route-selection tests from `src/compress/btrfs.rs` `#[cfg(test)]` to `src/core/fs/model/btrfs.rs`, retargeted at the trait:

```rust
#[test]
fn btrfs_compress_route_is_defrag() {
    assert!(matches!(super::Btrfs.route(), Some(crate::core::fs::model::CompressRoute::BtrfsDefrag)));
}
#[test]
fn btrfs_share_granularity_is_range() {
    assert!(matches!(
        super::Btrfs.granularity(),
        crate::core::fs::model::Granularity::Range { .. }
    ));
}
```

- [ ] **Step 2: Verify fail** — `cargo test btrfs_ --lib`; expected FAIL (no `model::btrfs`).
- [ ] **Step 3: Implement** — move the defrag-ioctl *mechanic* (the function that takes `File` + ranges + compress flag and performs the compressing defrag) from `src/compress/btrfs.rs` into `model/btrfs.rs` as a private method used by the route executor; the pure extent-decision logic in `compress/decide.rs` does NOT move (it is tool logic). Keep every user-visible string identical.
- [ ] **Step 4: Rewire call sites** — in `src/compress/run.rs`, wherever the route selects "btrfs defrag" today (FS-kind match), go through `detect(path).compress` → match `CompressRoute::BtrfsDefrag`. In `src/dedup/pipeline.rs`, the FIDEDUPERANGE act goes through `detect(...).share` → `share_range`.
- [ ] **Step 5: Full suite + cross-checks.** Green.
- [ ] **Step 6: Commit** — `refactor(compress,dedup): btrfs model behind the trait seam`

---

### Task 4: compress — f2fs

**Files:**
- Create: `src/core/fs/model/f2fs.rs`
- Move: ioctl constants + callers from `src/compress/f2fs.rs` and `src/compress/f2fs_backend.rs` (705 lines) into the model; `#![allow(dead_code)]` removed where the model makes items reachable
- Modify: `src/core/fs/model/mod.rs` (wire `Kind::F2fs`), `src/compress/run.rs` (call site), delete `src/compress/f2fs.rs` + `src/compress/f2fs_backend.rs`

**Interfaces:**
- Consumes: trait from Task 1; `FS_IOC_GETFLAGS`/`SETFLAGS` helpers (Linux).
- Produces: `pub struct F2fs;` — `route() = Some(CompressRoute::F2fsCompress)`; per-file policy: `FS_COMPR_FL` flag handling moves with the mechanic.

Steps mirror Task 3 exactly: (1) move existing f2fs tests first, retarget at `F2fs::route()`, (2) verify fail, (3) move mechanic (verify each moved constant against `/usr/include/linux/f2fs.h` — the const-asserts travel with them), (4) rewire `compress/run.rs` through the factory, delete old files, (5) full suite + cross-checks, (6) commit `refactor(compress): f2fs model behind the trait seam`.

---

### Task 5: OS lift — FSCTL_SET_COMPRESSION / FSCTL_SET_SPARSE into `os/windows.rs`

**Files:**
- Modify: `src/core/fs/os/windows.rs` (add `set_compression(file, algo)`, verify `set_sparse`/`set_zero_data` already present — sparse's punch pair per os-port spec; add if missing)
- Modify: `src/compress/windows.rs` — after the lift it contains only route wiring; this task only moves the primitive, the file is deleted in Task 7
- Test: const-asserts on `FSCTL_SET_COMPRESSION` request number travel with the code (verified against `winioctl.h` — os-port §2.2)

**Interfaces:**
- Produces: `pub fn set_compression(file: &File, algo: u16) -> io::Result<()>` in `os/windows.rs` (signature per `windows-sys` `COMPRESSION_FORMAT_*` constants).

Steps: (1) move primitive + its const-asserts and any tests of the request-number arithmetic, (2) `cargo check --target x86_64-pc-windows-gnu` (the critical gate — Linux can't see this module), (3) `cargo check --target aarch64-apple-darwin`, (4) full Linux suite, (5) commit `refactor(core): FSCTL_SET_COMPRESSION is an OS primitive`.

---

### Task 6: OS lift — libcompression + decmpfs into `os/macos.rs`

**Files:**
- Modify: `src/core/fs/os/macos.rs` (add `compress_stream(algo, src) -> Vec<u8>`-shaped primitive wrapping libcompression, and decmpfs xattr get/set primitives)
- Move: from `src/compress/macos_compress.rs` (414 lines) — the libcompression wrapper and xattr protocol; the compress *policy* (60 KiB floor, inline-xattr 3786-byte limit → `TooLargeForInline`) stays tool-side until Task 8

**Interfaces:**
- Produces: `pub fn compress_stream(...)`, `pub fn decompress_stream(...)`, `pub fn decmpfs_get(file) -> io::Result<Option<...>>`, `pub fn decmpfs_set(file, ...) -> io::Result<()>` (exact payload types fixed by what `macos_compress.rs` defines today — move types verbatim).

Steps: (1) move wrapper + xattr code + their tests, (2) `cargo check --target aarch64-apple-darwin` (critical gate), (3) full Linux suite (macOS code is cfg-gated out), (4) commit `refactor(core): libcompression + decmpfs are OS primitives`.

---

### Task 7: compress — windows route

**Files:**
- Create: `src/core/fs/model/ntfs.rs` (NTFS struct; on Linux serves ntfs3, on Windows serves NTFS/ReFS compression — cfg arms inside the one model)
- Move: `src/compress/ntfs_probe.rs` → `src/core/fs/model/ntfs_probe.rs` (verbatim — see Review Focus 5), `src/compress/windows.rs` mechanics → primitive calls (Task 5) + `model/ntfs.rs` route
- Modify: `src/compress/run.rs` call site, delete `src/compress/windows.rs`
- Wire: `detect()` — Linux: `Kind::Ntfs` → `compress: Some(&ntfs::Ntfs)`; Windows: statfs/volume equivalent → same struct

**Interfaces:**
- Produces: `pub struct Ntfs;` — `route() = Some(CompressRoute::Ntfs3Write)` on Linux, `Some(CompressRoute::WindowsCompression)` on Windows (cfg arms inside the impl); the empirical probe verdict gates the Linux arm exactly as today.

Steps: (1) move probe tests verbatim into the new module, retarget names, (2) verify fail, (3) move probe + route, keep cache-only-successful-probes rule and every report string, (4) rewire `run.rs` through factory, delete old file, (5) full suite + both cross-checks (this task touches both platform arms), (6) commit `refactor(compress): ntfs model behind the trait seam`.

---

### Task 8: compress — apfs route + finalize compress

**Files:**
- Create: `src/core/fs/model/apfs.rs` (`Apfs` struct: `CompressFs` with `MacosDecmpfs` route, `ShareFs` with `ApfsClonefile` whole-file route, `granularity() = WholeFile`)
- Move: remaining policy from `src/compress/macos_compress.rs` (floor, inline limit) into the model's `per_file_policy`; delete the file
- Modify: `src/core/fs/model/mod.rs` — macOS detect arm; `src/compress/backend.rs` — `SkipKind` variants whose decisions moved into models stay (they are the report vocabulary; only the *decision sites* move)
- Modify: `src/compress/run.rs` — final pass: no FS-kind matches remain outside the factory

**Interfaces:**
- Consumes: OS primitives from Task 6.
- Produces: `CompressFs` gains `fn per_file_policy(&self, file: &File, algo: Algo) -> Policy` and `CompressRoute` gains payloads — update trait definition from Task 1 accordingly (add `Policy`, `ProbeVerdict` types to `traits.rs`).

Steps: (1) tests for the policy decisions (btrfs `compression=no` → `CompressionUnsupported`, zlib-inline limit → `TooLargeForInline`) — these already exist in compress tests; move/retarget them to the model, (2) implement policy + wire detect on macOS arm, (3) `cargo check --target aarch64-apple-darwin` + full suite, (4) commit `refactor(compress): apfs model; compress tool fully factory-routed`.

---

### Task 9: compress — algo.rs and rewrite/ stay put (audit task)

**Files:**
- Verify only: `src/compress/algo.rs` (pure algorithm enumeration — tool logic, stays), `src/compress/rewrite/` (tmp-swap protocol — tool logic per spec §3, stays), `src/compress/decide.rs` (pure — stays)
- Modify: `src/compress/mod.rs` — remove now-dead `#[cfg]` module declarations for the deleted files (Tasks 3,4,6,7 removed `btrfs.rs`, `f2fs*.rs`, `ffi.rs`→if emptied, `ntfs_probe.rs`, `macos_*.rs`, `windows.rs`)

**Interfaces:** none new.

Steps: (1) `grep -rn 'compress::btrfs\|compress::f2fs\|compress::ffi\|compress::ntfs_probe\|compress::macos\|compress::windows' src/` — must return only `mod.rs` declarations, delete them, (2) remove `#![allow(dead_code)]` where items became reachable (build without the flag to find remaining ones), (3) full suite + cross-checks, (4) commit `refactor(compress): drop the old flat FS modules`.

Note on `compress/ffi.rs`: it holds Linux ioctl *plumbing* shared by FS mechanics. If after Tasks 3–4 only model code uses it, move it to `src/core/fs/model/linux_ffi.rs`; if both model and os/linux.rs use it, split by consumer. Decision rule (spec §2): knows ioctl numbers for a specific FS → model; knows generic Linux ioctl encoding (`_IOC` arithmetic) → `os/linux.rs`.

---

### Task 10: dedup — ShareFs routes (Linux + ReFS + apfs)

**Files:**
- Modify: `src/core/fs/model/btrfs.rs` / create `src/core/fs/model/refs.rs` / extend `src/core/fs/model/apfs.rs` (Task 8) — `ShareFs` impls
- Move: `src/dedup/macos.rs` (745 lines) — the *pure half* (grouping by key, stable representative, clone plan, freed-byte arithmetic — its own module docs say it is platform-independent) stays in `src/dedup/plan.rs` (new, tool logic); the *act half* (probe, clonefile, metadata restore) — clone+probe go to `model/apfs.rs` via OS primitive `os::macos::clone_file`; the tmp-swap/metadata-restore protocol moves to `src/dedup/act.rs` (tool logic, shared shape with `compress/rewrite/swap.rs` — do NOT dedupe them into one module; different tools may diverge)
- Delete: `src/dedup/macos.rs`
- Modify: `src/dedup/pipeline.rs` — granularity branch reads `ShareFs::granularity()` (anchor-block indexing when `Range`, whole-file hashing when `WholeFile`)
- Modify: `src/engine.rs:222-298` — the `cfg_select!` macos/conveyor split is replaced by: `detect(root).share` → `granularity()` picks `run_dedup_whole_file` vs the conveyor. The two run functions keep their cfg-gated *internals* (macOS one constructs macos Config) — the routing cfg is what dies here

**Interfaces:**
- Consumes: `ShareFs`, `Granularity` (Task 1), OS primitives `clone_file` (existing `os::macos`), FSCTL_DUPLICATE_EXTENTS helpers (existing `os/windows.rs` — ReFS route was implemented there).
- Produces: `ShareRoute::{Fideduperange, RefsBlockClone, ApfsClonefile}` variants filled in `traits.rs`; `dedup/plan.rs` (pure) + `dedup/act.rs` (swap protocol).

Steps: (1) move dedup/macos pure-half tests verbatim into `dedup/plan.rs`, act tests stay cfg-gated under the model, (2) fill `refs.rs` from existing `os/windows.rs` ReFS callers, (3) rewire pipeline granularity + engine routing, delete `macos.rs`, (4) full suite + both cross-checks (Review Focus 4 pin: add pure routing test `dedup_phase_selects_route_by_granularity` — granularity value → which run function the driver picks, tested via extracted pure selector), (5) commit `refactor(dedup): ShareFs seam; macos backend split into plan+act`.

---

### Task 11: engine.rs cleanup + final audit

**Files:**
- Modify: `src/engine.rs` — remove remaining `#[cfg(target_os)]` at lines 26/298 (import + macOS impl block header) if Task 10 left any routing-level cfg; the `run_dedup_whole_file` body keeps its cfg gate only if its Config type is macOS-only — if so, move the whole function into `src/dedup/act.rs` and leave engine cfg-free
- Modify: `src/core/fs/mod.rs`, `src/compress/mod.rs`, `src/dedup/mod.rs`, `src/sparse/mod.rs` — final module-tree pass

**Interfaces:** none new.

Steps: (1) `grep -rn 'cfg(target_os' src/engine.rs src/compress/run.rs src/dedup/pipeline.rs src/sparse/run.rs` — routing-level cfg must be gone (test-gated and internal-impl cfg is acceptable and stays), (2) full suite, (3) both cross-checks, (4) update `docs/superpowers/specs/2026-10-06-os-port-design.md` §2.1 with a one-line pointer to the new spec, (5) commit `refactor(engine): routing cfg converges into the model factory`.

---

## Self-Review notes

- Spec §7 order mapped 1:1: skeleton→T1, sparse→T2, compress per-FS→T3,4,5,6,7,8 (+audit T9), dedup→T10, cleanup→T11. OS lifts (T5, T6) are placed just before their consuming model tasks to keep every task independently green.
- Type consistency: trait shapes from spec §3 sketch carried verbatim into Task 1; `Policy`/`ProbeVerdict` deferred to Task 8 where first consumed (spec leaves signatures to implementation time).
- Review Focus items pinned: 1→T1 test, 2→per-task test suites + commit-gated string diffs, 3→cross-check steps in every cfg-touching task, 4→T10 routing test, 5→T7 verbatim probe-test move.
