//! Derives candidate pairs from committed anchors for `--dedupe-only`.
//! Ownership order is anchors.rowid (insertion order), so the lowest rowid
//! per hash is the source — exactly the streaming path's first-wins, read
//! back from the database. The matcher is pure SQL: it never opens a file,
//! so a stale path (the file vanished since the scan) still yields its pair;
//! turning that into the regular skip accounting is the dedup worker's job.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use rusqlite::params_from_iter;

use crate::core::db::Db;

use crate::core::id::FileId;
use crate::dedup::types::{FileRef, Location, Pair};

/// Hashes per keyset page.
const PAGE: i64 = 1000;
/// Hashes per IN-list lookup. Portable: no SQLite variable-count probing,
/// and `prepare_cached` keeps at most one statement per chunk size.
const IN_CHUNK: usize = 64;

/// One anchor row joined with its file: hash, offset, dev, ino, path.
type AnchorRow = (i64, i64, i64, i64, String);

/// Derives every candidate pair the committed anchors can answer and feeds
/// it to `batch_sink`. Returns the number of pairs produced.
pub fn pairs_from_db(db: &Db, batch_sink: &mut dyn FnMut(Pair)) -> rusqlite::Result<usize> {
    pairs_from_db_until(db, None, batch_sink)
}

/// [`pairs_from_db`] with a stop flag: the conveyor's producer uses it to
/// abandon the enumeration mid-run (its sink additionally drops the pairs
/// already in flight). `None` runs to the end.
pub(crate) fn pairs_from_db_until(
    db: &Db,
    stop: Option<&AtomicBool>,
    sink: &mut dyn FnMut(Pair),
) -> rusqlite::Result<usize> {
    let mut n = 0usize;
    // Keyset cursor: the smallest hash the next page may contain. `>=`, not
    // `>` — a hash of exactly i64::MIN must not fall through the first page.
    // After each page the cursor becomes last + 1, taken only while last is
    // not i64::MAX, so the increment cannot overflow and no hash is visited
    // twice.
    let mut cursor = i64::MIN;
    loop {
        if stop.is_some_and(|s| s.load(Relaxed)) {
            return Ok(n);
        }
        // Lock per query, never across `sink`: the sink blocks on the pair
        // channel under backpressure, and this mutex is also the writer
        // thread's — holding it through a blocked send would stall commits.
        // (The statement is bound to a local before the guard drops: a
        // block-final expression would keep the borrow alive past the
        // guard.)
        let hashes: Vec<i64> = {
            let conn = db.pub_conn();
            let page: Result<Vec<i64>, _> = conn
                .prepare_cached(
                    "SELECT hash FROM anchors WHERE hash >= ?1
                     GROUP BY hash HAVING COUNT(*) > 1 ORDER BY hash LIMIT ?2",
                )?
                .query_map(rusqlite::params![cursor, PAGE], |r| r.get(0))?
                .collect();
            page?
        };
        let Some(&last) = hashes.last() else {
            break;
        };

        for chunk in hashes.chunks(IN_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            // The chunk's rows, owners first within each hash (ORDER BY
            // hash, rowid). Materialized up front so the database lock is
            // never held while `sink` blocks on the pair channel.
            let rows: Vec<AnchorRow> = {
                let conn = db.pub_conn();
                let got: Result<Vec<AnchorRow>, _> = conn
                    .prepare_cached(&format!(
                        "SELECT a.hash, a.offset, f.dev, f.ino, f.path
                         FROM anchors a JOIN files f ON f.id = a.file_id
                         WHERE a.hash IN ({placeholders})
                         ORDER BY a.hash, a.rowid"
                    ))?
                    .query_map(params_from_iter(chunk.iter()), |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?
                    .collect();
                got?
            };
            // The first row of a hash (lowest rowid = first committed) is
            // the source; every later row pairs against it.
            let mut src: Option<(i64, Location)> = None;
            for (hash, offset, dev, ino, path) in rows {
                let loc = Location {
                    file: FileRef::new(
                        FileId {
                            dev: dev as u64,
                            ino: ino as u64,
                        },
                        path,
                    ),
                    offset: offset as u64,
                };
                let prev = src.take();
                match prev {
                    Some((h, s)) if h == hash => {
                        n += 1;
                        sink(Pair {
                            src: s.clone(),
                            dst: loc,
                        });
                        src = Some((h, s));
                    }
                    _ => src = Some((hash, loc)),
                }
            }
        }

        if last == i64::MAX {
            break;
        }
        cursor = last + 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::core::db::{Db, DbWriter, Write};
    use crate::core::id::FileId;

    use super::*;

    struct Mx {
        _dir: tempfile::TempDir,
        db: Arc<Db>,
        writer: Arc<DbWriter>,
    }

    fn mx() -> Mx {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
        let writer = DbWriter::spawn(Arc::clone(&db), Box::new(|_| {}));
        Mx {
            _dir: dir,
            db,
            writer,
        }
    }

    /// Seeds one anchor for (ino, hash) in files-rowid order: f1, f2, f3, f4.
    fn anchor(m: &Mx, ino: u64, hash: u64, offset: u64) {
        m.writer.send(Write::Anchor {
            hash,
            offset,
            id: FileId { dev: 1, ino },
            path: format!("/f{ino}"),
        });
    }

    #[test]
    fn matcher_pairs_every_later_anchor_against_the_first() {
        let m = mx();
        for ino in 1..=4u64 {
            m.db.upsert_file(FileId { dev: 1, ino }, &format!("/f{ino}"), 0, 0, 1)
                .unwrap();
        }
        anchor(&m, 1, 100, 0);
        anchor(&m, 2, 100, 0);
        anchor(&m, 3, 100, 4096);
        anchor(&m, 4, 200, 0); // single owner: no pairs
        m.writer.flush();

        let mut got: Vec<(u64, u64)> = Vec::new(); // (dst_ino, src_ino)
        let n = pairs_from_db(&m.db, &mut |p| {
            got.push((p.dst.file.id.ino, p.src.file.id.ino));
        })
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            got,
            vec![(2, 1), (3, 1)],
            "later anchors pair against the first owner"
        );
    }

    #[test]
    fn pagination_covers_more_than_one_batch() {
        let m = mx();
        m.db.upsert_file(FileId { dev: 1, ino: 1 }, "/f1", 0, 0, 1)
            .unwrap();
        m.db.upsert_file(FileId { dev: 1, ino: 2 }, "/f2", 0, 0, 1)
            .unwrap();
        for h in 0..2_500u64 {
            anchor(&m, 1, h * 10, 0);
            anchor(&m, 2, h * 10, 0);
        }
        m.writer.flush();
        let mut n = 0usize;
        pairs_from_db(&m.db, &mut |_| {
            n += 1;
        })
        .unwrap();
        assert_eq!(n, 2_500, "one pair per duplicated hash across all pages");
    }

    #[test]
    fn ownership_is_the_first_rowid_not_the_smallest_file() {
        // The owner is whoever committed first, not whoever sorts first: f9
        // claims hash 55 before f2, so f2 pairs against f9 even though
        // 2 < 9 — rowid order (claim order) decides, exactly like the
        // streaming path's first-wins.
        let m = mx();
        m.db.upsert_file(FileId { dev: 1, ino: 9 }, "/f9", 0, 0, 1)
            .unwrap();
        m.db.upsert_file(FileId { dev: 1, ino: 2 }, "/f2", 0, 0, 1)
            .unwrap();
        anchor(&m, 9, 55, 0);
        anchor(&m, 2, 55, 0);
        m.writer.flush();
        let mut got: Vec<(u64, u64)> = Vec::new();
        pairs_from_db(&m.db, &mut |p| {
            got.push((p.dst.file.id.ino, p.src.file.id.ino));
        })
        .unwrap();
        assert_eq!(got, vec![(2, 9)]);
    }

    #[test]
    fn matcher_yields_pairs_even_when_paths_are_stale() {
        let m = mx();
        // /f1 and /f9 are registered in files but do not exist on disk; the
        // matcher only reports pairs — the dedup worker turns the stale path
        // into SkipReason::Changed (asserted end-to-end in Task 9).
        m.db.upsert_file(FileId { dev: 1, ino: 1 }, "/gone/f1", 0, 0, 1)
            .unwrap();
        m.db.upsert_file(FileId { dev: 1, ino: 9 }, "/gone/f9", 0, 0, 1)
            .unwrap();
        anchor(&m, 1, 300, 0);
        anchor(&m, 9, 300, 0);
        m.writer.flush();
        let mut n = 0usize;
        pairs_from_db(&m.db, &mut |_| {
            n += 1;
        })
        .unwrap();
        assert_eq!(n, 1);
    }
}
