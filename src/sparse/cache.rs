//! The optional shared-hashfile cache (spec §2.3): files already processed
//! and unchanged since are skipped without a single read.
//!
//! Ownership: fsparse owns exactly one table (`sparse_seen`) and its
//! `sparse.*` meta keys. `sparse_seen` carries fsparse's OWN stat — the
//! shared `files` row belongs to the dedup tool's contract, and fsparse
//! must not mask it. When dedup purges a `files` row — including an
//! identity row that fsparse itself created for a file dedup never saw
//! (such a row sits at the DEFAULT `last_seen_run = 0`, so dedup's very
//! next end-of-run purge reaps it) — the FK cascade takes our cache row
//! with it. That is an accepted degradation to re-read, never to
//! wrongness.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use crate::core::db::Db;
use crate::core::id::FileId;

/// The schema version of `sparse_seen`. A mismatch on open drops and
/// rebuilds the table: it is a disposable cache, and rebuild-from-zero is
/// always safe.
const SCHEMA_VERSION: &str = "1";

/// Whether the pipeline must process a file or may skip it unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// fsparse has processed this file before and its own stat still
    /// matches: skip unread.
    Warm,
    /// Anything else — no row, changed stat, never processed.
    Process,
}

/// fsparse's view of the shared hashfile. Cheap to share: the connection
/// lives behind fs-core's mutex.
pub struct Cache {
    db: Arc<Db>,
}

impl Cache {
    /// Opens (or creates) the hashfile and makes sure fsparse's table
    /// exists. The FK cascade is the ownership boundary: when dedup purges
    /// a `files` row, our cache rows go with it, degrading to re-read.
    pub fn open(path: &Path) -> rusqlite::Result<Cache> {
        let db = Arc::new(Db::open(path)?);
        // Schema guard: a table written by another fsparse version is
        // dropped and rebuilt — never interpreted.
        if db.get_meta("sparse.schema_version")?.as_deref() != Some(SCHEMA_VERSION) {
            db.pub_conn().execute_batch(
                "DROP TABLE IF EXISTS sparse_seen;
                 CREATE TABLE sparse_seen (
                     file_id  INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
                     size     INTEGER NOT NULL,
                     mtime_ns INTEGER NOT NULL,
                     epoch    INTEGER NOT NULL
                 );",
            )?;
            db.set_meta("sparse.schema_version", SCHEMA_VERSION)?;
        }
        Ok(Cache { db })
    }

    /// Read access for callers that need the rest of the shared database.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Whether a dry run may consult this hashfile. Opening a cache for
    /// real writes — `Db::open` sets WAL on the database and the schema
    /// guard DROPs/reCREATEs `sparse_seen` on a version mismatch — so a
    /// dry run, which must not write at all, may only consult a hashfile
    /// already verifiably at fsparse's schema. The check is read-only; a
    /// file that cannot be read as our database (missing, garbage, a
    /// foreign schema, a hot WAL a read-only connection cannot join)
    /// answers false, and the run goes on cacheless.
    pub fn dry_run_usable(path: &Path) -> bool {
        let conn = match rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) {
            Ok(conn) => conn,
            Err(_) => return false,
        };
        conn.query_row(
            "SELECT value FROM meta WHERE key = 'sparse.schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .map(|v| v == SCHEMA_VERSION)
        .unwrap_or(false)
    }

    /// This run's epoch: one bump per run, stamped into every record.
    /// `purge_stale` uses it to forget files that left the walk scope.
    pub fn next_epoch(&self) -> rusqlite::Result<i64> {
        let next = self
            .db
            .get_meta("sparse.run_epoch")?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
            + 1;
        self.db.set_meta("sparse.run_epoch", &next.to_string())?;
        Ok(next)
    }

    /// Warm only when fsparse's OWN record matches size + mtime_ns
    /// exactly. The shared `files` row — including its status — is the
    /// dedup tool's contract and plays no part here; the join through it
    /// only translates (dev, ino) into the row id, and when dedup purges
    /// the identity, the cascade takes our row with it (a Process, not an
    /// error).
    pub fn check(&self, id: FileId, size: u64, mtime_ns: i64) -> rusqlite::Result<Verdict> {
        let seen: rusqlite::Result<(i64, i64)> = self.db.pub_conn().query_row(
            "SELECT s.size, s.mtime_ns
             FROM sparse_seen s JOIN files f ON f.id = s.file_id
             WHERE f.dev = ?1 AND f.ino = ?2",
            [id.dev as i64, id.ino as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        );
        match seen {
            Ok((seen_size, seen_mtime)) if seen_size == size as i64 && seen_mtime == mtime_ns => {
                Ok(Verdict::Warm)
            }
            Ok(_) => Ok(Verdict::Process),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Verdict::Process),
            Err(e) => Err(e),
        }
    }

    /// Records a processed file. The shared `files` row is created only
    /// when MISSING, with `status` left at its DEFAULT 0 and never
    /// otherwise touched: that row belongs to the dedup tool's contract,
    /// and masking it would silently degrade the sibling's incremental
    /// filter. fsparse's own stat lives in `sparse_seen`.
    pub fn record(
        &self,
        id: FileId,
        path: &str,
        size: u64,
        mtime_ns: i64,
        epoch: i64,
    ) -> rusqlite::Result<()> {
        let conn = self.db.pub_conn();
        conn.execute(
            "INSERT INTO files (dev, ino, path, size, mtime_ns)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE NOT EXISTS (SELECT 1 FROM files WHERE dev = ?1 AND ino = ?2)",
            rusqlite::params![id.dev as i64, id.ino as i64, path, size as i64, mtime_ns],
        )?;
        conn.execute(
            "INSERT INTO sparse_seen (file_id, size, mtime_ns, epoch)
             SELECT id, ?3, ?4, ?5 FROM files WHERE dev = ?1 AND ino = ?2
             ON CONFLICT(file_id) DO UPDATE SET
                 size = excluded.size,
                 mtime_ns = excluded.mtime_ns,
                 epoch = excluded.epoch",
            rusqlite::params![id.dev as i64, id.ino as i64, size as i64, mtime_ns, epoch],
        )?;
        Ok(())
    }

    /// Forgets fsparse's own rows for files not seen this run (their epoch
    /// is behind). Only `sparse_seen` is touched — `files` belongs to
    /// dedup, and fsparse never deletes from it.
    pub fn purge_stale(&self, current: i64) -> rusqlite::Result<usize> {
        self.db
            .pub_conn()
            .execute("DELETE FROM sparse_seen WHERE epoch < ?1", [current])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::core::id::FileId;

    fn cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::open(&dir.path().join("h.db")).expect("a fresh cache opens");
        (dir, c)
    }

    fn fid(ino: u64) -> FileId {
        FileId { dev: 1, ino }
    }

    #[test]
    fn a_dry_run_may_only_use_a_hashfile_already_at_our_schema() {
        // A dry run must not write. Db::open sets WAL on the database and
        // the schema guard DROPs/reCREATEs sparse_seen on a mismatch — so
        // a hashfile that is not verifiably already at fsparse's schema
        // means cacheless for a dry run (Task 5 re-review routing).
        let dir = tempfile::tempdir().unwrap();

        // A dedup-created hashfile: fs-core migrations only — no
        // sparse.schema_version stamped yet.
        let dedup_path = dir.path().join("dedup.db");
        let _dedup = crate::core::db::Db::open(&dedup_path).unwrap();
        assert!(
            !Cache::dry_run_usable(&dedup_path),
            "no sparse.schema_version: opening it would run the schema guard, i.e. write"
        );

        // After fsparse opened it once, the version is stamped and a dry
        // run may consult it.
        let cache = Cache::open(&dedup_path).unwrap();
        cache.next_epoch().unwrap();
        assert!(Cache::dry_run_usable(&dedup_path));

        // Not a database at all.
        let garbage = dir.path().join("garbage.db");
        std::fs::write(&garbage, b"not a database").unwrap();
        assert!(!Cache::dry_run_usable(&garbage));

        // Missing file (covered again by main's own guard, but the probe
        // must answer false, not error).
        assert!(!Cache::dry_run_usable(&dir.path().join("absent.db")));
    }

    #[test]
    fn warm_skip_on_unchanged_stat() {
        let (_dir, c) = cache();
        c.record(fid(10), "/a", 100, 1000, 1).unwrap();
        assert_eq!(c.check(fid(10), 100, 1000).unwrap(), Verdict::Warm);
    }

    #[test]
    fn reprocess_on_size_or_mtime_change() {
        let (_dir, c) = cache();
        c.record(fid(11), "/a", 100, 1000, 1).unwrap();
        assert_eq!(
            c.check(fid(11), 200, 1000).unwrap(),
            Verdict::Process,
            "size changed"
        );
        assert_eq!(
            c.check(fid(11), 100, 2000).unwrap(),
            Verdict::Process,
            "mtime changed"
        );
    }

    #[test]
    fn the_shared_files_row_is_never_masked() {
        // THE ownership rule: dedup's row — its stat and its status — is
        // none of fsparse's business. record() must not touch an existing
        // row.
        let (_dir, c) = cache();
        c.db()
            .upsert_file(fid(20), "/dedup-view", 999, 5000, 1)
            .unwrap();
        c.record(fid(20), "/fsparse-view", 100, 1000, 1).unwrap();

        let st = c.db().lookup(fid(20)).unwrap().unwrap();
        assert_eq!(
            (st.size, st.mtime_ns, st.status),
            (999, 5000, 1),
            "record must not overwrite the sibling's stat or status"
        );

        // Warm is decided by sparse_seen's own stat, not by the files row.
        assert_eq!(c.check(fid(20), 100, 1000).unwrap(), Verdict::Warm);
        assert_eq!(
            c.check(fid(20), 999, 5000).unwrap(),
            Verdict::Process,
            "a stat that does not match OUR record is a Process, whatever the shared row says"
        );
    }

    #[test]
    fn the_shared_files_row_status_is_irrelevant_to_warmth() {
        // Status 0 is what a crashed dedup run leaves behind; it must not
        // make fsparse re-read a file it has itself already processed —
        // and record() must not "fix" the status either.
        let (_dir, c) = cache();
        c.db().upsert_file(fid(21), "/a", 100, 1000, 0).unwrap();
        c.record(fid(21), "/a", 100, 1000, 1).unwrap();
        assert_eq!(
            c.db().lookup(fid(21)).unwrap().unwrap().status,
            0,
            "record must not write a status into the shared row"
        );
        assert_eq!(c.check(fid(21), 100, 1000).unwrap(), Verdict::Warm);
    }

    #[test]
    fn missing_files_row_means_process_then_record_creates_it() {
        let (_dir, c) = cache();
        assert_eq!(c.check(fid(13), 100, 1000).unwrap(), Verdict::Process);
        c.record(fid(13), "/a", 100, 1000, 1).unwrap();
        // The identity was created with status at its DEFAULT (0): fsparse
        // never writes "done" into the shared row — that word belongs to
        // dedup.
        assert_eq!(c.db().lookup(fid(13)).unwrap().unwrap().status, 0);
        assert_eq!(c.check(fid(13), 100, 1000).unwrap(), Verdict::Warm);
    }

    #[test]
    fn never_processed_means_process() {
        // The files row exists (dedup hashed this file) but fsparse never
        // processed it: Process, not Warm.
        let (_dir, c) = cache();
        c.db().upsert_file(fid(14), "/a", 100, 1000, 1).unwrap();
        assert_eq!(c.check(fid(14), 100, 1000).unwrap(), Verdict::Process);
    }

    #[test]
    fn purge_removes_only_older_epochs() {
        let (_dir, c) = cache();
        c.record(fid(15), "/a", 100, 1000, 1).unwrap();
        c.purge_stale(2).unwrap();
        assert_eq!(
            c.check(fid(15), 100, 1000).unwrap(),
            Verdict::Process,
            "epoch 1 < 2 is stale"
        );
        c.record(fid(15), "/a", 100, 1000, 2).unwrap();
        c.purge_stale(2).unwrap();
        assert_eq!(
            c.check(fid(15), 100, 1000).unwrap(),
            Verdict::Warm,
            "the current epoch survives the purge"
        );
    }

    #[test]
    fn dedup_purge_cascade_degrades_to_process() {
        // When dedup purges the files row, the FK cascade takes our
        // sparse_seen row with it — assert the row is REALLY gone, not
        // just that the check degrades. The next check must be Process,
        // never error (plan global constraints).
        let (_dir, c) = cache();
        c.record(fid(16), "/a", 100, 1000, 1).unwrap();
        assert_eq!(c.check(fid(16), 100, 1000).unwrap(), Verdict::Warm);

        let file_id = c.db().lookup(fid(16)).unwrap().unwrap().file_id;
        c.db()
            .pub_conn()
            .execute("DELETE FROM files WHERE id = ?1", [file_id])
            .unwrap();
        let rows: i64 = c
            .db()
            .pub_conn()
            .query_row("SELECT COUNT(*) FROM sparse_seen", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 0,
            "the FK cascade must take our row with the identity"
        );
        assert_eq!(c.check(fid(16), 100, 1000).unwrap(), Verdict::Process);

        // Recording again recreates both rows.
        c.record(fid(16), "/a", 100, 1000, 1).unwrap();
        assert_eq!(c.check(fid(16), 100, 1000).unwrap(), Verdict::Warm);
    }

    #[test]
    fn a_schema_mismatch_rebuilds_the_table() {
        // sparse_seen is a disposable cache: a version other than the
        // current one means drop and rebuild, never merge.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("h.db");
        {
            let c = Cache::open(&db_path).unwrap();
            c.record(fid(30), "/old", 1, 1, 1).unwrap();
        }
        let c = Cache::open(&db_path).unwrap();
        c.db().set_meta("sparse.schema_version", "999").unwrap();
        drop(c);

        let c = Cache::open(&db_path).unwrap();
        assert_eq!(
            c.check(fid(30), 1, 1).unwrap(),
            Verdict::Process,
            "the foreign-shape cache was rebuilt away"
        );
        assert_eq!(
            c.db().get_meta("sparse.schema_version").unwrap().as_deref(),
            Some(SCHEMA_VERSION)
        );
    }

    #[test]
    fn epoch_bumps_are_monotonic() {
        let (_dir, c) = cache();
        let e1 = c.next_epoch().unwrap();
        let e2 = c.next_epoch().unwrap();
        assert_eq!(e2, e1 + 1);
    }
}
