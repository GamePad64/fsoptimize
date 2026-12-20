// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use crate::core::id::FileId;

/// Файл: устойчивый идентификатор плюс путь, по которому его можно открыть.
#[derive(Debug, Clone)]
pub struct FileRef {
    pub id: FileId,
    pub path: Arc<Path>,
}

impl FileRef {
    pub fn new(id: FileId, path: impl Into<PathBuf>) -> Self {
        Self {
            id,
            path: Arc::from(path.into()),
        }
    }
}

/// Позиция блока: файл и смещение от начала файла.
#[derive(Debug, Clone)]
pub struct Location {
    pub file: FileRef,
    pub offset: u64,
}

/// Блок, отобранный контентным фильтром для попадания в индекс.
#[derive(Debug, Clone)]
pub struct Anchor {
    pub hash: u64,
    pub loc: Location,
    /// Физический адрес блока по данным FIEMAP.
    pub phys: u64,
}

/// Найденный совпадающий регион: `len` байт, начиная с `src` и `dst`.
#[derive(Debug, Clone)]
pub struct Match {
    pub src: Location,
    pub dst: Location,
    pub len: u64,
}

/// Dedup candidate: the anchor block `dst` has an earlier owner `src`. The
/// conveyor hands such pairs from the hashing stage to the dedup stage;
/// confirming the match is the receiver's job.
#[derive(Debug, Clone)]
pub struct Pair {
    pub src: Location,
    pub dst: Location,
}
