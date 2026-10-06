# fscompress Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A new `fscompress` binary crate in the workspace: walk the given paths and recompress every file using the filesystem's native compression — btrfs via the defrag-range ioctl, ZFS/bcachefs via crash-safe per-file rewrite — reporting what it did and what sharing it broke.

**Architecture:** One binary, no subcommand. `fs-core` provides the walk and the FIEMAP layer; a small `Backend` trait routes per file by filesystem type (detected via `statx` `stx_fstype`); backends implement two mechanisms (ioctl for btrfs, reflink+swap rewrite for ZFS/bcachefs). Shared-extent accounting uses `FIEMAP_EXTENT_SHARED` before/after. No database. Parallel by file over a rayon pool; stop-flag per file.

**Tech Stack:** Rust 2021, clap 4 (derive), rayon 1, fs-core (workspace crate: walk, FIEMAP, rustix), thiserror/anyhow, tracing, indicatif.

**Spec:** `docs/superpowers/specs/2026-10-05-fscompress-design.md` — read it first; §2 decisions are binding.

## Global Constraints

- All new comments, doc comments, commit messages: **American English**.
- No database, no stat cache. Idempotency comes from `FIEMAP_EXTENT_DATA_COMPRESSED` (§2.5).
- The tool NEVER mutates filesystem/dataset properties (spec §2.1, permanent ruling). `--algo` is accepted on btrfs only; ZFS/bcachefs get a clear error naming the property command.
- Every `unsafe` stays inside the binary's `ffi` module (the pattern of `fs-core/src/fs/ffi.rs`); rustix for syscalls; **no `libc` crate** — a needed raw symbol (e.g. `renameat2`) is declared as a local `extern "C"` binding in the ffi module.
- Exit codes: 0 ok, 1 fatal, 2 skips under `--strict`, 130 interrupted.
- Per-file safety on ZFS/bcachefs is copy-then-atomic-swap (§2.4): reflink (`FICLONE`) into a sibling temporary, rewrite data extents there, copy metadata, `renameat2(RENAME_EXCHANGE)`, delete the swapped-out original. In-place rewrite does not exist in v1, not behind a flag.
- Parallel hashing/decompression races do not apply here, but concurrent runs of fscompress on the same tree must be safe by the same argument as fsdedup: kernel/ioctl operations are atomic per call; the swap protocol is atomic at the rename.
- Environment: shared cargo build-dir hazard — use per-session `--build-dir`/CARGO_BUILD_BUILD_DIR; plain `/usr/bin/git` only.

## Review Focus

1. **Rewrite crash safety** — at no interleaving (including kill between steps) may the original path resolve to a partial file. Pinned by Task 4's crash-simulation test.
2. **Content fidelity after rewrite** — byte-identical content, size, and holes (zero runs stay holes) after the btrfs ioctl path and the swap path. Pinned by Task 4.
3. **Idempotency** — a fully-compressed file is skipped without rewriting (DATA_COMPRESSED on every non-hole extent). Pinned by Task 3.
4. **Sharing accounting honesty** — bytes newly unshared counted via SHARED flags before/after; `--skip-shared` actually skips. Pinned by Task 3.
5. **`--algo` rejection off btrfs** — exit 1, error names the property command. Pinned by Task 5.

---

### Task 1: crate skeleton + CLI + config validation

**Files:**
- Create: `fscompress/Cargo.toml`, `fscompress/src/main.rs`, `fscompress/src/cli.rs`
- Modify: root `Cargo.toml` (workspace members += "fscompress")

**Interfaces:**
- Produces: `fscompress::cli::Args` (clap derive): `paths: Vec<PathBuf>` (required), `--dry-run`, `--algo ALGO[:LEVEL]` (Option<String>, parsed in Task 2), `--skip-shared`, `--min-size SIZE` (default 0), `--exclude GLOB` (repeatable), `--one-file-system`, `-j/--jobs N` (default ncpu), `--strict`, `-v/--verbose` (count), `--no-progress`.
- Produces: `Config { paths, dry_run, algo: Option<(Algo, Option<i8>)>, skip_shared, min_size, excludes: GlobSet, one_file_system, jobs, strict }` + `Algo { Zstd, Zlib, Lzo }`; `--algo` parses `name[:level]`, level range validated per algo (zstd -15..15, zlib 1..9, lzo none → level error).

- [ ] **Step 1: Skeleton that parses and prints**

Crate manifest depending on `fs-core = { path = "../fs-core" }`, clap, rayon, anyhow, thiserror, tracing, tracing-subscriber, indicatif. `main.rs`: parse args, init tracing, `println!("fscompress: {} paths", args.paths.len())` placeholder, exit 0.

- [ ] **Step 2: Config parse tests (TDD)**

`--algo zstd:15` → Some((Zstd, Some(15))); `zstd:-1` → level -1; `zlib:10` → error (range); `lzo:3` → error (no level); garbage algo name → error. Tests in `cli.rs` `#[cfg(test)]`.

- [ ] **Step 3: Run, verify RED→GREEN, full gates**

`cargo test -p fscompress && cargo clippy --workspace --all-targets -- -D warnings`

- [ ] **Step 4: Commit** `feat(fscompress): crate skeleton and CLI with algo parsing`

### Task 2: filesystem detection + Backend trait + btrfs backend

**Files:**
- Modify: `fs-core/src/fs/ffi.rs` (add `FIEMAP_EXTENT_DATA_COMPRESSED: u32 = 0x0040` next to the other constants)
- Create: `fscompress/src/fskind.rs` (statx-based detection), `fscompress/src/backend.rs` (trait), `fscompress/src/btrfs.rs`
- Create: `fscompress/src/ffi.rs` (BTRFS_IOC_DEFRAG_RANGE binding; the crate's one unsafe module)

**Interfaces:**
- Produces: `fskind::Kind { Btrfs, Zfs, Bcachefs, Other }`; `fskind::detect(path) -> io::Result<Kind>` via `rustix::fs::statx(...).stx_fstype` string match ("btrfs", "zfs"/"zfs_member", "bcachefs").
- Produces: `backend::Outcome { Compressed { logical: u64, allocated_before: u64, allocated_after: u64, unshared: u64 }, AlreadyCompressed, Skipped(SkipKind) }`; `backend::Backend::process_file(&self, ctx: &FileCtx) -> io::Result<Outcome>`; `FileCtx` carries the FileId-verified open handle, size, extent map, dry_run flag, algo choice, skip_shared flag.
- Consumes: `fs_core::fs::{Extent, ExtentFlags, ffi::errno_of}`; btrfs route uses `BTRFS_IOC_DEFRAG_RANGE` on the opened fd.
- Produces (ffi): `#[repr(C)] DefragRangeArgs` per the Linux UAPI (`struct btrfs_ioctl_defrag_range_args`: start, end, extent_thresh, compress_type byte carrying `BTRFS_COMPRESS_{ZLIB=1,LZO=2,ZSTD=3}` optionally OR-ed with the level in the UAPI level field/shift), `BTRFS_DEFRAG_RANGE_COMPRESS = 1` flag; ioctl via `rustix::ioctl_readwrite_bad!` — **verify exact struct layout, request number, and level encoding against the btrfs UAPI headers at implementation time** (the same adapter pattern as Task 2 of the hashfile plan); size asserts pin the layout.

- [ ] **Step 1: detection tests (tempdir on the repo's btrfs: Kind::Btrfs; a path under /proc skipped as Other)** — RED→GREEN
- [ ] **Step 2: btrfs backend unit tests against FakeExtents-like pure planner** — decision logic: already-compressed skip (all data extents carry DATA_COMPRESSED), shared accounting inputs, algo→compress_type byte mapping (zstd:15, zstd:-1, zlib:9, lzo) — pure functions, fully pinned
- [ ] **Step 3: live ioctl smoke** — one `#[ignore]`-free test writing a 1 MiB compressible file in a tempdir on btrfs, running the real ioctl, asserting allocated size shrinks; plus `FSDEDUP_ALLOW_NO_DEDUP`-style env skip for non-btrfs runners (copy the convention from `fs-core/src/fs/linux.rs`)
- [ ] **Step 4: gates; commit** `feat(fscompress): filesystem detection and the btrfs ioctl backend`

### Task 3: decision layer — idempotency, shared accounting, report counters

**Files:**
- Create: `fscompress/src/decide.rs`
- Modify: `fscompress/src/backend.rs`

**Interfaces:**
- Produces: `decide::plan(extents: &[Extent], algo_set: bool, skip_shared: bool) -> Decision { Rewrite, Already, SkipShared { shared_bytes: u64 } }`; `decide::shared_bytes(extents) -> u64`.
- Rule (spec §2.5): every non-hole data extent carrying DATA_COMPRESSED → Already; any shared extent present and `skip_shared` → SkipShared with the total; otherwise Rewrite. Shared bytes are counted from the PRE state regardless of the decision (the report needs them either way).

- [ ] **Step 1: table-driven tests** (all-compressed / mixed / shared+skip / shared+proceed / holes ignored / DATA_INLINE extent → treat as already-covered, not rewrite) — RED→GREEN
- [ ] **Step 2: gates; commit** `feat(fscompress): per-file decision layer with shared accounting`

### Task 4: ZFS/bcachefs rewrite backend (copy-then-atomic-swap)

**Files:**
- Create: `fscompress/src/rewrite.rs`
- Modify: `fscompress/src/ffi.rs` (`FICLONE` ioctl via rustix macro; `renameat2` with `RENAME_EXCHANGE` declared as local `extern "C"` binding — no libc crate; verify the symbol/const per the adapter pattern)

**Interfaces:**
- Produces: `rewrite::swap_rewrite(orig: &Path, data_ranges: &[(u64, u64)], dry_run: bool) -> io::Result<()>` implementing spec §2.4 steps exactly: sibling temp name (`.fscompress-tmp-<pid>-<n>` prefix), `FICLONE` copy, pwrite each data range byte-identical from the original (holes untouched by construction), fsync, copy metadata (owner, mode, xattrs via `xattr` crate — add it; mtime/utimes), `renameat2(RENAME_EXCHANGE)`, remove the swapped-out old inode. Temporaries carry the recognizable prefix so a later run can report-and-clean leftovers.

- [ ] **Step 1: crash-safety protocol tests against a scripted fake (unit)** — every step boundary simulated: after each simulated kill point, the original path still resolves to complete content (RED→GREEN)
- [ ] **Step 2: live test on the repo's btrfs** — real swap on a file with embedded holes: content/size/holes/mtime preserved; second call skips (already compressed by the fake compression flag — btrfs route covers real compression; this test pins the swap mechanics)
- [ ] **Step 3: leftover-cleanup test** — a planted `.fscompress-tmp-*` file is reported and removed by a sweep function
- [ ] **Step 4: gates; commit** `feat(fscompress): crash-safe copy-swap rewrite backend for ZFS/bcachefs`

### Task 5: orchestration — walk → route → parallel → report

**Files:**
- Modify: `fscompress/src/main.rs`

**Interfaces:**
- Consumes: everything above; `fs_core::walk::WalkStream` + `WalkParams`; `fs_core::id::FileId`.
- Produces: the executable. Walk (streaming) → rayon par-bridge: per file detect kind → Other → skip; open + FileId verify → decide → backend → counters. Stop-flag per file (SIGINT/SIGTERM via signal_hook, exit 130). Report exactly per spec §5 (files compressed/already/skipped, logical→allocated delta, sharing broken, skips by reason). `--strict` → exit 2 on any skip. Progress bar (spinner + byte counter) unless `--no-progress` or `--dry-run`.

- [ ] **Step 1: end-to-end tests on the repo's btrfs** (tempdir): compressible file compressed; incompressible file reported with no shrink; second run all-Already; `--skip-shared` on a reflinked file skips with reason; exit codes 0/2; Ctrl-C → 130 (signal_hook flag, tested via pre-set stop)
- [ ] **Step 2: gates; commit** `feat(fscompress): orchestration, reporting, and signal handling`

### Task 6: README section for fscompress + final verification

**Files:**
- Modify: `README.md` (new "fscompress" section: what it does, the per-file-only property rule, `--algo` btrfs-only with the ZFS/bcachefs property commands named, the sharing-breakage report, the swap protocol's crash safety)

- [ ] **Step 1: docs; verify every flag documented matches the parser**
- [ ] **Step 2: full gates + release build; commit** `docs: fscompress usage`
