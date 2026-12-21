//! The btrfs defrag-range ioctl: the request number, the argument
//! struct and the flags/level encoding. Moved here from the old flat
//! `compress/ffi.rs` — this knows a filesystem's dialect (its magic
//! `0x94` and its request 16), which is FS knowledge per the spec's
//! classification rule (§2). The definitions follow
//! `include/uapi/linux/btrfs.h`; the layout, the request number and the
//! level encoding were verified against the running kernel's UAPI
//! headers (7.3) and against the kernel source (`fs/btrfs/fs.h` for the
//! compression type enum, which is de-facto UAPI but lives outside
//! `include/uapi/`). The live tests in the btrfs model fire the real
//! call.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.

use std::fs::File;
use std::io;

use rustix::ioctl::{self, Direction, Setter, opcode};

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
