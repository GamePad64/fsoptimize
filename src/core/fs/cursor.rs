//! Buffered positional cursors for the fsdedup stages.
//!
//! Cursors are not `Read`/`Seek`: the position lives inside the cursor and
//! reads go through `pread` (via [`FsBackend::read_at`]), so any number of
//! cursors on one handle (and across threads) never interfere with each
//! other — no shared descriptor position.
//!
//! Both cursors are directional: [`ForwardCursor`] moves forward (hash
//! stage, right extension of a match), [`BackwardCursor`] moves backward
//! (left extension). On every window refill the cursor asks the kernel in
//! advance for the next window ([`FsBackend::advise_willneed`]) — the
//! prefetch matches the buffer bounds and overlaps with comparing the
//! current window.

use std::io;

use super::FsBackend;

/// Default window size: 1 syscall per 512 KiB instead of 128 on 4-KiB
/// blocks. Smaller — more syscalls; larger — page cache pressure with
/// many parallel workers.
pub const WINDOW: usize = 512 * 1024;

/// Reads exactly `buf.len()` bytes — used only by reference tests; the
/// working path moves data in cursor windows.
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

/// Asks the kernel to load the range ahead of time. An advisory hint: any
/// failure (range past EOF, old kernel, unsupported backend) simply means
/// "no prefetch" — reads work regardless.
fn prefetch<B: FsBackend>(backend: &B, h: &B::Handle, offset: u64, len: u64) {
    let _ = backend.advise_willneed(h, offset, len);
}

/// Forward buffered cursor: `read_exact_at(offset)` with `offset`
/// monotonically growing from window to window.
///
/// Jumping far ahead is fine: the window simply refills from the new
/// position (the buffer is not "invalidated" — nobody promised to preserve
/// it).
pub struct ForwardCursor<'a, B: FsBackend> {
    backend: &'a B,
    h: &'a B::Handle,
    buf: Vec<u8>,
    /// File offset of buf[0].
    win_start: u64,
    /// How many bytes of the buffer are actually read (the file tail may
    /// not fill it).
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

    /// Reads exactly `buf.len()` bytes at `offset`. The offset is expected
    /// to land in the current or next window; any offset is valid — being
    /// outside the window just triggers a refill.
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
        // Prefetching the next window overlaps with processing this one.
        prefetch(
            self.backend,
            self.h,
            offset + self.buf.len() as u64,
            self.buf.len() as u64,
        );
        // Read what is available: the file may not have a full window left
        // before EOF.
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

/// Backward buffered cursor: consumption walks toward the start of the
/// file, with the window `[win_end - buf.len(), win_end)` moving down.
pub struct BackwardCursor<'a, B: FsBackend> {
    backend: &'a B,
    h: &'a B::Handle,
    buf: Vec<u8>,
    /// Right window boundary (exclusive), already aligned to the actual
    /// read.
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

    /// Reads exactly `buf.len()` bytes ending at `end` (exclusive), i.e.
    /// the range `[end - buf.len(), end)`. The `end` is expected to
    /// decrease monotonically; an arbitrary `end` is also valid — the
    /// window refills.
    pub fn read_exact_before(&mut self, buf: &mut [u8], end: u64) -> io::Result<()> {
        // A hit requires the whole range [end - buf.len(), end) to lie
        // inside the window; a partial hit of the lower boundary means a
        // refill (the matcher reads downward, and a window filled flush
        // might not reach that far).
        let win_start = self.win_end - self.win_len as u64;
        if !(end <= self.win_end && end - buf.len() as u64 >= win_start) {
            self.refill(end)?;
        }
        // buf holds the last buf.len() bytes before end; inside the window
        // they start buf.len() bytes left of the end position.
        let start_in_win = self.win_len - (self.win_end - end) as usize - buf.len();
        buf.copy_from_slice(&self.buf[start_in_win..start_in_win + buf.len()]);
        Ok(())
    }

    fn refill(&mut self, end: u64) -> io::Result<()> {
        self.win_end = end;
        // Prefetch the next (lower) window.
        let low = end.saturating_sub(2 * self.buf.len() as u64);
        prefetch(self.backend, self.h, low, self.buf.len() as u64);
        // Window [start, end); near the start of the file it is smaller
        // than the full buffer.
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
    use crate::core::fs::fake::FakeBackend;
    use crate::core::id::FileId;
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
        // A sequential walk and a jump: both must yield the file's bytes.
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
        // The file is only 100_000 bytes: the window cannot be read in
        // full — we check window-boundary crossing with two reads inside
        // it.
        let mut got = [0u8; 4096];
        cur.read_exact_at(&mut got, 0).unwrap();
        assert_eq!(&got[..4], &[0, 1, 2, 3]);
        cur.read_exact_at(&mut got, 4096).unwrap();
        assert_eq!(&got[..4], &[0, 1, 2, 3]); // 4096 % 256 == 0
        // Right up against EOF: the last read hits the end of the file.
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
        // Jump backward: the bytes must match a direct read.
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
