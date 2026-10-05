# fsdedup

Block-level deduplicator for filesystems with reflink support (btrfs, XFS, bcachefs, ZFS).
Finds identical blocks across files and makes them share the same physical extents
via `FIDEDUPERANGE`. **No root required.**

Verified by hand on live btrfs: two independent identical 8 MiB files converge to
one physical extent, gain the `shared` flag, checksums are unchanged, and a second
run is a no-op. XFS and bcachefs are expected to work too — the capability probe is
empirical (it tries `FIDEDUPERANGE` on a real file and asks the kernel) rather than
a filesystem allowlist — but they have not been tested. Released OpenZFS has no
`FIDEDUPERANGE` yet (it exists on master only, as of writing), so the probe reports
today's ZFS as unsupported and skips it cleanly; a release that ships it will work
with no code change.

## How it works

1. Walk the given paths and collect regular files.
2. For each file, get its extent map via `FIEMAP` and read it in 4 KiB blocks.
3. Hash each block with `xxh3`; blocks whose hash passes a content filter become
   *anchors* and go into an index.
4. A repeated anchor is a candidate. Compare bytes around both locations and grow
   the match left and right to its real boundaries.
5. Align the range and hand it to `FIDEDUPERANGE`.

The kernel compares both byte ranges itself before sharing anything, so a hash
collision or a concurrent write cannot corrupt data — the worst case is wasted work.

## Before you test this on a copy

`cp` on btrfs already reflinks by default: modern `coreutils` uses
`--reflink=auto`, so `cp file file-copy` produces two files that already share
every extent. Running `fsdedup` on them will report `already shared` and do
nothing — that's `fsdedup` correctly noticing there is nothing left to do, not a
bug. To see it actually work, use two files that are byte-identical but were
**not** produced by a reflinking copy — e.g. write the same content twice, or
`cp --reflink=never`.

## Usage

    fsdedup scan /mnt/data
    fsdedup scan --dry-run /mnt/data          # report only, change nothing
    fsdedup scan -j 8 --min-match 1M /backups
    fsdedup scan --exclude '*.tmp' --one-file-system /srv
    fsdedup scan --hashfile /var/cache/fsdedup/data.db /mnt/data
    fsdedup scan --dedupe-only --hashfile /var/cache/fsdedup/data.db

Options:

| Flag | Default | Meaning |
|---|---|---|
| `--dry-run` | off | Report what would be shared; change nothing |
| `--hashfile` | none | Persistent SQLite index (see "The hashfile" below); without it a temporary database is created and deleted at exit |
| `--scan-only` | off | Walk and hash only; nothing is deduplicated |
| `--dedupe-only` | off | Deduplicate from an existing hashfile; no walk, no hashing. Requires `--hashfile`; `PATHS` are ignored (see "The hashfile" below) |
| `-j`, `--jobs` | CPUs | Hashing worker threads |
| `--dedup-jobs` | CPUs | Dedup worker threads |
| `--block-size` | `4K` | Hashing block size, e.g. `4K` |
| `--anchor-rate` | `32` | Index one block in N; must be a power of two |
| `--min-match` | `64K` | Ignore matches shorter than this |
| `--exclude` | none | Skip paths matching a glob; repeatable |
| `--one-file-system` | off | Do not cross mount points |
| `--strict` | off | Exit non-zero if anything was skipped |
| `-v`, `--verbose` | — | Increase log verbosity; repeatable |
| `--no-progress` | off | Disable the progress bar |

Exit codes: `0` finished, `1` fatal error, `2` finished with skips under `--strict`,
`130` interrupted by a signal.

## The hashfile

`--hashfile` points fsdedup at a SQLite database that survives between runs.
Without it, a temporary database is created for the run and deleted at exit —
the same dedup, nothing remembered.

The hashfile stores three things: one row per anchor occurrence
(`hash`, file, offset), per-file identity and stat (`dev`, `ino`, path, size,
mtime, and whether the file finished hashing), and the run parameters the
index was built under.

A second run over the same tree is **warm**: each file whose size and mtime
still match its row is skipped without reading a single byte, at a cost of
one stat and one `SELECT` per file, and shows up on the report's
`skipped (unchanged)` line. Changed files are re-hashed from scratch, and so
are files that were mid-hash when a previous run was interrupted — an
interrupted run is resumed by simply running it again. Files that have
disappeared from the tree are dropped at the end of a completed walk.

Keep the hashfile outside the tree you scan. It is written on every run, so
one inside the scan scope looks changed on every run and is re-hashed from
scratch each time; it never gets the warm shortcut.

The parameters are remembered too. Re-running with a different
`--block-size`, `--anchor-rate` or `--min-match`, or over a different set of
roots or excludes, is refused with an error that names the mismatch; delete
the hashfile to rebuild it. There is no `--rebuild`.

`--scan-only` runs the walk and hashing stages and no dedup — a way to build
the hashfile in advance and deduplicate later. `--dedupe-only` is the
complement: it derives dedup pairs from the committed anchors with SQL and
runs only the dedup stage, with no walk and no hashing. It requires
`--hashfile`. Two things are silently ignored in this mode, on purpose:

- Explicit `PATHS`. The file inventory comes from the hashfile, not the
  command line.
- The parameter flags. There is no fingerprint check in this mode, so the
  command-line values are never compared to the hashfile: the anchors were
  cut under the parameters the scan recorded, and `--anchor-rate` in
  particular has nothing to hash. To re-index with different parameters,
  delete the hashfile and scan again.

At the default parameters the hashfile weighs about **400–500 MB per TiB of
scanned data** (roughly 40–50 bytes per anchor row). That figure covers
unique content: anchors are an occurrence registry, so a tree with a lot of
duplicated content grows the file in proportion to the duplicated anchored
content. When files are deleted or change, their rows become free pages that
SQLite reuses; the file itself does not shrink without `VACUUM`, which
fsdedup does not run for you.

### What `freed` (or `would free` under `--dry-run`) means

The report's `freed` line counts bytes that became newly shared, tallied **per
destination file**: each byte range is credited once per distinct file it lands
in during the run, not once per unit of physical space. That equals actual
physical space reclaimed only when the destination files did not already share
extents with *each other* before the run.

Concrete case: three files already share one 8 MiB extent (say, from a prior
reflink copy), plus a fourth, independent file with the same 8 MiB of content
but no shared extent. `fsdedup` finds the fourth file is a duplicate of the
other three and dedups it against them one pairing at a time. Each pairing
credits 8 MiB to `freed` because each destination file's range is newly shared
from that file's point of view — the report says **24 MiB freed**, but only one
8 MiB extent was actually reclaimed. If you need physical space accounting,
compare filesystem usage (e.g. `btrfs filesystem df`) before and after, rather
than reading `freed` as a `df` delta.

With `-j` > 1 there is an extra wrinkle: which file becomes a duplicate
region's dedup source (the one that keeps its extents) is decided by
scheduling, since hashing workers race to claim each hash and the winner's
location becomes the source. The per-file split of `freed` varies from run
to run, and with it the total. The CLI test suite pins `--jobs 1` wherever it
asserts an exact figure; pin it too if you want reproducible numbers.

## What it will and will not find

`--anchor-rate 32` indexes one block in 32, chosen by content rather than by
position, and each hit is then grown to its full extent. Detection probability for
a duplicate region: ~64% at 128 KiB, ~98% at 512 KiB, ~99.97% at 1 MiB. Lower the
rate to catch shorter duplicates at the cost of a larger index — and the index
lives in the hashfile on disk, not in RAM (see "The hashfile" above: about
400–500 MB per TiB of scanned data at the default rate, proportionally more at
lower rates). A run's memory use is bounded by fixed-size buffers and channel
capacities; it does not grow with the amount of data scanned.

**Duplicates that are shifted by a non-block-aligned amount are not found.** This
is a deliberate limitation, not a bug, and the end-to-end test suite asserts the
absence of such matches. Blocks are cut at fixed offsets, so a copy with a
100-byte header prepended shares no blocks with the original. Catching those
needs content-defined chunking with a rolling hash, which this version does not
implement. Aligned duplicates — file copies, snapshots, VM images, backups — are
the target case and are found.

## Safety

The only modifying operation in the whole program is `FIDEDUPERANGE`. fsdedup never
writes file data, never deletes files, never creates hardlinks, and never changes
permissions or ownership. Interrupting it at any moment is safe.

The realistic cost of deduplication is **fragmentation**: shared extents mean later
writes trigger copy-on-write. `--min-match` exists to keep that in check — sharing
small fragments costs more than the space it saves.

## Building and testing

    cargo build --release
    cargo test

Tests run as an ordinary user. Integration tests create temporary files in the
current directory; if it is not on a reflink filesystem, point them elsewhere:

    FSDEDUP_TEST_DIR=/mnt/btrfs cargo test

Scenarios whose filesystem lacks dedup support are skipped, not failed.

## Design

See `docs/superpowers/specs/2026-08-10-fsdedup-design.md`, and
`docs/superpowers/specs/2026-10-05-sqlite-hashfile-conveyor-design.md` for the
hashfile and the conveyor pipeline.

## License

MIT
