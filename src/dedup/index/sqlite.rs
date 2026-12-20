//! SQLite-backed anchor index with a pending window.
//!
//! Ownership of a hash is decided before any commit lands: claims go into
//! `pending` (shared across worker threads) and are queued to the single
//! writer thread, whose `on_commit` callback evicts entries as their rows
//! land. Every claim is recorded, not only the owner's: the anchors table
//! is an occurrence registry (one row per hash, file, offset), because
//! `--dedupe-only` pairs later occurrences against the first owner straight
//! from committed rows. Committed ownership is the lowest rowid per hash —
//! the writer applies in submission order, so rowid order == claim order,
//! and the pending window's decision is what the database shows. Reads run
//! on per-thread read-only connections; WAL lets them run beside the writer
//! without locks.
//!
//! Database errors are fatal here. `insert_or_get` returning `None` means
//! "you own this hash" upstream, so a broken database must never masquerade
//! as an empty index (Task 4 review: no phantom ownership). The anchors
//! table is created by the canonical migration list (fs-core), not here.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use rusqlite::{Connection, OpenFlags};

use crate::core::db::{Db, DbWriter, Write};
use crate::core::id::FileId;

use crate::dedup::index::Index;
use crate::dedup::types::{FileRef, Location};

/// How long a concurrent claimant may wait for a pending claim's row to be
/// queued before declaring the claim's holder dead. A live holder reaches
/// its send within one channel enqueue; the ceiling only has to cover a
/// send parked on a full channel, which the writer actively drains — the
/// same order of time as the writer's own flush acknowledgement (30 s
/// there).
const CLAIM_SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// Read-only connections, one per worker thread, opened on first use and
/// kept for the thread's lifetime.
struct ReaderPool {
    path: PathBuf,
}

impl ReaderPool {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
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

/// An uncommitted ownership claim sitting in the pending window.
///
/// `sent` says whether the claim's anchor row was already queued to the
/// writer. It is what makes concurrent losers safe: a row may only be
/// queued after the claim's row — otherwise the loser's lower rowid would
/// move committed ownership — and "the claim was sent" is exactly the fact
/// a loser needs, checkable without holding any shard lock across a channel
/// send (the writer's `on_commit` eviction takes those same shard locks, so
/// a send under the lock could deadlock on a full channel).
pub struct PendingClaim {
    pub loc: Location,
    pub sent: bool,
}

pub struct SqliteIndex {
    /// Uncommitted ownership claims: an entry means a thread claimed this
    /// hash and its anchor row is queued or not yet committed. The writer's
    /// eviction callback removes entries as their rows land, so this window
    /// stays bounded by actual in-flight work.
    pending: Arc<DashMap<u64, PendingClaim>>,
    writer: Arc<DbWriter>,
    readers: ReaderPool,
}

impl SqliteIndex {
    /// The `Db` handle is borrowed for its path only: the connection lives
    /// with the writer thread, and this index never touches it again.
    pub fn new(
        db: Arc<Db>,
        writer: Arc<DbWriter>,
        pending: Arc<DashMap<u64, PendingClaim>>,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            pending,
            writer,
            readers: ReaderPool::new(db.path()),
        })
    }

    /// Returns the committed owner of `hash`, if any. The owner is the row
    /// with the lowest rowid: the writer is single-threaded FIFO, so rowid
    /// order == commit order == claim order, which keeps the answer
    /// deterministic even when several files' occurrences of the hash are
    /// committed. Cross-run shifts are acceptable by design — a re-hashed
    /// file's occurrences get fresh rowids, so "the owner" is just *a* file
    /// that verifiably holds this content, never an identity guarantee.
    /// Errors are fatal: `None` is a meaningful answer ("no committed
    /// owner"), so a failed query must panic with context instead of
    /// producing one.
    fn lookup_committed(&self, hash: u64) -> Option<Location> {
        match self.readers.with_reader(|conn| {
            conn.query_row(
                "SELECT f.dev, f.ino, f.path, a.offset
                 FROM anchors a JOIN files f ON f.id = a.file_id
                 WHERE a.hash = ?1
                 ORDER BY a.rowid
                 LIMIT 1",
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
        let deadline = Instant::now() + CLAIM_SEND_TIMEOUT;
        loop {
            match self.pending.entry(hash) {
                Entry::Occupied(e) => {
                    let claim = e.get();
                    if !claim.sent {
                        // The claim's row is not queued yet: queueing ours
                        // first would hand the loser's row the lower rowid
                        // and move committed ownership. The claim's send is
                        // one channel enqueue away — step aside (no lock
                        // held while yielding) and look again. The wait is
                        // bounded: a claim that is never sent means its
                        // holder died mid-insert, and spinning forever would
                        // hang the whole run while hiding the failure from
                        // the panic that caused it.
                        if Instant::now() >= deadline {
                            panic!(
                                "sqlite index: the pending claim for hash {hash} was never \
                                 queued to the writer; its claimant died mid-insert"
                            );
                        }
                        drop(e);
                        std::thread::yield_now();
                        continue;
                    }
                    let claim_loc = claim.loc.clone();
                    // Everything below this drop runs WITHOUT the shard
                    // lock: this call can park on a full writer channel, and
                    // the writer's `on_commit` eviction takes the same
                    // shards — holding the entry guard across the send would
                    // deadlock the writer exactly when duplicate-heavy
                    // hashing fills the channel (pinned by
                    // a_full_writer_channel_cannot_deadlock_the_occupied_path).
                    // The `sent` observation happened-before under the lock,
                    // so the ordering guarantee (the claim's rowid is already
                    // queued first) survives the early drop; nothing below
                    // reads the entry again.
                    drop(e);
                    // Prefer the committed owner when one is visible: a
                    // pending entry can be transient — a claim that lost (or
                    // will lose) the committed-row race and is about to be
                    // evicted. Without this check two losers could report
                    // different owners (one the transient claim, one the
                    // committed row). Only when no committed row exists do
                    // we fall back to the pending claim, which every
                    // concurrent loser then sees identically.
                    let owner = self.lookup_committed(hash).unwrap_or(claim_loc);
                    // Every claim is recorded, on every path — not only the
                    // owner's and not only the ones that raced a commit:
                    // dedupe-only pairs later occurrences against the first
                    // owner straight from committed rows, so an occurrence
                    // dropped here would be lost to that mode forever (a
                    // later run finds the files warm and never re-hashes
                    // them). The writer's INSERT OR IGNORE keys by (hash,
                    // file_id, offset), so a re-hash stays idempotent, and
                    // the `sent` gate keeps the owner's rowid first, so
                    // ownership does not move.
                    self.writer.send(Write::Anchor {
                        hash,
                        id: loc.file.id,
                        path: loc.file.path.to_string_lossy().into_owned(),
                        offset: loc.offset,
                    });
                    return Some(owner);
                }
                Entry::Vacant(e) => {
                    e.insert(PendingClaim {
                        loc: loc.clone(),
                        sent: false,
                    });
                    // `VacantEntry::insert` moves the shard lock into the
                    // returned `RefMut`, which drops here: like every send
                    // below, ours runs WITHOUT the shard lock — the writer's
                    // `on_commit` eviction takes the same shards, and a send
                    // blocking on a full channel under the lock would
                    // deadlock it.
                    let committed = self.lookup_committed(hash);
                    // Committed row check AFTER taking the pending slot but
                    // BEFORE the send: if our own row could commit first,
                    // this lookup would answer with our own location and a
                    // legitimate ownership would read as a pair against
                    // ourselves. If another file's owner row lands between
                    // the check and our send, the FIFO write order still
                    // puts our rowid after the owner's — ownership does not
                    // move (same residual-race class as
                    // dedup_race_with_multiple_jobs_stays_bounded).
                    self.writer.send(Write::Anchor {
                        hash,
                        id: loc.file.id,
                        path: loc.file.path.to_string_lossy().into_owned(),
                        offset: loc.offset,
                    });
                    // Our row is queued: only now may a concurrent loser
                    // queue its own (the `sent` gate above), and FIFO keeps
                    // our rowid first. The claim can be gone already — an
                    // earlier batch containing one of this hash's rows just
                    // committed and evicted it — in which case there is
                    // nothing to mark.
                    self.pending.entry(hash).and_modify(|c| c.sent = true);
                    return match committed {
                        // The committed owner keeps the hash; this claim
                        // stays recorded as a mere occurrence.
                        Some(prev) => {
                            self.pending.remove(&hash);
                            Some(prev)
                        }
                        None => None,
                    };
                }
            }
        }
    }

    fn len(&self) -> usize {
        let committed = self
            .readers
            .with_reader(|conn| {
                conn.query_row("SELECT COUNT(*) FROM anchors", [], |r| r.get::<_, i64>(0))
            })
            .unwrap_or_else(|e| panic!("sqlite index: anchor count failed: {e}"));
        self.pending.len() + committed as usize
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dashmap::DashMap;
    use crate::core::db::{Db, DbWriter, Write};
    use crate::core::id::FileId;

    use super::*;
    use crate::dedup::types::FileRef;

    /// Writer + pending window wired together: the eviction closure is the
    /// one the pipeline will pass in Task 7 (remove committed anchor hashes
    /// from the pending window).
    fn writer_with_eviction(
        db: &Arc<Db>,
        pending: &Arc<DashMap<u64, PendingClaim>>,
    ) -> Arc<DbWriter> {
        let pending = Arc::clone(pending);
        DbWriter::spawn(
            Arc::clone(db),
            Box::new(move |batch: &[Write]| {
                for msg in batch {
                    if let Write::Anchor { hash, .. } = msg {
                        pending.remove(hash);
                    }
                }
            }),
        )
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
        let pending: Arc<DashMap<u64, PendingClaim>> = Arc::new(DashMap::new());
        let w = writer_with_eviction(&db, &pending);
        let ix = SqliteIndex::new(Arc::clone(&db), Arc::clone(&w), Arc::clone(&pending)).unwrap();
        (dir, db, V2 { ix, w })
    }

    fn loc(dev: u64, ino: u64, off: u64) -> Location {
        Location {
            file: FileRef::new(FileId { dev, ino }, format!("/f{ino}")),
            offset: off,
        }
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
            db.upsert_file(FileId { dev: 1, ino: 1 }, "/f1", 0, 0, 0)
                .unwrap();
            let pending: Arc<DashMap<u64, PendingClaim>> = Arc::new(DashMap::new());
            let w = writer_with_eviction(&db, &pending);
            let ix = SqliteIndex::new(Arc::clone(&db), Arc::clone(&w), pending).unwrap();
            let _ = ix.insert_or_get(7, loc(1, 1, 4096));
            // Durability: the anchor must be committed before the run ends.
            w.flush();
        }
        let db = Arc::new(Db::open(&path).unwrap());
        db.upsert_file(FileId { dev: 1, ino: 9 }, "/f9", 0, 0, 0)
            .unwrap();
        let pending: Arc<DashMap<u64, PendingClaim>> = Arc::new(DashMap::new());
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
        let winners: std::collections::HashSet<u64> = results
            .iter()
            .filter_map(|r| r.as_ref().map(|l| l.file.id.ino))
            .collect();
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
            v.w.send(Write::TagSeen {
                id: FileId { dev: 1, ino },
                epoch: 2,
            });
        }
        v.w.send(Write::TagSeen {
            id: FileId { dev: 1, ino: 1 },
            epoch: 1,
        });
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
        let prev = h
            .join()
            .unwrap()
            .expect("pending entry must be visible before any commit");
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
        assert!(
            v.ix.pending.is_empty(),
            "flush must evict committed entries"
        );
        let prev = v.ix.insert_or_get(77, loc(1, 2, 0)).unwrap();
        assert_eq!(prev.file.id.ino, 1);
        v.w.flush();
    }

    #[test]
    fn a_losers_occurrence_is_recorded_for_the_sql_matcher() {
        // Task 8 ruling: the index records every anchor claim, not only the
        // owner's — `--dedupe-only` pairs later occurrences against the
        // first owner straight from committed rows, which needs those rows
        // to exist. Committed ownership stays with the lowest rowid.
        let (_d, db, v) = idx_v2();
        assert!(v.ix.insert_or_get(42, loc(1, 1, 0)).is_none());
        v.w.flush(); // the owner's row is committed
        let prev = v.ix.insert_or_get(42, loc(1, 2, 8192)).unwrap();
        assert_eq!(prev.file.id.ino, 1, "the committed owner keeps the hash");
        v.w.flush();

        let conn = db.pub_conn();
        let inos: Vec<i64> = conn
            .prepare(
                "SELECT f.ino FROM anchors a JOIN files f ON f.id = a.file_id
                 WHERE a.hash = 42 ORDER BY a.rowid",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        drop(conn);
        assert_eq!(
            inos,
            vec![1, 2],
            "the loser's occurrence is stored after the owner's, in claim order"
        );
    }

    #[test]
    fn an_occurrence_inside_the_pending_window_is_recorded_too() {
        // Regression: a claim arriving while the hash's owner claim was
        // still uncommitted (inside the writer's batch window) used to
        // return the pending owner WITHOUT recording its own row. Which
        // occurrences reached the registry then depended on the race
        // between hashing and the writer's commit cadence — and
        // `--dedupe-only` permanently lost the pairs whose rows lost that
        // race: a later dedupe-only run never re-derives them, because the
        // files come back warm and no new anchors are hashed.
        let (_d, db, v) = idx_v2();
        assert!(v.ix.insert_or_get(42, loc(1, 1, 0)).is_none());
        let prev = v.ix.insert_or_get(42, loc(1, 2, 8192)).unwrap();
        assert_eq!(prev.file.id.ino, 1, "the pending owner keeps the hash");
        let prev = v.ix.insert_or_get(42, loc(1, 3, 16384)).unwrap();
        assert_eq!(prev.file.id.ino, 1);
        v.w.flush();

        let conn = db.pub_conn();
        let rows: Vec<(i64, i64)> = conn
            .prepare(
                "SELECT f.ino, a.offset FROM anchors a JOIN files f ON f.id = a.file_id
                 WHERE a.hash = 42 ORDER BY a.rowid",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        drop(conn);
        assert_eq!(
            rows,
            vec![(1, 0), (2, 8192), (3, 16384)],
            "every occurrence is registered in claim order, not only the \
             ones that raced a commit"
        );
    }

    #[test]
    fn a_full_writer_channel_cannot_deadlock_the_occupied_path() {
        // Regression (review round 1): the Occupied path used to hold the
        // pending entry's shard write lock across its blocking writer send.
        // Under channel pressure — exactly when duplicate-heavy hashing
        // fills the 65_536-slot channel — the sender parked in `send` with
        // the shard lock held, and the writer's `on_commit` eviction (which
        // takes the same shards) stalled behind it: the writer could not
        // drain, so the sender could never complete. A permanent cycle.
        //
        // Reproduction: the writer is parked inside its first `on_commit`
        // while the channel is filled to exactly `WRITER_CHANNEL_CAP`, so
        // the occupied-path send below provably parks (the channel is full
        // the whole time). Then the writer is released and must drain —
        // taking hash 42's shard in its very first `on_commit` — before the
        // parked send can complete. With the lock held across the send this
        // never terminates; the `recv_timeout` turns that into a test
        // failure instead of a hung suite.
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
        for ino in 1..=8u64 {
            db.upsert_file(FileId { dev: 1, ino }, &format!("/f{ino}"), 0, 0, 0)
                .unwrap();
        }
        let pending: Arc<DashMap<u64, PendingClaim>> = Arc::new(DashMap::new());
        let for_writer = Arc::clone(&pending);
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let release = Arc::new(std::sync::Barrier::new(2));
        let release_for_writer = Arc::clone(&release);
        let parked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let parked_for_writer = Arc::clone(&parked);
        let writer = DbWriter::spawn(
            Arc::clone(&db),
            Box::new(move |batch: &[Write]| {
                // Hold the writer after its first commit, before any
                // eviction: the channel then stays at exactly full capacity
                // while the occupied-path send is attempted.
                if !parked_for_writer.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let _ = started_tx.send(());
                    release_for_writer.wait();
                }
                for msg in batch {
                    if let Write::Anchor { hash, .. } = msg {
                        for_writer.remove(hash);
                    }
                }
            }),
        );
        let ix =
            SqliteIndex::new(Arc::clone(&db), Arc::clone(&writer), Arc::clone(&pending)).unwrap();
        // The claim whose row is already queued: the Occupied path's premise.
        pending.insert(
            42,
            PendingClaim {
                loc: loc(1, 2, 8192),
                sent: true,
            },
        );

        // Park the writer on its first commit.
        writer.send(Write::Anchor {
            hash: 42,
            id: FileId { dev: 1, ino: 3 },
            path: "/f3".to_string(),
            offset: 0,
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("writer never reached its first on_commit");

        // Fill the channel to exactly capacity; the writer is parked, so
        // none of these can block.
        for _ in 0..crate::core::db::WRITER_CHANNEL_CAP {
            writer.send(Write::Anchor {
                hash: 42,
                id: FileId { dev: 1, ino: 3 },
                path: "/f3".to_string(),
                offset: 0,
            });
        }

        // Release the writer only after the occupied-path send has had the
        // chance to park: the sleep bounds how long the sender may take to
        // get there, and the full channel makes that a single instruction
        // away.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            release.wait();
        });

        let (done_tx, done_rx) = std::sync::mpsc::channel::<Option<Location>>();
        let worker = std::thread::spawn(move || {
            let got = ix.insert_or_get(42, loc(1, 2, 16384));
            let _ = done_tx.send(got);
        });

        let got = done_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the occupied-path send deadlocked on the full channel");
        // The first filler committed before the writer parked, so it is the
        // visible committed owner — the "prefer committed" branch, not the
        // claim fallback.
        assert_eq!(
            got.map(|l| (l.file.id.ino, l.offset)),
            Some((3, 0)),
            "the visible committed owner wins over the pending claim"
        );

        writer.flush();
        releaser.join().unwrap();
        worker.join().unwrap();

        // The occurrence row landed and committed behind the owner's rows.
        let conn = db.pub_conn();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM anchors WHERE hash = 42", [], |r| {
                r.get(0)
            })
            .unwrap();
        drop(conn);
        assert_eq!(rows, 2, "filler row + the occurrence row");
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
        let pending: Arc<DashMap<u64, PendingClaim>> = Arc::new(DashMap::new());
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
