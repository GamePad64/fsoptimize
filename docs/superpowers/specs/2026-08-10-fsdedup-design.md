# fsdedup — design

**Date:** 2026-08-10
**Status:** approved

## 1. Context and goal

[bees](https://github.com/Zygo/bees) is a block-level deduplicator for btrfs written in C++: a daemon that
continuously scans the extent tree, hashes 4K blocks into a fixed-size lossy hash table,
and shares matches via `FIDEDUPERANGE`.

We are writing a Rust replacement that is not a drop-in port but a **new design inspired by bees**. We take the algorithmic core
(hash blocks → look for matches → share via kernel dedup) from bees; the data structures,
state format, and CLI are designed from scratch for Rust and modern crates. Compatibility with
`beeshome`/`beeshash.dat`/`beescrawl.dat` is not promised.

Success criteria: the code is simpler and clearer than the original, a bug in it cannot corrupt user
data, it works without root, and the architecture does not lock us into btrfs.

## 2. Target filesystems

The first version implements a single strategy — file-by-file traversal — which works identically
on all reflink filesystems. There is no btrfs-specific code at all.

| FS | Traversal | Reverse mapping | Dedup | Status |
|---|---|---|---|---|
| btrfs | walk + `FIEMAP` | — | `FIDEDUPERANGE` | v1 |
| XFS (reflink) | walk + `FIEMAP` | — | `FIDEDUPERANGE` | later |
| bcachefs | walk + `FIEMAP` | — | `FIDEDUPERANGE` (verified by probe) | later |
| APFS | walk | — | `clonefile(2)` only, whole files | later, degraded backend |

Support for a specific filesystem is determined not by filesystem type but by a **runtime capability probe** (§7).
So the question of "does bcachefs accept `FIDEDUPERANGE` rather than only `FICLONERANGE`" does not need
an answer at design time: the tool will check by itself. This also covers older kernels.

APFS is fundamentally different: there is no range dedup there, only `clonefile(2)` —
creating a CoW copy of an entire file. "Dedup" on APFS is only possible as "verify that files
are identical → replace one with a clone of the other", and that is a different semantic: not atomic, and only
whole files. The APFS backend will honestly declare its reduced capabilities.

## 3. Decisions made

| Decision | Choice | Why |
|---|---|---|
| Compatibility with bees | No | Freedom in data structures; compatibility gains nothing in a language switch |
| FS coverage | btrfs now, trait seam for the rest | File-by-file traversal is needed for XFS/bcachefs anyway |
| Operating mode | one-shot; daemon later | Easier to test and debug; the daemon builds on the same core |
| Traversal strategy | File walk only | No root needed; the same code works on all target filesystems |
| Index | `Index` trait, default in-memory | Faster than a persistent one; a persistent one is added through the same door |
| Block selection | Content anchors at 1/32 | A full index of 4K blocks is ~13 GB and 268 million lookups per 1 TB |
| Hash | `xxh3_64` | The kernel verifies bytes itself, cryptographic strength is not needed; ~10 GB/s |
| Pipeline | Option A (rayon over files) | Shortest path to a working tool |
| Target pipeline | Option C (actors) | Lock-free index, backpressure; the move is prepared via seams |

### 3.1. Why content anchors

Indexing every 4K block is not feasible: at 1 TiB of data that is 268 million entries.

| Scheme | Entries per 1 TB | In-memory index | Lookups |
|---|---|---|---|
| All 4K blocks | 268 million | ~15 GB | 268 million |
| Anchors 1/8 | 33 million | ~1.9 GB | 33 million |
| **Anchors 1/32 (default)** | **8.4 million** | **~470 MB** | **8.4 million** |

Memory estimate: an index entry is a `Location` (40 bytes: `FileId` 16 bytes + `Arc<Path>` 16 bytes +
an 8-byte offset) plus an 8-byte hash key plus the overhead of the sharded `DashMap`
these entries live in (hashbrown control bytes, load-factor headroom) — about
56 bytes per entry in steady state. Growth happens one shard at a time: `DashMap`
splits the table into roughly `4 × ncpus` independent hashbrown shards, so the rehash peak is a small
increment over steady state, not a multiple of it. The index is entirely in memory, unbounded,
and grows with the volume of scanned data — there is no upper limit and no eviction.

A block becomes an anchor if `hash & (anchor_rate - 1) == 0`. The filter is applied to the **content**
of a block, not its number, and this is a mandatory property: if we picked "every 32nd block by
offset", identical blocks at different positions in different files would hit the index
inconsistently — block #32 of file A and block #5 of file B match, but only the first is in the index,
and the match is lost. The content filter prevents this: identical blocks are either both anchors or
neither is.

**What this scheme does not give: shift resilience.** Blocks are cut at fixed offsets
that are multiples of `--block-size`, so a duplicate shifted by a non-multiple number of bytes matches
no block and is not found at all. Shift invariance requires real content-defined chunking
with a rolling hash (as in restic/borg); the first version does not have it. The target scenarios — file copies,
snapshots, VM images, backups — produce aligned duplicates, so the limitation is acceptable. CDC remains
a possible future extension.

The filter design implies a constraint: `--anchor-rate` must be a power of two. A value that is
not a power of two is rejected at argument parsing. Likewise, `--block-size` must be
a multiple of the filesystem block size from `Capabilities` — otherwise, aligning ranges for
`FIDEDUPERANGE` becomes inexpressible; the check runs right after the capability probe.

The cost is losing short duplicates. A region of N blocks is caught with probability
`1 - (1 - 1/rate)^N`: at 1/32, a 128 KiB region is ~64%, 512 KiB — ~98%, 1 MiB — ~99.97%. For
target scenarios (VM images, backups, snapshots, duplicate media) that is enough, and `--anchor-rate`
remains a single clear parameter instead of "how many gigabytes of RAM to give the table".

### 3.2. Why pipeline A now and C later

`ractor` and `kameo` are tokio-oriented, while our workload consists of blocking syscalls
(`pread`, `ioctl`). When moving to option C, they should be honestly compared against plain OS threads on
`crossbeam-channel`: an actor framework might lose here on both simplicity and
`spawn_blocking` overhead. The decision is made at the transition, not now.

## 4. Architecture

One binary, one-shot:

```
fsdedup scan <path>... [--dry-run] [-j N]
                       [--block-size 4K] [--anchor-rate 32] [--min-match 64K]
                       [--exclude GLOB]... [--one-file-system] [--strict] [--verbose]
```

Layers top-down: `cli → pipeline → stages → {Index, FsBackend}`. Both lower entities are traits.

```
src/
  main.rs        CLI (clap), building Config, launch
  config.rs      Config and defaults
  types.rs       message types between stages
  index/
    mod.rs       trait Index
    memory.rs    DashMap implementation (default)
  fs/
    mod.rs       trait FsBackend + Capabilities + probe()
    linux.rs     FIEMAP + FIDEDUPERANGE
    ffi.rs       raw ioctl structures
  stage/
    walk.rs      tree traversal and filtering
    hash.rs      reading extents → blocks → hashes → anchors
    matcher.rs   extending the match left/right
    dedup.rs     plan and execution
  pipeline.rs    option A: rayon orchestration
  report.rs      statistics and output
```

**The main structural rule: stages know nothing about orchestration.** Each one is a function of the form "take a
message, return a message", depending only on `types.rs` and the traits. All parallel
machinery lives exclusively in `pipeline.rs`. Moving to option C = rewriting one file;
the stages are untouched.

## 5. Types and traits

```rust
struct FileId   { dev: u64, ino: u64 }
struct FileRef  { id: FileId, path: Arc<Path> }
struct Location { file: FileRef, offset: u64 }
struct Anchor   { hash: u64, loc: Location, phys: u64 }
struct Match    { src: Location, dst: Location, len: u64 }

struct Extent { logical: u64, physical: u64, len: u64, flags: ExtentFlags }
struct Capabilities { dedup: bool, fiemap: bool, block_size: u32 }
enum DedupOutcome { Deduped(u64), Differs, Unsupported }

trait Index: Send + Sync {
    /// Inserts an anchor. If the hash is already known, returns the previously stored
    /// location and does NOT overwrite it.
    fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location>;
    fn len(&self) -> usize;
}

trait FsBackend: Send + Sync {
    fn probe(&self, dir: &Path) -> Result<Capabilities>;
    fn extents(&self, file: &File) -> Result<Vec<Extent>>;
    fn read_at(&self, file: &File, buf: &mut [u8], offset: u64) -> Result<usize>;
    fn dedup(&self, src: &File, src_off: u64,
                    dst: &File, dst_off: u64, len: u64) -> Result<DedupOutcome>;
}
```

`FileId` is stored separately from the path because the path is an unreliable identifier: between traversal and
opening, the file could have been renamed or swapped. After opening a file, we compare `dev`/`ino` with what
we saw during traversal and skip it on mismatch.

Dedup between different devices is impossible (`EXDEV`), so the `Index` is created **one per
`dev`**.

## 6. Data flow

1. **walk** — `ignore::WalkBuilder` in parallel mode (we turn off gitignore logic but
   get ready-made glob filtering). We drop everything except regular files; do not follow
   symlinks; with `--one-file-system` we cut by `dev`; skip files smaller than `--min-match`.

2. **hash** (one rayon worker per file) — open `O_RDONLY`, verify `FileId`, `FIEMAP` → list of
   extents. We skip holes, `FIEMAP_EXTENT_UNWRITTEN` (prealloc) and `FIEMAP_EXTENT_DATA_INLINE`
   (there is nothing to dedup in btrfs inline data). We read an extent in `--block-size` chunks and compute
   `xxh3_64`. Compressed extents are handled transparently: dedup works with logical ranges,
   and the kernel deals with compression itself.

3. **anchor** — a block becomes an anchor when `hash & (anchor_rate - 1) == 0`.

4. **index** — `insert_or_get(hash, loc)`. A foreign location came back → candidate. The role rule
   is fixed and does not depend on the scheduler: **the location stored earlier in the index becomes
   the source (`src`), the current one — the target (`dst`)**. The index never overwrites an existing
   entry, so the source for a given content is always the block that was encountered
   first. The case where both locations belong to the same file is allowed and handled on par
   with the rest.

5. **matcher** — we read data around both locations and extend the match left and right to
   the real boundaries, stopping at file boundaries. Shorter than `--min-match` — drop it: small dedups
   cause fragmentation more expensive than the space saved.

6. **guard** — if the physical addresses from `FIEMAP` match across the whole range, the region is already
   shared, no work needed.

7. **dedup** — align the start and length to the filesystem block boundary (the kernel accepts the
   tail up to EOF unaligned) and call `FIDEDUPERANGE`, splitting long ranges into chunks: the kernel
   limits the volume of a single call.

In option A, steps 2–7 run sequentially inside a single rayon worker. In option C, exactly
these stages become actors, and the types from §5 become the messages between them.

## 7. Safety and correctness

The main argument of the architecture: `FIDEDUPERANGE` is an atomic kernel operation that **verifies
the bytes** of both ranges under a lock itself before sharing anything. No match — it returns
`FILE_DEDUPE_RANGE_DIFFERS`, and nothing changes.

Two practical consequences:

- **A hash collision cannot corrupt data.** This is why the non-cryptographic 64-bit `xxh3`
  is safe here: a collision wastes read bytes, not data. This is
  a fundamental difference from tools that deduplicate by hash match or via
  hardlinks — those need a cryptographically strong hash because they make the decision themselves.
- **A race cannot corrupt data.** Between our read and the ioctl call, the file may be rewritten;
  the kernel will catch it.

What the tool never does: does not write file data, does not delete files, does not create
hardlinks, does not change permissions or ownership. Only extent references change. The worst realistic
damage is **fragmentation**; `--min-match` protects against it.

Edge cases: a read-only snapshot can be a source but not a target — we catch the failure and skip it.

**Capability probe at startup.** On the target filesystem we create a temporary file, write two identical
blocks, and try to dedup them against each other. If it fails, we abort immediately with a clear message rather than
after an hour of scanning. The probe runs once per `dev` and fills `Capabilities`.

**`--dry-run`** does everything except the final ioctl. Since nothing is actually
shared, a naive count would overstate savings — the same region would be counted twice.
So in dry-run we track already-planned ranges and subtract them: the estimate comes out
exact, not an upper bound.

**Signals.** `SIGINT`/`SIGTERM` → an atomic flag; finish the current ioctl, print the report,
exit. Interruption is safe at any moment: after each filesystem call, state is consistent.

## 8. Error handling

An error on one file does not sink the run: we write to `tracing` and continue, and at the end produce a summary
broken down by cause. We classify explicitly:

| Code | Meaning | Reaction |
|---|---|---|
| `EACCES` / `EPERM` | No permission on the file | Skip, counter |
| `EOPNOTSUPP` | The FS cannot dedup | Fatal at the probe stage |
| `EINVAL` | Unaligned range | Our bug — log loudly |
| `EROFS` | Target in a read-only snapshot | Skip, counter |
| `ETXTBSY` | File is being executed | Skip, counter |
| `EXDEV` | Different devices | Should not happen: index is sharded by `dev` |
| `FILE_DEDUPE_RANGE_DIFFERS` | Data diverged | Not an error, an expected outcome |

Internally — `thiserror`, at the CLI boundary — `anyhow`. Return codes: `0` — the run completed (even if
there were skips), `1` — a fatal error. The `--strict` flag makes any skip a nonzero exit code.

## 9. Testing

**Unit, without a filesystem.** Stages are built on traits, so we substitute an in-memory
index and a fake `FsBackend` over `Vec<u8>`. Coverage: anchor selection; match extension (stopping
at file start, at file end, a match within one file, overlapping ranges); the
`--min-match` cutoff; boundary alignment. Match extension is additionally exercised through `proptest`:
we generate pairs of buffers and check that the found range is truly the maximal
matching one.

**Integration on a live filesystem**, in `tempfile` inside a working btrfs partition, without root. The end-to-end
invariant in each test: **the checksum of each file's contents before and after matches**.
This is a direct check that the data is intact, not an indirect one. Additionally — `FIEMAP` before and after:
deduplicated ranges must converge on physical addresses.

Scenarios:

- two identical files;
- a partial match;
- a match shifted by a whole number of blocks — caught;
- a match shifted by a non-multiple number of bytes — **not** caught: the test records this as
  a deliberate limitation, so a regression in the opposite direction is also visible;
- a rerun performs zero operations (idempotency);
- a file with holes and a sparse file;
- a file smaller than `--min-match`;
- a read-only file;
- a file modified between scan and dedup — we expect `DIFFERS` and intact data;
- comparing `--dry-run` with a real run: the predicted savings match the actual.

If the capability probe fails, the integration tests are **skipped** with a clear message rather than
failing.

Observability: `tracing` with `--verbose`, progress via `indicatif`, the final report — files and
bytes scanned, anchors, candidates, dedups performed, bytes freed, skips by
cause.

## 10. Dependencies

All verified on crates.io 2026-08-10.

| Crate | Version | Role |
|---|---|---|
| `clap` | 4 | CLI |
| `walkdir` | 2.5 | Tree traversal |
| `globset` | 0.4 | `--exclude` filters |
| `rayon` | 1 | Parallelism in option A |
| `dashmap` | 6 (stable, not 7.0-rc) | Sharded in-memory index |
| `xxhash-rust` | 0.8 | `xxh3_64` |
| `libc` | 0.2 | `ioctl`, `statfs` |
| `signal-hook` | 0.4 | Handling `SIGINT`/`SIGTERM` |
| `tracing` + `tracing-subscriber` | 0.1 / 0.3 | Logs |
| `indicatif` | 0.18 | Progress |
| `thiserror` / `anyhow` | 2 / 1 | Errors |
| `tempfile`, `assert_cmd`, `predicates`, `proptest` | — | Tests |

There is no ready-made crate for `FIDEDUPERANGE`: `reflink-copy` only knows `FICLONE` (cloning a whole
file). For `FIEMAP` there is `fiemap 0.2.0`, but it has not been updated in a long time. We write both ioctls ourselves in
`fs/ffi.rs`.

Two refinements to the initial list, made while working out the FFI:

- **`libc` instead of `rustix`.** The typed `ioctl` in `rustix` is designed for a fixed-size
  structure, while `struct fiemap` has a variable tail of `fiemap_extent` that has to be placed in a
  separate buffer. A direct `libc::ioctl` in a small `unsafe` block is more honest and shorter here. Everything else is covered by the standard library: `FileExt::read_at` gives
  `pread`, `MetadataExt` — `st_dev`/`st_ino`. A separate `rustix` dependency is no longer needed.
- **`walkdir` + `globset` instead of `ignore`.** Parallel traversal is not needed: the heavy part is reading and
  hashing data, which rayon parallelizes, while traversal feeds files lazily through `par_bridge`.
  An explicit `GlobSet` is clearer than the whitelist/blacklist semantics of `ignore::overrides`.

Versions verified by lockfile resolution on 2026-08-10.

## 11. What is deliberately absent from the first version

- The daemon and reacting to filesystem changes.
- A persistent index and resumption between runs.
- btrfs-specific extent-tree traversal via `TREE_SEARCH_V2` under root.
- XFS, bcachefs, APFS backends.
- The actor pipeline (option C).

Everything listed is pre-seeded via seams — the `Index` and `FsBackend` traits and stages that know nothing about
orchestration — but is not implemented now.
