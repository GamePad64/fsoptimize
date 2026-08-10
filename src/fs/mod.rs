pub mod fake;
pub mod ffi;
pub mod linux;
pub mod probe;

use std::io;
use std::path::Path;

use crate::types::FileId;

/// Флаги экстента из FIEMAP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtentFlags(pub u32);

impl ExtentFlags {
    pub fn contains(self, bit: u32) -> bool {
        self.0 & bit != 0
    }

    /// Годится ли экстент для хеширования и дедупа.
    ///
    /// Отсекаем: незаписанные преаллокации (данных нет), инлайн-данные
    /// (лежат в метаданных, расшаривать нечего), неизвестное расположение,
    /// отложенную запись, зашифрованные и невыровненные экстенты.
    pub fn is_dedupable(self) -> bool {
        const REJECT: u32 = ffi::FIEMAP_EXTENT_UNWRITTEN
            | ffi::FIEMAP_EXTENT_DATA_INLINE
            | ffi::FIEMAP_EXTENT_UNKNOWN
            | ffi::FIEMAP_EXTENT_DELALLOC
            | ffi::FIEMAP_EXTENT_DATA_ENCRYPTED
            | ffi::FIEMAP_EXTENT_NOT_ALIGNED;
        self.0 & REJECT == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub logical: u64,
    pub physical: u64,
    pub len: u64,
    pub flags: ExtentFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub dedup: bool,
    pub block_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupOutcome {
    /// Ядро расшарило указанное число байт.
    Deduped(u64),
    /// Диапазоны разошлись — штатный исход, не ошибка.
    Differs,
    /// Файловая система не умеет дедуп.
    Unsupported,
}

/// Доступ к файловой системе. Единственная точка, через которую стадии
/// трогают внешний мир.
pub trait FsBackend: Send + Sync {
    type Handle: Send + Sync;

    fn open_ro(&self, path: &Path) -> io::Result<Self::Handle>;
    /// Открывает файл на запись. Нужно только для файла-цели дедупа.
    fn open_rw(&self, path: &Path) -> io::Result<Self::Handle>;

    fn file_id(&self, h: &Self::Handle) -> io::Result<FileId>;
    fn size(&self, h: &Self::Handle) -> io::Result<u64>;
    fn extents(&self, h: &Self::Handle) -> io::Result<Vec<Extent>>;
    fn read_at(&self, h: &Self::Handle, buf: &mut [u8], offset: u64) -> io::Result<usize>;

    /// Один вызов `FIDEDUPERANGE`. Разбиением длинных диапазонов на куски
    /// занимается вызывающий, не бэкенд.
    ///
    /// `DedupOutcome::Deduped(0)` — законный исход: нулевая длина запроса
    /// даёт от ядра `status == SAME` с `bytes_deduped == 0`, это не ложь и
    /// не ошибка. Вызывающий код, который крутит цикл по кускам диапазона
    /// (`remaining -= n`), обязан воспринимать `n == 0` как сигнал
    /// остановиться, а не повторить попытку — иначе цикл зависнет.
    fn dedup(
        &self,
        src: &Self::Handle,
        src_off: u64,
        dst: &Self::Handle,
        dst_off: u64,
        len: u64,
    ) -> io::Result<DedupOutcome>;
}

/// Читает ровно `buf.len()` байт или возвращает `UnexpectedEof`.
/// Нужна, потому что `read_at` вправе вернуть меньше запрошенного.
pub fn read_exact_at<B: FsBackend>(
    backend: &B,
    h: &B::Handle,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = backend.read_at(h, &mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}
