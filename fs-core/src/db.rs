//! Shared database core: one SQLite file per tree, owned by fs-core.
//!
//! Layered ownership: `files` and `meta` live here; each tool adds its own
//! tables and namespaced meta keys. All connections set WAL, a busy timeout,
//! NORMAL sync and foreign keys — tools run serially per tree, so the busy
//! timeout only has to cover brief overlap.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::id::FileId;

pub mod migrations;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub file_id: i64,
    pub size: i64,
    pub mtime_ns: i64,
    pub status: i64,
}

pub struct Db {
    pub(crate) conn: Connection,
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
        migrations::to_latest(&mut conn)
            .map_err(|e| rusqlite::Error::InvalidParameterName(e.to_string()))?;
        Ok(Db {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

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

    /// Insert-or-update by (dev, ino); returns true when the statement wrote
    /// (inserted or updated).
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
            rusqlite::params![
                id.dev as i64,
                id.ino as i64,
                path,
                size as i64,
                mtime_ns,
                status
            ],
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
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
        let mut rows = stmt.query(rusqlite::params![key])?;
        match rows.next()? {
            None => Ok(None),
            Some(r) => Ok(Some(r.get(0)?)),
        }
    }

    pub fn run_epoch_bump(&self) -> rusqlite::Result<i64> {
        let next = self
            .get_meta("dedup.run_epoch")?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
            + 1;
        self.set_meta("dedup.run_epoch", &next.to_string())?;
        Ok(next)
    }

    pub fn purge_stale(&self, epoch: i64) -> rusqlite::Result<usize> {
        self.conn
            .execute("DELETE FROM files WHERE last_seen_run < ?1", [epoch])
    }

    pub fn paths(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT path FROM files")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::FileId;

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
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 100, 5, 1)
            .unwrap();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 100, 5, 1)
            .unwrap(); // idempotent
        let st = db.lookup(FileId { dev: 1, ino: 2 }).unwrap().unwrap();
        assert_eq!((st.size, st.mtime_ns, st.status), (100, 5, 1));
        assert_eq!(st.file_id, 1); // one row despite two upserts
    }

    #[test]
    fn upsert_stores_passed_stat_and_status() {
        let (_d, db) = db();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 100, 5, 1)
            .unwrap();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 200, 9, 0)
            .unwrap();
        let st = db.lookup(FileId { dev: 1, ino: 2 }).unwrap().unwrap();
        assert_eq!((st.size, st.mtime_ns, st.status), (200, 9, 0));
        assert_eq!(st.file_id, 1);
        // Honest reset semantics: the stored status is whatever the caller
        // passed, nothing more. The layer neither forces 0 nor preserves 1.
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 300, 11, 1)
            .unwrap();
        let st = db.lookup(FileId { dev: 1, ino: 2 }).unwrap().unwrap();
        assert_eq!((st.size, st.status), (300, 1));
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/a", 400, 13, 0)
            .unwrap();
        let st = db.lookup(FileId { dev: 1, ino: 2 }).unwrap().unwrap();
        assert_eq!((st.size, st.status), (400, 0));
    }

    #[test]
    fn meta_namespaces_are_independent() {
        let (_d, db) = db();
        db.set_meta("dedup.run_epoch", "7").unwrap();
        db.set_meta("sparse.run_epoch", "1").unwrap();
        assert_eq!(
            db.get_meta("dedup.run_epoch").unwrap().as_deref(),
            Some("7")
        );
        assert_eq!(
            db.get_meta("sparse.run_epoch").unwrap().as_deref(),
            Some("1")
        );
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
        db.upsert_file(FileId { dev: 1, ino: 1 }, "/old", 10, 1, 1)
            .unwrap();
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/new", 10, 1, 1)
            .unwrap();
        db.conn
            .execute("UPDATE files SET last_seen_run = 1 WHERE ino = 1", [])
            .unwrap();
        db.conn
            .execute("UPDATE files SET last_seen_run = 5 WHERE ino = 2", [])
            .unwrap();
        // A tool table with a FK cascade proves referential wiring.
        db.conn.execute(
            "CREATE TABLE tool_rows (file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE)",
            [],
        ).unwrap();
        db.conn
            .execute("INSERT INTO tool_rows VALUES (1)", [])
            .unwrap();
        assert_eq!(db.purge_stale(5).unwrap(), 1);
        assert!(db.lookup(FileId { dev: 1, ino: 1 }).unwrap().is_none());
        assert!(db.lookup(FileId { dev: 1, ino: 2 }).unwrap().is_some());
        let left: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tool_rows", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0, "cascade must remove dependent rows");
    }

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
        assert!(
            err.is_err(),
            "a newer schema must be refused, never silently recreated"
        );
    }
}
