# macOS wave 2 — fsdedup whole-file clonefile + fscompress decmpfs — design

Date: 2026-12-20
Status: design approved in discussion, pending spec review
Extends: `2026-08-10-fsdedup-design.md`, `2026-10-05-fscompress-design.md`,
`2026-10-06-os-port-design.md` (wave-2 promises), and the patterns
established by the NTFS and f2fs wave-2 specs (probe-first routing,
per-volume decisions, loud skips, honest metrics, const-citation
discipline).

## 1. Context and goal

macOS wave 1 shipped fsparse (`fcntl(F_PUNCHHOLE)`,
`lseek(SEEK_DATA/SEEK_HOLE)` with whole-file fallback). Wave 2 completes
the platform: fsdedup via APFS `clonefile` (whole-file granularity —
APFS has no range-level cloning), and fscompress via Apple's native
per-file compression (decmpfs).

Live-verified on the target machine (2026-12-20, macOS 27.2 arm64,
APFS, Rust 1.99 installed natively — probes below):

1. `clonefile` works from userspace; a clone shares storage (CoW
   confirmed: writing to the clone leaves the original byte-identical,
   SHA-256 checked against a reference).
2. `com.apple.decmpfs` xattrs are settable and readable from unprivileged
   userspace — the afsctool-style write path is real.
3. Rust targets compile natively; no emulator needed for tests.

Success criteria:

- fsdedup on macOS: identical whole files in a tree share storage via
  `F_CLONEFILE`; the report counts shared bytes; a second run is
  byte-safe; content survives (hash-checked); hard-link semantics and
  cross-volume constraints respected.
- fscompress on macOS: an eligible file compressed via decmpfs reads
  back byte-identical; `ls -lO` shows the `compressed` flag; allocated
  size drops; a second run skips as already-compressed; files below the
  size floor skip with a named reason.
- Every unsupported case (non-APFS volume, in-use files, xattr
  refusal) is a loud named skip — never a silent no-op.

## 2. Live-verified facts (2026-12-20 probes, binding)

1. `clonefile` (`cp -c` over the same API) succeeds on APFS; the clone
   shares extents with the source at creation (CoW-protected; divergence
   copies-on-write).
2. decmpfs xattr writes succeed unprivileged: `setxattr(path,
   "com.apple.decmpfs", ...)` and the matching resource-fork write are
   permitted on files the user owns.
3. The original file used for probes hashed exactly to the reference
   (`A`×1 MiB → `4e29ad18...`), confirming probe hygiene (no hidden
   transformation).

## 3. fsdedup — whole-file clonefile mode

### 3.1 Model

macOS APFS clones whole files only. The fsdedup pipeline stays intact
(scan → hash → decide → act) but the ACT layer on macOS compares
**whole-file hashes** (not block hashes with anchors) and, for each
byte-identical group, keeps the group representative and replaces every
other member with a `F_CLONEFILE` clone of it. The existing block
pipeline (anchors, candidates, extend_match) is Linux/ReFS-only and is
NOT compiled for macOS (`Kind` dispatch: macOS answers a macOS-specific
backend; no shared code beyond walk/hashing).

- Hashing: one hash per file, computed in bounded chunks (the conveyor's
  per-block anchors table stays unused on macOS). Decide groups by
  (size, hash); representative = the first file in the group by stable
  path ordering.
- Clone act with the minimal crash window: create a temp path (clone of
  the representative), restore the MEMBER's metadata onto the clone
  (fchown/fchmod/futimens from the member's pre-unlink stat), rename
  over the member path. Crash safety: a crash leaves a
  `.fsdedup-tmp-*` file (existing sweep convention) or the intact
  original — never a corrupted file.
- Byte-count reporting: for each deduplicated member, the file's size
  counts as freed. `deduped` counts FILES on macOS (the report line for
  macOS says "files deduplicated (whole-file clones)" — no implication
  of range granularity).
- Second-run semantics: APFS exposes no "these files share extents"
  query, so a re-run re-performs the cloning. This is byte-safe (the
  content is identical by construction), but the re-run's `freed` count
  over-counts (both files' `st_blocks` read as if full). Documented in
  KNOWN-ISSUES.md as the macOS clonefile re-run caveat.

### 3.2 Constraints and skips

- **Same volume only** — clonefile fails EXDEV cross-volume; candidates
  grouped by (dev, FileId); cross-volume members skip with a named
  reason.
- **Hard links**: the walk collapses hard-link groups (FileId); a
  hard-linked group is already maximally shared — skip as `unchanged`.
- **In-use / protected files**: clonefile of an open-for-write file is
  refused → skip with reason.
- **Volume probe**: `F_CLONEFILE` on a scratch pair at startup; failure
  → the run refuses ("volume does not support file cloning"), like the
  ReFS probe.

### 3.3 fsdedup routing

`fsdedup/src/macos.rs` (WholeFileBackend) selected when
`cfg(target_os = "macos")`; the Linux block backend stays cfg(linux).
The CLI gains no new flags in v1 (whole-file mode is the only macOS
mode).

## 4. fscompress — decmpfs route

### 4.1 The decmpfs format (reverse-engineered, undocumented by Apple)

Binding references: the afsctool project and community
reverse-engineering notes; the constants below are stable across
macOS 10.9→27.x in community experience, but Apple documents nothing —
the ENTIRE decmpfs route is marked unsupported-by-Apple in
KNOWN-ISSUES.md and the module docs must say "format
reverse-engineered; Apple may break it in any release".

- Xattr `com.apple.decmpfs`: 8-byte header — compression type (u32 LE)
  + uncompressed size (u32 LE) — followed by either the inline
  compressed payload (uncompressed size < ~3800 B) or the
  resource-fork marker (`CMP_MODE_RESOURCE_FORK`).
- Resource fork `com.apple.ResourceFork`: signature `CFRZ` + count +
  chunk table + independently compressed chunks (≤ 64 KiB uncompressed
  each).
- Compression types: CMP_CT_ZLIB (1), CMP_CT_LZ4 (3), CMP_CT_LZMA (4),
  CMP_CT_LZVN (6), CMP_CT_LZFSE (7). v1 implements **lzfse and zlib
  via the system libcompression** (public API:
  `compression_encode_buffer` / `compression_decode_buffer`,
  `#[link(name = "compression")]`) — no new crates. Others out of
  scope.
- The compressed flag (`ls -lO` `compressed`, `st_flags &
  UF_COMPRESSED`): set by the kernel when it encounters a valid
  decmpfs xattr on reopen — VERIFY-AT-IMPL whether an explicit
  setattrlist is needed.
- Size floor: files < 3800 B store inline in the xattr; v1 SKIPS files
  < 60 KiB (`too-small` named skip — fork overhead vs. savings;
  verify-at-impl against the live machine).

### 4.2 Route (fscompress macOS backend)

1. Probe: scratch file, write decmpfs (zlib) by the route below, read
   back, compare hash, check `st_blocks` dropped. Failure → loud
   `compression-unsupported`.
2. Already-compressed check: `st_flags & UF_COMPRESSED` (std
   `MetadataExt::stat_flags()` on macOS — VERIFY-AT-IMPL availability;
   else getattrlist wrapper) → `AlreadyCompressed`. Algorithm
   conversion out of scope (family rule).
3. Action (all-or-nothing with cleanup):
   a. Read the file; `--algo lzfse` or `--algo zlib` (macOS-only algos;
      zlib is the same algorithm Linux btrfs names — no level).
   b. Compress in ≤ 64 KiB chunks; build the decmpfs xattr + resource
      fork payload on a TEMPORARY file; verify by full read-back hash;
      rename over the original.
   c. Metric: `st_blocks` before/after (APFS st_blocks honesty:
      VERIFY-AT-IMPL once).
   d. `delta_known: true` (APFS is not a view filter — the NTFS lesson
      does not apply).
4. Skips: `too-small` (< 60 KiB), already-compressed,
   `compression-grew` (temp deleted, sizes in the warn, separate report
   count), in-use/xattr-refused (io-error class with warn).

### 4.3 CLI

- fscompress `--algo` gains `lzfse` and `zlib` on macOS (zlib name
  shared with btrfs's zlib — same algorithm, no level). Rejection:
  `algo-rejected-macos-{n}` with remedy `--algo lzfse|zlib`.
- `algo-required-macos` skip when no `--algo` on APFS (no-default
  ruling).
- fsdedup: no new flags.

## 5. Open questions (verify-at-impl, on franklin)

1. Does the compressed flag appear without explicit setattrlist after
   writing decmpfs xattr+fork? (afsctool lore says yes on reopen.)
2. std `MetadataExt::stat_flags()` availability on macOS std — else
   getattrlist wrapper.
3. st_blocks honesty for decmpfs files (expected honest — verified).
4. clonefile metadata restoration fidelity (one live cycle of
   fchown/fchmod/futimens).
5. Resource fork xattr limits: the fork lives in the resource-fork FILE
   (not capped like named xattrs) — verify with a compressed file whose
   fork exceeds 8 MiB.

## 6. Dependencies and scope

- No new crates: clonefile via libc fcntl const (macOS cfg);
  libcompression via `#[link(name = "compression")]` extern decls.
- decmpfs format tables: local consts with citation comments
  ("afsctool + community reverse-engineering; undocumented by Apple").
- Out of scope: lzma/lzvn compression types, inline-xattr files
  (< 3800 B — skipped), HFS+, a recursive afsctool-style CLI (our walk
  covers trees).

## 7. Testing

- Unit (Linux-runnable): decmpfs header/chunk-table serialization with
  const-asserts; CLI rejection table; whole-file group-partition logic;
  skip-kind mapping.
- macOS-native integration tests (franklin via SSH): clonefile group
  dedup with hash verification; decmpfs compress/decompress round-trip
  byte-identity; second-run behavior (§3.2); too-small skip;
  compression-grew skip.
- Gates: three-target checks per task; full Linux suite (env-gated);
  macOS suite on franklin natively (`cargo test` over SSH, APFS cwd).
- KNOWN-ISSUES.md: decmpfs undocumented-by-Apple entry; macOS clonefile
  re-run freed-bytes caveat.
