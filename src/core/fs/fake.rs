//! A backend over `Vec<u8>` for unit-testing the stages.
// crate-level API surface: items here serve other platform routes,
// alternate frontends, or tests that the single fsoptimize binary does not
// construct in its own build. Kept pub deliberately (family convention: the
// module tree is the public contract).
#![allow(dead_code)]

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::core::fs::{DedupOutcome, Extent, ExtentFlags, FIEMAP_EXTENT_LAST, FsBackend};
use crate::core::id::FileId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupOp {
    pub src: PathBuf,
    pub src_off: u64,
    pub dst: PathBuf,
    pub dst_off: u64,
    pub len: u64,
}

struct FakeFile {
    data: Vec<u8>,
    id: FileId,
    extents: Vec<Extent>,
}

#[derive(Debug, Clone)]
pub struct FakeHandle {
    path: PathBuf,
}

#[derive(Default)]
struct Inner {
    files: HashMap<PathBuf, FakeFile>,
    ops: Vec<DedupOp>,
    next_phys: u64,
}

#[derive(Default)]
pub struct FakeBackend {
    inner: Mutex<Inner>,
}

impl FakeBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a file with a single solid extent; the physical address is
    /// issued synthetically and never overlaps other files.
    pub fn add_file(&self, path: impl Into<PathBuf>, data: Vec<u8>, id: FileId) {
        let mut inner = self.inner.lock().unwrap();
        let physical = inner.next_phys;
        inner.next_phys += (data.len() as u64).max(1) + (1 << 30);
        let extents = vec![Extent {
            logical: 0,
            physical,
            len: data.len() as u64,
            flags: ExtentFlags(FIEMAP_EXTENT_LAST),
        }];
        inner
            .files
            .insert(path.into(), FakeFile { data, id, extents });
    }

    /// Replaces the extent map — for hole, preallocation, and inline tests.
    pub fn set_extents(&self, path: impl AsRef<Path>, extents: Vec<Extent>) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .files
            .get_mut(path.as_ref())
            .expect("set_extents on a nonexistent file")
            .extents = extents;
    }

    pub fn ops(&self) -> Vec<DedupOp> {
        self.inner.lock().unwrap().ops.clone()
    }

    pub fn content(&self, path: impl AsRef<Path>) -> Vec<u8> {
        self.inner.lock().unwrap().files[path.as_ref()].data.clone()
    }
}

fn not_found() -> io::Error {
    // Errno-shaped (ENOENT) so the callers' skip classification sees the
    // same thing the real backends produce; the raw number is 2 on every
    // supported platform.
    io::Error::from_raw_os_error(2)
}

impl FsBackend for FakeBackend {
    type Handle = FakeHandle;

    fn open_ro(&self, path: &Path) -> io::Result<FakeHandle> {
        let inner = self.inner.lock().unwrap();
        if inner.files.contains_key(path) {
            Ok(FakeHandle {
                path: path.to_path_buf(),
            })
        } else {
            Err(not_found())
        }
    }

    fn open_rw(&self, path: &Path) -> io::Result<FakeHandle> {
        self.open_ro(path)
    }

    fn file_id(&self, h: &FakeHandle) -> io::Result<FileId> {
        let inner = self.inner.lock().unwrap();
        inner.files.get(&h.path).map(|f| f.id).ok_or_else(not_found)
    }

    fn size(&self, h: &FakeHandle) -> io::Result<u64> {
        let inner = self.inner.lock().unwrap();
        inner
            .files
            .get(&h.path)
            .map(|f| f.data.len() as u64)
            .ok_or_else(not_found)
    }

    fn extents(&self, h: &FakeHandle) -> io::Result<Vec<Extent>> {
        let inner = self.inner.lock().unwrap();
        inner
            .files
            .get(&h.path)
            .map(|f| f.extents.clone())
            .ok_or_else(not_found)
    }

    fn read_at(&self, h: &FakeHandle, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let inner = self.inner.lock().unwrap();
        let f = inner.files.get(&h.path).ok_or_else(not_found)?;
        let start = offset.min(f.data.len() as u64) as usize;
        let n = buf.len().min(f.data.len() - start);
        buf[..n].copy_from_slice(&f.data[start..start + n]);
        Ok(n)
    }

    fn dedup(
        &self,
        src: &FakeHandle,
        src_off: u64,
        dst: &FakeHandle,
        dst_off: u64,
        len: u64,
    ) -> io::Result<DedupOutcome> {
        let mut inner = self.inner.lock().unwrap();
        let a = &inner.files.get(&src.path).ok_or_else(not_found)?.data;
        let b = &inner.files.get(&dst.path).ok_or_else(not_found)?.data;

        let (s, d, l) = (src_off as usize, dst_off as usize, len as usize);
        if s + l > a.len() || d + l > b.len() {
            // EINVAL, errno-shaped like `not_found` above (22 everywhere).
            return Err(io::Error::from_raw_os_error(22));
        }
        // Mirrors the kernel's behavior: compare the bytes, and only on a
        // match declare the operation performed.
        if a[s..s + l] != b[d..d + l] {
            return Ok(DedupOutcome::Differs);
        }
        inner.ops.push(DedupOp {
            src: src.path.clone(),
            src_off,
            dst: dst.path.clone(),
            dst_off,
            len,
        });
        Ok(DedupOutcome::Deduped(len))
    }
}
