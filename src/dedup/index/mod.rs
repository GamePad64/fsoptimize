// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]
pub mod memory;
pub mod sqlite;

use crate::dedup::types::Location;

/// Anchor index: chunk hash → the location where that chunk was first seen.
///
/// Implementations must be thread-safe and **never overwrite** an existing
/// entry: the source of a dedup is always the chunk that hit the index
/// first. This is what makes a run's result deterministic relative to the
/// traversal order, not to the thread scheduler.
pub trait Index: Send + Sync {
    /// Inserts an anchor. If the hash is already known, returns the stored
    /// location and leaves the index unchanged.
    fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location>;

    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
