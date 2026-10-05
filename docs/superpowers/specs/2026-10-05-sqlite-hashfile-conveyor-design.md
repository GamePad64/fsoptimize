# fsdedup — SQLite hashfile and conveyor pipeline (design)

Date: 2026-10-05
Status: approved in discussion, pending implementation plan
Supersedes (partially): `2026-08-10-fsdedup-design.md` — the anchor algorithm,
capability probing, safety model, and staged design carry over unchanged; the
orchestration, index storage, and syscall layer described here replace theirs.

## 1. Context and goal

fsdedup today is a one-shot tool: the anchor index lives entirely in RAM
(`MemoryIndex`, a sharded `DashMap`), costs roughly 450 MiB per TiB of scanned
data at the default `--anchor-rate 32`, is unbounded (KNOWN-ISSUES.md,
"Deliberate limitations"), and every run re-reads and re-hashes everything.
Syscalls go through raw `libc`.

The goal is the workflow demonstrated by [oans](https://github.com/martinus/oans)
(Mark Fasheh's duperemove fork), re-expressed in Rust on the crates fsdedup
already uses — clap, rayon, xxh3 — plus:

1. **A persistent SQLite hashfile.** Anchors, per-file identity, and run
   parameters survive between runs. A re-run on a mostly-stable tree skips
   unchanged files entirely: it stats and compares, and hashes only what
   changed.
2. **Bounded memory.** The index is DB-backed: anchor lookups during a run go
   to SQLite (with a small pending-write window in RAM), so RAM does not grow
   with the volume of scanned data. This retires the unbounded-index
   limitation; no `--max-index` knob is needed because there is nothing left
   to cap.
3. **A conveyor pipeline.** One walk thread feeds x hashing threads; hashing
   feeds y dedup threads. The stages run concurrently (fused) but each can
   also run alone (`--scan-only`, `--dedupe-only`), like duperemove/oans.
4. **rustix instead of libc** for open/fstat/pread and the FIEMAP and
   `FIDEDUPERANGE` ioctls.

Success criteria:

- A second run with `--hashfile` on an unchanged tree hashes zero bytes and
  costs one `open`+`fstat`+`SELECT` per file.
- Ctrl+C mid-hash resumes on the next run; a crash mid-file re-hashes exactly
  that file.
- RAM is bounded by fixed-size buffers and channel capacities, not by data or
  file-count volume.
- Without `--hashfile`, behavior is unchanged from today (one-shot over a
  temporary database removed at exit).
- After the rustix migration, libc is gone from `Cargo.toml` and all existing
  tests pass unmodified.

### 1.1 Target filesystems and platform

The target platform is Linux. Target filesystems: **btrfs, bcachefs, XFS,
ZFS**.

fsdedup keeps no filesystem allowlist. Capability is decided per device by
the existing empirical probe: it attempts a real `FIDEDUPERANGE` on a real
file and lets the kernel answer. Consequences per target:

- **btrfs** — verified by hand, including compressed extents and idempotency
  (KNOWN-ISSUES.md, "Verification status").
- **XFS, bcachefs** — expected to work through the same probe; not yet tested
  on live filesystems.
- **ZFS** — OpenZFS merged `FIDEDUPERANGE` via block cloning into master on
  2026-08-20 (commit `afb4010`, closing issues #11065 and #18745). No
  released version ships it yet — the current 2.4.x line answers
  `EOPNOTSUPP` — so the probe classifies today's released ZFS as unsupported
  and skips it cleanly. On a post-merge OpenZFS the same probe enables fsdedup
  with no code change: upstream compares ranges byte-for-byte before cloning,
  reports already-shared ranges as fully deduped, maps `EBADE` to the
  "differs" status fsdedup already classifies, leaves mtime/ctime untouched
  (so incremental re-runs keep working), and requires the `block_cloning`
  pool feature (OpenZFS 2.2+). The userspace-compare + `FICLONERANGE`
  fallback that [zfs-dedup](https://github.com/Mic92/zfs-dedup) offers for
  today's released ZFS is deliberately not adopted here (§12): it races a
  userspace comparison against a separate cloning write — fsdedup's safety
  model is that the *kernel* verifies every byte it shares — and the clone
  bumps mtime, which would defeat this design's change detection.

**macOS/APFS is an explicit non-goal.** APFS exposes no public API for
atomic range deduplication: `clonefile()` clones only at copy time, and the
dedupe path inside XNU is private SPI. Should that ever change, the
`FsBackend` trait is the seam a macOS backend would live behind; nothing in
this design precludes it.

## 2. Decisions and rationale

### 2.1 Evolve fsdedup, keep the anchor algorithm

fsdedup already has the right stack (clap, rayon, xxh3) and an `Index` trait
that exists precisely to let the storage backend change. oans itself hashes
fixed blocks, like fsdedup; its distinguishing feature is the hashfile, not
the hashing. The anchor algorithm stays because it finds sub-extent,
fragmentation-independent duplicates at a comparable index cost; its known
cost (probabilistic detection of short matches) is documented and unchanged.

### 2.2 DB-backed lookups, not a RAM index with persistence

Reloading the full index into RAM at startup would preserve the OOM hazard
KNOWN-ISSUES.md already names. The cost of going to the database per anchor is
~1–3 µs per primary-key SELECT, on the order of 10–25 s per TiB — noise
against the hours it takes to read a TiB from any real disk. Contingency if
lock contention ever shows in profiles: shard readers by hash prefix across
several connections. Not built until measured.

### 2.3 The conveyor, not inline dedup

`pipeline.rs` states in its opening comment that it concentrates orchestration
so that a move to an actor conveyor rewrites only that file. This design takes
that offer. Beyond enabling the split modes, decoupling lets hashing of file
N+1 overlap dedup of file N's regions instead of both competing inside one
task, and removes the upfront candidate list from RAM entirely.

### 2.4 mtime + size, deliberately without ctime

Change detection compares `(dev, ino)` identity plus `size` and `mtime_ns`.
ctime would additionally catch content tampering that preserves mtime, but our
own `FIDEDUPERANGE` updates the destination's ctime — a recorded ctime would
go stale after every successful dedup and turn every warm run into a cold one.
mtime+size is exactly what oans/duperemove accept. A renamed file whose stat
signature still matches keeps a stale path in the database; this degrades
safely because every source open re-verifies `file_id` and reports
`SkipReason::Changed` on mismatch (existing behavior).

### 2.5 rustix, not nix

Both crates wrap the same syscalls, and neither types FIEMAP or
`FIDEDUPERANGE`, so those structs stay hand-written either way. rustix wins on
the basics: actively maintained, used by the Rust standard library itself,
typed `OFlags`/`Mode`/`Errno` instead of raw ints. `libc` leaves
`Cargo.toml` entirely; errno comparisons in `report.rs` and `stage/dedup.rs`
switch to `rustix::io::Errno`.

## 3. Architecture

```
walk (1 thread, always)
 |  walkdir stream; per file: stat + incremental check against
 |  `files`; skip (warm) or enqueue FileWork; tag last_seen_run;
 |  at end of walk: purge files not seen this run
 v  to-hash channel (bounded)
hashing (x threads, rayon)
 |  extents, read, xxh3 per block, anchor filter (unchanged)
 |  anchors + EnsureFile + FileDone  -->  index-writer channel (bounded)
 |  anchor hit: Pair{src_loc, dst_loc}
 v  pair channel (bounded)                    v  writer channel (bounded)
dedup (y threads)                        index-writer (1 thread)
 |  extend_match -> plan ->              owns its SQLite connection;
 |  already_shared -> execute;           batches INSERT OR IGNORE and
 |  shared PlannedRanges;                file upserts; commits ~1s cadence,
 |  per-device Capabilities cache        anchors strictly before their FileDone
```

- **Modes.** Fused: x, y > 0 — hashing of the next file overlaps dedup of the
  previous one's regions. `--scan-only`: y = 0, pairs are dropped, everything
  is committed to the hashfile. `--dedupe-only`: x = 0, pairs are produced
  instead by a SQL matcher — `SELECT hash FROM anchors GROUP BY hash HAVING
  count > 1`, keyset-paginated through a cursor — and fed into the same pair
  channel, so both dedup modes share one consumer.
- **Backpressure.** Every channel is bounded. Walk blocks when hashing is
  slower than the directory stream; hashing blocks when dedup or the writer
  lags. RAM stays bounded at any relative speed of the stages.
- **What changes and what does not.** `stage::hash` and `stage::dedup`
  algorithms are untouched. `stage::matcher::extend_match` is untouched; the
  SQL pair producer is an additional function beside it. `stage::walk` turns
  from list-builder into a streaming producer. `pipeline.rs` is rewritten,
  which its own comment anticipated.
- **Per-device behavior** remains via a `Capabilities` cache keyed by device
  (the probe is unchanged); the index itself is one database — `dev` lives in
  the `files` table, and dedup was already impossible across devices.
- **Ownership and races.** First-wins on a hash is resolved by the pending
  window's entry API within the window; only the winner queues the *owner*
  anchor claim, and every other caller receives the owner's location —
  losers that found a committed owner also record their own occurrence row
  (§4 amendment) so `--dedupe-only` can see them. Committed state therefore
  stores every occurrence; the owner is the lowest-rowid occurrence, so from
  every reader's viewpoint there is exactly one committed owner per hash. A
  residual cross-window race (a hash committed between a reader's window
  miss and its DB miss) can produce two transient owners — the same race
  class the codebase already documents and bounds with
  `dedup_race_with_multiple_jobs_stays_bounded`; the kernel validates every
  byte before sharing, so the worst case is redundant work.

## 4. Data model

```sql
CREATE TABLE meta(
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
-- block_size; anchor_rate; min_match; run fingerprint
-- (roots + excludes); run epoch counter. Run data only — schema versions
-- live in the SQLite user_version counter, not here.

CREATE TABLE files(
  id            INTEGER PRIMARY KEY,   -- rowid: narrow foreign key
  dev           INTEGER NOT NULL,
  ino           INTEGER NOT NULL,
  path          TEXT NOT NULL,
  size          INTEGER NOT NULL,
  mtime_ns      INTEGER NOT NULL,
  status        INTEGER NOT NULL DEFAULT 0,  -- 0 = hashing, 1 = done
  last_seen_run INTEGER NOT NULL,
  UNIQUE(dev, ino)
);

CREATE TABLE anchors(
  hash    INTEGER NOT NULL,            -- xxh3 u64 reinterpreted as i64
  file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  offset  INTEGER NOT NULL,
  PRIMARY KEY (hash, file_id, offset)
);

CREATE INDEX anchors_by_file ON anchors(file_id);  -- purge and delete-by-file
```

Amendment (2026-10-05, Task 8 ruling): anchors is an **occurrence registry** —
one row per (hash, file, offset), not one row per hash. The original
owners-only schema (`hash` as the sole primary key) made `--dedupe-only`
impossible: the database never learned about files whose anchor hit an
existing owner, so the SQL matcher's GROUP BY was empty by construction.
The **owner** of a hash is the lowest-rowid occurrence (first commit; the
single-threaded FIFO writer makes insertion order deterministic; ownership
may shift between runs when a file is re-hashed, which is acceptable — the
owner is just "a file with this content"). Fused and `--scan-only` runs
record every occurrence, which grows the hashfile in proportion to
duplicated anchored content: the figure below covers unique content;
heavily duplicated trees scale above it.

Hashfile size at defaults is on the order of 400–500 MB per TiB of scanned
data (about 40–50 bytes per anchor row in the btree). Purged rows leave free
pages that SQLite reuses; the file does not shrink without `VACUUM`, which is
documented behavior, not something v1 manages.

## 5. Incremental and resume semantics

The walk owns the skip decision. It stats every file anyway (for `FileWork`
and the `last_seen_run` tag), so it also consults the database per file:

1. No `files` row → new file → enqueue for hashing.
2. Row present, `status = done`, `size` and `mtime_ns` equal → warm skip: the
   file is counted as scanned, its anchors stay untouched, nothing is
   enqueued.
3. Otherwise (changed, or `status = 0` from an interrupted run) → purge this
   file's anchors and enqueue for a full re-hash.

The hashing worker never sees warm files. Before hashing it re-opens the file
and verifies `file_id` against the walk-time `FileId` (the existing guard
against a file renamed or replaced between walk and open) and re-reads the
fresh size, exactly as `process_file` does today.

Writer messages are strictly ordered per file through the single writer
channel: `EnsureFile{...}` (upsert identity, status 0) → its anchors →
`FileDone(file_id)` (status 1). One commit covers each batch, so `status =
done` is never visible without that file's anchors. A crash mid-file leaves
`status = 0`; rule 4 re-hashes the file, and `INSERT OR IGNORE` makes any
overlap with already-committed anchors harmless. Commits happen about once a
second or when a batch fills, whichever comes first.

Deletions are handled at the end of the walk: files whose `last_seen_run` is
older than the current run epoch are deleted (cascading their anchors). The
epoch is a counter in `meta`, bumped at the start of each run. This purge is
safe at any point after the walk completes — every file still being hashed was
seen by this run's walk — and only then: a walk stopped early must **not**
purge, because the rows of unvisited files are exactly what keeps the next
run warm. (Scans over a different root set are refused earlier by the run
fingerprint, so a completed walk always covers the hashfile's full scope.)

## 6. CLI surface

```
fsdedup scan [OPTIONS] [PATHS]...

  --hashfile FILE    path to the SQLite index. Without it, a temporary
                     database is created and deleted at exit: one-shot
                     behavior identical to today, and no incremental state.
  --scan-only        walk + hash only; dedup stage does not start.
  --dedupe-only      dedup only; pairs come from the SQL matcher. Requires
                     --hashfile; PATHS are ignored (file inventory comes
                     from the database).
  --dedup-jobs N     dedup threads (y). Default: number of CPUs.
```

`-j/--jobs` becomes the hashing width (x); other flags (`--dry-run`,
`--block-size`, `--anchor-rate`, `--min-match`, `--exclude`,
`--one-file-system`, `--strict`, `-v`, `--no-progress`) and the exit codes
(0 / 1 / 2 / 130) are unchanged. There is still exactly one subcommand.

A hashfile remembers its parameters. Re-running with different `block_size`,
`anchor_rate`, `min_match`, or a different roots/excludes fingerprint is a
fatal error whose message names the mismatch and says to delete the hashfile
to rebuild. There is no `--rebuild` in v1.

## 7. rustix migration

- `fs/linux.rs`: `open`, `fstat`, `pread` move to typed `rustix::fs` calls;
  capability probing keeps its shape.
- `fs/ffi.rs`: FIEMAP and `FIDEDUPERANGE` structures remain hand-defined per
  the Linux UAPI headers; the ioctl invocations go through rustix's ioctl
  macros.
- `report.rs`, `stage/dedup.rs`: `raw_os_error()` comparisons against
  `libc::E*` become `rustix::io::Errno` comparisons.
- `libc` is removed from `Cargo.toml`.

The migration is behavior-preserving: existing unit and integration tests must
pass without modification, and the live btrfs smoke test from README (two
independent identical 8 MiB files converge, gain the shared flag, checksums
unchanged, second run is a no-op) is repeated by hand afterward.

## 8. Error handling

- SQLite failures (open, schema mismatch on a foreign or corrupt hashfile,
  writer errors) are fatal: exit 1 with a message that names the hashfile.
  Index corruption is not a skippable condition.
- File-level failures during walk/hash/dedup keep today's shape: warn, count
  a skip with its `SkipReason`, honor `--strict` with exit 2.
- Parameter mismatch against `meta` is fatal with the mismatching keys named.
- A disconnected writer channel is fatal.

## 9. Memory bounds

What allocates, and against what it is bounded:

| Structure | Bounded by |
|---|---|
| Pending anchor window (`DashMap`) | writer-channel backpressure (order of 10⁴–10⁵ entries, a few MB) |
| Per-hash-worker read buffer + extent map | one file's size / fragmentation |
| PlannedRanges | matched volume within the run (unchanged from today) |
| Channel capacities | fixed constants |
| Walk | streaming — no per-file list exists anymore |
| SQL matcher cursor | keyset-paginated chunk |
| SQLite page cache | capped per connection (writer ~64 MB, readers small) |

Nothing in the run scales with total data volume or total file count.

## 10. Testing

- **Preserved.** `MemoryIndex` and `FakeBackend` stay the substrate for stage
  unit tests. Pipeline tests are reworked for the conveyor: the walk input is
  an iterator a test can supply directly, the way today's tests supply a
  hand-built candidate list.
- **New units.** `SqliteIndex`: first-wins under concurrency; pending-window
  visibility (a hit on an uncommitted anchor); purge cascade; resume (kill
  between anchor commit and `FileDone` → re-hash is idempotent); parameter
  mismatch. SQL matcher: pair derivation, keyset pagination. Incremental
  check: skip on equal stat, re-hash on change, re-hash on `status = 0`.
  Conveyor: fused and phased modes produce the same `bytes_saved` on one
  fixture; stop-flag on full channels terminates without deadlock.
- **Integration** (`tests/cli.rs`): runs in temporary directories with a
  hashfile inside; second
  run hashes nothing; mismatched parameters fail with a named key;
  `--scan-only` followed by `--dedupe-only` as two invocations equals one
  fused run.
- **Per KNOWN-ISSUES.md's testing note:** every positive test is run once
  with the feature disabled and must fail; every absence test runs once
  against a fixture constructed to trigger the case and must fail. A test
  never observed to fail has not demonstrated that it can.

## 11. Dependencies

- Add `rusqlite` with the `bundled` feature: self-contained build, pinned
  SQLite version, WAL available, no system `libsqlite3-dev` requirement.
- Add `rustix` (`fs`, `ioctl` features).
- Remove `libc`.
- Keep `dashmap` (pending window), `walkdir`, `tempfile` (one-shot temporary
  hashfile), everything else as is.

### 11.1 Workspace layout

This repository becomes the root of a small cargo workspace that the planned
sibling tools will join (`fscompress`, `fssparse`, and the orchestrating
`fsoptimize`, each to be specced separately; planned order: this project, then
compress, sparse, optimize). During this project:

- The root `Cargo.toml` becomes a workspace manifest with members `fs-core`
  and `fsdedup`.
- A new `fs-core` crate receives the filesystem layer: the `fs/` backend
  trait with its linux, fake, and probe implementations after the rustix
  port (§7), plus the streaming walk. `fsdedup` keeps hashing, matching,
  dedup, the index, the pipeline, and the CLI.
- The hashfile is **one database file shared by the sibling tools**, with
  layered ownership: `fs-core` owns the `files` table (identity and stat,
  no per-tool state) and the `meta` table under namespaced keys
  (`dedup.*`, `sparse.*`, ...); each tool owns its private tables —
  `anchors` stays fsdedup-private, fssparse adds its own seen-state.
  Schema evolution is one canonical, append-only migration list in `fs-core`
  applied through rusqlite_migration's `user_version` counter — all tools
  ship from this repository in lockstep, so a single version line is the
  honest model, and a newer-hashfile refusal falls out automatically. Tools
  run serially per tree (WAL plus a busy timeout), and file-row purges
  respect the union of tools' seen-epochs so one tool cannot drop rows
  another still needs.
- The split is structure, not semantics: the `fsdedup` binary, its CLI, and
  its tests behave exactly as before the move.

## 12. Explicit non-goals (v1)

`stats`/`history` subcommands; `--json` progress output; btrfs
snapshot hash-copying; a systemd unit; content-defined chunking (byte-shifted
duplicates stay undetectable); dedup across devices; macOS/APFS support (no
public dedup API, §1.1); a userspace-compare + `FICLONERANGE` fallback for
pre-`FIDEDUPERANGE` ZFS — it violates the kernel-verifies-every-byte safety
model with a TOCTOU window and bumps mtime, defeating change detection
(precedent: zfs-dedup's `--force` flag, §1.1); `--rebuild`; a daemon or
scheduler around the split modes; hashfile `VACUUM` tooling.

## 13. Documentation updates

- README: a hashfile section (what persists, warm-run behavior, the
  size-per-TiB figure), the new flags, the two split modes, and the target
  list expanded with ZFS under the probe caveat of §1.1.
- KNOWN-ISSUES.md: retire "The index is unbounded" and "No index bound, no
  `--max-index`"; everything else stands, including the capability-probe and
  geometry-debt items, which this design does not touch.

## 14. Files touched

| File | Change |
|---|---|
| `src/index/sqlite.rs` | new: `SqliteIndex`, pending window, writer thread, SQL matcher |
| `src/index/mod.rs` | re-exports |
| `src/pipeline.rs` | rewritten as the conveyor (per its own design intent) |
| `src/stage/walk.rs` | streaming producer instead of list builder |
| `src/stage/matcher.rs` | unchanged `extend_match`; SQL pair producer lives beside it |
| `src/stage/hash.rs`, `src/stage/dedup.rs` | algorithms unchanged; errno types in `dedup.rs` |
| `src/config.rs`, `src/main.rs` | new flags, modes, hashfile wiring |
| `src/types.rs` | `FileWork`, `Pair`, run epoch |
| `src/fs/ffi.rs`, `src/fs/linux.rs` | rustix port |
| `fs-core/` | new crate: the `fs/` backend layer (rustix port) and walk move here (§11.1) |
| `src/report.rs` | errno classification via rustix |
| `Cargo.toml` | + `rusqlite` (bundled), + `rustix`, − `libc` |
| `tests/cli.rs`, `tests/integration.rs` | new cases per §10 |
