# fscompress — f2fs compression backend (Linux) — design

Date: 2026-12-20
Status: design approved in discussion, pending spec review
Extends: `2026-10-05-fscompress-design.md` (v1), `2026-12-19-fscompress-windows-ntfs-design.md` (wave-2 NTFS — the routing, probe, and metric-honesty patterns established there are binding here too).

## 1. Context and goal

f2fs is the default filesystem for app data on most modern Android devices and
a growing choice on Linux (ChromeOS, embedded, enthusiasts). It has native
compression with per-file opt-in and — uniquely among the filesystems we
support — an **explicit ioctl to compress an existing file with data**
(`F2FS_IOC_COMPRESS_FILE`), plus a copy-swap-compatible write-time mode.
Algorithms with levels (lz4 3–16, zstd 1–22) map directly onto the existing
`--algo` parser.

Goal: make fscompress (and fsparse, for free through the existing Linux
punch path) work on f2fs volumes, with the family conventions: per-volume
empirical probe, loud skips, honest metrics.

Success criteria:

- `fscompress --algo lz4 /mnt/f2fs` compresses existing files on a
  `compress_mode=user` volume via `F2FS_IOC_COMPRESS_FILE`; a second run
  skips them as already-compressed.
- On a `compress_mode=fs` volume the copy-swap route compresses on write
  (flag-first on the temporary, kernel compresses at writeback/write-time);
  same skip behavior on second runs (see §5 open question).
- `--algo zstd:15` validates the level; unsupported algorithms skip loudly
  naming the remedy (mount option or `chattr`).
- FAT-like or non-compress-mounted f2fs volumes produce loud
  `compression-unsupported` skips via the probe, never silent success.
- Linux non-f2fs behavior byte-for-byte unchanged.

## 2. Facts and sources (design-time evidence)

1. **Algorithms** (kernel docs, f2fs.html): lzo, lzo-rle, lz4 (levels
   3–16), zstd (levels 1–22); mount option `compress_algorithm=<algo>[:level]`.
2. **Cluster size**: `compress_log_size` — 4 KiB × 2^n, default 16 KiB.
   Compression applies to whole clusters: a file's tail cluster and any
   sparse cluster compress to nothing; clusters that do not shrink below
   the threshold stay uncompressed. This is the f2fs analog of the NTFS
   compression unit and defines our block-aligned planning constant.
3. **Per-file opt-in**: `chattr +c` (FS_IOC_SETFLAGS ext2-style flag
   F2FS_COMPR_FL) on a file or directory (inherit), or
   `compress_extension=<ext>` mount option. Flag readable via
   FS_IOC_GETFLAGS.
4. **Two modes** (`compress_mode=`, mount-time):
   - `fs` (default): kernel compresses at writeback — **write-once only**;
     existing data is not retroactively compressed. Our copy-swap route
     (flag on the empty temporary, write content, swap) works here exactly
     as it does for ZFS/bcachefs.
   - `user`: automatic compression off; **`F2FS_IOC_COMPRESS_FILE`**
     compresses an existing file with data on demand;
     `F2FS_IOC_DECOMPRESS_FILE` reverses it. This is the direct route.
5. **Space release**: `F2FS_IOC_RELEASE_COMPRESS_BLOCKS` returns a
   compressed file's saved space to the FS; after it, **writes are blocked**
   until `F2FS_IOC_RESERVE_COMPRESS_BLOCKS` or truncate-to-zero. The route
   must NOT release blocks on files that may still be written (see §4
   decision), or must reserve afterwards — verify-at-impl.
6. **FIEMAP**: f2fs sets `FIEMAP_EXTENT_DATA_COMPRESSED`? UNVERIFIED —
   the ntfs3 lesson (ntfs3 does not set it) means this must be a live
   probe-check at implementation time, not an assumption. If f2fs sets
   the flag, `decide::plan`'s Already detection works for free; if not,
   §5 specifies the fallback (FS_IOC_GETFLAGS compressed flag as the
   already-marker, which f2fs does answer deterministically).
7. **fsparse on f2fs**: `fallocate(PUNCH_HOLE)` is supported (kernel
   docs); the existing Linux punch path works as-is, gated by the usual
   probe. No new code expected.
8. **Android context**: app data on modern devices is f2fs (see §6a for
   the per-environment breakdown). Targets: Linux hosts first-class
   (ChromeOS, embedded, enthusiasts); Android via the same Linux binary.

## 3. Routing and CLI

- `Kind::F2fs` added; Linux `detect` maps magic `0xF2F52010` (cited:
  uapi/linux/magic.h) → `Kind::F2fs`. Windows/macOS: unreachable (Other).
- `--algo`: add `lz4` with levels 3–16 to the parser (zstd 1–22 and lzo
  already exist). `lzo-rle` maps onto the existing `lzo` name (f2fs's
  lzo-rle is the same mount-option family; document the mapping in help
  text). `lznt1/xpress*/lzx` reject on f2fs with the per-algo rejection
  table (Task-2-NTFS pattern: `algo-rejected-f2fs-{name}` naming the
  remedy `remount with compress_algorithm=<algo>`).
- No `--algo` on f2fs: same philosophy as NTFS — the mount's
  `compress_algorithm` decides (fs mode), or the user route needs an
  explicit algorithm. Skip `algo-required-f2fs` with a remedy line naming
  the mount option to check. (Consistent with the NTFS no-default ruling;
  alternative: accept and use the mount's algorithm — rejected because
  the report must name what was done, and a mount-time algorithm is not
  visible per-file without extra probing.)

## 4. Routes

### 4.1 user-mode route (direct ioctl)

1. Probe (per-volume, scratch file): FS_IOC_SETFLAGS(+compr) on an empty
   scratch file, write compressible data, check allocated shrink. A
   volume without `compress_algorithm` mounted, or with compress
   disabled, refuses or does not shrink → loud
   `compression-unsupported` (the remedy names the mount options:
   `compress_algorithm=`, `compress_mode=user`).
2. Per-file: FS_IOC_GETFLAGS → F2FS_COMPR_FL set → `AlreadyCompressed`
   (this is the reliable per-file marker, independent of the §2.6
   FIEMAP question — but see §5: it does not distinguish
   "flagged-but-not-yet-compressed" in fs mode; the ioctl in user mode
   makes flag⇒compressed an invariant after our route runs).
3. Action: `F2FS_IOC_COMPRESS_FILE` on the open fd. In-place, kernel
   rewrites the cluster map. Error paths map to the family skips
   (EOPNOTSUPP → CompressionUnsupported with remedy).
4. Metric: FIEMAP/st_blocks before/after (f2fs reports real allocation in
   st_blocks — VERIFY-AT-IMPL like the ntfs3 gotcha; if st_blocks lies,
   fall back to the no-delta report path).
5. `F2FS_IOC_RELEASE_COMPRESS_BLOCKS`: NOT called by default — the write
   lock it applies is a surprise for the user. Add `--release-blocks`
   flag? NO (YAGNI, v1): document in help that released space requires
   the manual ioctl; revisit if a live use case asks.

### 4.2 fs-mode route (copy-swap, flag-first)

The existing `swap_rewrite_with(pre_flags)` hook gains an f2fs flag
setter (FS_IOC_SETFLAGS +F2FS_COMPR_FL on the empty temporary — the
ntfs3 `system.ntfs_attrib` pattern, but via the standard ext2-flags
ioctl). Write-time/writeback compression then happens inside the
kernel; swap, metadata copy, crash tests: all unchanged machinery.
Probe distinguishes fs-vs-user mode implicitly: the direct ioctl fails
with EINVAL/ENOTTY on fs-mode volumes → route falls back to copy-swap;
the probe report names which route was taken (warn line, not silent).

## 5. Open questions (verify-at-impl, same discipline as the NTFS spec)

1. Does f2fs set `FIEMAP_EXTENT_DATA_COMPRESSED` on compressed extents?
   (§2.6). If yes — `decide` gets true Already detection for free and the
   FS_IOC_GETFLAGS marker is only the route entry. If no — the GETFLAGS
   marker is the Already signal; in fs mode a flagged-but-write-once-pending
   file may still re-rewrite (the known ntfs3 second-run pattern,
   KNOWN-ISSUES.md).
2. Does st_blocks reflect compressed allocation on f2fs? (Live check
   mirrors the ntfs3 gotcha session; expected yes — f2fs is not a filter
   architecture — but verified, not assumed.)
3. `F2FS_IOC_COMPRESS_FILE` semantics on a file opened for writing by
   another process (in-use files) — expected refusal → skip; verified.
4. Cluster-size discovery for the planner: `compress_log_size` is
   mount-time; is there a query (statfs f_bsize is the block size, not
   the cluster size)? If no query exists, the planner uses 16 KiB default
   and the probe verifies the shrink at that granularity — verify-at-impl.

## 6. Dependencies and scope

- No new crate dependencies: the ioctls are local consts (cited from
  `include/uapi/linux/f2fs.h`: F2FS_IOC_COMPRESS_FILE = _IOW(F2FS_IOCTL_MAGIC, 15, ...), DECOMPRESS = 16, GETFLAGS/SETFLAGS are std).
  Const-asserts on the flag bit (F2FS_COMPR_FL = 0x00000004, cited).
- fsparse: zero new code expected (§2.7) — one live harness test added.
- Out of scope: `F2FS_IOC_RELEASE_COMPRESS_BLOCKS`/RESERVE (v1),
  compress_extension-based workflows.

## 6a. Android environments

Android is the primary f2fs platform; what the tools can do there depends
on the access level, and the probe-first design resolves it per-volume
with no code branches — this section documents expectations:

- **Private app dir** (`/data/data/<pkg>`, Termux home): the lower
  ext4/f2fs, no FUSE in between. All phases applicable to own files if
  the SELinux `untrusted_app` policy allows FS_IOC_* on own files
  (verify-at-impl on a real device; typically yes for SETFLAGS/GETFLAGS).
- **Shared storage** (`/storage/emulated`, FUSE view): `MANAGE_EXTERNAL_STORAGE`
  ("All files access") grants full path-level access and FUSE
  passthrough (Android 12+) removes the daemon from the read/write/mmap
  data path — but passthrough covers ONLY read/write/mmap. The ioctls
  our tools need (FS_IOC_SETFLAGS, F2FS_IOC_COMPRESS_FILE,
  FIDEDUPERANGE) are NOT passthrough operations: they forward to the
  FUSE daemon, which does not proxy them to the lower filesystem.
  Consequence: on shared storage the phases probe-fail and skip loudly
  — correct, honest behavior even with All files access granted.
- **Rooted devices** (Magisk su): full lower-filesystem access
  (`/data/media/0` and raw volumes) — the entire toolset applies.
- Enterprise/kiosk device-owner setups with a custom SELinux policy
  granting `media_rw` are the only unrooted path to ioctl access on
  shared storage; out of scope for us, but the tools work unchanged if
  the policy exists.
- **OpenHarmony / HarmonyOS devices** are f2fs platforms too: userdata
  formats as f2fs (make_f2fs) or ext4 (fallback), system/vendor are
  read-only EROFS with ext4 fallback (startup_init fstab_mount.c). The
  same Linux binary applies on their standard profile; EROFS partitions
  skip as `Kind::Other` (read-only by design), f2fs userdata gets the
  full backend, ext4 userdata gets fsparse only. Shared storage uses
  the same FUSE-view pattern with the same passthrough limits.

The upstream targets remain Linux hosts (f2fs is a first-class kernel
filesystem — ChromeOS, embedded, enthusiasts); Android support falls
out of the same Linux binary, not a separate port.

## 7. Testing

- Unit: algo parsing (lz4 levels), rejection table, flag-const asserts,
  probe math.
- Live harness (f2fs loop image, gated `FSCOMPRESS_F2FS_TEST_DIR`, same
  convention as the ntfs3 harness): flag+write+swap on fs-mode image,
  ioctl route on user-mode image, content/size invariants, second-run
  behavior per §5.1 truth, kill-mid-swap consistency (existing crash
  tests cover the mechanism).
- Gates: the three standard target checks + full suite.
