//! Canonical schema history for the shared hashfile, applied through
//! rusqlite_migration's user_version counter. One list for the whole
//! workspace: all tools ship from this repository in lockstep, so a single
//! version line is the honest model. Append-only: never rewrite a step,
//! only add new ones. Each step names its owning tool.

use rusqlite::Connection;
use rusqlite_migration::{Error, Migrations, M};

pub fn to_latest(conn: &mut Connection) -> Result<(), Error> {
    Migrations::new(vec![
        // fs-core: meta and files — identity + stat cache shared by every
        // tool (spec §4).
        M::up(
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
        )
        .comment("fs-core: meta and files"),
        // fsdedup: anchor index, first-wins via the hash primary key (spec §4).
        M::up(
            "CREATE TABLE anchors(
                 hash    INTEGER PRIMARY KEY,
                 file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                 offset  INTEGER NOT NULL
             );
             CREATE INDEX anchors_by_file ON anchors(file_id);",
        )
        .comment("fsdedup: anchors"),
        // fsdedup (Task 8, lead ruling on the plan defect): anchors become an
        // occurrence registry — one row per (hash, file, offset) — so the
        // --dedupe-only SQL matcher can pair every later occurrence of a
        // hash against its first committed owner. The v2 table kept one row
        // per hash (loser claims never even reached the writer), which made
        // `GROUP BY hash HAVING COUNT(*) > 1` permanently empty. Ownership
        // is the lowest rowid per hash: the writer is single-threaded FIFO,
        // so insertion order == commit order == claim order. The upgrade is
        // order-insensitive: v2 stored at most one row per hash, so every
        // copied row lands as its hash's only occurrence — still the owner
        // under the min-rowid rule, whatever order the plain SELECT copies
        // it in.
        M::up(
            "CREATE TABLE anchors_v3(
                 hash    INTEGER NOT NULL,
                 file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                 offset  INTEGER NOT NULL,
                 PRIMARY KEY(hash, file_id, offset)
             );
             INSERT INTO anchors_v3(hash, file_id, offset)
                 SELECT hash, file_id, offset FROM anchors;
             DROP TABLE anchors;
             ALTER TABLE anchors_v3 RENAME TO anchors;
             CREATE INDEX anchors_by_file ON anchors(file_id);",
        )
        .comment("fsdedup: anchors as an occurrence registry (dedupe-only)"),
    ])
    .to_latest(conn)
}
