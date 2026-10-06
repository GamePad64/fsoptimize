//! The optional shared-hashfile cache (spec §2.3): files already processed
//! and unchanged since are skipped without a single read.
//!
//! Ownership: fsparse owns exactly one table (`sparse_seen`) and one meta
//! key (`sparse.run_epoch`) in the shared hashfile. It never deletes
//! `files` rows and never writes `dedup.*` keys. A dedup-side purge may
//! cascade our rows away — an accepted degradation to re-read, never to
//! wrongness.

use std::path::Path;
use std::sync::Arc;

use fs_core::db::Db;
use fs_core::id::FileId;

/// The `files.status` value meaning "finished": fsdedup's contract (0 is
/// what a run in flight writes; only 1 may be trusted).
const STATUS_DONE: i64 = 1;

/// Whether the pipeline must process a file or may skip it unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The files row is done and matches size + mtime_ns exactly, and
    /// fsparse has processed this file before: skip unread.
    Warm,
    /// Anything else — no row, changed stat, stale status, never processed.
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
        db.pub_conn().execute_batch(
            "CREATE TABLE IF NOT EXISTS sparse_seen (
                 file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
                 epoch   INTEGER NOT NULL
             )",
        )?;
        Ok(Cache { db })
    }

    /// Read access for callers that need the rest of the shared database.
    pub fn db(&self) -> &Db {
        &self.db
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

    /// Warm only when the files row says "done" and matches size +
    /// mtime_ns exactly AND fsparse has processed this file before. A
    /// missing `files` row is a Process: `record` creates the identity so
    /// the FK exists.
    pub fn check(&self, id: FileId, size: u64, mtime_ns: i64) -> rusqlite::Result<Verdict> {
        let Some(st) = self.db.lookup(id)? else {
            return Ok(Verdict::Process);
        };
        if st.status != STATUS_DONE || st.size != size as i64 || st.mtime_ns != mtime_ns {
            return Ok(Verdict::Process);
        }
        let seen: rusqlite::Result<i64> = self.db.pub_conn().query_row(
            "SELECT epoch FROM sparse_seen WHERE file_id = ?1",
            [st.file_id],
            |r| r.get(0),
        );
        match seen {
            Ok(_) => Ok(Verdict::Warm),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Verdict::Process),
            Err(e) => Err(e),
        }
    }

    /// Records a processed file: upserts the identity (first sight
    /// included) and stamps the epoch, in that order — the FK needs the
    /// `files` row to exist.
    pub fn record(
        &self,
        id: FileId,
        path: &str,
        size: u64,
        mtime_ns: i64,
        epoch: i64,
    ) -> rusqlite::Result<()> {
        self.db.upsert_file(id, path, size, mtime_ns, STATUS_DONE)?;
        self.db.pub_conn().execute(
            "INSERT INTO sparse_seen (file_id, epoch)
             SELECT id, ?3 FROM files WHERE dev = ?1 AND ino = ?2
             ON CONFLICT(file_id) DO UPDATE SET epoch = excluded.epoch",
            rusqlite::params![id.dev as i64, id.ino as i64, epoch],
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

    use fs_core::id::FileId;

    fn cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::open(&dir.path().join("h.db")).expect("a fresh cache opens");
        (dir, c)
    }

    fn fid(ino: u64) -> FileId {
        FileId { dev: 1, ino }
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
    fn reprocess_on_stale_status_rows() {
        // A row that does not say "done" must not be warm even with a
        // matching stat: status 0 is what a crashed or concurrent writer
        // leaves behind (fsdedup's status contract).
        let (_dir, c) = cache();
        c.record(fid(12), "/a", 100, 1000, 1).unwrap();
        c.db().upsert_file(fid(12), "/a", 100, 1000, 0).unwrap();
        assert_eq!(c.check(fid(12), 100, 1000).unwrap(), Verdict::Process);
    }

    #[test]
    fn missing_files_row_means_process_then_record_creates_it() {
        let (_dir, c) = cache();
        assert_eq!(c.check(fid(13), 100, 1000).unwrap(), Verdict::Process);
        c.record(fid(13), "/a", 100, 1000, 1).unwrap();
        // The identity was upserted so the FK exists; the second check is
        // warm.
        assert!(c.db().lookup(fid(13)).unwrap().is_some());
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
        // sparse_seen row with it. The next check must degrade to Process,
        // never error (plan global constraints).
        let (_dir, c) = cache();
        c.record(fid(16), "/a", 100, 1000, 1).unwrap();
        assert_eq!(c.check(fid(16), 100, 1000).unwrap(), Verdict::Warm);

        let file_id = c.db().lookup(fid(16)).unwrap().unwrap().file_id;
        c.db()
            .pub_conn()
            .execute("DELETE FROM files WHERE id = ?1", [file_id])
            .unwrap();
        assert_eq!(c.check(fid(16), 100, 1000).unwrap(), Verdict::Process);

        // Recording again recreates both rows.
        c.record(fid(16), "/a", 100, 1000, 1).unwrap();
        assert_eq!(c.check(fid(16), 100, 1000).unwrap(), Verdict::Warm);
    }

    #[test]
    fn epoch_bumps_are_monotonic() {
        let (_dir, c) = cache();
        let e1 = c.next_epoch().unwrap();
        let e2 = c.next_epoch().unwrap();
        assert_eq!(e2, e1 + 1);
    }
}
