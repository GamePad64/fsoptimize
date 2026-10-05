use std::fs::{File, OpenOptions};
use std::io;
use std::os::linux::fs::MetadataExt;
use std::os::unix::fs::FileExt;
use std::path::Path;

use rustix::io::Errno;

use crate::fs::{ffi, DedupOutcome, Extent, ExtentFlags, FsBackend};
use crate::id::FileId;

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
        Ok(FileId {
            dev: md.st_dev(),
            ino: md.st_ino(),
        })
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
        src: &File,
        src_off: u64,
        dst: &File,
        dst_off: u64,
        len: u64,
    ) -> io::Result<DedupOutcome> {
        match ffi::dedupe_one(src, src_off, len, dst, dst_off) {
            Ok((ffi::FILE_DEDUPE_RANGE_SAME, n)) => Ok(DedupOutcome::Deduped(n)),
            Ok((ffi::FILE_DEDUPE_RANGE_DIFFERS, _)) => Ok(DedupOutcome::Differs),
            Ok((other, _)) => Err(io::Error::other(format!(
                "FIDEDUPERANGE returned unknown status {other}"
            ))),
            Err(e) if ffi::errno_of(&e) == Some(Errno::OPNOTSUPP) => Ok(DedupOutcome::Unsupported),
            Err(e) if ffi::errno_of(&e) == Some(Errno::NOTTY) => Ok(DedupOutcome::Unsupported),
            // EBADE ядро возвращает, когда длина не выровнена и диапазон не
            // упирается в конец файла-цели. Это баг вызывающего, а не ФС.
            Err(e) => Err(e),
        }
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
        assert!(
            exts.len() >= 2,
            "ожидалось два экстента данных, получено {}",
            exts.len()
        );
        assert!(
            exts.iter().any(|e| e.logical >= 4096 + (1 << 20)),
            "второй экстент данных не найден"
        );
        assert!(
            covered <= 16 * 4096,
            "дыра попала в карту экстентов: покрыто {covered} байт"
        );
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

    /// Разрешает пропустить тесты дедупа, но только явно, через переменную
    /// окружения — не спрашивая `dedupe_one`. Прежний гейт вызывал именно
    /// ту функцию, которую эти тесты должны проверять: любая регрессия в
    /// `dedupe_one` (не в ФС) заставила бы гейт вернуть `false`, и все три
    /// теста молча и зелёно завершились бы досрочно, не заметив поломку.
    /// Тестовая ФС здесь — btrfs с рабочим непривилегированным дедупом,
    /// так что по умолчанию тесты обязаны выполняться и падать по-настоящему,
    /// если что-то не так.
    fn skip_if_dedup_not_allowed(test: &str) -> bool {
        if std::env::var_os("FSDEDUP_ALLOW_NO_DEDUP").is_some() {
            eprintln!(
                "skip: {test} (FSDEDUP_ALLOW_NO_DEDUP is set; this filesystem is assumed to lack dedup support)"
            );
            true
        } else {
            false
        }
    }

    #[test]
    fn identical_files_are_deduped_and_content_survives() {
        if skip_if_dedup_not_allowed("identical_files_are_deduped_and_content_survives") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();

        let mut data = vec![0u8; 1 << 20];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let a = write_file(dir.path(), "a", &data);
        let b = write_file(dir.path(), "b", &data);

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();

        match be.dedup(&src, 0, &dst, 0, 1 << 20).unwrap() {
            DedupOutcome::Deduped(n) => assert!(n > 0, "ядро расшарило 0 байт"),
            other => panic!("ожидался Deduped, получено {other:?}"),
        }

        // Главный инвариант: данные не изменились.
        assert_eq!(std::fs::read(&a).unwrap(), data);
        assert_eq!(std::fs::read(&b).unwrap(), data);
    }

    #[test]
    fn different_content_reports_differs() {
        if skip_if_dedup_not_allowed("different_content_reports_differs") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();

        let a = write_file(dir.path(), "a", &vec![1u8; 1 << 20]);
        let b = write_file(dir.path(), "b", &vec![2u8; 1 << 20]);

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();

        match be.dedup(&src, 0, &dst, 0, 1 << 20).unwrap() {
            DedupOutcome::Differs => {}
            other => panic!("разное содержимое дало {other:?}"),
        }
        assert_eq!(std::fs::read(&a).unwrap(), vec![1u8; 1 << 20]);
        assert_eq!(std::fs::read(&b).unwrap(), vec![2u8; 1 << 20]);
    }

    #[test]
    fn dedup_makes_physical_addresses_converge() {
        if skip_if_dedup_not_allowed("dedup_makes_physical_addresses_converge") {
            return;
        }
        let dir = tempfile::tempdir_in(test_dir()).unwrap();

        let mut data = vec![0u8; 1 << 20];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 241) as u8;
        }
        let a = write_file(dir.path(), "a", &data);
        let b = write_file(dir.path(), "b", &data);

        let be = LinuxBackend;
        let src = be.open_ro(&a).unwrap();
        let dst = be.open_rw(&b).unwrap();
        match be.dedup(&src, 0, &dst, 0, 1 << 20).unwrap() {
            DedupOutcome::Deduped(_) => {}
            other => panic!("ожидался Deduped, получено {other:?}"),
        }

        let ea = be.extents(&be.open_ro(&a).unwrap()).unwrap();
        let eb = be.extents(&be.open_ro(&b).unwrap()).unwrap();
        assert_eq!(
            ea[0].physical, eb[0].physical,
            "экстенты не сошлись физически"
        );
    }
}
