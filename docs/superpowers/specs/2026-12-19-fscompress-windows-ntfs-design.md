# fscompress — NTFS compression (Windows LZNT1/WOF, Linux ntfs3 LZNT1) — design

Date: 2026-12-19
Status: design approved in discussion, pending spec review
Extends: `2026-10-05-fscompress-design.md` (wave 2 of the os-port plan,
`2026-10-06-os-port.md`). Adds the NTFS compression backends: Windows
(both native mechanisms) and Linux ntfs3 (the LZNT1 attribute route).

## 1. Context and goal

fscompress v1 is Linux-only: the btrfs defrag route and the copy-swap
rewrite (ZFS, bcachefs). Everything else — including NTFS under every
platform — reports the loud `unsupported-fs` skip.

NTFS carries two independent, mutually exclusive compression mechanisms,
and a third route opens on Linux with kernel 6.15+ ntfs3. This spec adds
them in three phases:

- **Phase 1 — LZNT1, both platforms.** Windows: `FSCTL_SET_COMPRESSION`
  (in-place, ntfs.sys compresses). Linux ntfs3: the copy-swap rewrite with
  the `system.ntfs_attrib` compressed flag (ntfs3 compresses on write
  since 6.15 — verified live on 7.0.0-48, 16:1 on a compressible pattern).
- **Phase 2 — WOF (Windows only).** `FSCTL_SET_EXTERNAL_BACKING` with
  XPRESS4K/8K/16K chunked Xpress-Huffman.
- **Phase 3 (optional) — WOF LZX.** Same container, LZX chunk codec.

Success criteria:

- Windows: `--algo lznt1` on an NTFS file produces the `Compressed`
  attribute; allocated size drops; content and size survive. `--algo
  xpress8k` produces a WofCompressedData-backed file that `compact.exe /q`
  and Windows reads correctly.
- Linux (ntfs3 ≥ 6.15): `--algo lznt1` via copy-swap produces a file the
  kernel reports as COMPRESSED with a real `Compressed size` below the
  logical size; content survives byte-for-byte.
- Second runs skip as `already-compressed`; unsupported configurations
  (ReFS, FAT/exFAT, Linux ntfs-3g, macOS NTFS drivers) skip loudly with
  named reasons.
- Linux behavior on non-NTFS filesystems is byte-for-byte unchanged (the
  263-test suite stays the regression net).

## 2. Facts established live (this design's evidence base)

All verified during the design discussion (2026-12-19, Windows 11 Pro VM
192.168.122.58, Ubuntu host kernel 7.0.0-48-generic, loop-mounted ntfs3):

1. **LZNT1 and WOF are mutually exclusive file states, not layers.**
   Applying WOF to an NTFS-compressed file fails (0 files compressed);
   applying WOF removes the `Compressed` attribute (the file becomes
   Archive | Sparse | Reparse point with a `WofCompressedData` stream).
   Overwriting a WOF file decompresses it completely (bare Archive).
   Consequence: algorithm choice is a routing decision, not a default;
   without `--algo` on NTFS fscompress must skip, not pick.
2. **NTFS native compression on Windows is one ioctl in place.**
   `FSCTL_SET_COMPRESSION` (COMPRESSION_FORMAT_LZNT1 = 2); no rewrite
   machinery, no copy-swap.
3. **ntfs3 compresses on write since 6.15** (Komarov's "write support for
   compressed files (LZNT1)"). Verified: an empty file flagged via
   `system.ntfs_attrib = 0x800`, then written with 8 MiB of 'A', lands
   with `Attribute flags 0x0001`, `Compression unit 4`,
   `Compressed size 524288` (16:1). No mount option exists or is needed —
   compression is per-file attribute, per kernel docs.
4. **Linux `stat()` lies about NTFS compressed allocation**: ntfs3 reports
   allocated = logical through `st_blocks`; the real figure lives in the
   MFT `Compressed size` field. fscompress's allocated_before/after
   metric must NOT use `st_blocks` on NTFS (see §5).
5. **The copy-swap rewrite fits the ntfs3 route**: create temporary,
   set the xattr flag on the empty temporary, write content (the kernel
   compresses), `renameat2(RENAME_EXCHANGE)`, delete the old inode. The
   existing `rewrite::swap` machinery needs only a flag-setting hook.
6. **WOF container format is documented and implemented in the wild**:
   reparse point `IO_REPARSE_TAG_WOF` (0x80000017) carrying
   WOF_EXTERNAL_INFO (version 1 + provider GUID
   {B83B7E72-3E96-4E74-AAD7-9D981D1B67FF} for file compression) plus
   WOF_FILE_COMPRESSION_INFO_V1 (algorithm id, chunk size); the main
   $DATA becomes a sparse placeholder; the payload lives in the
   `WofCompressedData:$DATA` alternate stream as a chunk table plus
   independently compressed chunks. References: MS-XCA (algorithm),
   ntfs-3g-system-compression (read+write reference implementation).
7. **Chunk codecs**: XPRESS4K/8K/16K are Xpress Huffman (MS-XCA
   LZ77+Huffman) with 4K/8K/16K chunk sizes; LZX is the MS-XCA LZX.
   `rust-lzxpress` (MagnetForensics) has only Plain LZ77 compress and
   LZNT1 decompress — not usable for WOF. `ms-compress` (CaddyGlow,
   LGPL-2.1/Zlib/Apache-2.0/MIT per component) has the WIM Xpress-Huffman
   compressor, LZNT1 compress, and LZX compress — selected as the Phase
   2/3 chunk codec (stream format is identical to the Windows buffer
   variant; only the chunk-table wrapper differs, and that wrapper is
   ours).
8. **ntfs3 reads WOF files** (CONFIG_NTFS3_LZX_XPRESS=y ships
   xpress_decompress.c and lzx_decompress.c and expects the
   `WofCompressedData` stream) — usable as a Linux-side validator for
   Phase 2 output. Creating WOF from Linux is Phase 2+ territory
   (reparse-xattr and ADS support in ntfs3 must be probed first; not
   part of this spec's committed scope).
9. **ReplaceFileW is not a copy-swap substitute** (for the record): it
   merges the ORIGINAL's attributes and named streams into the
   replacement (a WofCompressedData stream would be dragged along), and
   its failure modes leave intermediate states. Linux-only RENAME_EXCHANGE
   stays the only swap primitive; Windows routes avoid swapping entirely.

## 3. Routing and CLI

`fskind::Kind` gains `Ntfs`. Detection:

- Windows: `GetVolumeInformationW` fs name == "NTFS" (fs_core already
  exposes `fs_type_name`) + empirical probe before the run, per the
  family convention: attempt the real operation on a scratch file, never
  an allowlist. ReFS answers "NTFS"? No — ReFS reports "ReFS"; FAT/exFAT
  report their names; all route to Other → unsupported-fs skip.
- Linux: `statfs` magic `NTFS_SB_MAGIC` (0x5346544e) → `Kind::Ntfs`. Only
  meaningful on ntfs3 ≥ 6.15; ntfs-3g (FUSE) answers a different magic
  (`0x5346544e` for the old in-kernel driver is read-only anyway) — the
  per-volume probe decides, not the name: scratch-file flag+write+readback,
  comparing compressed size against logical.
- macOS: NTFS stays `Other` (no writable native driver; no route).

`--algo` mapping (new variants in `Algo`):

| `--algo` | Windows route | Linux ntfs3 route |
|---|---|---|
| `lznt1` | FSCTL_SET_COMPRESSION | copy-swap + xattr flag |
| `xpress4k` / `xpress8k` / `xpress16k` | WOF backing, that chunk size | unsupported (`algo-rejected-ntfs-linux`) |
| `lzx` | WOF backing (Phase 3) | unsupported |
| *(absent)* | skip `algo-required-ntfs` (report key names both mechanisms; no default — the mechanisms are too different to pick silently) | same skip |
| `zstd`/`zlib`/`lzo` on NTFS | `algo-rejected-ntfs` | `algo-rejected-ntfs` |

All new algorithms take no level (`LevelNotAllowed` path already exists).
CLI parsing changes are additive; Linux CLI surface is unchanged for
existing algorithms.

## 4. Windows backend (Phase 1 Windows + Phase 2)

New module `fscompress/src/windows.rs` (compiled on Windows only), one
`Backend` implementation with two routes chosen by `--algo`:

### 4.1 LZNT1 route

1. Probe: scratch file, `FSCTL_SET_COMPRESSION(COMPRESSION_FORMAT_LZNT1)`;
   failure → volume unsupported for this route (loud skip).
2. Already-compressed check: `GetFileAttributesW` has
   `FILE_ATTRIBUTE_COMPRESSED` → `Outcome::AlreadyCompressed`.
3. Action: `DeviceIoControl(FSCTL_SET_COMPRESSION,
   COMPRESSION_FORMAT_LZNT1)` on the open handle. In-place; the kernel
   rewrites the $DATA. Cluster-size floor: files smaller than the NTFS
   compression unit gain nothing — still attempted; the report shows the
   honest delta (or zero).
4. Metric: `GetCompressedFileSizeW` for allocated before/after (`st_blocks`
   is unavailable on Windows; std's `len()` is logical).

Compression and shared extents are orthogonal here: LZNT1 in-place does
not touch the extent map, so `--skip-shared` applies the same way it does
on Linux (shared files report `Skipped(Shared)` before the ioctl when the
flag is set).

### 4.2 WOF route (Phase 2)

**Windows compresses the file itself.** `FSCTL_SET_EXTERNAL_BACKING` is
a data-source-level ioctl: the WOF file-compression provider reads the
content, compresses it (Xpress Huffman chunks or LZX, per the algorithm
we pass), builds the chunk table and the `WofCompressedData` ADS, and
flips the file to the sparse-placeholder reparse form. `compact.exe
/exe` is a thin wrapper over this ioctl — no userspace codec is involved
(ms-compress is needed only for the future Linux-WOF route, §8).

1. Probe: scratch file, `FSCTL_SET_EXTERNAL_BACKING` with provider GUID +
   algorithm; failure → unsupported (ReFS: no WOF provider; FAT: none).
2. Already-compressed check: read the reparse tag via
   `DeviceIoControl(FSCTL_GET_REPARSE_POINT)`; tag `IO_REPARSE_TAG_WOF` →
   `AlreadyCompressed` (algorithm from the payload; converting between
   WOF algorithms is out of scope, matching v1's "no algorithm
   conversion" rule).
3. Action: `DeviceIoControl(FSCTL_SET_EXTERNAL_BACKING)` on the open
   handle with `WOF_EXTERNAL_FILE_ID` + `WOF_FILE_COMPRESSION_INFO_V1`
   (provider {B83B7E72-3E96-4E74-AAD7-9D981D1B67FF}, algorithm id and
   chunk size per `--algo`). The ioctl is atomic at the filesystem
   level: no temporary, no swap, no crash window — a crash before it
   leaves the file untouched, after it a valid WOF file. In-use files
   the ioctl refuses (ERROR_...) → skip, not error.
4. Metric: `GetFileInformationByHandleEx(FileStandardInfo)` allocation
   before/after (after the call the file is a placeholder whose
   allocation equals the payload size).

### 4.3 Phase 3 — LZX

Same container; chunk codec `ms_compress::compress_lzx`. Gated behind
`--algo lzx` and the probe (the provider must accept algorithm id 4).
Committed scope: only if Phase 2's round-trip harness generalizes cleanly;
otherwise stays out.

## 5. Linux ntfs3 backend (Phase 1)

Route: the existing copy-swap rewrite with a flag-setting hook.

- `fskind::detect` maps NTFS magic → `Kind::Ntfs` on Linux.
- `algo_rejection` gains: NTFS on Linux rejects every algorithm except
  `lznt1`; absent `--algo` → the same `algo-required-ntfs` skip as
  Windows.
- `SwapRewriteBackend` extension (or a sibling `NtfsRewriteBackend`):
  before writing content into the temporary, set
  `system.ntfs_attrib = 0x800` on the empty file (plain
  `fsetxattr`; verified the flag survives content writes). The rest —
  write, exchange, unlink — is the existing machinery unchanged.
- Probe (decisive, per convention): scratch empty file, set flag, write a
  compressible block, read the real allocation (see below). ntfs3 < 6.15
  writes without compressing: the probe measures compressed-vs-logical and
  rejects the volume when nothing shrank → loud skip naming the kernel
  requirement.
- **Metric correction (live-verified gotcha)**: `st_blocks` reports
  allocated == logical on ntfs3 compressed files, so `allocated_bytes()`
  would always show a zero delta. The honest figure is the MFT
  `Compressed size`. Reading it from Linux requires either `showmeta`
  privileges or FIEMAP analysis; the practical probe-time metric: compress
  the scratch file, compare FIEMAP-mapped bytes vs logical (FIEMAP on
  compressed ntfs3 files reports the compressed extent map — verified in
  the same live session that FIEMAP works on ntfs3; if the live check
  contradicts this at implementation time, the fallback metric is
  content-hash-verified success + a report line without a byte delta,
  never a fabricated number).

## 6. Dependencies

- `ms-compress` (CaddyGlow), dev/source-audited, LGPL-2.1+Zlib+Apache-2.0+MIT
  per-component — **not needed for Windows** (the kernel compresses WOF
  via the ioctl); required only for the future Linux-WOF route (§8) and
  usable as an LZNT1 fixture generator in tests. License note: the
  workspace is MIT; LGPL components are acceptable for CLI tooling
  (relink obligation), recorded here per the os-port plan's citation
  discipline. Fallback if unacceptable: own Xpress-Huffman encoder from
  the MS-XCA spec (deferred; not committed).
- `xpress-huffman` (decompressor-only) as a dev-dependency for round-trip
  fixtures.
- New Windows-cfg feature requirements in fs-core: `FSCTL_SET_COMPRESSION`,
  `FSCTL_GET_REPARSE_POINT`, `FSCTL_SET_REPARSE_POINT`, and the WOF GUID
  constants — verified against windows-sys 0.61 feature sets and pinned
  with const-asserts like the existing FSCTL layer.

## 7. Testing

- Unit (Linux-runnable): algo parsing; routing table; chunk-table
  serialization (byte-math with const-asserts); skip-kind mapping.
- Linux integration: ntfs3 loop-image harness (the one from this design
  session: `truncate` + `mkfs.ntfs` + `losetup` + `mount -t ntfs3`) gated
  on root/mount availability, same shape as the btrfs appliance gates;
  content/size invariants; kill-mid-swap consistency; probe-rejection on
  a non-compressing volume (simulate by asserting the probe math).
- Windows cross-compile gate: `cargo check --target x86_64-pc-windows-gnu
  --workspace` on every change (the existing CI convention).
- Windows live checklist (VM, mirroring fsparse's): LZNT1 attribute and
  allocated-size drop; WOF file accepted by `compact.exe /q`, read by
  Explorer, contents hash-identical; crash-injection before/after the
  reparse flip; second-run no-op; ReFS/exFAT loud skips.
- Round-trip fixtures: Windows WOF files (produced by compact.exe in the
  VM) decompressed by the ntfs3 kernel reader and by `xpress-huffman`;
  Linux-produced WOF (if/when Phase 2+ enables it) read back by compact.

## 8. Out of scope (v1 of this spec)

- WOF creation from Linux (probe-first follow-up spec; that is where
  ms-compress and the manual chunk-table/reparse construction from §2
  fact 6 apply — Windows never needs them).
- Algorithm conversion (LZNT1→WOF or between WOF chunk sizes) on second
  runs: same rule as v1 — skip `already-compressed`.
- WOFTT (Windows Overlay Filter Tiering) and Projected FS.
- macOS NTFS drivers.
