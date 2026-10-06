# fscompress — compress existing files with filesystem compression (design)

Date: 2026-10-05
Status: design approved in discussion, pending spec review
Sibling of: `2026-10-05-sqlite-hashfile-conveyor-design.md` (fsdedup). Shares
the `fs-core` workspace crate (walk, FIEMAP layer, probing) created by that
project; this tool has its own binary, its own CLI, and no database.

## 1. Context and goal

Filesystems in the target set compress data on write, but files written before
compression was enabled (or under a different algorithm) stay uncompressed
forever. Every target filesystem has a way to compress existing data, and
every one of them is awkward to drive by hand: btrfs has `btrfs filesystem
defrag -c<algo>`, ZFS needs a per-file rewrite under a dataset property,
bcachefs needs a rewrite under its filesystem option.

**fscompress** is a small, single-purpose tool: walk the given paths, and make
each file's stored representation use the filesystem's compression, per file.
It is deliberately dumb — it applies compression to everything in scope and
reports; the decisions about *whether* a file should be compressed belong to
the human or to the future `fsoptimize` orchestrator.

Success criteria:

- `fscompress --dry-run /data` reports what would be recompressed and what is
  already compressed, changing nothing.
- A btrfs run with `--algo zstd:15` matches the effect of
  `btrfs filesystem defrag -czstd -L15` on the same tree.
- On ZFS and bcachefs, a run rewrites uncompressed files under the current
  filesystem/dataset compression property, preserving content byte-for-byte,
  preserving holes, and surviving a kill mid-run without ever leaving a
  corrupted file.
- A second run over the same tree is a no-op (files already compressed are
  skipped via extent flags).
- Exit codes and `--strict` semantics match fsdedup: 0 ok, 1 fatal, 2 skips
  under `--strict`, 130 interrupted.

## 2. Decisions and rationale

### 2.1 Per-file only; never mutate filesystem or dataset properties

`zfs set compression=...` and `bcachefs set-fs-option compress=...` change
where *all future writes* in a dataset/filesystem land, and the change
outlives the tool run. That is a large, non-obvious side effect hiding behind
a file-level command, and fscompress does not do it — ever. The tool rewrites
files under whatever compression the filesystem is *currently configured*
with. If the user wants a different algorithm on ZFS/bcachefs, they change
the property themselves; fscompress refuses `--algo`/`--level` on those
filesystems with an error that names the exact command to run.

Where the mechanism is genuinely per-file, `--algo`/`--level` is accepted:
btrfs (ioctl parameter) and, in the future expansion, APFS (per-file decmpfs
algorithm in the compressed-file header).

### 2.2 Algorithm/level mapping per filesystem

| Filesystem | Granularity of the knob | `--algo` in v1 |
|---|---|---|
| btrfs | per-file ioctl parameter | `zstd:-15..15` (negatives = faster; kernel 6.15+ — an older kernel gets a clean per-file error), `zlib:1..9`, `lzo` |
| ZFS | dataset property (read-only for this tool) | rejected: error names `zfs set compression=<algo> <dataset>` |
| bcachefs | filesystem option (read-only for this tool) | rejected: error names `bcachefs set-fs-option` |
| APFS (future) | per-file decmpfs header | `zlib:N`, `lzfse`, `lzvn` |
| NTFS (future) | see §7 | see §7 |

`--algo` carries algorithm and level in one value — `--algo zstd:3` — the
same `name[:level]` shape the btrfs mount option uses; the level part is
valid only where the filesystem has levels. Without `--algo`, btrfs
recompresses with the algorithm the inode/directory property (or mount
default) already selects — the ioctl parameter is omitted, exactly like
`btrfs filesystem defrag -c` without an algorithm.

### 2.3 btrfs: kernel does the work (`BTRFS_IOC_DEFRAG_RANGE`)

Per-file recompression on btrfs is one ioctl: `BTRFS_IOC_DEFRAG_RANGE` with
the compress flag, target algorithm, and (for zstd/zlib) level. No userspace
read/write, holes preserved by the kernel, incompressible data skipped by the
kernel's own heuristics. The documented cost stands: defragmentation breaks
reflink sharing, and §2.6 makes that visible instead of hiding it.

### 2.4 ZFS and bcachefs: safe per-file rewrite, not in-place

On ZFS and bcachefs, compression applies to data as it is written, so
recompressing existing data means rewriting the file's bytes. An in-place
rewrite is not crash-safe: a kill between truncation and rewrite leaves a
half-written file. fscompress therefore uses **copy-then-atomic-swap**:

1. Create a temporary sibling and reflink-copy the original into it
   (`FICLONE`); on ZFS this requires the `block_cloning` feature (OpenZFS
   2.2+), on bcachefs reflinks are native. Without reflink support the tool
   refuses the file with an explicit skip reason rather than falling back to
   a full copy (documented; a full data copy defeats the purpose on large
   files — the fallback stays a deliberate, flagged choice for later).
2. Rewrite only the file's data extents in the temporary (FIEMAP map, holes
   skipped); the CoW produces new compressed extents under the current
   filesystem compression, the original is untouched.
3. Copy metadata (owner, mode, xattrs, mtime) onto the temporary.
4. Swap the two directory entries with `renameat2(RENAME_EXCHANGE)` (supported
   by btrfs, ZFS 2.1+, bcachefs), then delete the now-temporary original.

Crash safety: at every step the original path points at a complete file; the
worst case is a leftover temporary, cleaned up on the next run's walk
(temporaries carry a recognizable prefix and are treated as skip+report
candidates). In-place rewriting is not offered in v1 — not even behind a
flag: the safe path exists on every target filesystem, and a corrupted-file
footgun has no place next to a `--force`-less CLI.

### 2.5 Idempotency: the filesystem is the index

No database, no stat cache. A file whose every non-hole extent carries the
filesystem's encoded/compressed marker is already compressed and is skipped
(counted in the report). Amendment (2026-10-06, Task B2 live verification):
live btrfs marks compressed extents with `FIEMAP_EXTENT_ENCODED` — the
`FIEMAP_EXTENT_DATA_COMPRESSED` bit was never merged for btrfs, and is
honored only for filesystems that do set it. Algorithm/level are not
recorded anywhere by the filesystem: v1 skips already-compressed files
regardless of algorithm, so converting an already-compressed file to a
different algorithm is out of scope for v1. A warm re-run therefore costs
walk + FIEMAP only.

### 2.6 Reflink sharing: compress everything, report the breakage

Compressing a shared extent breaks the sharing for that file (the
filesystem copies the data). fscompress does **not** skip such files by
default — under snapshots (the common NAS shape) a skip-by-default would
mean the tool does nothing at all — but every byte that became unshared is
counted per file and totaled in the report (`FIEMAP_EXTENT_SHARED` before
versus after). `--skip-shared` is the opt-in conservative mode: files that
carry shared extents are reported and left alone. What to do about the
compress-versus-share tension is `fsoptimize`'s decision, not this tool's.

## 3. Architecture

```
fscompress (single binary, no subcommand)

 walk: fs_core::walk::WalkStream (shared with fsdedup)
   └─ per file, rayon pool (-j):
        ├─ statfs magic → backend route
        │    BTRFS_MAGIC  → btrfs backend (ioctl path)
        │    ZFS magic    → zfs backend (rewrite path, §2.4)
        │    BCACHEFS_MAGIC → bcachefs backend (rewrite path, §2.4)
        │    anything else → skip (reason: unsupported filesystem)
        ├─ idempotency check: all data extents DATA_COMPRESSED? → skip
        ├─ shared-extent policy: count (default) or skip (--skip-shared)
        ├─ backend applies compression (§2.3 / §2.4)
        └─ counters: compressed / already / skipped / unshared-bytes
 report at end: per-class counts, logical→allocated delta, unshared total
```

- Unknown-magic files are skipped individually (one mount can hold several
  filesystems via bind mounts); the run continues.
- `--dry-run` executes the walk, the detection, the idempotency check and the
  shared-extent accounting, and reports what it *would* do.
- Cancellation: the `stop` flag is checked per file, as in fsdedup; on
  interrupt the tool finishes the current file (or the current swap step) and
  exits 130.

## 4. CLI

```
fscompress [OPTIONS] <PATHS>...

  --dry-run           report what would change; changes nothing about
                      your files except removing the tool's own leftover
                      temporaries (amended 2026-10-06, final review)
  --algo ALGO[:LEVEL] e.g. zstd:15, zstd:-1, zlib:9, lzo (btrfs only;
                      error elsewhere, §2.2)
  --skip-shared       do not touch files with shared extents (report instead)
  --min-size SIZE     skip files smaller than this (default: 0)
  --exclude GLOB      skip matching paths (repeatable)
  --one-file-system   do not cross mount points
  -j, --jobs N        worker threads (default: CPU count)
  --strict            exit 2 if anything was skipped
  -v, --verbose       repeatable
  --no-progress       disable the progress bar
```

A single `--algo zstd:15` maps to `defrag -czstd -L15` semantics; the
defaults (no flags) mean "make every file use the filesystem's current
compression".

## 5. Error handling and report

File-level failures (open, FIEMAP, ioctl, rewrite, swap) skip the file with
a reason and a warning, matching fsdedup's skip classes; only tool-level
failures (bad arguments, pool build, run error) are fatal — a missing walk
root surfaces as walk errors, not a fatal (amended 2026-10-06 to match
shipped behavior and fsdedup's own precedence). `--strict` turns any skip
into exit 2.

Report lines (all counter-based, dry-run uses "would" phrasing):

```
files compressed: N        (already compressed: M, skipped: K)
data: 10.2 GiB → 4.1 GiB allocated
sharing broken: 3.5 GiB became unshared (--skip-shared prevents this)
skips by reason: unsupported-fs 12, io-error 1
```

## 6. Testing

- **Backend decision logic** (pure, fully unit-tested): given extent maps and
  flags — which files skip (already compressed), which route to which
  backend, what the shared accounting counts. FakeBackend gains a
  `compression` simulation (extents carrying or lacking the compressed flag;
  a rewrite operation that sets it).
- **Rewrite protocol** (§2.4) against a fake backend first: holes preserved,
  content byte-identical, metadata copied, swap atomicity contract (original
  intact at every step), temporary cleanup after crash simulation (drop
  between steps, next walk reports the leftover).
- **Live btrfs smoke** (manual, from the repo checkout): file with
  `compress=no` property stays put; `--algo zstd:15` shrinks an
  incompressible-pattern file not at all and a compressible one; shared
  extents break and the report counts them; second run is all-skips.
- **Live ZFS/bcachefs smokes** are manual steps in the executor's final
  report (the dev checkout is btrfs).
- Per the KNOWN-ISSUES testing rule: every positive test is run once with
  the feature disabled and must fail; every absence test once against a
  fixture constructed to trigger the case.

## 7. Future platforms (recorded, not built here)

**APFS** — per-file decmpfs compression (`com.apple.decmpfs` xattr; data in
resource fork above the inline threshold). Algorithm is chosen per file at
compression time: zlib / lzfse / lzvn, levels only for zlib — the finest
granularity in the set, and the reason `--algo` generalizes cleanly. Detect
"already compressed" via the xattr's presence and the
allocated-much-less-than-logical heuristic. SIP-protected system files are
skip-with-reason, never errors.

**NTFS** — two mechanisms, both in scope when the expansion lands:
- *Classic* (`FILE_ATTRIBUTE_COMPRESSED`, ntfs.sys / ntfs3 / ntfs-3g):
  LZNT1 only, no levels. The cross-platform baseline.
- *WOF / Compact-style* (reparse point `IO_REPARSE_TAG_WOF`, compressed data
  in a `WofCompressedData` stream): XPRESS4K / XPRESS8K / XPRESS16K /
  XPRESS_HUFF / LZX. Readable on Linux today (ntfs3 decompress, ntfs-3g
  system-compression plugin, userspace libraries); a Linux *writer* is
  implementable in userspace and is a named work item of the expansion —
  all five algorithms are taken in the first NTFS release, not staged.
- Interaction to respect: the classic compressed attribute makes every
  rewrite go through LZNT1 first, even when the target representation is
  LZX. The NTFS backend must therefore manage the attribute explicitly
  (clear → rewrite → apply target representation → restore policy), or the
  tool silently produces double-compressed data and wrong expectations.

## 8. Explicit non-goals (v1)

Mutating dataset/filesystem properties (§2.1, permanent decision); APFS and
NTFS backends (§7 is a contract for later, not scaffolding now); estimating
savings before compressing; dedup-aware decisions (fsoptimize's job); a
database or stat cache; Windows/macOS builds.

## 9. Workspace placement

Binary crate `fscompress` in the fsdedup workspace, depending on `fs-core`.
Its spec travels to its own branch when implementation starts; until then
this document rides with the fsdedup branch as an inert design record.
