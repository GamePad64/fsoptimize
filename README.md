# fsoptimize

One pass over a tree: punch holes into zero runs, recompress files with the
filesystem's own compression, and make identical blocks share physical
extents. Works on filesystems that can do these things natively (btrfs, XFS,
bcachefs, ZFS, f2fs, NTFS, APFS, ReFS); no root required.

Each capability is an opt-in phase flag. `fsoptimize -s -c -d /mnt/data` runs
all three, in a fixed order: sparse, then compress, then dedup. The order is
not a preference. Punching holes is a metadata operation that costs nothing,
so it goes first and the compress phase never wastes work compressing zeros.
Compression rewrites data extents, so it goes before dedup: compressed
extents can only be shared with identically compressed extents, and
deduplicating first would build sharing that the compress pass immediately
tears apart. Running the phases by hand in the wrong order is the failure
mode this tool exists to prevent.

The kernel compares both byte ranges itself before `FIDEDUPERANGE` shares
anything, so a hash collision or a concurrent write cannot corrupt data. The
worst case is wasted work. Interrupting a run at any moment is safe.

## Usage

```
fsoptimize -s -c -d /mnt/data            # all three phases, in order
fsoptimize -scd --dry-run /mnt/data      # plan + sparse's no-write pass
fsoptimize -s --min-hole-size 64K /mnt/images
fsoptimize -c --algo zstd:15 --skip-shared /mnt/data
fsoptimize -d -j 8 --min-match 1M /backups
fsoptimize -d --hashfile /var/cache/fsdedup.db /mnt/data
fsoptimize --materialize /mnt/data       # undo sparse: fill holes back in
fsoptimize -c --algo none /mnt/data      # undo compress
```

Options:

| Flag | Default | Meaning |
|---|---|---|
| `PATHS` | required | Directories or files to optimize |
| `-s`, `--sparse` | off | Punch holes into zero runs |
| `-c`, `--compress` | off | Recompress with filesystem-native compression |
| `-d`, `--dedup` | off | Share identical blocks via reflinks |
| `--dry-run` | off | The plan, plus the sparse phase's real no-write pass; nothing is changed |
| `--hashfile FILE` | none | One shared SQLite database: the sparse phase's unchanged-file cache and the dedup phase's anchor index. Without it every run is an honest one-shot |
| `--min-hole-size SZ` | fs block size, per file | Sparse: smallest zero run worth punching |
| `--algo ALGO[:LEVEL]` | none | Compress: algorithm and level, e.g. `zstd:15`. `none` decompresses (the undo direction). Absent: whatever the filesystem is configured with |
| `--skip-shared` | off | Compress: leave files with shared extents alone and report them, instead of breaking the sharing |
| `--release-blocks` | off | Compress: f2fs only — release the held clusters after compressing so the saving shows in `du`. Each released file is write-locked until `F2FS_IOC_RESERVE_COMPRESS_BLOCKS` reverts it |
| `--materialize` | off | Sparse's inverse: allocate punched holes back into real space. Runs alone — conflicts with `--min-hole-size`, `-c`, `-d` at parse time |
| `--min-match SZ` | `64K` | Dedup: ignore matches shorter than this |
| `--block-size SZ` | `4K` | Dedup: hashing block size |
| `--anchor-rate N` | `32` | Dedup: index one block in N; must be a power of two |
| `--exclude GLOB` | none | Skip paths matching a glob; repeatable |
| `--one-file-system` | off | Do not cross mount points |
| `-j`, `--jobs N` | CPUs | Worker threads |
| `--strict` | off | Exit 2 if anything was skipped |
| `-v`, `--verbose` | — | Increase log verbosity; repeatable |
| `--no-progress` | off | Disable the progress bar |

Exit codes: `0` finished, `1` fatal error, `2` finished with skips under
`--strict` (a skip in any phase counts), `130` interrupted. Usage errors
also exit 2, with clap's usage message on stderr; the message is what tells
them apart.

## What each phase does

**Sparse** punches holes into runs of zero bytes inside existing files
(`FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE` on Linux, `F_PUNCHHOLE` on
macOS, `FSCTL_SET_ZERO_DATA` on Windows). The file's length and content are
unchanged; the blocks behind the zeros are freed. Content-aware shrinking
for files that refuse to shrink: database dumps, VM images, archives
written with zero padding. util-linux's `fallocate --dig-holes` does this
for one file; the sparse phase does it for a tree, block-size aware, with a
report.

fsparse never skips a file for sharing extents. Punching a shared extent
drops only this file's reference to the physical data; the other sharers
keep theirs. A shared extent full of zeros costs real space for every
referencing file, while a hole costs nothing. Compressed extents are
punched too: a compressed extent of zeros disappears entirely.

A zero run is punched only if it is at least `--min-hole-size` and
block-aligned. Whether a filesystem can punch at all is decided
empirically, one real punch attempt per device on a transient scratch file
(created unnamed, removed immediately), not by a filesystem allowlist.
Files on filesystems without punch support are skipped with a reason,
never half-processed.

**Compress** makes a file's stored representation use the filesystem's own
compression, for files written before compression was turned on and
staying uncompressed forever. On btrfs a single in-place
`BTRFS_IOC_DEFRAG_RANGE` ioctl; on ZFS, bcachefs, f2fs (flag-first), and
Linux ntfs3 a crash-safe copy-then-atomic-swap rewrite; on macOS decmpfs
(`--algo lzfse|zlib`); on Windows `FSCTL_SET_COMPRESSION` (lznt1) or the
Windows Overlay Filter (`xpress4k`/`xpress8k`/`xpress16k`/`lzx`).

`--algo name[:level]` carries algorithm and level in one value, the same
shape as the btrfs mount option: btrfs takes `zstd:-15..15` (negative
levels trade ratio for speed; kernel 6.15+), `zlib:1..9`, `lzo`. f2fs takes
`lz4|zstd|lzo`. Without `--algo`, btrfs recompresses with whatever the
inode property or mount default already selects. On ZFS and bcachefs there
is no per-file algorithm knob; `--algo` is rejected there with the
property command to run instead:

```
zfs set compression=zstd <dataset>
bcachefs set-fs-option compress=zstd
```

fscompress never changes dataset or filesystem properties itself. Those
decide where all future writes land and outlive the run. The phase
rewrites existing files under whatever compression the filesystem is
currently configured with.

Compressing a shared extent breaks the sharing — the filesystem copies the
data. The phase does not skip such files by default (under snapshots, the
common NAS shape, a skip-by-default would compress nothing); it compresses
and counts the breakage:

```
files compressed: 3 (already compressed: 12, skipped: 1)
data: 10.2 GiB → 4.1 GiB allocated
sharing broken: 3.5 GiB became unshared (--skip-shared prevents this)
skips by reason: unsupported-fs 2, compression-unsupported 1
```

`--skip-shared` flips the policy: files with shared extents are skipped
and counted with their shared byte total. Without `--algo` the leading
line says `rewritten` rather than `compressed`, because a plain defrag may
legitimately not shrink anything; the `data:` delta is the honest signal
either way.

On f2fs the space saved is **held**, not freed: compressed clusters stay
in f2fs's cluster map and `st_blocks` keeps counting the full allocation
until `F2FS_IOC_RELEASE_COMPRESS_BLOCKS` returns the space.
`--release-blocks` opts into that release, at a documented price: a
released file is write-locked — every write fails — until
`F2FS_IOC_RESERVE_COMPRESS_BLOCKS` restores the held clusters. Release
only files you are done writing. On any other filesystem the flag skips
files as `release-blocks-unsupported` rather than pretending.

Crash safety: an in-place rewrite is not crash-safe — a kill between
truncation and rewrite leaves a half-written file — so the compress phase
never does one where the filesystem cannot. It clones the file to a sibling
temporary, rewrites only the data extents in the clone (holes stay holes),
syncs it, copies owner, mode, xattrs and timestamps, atomically swaps the
two names (`renameat2(RENAME_EXCHANGE)`), and deletes the old inode. At
every instant the original path resolves to a complete file; a kill leaves
at most one complete `.fscompress-tmp-*` temporary, which the next run
reports and removes.

**Dedup** finds identical blocks across files and makes them share the
same physical extents via `FIDEDUPERANGE` (Linux), `clonefile(2)`
(macOS, whole-file clones only), or `FSCTL_DUPLICATE_EXTENTS_TO_FILE`
(Windows, ReFS only). Verified by hand on live btrfs: two independent
identical 8 MiB files converge to one physical extent, gain the `shared`
flag, checksums unchanged, and a second run is a no-op. On a ReFS volume
(Windows Server 2016+, or a Dev Drive on Windows 11) live-verified
2026-12-20: two identical 2 MiB files deduped to fully shared extents
with identical content; repeat runs are byte-safe, the ioctl calls
become no-ops the filesystem answers successfully.

On macOS the dedup route is whole-file clones of byte-identical files via
`clonefile(2)`; block-level sharing is not offered by APFS. Other volumes
refuse.

### The only modifying operation

Outside the compress phase's rewrites, the only modifying operation in the
dedup path is `FIDEDUPERANGE` (and its per-OS equivalents). The tool never
writes file data, never deletes files, never creates hardlinks, and never
changes permissions or ownership.

The realistic cost of deduplication is **fragmentation**: shared extents
mean later writes trigger copy-on-write. `--min-match` exists to keep that
in check — sharing small fragments costs more than the space it saves.

### What dedup will and will not find

`--anchor-rate 32` indexes one block in 32, chosen by content rather than
by position, and each hit is grown to its full extent. Detection
probability for a duplicate region: ~64% at 128 KiB, ~98% at 512 KiB,
~99.97% at 1 MiB. Lower the rate to catch shorter duplicates at the cost
of a larger index.

Duplicates shifted by a non-block-aligned amount are not found. This is a
deliberate limitation, not a bug, and the end-to-end test suite asserts
the absence of such matches. Blocks are cut at fixed offsets, so a copy
with a 100-byte header prepended shares no blocks with the original.
Catching those needs content-defined chunking with a rolling hash, which
this version does not implement. Aligned duplicates — file copies,
snapshots, VM images, backups — are the target case and are found.

A run's memory use is bounded by fixed-size buffers and channel
capacities; it does not grow with the amount of data scanned. The index
lives in the hashfile on disk, not in RAM.

### `cp` already deduplicated your test tree

`cp` on btrfs reflinks by default: modern coreutils use `--reflink=auto`,
so `cp file file-copy` produces two files that already share every extent.
Running the dedup phase on them reports `already shared` and does nothing.
That is the tool correctly noticing there is nothing left to do. To see it
actually work, use two byte-identical files that were **not** produced by
a reflinking copy — write the same content twice, or `cp --reflink=never`.

## Undoing: materialize and `--algo none`

The tool runs in reverse.

`--materialize` is the sparse phase's inverse: it allocates punched holes
back into real space (Linux: one `fallocate(mode=0)` per file; Windows and
macOS: a plain rewrite). It runs alone — the punch parameters and the
`-c`/`-d` flags refuse the combination at parse time. Mind the direction
of the trade: a file with 100 GiB of logical holes will ask the disk for
100 GiB when materialized. `--dry-run` reports the exact bytes first, and
ENOSPC fails the file untouched.

`--algo none` removes the filesystem's compression from a file — the
mirror of the compress pass, same walker, reports, and skip semantics. A
file without the compressed marker answers `already uncompressed`, the way
a compressed file answers `already compressed` in the forward pass. Per
filesystem: btrfs uncompresses via a non-compressing defrag (the extents
stay marked per the mount's policy, and on a `compress-force` mount the
next write re-compresses — set the per-file `compression=no` property for
a persistent undo), f2fs runs `F2FS_IOC_DECOMPRESS_FILE` then clears the
flag, ntfs3 rewrites without the compressed attribute, APFS strips the
decmpfs state with a plain copy+rename, and NTFS switches the LZNT1
attribute off in place and un-backs WOF files by plain rewrite (external
backing is set-only; there is no un-back ioctl). ZFS and bcachefs skip
loudly: their compression is a dataset-level property, not a per-file one.

## The hashfile

`--hashfile` points the run at a SQLite database that survives between
runs. It serves two phases at once: the sparse phase's unchanged-file
cache and the dedup phase's anchor index. Without it, each run builds a
temporary database and deletes it at exit — the same work, nothing
remembered.

The dedup side stores one row per anchor occurrence (hash, file, offset),
per-file identity and stat (dev, ino, path, size, mtime, completion
status), and the run parameters the index was built under. A second run
over the same tree is **warm**: each file whose size and mtime still match
its row is skipped without reading a single byte, at a cost of one stat
and one `SELECT` per file. Changed files are re-hashed from scratch, and
so are files that were mid-hash when a previous run was interrupted — an
interrupted run is resumed by simply running it again. Files that have
disappeared from the tree are dropped at the end of a completed walk.

The sparse side keeps its own stat in its own table; a file whose size and
mtime still match is skipped without a single read. After a punch the zero
runs are holes and no longer appear in any data extent, so idempotency is
natural: a second run finds nothing to punch and reads only the data
regions that remain.

Keep the hashfile outside the tree you scan. It is written on every run,
so one inside the scan scope looks changed on every run and is re-hashed
from scratch each time. The sparse phase excludes the hashfile from its
own walk by file identity (dev, ino), not by path, but the compress phase
has no hashfile concept (its rewrite would happily swap the live SQLite
file) and the dedup walk has no exclusion either (it would hash the
database into itself). Outside the tree, no phase can touch it.

The dedup parameters are remembered too. Re-running with a different
`--block-size`, `--anchor-rate` or `--min-match` against the same hashfile
is refused with an error that names the mismatch; delete the hashfile to
rebuild it. There is no `--rebuild`.

At the default parameters the hashfile weighs about **400–500 MB per TiB
of scanned data** (roughly 40–50 bytes per anchor row), covering unique
content — anchors are an occurrence registry, so duplicated content grows
it in proportion. When files are deleted or change, their rows become free
pages that SQLite reuses; the file itself does not shrink without
`VACUUM`, which the tool does not run for you.

### What `freed` means in the report

The report's `freed` line counts bytes that became newly shared, tallied
per destination file: each byte range is credited once per distinct file
it lands in during the run, not once per unit of physical space. That
equals actual physical space reclaimed only when the destination files did
not already share extents with each other before the run.

Concrete case: three files already share one 8 MiB extent (say, from a
prior reflink copy), plus a fourth, independent file with the same 8 MiB
of content but no shared extent. The dedup phase pairs the fourth file
against the other three one pairing at a time. Each pairing credits 8 MiB
to `freed` — the report says **24 MiB freed**, but only one 8 MiB extent
was actually reclaimed. If you need physical space accounting, compare
filesystem usage (e.g. `btrfs filesystem df`) before and after rather than
reading `freed` as a `df` delta.

With `-j` above 1 there is an extra wrinkle: which file becomes a
duplicate region's dedup source (the one that keeps its extents) is
decided by scheduling, since hashing workers race to claim each hash. The
per-file split of `freed` varies from run to run, and with it the total.
Pin `--jobs 1` if you want reproducible numbers.

## Sparse and compression compete, not overlap

On compressible files the sparse phase's share of the savings is small: a
zero cluster collapses to metadata under compression, and a punch frees it
1:1, so compression wins or ties on zero runs. Sparse earns its keep where
compression does not apply at all. Incompressible data (encrypted blobs,
media, dumps) still frees 1:1 when its zero regions are punched —
immediately, with no transcode, and the file keeps fast random writes
(compressed files degrade on write: ntfs3 pays for compressed writeback,
f2fs blocks writes entirely after `RELEASE_COMPRESS_BLOCKS`). And on
filesystems with no compression mechanism (ext4, XFS), sparse is the only
space phase there is. The canonical order encodes this: punch what
transcoding would have to copy anyway, compress what remains compressible,
share what is left.

## Platform support

The build covers Linux, macOS, and Windows, and every platform ships
exactly what its filesystems can do. Capability probes are empirical
everywhere: the punch, compress, and dedup paths try the real operation on
a scratch file and ask the kernel, per volume — never a filesystem-name
allowlist. Whatever a volume cannot do is skipped loudly, each report
naming the reason (`unsupported-fs`, `compression-unsupported`,
`dedup unsupported`), never approximated.

Per filesystem, per OS:

| Filesystem | Linux | macOS | Windows |
|---|---|---|---|
| btrfs | sparse, compress (`zstd\|zlib\|lzo`, in-place ioctl), dedup (`FIDEDUPERANGE`) | skipped loudly | skipped loudly |
| XFS | sparse, dedup; no compress mechanism | skipped loudly | skipped loudly |
| ext4 | sparse only; no compress, no dedup | — | — |
| f2fs | sparse, compress (`lz4\|zstd\|lzo`, `--release-blocks`); no dedup | — | — |
| bcachefs | sparse, compress (crash-safe rewrite), dedup | skipped loudly | skipped loudly |
| ZFS | sparse, compress (crash-safe rewrite, property-driven); dedup when the kernel ships `FIDEDUPERANGE` | skipped loudly | skipped loudly |
| APFS | — | sparse (`F_PUNCHHOLE`), compress (`lzfse\|zlib` via decmpfs), dedup (whole-file `clonefile(2)`) | — |
| HFS+ | — | sparse; no compress, no dedup | — |
| NTFS | sparse, compress (`lznt1` via ntfs3 ≥ 6.15); no dedup | unsupported | sparse (`FSCTL_SET_SPARSE` + `SET_ZERO_DATA`), compress (`lznt1` in place, or WOF `xpress4k`/`xpress8k`/`xpress16k`/`lzx`); no dedup |
| ReFS | — | — | sparse, dedup (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`); no per-file compress |
| exFAT, FAT | unsupported everywhere | unsupported everywhere | skipped loudly |

Notes the table compresses: XFS and bcachefs dedup paths have not been
live-tested (the capability probe is empirical, not an allowlist, so they
are expected to work); released OpenZFS has no `FIDEDUPERANGE` yet — it
exists on master only, as of writing — so the probe reports today's ZFS as
unsupported and skips it cleanly, and a release that ships it works with no
code change. Sparse is decided per device by a real punch attempt on a
transient scratch file, not by this table: ext4 and XFS punch in practice,
whatever their row implies. "—" means the filesystem does not exist on
that platform; "skipped loudly" means it exists there and the run reports
the skip with a reason instead of approximating.

Released OpenZFS has no `FIDEDUPERANGE` yet (it exists on master only, as
of writing), so the probe reports today's ZFS as unsupported and skips it
cleanly; a release that ships it will work with no code change.

On Android and OpenHarmony — the primary f2fs platforms — what works
depends on where the data lives: private app directories and rooted
devices reach the lower f2fs and get full functionality, but shared
storage (`/storage/emulated`) is a FUSE view whose passthrough covers only
read/write/mmap. The compression ioctls are not passthrough operations, so
even with All files access granted the phases probe-fail and skip loudly.

### Testing off Linux

macOS runs the suite natively (`cargo build && cargo test`, with
`FSPARSE_TEST_DIR`/`FSDEDUP_TEST_DIR` pointed at an APFS path). Windows is
exercised through a Vagrant + libvirt guest: cross-compile on the Linux
host with the GNU target — no MSVC toolchain is needed in the guest:

    cargo build --release --target x86_64-pc-windows-gnu

The host needs the mingw-w64 toolchain (`gcc-mingw-w64-x86-64`;
`windows-sys` and `getrandom` invoke its dlltool even for an ordinary
build) and a linkable sqlite3 for the target, which rusqlite expects off
Linux — either a mingw `libsqlite3` import library or the crate's
`bundled` feature. Copy the exe into the guest over the Vagrant share or
ssh, and run the smoke checks against an NTFS volume (sparse) and a ReFS
volume (dedup). The design doc's testing section
(`docs/superpowers/specs/2026-10-06-os-port-design.md`, §5) covers the
loop.

Platform code is compile-gated for every target on every change — no
platform toolchain is needed for a check:

    cargo check --target aarch64-apple-darwin --workspace
    cargo check --target x86_64-pc-windows-gnu --workspace

The macOS backend (`SEEK_DATA`/`SEEK_HOLE`, `F_PUNCHHOLE`) is written
against the vendored `libc` — 0.2.189 pins `SEEK_HOLE` 3, `SEEK_DATA` 4,
`F_PUNCHHOLE` 99, matching the XNU/BSD headers cited in the source. The
Windows backend (`FSCTL_GET_RETRIEVAL_POINTERS`, `FSCTL_SET_SPARSE`,
`FSCTL_SET_ZERO_DATA`, `FSCTL_DUPLICATE_EXTENTS_TO_FILE`) is written
against windows-sys with the struct layouts the byte math depends on
pinned by compile-time assertions — an upgrade that moves a field fails
the build instead of silently misreading an extent map. What a check
cannot prove — that APFS answers the seek pair, that ReFS actually clones
— is what the per-platform smoke lists cover.

## How it works

1. Walk the given paths and collect regular files.
2. For each file, get its extent map via `FIEMAP` and read it in 4 KiB blocks.
3. Hash each block with `xxh3`; blocks whose hash passes the content filter
   become anchors and go into the index.
4. A repeated anchor is a candidate. Compare bytes around both locations and
   grow the match left and right to its real boundaries.
5. Align the range and hand it to `FIDEDUPERANGE`.

## Building and testing

    cargo build --release
    cargo test

Tests run as an ordinary user. Integration tests create temporary files in
the current directory; if it is not on a filesystem with the features under
test, point them elsewhere:

    FSDEDUP_TEST_DIR=/mnt/btrfs cargo test
    FSPARSE_TEST_DIR=/mnt/btrfs cargo test

Scenarios whose filesystem lacks the required support (dedup, punching,
compression) are skipped, not failed. `FSOPTIMIZE_TEST_DIR` relocates the
btrfs fixtures, `FSOPTIMIZE_ALLOW_NO_BTRFS` skips the live tests, and
`FSCOMPRESS_ALLOW_NO_COMPRESSION` disarms the shrink assertions on kernels
that mark compressed extents without actually saving space.

## Design

See `docs/superpowers/specs/2026-08-10-fsdedup-design.md` and
`2026-10-05-sqlite-hashfile-conveyor-design.md` for dedup and the hashfile
conveyor, `2026-10-05-fsparse-design.md`, `2026-10-05-fscompress-design.md`,
and `2026-10-05-fsoptimize-design.md` for the phases,
`2026-10-06-os-port-design.md` for the OS port, and
`2026-12-21-fs-cohesion-design.md` for the per-filesystem capability model.

## License

MIT
