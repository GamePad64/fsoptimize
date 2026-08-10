//! Единственный модуль проекта, где разрешён `unsafe`.
//!
//! Определения соответствуют `include/uapi/linux/fiemap.h` и
//! `include/uapi/linux/fs.h`.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

// _IOWR('f', 11, struct fiemap), sizeof(struct fiemap) == 32
pub const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
// _IOWR(0x94, 54, struct file_dedupe_range), sizeof == 24
pub const FIDEDUPERANGE: libc::c_ulong = 0xC018_9436;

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

// Ioctl-номера кодируют размер соответствующей структуры (`_IOWR` зашивает
// его в номер), а FiemapExtent — нет: расхождение с UAPI-заголовками там не
// даст ошибки от ядра, а тихо собьёт шаг чтения слотов экстентов.
const _: () = assert!(std::mem::size_of::<FiemapHeader>() == 32);
const _: () = assert!(std::mem::size_of::<FiemapExtent>() == 56);
const _: () = assert!(std::mem::size_of::<FileDedupeRangeHeader>() == 24);
const _: () = assert!(std::mem::size_of::<FileDedupeRangeInfo>() == 32);

/// Один вызов ioctl: до `count` экстентов, начиная с `start`.
fn fiemap_range(file: &File, start: u64, length: u64, count: u32) -> io::Result<Vec<FiemapExtent>> {
    let hdr_size = std::mem::size_of::<FiemapHeader>();
    let ext_size = std::mem::size_of::<FiemapExtent>();
    let total = hdr_size + count as usize * ext_size;
    let mut buf: Vec<u64> = vec![0; total.div_ceil(8)];

    // SAFETY: `buf` выделен под `total` байт и выровнен на 8 (элемент — u64),
    // что покрывает требования выравнивания FiemapHeader и FiemapExtent.
    // Заголовок целиком помещается в начало буфера.
    unsafe {
        let hdr = buf.as_mut_ptr().cast::<FiemapHeader>();
        std::ptr::write(
            hdr,
            FiemapHeader {
                fm_start: start,
                fm_length: length,
                // SYNC заставляет ядро сбросить отложенные записи, иначе карта
                // экстентов только что записанного файла будет неполной.
                fm_flags: FIEMAP_FLAG_SYNC,
                fm_mapped_extents: 0,
                fm_extent_count: count,
                fm_reserved: 0,
            },
        );
    }

    // SAFETY: fd валиден, пока жив `file`; буфер соответствует контракту
    // FS_IOC_FIEMAP — заголовок и `count` слотов под экстенты следом.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: ioctl вернул успех, значит ядро заполнило заголовок и ровно
    // fm_mapped_extents слотов, а их число не превышает запрошенный count.
    unsafe {
        let hdr = std::ptr::read(buf.as_ptr().cast::<FiemapHeader>());
        let n = (hdr.fm_mapped_extents as usize).min(count as usize);
        let first = buf
            .as_ptr()
            .cast::<u8>()
            .add(hdr_size)
            .cast::<FiemapExtent>();
        Ok(std::slice::from_raw_parts(first, n).to_vec())
    }
}

/// Полная карта экстентов файла. Вызывает ioctl столько раз, сколько нужно.
pub fn fiemap_all(file: &File) -> io::Result<Vec<FiemapExtent>> {
    const BATCH: u32 = 256;
    let mut out = Vec::new();
    let mut start = 0u64;

    loop {
        let batch = fiemap_range(file, start, u64::MAX - start, BATCH)?;
        let Some(last) = batch.last().copied() else {
            break;
        };
        let done = last.fe_flags & FIEMAP_EXTENT_LAST != 0;
        let next = last.fe_logical.saturating_add(last.fe_length);
        out.extend_from_slice(&batch);
        // `next <= start` защищает от зацикливания, если ядро вернуло что-то
        // неожиданное: без этой проверки цикл был бы бесконечным.
        if done || next <= start {
            break;
        }
        start = next;
    }

    Ok(out)
}

/// Один вызов FIDEDUPERANGE с единственным получателем.
/// Возвращает `(status, bytes_deduped)`; `status` — одна из констант
/// `FILE_DEDUPE_RANGE_*`.
pub fn dedupe_one(
    src: &File,
    src_off: u64,
    len: u64,
    dst: &File,
    dst_off: u64,
) -> io::Result<(i32, u64)> {
    // Заголовок и один info-слот подряд, как того требует ioctl.
    // Размеры: 24 + 32 == 56 байт, padding отсутствует (24 кратно 8).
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

    // SAFETY: оба fd валидны, пока живы `src` и `dst`; `arg` имеет ровно тот
    // layout, который ждёт ioctl — заголовок с dest_count == 1 и один слот.
    let rc = unsafe { libc::ioctl(src.as_raw_fd(), FIDEDUPERANGE, std::ptr::addr_of_mut!(arg)) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    // Отрицательный status — это errno конкретного получателя.
    if arg.info.status < 0 {
        return Err(io::Error::from_raw_os_error(-arg.info.status));
    }
    Ok((arg.info.status, arg.info.bytes_deduped))
}

/// Размер блока файловой системы, на которой лежит `path`.
pub fn fs_block_size(path: &Path) -> io::Result<u32> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: libc::statfs — POD-структура из одних целочисленных полей;
    // нулевой битовый паттерн — валидное значение для каждого из них.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` — валидная NUL-терминированная строка, живущая до конца
    // вызова; `st` — корректно выровненная область под statfs.
    let rc = unsafe { libc::statfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.f_bsize as u32)
}
