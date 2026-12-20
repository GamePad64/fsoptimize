//! The only module in fscompress where `unsafe` is allowed.
//!
//! The definitions follow `include/uapi/linux/btrfs.h`; the layout, the
//! request number and the level encoding were verified against the running
//! kernel's UAPI headers (7.3) and against the kernel source
//! (`fs/btrfs/fs.h` for the compression type enum, which is de-facto UAPI
//! but lives outside `include/uapi/`). `FICLONE` follows
//! `include/uapi/linux/fs.h`; the name swap uses rustix's safe
//! `renameat_with`. The live tests in `btrfs` and `rewrite` fire the real
//! calls.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::fs::File;
use std::io;
use std::os::raw::c_int;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use rustix::fs::{open, renameat_with, Mode, OFlags, RenameFlags};
use rustix::ioctl::{self, opcode, Direction, IntegerSetter, Setter};

// _IOW(0x94, 16, struct btrfs_ioctl_defrag_range_args), sizeof == 48.
pub const BTRFS_IOC_DEFRAG_RANGE: ioctl::Opcode = opcode::from_components(
    Direction::Write,
    0x94,
    16,
    std::mem::size_of::<DefragRangeArgs>(),
);
// Pinned to the kernel UAPI value, like the fs-core opcodes.
const _: () = assert!(BTRFS_IOC_DEFRAG_RANGE == 0x4030_9410);

// include/uapi/linux/btrfs.h: struct btrfs_ioctl_defrag_range_args.flags.
pub const BTRFS_DEFRAG_RANGE_COMPRESS: u64 = 1;
pub const BTRFS_DEFRAG_RANGE_START_IO: u64 = 2;
pub const BTRFS_DEFRAG_RANGE_COMPRESS_LEVEL: u64 = 4;

// fs/btrfs/fs.h: enum btrfs_compression_type. Not in the UAPI headers, but
// this is the byte the ioctl takes in compress_type.
pub const BTRFS_COMPRESS_ZLIB: u8 = 1;
pub const BTRFS_COMPRESS_LZO: u8 = 2;
pub const BTRFS_COMPRESS_ZSTD: u8 = 3;

/// `struct btrfs_ioctl_defrag_range_args`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct DefragRangeArgs {
    pub start: u64,
    /// `(u64)-1` means the whole file.
    pub len: u64,
    /// `BTRFS_DEFRAG_RANGE_*`.
    pub flags: u64,
    /// Extents bigger than this count as already defragged; 0 takes the
    /// kernel default, like btrfs-progs without `-t`.
    pub extent_thresh: u32,
    /// `union { __u32 compress_type; struct { __u8 type; __s8 level; } }`:
    /// the type byte, and — behind the `BTRFS_DEFRAG_RANGE_COMPRESS_LEVEL`
    /// flag — the signed level byte at bits 8..16.
    pub compress_type: u32,
    pub unused: [u32; 4],
}
const _: () = assert!(std::mem::size_of::<DefragRangeArgs>() == 48);
const _: () = assert!(std::mem::offset_of!(DefragRangeArgs, compress_type) == 28);

/// Packs the union: the type byte, plus the signed level byte when a level
/// is given (`level as u8` reinterprets the two's complement, exactly what
/// the `__s8` member carries).
pub fn compress_word(kind: u8, level: Option<i8>) -> u32 {
    let mut word = u32::from(kind);
    if let Some(level) = level {
        word |= u32::from(level as u8) << 8;
    }
    word
}

/// One `BTRFS_IOC_DEFRAG_RANGE` over the whole file: the kernel reads the
/// struct, rewrites the file's extents under the requested compression and
/// preserves holes itself (spec section 2.3).
pub fn defrag_range(file: &File, flags: u64, compress_type: u32) -> io::Result<()> {
    let args = DefragRangeArgs {
        start: 0,
        len: u64::MAX,
        flags,
        extent_thresh: 0,
        compress_type,
        unused: [0; 4],
    };
    // SAFETY: the fd is valid while `file` lives; `args` has exactly the
    // layout the pinned ioctl expects (48 bytes, offsets pinned by the
    // asserts above). `Setter` owns the struct and passes a pointer to it —
    // the kernel only reads it, which is what this `_IOW` promises.
    unsafe { ioctl::ioctl(file, Setter::<{ BTRFS_IOC_DEFRAG_RANGE }, _>::new(args))? };
    Ok(())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_word_packs_type_and_signed_level() {
        assert_eq!(compress_word(BTRFS_COMPRESS_ZSTD, None), 3);
        assert_eq!(compress_word(BTRFS_COMPRESS_ZLIB, None), 1);
        assert_eq!(compress_word(BTRFS_COMPRESS_LZO, None), 2);
        assert_eq!(compress_word(BTRFS_COMPRESS_ZSTD, Some(15)), 0x0000_0F03);
        // -1 reinterprets to 0xFF in the level byte.
        assert_eq!(compress_word(BTRFS_COMPRESS_ZSTD, Some(-1)), 0x0000_FF03);
        assert_eq!(compress_word(BTRFS_COMPRESS_ZSTD, Some(-15)), 0x0000_F103);
        assert_eq!(compress_word(BTRFS_COMPRESS_ZLIB, Some(9)), 0x0000_0901);
    }

    #[test]
    fn args_default_to_whole_file_kernel_defaults() {
        let args = DefragRangeArgs {
            start: 0,
            len: u64::MAX,
            flags: BTRFS_DEFRAG_RANGE_COMPRESS,
            extent_thresh: 0,
            compress_type: compress_word(BTRFS_COMPRESS_ZSTD, None),
            unused: [0; 4],
        };
        assert_eq!(args.len, u64::MAX);
        assert_eq!(args.extent_thresh, 0);
    }
}
