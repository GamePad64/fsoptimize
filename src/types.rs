use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Идентичность файла, устойчивая к переименованию.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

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
