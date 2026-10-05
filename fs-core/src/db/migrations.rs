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
    ])
    .to_latest(conn)
}
