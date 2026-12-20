//! Incremental skip filter: decides each walked file's fate from its
//! hashfile row alone (spec §5, rules 1-3), never reading file content.

use std::io;

use crate::core::db::{Db, DbWriter, Write};
use crate::core::walk::WalkEntry;

/// What to do with a walked file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// New or changed file: enqueue for a full hash.
    Hash,
    /// Stat matches a finished row: skip, keep the committed anchors.
    Warm,
}

/// Spec §5, rules 1-3. The warm path stamps the current run epoch
/// (`TagSeen`) so the end-of-walk purge keeps the row. The re-hash path
/// sends `EnsureFile`: the writer resets `status` to 0, stamps the epoch and
/// purges the file's committed anchors when the stored stat differs
/// (purge-before-rehash) — the filter itself never touches content or rows.
pub fn filter(db: &Db, writer: &DbWriter, epoch: i64, e: &WalkEntry) -> io::Result<Decision> {
    match db.lookup(e.id).map_err(io::Error::other)? {
        None => {
            // New file: the hashing worker sends EnsureFile (the writer
            // resolves rowids); the filter only decides. Tagged by the worker.
            Ok(Decision::Hash)
        }
        Some(st) if st.status == 1 && st.size == e.size as i64 && st.mtime_ns == e.mtime_ns => {
            writer.send(Write::TagSeen { id: e.id, epoch });
            Ok(Decision::Warm)
        }
        Some(_) => {
            // Changed or interrupted mid-hash: reset stat + status, purge
            // this file's stale anchors (writer-side), then re-hash.
            writer.send(Write::EnsureFile {
                id: e.id,
                path: e.path.to_string_lossy().into_owned(),
                size: e.size,
                mtime_ns: e.mtime_ns,
                epoch,
            });
            Ok(Decision::Hash)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::core::db::{Db, DbWriter, Write};
    use crate::core::id::FileId;
    use crate::core::walk::WalkEntry;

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
        Fx {
            _dir: dir,
            db,
            writer,
            epoch,
        }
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
        fx.db
            .upsert_file(
                FileId { dev: 1, ino },
                &format!("/f{ino}"),
                size,
                mtime_ns,
                status,
            )
            .unwrap();
        fx.writer.send(Write::TagSeen {
            id: FileId { dev: 1, ino },
            epoch,
        });
        fx.writer.flush();
    }

    #[test]
    fn unknown_file_is_hash_and_records_stat() {
        let f = fx();
        let e = entry(1, 10, 4096, 100);
        assert_eq!(
            filter(&f.db, &f.writer, f.epoch, &e).unwrap(),
            Decision::Hash
        );
        f.writer.send(Write::EnsureFile {
            id: e.id,
            path: e.path.to_string_lossy().into_owned(),
            size: e.size,
            mtime_ns: e.mtime_ns,
            epoch: f.epoch,
        });
        f.writer.flush();
        let st = f.db.lookup(e.id).unwrap().unwrap();
        assert_eq!(
            (st.size, st.mtime_ns, st.status),
            (4096, 100, 0),
            "EnsureFile recorded, status hashing"
        );
    }

    #[test]
    fn unchanged_done_file_is_warm() {
        let f = fx();
        seed(&f, 10, 4096, 100, 1, f.epoch);
        let e = entry(1, 10, 4096, 100);
        assert_eq!(
            filter(&f.db, &f.writer, f.epoch, &e).unwrap(),
            Decision::Warm
        );
    }

    #[test]
    fn changed_file_rehashes_and_invalidates() {
        let f = fx();
        seed(&f, 10, 4096, 100, 1, 1);
        let e = entry(1, 10, 8192, 200); // size changed
        assert_eq!(
            filter(&f.db, &f.writer, f.epoch, &e).unwrap(),
            Decision::Hash
        );
        f.writer.send(Write::EnsureFile {
            id: e.id,
            path: e.path.to_string_lossy().into_owned(),
            size: e.size,
            mtime_ns: e.mtime_ns,
            epoch: f.epoch,
        });
        f.writer.flush();
        let st = f.db.lookup(e.id).unwrap().unwrap();
        assert_eq!(st.status, 0, "status reset for re-hash");
    }

    #[test]
    fn status_zero_is_always_rehashed() {
        let f = fx();
        seed(&f, 10, 4096, 100, 0, f.epoch); // crashed mid-hash
        let e = entry(1, 10, 4096, 100); // stat UNchanged
        assert_eq!(
            filter(&f.db, &f.writer, f.epoch, &e).unwrap(),
            Decision::Hash
        );
    }
}
