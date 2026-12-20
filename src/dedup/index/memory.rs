// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;

use crate::dedup::index::Index;
use crate::dedup::types::Location;

/// Индекс целиком в памяти. Дефолтная реализация для one-shot прогона.
pub struct MemoryIndex {
    map: DashMap<u64, Location>,
}

impl MemoryIndex {
    pub fn new() -> Self {
        Self {
            map: DashMap::new(),
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: DashMap::with_capacity(capacity),
        }
    }
}

impl Default for MemoryIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl Index for MemoryIndex {
    fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location> {
        match self.map.entry(hash) {
            Entry::Occupied(e) => Some(e.get().clone()),
            Entry::Vacant(e) => {
                e.insert(loc);
                None
            }
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedup::index::Index;
    use crate::dedup::types::{FileId, FileRef, Location};

    fn loc(ino: u64, offset: u64) -> Location {
        Location {
            file: FileRef::new(FileId { dev: 1, ino }, format!("/f{ino}")),
            offset,
        }
    }

    #[test]
    fn first_insert_returns_none() {
        let idx = MemoryIndex::new();
        assert!(idx.insert_or_get(42, loc(1, 0)).is_none());
        assert_eq!(idx.len(), 1);
    }

    #[test]
    fn second_insert_returns_the_first_location() {
        let idx = MemoryIndex::new();
        idx.insert_or_get(42, loc(1, 4096));
        let prev = idx.insert_or_get(42, loc(2, 8192)).expect("expected a hit");
        assert_eq!(prev.file.id.ino, 1);
        assert_eq!(prev.offset, 4096);
    }

    #[test]
    fn existing_entry_is_never_overwritten() {
        let idx = MemoryIndex::new();
        idx.insert_or_get(42, loc(1, 0));
        idx.insert_or_get(42, loc(2, 0));
        idx.insert_or_get(42, loc(3, 0));
        // Источником всегда остаётся тот, кто попал первым.
        let prev = idx.insert_or_get(42, loc(4, 0)).unwrap();
        assert_eq!(prev.file.id.ino, 1);
        assert_eq!(idx.len(), 1);
    }

    #[test]
    fn distinct_hashes_are_independent() {
        let idx = MemoryIndex::new();
        assert!(idx.insert_or_get(1, loc(1, 0)).is_none());
        assert!(idx.insert_or_get(2, loc(2, 0)).is_none());
        assert_eq!(idx.len(), 2);
    }

    #[test]
    fn concurrent_inserts_agree_on_a_single_winner() {
        use std::sync::Arc;
        use std::thread;

        let idx = Arc::new(MemoryIndex::new());
        let handles: Vec<_> = (0..8u64)
            .map(|i| {
                let idx = Arc::clone(&idx);
                thread::spawn(move || idx.insert_or_get(7, loc(i + 1, 0)))
            })
            .collect();

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        // Ровно один поток вставил запись, остальные семь увидели её же.
        assert_eq!(results.iter().filter(|r| r.is_none()).count(), 1);
        let winners: std::collections::HashSet<u64> = results
            .iter()
            .filter_map(|r| r.as_ref().map(|l| l.file.id.ino))
            .collect();
        assert_eq!(
            winners.len(),
            1,
            "все промахи должны указывать на одну запись"
        );
        assert_eq!(idx.len(), 1);
    }
}
