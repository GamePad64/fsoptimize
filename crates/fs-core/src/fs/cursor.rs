//! Буферизованные позиционные курсоры для стадий fsdedup.
//!
//! Курсоры — не `Read`/`Seek`: позиция живёт внутри курсора, а чтение идёт
//! через `pread` (путём [`FsBackend::read_at`]), поэтому сколько угодно
//! курсоров на одном хэндле (и в разных потоках) не мешают друг другу —
//! никакой разделяемой позиции дескриптора.
//!
//! Оба курсора направленные: [`ForwardCursor`] движется вперёд (hash-стадия,
//! правое расширение совпадения), [`BackwardCursor`] — назад (левое
//! расширение). На каждой дозаправке окна курсор заранее запрашивает у ядра
//! следующее окно ([`FsBackend::advise_willneed`]) — prefetch совпадает с
//! границами буфера и перекрывается со сравнением текущего окна.

use std::io;

use super::FsBackend;

/// Размер окна по умолчанию: 1 syscall на 512 KiB вместо 128 на 4-KiB
/// блоках. Меньше — больше syscall'ов, больше — тесним page cache при
/// большом числе параллельных воркеров.
pub const WINDOW: usize = 512 * 1024;

/// Читает ровно `buf.len()` байт — используется только референсными
/// тестами; рабочий путь возит данные курсорными окнами.
#[cfg(test)]
fn read_exact_at<B: FsBackend>(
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

/// Просит ядро заранее подгрузить диапазон. Advisory-подсказка: любой сбой
/// (диапазон за EOF, старое ядро, неподдерживающий бэкенд) просто значит
/// «предзагрузки не будет» — чтение всё равно работает.
fn prefetch<B: FsBackend>(backend: &B, h: &B::Handle, offset: u64, len: u64) {
    let _ = backend.advise_willneed(h, offset, len);
}

/// Направленный вперёд буферизованный курсор: `read_exact_at(offset)` с
/// `offset`, монотонно растущим от окна к окну.
///
/// Прыжок далеко вперёд допустим: окно просто перезаправляется с новой
/// позиции (буфер не «инвалидируется» — его никто не обещал сохранять).
pub struct ForwardCursor<'a, B: FsBackend> {
    backend: &'a B,
    h: &'a B::Handle,
    buf: Vec<u8>,
    /// Файловое смещение buf[0].
    win_start: u64,
    /// Сколько байт буфера реально прочитано (хвост файла может не влезть).
    win_len: usize,
}

impl<'a, B: FsBackend> ForwardCursor<'a, B> {
    pub fn new(backend: &'a B, h: &'a B::Handle) -> Self {
        Self {
            backend,
            h,
            buf: vec![0u8; WINDOW],
            win_start: 0,
            win_len: 0,
        }
    }

    /// Читает ровно `buf.len()` байт с `offset`. Ожидается, что offset
    /// попадает в текущее или следующее окно; любой offset корректен,
    /// просто вне окна вызывает дозаправку.
    pub fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let end = offset + buf.len() as u64;
        if !(offset >= self.win_start && end <= self.win_start + self.win_len as u64) {
            self.refill(offset)?;
        }
        let start = (offset - self.win_start) as usize;
        buf.copy_from_slice(&self.buf[start..start + buf.len()]);
        Ok(())
    }

    fn refill(&mut self, offset: u64) -> io::Result<()> {
        self.win_start = offset;
        // Prefetch следующего окна перекрывается с обработкой текущего.
        prefetch(
            self.backend,
            self.h,
            offset + self.buf.len() as u64,
            self.buf.len() as u64,
        );
        // Читаем сколько есть: у файла может не быть целого окна до EOF.
        let mut done = 0;
        loop {
            let n = self
                .backend
                .read_at(self.h, &mut self.buf[done..], offset + done as u64)?;
            if n == 0 {
                break;
            }
            done += n;
            if done == self.buf.len() {
                break;
            }
        }
        if done == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.win_len = done;
        Ok(())
    }
}

/// Направленный назад буферизованный курсор: потребление идёт к началу
/// файла, окно `[win_end - buf.len(), win_end)` движется в минус.
pub struct BackwardCursor<'a, B: FsBackend> {
    backend: &'a B,
    h: &'a B::Handle,
    buf: Vec<u8>,
    /// Правая граница окна (exclusive), уже выровненная под фактическое
    /// чтение.
    win_end: u64,
    win_len: usize,
}

impl<'a, B: FsBackend> BackwardCursor<'a, B> {
    pub fn new(backend: &'a B, h: &'a B::Handle) -> Self {
        Self {
            backend,
            h,
            buf: vec![0u8; WINDOW],
            win_end: 0,
            win_len: 0,
        }
    }

    /// Читает ровно `buf.len()` байт, заканчивающихся на `end` (exclusive),
    /// т.е. диапазон `[end - buf.len(), end)`. Ожидается, что `end`
    /// монотонно убывает; произвольный `end` тоже корректен — окно
    /// перезаправится.
    pub fn read_exact_before(&mut self, buf: &mut [u8], end: u64) -> io::Result<()> {
        // Hit — только если весь диапазон [end - buf.len(), end) лежит в
        // окне; частичное попадание нижней границы = перезаправка (matcher
        // читает вниз, и окно, заправленное «встык», могло не дотянуться).
        let win_start = self.win_end - self.win_len as u64;
        if !(end <= self.win_end && end - buf.len() as u64 >= win_start) {
            self.refill(end)?;
        }
        // buf — последние buf.len() байт перед end; внутри окна они
        // начинаются на buf.len() левее позиции end.
        let start_in_win = self.win_len - (self.win_end - end) as usize - buf.len();
        buf.copy_from_slice(&self.buf[start_in_win..start_in_win + buf.len()]);
        Ok(())
    }

    fn refill(&mut self, end: u64) -> io::Result<()> {
        self.win_end = end;
        // Prefetch следующего (нижнего) окна.
        let low = end.saturating_sub(2 * self.buf.len() as u64);
        prefetch(self.backend, self.h, low, self.buf.len() as u64);
        // Окно [start, end); у начала файла окно меньше полного буфера.
        let start = end.saturating_sub(self.buf.len() as u64);
        let win = (end - start) as usize;
        let mut done = 0;
        loop {
            let n = self
                .backend
                .read_at(self.h, &mut self.buf[done..win], start + done as u64)?;
            if n == 0 {
                break;
            }
            done += n;
            if done == win {
                break;
            }
        }
        if done != win {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.win_len = win;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::fake::FakeBackend;
    use crate::id::FileId;
    use std::path::Path;

    fn backend() -> FakeBackend {
        let be = FakeBackend::new();
        let id = FileId { dev: 1, ino: 1 };
        be.add_file("/data", (0..100_000u32).map(|i| i as u8).collect(), id);
        be
    }

    fn reference(be: &FakeBackend, buf: &mut [u8], offset: u64) {
        let h = be.open_ro(Path::new("/data")).unwrap();
        read_exact_at(be, &h, buf, offset).unwrap();
    }

    #[test]
    fn forward_cursor_matches_direct_reads() {
        let be = backend();
        let h = be.open_ro(Path::new("/data")).unwrap();
        let mut cur = ForwardCursor::new(&be, &h);
        let mut got = [0u8; 4096];
        // Последовательный проход и прыжок: оба должны дать байты файла.
        cur.read_exact_at(&mut got, 4096).unwrap();
        assert_eq!(&got[..4], &[0, 1, 2, 3]); // (4096..4100) % 256 == 0..4
        cur.read_exact_at(&mut got, 8192).unwrap();
        assert_eq!(&got[..4], &[0, 1, 2, 3]);
        let mut jump = [0u8; 64];
        cur.read_exact_at(&mut jump, 77_000).unwrap();
        let mut want = vec![0u8; 64];
        reference(&be, &mut want, 77_000);
        assert_eq!(&jump[..], &want[..]);
    }

    #[test]
    fn forward_cursor_window_crossing_reads_continuously() {
        let be = backend();
        let h = be.open_ro(Path::new("/data")).unwrap();
        let mut cur = ForwardCursor::new(&be, &h);
        // Файл всего 100_000 байт: окно целиком прочитать нельзя — проверяем
        // пересечение границы окна двумя чтениями внутри него.
        let mut got = [0u8; 4096];
        cur.read_exact_at(&mut got, 0).unwrap();
        assert_eq!(&got[..4], &[0, 1, 2, 3]);
        cur.read_exact_at(&mut got, 4096).unwrap();
        assert_eq!(&got[..4], &[0, 1, 2, 3]); // 4096 % 256 == 0
                                              // Вплотную к EOF: последнее чтение упирается в конец файла.
        let mut tail = [0u8; 128];
        cur.read_exact_at(&mut tail, 99_872).unwrap();
        assert_eq!(tail[127], ((99_999u64) % 256) as u8);
    }

    #[test]
    fn backward_cursor_walks_down() {
        let be = backend();
        let h = be.open_ro(Path::new("/data")).unwrap();
        let mut cur = BackwardCursor::new(&be, &h);
        let mut got = [0u8; 4096];
        let end = 100_000u64;
        cur.read_exact_before(&mut got, end).unwrap();
        assert_eq!(got[4095], ((end - 1) % 256) as u8); // 99_999 % 256 = 159
        let end2 = end - 4096;
        cur.read_exact_before(&mut got, end2).unwrap();
        assert_eq!(got[4095], ((end2 - 1) % 256) as u8);
        // Прыжок назад: байты обязаны совпасть с прямым чтением.
        let end3 = 40_000u64;
        cur.read_exact_before(&mut got, end3).unwrap();
        let mut want = vec![0u8; 4096];
        reference(&be, &mut want, end3 - 4096);
        assert_eq!(&got[..], &want[..]);
    }

    #[test]
    fn backward_cursor_window_smaller_than_buffer() {
        let be = backend();
        let h = be.open_ro(Path::new("/data")).unwrap();
        let mut cur = BackwardCursor::new(&be, &h);
        let mut got = [0u8; 16];
        cur.read_exact_before(&mut got, 16).unwrap();
        assert_eq!(
            &got[..],
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );
    }
}
