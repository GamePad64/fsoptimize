//! The Windows backend (os-port tasks 3-4): sparse-file punching and
//! retrieval-pointer discovery per spec §3.2, plus ReFS block cloning
//! (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) per spec §3.3.
//!
//! Every constant, struct and control code below is verified against the
//! vendored windows-sys 0.61.2 sources (`Win32::System::Ioctl`,
//! `Win32::Storage::FileSystem`, `Win32::System::IO`) and the Microsoft
//! Win32 API documents; the const-assert block pins the layouts the byte
//! math depends on, so a windows-sys upgrade that moved a field fails the
//! build instead of silently corrupting an extent map.
//!
//! Verification notes that shaped the code (spec §2.2 discipline):
//! - `FSCTL_SET_ZERO_DATA` takes a `FILE_ZERO_DATA_INFORMATION`
//!   `{FileOffset, BeyondFinalZero}` — the plan's "START_ZERO_DATA" name
//!   does not exist in the headers (windows-sys 0.61.2
//!   `Win32::System::Ioctl::FILE_ZERO_DATA_INFORMATION`, winioctl.h).
//! - On a NON-sparse file the same control code *writes and allocates*
//!   real zeros instead of deallocating (FSCTL_SET_ZERO_DATA docs,
//!   Remarks) — so `FSCTL_SET_SPARSE` before punching is a correctness
//!   requirement, not an optimization. The tool's punch primitive
//!   (fsparse) always marks sparse first; the backend exposes the two
//!   steps separately so the order is visible at the call site.
//! - `Lcn == -1` in a retrieval-pointer map marks an unallocated sparse
//!   region or a partially allocated compression unit
//!   (RETRIEVAL_POINTERS_BUFFER docs, `Lcn` member); the pure walk that
//!   interprets the map lives in [`super`] (platform-free, unit-tested
//!   everywhere), this module only performs the ioctl and parses bytes.
//! - Block cloning (spec §3.3's verify-at-impl marker): the clone
//!   granularity is the ReFS volume cluster size — 4 KiB by default,
//!   64 KiB at format time (Block Cloning docs) — exactly the value
//!   [`fs_block_size`] reports, so the pipeline's block-size alignment is
//!   the required alignment, nothing new. The region cap (< 4 GiB) is
//!   pinned in [`super::MAX_CLONE_REGION`]; the plan chunks at 16 MiB.
//! - std maps only `ERROR_CALL_NOT_IMPLEMENTED` to
//!   `ErrorKind::Unsupported` on Windows, so the ioctl error paths
//!   classify `ERROR_NOT_SUPPORTED`/`ERROR_INVALID_FUNCTION` themselves
//!   ([`super::win32_unsupported_volume_error`]) — the classification the
//!   empirical probe and the tools' skip accounting expect.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, GetLastError};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_COMPRESSED, FILE_NAME_NORMALIZED,
    FILE_STANDARD_INFO, FileStandardInfo, GetCompressedFileSizeW, GetDiskFreeSpaceW,
    GetFileAttributesW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, GetVolumeInformationByHandleW, GetVolumeInformationW,
    GetVolumePathNameW, INVALID_FILE_ATTRIBUTES, INVALID_FILE_SIZE, VOLUME_NAME_DOS,
    WOF_PROVIDER_FILE, WofIsExternalFile,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::{
    DUPLICATE_EXTENTS_DATA, FILE_PROVIDER_EXTERNAL_INFO_V1, FILE_SET_SPARSE_BUFFER,
    FILE_ZERO_DATA_INFORMATION, FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_GET_RETRIEVAL_POINTERS,
    FSCTL_SET_COMPRESSION, FSCTL_SET_EXTERNAL_BACKING, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA,
    RETRIEVAL_POINTERS_BUFFER, RETRIEVAL_POINTERS_BUFFER_0, STARTING_VCN_INPUT_BUFFER,
    WOF_EXTERNAL_INFO,
};
use windows_sys::Win32::System::SystemServices::{
    FILE_SUPPORTS_BLOCK_REFCOUNTING, FILE_SUPPORTS_SPARSE_FILES,
};

use crate::core::fs::os::{
    RetrievalMap, clone_region_legal, flags_support_sparse_files, parse_retrieval_pointers,
    retrieval_extents, win32_dedup_verdict,
};
use crate::core::fs::{DedupOutcome, Extent, FsBackend};
use crate::core::id::FileId;

/// The Windows backend: extent discovery via `FSCTL_GET_RETRIEVAL_POINTERS`,
/// plain std reads; punching goes through the tool's punch primitive
/// ([`set_sparse`] + [`zero_data`]); dedup is ReFS block cloning
/// ([`duplicate_extents`], os-port task 4).
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsBackend;

impl FsBackend for WindowsBackend {
    type Handle = File;

    fn open_ro(&self, path: &Path) -> io::Result<File> {
        File::open(path)
    }

    fn open_rw(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(path)
    }

    fn file_id(&self, h: &File) -> io::Result<FileId> {
        file_id_of(h)
    }

    fn size(&self, h: &File) -> io::Result<u64> {
        Ok(h.metadata()?.len())
    }

    fn extents(&self, h: &File) -> io::Result<Vec<Extent>> {
        let size = h.metadata()?.len();
        let cluster = cluster_of(h)? as u64;
        // One reusable output buffer across the whole walk: `retrieval_call`
        // grows it when the kernel answers ERROR_MORE_DATA.
        let mut buf = Vec::new();
        retrieval_extents(|vcn| retrieval_call(h, vcn, &mut buf), cluster, size)
    }

    fn read_at(&self, h: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        use std::os::windows::fs::FileExt;
        // seek_read carries its own OVERLAPPED offset and never moves the
        // shared cursor; nothing else in the pipeline reads through the
        // cursor, so the documented mixing hazard does not apply.
        h.seek_read(buf, offset)
    }

    /// Range dedup via [`duplicate_extents`] (ReFS block cloning). The
    /// ioctl shares-or-errors; it does not compare bytes — `Differs` is
    /// unreachable from it, because the decision layer has already proven
    /// the ranges identical (extend_match) before calling. Volume without
    /// block cloning (NTFS and everything else) → `Unsupported`, the
    /// normal skip.
    fn dedup(
        &self,
        src: &File,
        src_off: u64,
        dst: &File,
        dst_off: u64,
        len: u64,
    ) -> io::Result<DedupOutcome> {
        if len == 0 {
            // The contract's legitimate no-op (see the trait docs).
            return Ok(DedupOutcome::Deduped(0));
        }
        match duplicate_extents(src, src_off, dst, dst_off, len) {
            // All-or-nothing: the call shares exactly `len` bytes or fails.
            Ok(()) => Ok(DedupOutcome::Deduped(len)),
            Err(e) => win32_dedup_verdict(e),
        }
    }
}

/// The cluster size of the volume holding `path` —
/// `sectors-per-cluster × bytes-per-sector` from `GetDiskFreeSpaceW`,
/// which insists on a volume root with a trailing backslash, so the path
/// is resolved to its mount point first (`GetVolumePathNameW`). This is
/// the Windows analog of Linux's statx block size and macOS's `f_bsize`.
pub fn fs_block_size(path: &Path) -> io::Result<u32> {
    let root = volume_root(path)?;
    let (mut sectors_per_cluster, mut bytes_per_sector) = (0u32, 0u32);
    let (mut free_clusters, mut total_clusters) = (0u32, 0u32);
    // GetDiskFreeSpaceW (fileapi.h): lpRootPathName must be the root
    // directory with a trailing backslash.
    if unsafe {
        GetDiskFreeSpaceW(
            root.as_ptr(),
            &mut sectors_per_cluster,
            &mut bytes_per_sector,
            &mut free_clusters,
            &mut total_clusters,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    sectors_per_cluster.checked_mul(bytes_per_sector).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "volume cluster size overflows: {sectors_per_cluster} sectors × {bytes_per_sector} bytes"
            ),
        )
    })
}

/// The volume's filesystem name ("NTFS", "ReFS", "FAT32") for the volume
/// holding `path` — purely informational, like the macOS `statfs`
/// `f_fstypename`: support is decided by the empirical probe, and this
/// enriches the unsupported-class skip the report owes the user.
pub fn fs_type_name(path: &Path) -> io::Result<String> {
    let root = volume_root(path)?;
    let mut flags = 0u32;
    // "NTFS"/"ReFS"/"FAT32" and friends fit far below the documented
    // MAX_PATH+1 char ceiling for this buffer.
    let mut name = [0u16; 64];
    if unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            name.as_mut_ptr(),
            name.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(wide_to_string(&name))
}

/// The volume serial number of the volume holding `path` — the probe's
/// per-device cache key (the analog of `st_dev` on Unix). Directories have
/// no openable std handle, so this goes by path, not by handle.
pub fn volume_serial(path: &Path) -> io::Result<u32> {
    let root = volume_root(path)?;
    let mut serial = 0u32;
    if unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(serial)
}

/// Whether the volume holding the open `file` can carry sparse files at
/// all (`GetVolumeInformationByHandleW` → `FILE_SUPPORTS_SPARSE_FILES`,
/// spec §3.2's detection). Informational in this family — the empirical
/// punch probe decides support — but it is the diagnosis behind a
/// not-supported-here punch refusal.
pub fn volume_sparse_files<F: std::os::windows::io::AsRawHandle>(file: &F) -> io::Result<bool> {
    Ok(flags_support_sparse_files(volume_flags(file)?))
}

/// Whether the volume reports block cloning at all
/// (`FILE_SUPPORTS_BLOCK_REFCOUNTING` — the fileapi.h flag table's own
/// marker that `FSCTL_DUPLICATE_EXTENTS_TO_FILE` is a supported operation,
/// spec §3.3's detection). Diagnostic like [`volume_sparse_files`]: the
/// empirical dedup probe decides, the flag only explains a refusal.
pub fn volume_block_refcounting(file: &File) -> io::Result<bool> {
    Ok(volume_flags(file)? & FILE_SUPPORTS_BLOCK_REFCOUNTING != 0)
}

/// The `GetVolumeInformationByHandleW` flag word for the volume behind an
/// open file handle (the detection call of spec §3.2/§3.3).
fn volume_flags<F: std::os::windows::io::AsRawHandle>(file: &F) -> io::Result<u32> {
    let mut flags = 0u32;
    if unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(flags)
}

/// Shares the byte range `[src_off, src_off + len)` of `src` into
/// `[dst_off, dst_off + len)` of `dst`
/// (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`, input `DUPLICATE_EXTENTS_DATA{...}`
/// — the struct's `FileHandle` is the SOURCE; the destination is the
/// `hDevice` the control code is issued against, per the docs).
///
/// The Block Cloning restrictions that remain the caller's job (the docs'
/// "Restrictions and Remarks"): both regions cluster-aligned — `caps.
/// block_size` on ReFS *is* the clone granularity, the volume cluster size
/// (4 KiB default, 64 KiB at format time) — region below 4 GiB
/// ([`super::clone_region_legal`], refused here as the caller bug it
/// would be), destination within EOF, same-file regions non-overlapping,
/// both files on the same ReFS volume with matching Integrity Streams and
/// matching sparseness.
///
/// Errors surface RAW — deliberately unlike [`set_sparse`]/[`zero_data`],
/// which classify through [`classify_ioctl`]. This call's consumers are
/// the two places that match the raw codes themselves
/// ([`super::win32_dedup_verdict`] for the backend, the capability
/// probe's guard), and a pre-classified error would have its
/// `raw_os_error()` erased — the codes 1/50 both match on would never
/// arrive, and "volume without block cloning" would turn into a
/// generic failure instead of the designed unsupported skip (the
/// double-classification bug the task 4 review caught; this module is
/// the one place the raw discipline differs, and now it says so).
pub fn duplicate_extents(
    src: &File,
    src_off: u64,
    dst: &File,
    dst_off: u64,
    len: u64,
) -> io::Result<()> {
    if !clone_region_legal(len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "block clone region of {len} bytes exceeds the {}-byte maximum \
                 (the caller must chunk)",
                crate::core::fs::os::MAX_CLONE_REGION
            ),
        ));
    }
    let de = DUPLICATE_EXTENTS_DATA {
        FileHandle: src.as_raw_handle(),
        SourceFileOffset: offset_i64(src_off)?,
        TargetFileOffset: offset_i64(dst_off)?,
        // `len < 4 GiB` is checked above, so the i64 cast cannot wrap.
        ByteCount: len as i64,
    };
    let res = unsafe {
        device_io_control(
            dst,
            FSCTL_DUPLICATE_EXTENTS_TO_FILE,
            std::ptr::from_ref(&de).cast(),
            size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
            std::ptr::null_mut(),
            0,
        )
    };
    // No classify_ioctl here — see the doc comment above: the consumers
    // match the raw codes, and a pre-classified error would blind them.
    set_done(res)
}

/// One file offset as the `LARGE_INTEGER` the input structs carry — a
/// file whose offsets exceed `i64::MAX` does not exist on Windows.
fn offset_i64(offset: u64) -> io::Result<i64> {
    i64::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflows i64"))
}

/// Marks `file` sparse (`FSCTL_SET_SPARSE`, input
/// `FILE_SET_SPARSE_BUFFER{SetSparse: TRUE}`). Idempotent on an
/// already-sparse file. This must precede every [`zero_data`] call:
/// `FSCTL_SET_ZERO_DATA` on a NON-sparse file writes and allocates real
/// zeros (see the module notes) — the exact opposite of a punch. A volume
/// without sparse support refuses the mark, classified into the
/// unsupported class the tools expect — with the volume's own
/// `FILE_SUPPORTS_SPARSE_FILES` answer attached when it is missing, so an
/// unsupported skip on FAT/exFAT says why (the flag never *decides*
/// anything; the empirical probe does).
pub fn set_sparse<F: std::os::windows::io::AsRawHandle>(file: &F) -> io::Result<()> {
    let on = FILE_SET_SPARSE_BUFFER { SetSparse: 1 };
    let res = unsafe {
        device_io_control(
            file,
            FSCTL_SET_SPARSE,
            std::ptr::from_ref(&on).cast(),
            size_of::<FILE_SET_SPARSE_BUFFER>() as u32,
            std::ptr::null_mut(),
            0,
        )
    };
    set_done(res).map_err(|e| {
        if crate::core::fs::os::win32_unsupported_volume_error(&e) {
            match volume_sparse_files(file) {
                Ok(false) => io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "this volume does not support sparse files \
                         (FILE_SUPPORTS_SPARSE_FILES absent): {e}"
                    ),
                ),
                _ => classify_ioctl("FSCTL_SET_SPARSE", e),
            }
        } else {
            e
        }
    })
}

/// Deallocates the zero range `[offset, offset + len)` of a *sparse* file
/// (`FSCTL_SET_ZERO_DATA`, input `FILE_ZERO_DATA_INFORMATION`). The
/// caller owns the fsparse invariants: the range is block-aligned and
/// every byte in it reads zero — content is preserved by definition, and
/// `BeyondFinalZero` is the first byte after the range (docs: "the byte
/// offset of the first byte after the last zero byte").
pub fn zero_data<F: std::os::windows::io::AsRawHandle>(
    file: &F,
    offset: u64,
    len: u64,
) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    // LARGE_INTEGER fields: a file whose offsets exceed i64::MAX does not
    // exist on Windows.
    let end =
        offset_i64(offset.checked_add(len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "zero range overflows u64")
        })?)?;
    let start = offset_i64(offset)?;
    let zd = FILE_ZERO_DATA_INFORMATION {
        FileOffset: start,
        BeyondFinalZero: end,
    };
    let res = unsafe {
        device_io_control(
            file,
            FSCTL_SET_ZERO_DATA,
            std::ptr::from_ref(&zd).cast(),
            size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
            std::ptr::null_mut(),
            0,
        )
    };
    set_done(res).map_err(|e| classify_ioctl("FSCTL_SET_ZERO_DATA", e))
}

/// The compression algorithm identifiers the WOF FILE provider accepts
/// for `FSCTL_SET_EXTERNAL_BACKING`. windows-sys exports the
/// `FILE_PROVIDER_COMPRESSION_*` family (Win32_Storage_FileSystem) —
/// verified live: the algorithm numbering for the FILE provider is
/// XPRESS4K=0, LZX=1, XPRESS8K=2, XPRESS16K=3 (NOT the wof.h
/// `FILE_EXTERNAL_BACKING_ALGO_*` ordering 0/1/2/3 this module first
/// shipped — the first VM run answered ERROR 343, "external backing
/// provider is not recognized", and the corrected buffer below is the
/// documented `FSCTL_SET_EXTERNAL_BACKING` input).
///
/// Consumers name the algorithms through these windows-sys constants
/// directly; no local aliases, no drift.
pub use windows_sys::Win32::Storage::FileSystem::{
    FILE_PROVIDER_COMPRESSION_LZX, FILE_PROVIDER_COMPRESSION_XPRESS4K,
    FILE_PROVIDER_COMPRESSION_XPRESS8K, FILE_PROVIDER_COMPRESSION_XPRESS16K,
};
use windows_sys::Win32::System::Ioctl::{FILE_PROVIDER_CURRENT_VERSION, WOF_CURRENT_VERSION};

/// Whether the file at `path` is externally backed by a WOF provider —
/// the WOF route's idempotency query, answered by the documented WOF API
/// `WofIsExternalFile` (wofutil.dll, the query compact.exe uses). Returns
/// `(is_external, provider, info)` where `info` is `Some((algorithm,
/// flags))` decoded from the provider's `FILE_PROVIDER_EXTERNAL_INFO_V1`
/// when the call provided it for the WOF FILE provider (2).
///
/// KNOWN-STUBBED on Windows 11 26300 insider builds: live-verified
/// answering S_OK with is_external=FALSE on confirmed-WOF files (wofutil
/// is stubbed there), alongside every other user-mode query — see the
/// elimination chain in fscompress's windows.rs notes. Kept because it is
/// correct per MS docs and the right answer on builds where wofutil
/// works (stable Windows); the fscompress WOF route does NOT call it —
/// it classifies post-hoc from the allocation delta instead.
///
/// This is the FOURTH marker tried for the WOF idempotency check, and the
/// documented one — the first three all fail live on Windows 11 26300
/// because the WOF filter hides the placeholder's state from the ordinary
/// file queries (see the session notes in fscompress's windows.rs):
/// 1. the reparse tag: `FileAttributeTagInfo` answers tag 0 on
///    externally backed files (fsutil reparsepoint query errors 4390);
/// 2. the `:WofCompressedData:$DATA` stream: hidden from enumeration —
///    FindFirstStreamW, `dir /r`, `Get-Item -Stream *` show only `:$DATA`;
/// 3. `FileCompressionInfo`: answers format NONE with the logical size
///    even on an X-flagged WOF file (standalone probe, this session);
/// 4. `WofIsExternalFile`: THE documented query.
pub fn is_external_file(path: &Path) -> io::Result<(bool, u32, Option<(u32, u32)>)> {
    let wide = wide_path(path);
    let mut is_external: windows_sys::core::BOOL = 0;
    let mut provider: u32 = 0;
    // The out-buffer decodes as FILE_PROVIDER_EXTERNAL_INFO_V1 for the
    // FILE provider; other providers would carry their own info layouts.
    let mut info: FILE_PROVIDER_EXTERNAL_INFO_V1 = unsafe { std::mem::zeroed() };
    let mut buffer_length = size_of::<FILE_PROVIDER_EXTERNAL_INFO_V1>() as u32;
    let hresult = unsafe {
        WofIsExternalFile(
            wide.as_ptr(),
            std::ptr::from_mut(&mut is_external).cast(),
            std::ptr::from_mut(&mut provider),
            std::ptr::from_mut(&mut info).cast(),
            std::ptr::from_mut(&mut buffer_length),
        )
    };
    if hresult != 0 {
        // An HRESULT, not a Win32 code — raw_os_error would lie.
        return Err(io::Error::other(format!(
            "WofIsExternalFile failed: {hresult:#x}"
        )));
    }
    let info = (provider == WOF_PROVIDER_FILE).then(|| (info.Algorithm, info.Flags));
    Ok((is_external != 0, provider, info))
}

/// The on-disk allocation of the open `file` —
/// `GetFileInformationByHandleEx(FileStandardInfo)`,
/// `FILE_STANDARD_INFO.AllocationSize`. The WOF route's before/after
/// metric: a WOF-compressed file's logical length does not move (and its
/// reparse-point form answers `GetCompressedFileSizeW` with the LOGICAL
/// size), while the allocation collapses to the compressed payload.
pub fn allocated_size(file: &File) -> io::Result<u64> {
    let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            std::ptr::from_mut(&mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.AllocationSize as u64)
}

/// Marks `file` externally backed by the WOF FILE provider with the given
/// compression algorithm (one of the `FILE_PROVIDER_COMPRESSION_*`
/// constants — `FSCTL_SET_EXTERNAL_BACKING`, winioctl.h / wof.h). The
/// kernel compresses the file itself and turns it into a WOF placeholder:
/// no userspace codec runs.
///
/// The input buffer is ONE contiguous 20-byte record, exactly as the
/// `FSCTL_SET_EXTERNAL_BACKING` documentation lays out `lpInBuffer`:
/// `[WOF_EXTERNAL_INFO { Version, Provider }]` (8 bytes; Version =
/// `WOF_CURRENT_VERSION` = 1, Provider = `WOF_PROVIDER_FILE` = 2)
/// followed by `[FILE_PROVIDER_EXTERNAL_INFO_V1 { Version, Algorithm,
/// Flags }]` (12 bytes; Version = `FILE_PROVIDER_CURRENT_VERSION` = 1).
/// No file-id part: this control code operates on the file the handle
/// refers to. (The 16+8 `WOF_EXTERNAL_FILE_ID` +
/// `WOF_FILE_COMPRESSION_INFO_V1` pair is the FSCTL_QUERY_EXTERNAL_
/// BACKING output shape, not this input — the first VM run of this
/// module answered error 343 with that buffer; see the constants above.)
///
/// Errors are classified through [`classify_ioctl`]: a filesystem that
/// refuses the control code surfaces as `ErrorKind::Unsupported`, the
/// loud skip the tools expect.
pub fn set_external_backing(file: &File, algorithm: u32) -> io::Result<()> {
    // One contiguous input buffer, laid out exactly as the FSCTL
    // documents lpInBuffer: WOF_EXTERNAL_INFO then
    // FILE_PROVIDER_EXTERNAL_INFO_V1 — no headers, no padding between.
    #[repr(C)]
    struct SetExternalBackingInput {
        wof: WOF_EXTERNAL_INFO,
        info: FILE_PROVIDER_EXTERNAL_INFO_V1,
    }
    let input = SetExternalBackingInput {
        wof: WOF_EXTERNAL_INFO {
            Version: WOF_CURRENT_VERSION,
            Provider: WOF_PROVIDER_FILE,
        },
        info: FILE_PROVIDER_EXTERNAL_INFO_V1 {
            Version: FILE_PROVIDER_CURRENT_VERSION,
            Algorithm: algorithm,
            Flags: 0,
        },
    };
    let res = unsafe {
        device_io_control(
            file,
            FSCTL_SET_EXTERNAL_BACKING,
            std::ptr::from_ref(&input).cast(),
            size_of::<SetExternalBackingInput>() as u32,
            std::ptr::null_mut(),
            0,
        )
    };
    set_done(res).map_err(|e| classify_ioctl("FSCTL_SET_EXTERNAL_BACKING", e))
}

/// Compression states for `FSCTL_SET_COMPRESSION` (winioctl.h
/// `_COMPRESSION_FORMAT`): the ioctl's input is a `USHORT` compression
/// state. windows-sys does not export these — defined here with the
/// header citation.
pub const COMPRESSION_FORMAT_NONE: u16 = 0;
pub const COMPRESSION_FORMAT_DEFAULT: u16 = 1;
pub const COMPRESSION_FORMAT_LZNT1: u16 = 2;

/// Sets the compression state of `file` (`FSCTL_SET_COMPRESSION`,
/// winioctl.h): input `USHORT` compression state, in place — ntfs.sys
/// recompresses the file's `$DATA` asynchronously; the logical content is
/// preserved by definition. Errors are classified through
/// [`classify_ioctl`]: a volume/filesystem that refuses the control code
/// surfaces as `ErrorKind::Unsupported`, the loud skip the tools expect.
pub fn set_compression(file: &File, format: u16) -> io::Result<()> {
    let res = unsafe {
        device_io_control(
            file,
            FSCTL_SET_COMPRESSION,
            std::ptr::from_ref(&format).cast(),
            size_of::<u16>() as u32,
            std::ptr::null_mut(),
            0,
        )
    };
    set_done(res).map_err(|e| classify_ioctl("FSCTL_SET_COMPRESSION", e))
}

/// Whether the file at `path` carries `FILE_ATTRIBUTE_COMPRESSED` (the
/// NTFS compression attribute — what Explorer's "Compressed" checkbox
/// and `compact /q` report). std's `metadata().file_type()` on Windows
/// reports only directory/symlink, not the compressed bit, so this goes
/// through `GetFileAttributesW` directly.
pub fn is_compressed(path: &Path) -> io::Result<bool> {
    let wide = wide_path(path);
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    Ok(attrs & FILE_ATTRIBUTE_COMPRESSED != 0)
}

/// Physical (compressed) size of the file at `path` on disk —
/// `GetCompressedFileSizeW` (fileapi.h). The NTFS analog of what
/// `st_blocks` reports on Linux; on a compressed file it is BELOW
/// `metadata().len()`, and it is the before/after metric the fscompress
/// report's allocation delta is built from. By path, not by handle: the
/// API has no by-handle form.
pub fn compressed_file_size(path: &Path) -> io::Result<u64> {
    let wide = wide_path(path);
    let mut high: u32 = 0;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE {
        // INVALID_FILE_SIZE is a legal size for files ≥ 4 GiB; only a
        // nonzero GetLastError turns it into an error (the documented
        // disambiguation).
        let err = unsafe { GetLastError() };
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
    }
    Ok(((high as u64) << 32) | low as u64)
}

/// The path as a NUL-terminated wide string for the path-rooted
/// `fileapi.h` queries (`GetFileAttributesW`, `GetCompressedFileSizeW`).
fn wide_path(path: &Path) -> Vec<u16> {
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<u16>>();
    wide.push(0);
    wide
}

/// One `FSCTL_GET_RETRIEVAL_POINTERS` call for `vcn` into the reusable
/// `buf`. Partial `ERROR_MORE_DATA` answers are parsed and returned like
/// any other — the protocol resumes from the last `NextVcn` either way —
/// but the buffer grows (bounded) first, so a fragmented file batches more
/// extents per ioctl instead of crawling one run at a time.
fn retrieval_call(file: &File, vcn: i64, buf: &mut Vec<u8>) -> io::Result<RetrievalMap> {
    // Buffer room for extents: 64 KiB to start (4095 runs), 4 MiB ceiling
    // (262 143 runs) before falling back to the resume protocol.
    const START_CAP: usize = 1 << 16;
    const MAX_CAP: usize = 1 << 22;

    let input = STARTING_VCN_INPUT_BUFFER { StartingVcn: vcn };
    let mut cap = buf.len().max(START_CAP);
    loop {
        buf.clear();
        buf.resize(cap, 0);
        let res = unsafe {
            device_io_control(
                file,
                FSCTL_GET_RETRIEVAL_POINTERS,
                std::ptr::from_ref(&input).cast(),
                size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
            )
        };
        match res {
            // The answer covers everything from StartingVcn on.
            Ok(IoctlOutcome::Done(written)) => return parse_retrieval_pointers(&buf[..written]),
            // The buffer held `written` bytes of valid partial output.
            Ok(IoctlOutcome::Partial(written)) => {
                if cap >= MAX_CAP {
                    return parse_retrieval_pointers(&buf[..written]);
                }
                cap = (cap.saturating_mul(2)).min(MAX_CAP);
            }
            Err(e) => return Err(classify_ioctl("FSCTL_GET_RETRIEVAL_POINTERS", e)),
        }
    }
}

/// The `GetVolumePathNameW` mount point ("C:\") of `path`, NUL-terminated
/// wide — ready to feed the root-addressed volume queries
/// (`GetDiskFreeSpaceW`, `GetVolumeInformationW` demand the root).
fn volume_root(path: &Path) -> io::Result<Vec<u16>> {
    let mut file = path.as_os_str().encode_wide().collect::<Vec<u16>>();
    file.push(0);
    // A mount point fits far below the 32 Ki-char path ceiling; no retry
    // dance for a buffer that cannot realistically overflow.
    let mut buf = vec![0u16; 0x8000];
    if unsafe { GetVolumePathNameW(file.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

/// The cluster size of the volume holding the open `file`. There is no
/// by-handle cluster query, so the handle is resolved to its final path
/// (`GetFinalPathNameByHandleW`, DOS volume + normalized name) once per
/// call, device prefixes stripped, and the path-rooted query answers.
fn cluster_of(file: &File) -> io::Result<u32> {
    // GetFinalPathNameByHandleW returns the needed char count (including
    // the NUL) when the buffer is too small — the documented retry.
    let mut cap: u32 = 512;
    loop {
        let mut buf = vec![0u16; cap as usize];
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buf.as_mut_ptr(),
                cap,
                VOLUME_NAME_DOS | FILE_NAME_NORMALIZED,
            )
        };
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n <= cap {
            buf.truncate(n as usize);
            let path = strip_device_prefix(&wide_to_string(&buf));
            return fs_block_size(Path::new(&path));
        }
        cap = n;
    }
}

/// `\\?\C:\...` → `C:\...`, `\\?\UNC\server\share\...` →
/// `\\server\share\...`: the volume queries are documented for plain
/// paths, not the device namespace the handle resolution returns.
fn strip_device_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// File identity from a path — the walk's per-entry query. std's Windows
/// metadata carries neither the volume serial nor the file index (both sit
/// behind the unstable `windows_by_handle`), so this opens a read handle
/// and asks `GetFileInformationByHandle`, the same (dev, ino)-shaped pair
/// [`FileId`] carries on Unix. The 64-bit index is the documented
/// `BY_HANDLE_FILE_INFORMATION` view; on ReFS it is unique per volume
/// while the file exists — the same reuse-after-delete caveat an inode
/// number carries.
pub fn file_id_from_path(path: &Path) -> io::Result<FileId> {
    let file = File::open(path)?;
    file_id_of(&file)
}

/// Identity of the open file itself.
fn file_id_of(file: &File) -> io::Result<FileId> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileId {
        dev: info.dwVolumeSerialNumber as u64,
        ino: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
    })
}

/// What one `DeviceIoControl` call wrote back.
enum IoctlOutcome {
    /// The operation completed; the output buffer holds this many bytes.
    Done(usize),
    /// `ERROR_MORE_DATA`: the output buffer held this many bytes of valid
    /// output, and more exists.
    Partial(usize),
}

/// The one unsafe door to the Windows ioctl layer: a synchronous buffered
/// `DeviceIoControl` on a std handle. std opens files without
/// `FILE_FLAG_OVERLAPPED`, so the null OVERLAPPED is the documented
/// synchronous form and `lpBytesReturned` must then be non-null
/// (DeviceIoControl docs).
///
/// # Safety
///
/// `input`/`input_len` and `output`/`output_len` must describe real
/// buffers (or null/0) of the shapes the control code `code` documents.
unsafe fn device_io_control<F: std::os::windows::io::AsRawHandle>(
    file: &F,
    code: u32,
    input: *const core::ffi::c_void,
    input_len: u32,
    output: *mut core::ffi::c_void,
    output_len: u32,
) -> io::Result<IoctlOutcome> {
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input,
            input_len,
            output,
            output_len,
            &mut returned,
            std::ptr::null_mut::<OVERLAPPED>(),
        )
    };
    if ok != 0 {
        Ok(IoctlOutcome::Done(returned as usize))
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
            Ok(IoctlOutcome::Partial(returned as usize))
        } else {
            Err(err)
        }
    }
}

/// The set-style control codes expect `Done` — they write nothing back.
fn set_done(outcome: io::Result<IoctlOutcome>) -> io::Result<()> {
    match outcome? {
        IoctlOutcome::Done(_) => Ok(()),
        IoctlOutcome::Partial(written) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("control code returned an unexpected partial answer ({written} bytes)"),
        )),
    }
}

/// Win32 error → the io classification the family speaks: the
/// "this volume/filesystem cannot do it" codes become
/// `ErrorKind::Unsupported` (the loud skip the probe and the tools'
/// accounting expect), everything else surfaces with its raw code intact.
fn classify_ioctl(call: &str, err: io::Error) -> io::Error {
    if crate::core::fs::os::win32_unsupported_volume_error(&err) {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{call} is not available on this volume or filesystem: {err}"),
        )
    } else {
        err
    }
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&w| w == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// Layout pins: the byte math in `super::parse_retrieval_pointers` and the
// buffer sizes above assume the winioctl.h shapes. If a windows-sys
// upgrade moves anything, the build stops here — before an extent map or
// a punch range can be misread.
const _: () = {
    assert!(size_of::<STARTING_VCN_INPUT_BUFFER>() == 8);
    assert!(size_of::<FILE_ZERO_DATA_INFORMATION>() == 16);
    assert!(std::mem::offset_of!(FILE_ZERO_DATA_INFORMATION, BeyondFinalZero) == 8);
    assert!(size_of::<FILE_SET_SPARSE_BUFFER>() == 1);
    assert!(size_of::<RETRIEVAL_POINTERS_BUFFER>() == 32);
    assert!(size_of::<RETRIEVAL_POINTERS_BUFFER_0>() == 16);
    assert!(std::mem::offset_of!(RETRIEVAL_POINTERS_BUFFER, StartingVcn) == 8);
    // The header the pure parser skips (16 bytes: count + padding + VCN).
    assert!(
        std::mem::offset_of!(RETRIEVAL_POINTERS_BUFFER, Extents)
            == crate::core::fs::os::RETRIEVAL_HEADER_LEN
    );
    assert!(FILE_SUPPORTS_SPARSE_FILES == crate::core::fs::os::FILE_SUPPORTS_SPARSE_FILES);
    assert!(
        FILE_SUPPORTS_BLOCK_REFCOUNTING == crate::core::fs::os::FILE_SUPPORTS_BLOCK_REFCOUNTING
    );
    // Block cloning input: x64 HANDLE + three LARGE_INTEGERs.
    assert!(size_of::<DUPLICATE_EXTENTS_DATA>() == 32);
    assert!(std::mem::offset_of!(DUPLICATE_EXTENTS_DATA, SourceFileOffset) == 8);
    assert!(std::mem::offset_of!(DUPLICATE_EXTENTS_DATA, TargetFileOffset) == 16);
    assert!(std::mem::offset_of!(DUPLICATE_EXTENTS_DATA, ByteCount) == 24);
    // WOF route: the SET_EXTERNAL_BACKING input is
    // [WOF_EXTERNAL_INFO] + [FILE_PROVIDER_EXTERNAL_INFO_V1] with no
    // headers or padding between — 8 + 12 = 20 bytes (winioctl.h).
    assert!(size_of::<WOF_EXTERNAL_INFO>() == 8);
    assert!(size_of::<FILE_PROVIDER_EXTERNAL_INFO_V1>() == 12);
    assert!(std::mem::offset_of!(FILE_PROVIDER_EXTERNAL_INFO_V1, Version) == 0);
    assert!(std::mem::offset_of!(FILE_PROVIDER_EXTERNAL_INFO_V1, Algorithm) == 4);
    assert!(std::mem::offset_of!(FILE_PROVIDER_EXTERNAL_INFO_V1, Flags) == 8);
    assert!(WOF_CURRENT_VERSION == 1);
    assert!(WOF_PROVIDER_FILE == 2);
    assert!(FILE_PROVIDER_CURRENT_VERSION == 1);
    assert!(FILE_PROVIDER_COMPRESSION_XPRESS4K == 0);
    assert!(FILE_PROVIDER_COMPRESSION_LZX == 1);
    assert!(FILE_PROVIDER_COMPRESSION_XPRESS8K == 2);
    assert!(FILE_PROVIDER_COMPRESSION_XPRESS16K == 3);
    // The query the route's metric reads.
    assert!(size_of::<FILE_STANDARD_INFO>() == 24);
    // The WofIsExternalFile out-buffer for the FILE provider (wofutil.dll
    // hands back this 12-byte record; the tuple math depends on the
    // field order).
    assert!(size_of::<FILE_PROVIDER_EXTERNAL_INFO_V1>() == 12);
    assert!(std::mem::offset_of!(FILE_PROVIDER_EXTERNAL_INFO_V1, Version) == 0);
    assert!(std::mem::offset_of!(FILE_PROVIDER_EXTERNAL_INFO_V1, Algorithm) == 4);
    assert!(std::mem::offset_of!(FILE_PROVIDER_EXTERNAL_INFO_V1, Flags) == 8);
};
