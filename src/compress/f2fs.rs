//! f2fs transparent-file-compression ioctls.
//!
//! The definitions follow `include/uapi/linux/f2fs.h`; the request numbers
//! were verified against the installed UAPI headers
//! (`/usr/include/linux/f2fs.h`) and the bit layout against
//! `asm-generic/ioctl.h` (`_IOC(dir, type, nr, size) =
//! (dir << 30) | (size << 16) | (type << 8) | nr`, `_IOC_READ = 2U`). The
//! kernel encodes RELEASE/RESERVE with `_IOR` even though the value is
//! copied back out of the kernel — the direction bit is cosmetic there and
//! we match the header encoding verbatim. The compress flag bit comes from
//! `include/uapi/linux/fs.h` (`FS_COMPR_FL`), read and written through the
//! generic `FS_IOC_GETFLAGS`/`FS_IOC_SETFLAGS` pair, which take a pointer
//! to a C `long` (64-bit on the Linux ABIs we build for).
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::fs::File;
use std::io;

use rustix::ioctl::{self, opcode, Getter, NoArg};

pub const F2FS_IOCTL_MAGIC: u8 = 0xf5;

// asm-generic/ioctl.h: _IOC(dir, type, nr, size) = (dir<<30)|(size<<16)|(type<<8)|nr;
// _IOC_NONE = 0, _IOC_READ = 2U. Kernel headers use _IOR for RELEASE/RESERVE
// even though the value is copied OUT of the kernel — the direction bit is
// cosmetic there; we match the header encoding verbatim (linux/f2fs.h).
pub const fn io(magic: u8, nr: u8) -> u32 {
    (magic as u32) << 8 | nr as u32
}
pub const fn ior(magic: u8, nr: u8, size: u32) -> u32 {
    (2 << 30) | (size << 16) | (magic as u32) << 8 | nr as u32
}

pub const F2FS_IOC_COMPRESS_FILE: ioctl::Opcode = io(F2FS_IOCTL_MAGIC, 24); // _IO(0xf5, 24)
pub const F2FS_IOC_DECOMPRESS_FILE: ioctl::Opcode = io(F2FS_IOCTL_MAGIC, 23); // _IO(0xf5, 23)
pub const F2FS_IOC_GET_COMPRESS_BLOCKS: ioctl::Opcode =
    ior(F2FS_IOCTL_MAGIC, 17, std::mem::size_of::<u64>() as u32); // _IOR(0xf5, 17, __u64)
pub const F2FS_IOC_RELEASE_COMPRESS_BLOCKS: ioctl::Opcode =
    ior(F2FS_IOCTL_MAGIC, 18, std::mem::size_of::<u64>() as u32); // _IOR(0xf5, 18, __u64)
pub const F2FS_IOC_RESERVE_COMPRESS_BLOCKS: ioctl::Opcode =
    ior(F2FS_IOCTL_MAGIC, 19, std::mem::size_of::<u64>() as u32); // _IOR(0xf5, 19, __u64)

// Pinned to the kernel UAPI values, like the fs-core opcodes.
const _: () = assert!(F2FS_IOC_COMPRESS_FILE == 0x0000_f518);
const _: () = assert!(F2FS_IOC_DECOMPRESS_FILE == 0x0000_f517);
const _: () = assert!(F2FS_IOC_GET_COMPRESS_BLOCKS == 0x8008_f511);
const _: () = assert!(F2FS_IOC_RELEASE_COMPRESS_BLOCKS == 0x8008_f512);
const _: () = assert!(F2FS_IOC_RESERVE_COMPRESS_BLOCKS == 0x8008_f513);

// include/uapi/linux/fs.h: FS_COMPR_FL, the FS_IOC_GETFLAGS/SETFLAGS inode
// flag that marks the file for f2fs compression.
pub const FS_COMPR_FL: u64 = 0x0000_0004;

// include/uapi/linux/fs.h: FS_IOC_GETFLAGS / FS_IOC_SETFLAGS —
// _IOW('f', 1/2, long) with size 8 on 64-bit ABIs.
const FS_IOC_GETFLAGS: ioctl::Opcode = opcode::read::<u64>(b'f', 1);
const FS_IOC_SETFLAGS: ioctl::Opcode = opcode::write::<u64>(b'f', 2);
const _: () = assert!(FS_IOC_GETFLAGS == 0x8008_6601);
const _: () = assert!(FS_IOC_SETFLAGS == 0x4008_6602);

/// `FS_IOC_SETFLAGS`: set `FS_COMPR_FL` on the file. f2fs (with
/// `compress_mode=user`) only honors the flag on an empty file, and only
/// when the mount carries `compress_algorithm`; other filesystems reject it
/// with `ENOTTY`/`EOPNOTSUPP` — callers classify the raw errno.
pub fn set_compress_flag(file: &File) -> io::Result<()> {
    // Read-modify-write: preserve the flags the kernel already carries.
    // SAFETY: the fd is valid while `file` lives; `Getter` passes a pointer
    // to its own buffer, which is exactly what `_IOR('f', 1, long)` promises
    // to fill. `u64` matches C `long` on 64-bit Linux.
    let flags: u64 = unsafe { ioctl::ioctl(file, Getter::<{ FS_IOC_GETFLAGS }, u64>::new())? };
    // SAFETY: `Setter` owns the value and passes a pointer to it; the kernel
    // only reads it, which is what `_IOW('f', 2, long)` promises.
    unsafe {
        ioctl::ioctl(
            file,
            ioctl::Setter::<{ FS_IOC_SETFLAGS }, u64>::new(flags | FS_COMPR_FL),
        )?
    };
    Ok(())
}

// include/uapi/linux/fs.h: FS_INLINE_DATA_FL — f2fs marks fresh files
// with it and parks small writes inside the inode; an inline inode
// refuses F2FS_IOC_RELEASE_COMPRESS_BLOCKS with EBUSY (live-verified).
pub const FS_INLINE_DATA_FL: u64 = 0x1000_0000;

/// `FS_IOC_SETFLAGS`: clear `FS_INLINE_DATA_FL`, keeping every other
/// flag (the caller sets `FS_COMPR_FL` first). f2fs only compresses
/// clusters, so the data must be forced out of the inode.
pub fn clear_inline_data_flag(file: &File) -> io::Result<()> {
    // SAFETY: as in `set_compress_flag` — the fd is valid, `Getter` owns the
    // output buffer the `_IOR('f', 1, long)` kernel handler fills.
    let flags: u64 = unsafe { ioctl::ioctl(file, Getter::<{ FS_IOC_GETFLAGS }, u64>::new())? };
    // SAFETY: as in `set_compress_flag` — `Setter` owns the value; the
    // kernel reads it from the `_IOW('f', 2, long)` pointer.
    unsafe {
        ioctl::ioctl(
            file,
            ioctl::Setter::<{ FS_IOC_SETFLAGS }, u64>::new(flags & !FS_INLINE_DATA_FL),
        )?
    };
    Ok(())
}

/// `FS_IOC_GETFLAGS`: whether `FS_COMPR_FL` is set.
pub fn has_compress_flag(file: &File) -> io::Result<bool> {
    // SAFETY: as in `set_compress_flag` — the fd is valid, `Getter` owns the
    // output buffer the `_IOR('f', 1, long)` kernel handler fills.
    let flags: u64 = unsafe { ioctl::ioctl(file, Getter::<{ FS_IOC_GETFLAGS }, u64>::new())? };
    Ok(flags & FS_COMPR_FL != 0)
}

/// `F2FS_IOC_COMPRESS_FILE`: force compression of the whole file. No
/// argument (a plain `_IO`). The file must already carry `FS_COMPR_FL` and
/// be written in compressible clusters; the kernel rewrites the extents in
/// place.
pub fn compress_file(file: &File) -> io::Result<()> {
    // SAFETY: the fd is valid while `file` lives; `NoArg` passes a null
    // pointer, which a plain `_IO` opcode expects.
    unsafe { ioctl::ioctl(file, NoArg::<{ F2FS_IOC_COMPRESS_FILE }>::new())? };
    Ok(())
}

/// `F2FS_IOC_DECOMPRESS_FILE`: the inverse of `compress_file`.
pub fn decompress_file(file: &File) -> io::Result<()> {
    // SAFETY: as in `compress_file` — valid fd, null-pointer `_IO`.
    unsafe { ioctl::ioctl(file, NoArg::<{ F2FS_IOC_DECOMPRESS_FILE }>::new())? };
    Ok(())
}

/// `F2FS_IOC_GET_COMPRESS_BLOCKS`: the number of compressed clusters
/// (cblocks) the file occupies. `_IOR(0xf5, 17, __u64)` — the kernel writes
/// the count out.
pub fn get_compress_blocks(file: &File) -> io::Result<u64> {
    // SAFETY: valid fd; `Getter` owns the `__u64` buffer the kernel fills.
    Ok(unsafe { ioctl::ioctl(file, Getter::<{ F2FS_IOC_GET_COMPRESS_BLOCKS }, u64>::new())? })
}

/// `F2FS_IOC_RELEASE_COMPRESS_BLOCKS`: release the compressed clusters'
/// physical space (the file keeps its logical size); returns the released
/// cblock count.
pub fn release_compress_blocks(file: &File) -> io::Result<u64> {
    // SAFETY: valid fd; `Getter` owns the `__u64` buffer the kernel fills
    // (the header's `_IOR` direction, matched verbatim).
    Ok(unsafe {
        ioctl::ioctl(
            file,
            Getter::<{ F2FS_IOC_RELEASE_COMPRESS_BLOCKS }, u64>::new(),
        )?
    })
}

/// `F2FS_IOC_RESERVE_COMPRESS_BLOCKS`: revert a release; returns the
/// reserved cblock count.
pub fn reserve_compress_blocks(file: &File) -> io::Result<u64> {
    // SAFETY: valid fd; `Getter` owns the `__u64` buffer the kernel fills
    // (the header's `_IOR` direction, matched verbatim).
    Ok(unsafe {
        ioctl::ioctl(
            file,
            Getter::<{ F2FS_IOC_RESERVE_COMPRESS_BLOCKS }, u64>::new(),
        )?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_kernel_encoding() {
        // asm-generic/ioctl.h: _IO = dir0|size0|magic<<8|nr;
        // _IOR = _IOC(READ=2, magic, nr, 8).
        assert_eq!(F2FS_IOC_COMPRESS_FILE, 0x0000_f518);
        assert_eq!(F2FS_IOC_DECOMPRESS_FILE, 0x0000_f517);
        assert_eq!(F2FS_IOC_GET_COMPRESS_BLOCKS, 0x8008_f511);
        assert_eq!(F2FS_IOC_RELEASE_COMPRESS_BLOCKS, 0x8008_f512);
        assert_eq!(F2FS_IOC_RESERVE_COMPRESS_BLOCKS, 0x8008_f513);
    }

    #[test]
    fn compr_flag_value_is_0x4() {
        // linux/fs.h FS_COMPR_FL, cited.
        assert_eq!(FS_COMPR_FL, 0x4);
    }

    #[test]
    fn inline_data_flag_value_is_0x10000000() {
        // linux/fs.h FS_INLINE_DATA_FL, cited.
        assert_eq!(FS_INLINE_DATA_FL, 0x1000_0000);
    }

    #[test]
    fn fs_ioc_flags_opcodes_match_kernel_encoding() {
        // _IOR('f', 1, long) / _IOW('f', 2, long), size 8 on 64-bit.
        assert_eq!(FS_IOC_GETFLAGS, 0x8008_6601);
        assert_eq!(FS_IOC_SETFLAGS, 0x4008_6602);
    }

    #[test]
    fn magic_is_0xf5() {
        assert_eq!(F2FS_IOCTL_MAGIC, 0xf5);
    }
}
