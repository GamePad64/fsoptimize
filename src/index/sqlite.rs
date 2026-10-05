//! SQLite-backed anchor index with a pending window.
//!
//! A hash has exactly one owner, decided before any commit lands: claims go
//! into `pending` (shared across worker threads) and are queued to the
//! single writer thread, whose `on_commit` callback evicts entries as their
//! rows land. Reads run on per-thread read-only connections; WAL lets them
//! run beside the writer without locks.
//!
//! Database errors are fatal here. `insert_or_get` returning `None` means
//! "you own this hash" upstream, so a broken database must never masquerade
//! as an empty index (Task 4 review: no phantom ownership). The anchors
//! table is created by the canonical migration list (fs-core), not here.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use rusqlite::{Connection, OpenFlags};

use fs_core::db::{Db, DbWriter, Write};
use fs_core::id::FileId;

use crate::index::Index;
use crate::types::{FileRef, Location};

/// Read-only connections, one per worker thread, opened on first use and
/// kept for the thread's lifetime.
struct ReaderPool {
    path: PathBuf,
}

impl ReaderPool {
    fn new(path: &Path) -> Self {
        Self { path: path.to_path_buf() }
    }

    fn open(&self) -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        Ok(conn)
    }

    /// Runs `f` on this thread's connection, opening it if this is the
    /// thread's first query.
    fn with_reader<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        thread_local! {
            static READER: RefCell<Option<Connection>> = const { RefCell::new(None) };
        }
        READER.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(self.open()?);
            }
            f(slot.as_ref().expect("reader was just initialized"))
        })
    }
}

pub struct SqliteIndex {
    /// Uncommitted ownership claims: an entry means a thread claimed this
    /// hash and its anchor row is queued or not yet committed. The writer's
    /// eviction callback removes entries as their rows land, so this window
    /// stays bounded by actual in-flight work.
    pending: Arc<DashMap<u64, Location>>,
    writer: Arc<DbWriter>,
    readers: ReaderPool,
}

impl SqliteIndex {
    /// The `Db` handle is borrowed for its path only: the connection lives
    /// with the writer thread, and this index never touches it again.
    pub fn new(
        db: Arc<Db>,
        writer: Arc<DbWriter>,
        pending: Arc<DashMap<u64, Location>>,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            pending,
            writer,
            readers: ReaderPool::new(db.path()),
        })
    }

    /// Returns the committed owner of `hash`, if any. Errors are fatal:
    /// `None` is a meaningful answer ("no committed owner"), so a failed
    /// query must panic with context instead of producing one.
    fn lookup_committed(&self, hash: u64) -> Option<Location> {
        match self.readers.with_reader(|conn| {
            conn.query_row(
                "SELECT f.dev, f.ino, f.path, a.offset
                 FROM anchors a JOIN files f ON f.id = a.file_id
                 WHERE a.hash = ?1",
                rusqlite::params![hash as i64],
                |r| {
                    Ok(Location {
                        file: FileRef::new(
                            FileId {
                                dev: r.get::<_, i64>(0)? as u64,
                                ino: r.get::<_, i64>(1)? as u64,
                            },
                            r.get::<_, String>(2)?,
                        ),
                        offset: r.get::<_, i64>(3)? as u64,
                    })
                },
            )
        }) {
            Ok(loc) => Some(loc),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => panic!("sqlite index: committed lookup of hash {hash} failed: {e}"),
        }
    }
}

impl Index for SqliteIndex {
    fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location> {
        match self.pending.entry(hash) {
            Entry::Occupied(e) => {
                // Prefer the committed owner when one is visible: a pending
                // entry can be transient — a claim that lost (or will lose)
                // the committed-row race and is about to be evicted. Without
                // this check two losers could report different owners (one
                // the transient claim, one the committed row). Only when no
                // committed row exists do we fall back to the pending claim,
                // which every concurrent loser then sees identically.
                if let Some(prev) = self.lookup_committed(hash) {
                    return Some(prev);
                }
                Some(e.get().clone())
            }
            Entry::Vacant(e) => {
                e.insert(loc.clone());
                // Committed row check AFTER taking the pending slot: if a
                // commit lands between the SELECT and now, the INSERT OR
                // IGNORE at the writer keeps exactly one committed owner
                // (documented residual race, same class as
                // dedup_race_with_multiple_jobs_stays_bounded).
                if let Some(prev) = self.lookup_committed(hash) {
                    self.pending.remove(&hash);
                    return Some(prev);
                }
                self.writer.send(Write::Anchor {
                    hash,
                    id: loc.file.id,
                    path: loc.file.path.to_string_lossy().into_owned(),
                    offset: loc.offset,
                });
                None
            }
        }
    }

    fn len(&self) -> usize {
        let committed = self
            .readers
            .with_reader(|conn| {
                conn.query_row("SELECT COUNT(*) FROM anchors", [], |r| {
                    r.get::<_, i64>(0)
                })
            })
            .unwrap_or_else(|e| panic!("sqlite index: anchor count failed: {e}"));
        self.pending.len() + committed as usize
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dashmap::DashMap;
    use fs_core::db::{Db, DbWriter, Write};
    use fs_core::id::FileId;

    use super::*;
    use crate::types::FileRef;

    /// Writer + pending window wired together: the eviction closure is the
    /// one the pipeline will pass in Task 7 (remove committed anchor hashes
    /// from the pending window).
    fn writer_with_eviction(
        db: &Arc<Db>,
        pending: &Arc<DashMap<u64, Location>>,
    ) -> Arc<DbWriter> {
        let pending = Arc::clone(pending);
        DbWriter::spawn(Arc::clone(db), Box::new(move |batch: &[Write]| {
            for msg in batch {
                if let Write::Anchor { hash, .. } = msg {
                    pending.remove(hash);
                }
            }
        }))
    }

    struct V2 {
        ix: SqliteIndex,
        w: Arc<DbWriter>,
    }

    /// Db + writer + pending window + index, with `files` rows for inos
    /// 1..=8 seeded so anchor FKs resolve (mirrors the v1 test pattern).
    fn idx_v2() -> (tempfile::TempDir, Arc<Db>, V2) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
        for ino in 1..=8u64 {
            db.upsert_file(FileId { dev: 1, ino }, &format!("/f{ino}"), 0, 0, 0)
                .unwrap();
        }
        let pending: Arc<DashMap<u64, Location>> = Arc::new(DashMap::new());
        let w = writer_with_eviction(&db, &pending);
        let ix = SqliteIndex::new(Arc::clone(&db), Arc::clone(&w), Arc::clone(&pending)).unwrap();
        (dir, db, V2 { ix, w })
    }

    fn loc(dev: u64, ino: u64, off: u64) -> Location {
        Location { file: FileRef::new(FileId { dev, ino }, format!("/f{ino}")), offset: off }
    }

    #[test]
    fn first_insert_owns_and_second_sees_it() {
        let (_d, _db, v) = idx_v2();
        assert!(v.ix.insert_or_get(42, loc(1, 1, 0)).is_none());
        let prev = v.ix.insert_or_get(42, loc(1, 2, 8192)).unwrap();
        assert_eq!((prev.file.id.ino, prev.offset), (1, 0));
        v.w.flush();
    }

    #[test]
    fn ownership_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        {
            let db = Arc::new(Db::open(&path).unwrap());
            db.upsert_file(FileId { dev: 1, ino: 1 }, "/f1", 0, 0, 0).unwrap();
            let pending: Arc<DashMap<u64, Location>> = Arc::new(DashMap::new());
            let w = writer_with_eviction(&db, &pending);
            let ix = SqliteIndex::new(Arc::clone(&db), Arc::clone(&w), pending).unwrap();
            let _ = ix.insert_or_get(7, loc(1, 1, 4096));
            // Durability: the anchor must be committed before the run ends.
            w.flush();
        }
        let db = Arc::new(Db::open(&path).unwrap());
        db.upsert_file(FileId { dev: 1, ino: 9 }, "/f9", 0, 0, 0).unwrap();
        let pending: Arc<DashMap<u64, Location>> = Arc::new(DashMap::new());
        let w = writer_with_eviction(&db, &pending);
        let ix = SqliteIndex::new(Arc::clone(&db), Arc::clone(&w), pending).unwrap();
        let prev = ix.insert_or_get(7, loc(1, 9, 0)).unwrap();
        assert_eq!((prev.file.id.ino, prev.offset), (1, 4096));
        w.flush();
    }

    #[test]
    fn concurrent_threads_agree_on_one_owner() {
        let (_d, _db, v) = idx_v2();
        let ix = Arc::new(v.ix);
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
        v.w.flush();
    }

    #[test]
    fn deleting_the_owner_file_frees_the_hash() {
        let (_d, db, v) = idx_v2();
        assert!(v.ix.insert_or_get(5, loc(1, 1, 0)).is_none());
        v.w.flush(); // file 1's anchor is committed
        // The owner file leaves the tree: this run no longer sees it, and
        // the end-of-walk purge takes its row — and, via the FK cascade,
        // its committed anchors with it. Seeded files are stamped as seen
        // in epoch 2; file 1 was last seen in epoch 1.
        for ino in 2..=8u64 {
            v.w.send(Write::TagSeen { id: FileId { dev: 1, ino }, epoch: 2 });
        }
        v.w.send(Write::TagSeen { id: FileId { dev: 1, ino: 1 }, epoch: 1 });
        v.w.flush();
        assert_eq!(db.purge_stale(2).unwrap(), 1);
        // The hash is claimable again and points at the new owner.
        assert!(v.ix.insert_or_get(5, loc(1, 2, 0)).is_none()); // file 2 now owns it
        let prev = v.ix.insert_or_get(5, loc(1, 1, 0)).unwrap();
        assert_eq!(prev.file.id.ino, 2);
        v.w.flush();
    }

    #[test]
    fn uncommitted_anchor_is_visible_to_other_threads() {
        let (_d, _db, writer) = idx_v2();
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
        let (_d, _db, v) = idx_v2();
        v.ix.insert_or_get(77, loc(1, 1, 0));
        v.w.flush(); // committed and evicted from the pending window
        assert!(v.ix.pending.is_empty(), "flush must evict committed entries");
        let prev = v.ix.insert_or_get(77, loc(1, 2, 0)).unwrap();
        assert_eq!(prev.file.id.ino, 1);
        v.w.flush();
    }

    #[test]
    fn index_and_writer_handles_are_send_sync() {
        // Binding requirement (Task 4 review): the index is shared across
        // pipeline worker threads (Index: Send + Sync); the writer handle
        // rides along inside it.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SqliteIndex>();
        assert_send_sync::<DbWriter>();
    }

    #[test]
    fn reader_db_errors_are_fatal_not_phantom_ownership() {
        // Binding requirement (Task 4 review): a reader database error must
        // never read as "no committed owner" — the v1 `.ok()?` paths turned
        // failures into `None`, making every caller claim the hash.
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
        let pending: Arc<DashMap<u64, Location>> = Arc::new(DashMap::new());
        let w = writer_with_eviction(&db, &pending);
        let ix = SqliteIndex {
            pending,
            writer: Arc::clone(&w),
            readers: ReaderPool::new(Path::new("/nonexistent/broken.db")),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ix.insert_or_get(5, loc(1, 1, 0))
        }));
        assert!(
            result.is_err(),
            "a broken reader database must panic, never return None (= ownership)"
        );
        w.flush();
    }
}
