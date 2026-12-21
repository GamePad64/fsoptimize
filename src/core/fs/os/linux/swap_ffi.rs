//! The `renameat2(RENAME_EXCHANGE)` primitive and its path helper: the
//! generic Linux name-swap plumbing the rewrite protocols sit on
//! (`include/uapi/linux/fs.h`), moved here from the old flat
//! `compress/ffi.rs` — it knows no filesystem, only the kernel's VFS
//! interface (spec §2).

use std::fs::File;
use std::io;
use std::os::raw::c_int;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags, RenameFlags, open, renameat_with};
use rustix::ioctl::{self, Direction, IntegerSetter, opcode};

// _IOW(0x94, 9, int), the FICLONE source-fd argument (include/uapi/linux/fs.h).
pub const FICLONE: ioctl::Opcode =
    opcode::from_components(Direction::Write, 0x94, 9, std::mem::size_of::<c_int>());
// Pinned to the kernel UAPI value.
const _: () = assert!(FICLONE == 0x4004_9409);

/// `FICLONE`: reflink-clone the whole source file into `dst`. The kernel
/// shares the extents between both files; on filesystems without reflink
/// support the call fails with `EOPNOTSUPP` (the caller refuses the file
/// with an explicit skip reason rather than falling back to a full copy,
/// spec section 2.4).
pub fn ficlone(dst: &File, src: &File) -> io::Result<()> {
    // SAFETY: both fds are valid while `dst` and `src` live; the integer
    // argument is the source fd, which is exactly what FICLONE's `_IOW`
    // with an `int` expects.
    unsafe {
        ioctl::ioctl(
            dst,
            IntegerSetter::<{ FICLONE }>::new_usize(src.as_raw_fd() as usize),
        )?;
    }
    Ok(())
}

// include/uapi/linux/fs.h.
/// Splits a path into its parent directory and bare file name, resolving
/// a missing (or empty) parent to the cwd — the same convention
/// `create_temp` uses for the sibling temporary.
pub(crate) fn parent_dir(path: &Path) -> io::Result<(PathBuf, std::ffi::OsString)> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a file path: {}", path.display()),
        )
    })?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok((dir, name.to_os_string()))
}

/// `renameat2(RENAME_EXCHANGE)`, via rustix's safe `renameat_with`:
/// atomically swap the two directory entries. After the call, `a` names
/// what `b` named and vice versa — the swap is one kernel step, so every
/// observer sees either complete state, never a mix (the crash-safety
/// contract of spec section 2.4 rests on this). Each path is resolved
/// against its own parent's directory fd, not the cwd.
pub fn rename_exchange(a: &Path, b: &Path) -> io::Result<()> {
    let (a_dir, a_name) = parent_dir(a)?;
    let (b_dir, b_name) = parent_dir(b)?;
    let a_fd = open(&a_dir, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    let b_fd = open(&b_dir, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    renameat_with(&a_fd, &a_name, &b_fd, &b_name, RenameFlags::EXCHANGE).map_err(io::Error::from)
}
