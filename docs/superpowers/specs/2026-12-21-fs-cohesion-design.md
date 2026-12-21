# FS cohesion — per-filesystem models implementing per-tool traits — design

Date: 2026-12-21
Status: design approved in discussion, pending spec review
Builds on: `2026-10-06-os-port-design.md` (the OS seam, §2.1)

## 1. Problem

The codebase already has a clean OS seam: `core/fs/os/{linux,macos,windows}.rs`
with a single `PlatformBackend` alias — the cfg lives there, once. The
filesystem axis has no seam: FS-dialect knowledge is smeared across each
tool's flat namespace (`compress/{btrfs,f2fs,ffi,ntfs_probe,windows,
macos_compress}.rs`, `dedup/macos.rs`), mixing OS-level primitives into tool
directories, and `engine.rs` hand-branches on `target_os` (lines 26, 222,
298).

The domain observation driving the design: in this area the axes are not
orthogonal — what a filesystem can do is a function of the (OS × FS) pair
(ntfs3 on Linux speaks Linux syscalls). The real axis is **FS capability**;
the OS is just the access mechanism. So the seam should be per-filesystem.

Scope decision: all three tools (compress, dedup, sparse) in one pass.
Migration strategy: small mechanical steps, full test run green after each.

## 2. The two axes and the classification rule

- **OS code** — knows platform numbers: whence values, errno semantics,
  handle/descriptor APIs, ioctl buffer layout. Lives only in
  `core/fs/os/{linux,macos,windows}.rs`. Moves here from the tools:
  `FSCTL_SET_COMPRESSION` / `FSCTL_SET_SPARSE` (from `compress/windows.rs`),
  the libcompression wrapper and decmpfs xattr primitives (from
  `compress/macos_compress.rs` — they are OS facilities working on any
  macOS filesystem).
- **FS code** — knows a filesystem's dialect: ioctl magic (f2fs `0xf5`,
  btrfs defrag), xattr protocols (`system.ntfs_attrib`), empirical probes.
  Lives in `core/fs/model/<fs>.rs` (see §3).
- **Tool logic** — orchestration, decisions, reports. Knows neither OS nor
  FS: talks to `PlatformBackend` and to the trait of its axis only.

Classification rule: does the code know ioctl numbers / struct layouts /
xattr names (FS), or the platform's whence/errno/handle API (OS)?

Edge case, pinned: ntfs3-on-Linux is FS=NTFS accessed through OS=linux;
its probe (`ntfs_probe.rs`) lands in `model/ntfs.rs` and uses only
`os/linux.rs` primitives.

## 3. Per-FS structures implementing per-tool traits

The unit of organization is the filesystem, not the tool. Traits stay
per-tool (each tool's contract is genuinely different); implementations are
per-FS structs in one place:

- `core/fs/model/traits.rs` — the three trait definitions. They live in
  core, not in the tools, because core cannot depend on the tools (the
  dependency arrow is single: tools → core). Semantically they remain
  per-tool contracts.
- `core/fs/model/{btrfs,f2fs,ntfs,apfs,xfs,refs,...}.rs` — one struct per
  filesystem, implementing every trait it supports:

```rust
// core/fs/model/btrfs.rs
pub struct Btrfs;
impl CompressFs for Btrfs { /* defrag route, per-file property policy */ }
impl ShareFs for Btrfs    { /* FIDEDUPERANGE, Range granularity */ }
// SparseFs not implemented — generic PlatformBackend punch already covers it
```

- `core/fs/model/mod.rs` — the single factory:
  `detect(path) -> DetectedFs`, carrying
  `compress: Option<&'static dyn CompressFs>`,
  `share: Option<&'static dyn ShareFs>`,
  `sparse: Option<&'static dyn SparseFs>`. Each tool takes its axis and
  knows nothing else. All cfg selection lives in this factory.

Adding support for a filesystem = one file + one line in `detect`.

### The three contracts

All answer one question: "what can the filesystem under this path do, and
by what mechanism". `None` from the route method is the single source of
unsupported-skips (loud, naming the FS — never silent success).

**`CompressFs`** — can this FS store a file natively compressed, and how.
- `route() -> Option<CompressRoute>`: `BtrfsDefrag` (compressing defrag
  ioctl + per-algo property checks), `F2fsCompress` (release/reserve ioctls
  + `FS_COMPR_FL`), `Ntfs3Write` (attribute probe; compresses on write only),
  `MacosDecmpfs` (decmpfs xattr + libcompression), `WindowsCompression`
  (`FSCTL_SET_COMPRESSION`).
- `per_file_policy(file, algo) -> Policy` — dialect-specific refusals:
  btrfs `compression=no` → `CompressionUnsupported`; zlib over the decmpfs
  inline-xattr size limit → `TooLargeForInline` (remedy `--algo lzfse`);
  algo with no per-file knob → `AlgoRejected`. This is where SkipKind
  decisions currently smeared across `backend.rs`/`run.rs` converge.
- optional `probe(path)` — empirical verdicts (ntfs3 pre-6.15).

**`ShareFs`** — can this FS share data between files, at what granularity.
- `route() -> Option<ShareRoute>`: `Fideduperange` (Linux, range),
  `RefsBlockClone` (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`, range),
  `ApfsClonefile` (whole-file only).
- `granularity() -> Granularity` — `Range { min_block }` vs `WholeFile`;
  the pipeline reads this to decide anchor-block indexing vs whole-file
  hashing (knowledge currently split between `pipeline.rs` and
  `dedup/macos.rs`).
- act primitives: `share_range()` / `clone_file()` — the syscalls, through
  OS primitives. The tmp-swap / metadata-restore protocol stays in tool
  logic (identical across routes).

**`SparseFs`** — does this FS support holes, at what alignment.
- `route() -> Option<SparseRoute>`: `PunchHole` (fallocate / `F_PUNCHHOLE`
  / `FSCTL_SET_ZERO_DATA`), composed over the existing `PlatformBackend`
  punch primitives.
- `alignment(path) -> u64` — block-size/alignment logic moves here from
  its spread across `sparse/run.rs`.

### Trait definitions (sketch)

```rust
// core/fs/model/traits.rs
pub trait CompressFs: Sync {
    fn route(&self) -> Option<CompressRoute>;
    fn per_file_policy(&self, file: &File, algo: Algo) -> Policy;
    fn probe(&self, dir: &Path) -> io::Result<ProbeVerdict> { ... } // default: none
}
pub trait ShareFs: Sync {
    fn route(&self) -> Option<ShareRoute>;
    fn granularity(&self) -> Granularity;
    fn share_range(&self, a: &File, a_off: u64, b: &File, b_off: u64, len: u64) -> io::Result<()>;
    fn clone_file(&self, src: &Path, dst: &Path) -> io::Result<()>;
}
pub trait SparseFs: Sync {
    fn route(&self) -> Option<SparseRoute>;
    fn alignment(&self, path: &Path) -> io::Result<u64>;
}
```

Final signatures are fixed at implementation time; the shape (route as the
single Option, act primitives over OS primitives, pure decisions returned
as typed verdicts) is the contract.

## 4. Data flow

(compress example) `run.rs` → `model::detect(path) -> DetectedFs` →
`detect.compress` → `route()`. `None` = unsupported-fs skip (single
source). `Some(route)` = per-file loop asking `per_file_policy`, invoking
the route mechanics which internally call `core/fs/os/` primitives. Tool
logic never sees cfg except through the factory; the hand-written
`#[cfg(target_os)]` branches in `engine.rs`, `compress/run.rs`, and
`dedup/pipeline.rs` disappear.

## 5. Error handling

Three levels, one per layer:

- **OS primitives** (`core/fs/os/`) return raw `io::Result` with platform
  errno/NTSTATUS semantics — they translate syscalls, they decide nothing.
- **FS models** (`core/fs/model/`) translate dialect outcomes into typed
  verdicts: btrfs defrag `EOPNOTSUPP` → `Policy::CompressionUnsupported`,
  ntfs3 "won't answer honestly" → `ProbeVerdict`. Infrastructure errors
  (permissions, IO failure) propagate up as `io::Error` — a model never
  swallows them into a skip.
- **Tool logic** is the only place an error becomes a decision: a named
  skip (`SkipKind`), a file-level `Err` in the report, or a run abort.
  The os-port rule stands: unsupported is always a loud, FS-named skip.

## 6. Testing

- **OS primitives**: unit tests of pure logic (request encoding, buffer
  layout) on every platform, const-asserts on numbers — the
  verification-first discipline (os-port §2.2) is preserved.
- **FS models**: dialect decisions (`per_file_policy`, probe arithmetic,
  plan arithmetic) tested as pure functions on all platforms; live checks
  (btrfs/f2fs loop-mounts, ntfs3, Windows VM) remain in integration tests,
  re-anchored to the new structure.
- **Tool logic**: existing pipeline/run tests unchanged — they are the
  regression net for behavior preservation.

Success criteria per migration step: `cargo test` green;
`cargo check --target aarch64-apple-darwin` and
`--target x86_64-pc-windows-gnu` green; Linux behavior byte-for-byte
unchanged (reports, skip keys, messages).

## 7. Migration order

1. **Skeleton**: `core/fs/model/` with `detect()` + `DetectedFs` returning
   only `FsKind` (delegating to `core/fs/kind.rs`). Compiles, changes
   nothing.
2. **sparse**: convert the simplest tool to the factory; introduce
   `SparseFs` with the single `PunchHole` route. Proves the seam live.
3. **compress**: one FS per step — `btrfs` → `f2fs` → `ntfs` (+probe) →
   `apfs` (+libcompression/decmpfs into `os/macos.rs`) → `windows`
   (`FSCTL_SET_COMPRESSION` into `os/windows.rs`).
4. **dedup**: `ShareFs`; `dedup/macos.rs` → `model/apfs.rs` (pure half
   stays in tool logic); ReFS logic → `model/refs.rs`.
5. **Cleanup**: delete the `engine.rs` cfg branches, the old files, and
   the `#![allow(dead_code)]` patches where no longer needed.

## 8. Non-goals

- No new crates; the single-crate family layout stands (os-port §2.1).
- No behavior change on any platform.
- No renaming beyond what the moves require.
- No new filesystem support added during the refactor.
