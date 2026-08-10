# fsdedup

Block-level deduplicator for filesystems with reflink support (btrfs, XFS, bcachefs).
Finds identical blocks across files and makes them share the same physical extents
via `FIDEDUPERANGE`. **No root required.**

Verified by hand on live btrfs: two independent identical 8 MiB files converge to
one physical extent, gain the `shared` flag, checksums are unchanged, and a second
run is a no-op. XFS and bcachefs are expected to work too — the capability probe is
empirical (it tries `FIDEDUPERANGE` on a real file and asks the kernel) rather than
a filesystem allowlist — but they have not been tested.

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

Options:

| Flag | Default | Meaning |
|---|---|---|
| `--dry-run` | off | Report what would be shared; change nothing |
| `-j`, `--jobs` | CPUs | Worker threads |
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

## What it will and will not find

`--anchor-rate 32` indexes one block in 32, chosen by content rather than by
position, and each hit is then grown to its full extent. Detection probability for
a duplicate region: ~64% at 128 KiB, ~98% at 512 KiB, ~99.97% at 1 MiB. Lower the
rate to catch shorter duplicates at the cost of a larger index — each entry is a
`Location` (40 bytes) plus an 8-byte hash key plus the bookkeeping of the sharded
`DashMap` it lives in (hashbrown control bytes, load-factor slack), roughly 56
bytes per entry steady-state. Growth happens one shard at a time — `DashMap`
splits the table into roughly `4 * ncpus` independent hashbrown shards — so the
transient peak during a rehash is a small fraction above steady state, not a
multiple of it. That works out to **~450 MiB of index per TiB of data at the
default rate**, **~1.8 GiB at `--anchor-rate 8`**, scaling the same way at other
rates.
The index lives entirely in memory, is unbounded, and grows with the amount of
data scanned — there is no cap and no eviction.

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

See `docs/superpowers/specs/2026-08-10-fsdedup-design.md`.

## License

MIT
