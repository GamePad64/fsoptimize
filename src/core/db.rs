//! Shared database core: one SQLite file per tree, owned by fs-core.
//!
//! Layered ownership: `files` and `meta` live here; each tool adds its own
//! tables and namespaced meta keys. All connections set WAL, a busy timeout,
//! NORMAL sync and foreign keys — tools run serially per tree, so the busy
//! timeout only has to cover brief overlap.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use rusqlite::Connection;

use crate::core::id::FileId;

pub mod migrations;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub file_id: i64,
    pub size: i64,
    pub mtime_ns: i64,
    pub status: i64,
}

pub struct Db {
    /// The one connection for this database file, behind a Mutex: `Arc<T>`
    /// is only `Send` when `T: Sync`, and handles must cross thread
    /// boundaries (`DbWriter::spawn`, pipeline stages). The writer thread
    /// remains the only component that ever writes through it.
    pub(crate) conn: Mutex<Connection>,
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
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read-only use by fsdedup's SQL matcher: it derives candidate pairs
    /// from committed anchors and never writes. Holding the guard
    /// serializes with the writer thread, which takes the same lock for
    /// every batch — keep it across a query, never across a blocking
    /// operation.
    pub fn pub_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("db connection mutex poisoned")
    }

    pub fn lookup(&self, id: FileId) -> rusqlite::Result<Option<FileStat>> {
        let conn = self.conn.lock().expect("db connection mutex poisoned");
        let mut stmt = conn.prepare_cached(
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
        let conn = self.conn.lock().expect("db connection mutex poisoned");
        conn.execute(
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
        Ok(conn.changes() > 0)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("db connection mutex poisoned");
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> rusqlite::Result<Option<String>> {
        let conn = self.conn.lock().expect("db connection mutex poisoned");
        let mut stmt = conn.prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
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
        let conn = self.conn.lock().expect("db connection mutex poisoned");
        purge_stale_on(&conn, epoch)
    }

    /// Applies a batch of write intents inside one transaction, in
    /// submission order. Called only by the writer thread — `Db` keeps a
    /// single connection and the writer is the only writer through it.
    fn apply(&self, writes: &[Write]) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("db connection mutex poisoned");
        let tx = conn.unchecked_transaction()?;
        for w in writes {
            match w {
                Write::EnsureFile {
                    id,
                    path,
                    size,
                    mtime_ns,
                    epoch,
                } => {
                    // Purge-before-rehash: when the stored row's stat differs,
                    // its committed anchors describe content that no longer
                    // exists. Must read the old stat, so this runs before the
                    // upsert overwrites it.
                    tx.execute(
                        "DELETE FROM anchors
                         WHERE file_id IN (SELECT id FROM files
                                           WHERE dev = ?1 AND ino = ?2
                                             AND (size != ?3 OR mtime_ns != ?4))",
                        rusqlite::params![id.dev as i64, id.ino as i64, *size as i64, *mtime_ns],
                    )?;
                    // Upsert + run-epoch stamp in one statement. Distinct from
                    // `Db::upsert_file`, whose contract is the caller's exact
                    // values: EnsureFile always writes status 0 (a file is
                    // being hashed) and the run epoch into last_seen_run, so
                    // the end-of-walk purge keeps in-flight files.
                    tx.prepare_cached(
                        "INSERT INTO files(dev, ino, path, size, mtime_ns, status, last_seen_run)
                         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)
                         ON CONFLICT(dev, ino) DO UPDATE SET
                             path = excluded.path,
                             size = excluded.size,
                             mtime_ns = excluded.mtime_ns,
                             status = excluded.status,
                             last_seen_run = excluded.last_seen_run",
                    )?
                    .execute(rusqlite::params![
                        id.dev as i64,
                        id.ino as i64,
                        path,
                        *size as i64,
                        *mtime_ns,
                        *epoch
                    ])?;
                }
                Write::TagSeen { id, epoch } => {
                    tx.prepare_cached(
                        "UPDATE files SET last_seen_run = ?3 WHERE dev = ?1 AND ino = ?2",
                    )?
                    .execute(rusqlite::params![
                        id.dev as i64,
                        id.ino as i64,
                        *epoch
                    ])?;
                }
                Write::Anchor {
                    hash,
                    id,
                    path: _,
                    offset,
                } => {
                    // `path` rides along for the caller's bookkeeping; identity
                    // resolves through `files` by (dev, ino). PK conflict on
                    // hash means someone was first: ignore.
                    tx.prepare_cached(
                        "INSERT OR IGNORE INTO anchors(hash, file_id, offset)
                         SELECT ?1, id, ?4 FROM files WHERE dev = ?2 AND ino = ?3",
                    )?
                    .execute(rusqlite::params![
                        *hash as i64,
                        id.dev as i64,
                        id.ino as i64,
                        *offset as i64
                    ])?;
                }
                Write::FileDone { id } => {
                    tx.prepare_cached("UPDATE files SET status = 1 WHERE dev = ?1 AND ino = ?2")?
                        .execute(rusqlite::params![id.dev as i64, id.ino as i64])?;
                }
                Write::PurgeStale { epoch } => {
                    purge_stale_on(&tx, *epoch)?;
                }
            }
        }
        tx.commit()
    }

    pub fn paths(&self) -> rusqlite::Result<Vec<String>> {
        let conn = self.conn.lock().expect("db connection mutex poisoned");
        let mut stmt = conn.prepare("SELECT DISTINCT path FROM files")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }
}

/// One write intent. Pipeline stages produce these instead of touching the
/// database; the single writer thread applies them in submission order
/// inside batched transactions.
#[derive(Debug, Clone)]
pub enum Write {
    /// A file is about to be hashed: upsert the row with `status = 0` and
    /// stamp `last_seen_run = epoch` in the same statement — a file being
    /// hashed this run must survive this run's purge (an upsert alone leaves
    /// the column at DEFAULT 0). When the stored row's stat differs, the
    /// file's committed anchors are deleted first: their content no longer
    /// exists (spec: purge-before-rehash).
    EnsureFile {
        id: FileId,
        path: String,
        size: u64,
        mtime_ns: i64,
        epoch: i64,
    },
    /// The file was seen but is warm (no re-hash): stamp `last_seen_run`
    /// only, so the purge keeps it.
    TagSeen { id: FileId, epoch: i64 },
    /// An anchor occurrence: the block `hash` was found at `offset` of the
    /// file (dev, ino). The primary key (hash, file_id, offset) makes a
    /// re-anchor of the same block idempotent; ownership of a hash is the
    /// lowest rowid — the single writer applies in submission order, so
    /// insertion order == claim order. Every occurrence is recorded, not
    /// only the owner's: `--dedupe-only` pairs later occurrences against
    /// the first owner straight from these rows. `path` rides along for
    /// the caller's bookkeeping; the SQL resolves identity through
    /// `files` by (dev, ino).
    Anchor {
        hash: u64,
        id: FileId,
        path: String,
        offset: u64,
    },
    /// The file finished hashing: `status = 1`.
    FileDone { id: FileId },
    /// End-of-walk cleanup: delete rows — cascading their anchors — whose
    /// `last_seen_run` is older than `epoch`.
    PurgeStale { epoch: i64 },
}

/// Write intents allowed to sit in the channel before `send` blocks. The
/// bound is the backpressure: producers stall instead of growing RAM.
/// Public so fsdedup's channel-pressure regression test can fill the
/// channel to exactly this depth.
pub const WRITER_CHANNEL_CAP: usize = 65_536;
/// Write intents per transaction: amortizes fsync and statement setup.
const WRITER_BATCH: usize = 4096;
/// How long an idle writer waits before re-checking the channel. A pure
/// latency knob; correctness never depends on it firing.
const WRITER_IDLE: Duration = Duration::from_millis(500);
/// How long `flush` waits for its commit acknowledgement before declaring
/// the writer dead.
const FLUSH_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Internal: write intents and flush requests share one FIFO so a flush
/// can only be acknowledged after everything before it was applied.
enum Msg {
    W(Write),
    Flush,
}

/// Post-commit callback. Runs on the writer thread after each committed
/// batch, receiving exactly the writes that landed — strictly after the
/// transaction committed. The pipeline passes a closure that evicts
/// committed anchor hashes from its pending window.
pub type OnCommit = Box<dyn FnMut(&[Write]) + Send>;

/// The single database writer. One thread applies everything the other
/// threads send through a bounded channel. The `Db` connection it writes
/// through is serialized by the `Mutex` inside `Db` (that `Mutex` is what
/// makes `Arc<Db>` handles `Send + Sync` at all), and this thread is the
/// only component that ever writes.
///
/// Errors are fatal by contract: a failed batch panics the writer thread, and
/// the next `send` panics with "db writer thread died". A broken database
/// must take the run down, never silently drop writes.
pub struct DbWriter {
    /// `SyncSender` is `!Sync`; the `Mutex` is what makes `DbWriter` — and
    /// therefore every index handle shared across worker threads — `Sync`.
    /// Lock contention here *is* the backpressure.
    tx: Mutex<mpsc::SyncSender<Msg>>,
    ack_rx: Mutex<mpsc::Receiver<()>>,
}

impl DbWriter {
    /// Spawns the writer thread. `on_commit` runs on the writer thread after
    /// each committed batch, receiving exactly the batch that was committed —
    /// strictly after the transaction committed, never before.
    ///
    /// Dropping the returned handle disconnects the channel; the writer
    /// drains whatever is queued, then exits.
    pub fn spawn(db: Arc<Db>, mut on_commit: OnCommit) -> Arc<DbWriter> {
        let (tx, rx) = mpsc::sync_channel::<Msg>(WRITER_CHANNEL_CAP);
        let (ack, ack_rx) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("db-writer".into())
            .spawn(move || {
                let mut batch: Vec<Msg> = Vec::with_capacity(1024);
                loop {
                    batch.clear();
                    match rx.recv_timeout(WRITER_IDLE) {
                        Ok(m) => batch.push(m),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    while batch.len() < WRITER_BATCH {
                        match rx.try_recv() {
                            Ok(m) => batch.push(m),
                            Err(_) => break,
                        }
                    }
                    if batch.is_empty() {
                        continue;
                    }
                    // Flush markers are drained with the writes: a flush
                    // acks only after every write queued before it committed.
                    let mut flush_count = 0usize;
                    let writes: Vec<Write> = batch
                        .drain(..)
                        .filter_map(|m| match m {
                            Msg::W(w) => Some(w),
                            Msg::Flush => {
                                flush_count += 1;
                                None
                            }
                        })
                        .collect();
                    if !writes.is_empty() {
                        if let Err(e) = db.apply(&writes) {
                            panic!("db writer: batch of {} writes failed: {e}", writes.len());
                        }
                        on_commit(&writes);
                    }
                    for _ in 0..flush_count {
                        // The receiver lives in the DbWriter handle; it can
                        // only be gone after the handle was dropped, which
                        // also disconnected tx and ends this loop.
                        let _ = ack.send(());
                    }
                }
            })
            .expect("spawn db writer");
        Arc::new(DbWriter {
            tx: Mutex::new(tx),
            ack_rx: Mutex::new(ack_rx),
        })
    }

    /// Queues a write intent. Blocks while the channel is full — the natural
    /// backpressure that keeps the pending window and queue bounded.
    pub fn send(&self, w: Write) {
        self.tx
            .lock()
            .expect("db writer mutex poisoned")
            .send(Msg::W(w))
            .expect("db writer thread died");
    }

    /// Blocks until every message sent so far is committed and `on_commit`
    /// has run. Serialized by contract (one coordinator calls it); concurrent
    /// callers cannot hang, but each may return up to one batch of slack
    /// early, since acknowledgements are matched by count, not by ticket.
    pub fn flush(&self) {
        self.tx
            .lock()
            .expect("db writer mutex poisoned")
            .send(Msg::Flush)
            .expect("db writer thread died");
        self.ack_rx
            .lock()
            .expect("db writer mutex poisoned")
            .recv_timeout(FLUSH_ACK_TIMEOUT)
            .expect("db writer did not acknowledge flush in time");
    }
}

/// Shared purge SQL so the standalone helper and the writer's transaction
/// can never drift apart.
fn purge_stale_on(conn: &Connection, epoch: i64) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM files WHERE last_seen_run < ?1", [epoch])
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use super::*;
    use crate::core::id::FileId;

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("h.db")).unwrap();
        (dir, db)
    }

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
        writer.send(Write::EnsureFile {
            id,
            path: "/a".into(),
            size: 10,
            mtime_ns: 1,
            epoch: 3,
        });
        writer.send(Write::FileDone { id });
        writer.flush();
        rx_done.recv_timeout(Duration::from_secs(2)).unwrap();
        let st = db.lookup(id).unwrap().unwrap();
        assert_eq!(st.status, 1);
    }

    #[test]
    fn writer_purge_stale_runs_through_the_channel() {
        let (_d, db) = db();
        let db = Arc::new(db);
        let writer = DbWriter::spawn(Arc::clone(&db), Box::new(|_| {}));
        let id = FileId { dev: 1, ino: 1 };
        writer.send(Write::EnsureFile {
            id,
            path: "/a".into(),
            size: 10,
            mtime_ns: 1,
            epoch: 3,
        });
        writer.send(Write::TagSeen { id, epoch: 3 });
        writer.flush();
        writer.send(Write::PurgeStale { epoch: 2 });
        writer.flush();
        // 3 < 2 is false: a row stamped with this run's epoch must survive an
        // older epoch's purge. This also pins the EnsureFile stamp — without
        // it the row sits at DEFAULT 0 and the purge would delete it.
        assert!(
            db.lookup(id).unwrap().is_some(),
            "epoch 2 purge must keep the epoch-3 row (3 < 2 is false)"
        );
        writer.send(Write::PurgeStale { epoch: 4 });
        writer.flush();
        assert!(db.lookup(id).unwrap().is_none());
    }

    #[test]
    fn writer_ensure_file_stamps_epoch_and_purges_anchors_on_stat_change() {
        let (_d, db) = db();
        let db = Arc::new(db);
        let id = FileId { dev: 1, ino: 1 };
        // A committed anchor left over from an earlier run.
        db.upsert_file(id, "/a", 10, 1, 1).unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO anchors(hash, file_id, offset)
                 VALUES (7, (SELECT id FROM files WHERE dev = 1 AND ino = 1), 0)",
                [],
            )
            .unwrap();
        let writer = DbWriter::spawn(Arc::clone(&db), Box::new(|_| {}));
        // Same stat, new run: status resets to 0, epoch stamped, anchor kept.
        writer.send(Write::EnsureFile {
            id,
            path: "/a".into(),
            size: 10,
            mtime_ns: 1,
            epoch: 5,
        });
        writer.flush();
        let (seen, status): (i64, i64) = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT last_seen_run, status FROM files WHERE dev = 1 AND ino = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (seen, status),
            (5, 0),
            "EnsureFile stamps the run epoch and resets status"
        );
        let anchors: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM anchors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(anchors, 1, "unchanged stat keeps committed anchors");
        // Stat change: the old anchors describe content that no longer exists.
        writer.send(Write::EnsureFile {
            id,
            path: "/a".into(),
            size: 20,
            mtime_ns: 2,
            epoch: 5,
        });
        writer.flush();
        let anchors: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM anchors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            anchors, 0,
            "a stat change purges the file's committed anchors"
        );
    }

    #[test]
    fn purge_before_rehash_keeps_other_files_occurrences_of_a_shared_hash() {
        // Occurrence registry (Task 8 ruling): two files claim one hash; a
        // stat change on one must purge only ITS occurrences and leave the
        // co-claimant's row — the hash stays usable for the SQL matcher.
        // Under the v2 schema the second Anchor was a no-op, so this test
        // pins the v3 primary key as much as the purge scoping.
        let (_d, db) = db();
        let db = Arc::new(db);
        let writer = DbWriter::spawn(Arc::clone(&db), Box::new(|_| {}));
        let ida = FileId { dev: 1, ino: 1 };
        let idb = FileId { dev: 1, ino: 2 };
        writer.send(Write::EnsureFile {
            id: ida,
            path: "/a".into(),
            size: 10,
            mtime_ns: 1,
            epoch: 1,
        });
        writer.send(Write::Anchor {
            hash: 7,
            id: ida,
            path: "/a".into(),
            offset: 0,
        });
        writer.send(Write::EnsureFile {
            id: idb,
            path: "/b".into(),
            size: 10,
            mtime_ns: 1,
            epoch: 1,
        });
        writer.send(Write::Anchor {
            hash: 7,
            id: idb,
            path: "/b".into(),
            offset: 0,
        });
        writer.flush();
        let anchors: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM anchors WHERE hash = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(anchors, 2, "both occurrences of the shared hash are stored");

        // File b changed: its EnsureFile deletes b's occurrence only.
        writer.send(Write::EnsureFile {
            id: idb,
            path: "/b".into(),
            size: 20,
            mtime_ns: 2,
            epoch: 1,
        });
        writer.flush();
        let owner: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT f.ino FROM anchors a JOIN files f ON f.id = a.file_id
                 WHERE a.hash = 7",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            owner, 1,
            "the changed file's occurrence is purged, the co-claimant's survives \
             and remains the hash's owner (lowest rowid)"
        );
        // The changed file's row itself is upserted, not deleted.
        assert!(db.lookup(idb).unwrap().is_some());
    }

    #[test]
    fn on_commit_sees_committed_rows() {
        let (_d, db) = db();
        let db = Arc::new(db);
        // A separate connection: if on_commit ran before the transaction
        // committed, the row would not be visible through it yet.
        let reader = Mutex::new(
            rusqlite::Connection::open_with_flags(
                db.path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap(),
        );
        let (tx, rx) = mpsc::channel();
        let on_commit = Box::new(move |batch: &[Write]| {
            if let Some(Write::EnsureFile { id, .. }) = batch.first() {
                let rows: i64 = reader
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT COUNT(*) FROM files WHERE dev = ?1 AND ino = ?2",
                        rusqlite::params![id.dev as i64, id.ino as i64],
                        |r| r.get(0),
                    )
                    .unwrap();
                tx.send(rows).unwrap();
            }
        });
        let writer = DbWriter::spawn(Arc::clone(&db), on_commit);
        writer.send(Write::EnsureFile {
            id: FileId { dev: 1, ino: 1 },
            path: "/a".into(),
            size: 1,
            mtime_ns: 1,
            epoch: 1,
        });
        writer.flush();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            1,
            "on_commit must observe its own batch already committed"
        );
    }

    #[test]
    fn writer_handle_is_send_and_sync() {
        // Binding requirement (Task 4 review): the writer handle is shared
        // across pipeline worker threads, so it must be Sync, not just Send.
        // `Arc<Db>` must be Send too — it is what moves into the writer
        // thread — and Arc<T>: Send requires T: Sync.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DbWriter>();
        assert_send_sync::<Arc<DbWriter>>();
        assert_send_sync::<Arc<Db>>();
    }

    #[test]
    fn fresh_db_has_no_files_and_wal_mode() {
        let (_d, db) = db();
        assert_eq!(db.lookup(FileId { dev: 1, ino: 1 }).unwrap(), None);
        let mode: String = db
            .conn
            .lock()
            .unwrap()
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
        let conn = db.conn.lock().unwrap();
        conn.execute("UPDATE files SET last_seen_run = 1 WHERE ino = 1", [])
            .unwrap();
        conn.execute("UPDATE files SET last_seen_run = 5 WHERE ino = 2", [])
            .unwrap();
        // A tool table with a FK cascade proves referential wiring.
        conn.execute(
            "CREATE TABLE tool_rows (file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE)",
            [],
        ).unwrap();
        conn.execute("INSERT INTO tool_rows VALUES (1)", [])
            .unwrap();
        drop(conn);
        assert_eq!(db.purge_stale(5).unwrap(), 1);
        assert!(db.lookup(FileId { dev: 1, ino: 1 }).unwrap().is_none());
        assert!(db.lookup(FileId { dev: 1, ino: 2 }).unwrap().is_some());
        let left: i64 = db
            .conn
            .lock()
            .unwrap()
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
