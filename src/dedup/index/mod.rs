// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]
pub mod memory;
pub mod sqlite;

use crate::dedup::types::Location;

/// Индекс якорей: хеш блока → место, где этот блок впервые встретился.
///
/// Реализация обязана быть потокобезопасной и **никогда не перезаписывать**
/// существующую запись: источником дедупа всегда становится блок, попавший
/// в индекс первым. Именно это делает результат прогона детерминированным
/// относительно порядка обхода, а не относительно планировщика потоков.
pub trait Index: Send + Sync {
    /// Вставляет якорь. Если хеш уже известен, возвращает ранее сохранённую
    /// локацию и оставляет индекс без изменений.
    fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location>;

    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
