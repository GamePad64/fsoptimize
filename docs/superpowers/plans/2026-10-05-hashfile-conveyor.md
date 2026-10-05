# SQLite Hashfile + Conveyor Pipeline — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn fsdedup from a one-shot tool with an unbounded in-RAM index into a set-and-forget tool with a persistent SQLite hashfile (incremental re-runs, bounded memory), a walk→hash→dedup conveyor with split modes, and a rustix-based fs layer inside a new `fs-core` workspace crate.

**Architecture:** One shared SQLite database (WAL) holds `files` (identity + stat) and per-tool tables; fsdedup owns `anchors`. A single writer thread serializes all writes (per-file message ordering makes `status=done` imply committed anchors). Anchor lookups go to the DB through a small pending window in RAM — memory is bounded by channel capacity, not data volume. The pipeline becomes a conveyor: walk (1 thread) → hashing (x rayon workers) → dedup (y workers) joined by bounded channels; `--scan-only` drops pairs, `--dedupe-only` produces pairs from a SQL GROUP BY matcher.

**Tech Stack:** Rust 2021, clap 4 (derive), rayon 1, xxhash-rust (xxh3), rusqlite (bundled) + WAL, rustix (fs/ioctl/io), dashmap, walkdir, tempfile, signal-hook, indicatif, thiserror/anyhow, tracing.

**Spec:** `docs/superpowers/specs/2026-10-05-sqlite-hashfile-conveyor-design.md` — read it first; this plan argues from it.

## Global Constraints

- All new code comments, doc comments, commit messages, and docs: **American English**. Existing Russian comments in moved files may stay during mechanical moves (Tasks 1–2); any file substantially rewritten gets English comments.
- After Task 2, `libc` must not appear in any `Cargo.toml` or `use` in the workspace.
- `rusqlite` is added with the `bundled` feature only (pinned SQLite, no system dependency). Schema evolution goes through `rusqlite_migration` against the `user_version` pragma: **one canonical migration list** in `fs-core/src/db/migrations.rs`, each step commented with its owning tool; every binary calls `to_latest()`. No per-namespace schema-version keys — `meta` holds only run data (parameters, epochs), never schema versions.
- All inter-stage channels are **bounded** (`std::sync::mpsc::sync_channel`); no stage may buffer unboundedly.
- Exit codes stay: 0 ok, 1 fatal, 2 skips under `--strict`, 130 interrupted.
- Tasks 1–2 are behavior-preserving: the full existing test suite must pass **unmodified** after each.
- Every `unsafe` stays inside `fs-core/src/fs/ffi.rs` (existing rule); DB and pipeline code is safe code.
- SQLite pragmas on every connection: `journal_mode=WAL`, `busy_timeout=5000`, `synchronous=NORMAL`, `foreign_keys=ON`; page cache capped per spec §9: writer connection `cache_size = -65536` (64 MiB), reader connections `-8192` (8 MiB).
- `FileId`, stat contract, and skip semantics are exactly as in the spec §5: identity `(dev, ino)`, change test `size` + `mtime_ns` equal, `status`: 0=hashing, 1=done.
- Per the KNOWN-ISSUES testing note: every new positive test is run once with the feature disabled (must fail); every absence test once against a fixture constructed to trigger the case (must fail). A test never seen failing has not demonstrated it can.

## Review Focus

The five inputs most likely to bite a real user, and where each is pinned by a test:

1. **Ctrl-C while hashing one huge file** — the hashing worker must check `stop` between anchors (existing behavior) and between files; a stop mid-file must not be lost behind a multi-second hashing stretch. Pinned: Task 7, `stop_set_during_hashing_stops_before_run_completes`.
2. **Corrupt or foreign file passed as `--hashfile`** — must fail with exit 1 and a message naming the file, never panic, never silently recreate. Pinned: Task 9, `corrupt_hashfile_fails_with_clear_error`.
3. **File modified while being hashed** (content changes after the walk stat) — committed anchors may be stale, but the recorded stat must make the *next* run re-hash the file; no wrong `status=done`. Pinned: Task 6, `file_stat_recorded_from_walk_time_is_rechecked`.
4. **All-warm run** (second run over an unchanged tree) — completes with zero hashing, exit 0, sane report, no division-by-zero-style progress crashes. Pinned: Task 9, `all_warm_run_reports_zero_work_and_exits_zero`.
5. **Parameter mismatch against the hashfile** (`--anchor-rate`/`--block-size`/`--min-match`/different roots) — refused before any work, message names the mismatch. Pinned: Task 9, `param_mismatch_is_refused_before_any_work`.

---

### Task 1: Workspace skeleton — `fs-core` crate

**Files:**
- Modify: `Cargo.toml` (root becomes workspace manifest)
- Create: `fs-core/Cargo.toml`, `fs-core/src/lib.rs`
- Move: `src/fs/` → `fs-core/src/fs/` (all five files), `src/stage/walk.rs` → `fs-core/src/walk.rs`
- Create: `fs-core/src/id.rs` (FileId moves here)
- Modify: `src/types.rs`, `src/lib.rs`, `src/main.rs`, `src/pipeline.rs`, `src/stage/{hash,matcher,dedup}.rs`, `src/report.rs` (import paths only)

**Interfaces:**
- Produces: `fs_core::id::FileId { dev: u64, ino: u64 }` (derives Debug, Clone, Copy, PartialEq, Eq, Hash)
- Produces: `fs_core::walk::{Candidate, WalkParams, WalkStats, build_globset, walk}` — unchanged signatures, moved
- Produces: `fs_core::fs::{...}` — the entire `fs` module tree unchanged, moved
- Produces: `fs_core::types::{FileRef, Location, Anchor, Match}` — `Location`/`Anchor`/`FileRef` stay fsdedup-side? No: `Location` and `Anchor` are used only by dedup, but `FileRef` embeds `FileId`. Decision: **`FileId` → fs-core; everything else stays in fsdedup `src/types.rs`**, which re-exports `pub use fs_core::id::FileId;`.

- [ ] **Step 1: Create the workspace and crate skeleton**

Root `Cargo.toml` gets a workspace section; `fs-core/Cargo.toml`:

```toml
[package]
name = "fs-core"
version = "0.1.0"
edition = "2021"
description = "Filesystem layer for the fsdedup tool family: backends, walk, probing"
license = "MIT"

[dependencies]
walkdir = "2"
globset = "0.4"
libc = "0.2"        # removed in Task 2
tempfile = "3"      # test-only usage today; keep until tests move prove otherwise
tracing = "0.1"
```

Root `Cargo.toml` additionally gains:

```toml
[workspace]
members = ["fs-core"]

[dependencies]
# ... existing deps, plus:
fs-core = { path = "fs-core" }
# walkdir/globset stay listed if fsdedup code still names them directly after the move; drop them here once Task 1 confirms nothing outside fs-core uses them.
```

- [ ] **Step 2: Move FileId and the fs tree**

```bash
mkdir -p fs-core/src
git mv src/fs fs-core/src/fs
git mv src/stage/walk.rs fs-core/src/walk.rs
```

Create `fs-core/src/id.rs`:

```rust
//! File identity stable across renames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}
```

Create `fs-core/src/lib.rs`:

```rust
pub mod fs;
pub mod id;
pub mod walk;
```

- [ ] **Step 3: Rewire imports**

Mechanical, compile-driven:

- In `fs-core/src/fs/**` and `fs-core/src/walk.rs`: `crate::types::FileId` → `crate::id::FileId`; `crate::fs::` → `crate::fs::` (unchanged inside fs-core).
- In fsdedup sources: `crate::fs::` → `fs_core::fs::`; `crate::stage::walk::` → `fs_core::walk::`; `crate::types::FileId` stays valid via re-export.
- `src/types.rs`: delete the `FileId` definition, add `pub use fs_core::id::FileId;`.
- `src/lib.rs`: remove `pub mod fs;` and `pub mod walk;` from the module list if present; keep `pub mod` entries for what remains.
- `src/stage/mod.rs`: drop `pub mod walk;`.

- [ ] **Step 4: Build and run the full suite**

Run: `cargo test --workspace && cargo clippy --workspace -- -D warnings`
Expected: all existing tests pass **without modification** (move is behavior-preserving), clippy clean.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "refactor: split the filesystem layer into the fs-core workspace crate"
```

---

### Task 2: rustix port; remove libc

**Files:**
- Modify: `fs-core/src/fs/ffi.rs` (ioctl invocations, statfs), `fs-core/src/fs/linux.rs` (errno classification), `src/report.rs` (`Stats::classify`), `src/stage/dedup.rs` (any errno checks), `Cargo.toml` (both)

**Interfaces:**
- Consumes: existing `ffi::fiemap_all`, `ffi::dedupe_one`, `ffi::fs_block_size` signatures — unchanged after the port.
- Produces: `fs_core::fs::ffi::errno_of(e: &io::Error) -> Option<rustix::io::Errno>` used by all errno classification sites.
- Produces: `libc` is gone from the workspace.

- [ ] **Step 1: Add rustix, write the errno helper (failing test first)**

`fs-core/Cargo.toml`: add `rustix = { version = "1", features = ["fs", "std"] }` (check docs.rs for the exact current 1.x feature set; `fs` covers open/fstat/pread/statx, ioctls are always available). Remove `libc` from both manifests at the end of this task.

`fs-core/src/fs/ffi.rs` — append:

```rust
/// Recovers the raw errno from an `io::Error` as a typed value.
pub fn errno_of(e: &io::Error) -> Option<rustix::io::Errno> {
    rustix::io::Errno::from_io_error(e)
}
```

Test (same file):

```rust
#[test]
fn errno_of_maps_os_errors_and_ignores_others() {
    use rustix::io::Errno;
    assert_eq!(errno_of(&io::Error::from_raw_os_error(1)), Some(Errno::PERM));
    assert_eq!(errno_of(&io::Error::other("no errno")), None);
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p fs-core ffi::tests::errno_of`
Expected: FAIL (compile error — rustix not yet added or helper missing).

- [ ] **Step 3: Port the ioctl call sites**

The FIEMAP kernel writes `fm_extent_count` slots *after* the header, so the pointed-to type must cover the whole buffer. Replace the `Vec<u64>` heap buffer with a fixed-size stack struct and rustix's ioctl macro (request-code type per the pinned rustix version — cast the constant to the type the macro expects):

```rust
use rustix::fd::AsFd;

/// Header plus FIEMAP_BATCH extent slots, laid out exactly as the kernel
/// expects behind the FS_IOC_FIEMAP pointer.
#[repr(C)]
struct FiemapBuf {
    hdr: FiemapHeader,
    exts: [FiemapExtent; FIEMAP_BATCH],
}
const FIEMAP_BATCH: usize = 256;
const _: () = assert!(std::mem::size_of::<FiemapBuf>() == 32 + FIEMAP_BATCH * 56);

rustix::ioctl_readwrite_bad!(sys_fiemap, FS_IOC_FIEMAP, FiemapBuf);
```

`fiemap_range` becomes: fill `FiemapBuf { hdr: ..., exts: zeroed }`, call `unsafe { sys_fiemap(file.as_fd(), &mut buf)? }`, read back `hdr.fm_mapped_extents` and the first `n` slots of `buf.exts`. Same for `dedupe_one`: keep the local `Arg` struct, add `rustix::ioctl_readwrite_bad!(sys_dedupe_range, FIDEDUPERANGE, Arg);` and replace the raw `libc::ioctl` call. `FS_IOC_FIEMAP`/`FIDEDUPERANGE` constants change type from `libc::c_ulong` to whatever `ioctl_readwrite_bad` expects in the pinned rustix (values `0xC020_660B` / `0xC018_9436` unchanged). Keep every existing SAFETY comment, updated to name rustix instead of libc.

- [ ] **Step 4: Port statfs → statx, errno classification → Errno**

`fs_block_size` via rustix (statfs is not wrapped by rustix; statx carries the block size):

```rust
pub fn fs_block_size(path: &Path) -> io::Result<u32> {
    let st = rustix::fs::statx(
        path,
        rustix::fs::AtFlags::empty(),
        rustix::fs::StatxFlags::empty(),
    )?;
    Ok(u32::try_from(st.stx_blksize).unwrap_or(0))
}
```

`linux.rs` dedup classification:

```rust
use rustix::io::Errno;
match ffi::dedupe_one(src, src_off, len, dst, dst_off) {
    Ok((ffi::FILE_DEDUPE_RANGE_SAME, n)) => Ok(DedupOutcome::Deduped(n)),
    Ok((ffi::FILE_DEDUPE_RANGE_DIFFERS, _)) => Ok(DedupOutcome::Differs),
    Ok((other, _)) => Err(io::Error::other(format!(
        "FIDEDUPERANGE returned unknown status {other}"
    ))),
    Err(e) if ffi::errno_of(&e) == Some(Errno::OPNOTSUPP) => Ok(DedupOutcome::Unsupported),
    Err(e) if ffi::errno_of(&e) == Some(Errno::NOTTY) => Ok(DedupOutcome::Unsupported),
    // EBADE: unaligned length not landing on the destination end — caller bug.
    Err(e) => Err(e),
}
```

`src/report.rs` `Stats::classify` and any `stage/dedup.rs` errno checks: same `ffi::errno_of` pattern (EBADE → `Errno::BADE`, EINVAL → `Errno::INVAL`).

- [ ] **Step 5: Remove libc and prove it**

Run: `grep -rn "libc" Cargo.toml fs-core/ src/ tests/` — expected: no hits (walkdir/tempfile/std use their own internals; our manifests and sources are clean).
Then: `cargo test --workspace && cargo clippy --workspace -- -D warnings` — all existing tests pass unmodified, including the live btrfs dedup tests in `linux.rs`.

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "refactor: move syscalls to rustix and drop libc"
```

---

### Task 3: Database core in `fs-core` — schema and the `files` API

**Files:**
- Modify: `fs-core/Cargo.toml` (add `rusqlite = { version = "0.37", features = ["bundled"] }` and `rusqlite_migration = "2"` — check docs.rs that the migration crate's rusqlite pairing matches; keep `bundled`)
- Create: `fs-core/src/db.rs`, `fs-core/src/db/migrations.rs`
- Modify: `fs-core/src/lib.rs` (`pub mod db;`)

**Interfaces:**
- Produces: `fs_core::db::migrations::to_latest(conn: &mut Connection) -> Result<(), rusqlite_migration::MigrationError<M>>` — applies the canonical workspace migration list; errors when the file's `user_version` exceeds the known list (newer binary wrote it).
- Produces: `fs_core::db::Db` — `Db::open(path: &Path) -> rusqlite::Result<Db>`
- Produces: `fs_core::db::FileStat { file_id: i64, size: i64, mtime_ns: i64, status: i64 }` (`status`: 0 = hashing, 1 = done)
- Produces: `Db::lookup(&self, id: fs_core::id::FileId) -> rusqlite::Result<Option<FileStat>>`
- Produces: `Db::set_meta(&self, key: &str, value: &str)`, `Db::get_meta(&self, key: &str) -> rusqlite::Result<Option<String>>` — keys are namespaced by callers (`"dedup.run_epoch"`, `"dedup.params"`, `"core.schema_version"`...)
- Produces: `Db::run_epoch_bump(&self) -> rusqlite::Result<i64>` — reads `dedup.run_epoch`, adds 1, stores, returns the new value
- Produces: `Db::purge_stale(&self, epoch: i64) -> rusqlite::Result<usize>` — `DELETE FROM files WHERE last_seen_run < ?1` (cascades tool tables via FK)
- Produces: `Db::paths(&self) -> rusqlite::Result<Vec<String>>` — for `--dedupe-only` root recovery

- [ ] **Step 1: Write the failing tests**

`fs-core/src/db.rs` test module (all against a tempdir-backed file, exercising real SQLite):

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use fs_core::id::FileId;

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("h.db")).unwrap();
        (dir, db)
    }

    #[test]
    fn fresh_db_has_no_files_and_wal_mode() {
        let (_d, db) = db();
        assert_eq!(db.lookup(FileId { dev: 1, ino: 1 }).unwrap(), None);
        let mode: String = db
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn upsert_and_lookup_roundtrip() {
        let (_d, db) = db();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 100, 5, 1).unwrap();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 100, 5, 1).unwrap(); // idempotent
        let st = db.lookup(FileId { dev: 1, ino: 2 }).unwrap().unwrap();
        assert_eq!((st.size, st.mtime_ns, st.status), (100, 5, 1));
        assert_eq!(st.file_id, 1); // one row despite two upserts
    }

    #[test]
    fn upsert_updates_stat_and_resets_status() {
        let (_d, db) = db();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 100, 5, 1).unwrap();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 200, 9, 0).unwrap();
        let st = db.lookup(FileId { dev: 1, ino: 2 }).unwrap().unwrap();
        assert_eq!((st.size, st.mtime_ns, st.status), (200, 9, 0));
        assert_eq!(st.file_id, 1);
    }

    #[test]
    fn meta_namespaces_are_independent() {
        let (_d, db) = db();
        db.set_meta("dedup.run_epoch", "7").unwrap();
        db.set_meta("sparse.run_epoch", "1").unwrap();
        assert_eq!(db.get_meta("dedup.run_epoch").unwrap().as_deref(), Some("7"));
        assert_eq!(db.get_meta("sparse.run_epoch").unwrap().as_deref(), Some("1"));
        assert_eq!(db.get_meta("nope").unwrap(), None);
    }

    #[test]
    fn epoch_bumps_monotonically() {
        let (_d, db) = db();
        assert_eq!(db.run_epoch_bump().unwrap(), 1);
        assert_eq!(db.run_epoch_bump().unwrap(), 2);
    }

    #[test]
    fn purge_stale_removes_only_older_epochs_and_cascades() {
        let (_d, db) = db();
        db.upsert_file(FileId { dev: 1, ino: 1 }, "/old", 10, 1, 1).unwrap();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/new", 10, 1, 1).unwrap();
        db.conn.execute("UPDATE files SET last_seen_run = 1 WHERE ino = 1", []).unwrap();
        db.conn.execute("UPDATE files SET last_seen_run = 5 WHERE ino = 2", []).unwrap();
        // A tool table with a FK cascade proves referential wiring.
        db.conn.execute(
            "CREATE TABLE tool_rows (file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE)",
            [],
        ).unwrap();
        db.conn.execute("INSERT INTO tool_rows VALUES (1)", []).unwrap();
        assert_eq!(db.purge_stale(5).unwrap(), 1);
        assert!(db.lookup(FileId { dev: 1, ino: 1 }).unwrap().is_none());
        assert!(db.lookup(FileId { dev: 1, ino: 2 }).unwrap().is_some());
        let left: i64 = db.conn.query_row("SELECT COUNT(*) FROM tool_rows", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "cascade must remove dependent rows");
    }
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p fs-core db`
Expected: FAIL — `db` module does not exist.

- [ ] **Step 3: Implement**

```rust
//! Shared database core: one SQLite file per tree, owned by fs-core.
//!
//! Layered ownership: `files` and `meta` live here; each tool adds its own
//! tables and namespaced meta keys. All connections set WAL, a busy timeout,
//! NORMAL sync and foreign keys — tools run serially per tree, so the busy
//! timeout only has to cover brief overlap.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::id::FileId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub file_id: i64,
    pub size: i64,
    pub mtime_ns: i64,
    pub status: i64,
}

pub struct Db {
    conn: Connection,
    path: PathBuf,
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Db> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "cache_size", -65536i64)?; // 64 MiB writer cache (spec §9)
        super::migrations::to_latest(&mut conn).map_err(rusqlite::Error::InvalidParameterName)?;
        Ok(Db { conn, path: path.to_path_buf() })
    }

    pub fn path(&self) -> &Path { &self.path }

    pub fn lookup(&self, id: FileId) -> rusqlite::Result<Option<FileStat>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, size, mtime_ns, status FROM files WHERE dev = ?1 AND ino = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![id.dev as i64, id.ino as i64])?;
        match rows.next()? {
            None => Ok(None),
            Some(r) => Ok(Some(FileStat {
                file_id: r.get(0)?,
                size: r.get(1)?,
                mtime_ns: r.get(2)?,
                status: r.get(3)?,
            })),
        }
    }

    /// Insert-or-update by (dev, ino). A stat change resets `status` to 0
    /// (the spec's purge-before-rehash rule) and returns true.
    pub fn upsert_file(
        &self,
        id: FileId,
        path: &str,
        size: u64,
        mtime_ns: i64,
        status: i64,
    ) -> rusqlite::Result<bool> {
        self.conn.execute(
            "INSERT INTO files(dev, ino, path, size, mtime_ns, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(dev, ino) DO UPDATE SET
                 path = excluded.path,
                 size = excluded.size,
                 mtime_ns = excluded.mtime_ns,
                 status = excluded.status",
            rusqlite::params![id.dev as i64, id.ino as i64, path, size as i64, mtime_ns, status],
        )?;
        Ok(self.conn.changes() > 0)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> rusqlite::Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
        let mut rows = stmt.query(rusqlite::params![key])?;
        match rows.next()? {
            None => Ok(None),
            Some(r) => Ok(Some(r.get(0)?)),
        }
    }

    pub fn run_epoch_bump(&self) -> rusqlite::Result<i64> {
        let next = self.get_meta("dedup.run_epoch")?.and_then(|s| s.parse().ok()).unwrap_or(0) + 1;
        self.set_meta("dedup.run_epoch", &next.to_string())?;
        Ok(next)
    }

    pub fn purge_stale(&self, epoch: i64) -> rusqlite::Result<usize> {
        self.conn.execute("DELETE FROM files WHERE last_seen_run < ?1", [epoch])
    }

    pub fn paths(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT path FROM files")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }
}
```

`fs-core/src/db/migrations.rs` — the canonical workspace schema history. Every step carries its owner in a comment; new tools append steps, never rewrite old ones:

```rust
//! Canonical schema history for the shared hashfile, applied through
//! rusqlite_migration's user_version counter. One list for the whole
//! workspace: all tools ship from this repository in lockstep, so a single
//! version line is the honest model. Append-only: never rewrite a step,
//! only add new ones. Each step names its owning tool.

use rusqlite::Connection;
use rusqlite_migration::{Migration, Migrations};

pub fn to_latest(conn: &mut Connection) -> Result<(), rusqlite_migration::MigrationError> {
    Migrations::new(vec![
        // fs-core: identity + stat cache shared by every tool (spec §4).
        Migration::from_script(
            "fs-core: meta and files",
            "CREATE TABLE meta(
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE files(
                 id            INTEGER PRIMARY KEY,
                 dev           INTEGER NOT NULL,
                 ino           INTEGER NOT NULL,
                 path          TEXT NOT NULL,
                 size          INTEGER NOT NULL,
                 mtime_ns      INTEGER NOT NULL,
                 status        INTEGER NOT NULL DEFAULT 0,
                 last_seen_run INTEGER NOT NULL DEFAULT 0,
                 UNIQUE(dev, ino)
             );",
        ),
        // (fsdedup's anchors table lands here as step 2 in Task 4.)
    ])
    .to_latest(conn)
}
```

Add to the test module in `db.rs`:

```rust
#[test]
fn newer_hashfile_is_refused_not_recreated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h.db");
    {
        let _db = Db::open(&path).unwrap();
    }
    // Simulate a file written by a future binary with more migrations.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 99i64).unwrap();
    drop(conn);
    let err = Db::open(&path);
    assert!(err.is_err(), "a newer schema must be refused, never silently recreated");
}
```

Note: the `Db.conn` field is writer-internal. Keep it `pub(crate)` (the cascade and refusal tests live in this crate); fsdedup touches it only through the `DbWriter` (Task 5) — except the SQL matcher, which gets a read-only accessor added in Task 8: `Db::pub_conn(&self) -> &Connection` documented "read-only use by fsdedup's SQL matcher".

- [ ] **Step 4: Run tests**

Run: `cargo test -p fs-core db`
Expected: all seven tests PASS.

- [ ] **Step 4: Run tests**

Run: `cargo test -p fs-core db`
Expected: all six tests PASS.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat(fs-core): shared SQLite core with files table and namespaced meta"
```

---

### Task 4: `anchors` table and `SqliteIndex` v1 — correctness first

**Files:**
- Create: `src/index/sqlite.rs`
- Modify: `src/index/mod.rs` (`pub mod sqlite;`), `Cargo.toml` (fsdedup gets `fs-core` dep if not yet — it has it since Task 1)

**Interfaces:**
- Consumes: `fs_core::db::Db`, `fs_core::id::FileId`, `crate::types::Location`, `crate::index::Index`.
- Produces: `SqliteIndex::new(db: std::sync::Arc<Db>) -> rusqlite::Result<SqliteIndex>` — the `anchors` table is created by the canonical migration list (step 2, appended by this task); no schema-version key is written (meta holds run data only, per §11.1 of the spec).
- Produces: `impl Index for SqliteIndex` — same trait (`insert_or_get`, `len`).
- Produces: `SqliteIndex::purge_file(&self, id: FileId) -> rusqlite::Result<()>` (used by tests and resume paths).

- [ ] **Step 1: Write failing tests**

```rust
// src/index/sqlite.rs (test module)
fn idx() -> (tempfile::TempDir, Arc<Db>, SqliteIndex) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
    let ix = SqliteIndex::new(Arc::clone(&db)).unwrap();
    (dir, db, ix)
}

fn loc(dev: u64, ino: u64, off: u64) -> Location {
    Location { file: FileRef::new(FileId { dev, ino }, format!("/f{ino}")), offset: off }
}

#[test]
fn first_insert_owns_and_second_sees_it() {
    let (_d, _db, ix) = idx();
    assert!(ix.insert_or_get(42, loc(1, 1, 0)).is_none());
    let prev = ix.insert_or_get(42, loc(1, 2, 8192)).unwrap();
    assert_eq!((prev.file.id.ino, prev.offset), (1, 0));
}

#[test]
fn ownership_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h.db");
    {
        let db = Arc::new(Db::open(&path).unwrap());
        let ix = SqliteIndex::new(Arc::clone(&db)).unwrap();
        ix.insert_or_get(7, loc(1, 1, 4096));
    }
    let db = Arc::new(Db::open(&path).unwrap());
    let ix = SqliteIndex::new(Arc::clone(&db)).unwrap();
    let prev = ix.insert_or_get(7, loc(1, 9, 0)).unwrap();
    assert_eq!((prev.file.id.ino, prev.offset), (1, 4096));
}

#[test]
fn concurrent_threads_agree_on_one_owner() {
    let (_d, _db, ix) = idx();
    let ix = Arc::new(ix);
    let handles: Vec<_> = (0..8u64)
        .map(|i| {
            let ix = Arc::clone(&ix);
            std::thread::spawn(move || ix.insert_or_get(9, loc(1, i + 1, 0)))
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_none()).count(), 1);
    let winners: std::collections::HashSet<u64> =
        results.iter().filter_map(|r| r.as_ref().map(|l| l.file.id.ino)).collect();
    assert_eq!(winners.len(), 1);
}

#[test]
fn deleting_the_owner_file_frees_the_hash() {
    let (_d, db, ix) = idx();
    db.upsert_file(FileId { dev: 1, ino: 1 }, "/f1", 100, 1, 1).unwrap();
    assert!(ix.insert_or_get(5, loc(1, 1, 0)).is_none());
    ix.purge_file(FileId { dev: 1, ino: 1 }).unwrap();
    // The hash is claimable again and points at the new owner.
    let prev = ix.insert_or_get(5, loc(1, 2, 0)).unwrap();
    assert_eq!(prev.file.id.ino, 2);
}
```

The `loc` helper must register files in `files` first where the test needs FK integrity — for `first_insert_owns...` etc. anchors reference `files(id)`; either the insert helper seeds `files` rows or anchors use `ON DELETE CASCADE` FK that *requires* the row. Decision: `SqliteIndex::insert_or_get` writes anchors with `file_id` resolved from `(dev, ino)` — v1 does a direct `INSERT` and expects the `files` row to exist (the pipeline's filter/worker creates it — Task 6/7). For v1 unit tests, seed `files` rows via `db.upsert_file` in `loc`-using tests. **Adjust the tests above**: each `loc()` call site adds `db.upsert_file(FileId { dev, ino }, path, 0, 0, 0)` before the insert. Keep that pattern.

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p fsdedup index::sqlite`
Expected: FAIL — module missing.

- [ ] **Step 3: Implement v1**

First append the anchors migration as step 2 of the canonical list in `fs-core/src/db/migrations.rs` (fsdedup owns the table's logic; the schema history lives in fs-core):

```rust
        // fsdedup: anchor index, first-wins via the hash primary key (spec §4).
        Migration::from_script(
            "fsdedup: anchors",
            "CREATE TABLE anchors(
                 hash    INTEGER PRIMARY KEY,
                 file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                 offset  INTEGER NOT NULL
             );
             CREATE INDEX anchors_by_file ON anchors(file_id);",
        ),
```

```rust
//! SQLite-backed anchor index: correctness first, one connection behind a
//! mutex. Task 5 replaces the write path with a batched writer thread; the
//! trait surface and first-wins semantics stay identical. The anchors table
//! is created by the canonical migration list (fs-core), not here.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use fs_core::db::Db;
use fs_core::id::FileId;

use crate::index::Index;
use crate::types::Location;

pub struct SqliteIndex {
    db: Arc<Db>,
    conn: Mutex<Connection>,
}

impl SqliteIndex {
    pub fn new(db: Arc<Db>) -> rusqlite::Result<Self> {
        let conn = Connection::open(db.path())?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(Self { db, conn: Mutex::new(conn) })
    }

    pub fn purge_file(&self, id: FileId) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM anchors WHERE file_id = (SELECT id FROM files WHERE dev = ?1 AND ino = ?2)",
            rusqlite::params![id.dev as i64, id.ino as i64],
        )?;
        Ok(())
    }
}

impl Index for SqliteIndex {
    fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location> {
        let mut conn = self.conn.lock().unwrap();
        // One statement decides ownership: PK conflict means someone was first.
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO anchors(hash, file_id, offset)
                 SELECT ?1, id, ?3 FROM files WHERE dev = ?4 AND ino = ?2",
                rusqlite::params![
                    hash as i64,
                    loc.file.id.ino as i64,
                    loc.offset as i64,
                    loc.file.id.dev as i64
                ],
            )
            .ok()?;
        if inserted == 1 {
            return None; // we are the owner
        }
        // Someone was first: return their location.
        let row = conn
            .query_row(
                "SELECT f.dev, f.ino, f.path, a.offset
                 FROM anchors a JOIN files f ON f.id = a.file_id
                 WHERE a.hash = ?1",
                rusqlite::params![hash as i64],
                |r| {
                    Ok(Location {
                        file: crate::types::FileRef::new(
                            FileId { dev: r.get::<_, i64>(0)? as u64, ino: r.get::<_, i64>(1)? as u64 },
                            r.get::<_, String>(2)?,
                        ),
                        offset: r.get::<_, i64>(3)? as u64,
                    })
                },
            )
            .ok()?;
        Some(row)
    }

    fn len(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM anchors", [], |r| r.get(0))
            .unwrap_or(0) as usize
    }
}
```

(The `INSERT ... SELECT FROM files` form guards FK integrity and fails cleanly when the file row is missing; the pipeline guarantees `files` rows exist before anchors are produced — Task 6/7.)

- [ ] **Step 4: Run tests**

Run: `cargo test -p fsdedup index`
Expected: new tests PASS; MemoryIndex tests still PASS.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat: SQLite-backed anchor index with first-wins ownership"
```

---

### Task 5: Batched writer thread, pending window, per-thread readers

**Files:**
- Modify: `fs-core/src/db.rs` (add `Write` message enum, `DbWriter`)
- Modify: `src/index/sqlite.rs` (SqliteIndex v2)
- Create: `fs-core/src/db.rs` additions only — no new files

**Interfaces:**
- Produces: `fs_core::db::Write` — enum with `EnsureFile { id: FileId, path: String, size: u64, mtime_ns: i64, epoch: i64 }`, `TagSeen { id: FileId, epoch: i64 }`, `Anchor { hash: u64, id: FileId, path: String, offset: u64 }`, `FileDone { id: FileId }`, `PurgeStale { epoch: i64 }`. EnsureFile carries the run epoch because it must stamp `last_seen_run` itself: upserting leaves the column at DEFAULT 0, and the end-of-walk purge would then delete the rows of files still being hashed (T3 review finding, upgraded to a plan fix).
- Produces: `fs_core::db::DbWriter::spawn(db: Arc<Db>, pending: Arc<DashMap<u64, Location-ish>>) -> Arc<DbWriter>` — **decision:** the writer is generic over eviction; to avoid a dependency from fs-core on fsdedup types, eviction is a callback: `DbWriter::spawn(db: Arc<Db>, on_commit: Box<dyn FnMut(&[Write]) + Send>)` — fsdedup passes a closure that removes committed anchor hashes from the pending window. Ordering guarantee: `on_commit` fires strictly after the transaction commits.
- Produces: `DbWriter::send(&self, w: Write)` — blocking on a bounded channel (capacity 65_536): natural backpressure.
- Produces: `DbWriter::flush(&self)` — drains all queued messages, commits, returns after `on_commit` ran (implemented with an ack channel internal to the writer).
- Produces: `SqliteIndex::new(db: Arc<Db>, writer: Arc<DbWriter>, pending: Arc<DashMap<u64, Location>>) -> rusqlite::Result<SqliteIndex>`
- Produces: thread-local read connections inside `SqliteIndex` (`SELECT` by hash, joining `files` for the path) — one lazily-opened read-only connection per worker thread.
- `Db` keeps a `pub(crate) conn` used only by the writer thread.

- [ ] **Step 1: Failing tests for the writer**

```rust
// fs-core/src/db.rs tests additions
use std::sync::mpsc;

#[test]
fn writer_applies_messages_in_order_and_flush_completes() {
    let (_d, db) = db();
    let db = Arc::new(db);
    let (tx_done, rx_done) = mpsc::channel();
    let on_commit = Box::new(move |batch: &[Write]| {
        if batch.iter().any(|w| matches!(w, Write::FileDone { .. })) {
            tx_done.send(()).unwrap();
        }
    });
    let writer = DbWriter::spawn(Arc::clone(&db), on_commit);
    let id = FileId { dev: 1, ino: 1 };
    writer.send(Write::EnsureFile { id, path: "/a".into(), size: 10, mtime_ns: 1, epoch: 3 });
    writer.send(Write::FileDone { id });
    writer.flush();
    rx_done.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
    let st = db.lookup(id).unwrap().unwrap();
    assert_eq!(st.status, 1);
}

#[test]
fn writer_purge_stale_runs_through_the_channel() {
    let (_d, db) = db();
    let db = Arc::new(db);
    let writer = DbWriter::spawn(Arc::clone(&db), Box::new(|_| {}));
    let id = FileId { dev: 1, ino: 1 };
    writer.send(Write::EnsureFile { id, path: "/a".into(), size: 10, mtime_ns: 1, epoch: 3 });
    writer.send(Write::TagSeen { id, epoch: 3 });
    writer.flush();
    writer.send(Write::PurgeStale { epoch: 2 });
    writer.flush();
    assert!(db.lookup(id).is_err().not() && db.lookup(id).unwrap().is_none(),
        "epoch 2 purge must remove the epoch-3 row only if < 2; row has 3, so it stays");
    writer.send(Write::PurgeStale { epoch: 4 });
    writer.flush();
    assert!(db.lookup(id).unwrap().is_none());
}
```

(Correct the first assertion's expectation while implementing: `TagSeen{epoch:3}` then `PurgeStale{epoch:2}` keeps the row — `3 < 2` is false. The test pins exactly that.)

- [ ] **Step 2: Failing tests for SqliteIndex v2 (visibility + backpressure)**

```rust
// src/index/sqlite.rs tests additions
#[test]
fn uncommitted_anchor_is_visible_to_other_threads() {
    let (_d, db, writer) = idx_v2(); // helper builds Db + DbWriter + pending map + index
    let ix = Arc::new(writer.ix);
    ix.insert_or_get(11, loc(1, 1, 0));
    let ix2 = Arc::clone(&ix);
    let h = std::thread::spawn(move || ix2.insert_or_get(11, loc(1, 2, 0)));
    let prev = h.join().unwrap().expect("pending entry must be visible before any commit");
    assert_eq!(prev.file.id.ino, 1);
    writer.w.flush();
}

#[test]
fn hundred_thousand_anchors_do_not_deadlock_or_grow_ram_unboundedly() {
    let (_d, _db, writer) = idx_v2();
    let ix = writer.ix;
    for i in 0..100_000u64 {
        ix.insert_or_get(i, loc(1, 1 + i % 7, i * 4096)); // 7 files, all seeded in files
    }
    writer.w.flush();
    assert_eq!(ix.len(), 100_000);
}

#[test]
fn commit_evicts_pending_and_reselect_finds_it() {
    let (_d, db, writer) = idx_v2();
    let ix = writer.ix;
    ix.insert_or_get(77, loc(1, 1, 0));
    writer.w.flush(); // committed and evicted from the pending window
    let prev = ix.insert_or_get(77, loc(1, 2, 0)).unwrap();
    assert_eq!(prev.file.id.ino, 1);
}
```

(`idx_v2` seeds `files` rows for inos 1..=8 to keep FKs happy, mirroring the v1 test pattern.)

- [ ] **Step 3: Implement `DbWriter`**

Core loop (fs-core/src/db.rs):

```rust
pub enum Write {
    EnsureFile { id: FileId, path: String, size: u64, mtime_ns: i64, epoch: i64 },
    TagSeen { id: FileId, epoch: i64 },
    Anchor { hash: u64, id: FileId, path: String, offset: u64 },
    FileDone { id: FileId },
    PurgeStale { epoch: i64 },
}

const WRITER_CHANNEL_CAP: usize = 65_536;
const WRITER_BATCH: usize = 4096;
const WRITER_IDLE: std::time::Duration = std::time::Duration::from_millis(500);

pub struct DbWriter {
    tx: std::sync::mpsc::SyncSender<Msg>,
    ack: std::sync::mpsc::Sender<()>,
}

enum Msg { W(Write), Flush }

impl DbWriter {
    /// `on_commit` runs after each committed batch, on the writer thread.
    pub fn spawn(db: Arc<Db>, mut on_commit: Box<dyn FnMut(&[Write]) + Send>) -> Arc<DbWriter> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Msg>(WRITER_CHANNEL_CAP);
        let (ack, ack_rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("db-writer".into())
            .spawn(move || {
                let mut batch: Vec<Msg> = Vec::with_capacity(1024);
                loop {
                    batch.clear();
                    match rx.recv_timeout(WRITER_IDLE) {
                        Ok(m) => batch.push(m),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    while batch.len() < WRITER_BATCH {
                        match rx.try_recv() {
                            Ok(m) => batch.push(m),
                            Err(_) => break,
                        }
                    }
                    if batch.is_empty() { continue; }
                    let mut flush_requested = false;
                    let writes: Vec<Write> = batch
                        .drain(..)
                        .filter_map(|m| match m {
                            Msg::W(w) => Some(w),
                            Msg::Flush => { flush_requested = true; None }
                        })
                        .collect();
                    if !writes.is_empty() {
                        let _ = db.apply(&writes);
                        on_commit(&writes);
                    }
                    if flush_requested {
                        let _ = ack.send(());
                    }
                }
            })
            .expect("spawn db writer");
        Arc::new(DbWriter { tx, ack })
    }

    pub fn send(&self, w: Write) {
        self.tx.send(Msg::W(w)).expect("db writer thread died");
    }

    /// Blocks until every message sent so far is committed and on_commit ran.
    pub fn flush(&self) {
        self.tx.send(Msg::Flush).ok();
        // Drain possibly multiple acks only for the latest flush; a single
        // ack per Flush plus serialized channel order makes one wait enough.
        let _ = self.ack.recv_timeout(std::time::Duration::from_secs(30));
    }
}
```

Implement `Db::apply(&self, writes: &[Write]) -> rusqlite::Result<()>` inside one transaction: `EnsureFile` → `upsert_file(..., status 0)` (stat change resets status; the SQL already does) **plus `last_seen_run = ?epoch` in the same statement** (a file being hashed this run must survive this run's purge), plus `DELETE FROM anchors WHERE file_id = ...` when the upsert changed an existing row's stat (spec: purge-before-rehash); `TagSeen` → `UPDATE files SET last_seen_run = ?epoch WHERE dev/ino`; `Anchor` → `INSERT OR IGNORE INTO anchors ... SELECT id FROM files ...` (same statement as v1); `FileDone` → `UPDATE files SET status = 1`; `PurgeStale` → `purge_stale`.

- [ ] **Step 4: Implement SqliteIndex v2**

Replace the Mutex<Connection> write path with: `pending: Arc<DashMap<u64, Location>>`, `writer: Arc<DbWriter>`, and a `ReaderPool` (thread-local read-only `Connection`, opened on first use per thread with `OpenFlags::SQLITE_OPEN_READ_ONLY`):

```rust
fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location> {
    match self.pending.entry(hash) {
        dashmap::mapref::entry::Entry::Occupied(e) => Some(e.get().clone()),
        dashmap::mapref::entry::Entry::Vacant(e) => {
            e.insert(loc.clone());
            // Committed row check AFTER taking the pending slot: if a commit
            // lands between the SELECT and now, the INSERT OR IGNORE at the
            // writer keeps exactly one committed owner (documented residual
            // race, same class as dedup_race_with_multiple_jobs_stays_bounded).
            if let Some(prev) = self.lookup_committed(hash) {
                self.pending.remove(&hash);
                return Some(prev);
            }
            self.writer.send(Write::Anchor {
                hash, id: loc.file.id, path: loc.file.path.to_string_lossy().into_owned(),
                offset: loc.offset,
            });
            None
        }
    }
}
```

The eviction closure passed to `DbWriter::spawn` (built in the pipeline/main wiring, not inside SqliteIndex): removes every `Write::Anchor` hash from the pending map **after** commit. `len()` = pending len + `SELECT COUNT(*)` on the calling thread's reader.

**Binding requirements carried from the Task 4 review (T4 findings, enforced here):**
1. **No phantom ownership.** The v1 `.ok()?` paths turned DB errors into `None` — the trait reads that as "you own this hash," so a broken DB made every caller claim ownership. In v2, reader DB errors are **fatal, never swallowed**: an `expect`/panic with the query context (spec §8: SQLite failures are fatal). The v1 `SqliteIndex` is replaced wholesale by this task, so the silent version must not survive it.
2. **Send + Sync.** `Arc<Db>` is `!Sync` (rusqlite `Connection` is Send-only) — the writer thread must own the `Db`/connection, and whatever `SqliteIndex` holds (`DbWriter` handle, pending map) must be `Send + Sync`; wrap the channel sender in a `Mutex` if the type demands it.

- [ ] **Step 5: Run tests**

Run: `cargo test --workspace`
Expected: v2 tests PASS; v1 tests from Task 4 keep passing against the new constructor (update their setup to the `idx_v2` helper); MemoryIndex untouched; pipeline tests still green (pipeline not yet switched to v2 — wiring happens in Task 7).

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "feat: batched DB writer thread and pending-window index with bounded backpressure"
```

---

### Task 6: Streaming walk, incremental filter, purge

**Files:**
- Modify: `fs-core/src/walk.rs` (streaming iterator, `WalkEntry` gains `mtime_ns`)
- Create: `src/walk_filter.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Produces (fs-core): `pub struct WalkEntry { pub path: PathBuf, pub id: FileId, pub size: u64, pub mtime_ns: i64 }`
- Produces (fs-core): `pub struct WalkStream { ... }` implementing `Iterator<Item = WalkEntry>` with `pub fn stats(&self) -> &WalkStats`; constructor `WalkStream::new(roots: &[PathBuf], params: &WalkParams) -> WalkStream`. The old `walk() -> (Vec<Candidate>, WalkStats)` is deleted; `Candidate` is deleted (replaced by `WalkEntry`).
- Produces (fsdedup): `src/walk_filter.rs`: `pub enum Decision { Hash, Warm }` and `pub fn filter(db: &Db, writer: &DbWriter, epoch: i64, e: &WalkEntry) -> io::Result<Decision>` implementing spec §5 rules 1–3 (rule 3 sends the stat-updating `EnsureFile` so the writer purges the file's stale anchors).

- [ ] **Step 1: Failing walk tests (fs-core)**

```rust
#[test]
fn stream_yields_every_file_exactly_once_with_mtime() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir, "a.bin", 8192);
    let mut st = WalkStream::new(&[dir.path().to_path_buf()], &params(0, &[]));
    let got: Vec<WalkEntry> = st.by_ref().collect();
    assert_eq!(got.len(), 1);
    let md = std::fs::metadata(&got[0].path).unwrap();
    assert_eq!(got[0].mtime_ns, md.st_mtime_nsec());
    assert_eq!(got[0].size, 8192);
    assert_eq!(st.stats().hardlink_dups, 0);
}
```

(Adapt the six existing `walk` tests to `WalkStream` — same fixtures, `collect()` where the old Vec was used, `stats()` after the drain.)

- [ ] **Step 2: Failing filter tests (fsdedup)**

```rust
// src/walk_filter.rs tests
struct Fx {
    _dir: tempfile::TempDir,
    db: Arc<Db>,
    writer: Arc<DbWriter>,
    epoch: i64,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
    let epoch = db.run_epoch_bump().unwrap();
    let writer = DbWriter::spawn(Arc::clone(&db), Box::new(|_| {}));
    Fx { _dir: dir, db, writer, epoch }
}

fn entry(dev: u64, ino: u64, size: u64, mtime_ns: i64) -> WalkEntry {
    WalkEntry {
        path: PathBuf::from(format!("/f{ino}")),
        id: FileId { dev, ino },
        size,
        mtime_ns,
    }
}

fn seed(fx: &Fx, ino: u64, size: u64, mtime_ns: i64, status: i64, epoch: i64) {
    fx.db.upsert_file(FileId { dev: 1, ino }, &format!("/f{ino}"), size, mtime_ns, status).unwrap();
    fx.writer.send(Write::TagSeen { id: FileId { dev: 1, ino }, epoch });
    fx.writer.flush();
}

#[test]
fn unknown_file_is_hash_and_records_stat() {
    let f = fx();
    let e = entry(1, 10, 4096, 100);
    assert_eq!(filter(&f.db, &f.writer, f.epoch, &e).unwrap(), Decision::Hash);
    f.writer.send(Write::EnsureFile { id: e.id, path: e.path.to_string_lossy().into_owned(), size: e.size, mtime_ns: e.mtime_ns, epoch: f.epoch });
    f.writer.flush();
    let st = f.db.lookup(e.id).unwrap().unwrap();
    assert_eq!((st.size, st.mtime_ns, st.status), (4096, 100, 0), "EnsureFile recorded, status hashing");
}

#[test]
fn unchanged_done_file_is_warm() {
    let f = fx();
    seed(&f, 10, 4096, 100, 1, f.epoch);
    let e = entry(1, 10, 4096, 100);
    assert_eq!(filter(&f.db, &f.writer, f.epoch, &e).unwrap(), Decision::Warm);
}

#[test]
fn changed_file_rehashes_and_invalidates() {
    let f = fx();
    seed(&f, 10, 4096, 100, 1, 1);
    let e = entry(1, 10, 8192, 200); // size changed
    assert_eq!(filter(&f.db, &f.writer, f.epoch, &e).unwrap(), Decision::Hash);
    f.writer.send(Write::EnsureFile { id: e.id, path: e.path.to_string_lossy().into_owned(), size: e.size, mtime_ns: e.mtime_ns, epoch: f.epoch });
    f.writer.flush();
    let st = f.db.lookup(e.id).unwrap().unwrap();
    assert_eq!(st.status, 0, "status reset for re-hash");
}

#[test]
fn status_zero_is_always_rehashed() {
    let f = fx();
    seed(&f, 10, 4096, 100, 0, f.epoch); // crashed mid-hash
    let e = entry(1, 10, 4096, 100); // stat UNchanged
    assert_eq!(filter(&f.db, &f.writer, f.epoch, &e).unwrap(), Decision::Hash);
}
```

- [ ] **Step 3: Implement**

Walk stream: turn the existing `walk()` body into `WalkStream` (fields: the `WalkDir` iterator chain state, `seen: HashSet<FileId>`, `stats: WalkStats`, `params` clone); `next()` contains the old per-entry logic, pushing `WalkEntry { ..., mtime_ns: md.st_mtime_nsec() }`. Delete `Candidate`.

Filter:

```rust
pub fn filter(db: &Db, writer: &DbWriter, epoch: i64, e: &WalkEntry) -> io::Result<Decision> {
    match db.lookup(e.id).map_err(io::Error::other)? {
        None => {
            // New file: the hashing worker sends EnsureFile (spec: writer
            // resolves rowids; the filter only decides). Tagged by the worker.
            Ok(Decision::Hash)
        }
        Some(st)
            if st.status == 1
                && st.size == e.size as i64
                && st.mtime_ns == e.mtime_ns =>
        {
            writer.send(Write::TagSeen { id: e.id, epoch });
            Ok(Decision::Warm)
        }
        Some(_) => {
            // Changed or interrupted mid-hash: reset stat + status, purge this
            // file's stale anchors (writer-side), then re-hash.
            writer.send(Write::EnsureFile {
                id: e.id, path: e.path.to_string_lossy().into_owned(),
                size: e.size, mtime_ns: e.mtime_ns, epoch,
            });
            Ok(Decision::Hash)
        }
    }
}
```

(`DbWriter::send` returns `()`; errors inside the writer thread are fatal by contract — the `.expect` in `send` covers it.)

- [ ] **Step 4: Run tests**

Run: `cargo test --workspace`
Expected: new walk + filter tests PASS. Deleting `Candidate` breaks the old `pipeline::run(candidates: &[Candidate], ...)` — in this task only its parameter type changes to `&[WalkEntry]` (the body is untouched; the conveyor rewrite is Task 7), and `main.rs` collects the stream into a `Vec<WalkEntry>` so behavior and the progress-bar total stay identical until Task 7.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat: streaming walk with incremental skip filter and epoch tagging"
```

---

### Task 7: Conveyor pipeline (fused mode)

**Files:**
- Modify: `src/pipeline.rs` (rewrite — the file's own comment anticipated this)
- Modify: `src/types.rs` (add `Pair`)
- Modify: `src/report.rs` (add `warm_skipped: AtomicU64` to `Stats`; the render line lands in Task 9)
- Modify: `src/main.rs` (wiring)

**Interfaces:**
- Consumes: everything above. Produces `Pair { src: Location, dst: Location }` (derive Debug, Clone) in `src/types.rs`.
- Produces: `pub struct Modes { pub scan_only: bool, pub dedupe_only: bool }` (in `src/pipeline.rs`; `dedupe_only` handled in Task 8 — Task 7 builds fused + scan-only)
- Produces: `pub struct Stores<'a> { pub db: &'a Db, pub writer: &'a DbWriter, pub epoch: i64 }` — the DB-facing bundle built by main/tests.
- Produces: `pub struct CapsCache { ... }` — per-device `Capabilities` cache: `CapsCache::new(seeded: HashMap<u64, Capabilities>)`, `get(&self, dev: u64, dir: &Path) -> Capabilities` probing lazily via `fs_core::fs::probe` and caching.
- Produces: `pipeline::run(backend, stores: &Stores, cfg: &Config, modes: &Modes, caps: Arc<CapsCache>, files: impl Iterator<Item = WalkEntry>, index: &dyn Index, stats: &Stats, stop: &AtomicBool, progress: &P) -> anyhow::Result<()>`.

- [ ] **Step 1: Adapt existing pipeline tests**

The 8 tests in `pipeline.rs` keep their fixtures (FakeBackend, patterns, candidate triples). Each builds: a tempdir `Db` + `DbWriter` (eviction closure wired to the pending map), `MemoryIndex` as `&dyn Index`, and a `Vec<WalkEntry>` of fake entries (paths must exist for `open_ro` — they already do; `id`/`size` from the old `Candidate`s). `run()` signature per Interfaces. Tests must keep passing with identical expectations (`identical_files_are_deduplicated`, `dry_run_*`, `already_shared_*`, `zero_progress_*`, `stop_flag_*`, `dedup_race_*`).

- [ ] **Step 2: Implement the conveyor**

Structure (all inside `pipeline.rs`):

```rust
pub fn run<B: FsBackend, P: Progress>(
    backend: &B, stores: &Stores, cfg: &Config, modes: &Modes,
    caps: Arc<CapsCache>, files: impl Iterator<Item = WalkEntry>,
    index: &dyn Index, stats: &Stats, stop: &AtomicBool, progress: &P,
) -> anyhow::Result<()> {
    let (to_hash_tx, to_hash_rx) = sync_channel::<WalkEntry>(1024);
    let (pair_tx, pair_rx) = sync_channel::<Pair>(4096);

    let pool = rayon::ThreadPoolBuilder::new().num_threads(cfg.jobs.max(1)).build()?;

    std::thread::scope(|s| -> anyhow::Result<()> {
        // walk thread: filter + tag; drops entries into to_hash
        let w_tx = to_hash_tx.clone();
        let walk_h = s.spawn(move || {
            let mut completed = true;
            for e in files {
                if stop.load(Relaxed) { completed = false; break; }
                match walk_filter::filter(stores.db, &stores.writer, stores.epoch, &e) {
                    Ok(Decision::Hash) => { if w_tx.send(e).is_err() { completed = false; break; } }
                    Ok(Decision::Warm) => { stats.warm_skipped.fetch_add(1, Relaxed); progress.inc(e.size); }
                    Err(err) => { tracing::warn!(path = %e.path.display(), error = %err, "filter failed"); stats.skip(SkipReason::Internal); }
                }
            }
            // Prune only what a COMPLETED walk disproves. An interrupted walk
            // must not purge: the unvisited files' rows are exactly what makes
            // the next run warm. (Per-entry errors don't stop the walk — the
            // stream still exhausts, so pruning stays correct for them.)
            if completed {
                stores.writer.send(Write::PurgeStale { epoch: stores.epoch });
            }
        });

        // hashing workers (rayon): to_hash -> anchors -> pairs
        let h_ctx = HashCtx { backend, stores, cfg, index, stats, stop, progress, pairs: if modes.scan_only { None } else { Some(pair_tx.clone()) } };
        let hash_h = pool.spawn(move || {
            to_hash_rx.into_iter().par_bridge().for_each(|w| {
                if h_ctx.stop.load(Relaxed) { return; }
                if let Err(e) = hash_file(&h_ctx, w) {
                    tracing::warn!(error = %e, "file skipped");
                    h_ctx.stats.skip(Stats::classify(&e));
                }
            });
        });

        // dedup workers: pair_rx -> extend/plan/execute
        let d_ctx = DedupCtx { backend, stores, cfg, caps, stats, stop, planned: &planned };
        let dedup_hs: Vec<_> = (0..cfg.dedup_jobs.max(1)).map(|_| {
            let rx = pair_rx.clone(); let ctx = &d_ctx;
            s.spawn(move || { for p in rx { if ctx.stop.load(Relaxed) { break; } if let Err(e) = try_dedup(ctx, &p) { tracing::warn!(error = %e, "dedup attempt failed"); ctx.stats.skip(Stats::classify(&e)); } } })
        }).collect();

        drop(to_hash_tx); drop(pair_tx);
        walk_h.join().expect("walk thread");
        hash_h.join().expect("hash pool");
        for h in dedup_hs { h.join().expect("dedup worker"); }
        stores.writer.flush();
        Ok(())
    })
}
```

`hash_file` (per file, preserves today's `process_file` guarantees: open → FileId check → extents → anchors → per-anchor insert_or_get → pair or drop → progress/stats → EnsureFile for new files → FileDone):

```rust
fn hash_file<B: FsBackend, P: Progress>(ctx: &HashCtx<B, P>, w: WalkEntry) -> io::Result<()> {
    let h = ctx.backend.open_ro(&w.path)?;
    if ctx.backend.file_id(&h)? != w.id { ctx.stats.skip(SkipReason::Changed); return Ok(()); }
    let size = ctx.backend.size(&h)?;
    let extents = ctx.backend.extents(&h)?;
    let file = FileRef::new(w.id, w.path.clone());
    // New files get their row here (filter sent EnsureFile only for changed ones).
    ctx.stores.writer.send(Write::EnsureFile { id: w.id, path: w.path.to_string_lossy().into_owned(), size, mtime_ns: w.mtime_ns, epoch: ctx.stores.epoch });
    let hp = HashParams { block_size: ctx.cfg.block_size, anchor_mask: ctx.cfg.anchor_mask() };
    let found = hash::anchors(ctx.backend, &h, &file, &extents, size, &hp)?;
    ctx.stats.files_scanned.fetch_add(1, Relaxed);
    ctx.stats.bytes_scanned.fetch_add(size, Relaxed);
    ctx.stats.anchors.fetch_add(found.len() as u64, Relaxed);
    ctx.progress.inc(size);
    for anchor in found {
        if ctx.stop.load(Relaxed) { break; }               // Review Focus #1: per-anchor stop check
        if let Some(prev) = ctx.index.insert_or_get(anchor.hash, anchor.loc.clone()) {
            ctx.stats.candidates.fetch_add(1, Relaxed);
            if let Some(pairs) = &ctx.pairs {
                pairs.send(Pair { src: prev, dst: anchor.loc })?; // blocking = backpressure
            }
        }
    }
    ctx.stores.writer.send(Write::FileDone { id: w.id });
    Ok(())
}
```

`try_dedup` moves to the dedup worker nearly verbatim from today's (it already takes locations and opens handles itself — only the `dst_h`/`extents` parameters move inside: it opens dst ro, re-stats, extends, opens rw at execute time; caps come from `caps.get(dst_dev, backend)` probing lazily and caching per device). Keep every existing comment and guard (`planned.covers`, `already_shared`, zero-progress coverage rule).

- [ ] **Step 3: scan-only mode check and the mid-hash stop test**

With `Modes { scan_only: true }`: `pairs: None` — anchors commit, no dedup workers get work (pair channel never produced); dedup threads exit when `pair_tx` drops. Add two tests:

```rust
#[test]
fn scan_only_commits_anchors_but_never_dedups() {
    // two identical files, Modes { scan_only: true, .. }
    assert!(be.ops().is_empty(), "scan-only must not dedup");
    assert!(stats.anchors.load(Relaxed) > 0, "anchors must be committed");
}

#[test]
fn stop_set_during_hashing_stops_before_run_completes() {
    // Backend wrapper whose read_at arms the stop flag after the first
    // call, mid-file. The run must return with the big file unfinished:
    // files_scanned stays below the number of files, and it returns well
    // within a generous timeout (no anchor-loop hang).
    struct StopMidFile<B> { inner: B, stop: Arc<AtomicBool> }
    impl<B: FsBackend> FsBackend for StopMidFile<B> {
        // delegate everything except read_at:
        fn read_at(&self, h: &B::Handle, buf: &mut [u8], off: u64) -> io::Result<usize> {
            self.stop.store(true, Ordering::Relaxed);
            self.inner.read_at(h, buf, off)
        }
        // ...open_ro/open_rw/file_id/size/extents/dedup delegate verbatim
    }
    // one 8 MiB file (2048 blocks); run; assert stats.files_scanned == 0
    // (stop observed inside the anchor loop of the very first file).
}
```

Add two purge tests to the same step:

```rust
#[test]
fn completed_walk_purges_entries_not_seen_this_run() {
    // Seed rows for files A (in the input iterator) and B (not). Warm path
    // for A. After the run: A survives, B is gone (cascade removes its
    // anchors too), db row count for the tree == 1.
}

#[test]
fn interrupted_walk_does_not_purge() {
    // Same seed as above, but stop = AtomicBool::new(true) before run.
    // The walk breaks immediately; after the run BOTH rows must survive:
    // purging on an incomplete walk would destroy resume (the next run
    // would re-hash every unvisited file).
}
```

- [ ] **Step 4: Run tests**

Run: `cargo test --workspace`
Expected: all adapted pipeline tests PASS (same assertions as before), plus the scan-only test.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat: conveyor pipeline — walk, hashing and dedup stages with bounded channels"
```

---

### Task 8: SQL pair matcher and `--dedupe-only`

**Files:**
- Create: `src/match_sql.rs`
- Modify: `src/pipeline.rs` (dedupe-only entry), `src/types.rs` (`Pair`)

**Interfaces:**
- Consumes: `Db`, `Pair`, the same pair channel and `DedupCtx` as Task 7.
- Produces: `pub fn pairs_from_db(db: &Db, batch_sink: &mut dyn FnMut(Pair)) -> rusqlite::Result<usize>` — keyset-paginated over hashes.

- [ ] **Step 1: Failing tests**

```rust
// src/match_sql.rs tests
struct Mx { _dir: tempfile::TempDir, db: Arc<Db>, writer: Arc<DbWriter> }

fn mx() -> Mx {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
    let writer = DbWriter::spawn(Arc::clone(&db), Box::new(|_| {}));
    Mx { _dir: dir, db, writer }
}

/// Seeds one anchor for (ino, hash) in files-rowid order: f1, f2, f3, f4.
fn anchor(m: &Mx, ino: u64, hash: u64, offset: u64) {
    m.writer.send(Write::Anchor {
        hash, offset,
        id: FileId { dev: 1, ino },
        path: format!("/f{ino}"),
    });
}

#[test]
fn matcher_pairs_every_later_anchor_against_the_first() {
    let m = mx();
    for ino in 1..=4u64 {
        m.db.upsert_file(FileId { dev: 1, ino }, &format!("/f{ino}"), 0, 0, 1).unwrap();
    }
    anchor(&m, 1, 100, 0);
    anchor(&m, 2, 100, 0);
    anchor(&m, 3, 100, 4096);
    anchor(&m, 4, 200, 0); // single owner: no pairs
    m.writer.flush();

    let mut got: Vec<(u64, u64)> = Vec::new(); // (dst_ino, src_ino)
    let n = pairs_from_db(&m.db, &mut |p| {
        got.push((p.dst.file.id.ino, p.src.file.id.ino));
    }).unwrap();
    assert_eq!(n, 2);
    assert_eq!(got, vec![(2, 1), (3, 1)], "later anchors pair against the first owner");
}

#[test]
fn pagination_covers_more_than_one_batch() {
    let m = mx();
    m.db.upsert_file(FileId { dev: 1, ino: 1 }, "/f1", 0, 0, 1).unwrap();
    m.db.upsert_file(FileId { dev: 1, ino: 2 }, "/f2", 0, 0, 1).unwrap();
    for h in 0..2_500u64 {
        anchor(&m, 1, h * 10, 0);
        anchor(&m, 2, h * 10, 0);
    }
    m.writer.flush();
    let mut n = 0usize;
    pairs_from_db(&m.db, &mut |_| { n += 1; }).unwrap();
    assert_eq!(n, 2_500, "one pair per duplicated hash across all pages");
}

#[test]
fn matcher_yields_pairs_even_when_paths_are_stale() {
    let m = mx();
    // /f1 and /f9 are registered in files but do not exist on disk; the
    // matcher only reports pairs — the dedup worker turns the stale path
    // into SkipReason::Changed (asserted end-to-end in Task 9).
    m.db.upsert_file(FileId { dev: 1, ino: 1 }, "/gone/f1", 0, 0, 1).unwrap();
    m.db.upsert_file(FileId { dev: 1, ino: 9 }, "/gone/f9", 0, 0, 1).unwrap();
    anchor(&m, 1, 300, 0);
    anchor(&m, 9, 300, 0);
    m.writer.flush();
    let mut n = 0usize;
    pairs_from_db(&m.db, &mut |_| { n += 1; }).unwrap();
    assert_eq!(n, 1);
}
```

- [ ] **Step 2: Implement**

```rust
//! Derives candidate pairs from committed anchors for --dedupe-only.
//! Ownership order is anchors.rowid (insertion order), so the lowest rowid
//! per hash is the source — exactly the streaming path's first-wins, read
//! back from the database.

use std::sync::Arc;

use rusqlite::fallback_utils... // no; see params_from_iter use below
use rusqlite::params_from_iter;

use fs_core::db::Db;

use crate::types::{FileRef, Location, Pair};
use fs_core::id::FileId;

const PAGE: i64 = 1000;
const IN_CHUNK: usize = 64;

pub fn pairs_from_db(db: &Db, sink: &mut dyn FnMut(Pair)) -> rusqlite::Result<usize> {
    let mut n = 0usize;
    let mut cursor = i64::MIN;
    loop {
        let hashes: Vec<i64> = db.conn
            .prepare_cached(
                "SELECT hash FROM anchors WHERE hash > ?1
                 GROUP BY hash HAVING COUNT(*) > 1 ORDER BY hash LIMIT ?2",
            )?
            .query_map(rusqlite::params![cursor, PAGE], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        if hashes.is_empty() {
            break;
        }
        cursor = *hashes.last().unwrap();

        for chunk in hashes.chunks(IN_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT a.hash, a.offset, f.dev, f.ino, f.path
                 FROM anchors a JOIN files f ON f.id = a.file_id
                 WHERE a.hash IN ({placeholders})
                 ORDER BY a.hash, a.rowid"
            );
            let mut stmt = db.conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(chunk.iter()),
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,          // hash
                        r.get::<_, i64>(1)? as u64,          // offset
                        r.get::<_, i64>(2)? as u64,          // dev
                        r.get::<_, i64>(3)? as u64,          // ino
                        r.get::<_, String>(4)?,              // path
                    ))
                },
            )?;
            let mut src: Option<(u64, Location)> = None;
            for row in rows {
                let (hash, offset, dev, ino, path) = row?;
                let loc = Location {
                    file: FileRef::new(FileId { dev, ino }, path),
                    offset,
                };
                match &src {
                    None => src = Some((hash, loc)),
                    Some((h, s)) if *h == hash => {
                        n += 1;
                        sink(Pair { src: s.clone(), dst: loc });
                    }
                    Some(_) => src = Some((hash, loc)),
                }
            }
        }
    }
    Ok(n)
}
```

(Delete the stray `use rusqlite::fallback_utils...` line from the draft — only `params_from_iter` is needed. `db.conn` is `pub(crate)` in fs-core; since `match_sql` lives in fsdedup, expose the two queries instead: either make `Db::conn` `pub` with a doc comment "writer-internal; read-only use by fsdedup's SQL matcher", or add `Db::pub_conn(&self) -> &Connection`. Prefer the accessor.)

- [ ] **Step 3: Wire dedupe-only into `pipeline::run`**

When `modes.dedupe_only`: no walk thread, no hashing workers; a single producer thread runs `pairs_from_db` and feeds the same `pair_rx`; dedup workers consume as usual. `stores.epoch` bump and `PurgeStale` do **not** run in this mode (nothing was walked — spec §5 ties purge to the walk). Test `dedupe_only_matches_fused_outcome`: fixture of 3 identical files — run fused once on fixture A (`bytes_saved` X), then scan-only + dedupe-only on fixture B (same content) — assert equal X and equal dedup ops.

- [ ] **Step 4: Run tests**

Run: `cargo test --workspace` — all PASS.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat: SQL pair matcher powering the --dedupe-only mode"
```

---

### Task 9: CLI surface, parameter memory, integration tests

**Files:**
- Modify: `src/main.rs`, `src/config.rs`, `src/report.rs`
- Modify: `tests/cli.rs`

**Interfaces:**
- Produces: flags `--hashfile <PATH>` (optional; absent → `NamedTempFile` deleted at exit), `--scan-only`, `--dedupe-only` (`requires = "hashfile"`), `--dedup-jobs <N>` (default: CPU count). `PATHS` become optional (`dedupe-only` takes roots from `Db::paths()`); `Config` gains `hashfile: Option<PathBuf>`, `scan_only: bool`, `dedupe_only: bool`, `dedup_jobs: usize`.
- Produces: parameter fingerprint at `dedup.params` — `format!("{block_size}|{anchor_rate}|{min_match}|{roots_sorted:?}|{excludes_sorted:?}")`. Mismatch on an existing hashfile → `bail!` naming `dedup.params` and advising deletion. Stored only when absent (first run).
- Produces: `Stats.warm_skipped: AtomicU64`; report gains `skipped (unchanged): N files`.

- [ ] **Step 1: CLI validation tests (unit, config.rs)**

```rust
#[test]
fn dedupe_only_requires_hashfile() { /* Config::validate: dedupe_only && hashfile.is_none() → Err(HashfileRequired) */ }
#[test]
fn scan_only_and_dedupe_only_are_exclusive() { /* → Err(ModesExclusive) */ }
```

Add the two `ConfigError` variants with messages "—dedupe-only requires --hashfile" / "--scan-only and --dedupe-only are mutually exclusive".

- [ ] **Step 2: Integration tests (tests/cli.rs)**

Follow the existing `assert_cmd` patterns in that file. New cases:

```rust
#[test]
fn second_run_with_hashfile_is_fully_warm() {
    // dir with two identical 1 MiB files; run scan --hashfile h.db dir
    // assert: output has "index:" line with anchors > 0
    // run again with same args
    // assert: "skipped (unchanged): 2 files" and "files scanned: 0" present, exit 0
}

#[test]
fn scan_only_then_dedupe_only_equals_fused() {
    // fixture A: fused run → capture "would free"/freed total
    // fixture B: scan --scan-only --hashfile, then scan --dedupe-only --hashfile
    // assert totals equal, exit 0 both
}

#[test]
fn dedupe_only_without_hashfile_fails() {
    // assert exit code 1 and stderr mentions --hashfile
}

#[test]
fn param_mismatch_is_refused_before_any_work() {
    // run 1: default anchor-rate with --hashfile
    // run 2: --anchor-rate 8 --hashfile → exit 1, stderr names dedup.params; no "files scanned" line
}

#[test]
fn corrupt_hashfile_fails_with_clear_error() {
    // write "not a database" into h.db; run with --hashfile h.db
    // exit 1; stderr names the file; no panic backtrace
}

#[test]
fn all_warm_run_reports_zero_work_and_exits_zero() {
    // scan --hashfile twice on one small file; second run: exit 0,
    // "files scanned: 0", dedup ops 0
}
```

- [ ] **Step 3: Wire main.rs**

- Temp DB: `let (_keep, db_path) = match args.hashfile { Some(p) => (None, p), None => { let f = NamedTempFile::new()?; (Some(f), f.path().to_path_buf()) } };` — keep `_keep` alive to the end of `scan()`.
- `Db::open`, `run_epoch_bump` (skip for `dedupe_only`), fingerprint check, `probe_all` skipped for `dedupe_only`.
- Walk: `WalkStream::new(&cfg.roots, &wp)` fed straight into `pipeline::run`; progress bar becomes a spinner with byte counter (no upfront total — spec §3).
- Report: print warm-skipped line; `index:` line unchanged (reads `stats.anchors`).
- Exit codes and signal handling untouched.

- [ ] **Step 4: Run the full suite**

Run: `cargo test --workspace && cargo clippy --workspace -- -D warnings`
Expected: all PASS; existing CLI tests (no `--hashfile`) unchanged and green.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -m "feat: --hashfile/--scan-only/--dedupe-only with parameter memory and warm-run reporting"
```

---

### Task 10: Documentation and final verification

**Files:**
- Modify: `README.md`, `docs/KNOWN-ISSUES.md`

- [ ] **Step 1: README**

Add a "The hashfile" section: what persists (anchors, file identity/stat, run parameters), warm-run behavior (stat + SELECT per file), the size figure (~400–500 MB per TiB of scanned data at defaults), `--hashfile`/`--scan-only`/`--dedupe-only`/`--dedup-jobs` flag rows in the options table, and a note that the file does not shrink without `VACUUM` (documented, not managed).

- [ ] **Step 2: KNOWN-ISSUES**

Delete the two retired entries — "The index is unbounded" (Deliberate limitations) and "No index bound, no `--max-index`" (Known issues) — per that file's own rule (entries stay only while the behavior holds). Add nothing in their place; the hashfile section of README covers the new behavior. All other entries stand.

- [ ] **Step 3: Full verification**

Run: `cargo test --workspace && cargo clippy --workspace -- -D warnings && cargo build --release`
Expected: green, clean.

Manual (live btrfs, from README's smoke procedure): two independent identical 8 MiB files → fused run → convergence + `shared` flag + checksums; second run → fully warm; Ctrl-C mid-hash → rerun completes; `scan-only` + `dedupe-only` as two invocations → same result. The user runs these by hand on real btrfs; the executor lists the exact commands in the final report.

- [ ] **Step 4: Commit**

```bash
git add -A
git commit -m "docs: hashfile usage, warm runs, and retired known-issues"
```
