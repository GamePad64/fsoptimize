# f2fs Compression Implementation Plan (fscompress user/fs routes, fsparse doc)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make fscompress work on f2fs volumes — the `compress_mode=user` route (`F2FS_IOC_COMPRESS_FILE`), the `compress_mode=fs` route (copy-swap with the F2FS_COMPR_FL flag set first), the `--release-blocks` opt-in, and the honest held-blocks metric — plus f2fs in the fsparse matrix.

**Architecture:** Routing follows the established family pattern: `Kind::F2fs` via statfs magic, per-volume scratch-file probe, loud skips. Two routes behind one `F2fsBackend` (Linux-cfg): user-mode volumes answer the direct ioctl; fs-mode volumes reject it and take the existing `swap_rewrite_with(pre_flags)` machinery with an f2fs flag setter. Metric honesty is the crux (live-verified §5.2): st_blocks stays full until RELEASE, so the metric is `F2FS_IOC_GET_COMPRESS_BLOCKS`, surfaced as either held-blocks (default) or freed-bytes (`--release-blocks`).

**Tech Stack:** Rust 2021; existing rustix-based Linux paths; NO new dependencies — f2fs ioctls are local consts cited from `/usr/include/linux/f2fs.h` (values live-verified 2026-12-20, spec §5.4); `chattr`-equivalent via std `FS_IOC_GETFLAGS`/`FS_IOC_SETFLAGS` with `FS_COMPR_FL = 0x4`.

**Spec:** `docs/superpowers/specs/2026-12-20-fscompress-f2fs-design.md` — §5's live facts and §5a's release decision are binding; the executors read both.

## Global Constraints

- All new comments, doc comments, commit messages: **American English**.
- Linux non-f2fs behavior byte-for-byte unchanged: `FSCOMPRESS_ALLOW_NO_COMPRESSION=1 CARGO_BUILD_BUILD_DIR=$PWD/target cargo test --workspace` is the regression net (332 tests as of this plan).
- Three-target gates every task: `cargo check --workspace`, `cargo check --target x86_64-pc-windows-gnu --workspace`, `cargo check --target aarch64-apple-darwin --workspace` (with CARGO_BUILD_BUILD_DIR=$PWD/target).
- No new crate dependencies. Const values cited from `/usr/include/linux/f2fs.h` and `/usr/include/linux/fs.h`, pinned with const-asserts where arithmetic applies.
- Loud-skip rule: unsupported volume/mechanism → named skip with remedy; never silent success, never fabricated deltas.
- Live-verified facts (spec §5) are binding: FIEMAP ENCODED only while held; st_blocks full until RELEASE; RELEASE write-locks until RESERVE; COMPRESS_FILE is `_IO(0xf5, 24)` no-arg; `chattr +c` EINVAL on non-empty files; mkfs feature name is `compression`.
- Environment: appliance env gate `FSCOMPRESS_ALLOW_NO_COMPRESSION=1` mandatory for full-suite runs; per-session CARGO_BUILD_BUILD_DIR; no `cargo fmt` outside touched files.
- Live f2fs harness env: `FSCOMPRESS_F2FS_TEST_DIR` points at a mounted f2fs dir with `compress_algorithm=lz4:7,compress_mode=user` (the plan executor's mount: /dev/loop2 → /tmp/f2fs-mnt). Absent → skip with eprintln, never fail.

## Review Focus

1. **Metric honesty on held blocks** — a compressed-but-held file must NOT be reported as freed bytes. Pinned by Task 3's classify test (held → Compressed with `delta_known:false`-class rendering, freed only under `--release-blocks`).
2. **RELEASE write-lock surprise** — `--release-blocks` is opt-in only; default route never calls RELEASE. Pinned by Task 3's route test (default path exercises no RELEASE ioctl; a test asserts the remedy text names RESERVE).
3. **Flag-on-empty invariant** — `chattr +c` EINVAL on non-empty files; the copy-swap setter must run ONLY between TempCreated and Cloned (the existing hook position guarantees it — the test pins the order via the crash-test step list).
4. **Released-file second run** — ENCODED gone → decide says Rewrite → COMPRESS no-op → must classify AlreadyCompressed, not claim savings. Pinned by Task 3's classify_outcome test.
5. **Linux non-f2fs regression** — btrfs/ZFS/bcachefs routes untouched. Pinned by the full suite in every task's verification.

---

### Task 1: f2fs plumbing — Kind, algo parsing, rejection table

**Files:**
- Modify: `crates/fscompress/src/fskind.rs` (Kind::F2fs, F2FS_SUPER_MAGIC const + arm)
- Modify: `crates/fscompress/src/cli.rs` (Algo::Lz4 with levels 3..=16)
- Modify: `crates/fscompress/src/run.rs` (f2fs rejection arm in the memoized table; call-site unchanged)
- Test: same files' test modules

**Interfaces:**
- Consumes: the existing `Kind`/`Algo`/`algo_rejection(kind, algo)` shapes (NTFS plan Tasks 1–2).
- Produces: `Kind::F2fs`; `#[cfg(target_os = "linux")] const F2FS_SUPER_MAGIC: i64 = 0xF2F5_2010;` (cited: uapi/linux/magic.h); `Algo::Lz4` level-restricted 3..=16; `Algo::name()` gains `"lz4"`; f2fs rejection reasons `algo-rejected-f2fs-{n} (remedy: remount with compress_algorithm=<algo> and compress_mode=user)` for every algo except Lz4/Zstd/Lzo (those three are None on f2fs — they are f2fs's own algorithms); Lznt1/Xpress4k/Xpress8k/Xpress16k/Lzx → Some on f2fs. `algo-required-f2fs` early skip in `process_one` (after Other-skip, before algo-rejection check), remedy text names `compress_algorithm` mount option and `--algo lz4|zstd|lzo`.

- [ ] **Step 1: Write failing tests** — in fskind.rs tests:

```rust
#[test]
fn f2fs_magic_maps_to_f2fs() {
    // uapi/linux/magic.h: F2FS_SUPER_MAGIC 0xF2F52010.
    assert_eq!(Kind::from_magic(0xF2F5_2010), Kind::F2fs);
}
```

  in cli.rs tests:

```rust
#[test]
fn lz4_parses_with_levels_3_to_16() {
    assert_eq!(parse_algo("lz4"), Ok((Algo::Lz4, None)));
    assert_eq!(parse_algo("lz4:7"), Ok((Algo::Lz4, Some(7))));
    assert!(matches!(parse_algo("lz4:2"), Err(AlgoError::LevelOutOfRange { lo: 3, hi: 16, .. })));
    assert!(matches!(parse_algo("lz4:17"), Err(AlgoError::LevelOutOfRange { .. })));
    assert!(matches!(parse_algo("lz4:x"), Err(AlgoError::BadLevel { .. })));
}

#[test]
fn lz4_name_roundtrips() {
    assert_eq!(Algo::Lz4.name(), "lz4");
}
```

  in run.rs tests:

```rust
#[test]
fn f2fs_rejects_non_native_algorithms_with_remedy() {
    assert!(algo_rejection(Kind::F2fs, &Algo::Lznt1).is_some());
    assert!(algo_rejection(Kind::F2fs, &Algo::Xpress8k).is_some());
    let (reason, SkipKind::AlgoRejected { remedy, .. }) =
        algo_rejection(Kind::F2fs, &Algo::Xpress4k).unwrap() else {
        panic!("must be AlgoRejected");
    };
    assert!(reason.contains("algo-rejected-f2fs-xpress4k"), "{reason}");
    assert!(remedy.contains("compress_algorithm"), "{remedy}");
    assert!(algo_rejection(Kind::F2fs, &Algo::Lz4).is_none());
    assert!(algo_rejection(Kind::F2fs, &Algo::Zstd).is_none());
    assert!(algo_rejection(Kind::F2fs, &Algo::Lzo).is_none());
    // NTFS-native algos still rejected on f2fs; f2fs algos still rejected on NTFS.
    assert!(algo_rejection(Kind::Ntfs, &Algo::Lz4).is_some());
}
```

- [ ] **Step 2: Verify failure** — `cargo test -p fscompress f2fs lz4` — FAIL (no variants/consts).
- [ ] **Step 3: Implement** per Interfaces. Note the rejection-table is the memoized OnceLock<HashMap> (NTFS Task 2 fix): add an `("f2fs", |n| format!("algo-rejected-f2fs-{n} (remedy: remount with compress_algorithm=<algo> and compress_mode=user)"))` entry; the f2fs arm of `algo_rejection` returns None only for Lz4/Zstd/Lzo. The `algo-required-f2fs` skip goes in `process_one` beside `algo-required-ntfs` (same position, same warn shape). Update `AlgoError::Unknown` message to include lz4.
- [ ] **Step 4: Verify** — `FSCOMPRESS_ALLOW_NO_COMPRESSION=1 CARGO_BUILD_BUILD_DIR=$PWD/target cargo test -p fscompress` PASS; three-target gates PASS.
- [ ] **Step 5: Commit** — `feat(fscompress): f2fs routing — Kind::F2fs, lz4 levels, rejection remedy`

### Task 2: f2fs ioctls in a new module — flags, compress, blocks

**Files:**
- Create: `crates/fscompress/src/f2fs.rs` (`#[cfg(target_os = "linux")]` module: consts, flag helpers, ioctl wrappers, probe)
- Modify: `crates/fscompress/src/lib.rs` (`#[cfg(target_os = "linux")] pub mod f2fs;`)
- Test: `crates/fscompress/src/f2fs.rs` (pure tests Linux-runnable)

**Interfaces:**
- Consumes: Task 1's `Kind::F2fs`.
- Produces (all `pub`, cited consts from `/usr/include/linux/f2fs.h` and `/usr/include/linux/fs.h`):

```rust
pub const F2FS_IOCTL_MAGIC: u8 = 0xf5;
// asm-generic/ioctl.h: _IOC(dir,type,nr,size) = (dir<<30)|(size<<16)|(type<<8)|nr;
// _IOC_READ = 2U. Kernel headers use _IOR for RELEASE/RESERVE even though the
// value is copied OUT — match the header encoding verbatim, cite linux/f2fs.h.
const fn _io(magic: u8, nr: u8) -> u32 { (magic as u32) << 8 | nr as u32 }
const fn _ior(magic: u8, nr: u8, size: u32) -> u32 { (2 << 30) | (size << 16) | (magic as u32) << 8 | nr as u32 }
pub const F2FS_IOC_COMPRESS_FILE: u32 = _io(0xf5, 24);        // 0xf518
pub const F2FS_IOC_DECOMPRESS_FILE: u32 = _io(0xf5, 23);      // 0xf517
pub const F2FS_IOC_GET_COMPRESS_BLOCKS: u32 = _ior(0xf5, 17, 8);      // 0x8008f511
pub const F2FS_IOC_RELEASE_COMPRESS_BLOCKS: u32 = _ior(0xf5, 18, 8);  // 0x8008f512
pub const F2FS_IOC_RESERVE_COMPRESS_BLOCKS: u32 = _ior(0xf5, 19, 8);  // 0x8008f513
pub const FS_COMPR_FL: u64 = 0x0000_0004; // linux/fs.h, FS_IOC_GETFLAGS/SETFLAGS inode flag

pub fn set_compress_flag(file: &File) -> io::Result<()>;   // FS_IOC_SETFLAGS |= FS_COMPR_FL (read-modify-write via GETFLAGS first)
pub fn has_compress_flag(file: &File) -> io::Result<bool>; // FS_IOC_GETFLAGS & FS_COMPR_FL
pub fn compress_file(file: &File) -> io::Result<()>;       // F2FS_IOC_COMPRESS_FILE, no arg
pub fn get_compress_blocks(file: &File) -> io::Result<u64>; // F2FS_IOC_GET_COMPRESS_BLOCKS, out u64
pub fn release_compress_blocks(file: &File) -> io::Result<u64>; // RELEASE, returns released cblocks
pub fn reserve_compress_blocks(file: &File) -> io::Result<u64>;  // RESERVE, returns reserved cblocks
```

  Const arithmetic (asm-generic/ioctl.h: `_IOC(dir,type,nr,size) = (dir<<30)|(size<<16)|(type<<8)|nr`, `_IOC_READ = 2U`): `_IO(0xf5,24) = 0xf518`, `_IO(0xf5,23) = 0xf517`, `_IOR(0xf5,17,u64) = (2<<30)|(8<<16)|(0xf5<<8)|17 = 0x8008f511`, RELEASE = 0x8008f512, RESERVE = 0x8008f513 — compute with explicit const fns and assert these exact values; cite asm-generic/ioctl.h for the bit layout. (NOTE: kernel headers use `_IOR` for RELEASE/RESERVE even though data is copied back out — the direction bit is cosmetic there; cite the header verbatim and match its encoding.)

- [ ] **Step 1: Failing tests** (pure, Linux):

```rust
#[test]
fn ioctl_numbers_match_kernel_encoding() {
    // asm-generic/ioctl.h: _IO = dir0|size0|magic<<8|nr; _IOR(dir=1, size=8).
    assert_eq!(F2FS_IOC_COMPRESS_FILE, 0x0000_f518);
    assert_eq!(F2FS_IOC_DECOMPRESS_FILE, 0x0000_f517);
    assert_eq!(F2FS_IOC_GET_COMPRESS_BLOCKS, 0x8008_f511);
    assert_eq!(F2FS_IOC_RELEASE_COMPRESS_BLOCKS, 0x8008_f512);
    assert_eq!(F2FS_IOC_RESERVE_COMPRESS_BLOCKS, 0x8008_f513);
}

#[test]
fn compr_flag_value_is_0x4() {
    assert_eq!(FS_COMPR_FL, 0x4); // linux/fs.h FS_COMPR_FL, cited
}
```

  (Verify the computed values against `/usr/include/linux/f2fs.h` by expanding the `_IOR` macro manually BEFORE writing the asserts — Step 3 cites the derivation.)

- [ ] **Step 2: Verify failure** — `cargo test -p fscompress f2fs` FAIL (module missing).
- [ ] **Step 3: Implement** the module: consts with the derivation comment; flag helpers via `rustix::io::ioctl` — CHECK how existing code does ioctl (grep `ffi::` and `rustix` usage in `crates/fscompress/src/ffi.rs` and `crates/fs-core/src/fs/os/linux.rs` for the FICLONE/defrag pattern; follow that exact pattern for raw ioctl with u64 args). `set_compress_flag` is GETFLAGS→or-flag→SETFLAGS with the u64 the kernel expects (FS_IOC_GETFLAGS takes a pointer to long — use i64/u64 pointer per the existing ffi conventions). Error mapping: raw errno preserved (callers classify).
- [ ] **Step 4: Verify** — tests PASS; gates PASS.
- [ ] **Step 5: Commit** — `feat(fscompress): f2fs ioctl plumbing — compress flag, compress/blocks/release/reserve`

### Task 3: The F2fs backend — routes, metric, classify

**Files:**
- Create: `crates/fscompress/src/f2fs_backend.rs` (the `F2fsBackend` implementing `Backend`; user/fs mode dispatch; classify fn) — or extend `f2fs.rs` if the implementer prefers one file under 400 lines; say which in the report.
- Modify: `crates/fscompress/src/run.rs` (`backend_for`: Linux `Kind::F2fs => &f2fs::F2FS_BACKEND`; `--release-blocks` flag plumb-through: `Config` gains `release_blocks: bool` via `cli.rs` — new `--release-blocks` arg, f2fs-only semantics enforced at routing: if set and kind != F2fs → skip `release-blocks-unsupported` with remedy "f2fs only"; process_one passes it into `FileCtx` — EXTEND `FileCtx` with `release_blocks: bool`, defaulting false in every other backend's construction site).
- Modify: `crates/fscompress/src/backend.rs` (`FileCtx` field; doc comment)
- Modify: `crates/fscompress/src/cli.rs` (`--release-blocks` arg + Config field)
- Test: `crates/fscompress/src/f2fs_backend.rs` (pure classify tests + live harness test)

**Interfaces:**
- Consumes: Task 2's f2fs.rs functions; `swap_rewrite_with(pre_flags)` (NTFS Task 5); `decide::plan`; `Outcome`/`SkipKind`; `delta_known` (NTFS Task 5 — f2fs default route sets `delta_known: false` because st_blocks lies; `--release-blocks` route sets `delta_known: true` with the released bytes).
- Produces: `pub static F2FS_BACKEND: F2fsBackend;` (`Backend::process_file`); pure `fn classify_outcome(before: u64, after: u64) -> Outcome` (equal → AlreadyCompressed — the WOF rule; shrink → Compressed); `Config.release_blocks: bool`; report key `release-blocks-unsupported`; the probe `pub fn f2fs_supports_compress_cached(dir: &Path) -> io::Result<bool>` (st_dev-keyed cache — copy the ntfs_probe cache pattern).

**Route logic (spec §4/§5a, binding):**

```text
process_file(ctx):
  1. decide::plan(extents, algo.is_some(), skip_shared) — Already/SkipShared as everywhere.
  2. Probe (cached per st_dev): scratch empty file + set_compress_flag + write 1MiB 'A'
     + get_compress_blocks > 0. Probe false → Skipped(CompressionUnsupported) with
     warn naming the mount options remedy.
  3. If has_compress_flag(file)? and GET_COMPRESS_BLOCKS == 0 → AlreadyCompressed
     (flagged and fully compressed — nothing held).
     NOTE: ENCODED-FIEMAP already covers this via decide::plan (spec §5.1) —
     this explicit check is the belt to decide's suspenders; keep both, comment why.
  4. dry_run → Compressed { equal pair, delta_known:false, .. } (the report renders
     the held-blocks phrasing).
  5. Route selection: try the user-mode ioctl path FIRST if the volume is
     compress_mode=user (probe records which mode worked: probe tries
     COMPRESS_FILE on the scratch; ENOTTY/EINVAL → fs mode).
     - user mode: compress_file(file)?
       + if ctx.release_blocks: release_compress_blocks(file)? → freed = released*4096;
         Outcome::Compressed { allocated_before: st_blocks*512 pre, allocated_after: post,
         delta_known: true, unshared: decide::shared_bytes } — REAL bytes, remedy in
         the warn: "file is write-locked until F2FS_IOC_RESERVE_COMPRESS_BLOCKS".
       + else: Outcome::Compressed { delta_known: false, allocated pair equal (held), .. }
         — the report renders the held-blocks phrasing ("blocks held; space visible
         after F2FS_IOC_RELEASE_COMPRESS_BLOCKS (--release-blocks)").
     - fs mode: swap_rewrite_with(path, data_ranges, dry_run,
         Some(&|p| set_compress_flag(File::open(p)?)))  — flag on the EMPTY temp
         (EOPNOTSUPP on non-empty, the live-verified constraint); then
         get_compress_blocks for the held report (delta_known:false unless release_blocks,
         which works here too: RELEASE after the swap).
  6. Error mapping: ENOTTY/EINVAL/EOPNOTSUPP on the compress ioctl →
     Skipped(CompressionUnsupported); other errors → Err (io-error skip upstream).
```

- [ ] **Step 1: Failing pure tests**:

```rust
#[test]
fn classify_equal_pair_is_already() {
    assert!(matches!(classify_outcome(2048, 2048), Outcome::AlreadyCompressed));
}

#[test]
fn classify_shrink_is_compressed() {
    assert!(matches!(classify_outcome(2048, 512), Outcome::Compressed { .. }));
}
```

- [ ] **Step 2: Verify failure**, implement the module per the route logic block, wire `--release-blocks` (cli → Config → FileCtx → backend), keep every other FileCtx construction site compiling (default false).
- [ ] **Step 3: Live harness test** (gated `FSCOMPRESS_F2FS_TEST_DIR`, skip-with-eprintln if absent; the executor's mount /tmp/f2fs-mnt qualifies):

```rust
// f2fs_backend.rs tests:
// - flag-on-empty + write + GET_COMPRESS_BLOCKS > 0 (user-mode, like the spec §5 probe)
// - full pipeline: 1MiB 'A' → route → GET_COMPRESS_BLOCKS reflects held savings;
//   content hash unchanged; second run: AlreadyCompressed (held ENCODED extents)
// - --release-blocks: released bytes reported, file write-locked (write fails),
//   RESERVE restores writability (use the reserve helper in the test cleanup!)
```

- [ ] **Step 4: Verify** — full suite (env-gated) PASS; three-target gates PASS; live harness PASS against /tmp/f2fs-mnt (compress_mode=user, lz4:7 — mounted by the controller; if unmounted, ask the controller, do NOT mount yourself).
- [ ] **Step 5: Commit** — `feat(fscompress): f2fs backend — user/fs routes, held-blocks metric, --release-blocks`

### Task 4: fsparse/README/docs polish

**Files:**
- Modify: `README.md` (fscompress matrix row gains f2fs; the compress-phase section gains the release-blocks paragraph; fsparse row already lists f2fs — verify)
- Modify: `crates/fscompress/src/cli.rs` (help text for `--release-blocks`: f2fs-only, write-lock warning, RESERVE remedy)
- Test: existing report tests (extend `render_speaks_the_spec_phrasing` with the held-blocks line assertion)

**Interfaces:**
- Consumes: everything above.
- Produces: report rendering for the held class: `compressed (blocks held; space visible after F2FS_IOC_RELEASE_COMPRESS_BLOCKS): N` — assert in the formatter test; README claims match code keys exactly.

- [ ] **Step 1: Failing formatter test** (follow the existing `algo-required-ntfs` assertions' style in run.rs tests):

```rust
#[test]
fn f2fs_held_blocks_renders_without_byte_figure() {
    // delta_known=false + the f2fs phrasing: the line names the ioctl remedy,
    // never a freed-bytes figure.
}
```

- [ ] **Step 2: Verify failure; implement; verify PASS.**
- [ ] **Step 3: README**: fscompress matrix row (line ~29) gains `f2fs (--algo lz4|zstd|lzo; compress_mode=user ioctl or fs-mode copy-swap; --release-blocks for real savings — write-locks until RESERVE)`. The NTFS paragraph pattern is the model — dense, honest, remedy-named. Add one sentence on Android/OpenHarmony expectations per spec §6a: private dirs and rooted devices get full functionality; shared storage (FUSE) skips loudly even with All files access, because the compression ioctls are not passthrough operations.
- [ ] **Step 4: Verify** — full suite; three-target gates.
- [ ] **Step 5: Commit** — `docs+report: f2fs matrix, held-blocks rendering, --release-blocks help`

### Task 5: Windows live check is NOT needed; final VM-passing note

No code. The executor records in the task report that f2fs is Linux-only (Windows routes untouched; gates prove it), and runs one final full-suite + gates pass as the branch-closing verification.

- [ ] **Step 1:** `FSCOMPRESS_ALLOW_NO_COMPRESSION=1 CARGO_BUILD_BUILD_DIR=$PWD/target cargo test --workspace` PASS; three gates PASS; record in report. Commit nothing (unless earlier tasks left uncommitted fixups — then commit them as their own fixes).
