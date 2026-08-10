use std::fs::{File, OpenOptions};
use std::io;
use std::os::linux::fs::MetadataExt;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::fs::{ffi, DedupOutcome, Extent, ExtentFlags, FsBackend};
use crate::types::FileId;

/// Бэкенд поверх Linux VFS: FIEMAP для карты экстентов, FIDEDUPERANGE
/// для дедупа. Работает на любой ФС, где эти ioctl поддержаны.
#[derive(Debug, Clone, Copy, Default)]
pub struct LinuxBackend;

impl FsBackend for LinuxBackend {
    type Handle = File;

    fn open_ro(&self, path: &Path) -> io::Result<File> {
        File::open(path)
    }

    fn open_rw(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(path)
    }

    fn file_id(&self, h: &File) -> io::Result<FileId> {
        let md = h.metadata()?;
        Ok(FileId { dev: md.st_dev(), ino: md.st_ino() })
    }

    fn size(&self, h: &File) -> io::Result<u64> {
        Ok(h.metadata()?.len())
    }

    fn extents(&self, h: &File) -> io::Result<Vec<Extent>> {
        Ok(ffi::fiemap_all(h)?
            .into_iter()
            .map(|e| Extent {
                logical: e.fe_logical,
                physical: e.fe_physical,
                len: e.fe_length,
                flags: ExtentFlags(e.fe_flags),
            })
            .collect())
    }

    fn read_at(&self, h: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        h.read_at(buf, offset)
    }

    fn dedup(
        &self,
        _src: &File,
        _src_off: u64,
        _dst: &File,
        _dst_off: u64,
        _len: u64,
    ) -> io::Result<DedupOutcome> {
        // Реализуется в Task 4.
        Ok(DedupOutcome::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Каталог для временных файлов. По умолчанию — текущий (репозиторий
    /// лежит на btrfs); переопределяется переменной окружения, если тесты
    /// гоняют на машине, где cwd не на reflink-ФС.
    fn test_dir() -> std::path::PathBuf {
        std::env::var("FSDEDUP_TEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
    }

    fn write_file(dir: &std::path::Path, name: &str, data: &[u8]) -> std::path::PathBuf {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(data).unwrap();
        f.sync_all().unwrap();
        p
    }

    #[test]
    fn extents_cover_a_plain_file() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let data = vec![7u8; 1 << 20]; // 1 МиБ
        let path = write_file(dir.path(), "plain", &data);

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let exts = be.extents(&h).unwrap();

        assert!(!exts.is_empty(), "FIEMAP не вернул ни одного экстента");
        assert_eq!(exts[0].logical, 0);
        let covered: u64 = exts.iter().map(|e| e.len).sum();
        assert!(
            covered >= data.len() as u64,
            "экстенты покрывают {covered} байт при размере файла {}",
            data.len()
        );
    }

    #[test]
    fn sparse_hole_is_not_reported_as_an_extent() {
        use std::io::Seek;

        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = dir.path().join("sparse");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&[1u8; 4096]).unwrap();
        // Дыра на 1 МиБ, затем ещё блок данных.
        f.seek(std::io::SeekFrom::Start(4096 + (1 << 20))).unwrap();
        f.write_all(&[2u8; 4096]).unwrap();
        f.sync_all().unwrap();

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let exts = be.extents(&h).unwrap();

        let covered: u64 = exts.iter().map(|e| e.len).sum();
        assert!(exts.len() >= 2, "ожидалось два экстента данных, получено {}", exts.len());
        assert!(
            exts.iter().any(|e| e.logical >= 4096 + (1 << 20)),
            "второй экстент данных не найден"
        );
        assert!(covered <= 16 * 4096, "дыра попала в карту экстентов: покрыто {covered} байт");
    }

    #[test]
    fn file_id_and_size_match_metadata() {
        use std::os::linux::fs::MetadataExt;

        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let path = write_file(dir.path(), "meta", &[0u8; 8192]);
        let md = std::fs::metadata(&path).unwrap();

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let id = be.file_id(&h).unwrap();

        assert_eq!(id.dev, md.st_dev());
        assert_eq!(id.ino, md.st_ino());
        assert_eq!(be.size(&h).unwrap(), 8192);
    }

    #[test]
    fn read_at_returns_the_written_bytes() {
        let dir = tempfile::tempdir_in(test_dir()).unwrap();
        let mut data = vec![0u8; 8192];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 256) as u8;
        }
        let path = write_file(dir.path(), "read", &data);

        let be = LinuxBackend;
        let h = be.open_ro(&path).unwrap();
        let mut buf = vec![0u8; 4096];
        crate::fs::read_exact_at(&be, &h, &mut buf, 4096).unwrap();
        assert_eq!(buf, &data[4096..8192]);
    }
}
