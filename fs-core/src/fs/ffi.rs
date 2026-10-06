//! The only module in the project where `unsafe` is allowed.
//!
//! The definitions follow `include/uapi/linux/fiemap.h` and
//! `include/uapi/linux/fs.h`.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use rustix::ioctl::{self, opcode, Direction, Updater};

// _IOWR('f', 11, struct fiemap), sizeof(struct fiemap) == 32
pub const FS_IOC_FIEMAP: ioctl::Opcode = opcode::from_components(
    Direction::ReadWrite,
    b'f',
    11,
    std::mem::size_of::<FiemapHeader>(),
);
// _IOWR(0x94, 54, struct file_dedupe_range), sizeof == 24
pub const FIDEDUPERANGE: ioctl::Opcode = opcode::from_components(
    Direction::ReadWrite,
    0x94,
    54,
    std::mem::size_of::<FileDedupeRangeHeader>(),
);
// rustix 1.0 removed the ioctl_* macro family; the opcodes above are computed
// with `opcode::from_components` and pinned here to the kernel UAPI values.
const _: () = assert!(FS_IOC_FIEMAP == 0xC020_660B);
const _: () = assert!(FIDEDUPERANGE == 0xC018_9436);

pub const FIEMAP_FLAG_SYNC: u32 = 0x0001;

pub const FIEMAP_EXTENT_LAST: u32 = 0x0001;
pub const FIEMAP_EXTENT_UNKNOWN: u32 = 0x0002;
pub const FIEMAP_EXTENT_DELALLOC: u32 = 0x0004;
pub const FIEMAP_EXTENT_ENCODED: u32 = 0x0008;
pub const FIEMAP_EXTENT_DATA_ENCRYPTED: u32 = 0x0080;
pub const FIEMAP_EXTENT_NOT_ALIGNED: u32 = 0x0100;
pub const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x0200;
pub const FIEMAP_EXTENT_DATA_TAIL: u32 = 0x0400;
pub const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x0800;
pub const FIEMAP_EXTENT_MERGED: u32 = 0x1000;
pub const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
/// The 2014 fiemap extension "the extent data is stored compressed"
/// (ocfs2-devel patch series; not in mainline `include/uapi/linux/fiemap.h`
/// today, where this table stops at 0x2000). btrfs marks its compressed
/// extents with `FIEMAP_EXTENT_ENCODED` instead — fscompress honors both.
pub const FIEMAP_EXTENT_DATA_COMPRESSED: u32 = 0x0040;

pub const FILE_DEDUPE_RANGE_SAME: i32 = 0;
pub const FILE_DEDUPE_RANGE_DIFFERS: i32 = 1;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct FiemapExtent {
    pub fe_logical: u64,
    pub fe_physical: u64,
    pub fe_length: u64,
    pub fe_reserved64: [u64; 2],
    pub fe_flags: u32,
    pub fe_reserved: [u32; 3],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct FiemapHeader {
    pub fm_start: u64,
    pub fm_length: u64,
    pub fm_flags: u32,
    pub fm_mapped_extents: u32,
    pub fm_extent_count: u32,
    pub fm_reserved: u32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct FileDedupeRangeInfo {
    pub dest_fd: i64,
    pub dest_offset: u64,
    pub bytes_deduped: u64,
    pub status: i32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct FileDedupeRangeHeader {
    pub src_offset: u64,
    pub src_length: u64,
    pub dest_count: u16,
    pub reserved1: u16,
    pub reserved2: u32,
}

// Ioctl numbers encode the size of the corresponding structure (`_IOWR`
// bakes it into the number), but FiemapExtent does not: a mismatch with the
// UAPI headers there would not produce an error from the kernel, and would
// instead silently corrupt the extent slot read stride.
const _: () = assert!(std::mem::size_of::<FiemapHeader>() == 32);
const _: () = assert!(std::mem::size_of::<FiemapExtent>() == 56);
const _: () = assert!(std::mem::size_of::<FileDedupeRangeHeader>() == 24);
const _: () = assert!(std::mem::size_of::<FileDedupeRangeInfo>() == 32);

const FIEMAP_BATCH: usize = 256;

/// Header plus FIEMAP_BATCH extent slots, laid out exactly as the kernel
/// expects behind the FS_IOC_FIEMAP pointer.
#[repr(C)]
struct FiemapBuf {
    hdr: FiemapHeader,
    exts: [FiemapExtent; FIEMAP_BATCH],
}
const _: () = assert!(std::mem::size_of::<FiemapBuf>() == 32 + FIEMAP_BATCH * 56);

/// One ioctl call: up to `count` extents, starting at `start`.
fn fiemap_range(file: &File, start: u64, length: u64, count: u32) -> io::Result<Vec<FiemapExtent>> {
    // The kernel writes up to fm_extent_count extent slots, so the fixed
    // buffer must hold them all; the only caller passes exactly FIEMAP_BATCH.
    assert!(
        count as usize <= FIEMAP_BATCH,
        "kernel writes count extent slots; the fixed buffer holds FIEMAP_BATCH"
    );

    let mut buf = FiemapBuf {
        hdr: FiemapHeader {
            fm_start: start,
            fm_length: length,
            // SYNC makes the kernel flush delayed writes; otherwise the
            // extent map of a freshly written file will be incomplete.
            fm_flags: FIEMAP_FLAG_SYNC,
            fm_mapped_extents: 0,
            fm_extent_count: count,
            fm_reserved: 0,
        },
        exts: [FiemapExtent::default(); FIEMAP_BATCH],
    };

    // SAFETY: the fd is valid while `file` lives; `buf` has exactly the
    // layout FS_IOC_FIEMAP expects — a header followed by FIEMAP_BATCH
    // extent slots, with count <= FIEMAP_BATCH requested. The mutating
    // Updater passes the kernel a pointer to the whole buffer.
    unsafe { ioctl::ioctl(file, Updater::<{ FS_IOC_FIEMAP }, _>::new(&mut buf))? };

    // The ioctl returned success, so the kernel filled in the header and
    // exactly fm_mapped_extents slots; their number does not exceed the
    // requested count.
    let n = (buf.hdr.fm_mapped_extents as usize).min(count as usize);
    Ok(buf.exts[..n].to_vec())
}

/// The full extent map of a file. Issues the ioctl as many times as needed.
pub fn fiemap_all(file: &File) -> io::Result<Vec<FiemapExtent>> {
    // The `fiemap_range` buffer is sized for this same batch.
    let batch = FIEMAP_BATCH as u32;
    let mut out = Vec::new();
    let mut start = 0u64;

    loop {
        let batch = fiemap_range(file, start, u64::MAX - start, batch)?;
        let Some(last) = batch.last().copied() else {
            break;
        };
        let done = last.fe_flags & FIEMAP_EXTENT_LAST != 0;
        let next = last.fe_logical.saturating_add(last.fe_length);
        out.extend_from_slice(&batch);
        // `next <= start` guards against looping forever if the kernel
        // returned something unexpected: without this check the loop would
        // be infinite.
        if done || next <= start {
            break;
        }
        start = next;
    }

    Ok(out)
}

/// A single FIDEDUPERANGE call with a single destination.
/// Returns `(status, bytes_deduped)`; `status` is one of the
/// `FILE_DEDUPE_RANGE_*` constants.
pub fn dedupe_one(
    src: &File,
    src_off: u64,
    len: u64,
    dst: &File,
    dst_off: u64,
) -> io::Result<(i32, u64)> {
    // A header followed by one info slot, as the ioctl requires.
    // Sizes: 24 + 32 == 56 bytes, no padding (24 is a multiple of 8).
    #[repr(C)]
    struct Arg {
        hdr: FileDedupeRangeHeader,
        info: FileDedupeRangeInfo,
    }

    const _: () = assert!(std::mem::size_of::<Arg>() == 56);

    let mut arg = Arg {
        hdr: FileDedupeRangeHeader {
            src_offset: src_off,
            src_length: len,
            dest_count: 1,
            reserved1: 0,
            reserved2: 0,
        },
        info: FileDedupeRangeInfo {
            dest_fd: i64::from(dst.as_raw_fd()),
            dest_offset: dst_off,
            bytes_deduped: 0,
            status: 0,
            reserved: 0,
        },
    };

    // SAFETY: both fds are valid while `src` and `dst` live; `arg` has
    // exactly the layout the ioctl expects — a header with dest_count == 1
    // and a single slot.
    // The kernel writes the outcome (status, bytes_deduped) back into the
    // same slot, so this call needs the mutating Updater as well.
    unsafe { ioctl::ioctl(src, Updater::<{ FIDEDUPERANGE }, _>::new(&mut arg))? };

    // A negative status is the errno of the specific destination.
    if arg.info.status < 0 {
        return Err(io::Error::from_raw_os_error(-arg.info.status));
    }
    Ok((arg.info.status, arg.info.bytes_deduped))
}

/// Recovers the raw errno from an `io::Error` as a typed value.
pub fn errno_of(e: &io::Error) -> Option<rustix::io::Errno> {
    rustix::io::Errno::from_io_error(e)
}

/// The block size of the filesystem that holds `path`.
pub fn fs_block_size(path: &Path) -> io::Result<u32> {
    // statx carries the filesystem block size in `stx_blksize`, the same
    // value statfs(2) reported in `f_bsize`.
    let st = rustix::fs::statx(
        rustix::fs::CWD,
        path,
        rustix::fs::AtFlags::empty(),
        rustix::fs::StatxFlags::empty(),
    )?;
    Ok(st.stx_blksize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_of_maps_os_errors_and_ignores_others() {
        use rustix::io::Errno;
        assert_eq!(
            errno_of(&io::Error::from_raw_os_error(1)),
            Some(Errno::PERM)
        );
        assert_eq!(errno_of(&io::Error::other("no errno")), None);
    }
}
