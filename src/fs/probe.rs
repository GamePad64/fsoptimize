use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::fs::{ffi, Capabilities};

/// Проверяет возможности файловой системы опытным путём, а не по её типу.
///
/// Создаёт безымянный временный файл в `dir`, записывает два одинаковых
/// блока и пробует расшарить их между собой. Так мы разом закрываем вопросы
/// «поддерживает ли эта ФС FIDEDUPERANGE», «достаточно ли у нас прав» и
/// «не слишком ли старое ядро» — без предположений и без списка ФС в коде.
pub fn probe(dir: &Path) -> io::Result<Capabilities> {
    let block_size = ffi::fs_block_size(dir)?;
    // `f_bsize` truncates into u32 in `fs_block_size`; a 0 here would divide
    // by zero in downstream alignment arithmetic, and a non-power-of-two
    // value would misalign the very probe request below (and everything
    // built on `block_size` afterwards), so reject both right away instead
    // of letting a bogus statfs answer travel further.
    if block_size == 0 || !block_size.is_power_of_two() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("filesystem reported an unusable block size: {block_size}"),
        ));
    }
    let bs = (block_size.max(4096)) as usize;

    // Файл безымянный: tempfile_in удаляет запись в каталоге сразу,
    // поэтому после возврата из функции ничего не остаётся даже при панике.
    let file = tempfile::tempfile_in(dir)?;

    let mut data = vec![0u8; bs];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    file.write_all_at(&data, 0)?;
    file.write_all_at(&data, bs as u64)?;
    file.sync_all()?;

    let dedup = match ffi::dedupe_one(&file, 0, bs as u64, &file, bs as u64) {
        Ok((ffi::FILE_DEDUPE_RANGE_SAME, n)) => n > 0,
        Ok(_) => false,
        // Только "этого ioctl тут нет" считается отсутствием поддержки.
        // EINVAL — это malformed-args (кривой размер блока, короткая запись,
        // пересекающиеся диапазоны в одном файле, не-regular файл), то есть
        // баг пробы, а не свойство ФС. Проглатывать его в `dedup: false`
        // тихо превращает весь инструмент в no-op на исправной ФС —
        // намеренно не добавляем его сюда обратно.
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EOPNOTSUPP) | Some(libc::ENOTTY)
            ) =>
        {
            false
        }
        Err(e) => return Err(e),
    };

    Ok(Capabilities { dedup, block_size })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_dedup_support_and_block_size() {
        let dir = std::env::var("FSDEDUP_TEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        let caps = probe(&dir).expect("проба не должна возвращать ошибку");

        assert!(caps.block_size > 0);
        assert!(
            caps.block_size.is_power_of_two(),
            "block_size {} не степень двойки",
            caps.block_size
        );
        // На btrfs/XFS/bcachefs дедуп обязан быть доступен непривилегированно.
        // На других ФС тест просто фиксирует, что проба отработала без паники.
        eprintln!("dedup supported: {}", caps.dedup);
    }

    #[test]
    fn probe_does_not_leave_files_behind() {
        let dir =
            tempfile::tempdir_in(std::env::var("FSDEDUP_TEST_DIR").unwrap_or_else(|_| ".".into()))
                .unwrap();
        let _ = probe(dir.path()).unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "проба оставила мусор: {left:?}");
    }
}
