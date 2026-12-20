# Known issues and limitations

This document is the standing record of what is known to be imperfect in
`fsdedup`, and why. It is not a changelog: entries stay here until the
underlying behaviour changes, not until someone reads them. It complements
`README.md` (user-facing behaviour and flags) and
`docs/superpowers/specs/2026-08-10-fsdedup-design.md` (design rationale) —
read those first; this document does not repeat what they already say.

## Deliberate limitations

These are working as designed. Changing them is a design decision, not a bug
fix.

- **Byte-misaligned duplicates are never found.** Blocks are cut at fixed
  offsets that are multiples of `--block-size`. A duplicate region shifted by
  a non-block-aligned amount — e.g. a copy with a small header prepended —
  shares no block boundaries with the original and is not detected. The
  end-to-end test suite asserts this absence deliberately (see design spec
  §3.1). Fixing it requires content-defined chunking with a rolling hash
  (as in restic/borg); this version does not implement that. Aligned
  duplicates — file copies, snapshots, VM images, backups — are the target
  case and are found.

- **`freed` is not a `df` delta.** The report's `freed` (or `would free`
  under `--dry-run`) line counts bytes that became newly shared, tallied
  once per *destination file*, not once per unit of physical space
  reclaimed. If several destination files already shared an extent with
  each other before the run, deduplicating one further source against all
  of them credits `freed` once per destination — over-stating physical
  savings by exactly that multiplicity. README gives the concrete
  three-already-shared-plus-one-independent example (24 MiB reported vs.
  8 MiB actually reclaimed). To get physical space accounting, compare
  filesystem usage (e.g. `btrfs filesystem df`) before and after, not
  `freed` itself.

## Known issues

Ordered roughly by severity, as triaged in the final whole-branch review.

- **Capability probing is per scan root, not per device, while
  `--one-file-system` is off by default.** A scan that spans multiple
  mounts under one root uses the root filesystem's block size and dedup
  capability for files living on *other* mounted filesystems too. The
  per-device index (introduced to bound this) limits the actual damage to
  rejected ioctls being counted as skips rather than silent data loss —
  the kernel still validates every `FIDEDUPERANGE` call before sharing
  anything — but the tool will still walk and hash every byte of a
  dedup-incapable filesystem before any of those ioctls fail. On a large,
  unrelated mount under the scan root this is pure wasted work.

- **`freed` over-reports on sparse files.** The kernel's `bytes_deduped`
  return value covers the full logical range passed to `FIDEDUPERANGE`,
  including holes that remain unshared (a hole has nothing to share).
  fsdedup currently takes that value at face value. Measured: a 10 MiB pair
  where the destination had an 8 MiB hole reported 10 MiB freed, while only
  2 MiB actually became shared.

- **`stage::hash::anchors` has no cancellation check.** The dedup loop and
  the match-extension loop both check the stop flag between iterations, so
  Ctrl-C is responsive during those phases. Hashing a single very large file
  is not chunked with a cancellation check in between, so it remains an
  uninterruptible stretch — a second Ctrl-C during hashing of one huge file
  will not abort it early.

- **A `SIGINT`/`SIGTERM` that arrives before the signal handlers are
  installed kills the process outright.** The handlers go up only after the
  hashfile is opened, the run parameters checked and the capability probe
  finished; a signal inside that window takes the default disposition —
  immediate death, no report, no `interrupted` message on stderr. Safe by
  construction (nothing has been deduplicated yet; a hashfile left by an
  earlier run is untouched), but it is a second window beside the mid-hash
  one above. Observed in practice with a signal fired under a second after
  start, while writeback from the freshly created scan tree was still
  draining.

- **An I/O error out of `dedup::execute` leaves its region unmarked.** When
  `execute` returns an error partway through a region, `PlannedRanges` is
  not updated to cover any of it (the comment above the call site was
  corrected to state this rather than promise otherwise). Any remaining
  anchors that fall inside that region then repeat the full match extension
  and issue the same failing ioctl again — the quadratic-work shape that
  was fixed on the success paths (`already_shared`, `Differs`,
  `Unsupported`) in Task 10 survives on this error path.

- **`EINVAL` is labelled an internal error, but is not unconditionally
  one.** `src/report.rs` classifies `EINVAL`/`EBADE` from `FIDEDUPERANGE` as
  `SkipReason::Internal` — i.e., "our own code sent the kernel a malformed
  request" (misaligned range, bad length). That is the common cause, but a
  concurrent truncate of the destination file between fsdedup's size check
  and the ioctl call can legitimately produce `EINVAL` too, with no bug on
  fsdedup's part. The label is a reasonable default, not a proof of a tool
  bug, when it fires under concurrent modification.

- **WOF state introspection on Windows 11 insider builds (26300).** On
  these builds every user-mode query presents the DECOMPRESSED view of a
  WOF-backed file: `GetFileAttributesW`, `FileAttributeTagInfo` (tag 0,
  even opened `OPEN_REPARSE_POINT|BACKUP_SEMANTICS`), `FindFirstStreamW`
  (only `:$DATA`, the `WofCompressedData` ADS hidden),
  `GetFileInformationByHandleEx(FileCompressionInfo)` (format NONE),
  `WofIsExternalFile` (wofutil.dll stubbed — S_OK, is_external=FALSE),
  `NtQueryInformationFile` classes 60–78, `GetCompressedFileSizeW`, and
  `FILE_STANDARD_INFO.AllocationSize` — all masked; verified with a
  standalone probe against a compact-confirmed WOF file (2026-12-19; only
  `fsutil file layout`'s raw-MFT view shows the truth). fscompress's WOF
  route therefore cannot distinguish an already-compressed file there:
  re-running `--algo xpress*|lzx` over a WOF tree is byte-safe and
  idempotent at the filesystem level (the `FSCTL_SET_EXTERNAL_BACKING`
  call is a verified no-op on WOF files), but the file may be re-reported
  as "Compressed" with an inflated allocated-before/after pair, since the
  before reading takes the decompressed view and the after reading the
  true (smaller) one. On stable Windows builds — all tested builds to
  date — the queries are honest and the equal-allocation no-op
  classification is exact.

- **Linux ntfs3 second-run idempotency.** ntfs3 does not surface the NTFS
  compressed attribute as FIEMAP extent flags: on a live-verified check
  (2026-12-19, `filefrag` against a file confirmed flagged and
  rewritten), a compressed file reports plain extents with neither
  `FIEMAP_EXTENT_ENCODED` nor `FIEMAP_EXTENT_DATA_COMPRESSED`. The
  Linux NTFS route therefore has no extent-level already-compressed
  guard — a second fscompress run over the same tree re-rewrites files
  instead of skipping them. The rewrites are byte-safe (the same
  crash-safe copy-swap as the first pass) and honestly reported with
  `delta_known=false`, so the failure mode is redundant work, never
  corruption. Follow-up direction: detect prior compression at the MFT
  level or via an xattr-based marker in the ntfs3 route.

- **The macOS decmpfs format is undocumented by Apple.** fscompress's
  macOS route writes the `com.apple.decmpfs` xattr and, above the inline
  threshold, a compressed resource fork, following the layout
  reverse-engineered by afsctool — Apple documents neither the on-disk
  representation nor the type codes (`cmpf` magic, zlib xattr 3, lzfse
  fork 12), and may change it in any release without notice. Files the
  route writes read correctly on current macOS — live-verified
  (2026-12-20, macOS 27.2): the compressed file opens, its content
  round-trips, and the kernel honors `UF_COMPRESSED` — but this is not
  a supported Apple interface, and a future macOS that revises the
  format could leave files fscompress wrote unreadable. Anyone with
  data they cannot afford to lose on an undocumented format should
  treat a decmpfs-compressed tree as needing re-verification after each
  macOS upgrade.

- **macOS clonefile dedup re-runs re-count freed bytes.** APFS exposes
  no query for "is this extent already shared", so fsdedup's macOS
  whole-file mode cannot classify a pair as already deduplicated the
  way the Linux route counts `already shared`: a second run re-hashes,
  re-groups, and re-clones the identical files (live-verified,
  2026-12-20 — byte-safe, the clones land on fresh inodes and the
  content verifies), and its `freed` total counts every target's size
  again, including bytes that were already shared before the run. The
  physical delta of a re-run is zero; the report shows it as the full
  group size. To measure actual second-run savings, compare
  `st_blocks` totals before and after yourself.

## Architectural debt worth naming

Three independently-reported minor review items turned out, in the final
review, to be one structural gap: `stage::hash::anchors`,
`stage::dedup::already_shared`, and `stage::dedup::PlannedRanges::covers`
each independently re-derive the relationship between logical file offsets,
filesystem blocks, and extent boundaries — and none of them owns that
relationship.

- `hash` drops any block that straddles an unaligned extent boundary rather
  than stitching it together.
- `already_shared` assumes physical offsets advance 1:1 with logical offsets
  inside a single extent.
- `covers` works in raw logical bytes with no block rounding at all.

Each of these is defensible in isolation, and each is covered by tests for
its own behaviour. But together there is no single place in the codebase
that answers "which whole blocks of this file are dedupable, and what is
the physical identity of each one?" — three call sites answer slightly
different versions of that question on their own terms. Extracting a small
geometry module that owns logical/block/extent arithmetic, with these three
as thin consumers, would retire all three items as a side effect rather
than patching each separately.

## Testing note

During implementation, seven tests were found — by deliberately asking "can
this test fail against the bug it's named for?" — that could not fail,
every one because the test fixture made the assertion true regardless of
what the code under test did:

- A periodic test payload generator that produced accidental duplicate
  blocks the test wasn't trying to create.
- Two files that were sparse in the same places, so a test meant to
  distinguish sparse-hole handling couldn't.
- Fake extents that all started at logical offset zero, hiding any bug in
  offset handling.
- A symlink and its target sharing an inode, so a "symlinks not followed"
  test passed even if symlinks *were* followed.
- A CLI report label that was printed unconditionally, so a test checking
  for its presence passed whether or not the underlying value was correct.

The rule that came out of this, and that should be applied to new tests
going forward: a test asserting a **positive** (this thing happens) should
be run once with the feature disabled to confirm it then fails; a test
asserting an **absence** (this thing does not happen) should be run once
against a fixture specifically constructed to trigger it, to confirm it
then fails. A test that has never been observed to fail has not yet
demonstrated that it can.

## Verification status

Verified by hand and by test on **btrfs** only, including a live smoke test
(two independent identical 8 MiB files converge to one physical extent,
gain the `shared` flag, checksums unchanged, a second run is a no-op, and
`--dry-run` leaves extents untouched) and compressed btrfs extents
(idempotency holds under compression).

XFS and bcachefs are expected to work — the capability probe is empirical
(it tries `FIDEDUPERANGE` on a real file and asks the kernel) rather than a
filesystem allowlist — but neither has been tested on either filesystem.
