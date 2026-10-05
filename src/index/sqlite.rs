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
    conn: Mutex<Connection>,
}

impl SqliteIndex {
    pub fn new(db: Arc<Db>) -> rusqlite::Result<Self> {
        let conn = Connection::open(db.path())?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(Self { conn: Mutex::new(conn) })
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
        let conn = self.conn.lock().unwrap();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FileRef;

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
        let (_d, db, ix) = idx();
        db.upsert_file(FileId { dev: 1, ino: 1 }, "/f1", 0, 0, 0).unwrap();
        assert!(ix.insert_or_get(42, loc(1, 1, 0)).is_none());
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/f2", 0, 0, 0).unwrap();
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
            db.upsert_file(FileId { dev: 1, ino: 1 }, "/f1", 0, 0, 0).unwrap();
            let _ = ix.insert_or_get(7, loc(1, 1, 4096));
        }
        let db = Arc::new(Db::open(&path).unwrap());
        let ix = SqliteIndex::new(Arc::clone(&db)).unwrap();
        db.upsert_file(FileId { dev: 1, ino: 9 }, "/f9", 0, 0, 0).unwrap();
        let prev = ix.insert_or_get(7, loc(1, 9, 0)).unwrap();
        assert_eq!((prev.file.id.ino, prev.offset), (1, 4096));
    }

    #[test]
    fn concurrent_threads_agree_on_one_owner() {
        let (_d, db, ix) = idx();
        for ino in 1..=8u64 {
            db.upsert_file(FileId { dev: 1, ino }, &format!("/f{ino}"), 0, 0, 0)
                .unwrap();
        }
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
        db.upsert_file(FileId { dev: 1, ino: 2 }, "/f2", 0, 0, 0).unwrap();
        assert!(ix.insert_or_get(5, loc(1, 2, 0)).is_none()); // file 2 now owns it
        let prev = ix.insert_or_get(5, loc(1, 1, 0)).unwrap();
        assert_eq!(prev.file.id.ino, 2);
    }
}
