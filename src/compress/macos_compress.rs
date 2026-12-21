//! Tool-side facade over the macOS decmpfs primitives (os-port task 6).
//!
//! The primitives themselves — the on-disk format serialization, the
//! one-shot libcompression wrappers, and the decmpfs xattr get/set
//! syscalls — now live in the OS layer, [`crate::core::fs::os::macos`]
//! (module [`decmpfs`](crate::core::fs::os::macos::decmpfs) for the
//! format + codec, plus `set_xattr`/`get_xattr` alongside it). This
//! module is a thin re-export so the route and its tests keep their
//! import paths and the Linux test builds can still const-assert the
//! type codes against `algo.rs`.
//!
//! The compress *policy* — the 60 KiB floor, the inline-xattr 3786-byte
//! limit → `TooLargeForInline`, the 64 KiB fork chunking — is and stays
//! here and in `macos_backend` (it moves with the route in task 8).

pub use crate::core::fs::os::macos::decmpfs::{
    CMP_LZFSE_RESOURCE_FORK, CMP_LZFSE_XATTR, CMP_LZVN_RESOURCE_FORK, CMP_LZVN_XATTR,
    CMP_ZLIB_RESOURCE_FORK, CMP_ZLIB_XATTR, COMPRESSION_LZFSE, COMPRESSION_ZLIB,
    DECMPFS_HEADER_SIZE, DECMPFS_MAGIC, MAX_DECMPFS_XATTR_SIZE, build_decmpfs_xattr,
    build_resource_fork, decompress_chunks, encode_buffer, parse_decmpfs_xattr,
    parse_resource_fork,
};
