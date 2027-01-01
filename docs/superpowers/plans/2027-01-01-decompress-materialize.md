# Decompression (`--algo none`) and Materialization (`--materialize`) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let `fscompress`/`fsoptimize` remove filesystem-native compression (`--algo none`, mirroring the compress pass) and let the sparse phase materialize punched holes back into allocated space (`--materialize`).

**Architecture:** `Algo` gains a `None` variant that flows through the existing routing, rejection tables, and backend trait — every backend gains a decompress arm that is either an ioctl inverse (f2fs, NTFS LZNT1, btrfs defrag with compress disabled) or a rewrite-without-state through the existing copy-swap machinery (WOF, macOS decmpfs, ntfs3 flag route, ZFS/bcachefs). Materialization is a new sparse-phase mode: Linux does one `fallocate(mode=0)`; Windows and macOS rewrite via the existing swap machinery because their sparse flags are set-only.

**Tech Stack:** Rust (edition 2024, rust-version 1.101), Linux UAPI ioctls, Windows FSCTL ioctls, macOS decmpfs xattr format; existing in-repo abstractions (`Algo`, `Backend` trait, `Outcome`/`SkipKind`, `SwapRewriteBackend`, `rewrite` module).

**Spec:** docs/superpowers/specs/2026-12-20-macos-wave2-design.md and the compression design docs (docs/superpowers/specs/); this plan implements the decompress/materialize inversion discussed 2027-01-01 (no standalone spec doc yet — the tables below ARE the per-backend spec).

## Global Constraints

- rust-version = 1.101; edition 2024; no new dependencies.
- Arrow discipline: tools -> core, never back (`compress/run.rs:4`). FS dialects live in `core::fs::model`, platform syscalls in `core::fs::os`.
- Every pure predicate gets unit tests; live (syscall) tests follow the existing `testsupport` live-probe conventions and are skipped off-FS.
- `deny.toml` / prek hooks must pass (`cargo deny check`, clippy `-D warnings`).
- Report wording: never claim compression/decompression the byte delta does not show (the `delta_known` rule, `backend.rs:74-84`).
- No `unwrap()` on user-file paths in new code; follow existing io::Result chains.

## Review Focus

1. **A compressed file whose `st_blocks`/extent map lies** (ntfs3 metric gotcha): decompress must report without a byte figure when the delta is unknowable — expect `delta_known: false` phrasing, never a fabricated saving.
2. **`--algo none` combined with a level** (`none:5`): must be a parse error like any level-less algo — expect `AlgoError::LevelNotAllowed`, program exits before walking.
3. **Second run idempotency**: running `--algo none` twice — the second run must count every file as already-uncompressed, not attempt rewrites — expect `Outcome::AlreadyUncompressed`.
4. **ENOSPC during materialization**: a 100 TiB-logical sparse file materialized on a small volume must fail with the file left untouched (temp deleted / fallocate errors before any damage) — expect a clean per-file error, the walk continues.
5. **macOS SSV / read-only volume**: decompress on a sealed volume file answers skip-with-reason, not a crash or silent success.

---

### Task 1: `Algo::None` variant and parsing

**Files:**
- Modify: `src/core/fs/model/contract/algo.rs` (enum at :86, `FromStr` at :287, `parse_algo` at :306)
- Test: same file's `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: existing `Algo` enum, `AlgoError`.
- Produces: `Algo::None` variant; `Algo::name()` returns `"none"`; every existing mapper (`level_range`, `btrfs_compress_type`, `f2fs_algorithm_id`, `wof_provider_algorithm`, `decmpfs_type`) returns `None` for it; `"none"` parses via `FromStr` and `parse_algo("none:5")` errors with `AlgoError::LevelNotAllowed`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn none_parses_and_takes_no_level() {
    assert_eq!(Algo::from_str("none").unwrap(), Algo::None);
    assert_eq!(Algo::None.name(), "none");
    assert_eq!(parse_algo("none").unwrap(), (Algo::None, None));
    assert!(matches!(
        parse_algo("none:5"),
        Err(AlgoError::LevelNotAllowed { .. })
    ));
}

#[test]
fn none_has_no_dialect_mapping() {
    assert_eq!(Algo::None.level_range(), None);
    assert_eq!(Algo::None.btrfs_compress_type(), None);
    assert_eq!(Algo::None.f2fs_algorithm_id(), None);
    assert_eq!(Algo::None.wof_provider_algorithm(), None);
    assert_eq!(Algo::None.decmpfs_type(), None);
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test --lib algo` — Expected: FAIL, no `Algo::None`.

- [ ] **Step 3: Implement**

Add `None` to the `Algo` enum with doc comment ("`--algo none`: remove the filesystem's compression from the file — the inverse pass"), return `"none"` from `name()`, add `Algo::None => Ok(Algo::None)` to `FromStr`, and `Algo::None` to the `None`-answering arm of all five mappers and `level_range`.

- [ ] **Step 4: Run tests** — `cargo test --lib algo` PASS. Also `cargo test` to catch exhaustiveness breaks (every `match algo` in the tree must gain the arm).

- [ ] **Step 5: Commit** — `git commit -m "feat(compress): Algo::None variant, the decompress request"`

### Task 2: Contract — `Outcome::AlreadyUncompressed`, `SkipKind` additions, decompress decision

**Files:**
- Modify: `src/core/fs/model/contract/backend.rs` (SkipKind :19, Outcome :68)
- Modify: `src/core/fs/model/contract/decide.rs`
- Test: same files' test modules

**Interfaces:**
- Produces: `Outcome::AlreadyUncompressed`; `SkipKind::DecompressionUnsupported` (filesystem refused the inverse ioctl — mirror of `CompressionUnsupported`); `SkipKind::ReadOnlyVolume { reason: &'static str }` (macOS SSV case); `Decision::Decompress` variant; `decide::plan_decompress(extents: &[Extent], compressed_marker: bool) -> Decision` — pure predicate: `Already` when no compressed marker, `Decompress` when marker present, `SkipShared` passthrough under `--skip-shared`.

- [ ] **Step 1: Write failing tests** in `decide.rs` tests:

```rust
#[test]
fn decompress_decision_mirrors_compress() {
    // marker present -> decompress wanted
    assert_eq!(plan_decompress(&[compressed_extent()], true), Decision::Decompress);
    // no marker -> nothing to do
    assert_eq!(plan_decompress(&[plain_extent()], false), Decision::Already);
}
```

(use the existing extent-builder helpers in the decide tests; one extent with `FIEMAP_EXTENT_DATA_COMPRESSED`, one without).

- [ ] **Step 2: Verify fail** — `cargo test --lib decide` FAIL.
- [ ] **Step 3: Implement** the variants and predicate per Interfaces.
- [ ] **Step 4: Verify pass** — `cargo test` (exhaustive matches in report code touched in Task 3 will break until Task 3 lands; either land Task 3 immediately after or stub the new arms as `todo!()`-free minimal report counters in this task — prefer adding the report counter arms here, they are mechanical).
- [ ] **Step 5: Commit** — `git commit -m "feat(compress): decompress decision contract"`

### Task 3: CLI plumbing — accept `none`, route it, report it

**Files:**
- Modify: `src/cli.rs` (`--algo` doc :53, validation), `src/compress/run.rs` (`algo_rejection` :296+, backend dispatch), report counters.
- Test: `src/cli.rs` tests, `src/compress/run.rs` tests.

**Interfaces:**
- Consumes: Task 1's `Algo::None`, Task 2's contract variants.
- Produces: `--algo none` accepted everywhere `--algo` is; `algo_rejection` answers for `Algo::None` per filesystem: btrfs/f2fs/ntfs3(Windows)/APFS → `None` (accepted); ZFS/bcachefs → reject with remedy "rewrite without the compression property is not supported on <fs> in this version" (their decompress is a dataset-level rewrite — out of scope); report counts `AlreadyUncompressed` under an "already uncompressed" class.

- [ ] **Step 1: Failing test** in `cli.rs` tests:

```rust
#[test]
fn algo_none_parses_into_config() {
    let cfg = Config::try_from(args_with_algo("none")).unwrap();
    assert_eq!(cfg.algo, Some((Algo::None, None)));
}
```

- [ ] **Step 2: Verify fail. Step 3: Implement** — `algo_rejection` gains the `Algo::None` arms per the table above; compress backends dispatch (Task 4-8 wire the actual work; until each backend task lands, its decompress arm answers `Ok(Outcome::Skipped(SkipKind::DecompressionUnsupported))` so the binary stays honest). Report wording: "already uncompressed" counter + "decompression unsupported" skip class.
- [ ] **Step 4: `cargo test` PASS, `cargo clippy -- -D warnings` clean.**
- [ ] **Step 5: Commit** — `git commit -m "feat(compress): --algo none accepted, routed, reported"`

### Task 4: btrfs decompress — defrag with compression disabled

**Files:**
- Modify: `src/compress/run.rs` btrfs backend (`compress_args` :75 area)
- Test: `src/core/fs/model/btrfs.rs` tests (live tests gated on a btrfs mount, existing conventions)

**Interfaces:**
- Consumes: `ffi::defrag_range`, `BTRFS_DEFRAG_RANGE_COMPRESS` flag handling.
- Produces: with `Algo::None`, the backend calls defrag-range **without** the COMPRESS flag and with `compress_word = 0` — the kernel rewrites extents uncompressing them (this path is already exercised in `btrfs.rs:167`). Decision gate: the inode answered compressed in PRE (decide layer) else `AlreadyUncompressed`.

- [ ] Steps: failing live-gated test that a compressed file after the none-defrag reads back identical and its extents lost the compressed marker → implement the arm → pass → `git commit -m "feat(compress): btrfs decompress via non-compressing defrag"`.

### Task 5: f2fs decompress — wire the existing ioctl

**Files:**
- Modify: `src/core/fs/model/f2fs.rs` (`decompress_file` :175 is already implemented), `src/compress/run.rs` f2fs backend.
- Test: `f2fs.rs` test module.

**Interfaces:**
- Consumes: `F2FS_IOC_DECOMPRESS_FILE` (:82), `FS_COMPR_FL` handling.
- Produces: decompress route = `F2FS_IOC_DECOMPRESS_FILE` then clear `FS_COMPR_FL` (the flag can only clear on an uncompressed file — decompress first, then flag, matching the compress route's flag-then-write order in reverse). `--release-blocks` is irrelevant to decompress: with `--algo none` and `--release-blocks` together, the CLI must error at parse time with a mutual-exclusion message.

- [ ] Steps: failing pure test on flag/order predicate; live-gated test decompressing a held-compressed file; implement; pass; `git commit -m "feat(compress): f2fs decompress via F2FS_IOC_DECOMPRESS_FILE"`.

### Task 6: Windows — NTFS LZNT1 off-switch and WOF un-backing

**Files:**
- Modify: `src/core/fs/model/ntfs.rs`, `src/core/fs/os/windows.rs`.
- Test: `ntfs.rs` test module (live-gated per existing `ntfs_accepts_the_wof_route_on_windows` style, `run.rs:1518`).

**Interfaces:**
- Produces: LZNT1 decompress = `FSCTL_SET_COMPRESSION(COMPRESSION_FORMAT_NONE)` in place (the exact inverse of the set-compression route). WOF decompress (`--algo xpress4k|8k|16k|lzx` with `none` requested... precisely: `--algo none` on a WOF-backed file) = copy-swap rewrite **without** re-setting backing — reuse `rewrite` module; `WofIsExternalFile` is the already-decision gate.

- [ ] Steps: failing tests for both predicates (compression-format constant, rewrite-without-backing ordering); implement; pass; `git commit -m "feat(compress): Windows decompress — LZNT1 ioctl off, WOF rewrite"`.

### Task 7: macOS — strip decmpfs state

**Files:**
- Modify: `src/compress/macos_backend.rs`, `src/core/fs/os/macos.rs` (a `remove_compression` helper next to the decmpfs builders).
- Test: `macos_backend.rs` test module.

**Interfaces:**
- Consumes: the commit protocol (temp file → rename, `macos_backend.rs:5-9`).
- Produces: decompress = copy the file plain into a `.fscompress-tmp-*` temp, `removexattr("com.apple.decmpfs")` (absent is fine), drop the resource fork, no `UF_COMPRESSED` on the temp, verify size matches the original logical size, rename over. Gate: `st_flags & UF_COMPRESSED` on the original else `AlreadyUncompressed`; `EROFS` from any step → `SkipKind::ReadOnlyVolume`.

- [ ] Steps: failing round-trip test (compress with the wave-2 helpers, decompress, compare bytes and flags); implement; pass; `git commit -m "feat(compress): macOS decompress — strip decmpfs via temp+rename"`.

### Task 8: ntfs3 (Linux) decompress — rewrite without the flag

**Files:**
- Modify: `src/compress/run.rs` `NtfsSwapBackend`.
- Test: `run.rs` test module.

**Interfaces:**
- Consumes: the copy-swap rewrite (`rewrite` module) — identical to the compress route minus the attribute-set step.
- Produces: with `Algo::None`, rewrite without `FS_COMPR_FL`; probe is not consulted (nothing to probe — the route does not need compress-on-write).

- [ ] Steps: failing predicate test; implement; pass; `git commit -m "feat(compress): ntfs3 decompress via flag-less copy-swap"`.

### Task 9: `--materialize` — un-sparse

**Files:**
- Modify: `src/cli.rs` (new flag), `src/sparse/run.rs` (mode dispatch), `src/sparse/punch.rs` or a new `src/sparse/materialize.rs`.
- Test: `sparse` test modules.

**Interfaces:**
- Consumes: `SwapRewriteBackend` (Windows/macOS), extent walk from the sparse phase.
- Produces: `--materialize` flag (mutually exclusive with `--min-hole-size` and incompatible with `--compress`/`--dedup` in the same run — parse-time errors naming the conflict). Linux: `fallocate(fd, 0, 0, len)` over the whole file — one call turns holes and unwritten extents into allocated zeros; dry-run computes required bytes as the sum of hole lengths (SEEK_HOLE walk, `core::fs::os::macos.rs:63` style on macOS, FIEMAP on Linux) and reports them. Windows/macOS: copy-swap rewrite (plain write materializes); Windows additionally must not re-set `FSCTL_SET_SPARSE` on the temp.

- [ ] Step 1: failing parse-time tests (conflicts) → implement → pass.
- [ ] Step 2: failing Linux live-gated test: punched file → materialize → `du`/`st_blocks` equals logical size, contents unchanged → implement `fallocate(mode=0)` arm → pass.
- [ ] Step 3: failing dry-run test: report names "would allocate N bytes" → implement the extent-sum → pass.
- [ ] Step 4: Windows/macOS rewrite arms behind `#[cfg]` with unit tests on the "do not set sparse flag on temp" predicate.
- [ ] Step 5: Commit — `git commit -m "feat(sparse): --materialize un-sparse mode"`.

### Task 10: Docs

**Files:**
- Modify: `README.md` (fscompress row :29, fsparse row :28, a new "Undoing" paragraph), `--help` strings already covered by Tasks 3/9.

- [ ] Steps: README rows gain `--algo none` per-FS support notes (btrfs/f2fs/ntfs3/APFS yes; ZFS/bcachefs no); fsparse row gains `--materialize` with the ENOSPC warning; `cargo build && prek run` green; `git commit -m "docs: --algo none and --materialize"`.

---

## Execution notes

- Tasks 1-3 are the contract spine — land them before any backend task. Tasks 4-8 are independent of each other once 3 lands; Task 9 depends only on 3's report counters; Task 10 last.
- Live tests follow the repo's existing live-probe gating (`testsupport`); nothing in this plan requires new CI filesystems beyond those already provisioned (btrfs/f2fs images on Linux CI, hdiutil images on macOS per 2026-12-21-loop-fs-testing-design.md).
