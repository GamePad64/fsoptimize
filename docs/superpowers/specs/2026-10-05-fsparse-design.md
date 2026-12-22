# fsparse — punch holes into existing files (design)

Date: 2026-10-05
Status: design approved in discussion, pending spec review
Sibling of: fsdedup and fscompress; shares the `fs-core` workspace crate.
Single binary, single concern: find runs of zero bytes inside data extents
and turn them into holes.

## 1. Context and goal

Zero runs inside regular files occupy real space on every reflink
filesystem: an extent of zeros is allocated storage even though its content
is "nothing". `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE` deallocates a
byte range without changing the file's length — but nothing in userspace
does this for a whole tree with sensible thresholds. util-linux's
`fallocate --dig-holes` exists but is single-file-oriented and has no
block-size awareness, reporting, or caching.

**fsparse** walks the given paths and punches a hole wherever a file holds
a zero run worth punching. Content is never changed: punching is a
metadata operation and the file's size stays fixed.

Success criteria:

- A file containing 8 MiB of zeros between two data regions ends up with
  those 8 MiB as holes; content and size are byte-identical.
- A second run over the same tree finds nothing to punch (the zeros became
  holes and are no longer part of any data extent) and exits 0 without
  re-reading them.
- Files on filesystems without hole punching are skipped with a reason,
  never half-processed.
- Exit codes and `--strict` semantics match the sibling tools:
  0 ok, 1 fatal, 2 skips under `--strict`, 130 interrupted.

## 2. Decisions and rationale

### 2.1 Punching is reference-drop: shared extents are punched freely

`FALLOC_FL_PUNCH_HOLE` on a shared extent drops this file's reference to
the physical data — no copy-on-write, no data movement; the sharers keep
their extents. It is therefore strictly beneficial: a shared extent full of
zeros costs real space for every referencing file, while a hole costs
nothing. fsparse never skips a file for being shared. Compressed extents
(btrfs) are punched too — a compressed extent of zeros disappears entirely.

### 2.2 Read only data extents; zero runs shorter than the threshold stay

The FIEMAP map (shared fs-core layer) tells fsparse where the holes already
are; hole ranges are never read. Data extents are read sequentially in
large buffers, and zero runs are located with a simple scan (memchr-style
non-zero skipping). A run is punched only if it is at least
`--min-hole-size` (default: the filesystem block size, same default
util-linux uses) and aligned to the filesystem block size — the kernel
rounds punching to block boundaries anyway, so a sub-block-aligned run's
edges are trimmed before the threshold test.

### 2.3 Idempotency: natural, plus an optional shared stat-cache

After punching, former zero runs are holes and no longer appear in any
data extent — the second run simply finds nothing to punch. Reading data
extents is the only expensive part, and only the opt-in `--hashfile`
removes it: the shared single database (fs-core `files` table, the
mtime+size contract from the fsdedup spec §5) records which files this
tool already processed; an unchanged file is skipped without reading.
Without `--hashfile` the run is honest one-shot: everything is re-read.

Per-file state lives under the `sparse.*` meta namespace and the tool's
own seen-state table, per the shared-database ownership rules of the
fsdedup spec §11.1. fsparse never writes anchors and never touches
fsdedup's tables.

### 2.4 Safety

A punch is a single atomic metadata operation per range; content and size
are unchanged by definition, and a kill between punches leaves the file in
a valid, partially-punched state — the next run continues from wherever it
stopped. There is no window in which the file's bytes can be wrong, which
is why this tool needs no temp-file dance (contrast fscompress §2.4).

## 3. Architecture

```
fsparse (single binary)

 walk: fs_core::walk::WalkStream
   └─ per file, rayon pool (-j):
        ├─ statfs: does this filesystem support punch-hole?
        │    (empirical probe like fsdedup's capability probe: try it on
        │     the file's own first block-range decision — files on
        │     filesystems without support are skipped with a reason)
        ├─ --hashfile present and file unchanged since last processed?
        │    → skip without reading
        ├─ FIEMAP: for each data extent, read and find zero runs ≥ threshold
        ├─ punch each qualifying run (batch adjacent runs)
        └─ counters: holes punched, bytes released, files processed/skipped
 report at end
```

- Filesystem support is decided empirically per device (an attempted punch
  of a real range), not by an allowlist — the same principle as fsdedup's
  capability probe, for the same reason (ZFS and others gain the ioctl
  without fsdedup-family changes).
- `--dry-run` locates and counts the runs it would punch and changes
  nothing.
- Cancellation per file, as in fsdedup; exit 130 on interrupt.

## 4. CLI

```
fsparse [OPTIONS] <PATHS>...

  --dry-run           report what would be punched; change nothing
  --min-hole-size SZ  smallest zero run to punch
                      (default: filesystem block size, e.g. 4K)
  --hashfile FILE     shared database for the unchanged-file cache
                      (absent: one-shot, always re-read)
  --exclude GLOB      skip matching paths (repeatable)
  --one-file-system   do not cross mount points
  -j, --jobs N        worker threads (default: CPU count)
  --strict            exit 2 if anything was skipped
  -v, --verbose       repeatable
  --no-progress       disable the progress bar
```

## 5. Report

```
holes punched: 1 204                 (would punch: 1 204)
space released: 41.3 GiB             (would release: 41.3 GiB)
files: processed 812, skipped 31     (skips by reason: unsupported-fs 30, io-error 1)
```

## 6. Testing

- **Zero-run detection** (pure unit): threshold trimming, block alignment,
  runs at file start/end, all-zero files, no-zero files, runs crossing
  read-buffer boundaries (the buffer size must not shape the results).
- **Punch protocol** against the fake backend: holes appear exactly where
  detected, size/content unchanged, adjacent runs batch into one call,
  already-holey ranges never read.
- **Cache semantics**: with a hashfile — unchanged file skipped on the
  second run (asserted by read-call counting on the fake backend); changed
  file (mtime/size) re-read and re-processed; without a hashfile — always
  re-read.
- **Empirical support probe**: a backend without punch support yields
  `unsupported-fs` skips, not errors.
- **Live btrfs smoke** (manual): a synthetic file with embedded zero runs —
  `du` before/after, content hash unchanged, second run a no-op; a
  reflink-shared file punches without breaking the sharer's extents.
- Per the KNOWN-ISSUES testing rule: positive tests run once disabled
  (must fail); absence tests run once against triggering fixtures (must
  fail).

## 7. Explicit non-goals (v1)

Creating sparse files from scratch (the tool only modifies existing ones —
that is what "punching holes in existing ones" means); content-aware hole
detection beyond all-zero runs (no "mostly zeros" heuristics); compressing
(fsoptimize composes fsparse with the other tools later); Windows/macOS;
any dedup interaction beyond what falls out of shared extents naturally.
