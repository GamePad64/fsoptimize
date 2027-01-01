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

## Operating systems

The family builds on Linux, macOS, and Windows, and every platform ships exactly
what its filesystems can do — the dedup and punch probes try the real operation
on a scratch file and decide per volume, never a filesystem-name allowlist.
Whatever a volume cannot do is skipped loudly — each report names the reason
(`unsupported-fs` in fsparse's, `dedup unsupported` in fsdedup's) — never
approximated.

| Tool | Linux | macOS | Windows |
|---|---|---|---|
| fsdedup | btrfs, XFS, bcachefs via `FIDEDUPERANGE`; ZFS when its kernel ships it | APFS: whole-file clones — `clonefile(2)`, identical files only; other volumes refuse | **ReFS only**, via `FSCTL_DUPLICATE_EXTENTS_TO_FILE`; other volumes refuse at startup |
| fsparse | `fallocate(PUNCH_HOLE)` on filesystems that punch — btrfs, XFS, ext4, f2fs; `--materialize` un-sparse via `fallocate(mode=0)` (one call; **ENOSPC warning**: materializing a file with large holes allocates the space they represent — check `--dry-run` first) | `fcntl(F_PUNCHHOLE)` — APFS, HFS+ (`--materialize` deferred: the punch flags are set-only, un-sparse needs a rewrite) | `FSCTL_SET_ZERO_DATA` on sparse-capable volumes (NTFS, ReFS) (`--materialize` deferred, same set-only reason) |
| fscompress | btrfs (in-place ioctl), ZFS, bcachefs (crash-safe rewrite), NTFS (ntfs3 ≥ 6.15, `--algo lznt1` via copy-swap), f2fs (`--algo lz4\|zstd\|lzo`; user-mode ioctl or fs-mode copy-swap; `--release-blocks` for real savings — write-locks until RESERVE). Decompress (`--algo none`): btrfs (non-compressing defrag), f2fs (`F2FS_IOC_DECOMPRESS_FILE` then flag clear), ntfs3 (flag-less copy-swap); **ZFS/bcachefs: no** — decompression is a dataset-level property there, skipped loudly | APFS: `--algo lzfse\|zlib` via decmpfs (undocumented Apple format, see KNOWN-ISSUES); `--algo none` strips the state via plain copy+rename (read-only/sealed volumes skip loudly) | NTFS: `--algo lznt1` (`FSCTL_SET_COMPRESSION`, in-place) or `--algo xpress4k\|xpress8k\|xpress16k\|lzx` (WOF, `FSCTL_SET_EXTERNAL_BACKING` — the kernel compresses); `--algo none` switches LZNT1 off in place and un-backs WOF files via plain rewrite; ReFS/exFAT/FAT skipped loudly |
| fsoptimize | all three phases | all three phases; dedup is whole-file clones, compress is decmpfs | sparse phase only; the dedup phase follows the ReFS rule below |

**Sparse and compression compete, not overlap.** On zero runs, compression
wins or ties (a zero cluster collapses to metadata; a punch frees it 1:1) —
so on compressible files the sparse phase's share of the savings is small.
Sparse earns its keep where compression does not apply at all:
incompressible data (encrypted blobs, media, dumps) still frees 1:1 when its
zero regions are punched — immediately, with zero transcoding cost, and the
file keeps fast random writes (compressed files degrade on write: ntfs3 pays
for compressed writeback, f2fs blocks writes entirely after
RELEASE_COMPRESS_BLOCKS). And on filesystems with no compression mechanism
(ext4, XFS), fsparse is the only space phase that exists. The canonical
order — sparse, then compress, then dedup — reflects this: punch what
transcoding would have to copy anyway, compress what remains compressible,
share what is left. Live numbers from this repo's verification runs:
NTFS LZNT1 took 2 MiB of `A` to 128 KiB (16:1); a zero run of any size frees
exactly its size to a punch.

**fsdedup on Windows needs ReFS.** Block cloning (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`)
is a ReFS feature — Windows Server 2016 or later, or a Dev Drive on Windows 11.
The startup capability probe tries one real clone on a scratch file; a volume
without block cloning (NTFS, exFAT, ...) answers it and the run refuses with
"does not support block-sharing dedup" rather than pretending. On a ReFS volume
the pipeline's existing alignment is exactly what the ioctl requires: clone
offsets must sit on cluster boundaries, and the volume cluster size (4 KiB by
default, 64 KiB at format time) is the block size the pipeline already aligns
to. Ranges are chunked to 16 MiB, far under the 4 GiB single-clone cap; source
and destination must live on the same volume. Live-verified on a Windows 11 Pro
Dev Drive (ReFS VHDX, 2026-12-20): two identical 2 MiB files deduped to fully
shared extents (3.9 of 4.0 MiB freed, identical VCN→LCN extent maps, content
hash-identical); a re-run's `DUPLICATE_EXTENTS` calls are no-ops the FS answers
successfully, so repeat runs are byte-safe — the `already shared` counter stays
0 because ReFS does not expose a pre-sharing refcount query.

**fsparse on Windows** marks a file sparse (`FSCTL_SET_SPARSE`) before each
deallocation (`FSCTL_SET_ZERO_DATA`) — on a non-sparse file that control code
*writes* zeros instead of freeing them, so the mark is not optional. NTFS and
ReFS punch; FAT/exFAT refuse the mark and the probe reports the volume
unsupported.

**fsparse on macOS** punches with `fcntl(F_PUNCHHOLE)` (APFS, HFS+). Extent
discovery uses `lseek(SEEK_DATA)`/`SEEK_HOLE` where the filesystem provides
them; where it does not, fsparse falls back to scanning whole files — holes
read back as zeros and punch to nothing, so the result is correct at the cost
of reading hole ranges. Whether APFS answers the seek pair is verified on real
hardware as part of the macOS checklist; the fallback makes the answer correct
either way.

**Testing off Linux.** macOS runs the suite natively on the owner's Mac
(`cargo build && cargo test`, with `FSPARSE_TEST_DIR`/`FSDEDUP_TEST_DIR`
pointed at an APFS path). Windows is exercised through a Vagrant + libvirt
guest: cross-compile on the Linux host with the GNU target — no MSVC toolchain
is needed in the guest —

    cargo build --release --target x86_64-pc-windows-gnu

The host needs two things the stock toolchain lacks: the mingw-w64
toolchain (`gcc-mingw-w64-x86-64` — `windows-sys` and `getrandom` invoke its
dlltool even for an ordinary build) and a linkable sqlite3 for the target,
which rusqlite expects off Linux — either a mingw `libsqlite3` import
library or the crates' `bundled` feature; that choice belongs to whoever
sets up the loop. Then copy the exe into the guest over the Vagrant share
or ssh, and run the smoke lists against an NTFS volume (fsparse) and a
ReFS volume (fsdedup; a Windows Server box, or a Dev Drive on Windows 11).
The design doc's testing section
(`docs/superpowers/specs/2026-10-06-os-port-design.md`, §5) covers the
loop; the step-by-step smoke checklists are the os-port change's task-5
notes (`task-5-report.md`).

**Wave 2** (designed, not built): fscompress on Windows
(`FSCTL_SET_COMPRESSION`). The macOS wave-2 items — fsdedup whole-file
`clonefile` and fscompress decmpfs — are built (see the matrix above and
KNOWN-ISSUES). The per-OS behavior above is v1; see the design doc's
wave-2 section for scope.

## Undoing: decompression and materialization

The tool also runs in reverse. `fscompress --algo none` removes the
filesystem's compression from a file — the mirror of the compress pass,
with the same walker, reports, and skip semantics (a file without the
compressed marker answers "already uncompressed", the way a compressed
file answers "already compressed" in the forward pass). Per filesystem:
btrfs uncompresses via a non-compressing defrag (note: the extents stay
marked per the mount's policy, and on a `compress-force` mount the next
write re-compresses — set the per-file `compression=no` property for a
persistent undo), f2fs runs `F2FS_IOC_DECOMPRESS_FILE` then clears the
flag, ntfs3 rewrites without the compressed attribute, APFS strips the
decmpfs state with a plain copy+rename, NTFS switches the LZNT1
attribute off in place and un-backs WOF files by plain rewrite (external
backing is set-only — there is no un-back ioctl). ZFS and bcachefs skip
loudly: their compression is a dataset-level property.

`fsparse --materialize` is the sparse phase's inverse: it allocates the
punched holes back into real space (Linux: one `fallocate(mode=0)` per
file). It runs alone — the punch parameters and the other phases refuse
the combination at parse time. Mind the direction of the trade: a file
with 100 GiB of logical holes will ask the disk for 100 GiB when
materialized; `--dry-run` reports the exact bytes first, and ENOSPC
fails the file untouched.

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

## fsparse

`fsparse` punches holes into runs of zero bytes inside existing files. A zero
run in a regular file occupies real blocks on every reflink filesystem;
`FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE` deallocates the range without
changing the file's length or content. Content-aware shrinking for files that
refuse to: database dumps, VM images, archives written with zero padding.
(util-linux's `fallocate --dig-holes` does this for one file; fsparse does it
for a tree, with block-size awareness and reporting.)

    fsparse /mnt/data
    fsparse --dry-run /mnt/data            # report only, change nothing
    fsparse --min-hole-size 64K /mnt/images
    fsparse --hashfile /var/cache/fsparse.db /mnt/data

Options:

| Flag | Default | Meaning |
|---|---|---|
| `--dry-run` | off | Report what would be punched; change nothing |
| `--min-hole-size SZ` | filesystem block size, e.g. `4K`, resolved per file | Smallest zero run worth punching |
| `--hashfile FILE` | none | Shared database for the unchanged-file cache (see "The fsparse hashfile" below); without it every file is re-read |
| `--exclude GLOB` | none | Skip paths matching a glob; repeatable |
| `--one-file-system` | off | Do not cross mount points |
| `-j`, `--jobs N` | CPUs | Worker threads |
| `--strict` | off | Exit 2 if anything was skipped |
| `-v`, `--verbose` | — | Increase log verbosity; repeatable |
| `--no-progress` | off | Disable the progress spinner (a byte counter — the walk streams, so there is no total to reach) |

Exit codes: `0` finished, `1` fatal error, `2` finished with skips under
`--strict`, `130` interrupted. Usage errors (unknown flags and the like) also
exit 2, with clap's usage message on stderr — the house convention shared
with fsdedup; the message is what tells them apart.

The report for a real run:

    holes punched: 3
    space released: 384.0 KiB
    files: processed 812, skipped 31 (skips by reason: unsupported-fs 30, io-error 1)

A `--dry-run` speaks in woulds — `would punch:`, `would release:` — and the
skip-by-reason breakdown appears only when something was skipped.

### Shared and compressed extents are punched

fsparse never skips a file for sharing extents. Punching a shared extent
drops *this file's* reference to the physical data — no copy-on-write, no
data movement; the sharers keep theirs. A shared extent full of zeros costs
real space for every referencing file, while a hole costs nothing. Compressed
extents (btrfs) are punched too: a compressed extent of zeros disappears
entirely.

### Idempotency and the fsparse hashfile

After a punch the zero runs are holes and no longer appear in any data
extent, so a second run finds nothing to punch and reads only the data
regions that remain — idempotency is natural. Reading data extents is the
only expensive part, and only the optional `--hashfile` removes it: a file
whose size and mtime still match fsparse's own record is skipped without a
single read. Without a hashfile, a run is an honest one-shot.

The hashfile is the shared fsdedup database, and the ownership rule goes one
way: the `files` table belongs to the dedup tool's contract and fsparse
never masks it. fsparse keeps its own stat in its own `sparse_seen` table;
when it meets a file dedup has never seen, it creates the identity row with
the status left at its default. When dedup purges such a row (identity rows
carry `last_seen_run = 0`, so dedup's next purge reaps them), the
foreign-key cascade takes fsparse's cache row with it — an accepted
degradation to re-reading, never to wrong results. fsparse's own purge runs
only at the end of a *completed* run: rows for files an interrupted run
never reached survive for the next one.

A `--dry-run` consults the cache only read-only: opening a cache writes
(WAL mode, schema stamp), so a hashfile that is not already at fsparse's
schema — or that is missing — means the dry run goes cacheless and reads
everything. A dry run never writes.

Keep the hashfile outside the tree you scan, as with fsdedup. If it must
live inside, it is safe: fsparse excludes the database and its SQLite
sidecars (`-wal`, `-shm`, `-journal`) from the walk by identity (dev, ino),
not by path, and never processes them. The exclusion is resolved when the
run starts — a sidecar a *foreign* writer materializes afterwards (a
concurrent dedup opening the same database and creating its own `-wal`
beside it) is not covered, which is one more reason to keep the hashfile
outside the tree.

### Probing, thresholds, and the report's skips

Whether a filesystem can punch holes is decided empirically, not by a
filesystem allowlist: one real punch attempt per device, cached after the
first. The cost is one transient scratch file in a walked directory (created
unnamed, removed immediately) — it appears even under `--dry-run`, once per
device. Files on filesystems without punch support are skipped with a
reason, never half-processed; unreadable directories and vanished files
surface in the report's io-error count (their details log at `debug`
verbosity).

A zero run is punched only if it is at least `--min-hole-size` and
block-aligned; the default is the filesystem block size of each file, the
same default util-linux uses. The kernel rounds punches to block boundaries
anyway, so sub-block edges are trimmed before the threshold test.
## fscompress: compress existing files with filesystem compression

`fscompress` is the second binary in this workspace. fsdedup makes identical
files share extents; fscompress makes a file's stored representation use the
filesystem's *own* compression — for the files that were written before
compression was turned on and stay uncompressed forever. It walks the given
paths and recompresses per file: on btrfs with a single in-place
`BTRFS_IOC_DEFRAG_RANGE` ioctl, on ZFS and bcachefs with a crash-safe
copy-then-atomic-swap rewrite. No root required.

### Per-file only — it never touches properties

fscompress never changes dataset or filesystem properties (`zfs set
compression=...`, `bcachefs set-fs-option compress=...`). Those decide where
*all future writes* land and outlive the run — a large, non-obvious side
effect hiding behind a file-level command. fscompress rewrites files under
whatever compression the filesystem is currently configured with. To
compress a ZFS or bcachefs tree, set the property yourself first; fscompress
then rewrites the existing files under it:

    zfs set compression=zstd <dataset>
    bcachefs set-fs-option compress=zstd

### `--algo`: btrfs, and required on NTFS

    fscompress --algo zstd:15 /mnt/data

`--algo name[:level]` carries algorithm and level in one value — the same
shape as the btrfs mount option. btrfs accepts `zstd:-15..15` (negative
levels trade ratio for speed; kernel 6.15+ — an older kernel gets a clean
per-file error), `zlib:1..9`, and `lzo` (no level). Without `--algo`, btrfs
recompresses with whatever the inode property or mount default already
selects — the ioctl's algorithm parameter is simply omitted. On ZFS and
bcachefs there is no per-file algorithm knob, so `--algo` is rejected there
with an error naming the property command to run instead.

**NTFS has no default algorithm.** Windows exposes two mutually exclusive
compressed file states: classic NTFS compression (`FSCTL_SET_COMPRESSION`,
LZNT1, stored in the file itself) and Windows Overlay Filter
(`FSCTL_SET_EXTERNAL_BACKING`, `xpress4k`/`xpress8k`/`xpress16k`/`lzx` — the
kernel compresses the data out of line). A file cannot carry both — applying
WOF to an NTFS-compressed file fails and vice versa, and overwriting a WOF
file decompresses it — so which mechanism to use is a routing decision, not
a default. NTFS files run without `--algo` are skipped as `algo-required-ntfs`;
an algorithm with no route on the current platform is skipped as
`algo-rejected-ntfs-<algo>`. ReFS, exFAT and FAT volumes skip loudly.

On Linux, NTFS mounted through ntfs3 (kernel ≥ 6.15, which added
`system.ntfs_attrib` handling for the compressed flag) takes `--algo lznt1`
via the same crash-safe copy-swap rewrite as ZFS and bcachefs: clone the
file, rewrite it, set the compressed attribute, swap the names. ntfs3 does
not report compressed allocation sizes — `st_blocks` does not see NTFS
compression — so the report lists those files under `compressed (no size
delta available on ntfs3)` without a byte figure. On ntfs3 older than 6.15,
or on a volume that does not actually compress on write (the startup probe
compresses a scratch file and checks), files skip loudly as
`compression-unsupported`. NTFS on macOS is unsupported.

**macOS takes `--algo lzfse|zlib`** via decmpfs — the same undocumented
per-file format Apple's own tools write: zlib inline in the
`com.apple.decmpfs` xattr for small files (payload fits 3802 bytes),
lzfse in 64 KiB chunks in a compressed resource fork above that, and
`UF_COMPRESSED` set on the inode to commit. Files under 60 KiB skip as
`too-small`, over 256 MiB as `file-too-big` (the route reads whole files),
and a file whose compression grew it skips as `compression-grew`. The
already-compressed check is `st_flags & UF_COMPRESSED`, made before the
write open (an `O_RDWR` open strips the flag). The format is
reverse-engineered, not documented by Apple — see KNOWN-ISSUES.

### f2fs: the clusters are held until you release them

    fscompress --algo lz4:7 /mnt/f2fs
    fscompress --algo zstd --release-blocks /mnt/f2fs

f2fs accepts `--algo lz4|zstd|lzo` (with the same `:level` shape as its
`compress_algorithm` mount option, zstd levels negated) and recompresses
through the `F2FS_IOC_COMPRESS_FILE` ioctl or a flag-first copy-swap
rewrite — the compress flag is only honored on an empty file, so an
existing file must be rewritten through an empty flagged temporary on
both `compress_mode=user` and `compress_mode=fs` volumes. But the space
saved is **held**, not freed: compressed clusters stay in f2fs's cluster
map, `st_blocks` keeps counting the full allocation, and only
`F2FS_IOC_RELEASE_COMPRESS_BLOCKS` returns the space to the filesystem.
The report is honest about that — held files render as
`compressed (blocks held; space visible after F2FS_IOC_RELEASE_COMPRESS_BLOCKS)`
with no byte figure, since `du` does not see the saving yet.

`--release-blocks` is the opt-in that makes the saving real: after each
file compresses, the route releases its held clusters and reports the
freed bytes. The price is documented kernel behavior, live-verified: a
released file is **write-locked** — every write fails — until
`F2FS_IOC_RESERVE_COMPRESS_BLOCKS` restores the held clusters, so
release only files you are done writing. On any other filesystem the
flag skips files with `release-blocks-unsupported` rather than
pretending. A second run with `--release-blocks` over an already-held
tree releases nothing — the held state is skipped as already-compressed;
release requires a fresh compress run or the manual
`F2FS_IOC_RELEASE_COMPRESS_BLOCKS`. A released file loses its ENCODED
extent markers and re-compresses as a verified no-op, reported as an
honest zero.

On Android and OpenHarmony — the primary f2fs platforms — what works
depends on where the data lives: private app directories and rooted
devices reach the lower f2fs and get full functionality, but shared
storage (`/storage/emulated`) is a FUSE view whose passthrough covers
only read/write/mmap — the compression ioctls are not passthrough
operations, so even with All files access granted the phases probe-fail
and skip loudly.

### Sharing breaks, and the report says so

Compressing a shared extent breaks the sharing — the filesystem copies the
data. fscompress does not skip such files by default: under snapshots (the
common NAS shape) a skip-by-default would compress nothing. It compresses
and counts the breakage instead:

    files compressed: 3 (already compressed: 12, skipped: 1)
    data: 10.2 GiB → 4.1 GiB allocated
    sharing broken: 3.5 GiB became unshared (--skip-shared prevents this)
    skips by reason: unsupported-fs 2, compression-unsupported 1

`--skip-shared` flips the policy: files with shared extents are skipped and
counted (with their shared byte total) instead of touched. Without `--algo`
the leading line says `rewritten` rather than `compressed` — a plain defrag
may legitimately not shrink anything, and the `data:` delta is the honest
signal either way.

### Idempotent by construction

A file whose extents all carry the filesystem's compressed marker is skipped
as `already compressed`, so a second run over the same tree costs a walk
plus FIEMAP and changes nothing. The filesystem does not record which
algorithm or level was used; converting an already-compressed file to a
different algorithm is out of scope for v1 — already-compressed files are
skipped regardless of `--algo`. Files whose own compression property forbids
compression (btrfs `compression=no`) are skipped as
`compression-unsupported`, not failed.

### Crash safety on ZFS and bcachefs

An in-place rewrite is not crash-safe — a kill between truncation and
rewrite leaves a half-written file — so fscompress never does one. It clones
the file to a sibling temporary (`FICLONE`), rewrites only the data extents
in the clone (holes stay holes by construction), syncs it, copies owner,
mode, xattrs and timestamps, atomically swaps the two names
(`renameat2(RENAME_EXCHANGE)`), and deletes the old inode. At every instant
the original path resolves to a complete file; a kill leaves at most one
complete `.fscompress-tmp-*` temporary, which the next run reports and
removes.

### Usage and options

    fscompress --dry-run /mnt/data           # report only; also removes fscompress's own leftover temporaries
    fscompress --algo zstd:15 /mnt/data      # defrag -czstd -L15 semantics
    fscompress --skip-shared /mnt/data
    fscompress --exclude '*.tmp' --one-file-system /mnt/data

| Flag | Default | Meaning |
|---|---|---|
| `PATHS` | required | Directories or files to recompress |
| `--dry-run` | off | Report what would change; changes nothing about your files — except removing the tool's own crash leftovers (`.fscompress-tmp-*`) |
| `--algo ALGO[:LEVEL]` | none | Algorithm and level; btrfs (`zstd\|zlib\|lzo`), f2fs (`lz4\|zstd\|lzo`), NTFS (`lznt1`, or WOF algorithms on Windows; required — see above) |
| `--release-blocks` | off | f2fs only: release the held clusters after compressing so the saving shows in `du` — the file is write-locked until RESERVE (see above); other filesystems skip with `release-blocks-unsupported` |
| `--skip-shared` | off | Skip files with shared extents; report them instead |
| `--min-size` | `0` | Skip files smaller than this, in bytes |
| `--exclude` | none | Skip paths matching a glob; repeatable |
| `--one-file-system` | off | Do not cross mount points |
| `-j`, `--jobs` | CPUs | Worker threads |
| `--strict` | off | Exit 2 if anything was skipped |
| `-v`, `--verbose` | — | Increase log verbosity; repeatable |
| `--no-progress` | off | Disable the progress bar |

Exit codes: `0` finished, `1` fatal error, `2` finished with skips under
`--strict`, `130` interrupted by a signal. A dry run does the full
detection pass and changes nothing about your files — a dry run removes
only fscompress's own leftover `.fscompress-tmp-*` temporaries. A missing
walk root is not fatal: it surfaces as walk errors in the report, matching
fsdedup's shipped behavior.

Filesystem support: btrfs (in-place ioctl; `--algo` accepted), ZFS and
bcachefs (copy-swap rewrite; `--algo` rejected — see above), NTFS (Windows:
`FSCTL_SET_COMPRESSION` or WOF; Linux ntfs3 ≥ 6.15: lznt1 via copy-swap —
see above), f2fs (`--algo lz4|zstd|lzo`; held clusters, `--release-blocks`
— see above). Files on any other filesystem are skipped as `unsupported-fs`.
Live-tested on btrfs; the ZFS/bcachefs and NTFS smokes are manual steps in
the executor's final report.

### Building and testing fscompress

    cargo test -p fscompress

Tests follow fsdedup's conventions with `FSCOMPRESS_`-prefixed variables:
`FSCOMPRESS_TEST_DIR` relocates the temporary files, `FSCOMPRESS_ALLOW_NO_BTRFS`
skips the btrfs-dependent tests, and `FSCOMPRESS_ALLOW_NO_COMPRESSION`
disarms the shrink assertions on kernels that mark compressed extents
without actually saving space. See
`docs/superpowers/specs/2026-10-05-fscompress-design.md` for the design.

## fsoptimize: holes, compression, and sharing in one ordered pass

`fsoptimize` composes the three tools' libraries into a single invocation that
takes a tree from any state to its optimal one: zero runs become holes, files
are compressed under the filesystem's current properties, and identical content
shares physical extents. It links `fsparse`, `fscompress`, and `fsdedup` — it is
their composed form, not their wrapper: one process, one shared hashfile, and
phase transitions without re-executing or re-parsing anything.

The order is the whole point, and it is fixed: **sparse, then compress, then
dedup**.

1. **Sparse first.** Punching holes is a metadata operation that costs nothing,
   and doing it first means the compress phase never wastes work compressing
   zeros and the dedup phase never shares zero extents that are about to become
   holes.
2. **Compress second.** Compression rewrites data extents; holes survive it
   untouched, because holes are not data.
3. **Dedup last.** Sharing only makes sense on the final layout — compressed
   extents can only be shared with identically compressed extents. Deduplicating
   before compressing shares extents that the compress phase immediately splits,
   undoing the work.

Running the tools by hand in the wrong order is the failure mode fsoptimize
exists to prevent: compress after dedup breaks the sharing it just built;
dedup after nothing skips extents that compression was about to reshape.

    fsoptimize --dry-run /mnt/data                 # the plan, and what sparse would release
    fsoptimize /mnt/data                           # all three phases, in order
    fsoptimize --phases dedup,sparse /mnt/data     # a subset; any order you name, canonical order enforced
    fsoptimize --hashfile /var/cache/optimize.db /mnt/data
    fsoptimize --algo zstd:15 --skip-shared /mnt/data

| Flag | Default | Meaning |
|---|---|---|
| `PATHS` | required | Directories or files to optimize |
| `--dry-run` | off | The plan, plus the sparse phase's real no-write pass (see below); nothing is changed |
| `--phases LIST` | `sparse,compress,dedup` | Comma-separated subset to run, in any order; the canonical order is enforced. Unknown names, empty items, and duplicates are rejected |
| `--hashfile FILE` | none | One shared database: the sparse phase's unchanged-file cache and the dedup phase's anchors. Without it there is no warm behavior — an honest one-shot |
| `--min-hole-size SZ` | filesystem block size, per file | Sparse phase: smallest zero run worth punching |
| `--algo ALGO[:LEVEL]` | none | Compress phase: algorithm and level, e.g. `zstd:15`; btrfs only, same rules as fscompress. Absent: whatever the filesystem is configured with |
| `--skip-shared` | off | Compress phase: leave files with shared extents alone and report them, instead of breaking the sharing |
| `--release-blocks` | off | Compress phase: f2fs only — release the held clusters after compressing (write-locks each file until RESERVE); same rules as fscompress's flag |
| `--min-match SZ` | `64K` | Dedup phase: ignore matches shorter than this |
| `--block-size SZ` | `4K` | Dedup phase: hashing block size |
| `--anchor-rate N` | `32` | Dedup phase: index one block in N; must be a power of two |
| `--exclude GLOB` | none | Skip paths matching a glob; repeatable |
| `--one-file-system` | off | Do not cross mount points |
| `-j`, `--jobs N` | CPUs | Worker threads (feeds both of the dedup conveyor's stages) |
| `--strict` | off | Exit 2 if anything was skipped, in any phase |
| `-v`, `--verbose` | — | Increase log verbosity; repeatable |
| `--no-progress` | off | Disable the per-phase progress spinners |

Exit codes: `0` finished, `1` fatal error, `2` finished with skips under
`--strict` (a skip in any phase counts — compress walk errors and dedup walk
errors included), `130` interrupted. Usage errors also exit 2, with clap's
usage message on stderr — the house convention; the message is what tells
them apart.

Each phase speaks its own tool's report. The compress phase's trade-off is
the one number worth reading — `sharing broken: 41.0 MiB became unshared
(--skip-shared prevents this)` — next to its allocation delta; a dry run
says `sharing would break`. The dedup section closes with fsdedup's
`index:` line, and `walk errors:` appears when the walk could not read
something.

### The fsoptimize dry run is the plan, plus sparse's honest pass

`--dry-run` prints the plan — the selected phases in run order, one line each
with what that phase will do — and then runs only the sparse phase, because
fsparse carries a real no-write mode: its `would punch` / `would release`
counts come from a pass that reads and changes nothing. The compress and dedup
phases are not executed at all under `--dry-run` (their library entries have
no end-to-end no-write mode yet — the leftover sweep, the epoch bump, the
database creation), so their plan lines are the report until those modes
exist. Nothing is created: with a `--hashfile` that does not exist yet, a dry
run does not create it.

### The dedup phase has hard requirements

The dedup phase aborts the whole run with exit 1 when its target filesystem
cannot deduplicate (btrfs, XFS, bcachefs, ReFS qualify; NTFS and others do
not), or when the hashfile fingerprint disagrees with the current flags —
and by then the sparse and compress phases have already run. If you are not
sure the final volume qualifies, run `--phases sparse,compress` first and
let the dedup phase run standalone once you are.

`--hashfile` points both warm behaviors at one database: the sparse phase's
unchanged-file cache and the dedup phase's anchor index coexist in it per the
shared-database ownership rules. Keep it outside the tree you optimize. The
sparse phase excludes the hashfile from its own walk by file identity — a punch
racing the database's writer would destroy pages — but the compress phase has
no hashfile concept (its rewrite would happily swap the live SQLite file) and
the dedup phase's walk has no exclusion either (it would hash the database into
itself); outside the tree, no phase can touch it. With a warm hashfile, a
second run is a near no-op: unchanged files are skipped by stat,
already-compressed files are skipped by extent state, and already-shared
extents are reported as such. One caveat, measured rather than hypothetical:
on kernels whose rewritten files do not converge to already-compressed (this
appliance is one — fscompress documents the quirk), a bare warm rerun's
compress phase re-rewrites those files and breaks the sharing the previous
dedup built; pass `--skip-shared` on warm reruns and the run is a true no-op
with the sharing preserved.

### Building and testing fsoptimize

fsoptimize is the root crate — a plain `cargo build --release` (or
`cargo test --workspace`) from the repository root covers it together
with the library crates. The btrfs fixtures use the same conventions,
`FSOPTIMIZE_`-prefixed: `FSOPTIMIZE_TEST_DIR` relocates the btrfs
fixtures, `FSOPTIMIZE_ALLOW_NO_BTRFS` skips the live tests. The suite
also honors `FSCOMPRESS_ALLOW_NO_COMPRESSION` where an assertion would
depend on the kernel's compression classification. See
`docs/superpowers/specs/2026-10-05-fsoptimize-design.md` for the design.

## Building and testing

    cargo build --release
    cargo test

Tests run as an ordinary user. Integration tests create temporary files in the
current directory; if it is not on a reflink filesystem, point them elsewhere:

    FSDEDUP_TEST_DIR=/mnt/btrfs cargo test

The fsparse live tests follow the same convention:

    FSPARSE_TEST_DIR=/mnt/btrfs cargo test

Scenarios whose filesystem lacks the required support (dedup, hole punching)
are skipped, not failed.

Platform code is compile-gated for every target on every change — no
platform toolchain is needed for a check:

    cargo check --target aarch64-apple-darwin --workspace
    cargo check --target x86_64-pc-windows-gnu --workspace

The macOS backend (`SEEK_DATA`/`SEEK_HOLE`, `F_PUNCHHOLE`) is written against
the vendored `libc` — 0.2.189 pins `SEEK_HOLE` 3, `SEEK_DATA` 4, `F_PUNCHHOLE`
99, matching the XNU/BSD headers cited in the source; the lockfile holds that
version, and an upgrade re-checks the cited headers. The Windows backend
(`FSCTL_GET_RETRIEVAL_POINTERS`, `FSCTL_SET_SPARSE`, `FSCTL_SET_ZERO_DATA`,
`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) is written against windows-sys with the
struct layouts the byte math depends on pinned by compile-time assertions —
a windows-sys upgrade that moves a field fails the build instead of silently
misreading an extent map. What a check cannot prove — that APFS answers the
seek pair, that ReFS actually clones — is what the per-platform smoke lists
above are for.

## Design

See `docs/superpowers/specs/2026-08-10-fsdedup-design.md`, and
`docs/superpowers/specs/2026-10-05-sqlite-hashfile-conveyor-design.md` for the
hashfile and the conveyor pipeline. `fsparse` is specified in
`docs/superpowers/specs/2026-10-05-fsparse-design.md`, `fscompress` in
`docs/superpowers/specs/2026-10-05-fscompress-design.md`, and `fsoptimize` in
`docs/superpowers/specs/2026-10-05-fsoptimize-design.md`.

## License

MIT
