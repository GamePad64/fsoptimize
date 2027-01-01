//! The per-file compression contract: what a filesystem backend answers.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.

use std::fs::{File, Metadata};
use std::io;
use std::path::PathBuf;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::core::fs::Extent;

use super::algo::Algo;

/// Why a file was left alone. The report counts skips by reason (spec
/// section 5); file-level errors travel as `Err`, not as `Skipped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipKind {
    /// The file has shared extents and `--skip-shared` was given:
    /// compression would break the sharing, and the run was told not to.
    Shared,
    /// The filesystem refused to compress this file — on btrfs, an inode
    /// with the `compression=no` property answers the compressing defrag
    /// with `EOPNOTSUPP` (verified live in Task 2). The user asked for
    /// compression and the file's own policy forbids it: a skip with a
    /// name, not an error.
    CompressionUnsupported,
    /// The filesystem has no reflink support, so the copy-swap rewrite
    /// cannot clone the file (spec section 2.4: refuse with an explicit
    /// skip reason rather than fall back to a full copy — a full data copy
    /// defeats the purpose on large files).
    NoReflink,
    /// A `.fscompress-tmp-*` path: our own temporary, from an interrupted
    /// run or in flight under a concurrent one. Never compressible data.
    OwnTemporary,
    /// `--algo` has no per-file knob on this filesystem (spec section 2.2:
    /// refuse, naming the property command to run instead). `reason` is
    /// the report key and carries the remedy; `remedy` is the bare command
    /// for the warning log.
    AlgoRejected {
        reason: &'static str,
        remedy: &'static str,
    },
    /// The file is smaller than the route's floor: the decmpfs
    /// bookkeeping (an xattr, often a resource fork) costs more than the
    /// compression can save there (macOS route, 60 KiB floor).
    TooSmall,
    /// Compression produced a payload at least as large as the input
    /// (libcompression answers 0 on "would have grown"): nothing to
    /// store. The temporary is deleted and the file untouched.
    CompressionGrew,
    /// The decompress pass (`--algo none`): the filesystem refused the
    /// inverse operation — the mirror of [`SkipKind::CompressionUnsupported`]
    /// (e.g. the filesystem has no decompress ioctl, or the route is a
    /// dataset-level property the tool cannot flip per file). A skip with
    /// a name, not an error.
    DecompressionUnsupported,
    /// The decompress pass on a read-only volume (macOS sealed system
    /// volume, mounted read-only): the state cannot be stripped. `reason`
    /// is the report key.
    ReadOnlyVolume { reason: &'static str },
    /// `--algo zlib` on the macOS route compressed a file whose payload
    /// cannot fit the inline decmpfs xattr (3786 bytes) — zlib is
    /// inline-only, so the file skips and the remedy names `--algo
    /// lzfse` (the fork route).
    TooLargeForInline,
    /// The file exceeds the macOS route's whole-read cap
    /// (`MAX_WHOLE_READ` in `crate::compress::macos_backend`): the route compresses
    /// the file in memory (libcompression has no streaming encode), and
    /// buffering more than the cap in RSS is not worth the saving.
    /// Inherent practicality limit — afsctool buffers whole files too.
    FileTooBig,
}

/// Per-file result — one report counter each (spec section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The stored representation now uses the filesystem's compression.
    /// Under dry-run nothing is written and `allocated_after` equals
    /// `allocated_before`; the report phrases the class as "would
    /// compress".
    ///
    /// Careful with the wording for a plain btrfs defrag (no `--algo`): the
    /// kernel may rewrite without compressing, so the report must not claim
    /// compression the bytes do not show — the delta
    /// `allocated_before -> allocated_after` is the honest signal.
    Compressed {
        logical: u64,
        allocated_before: u64,
        allocated_after: u64,
        /// Whether that delta means anything. False on Linux ntfs3 (whose
        /// `st_blocks` stays constant across a compressed rewrite — spec
        /// §2 fact 4) and on a held f2fs file (whose compression is held
        /// by the cluster map until RELEASE — spec §5a); the report lists
        /// those files without a byte figure, under a filesystem-specific
        /// phrasing carried in [`Counted::Rewritten`].
        delta_known: bool,
        /// Bytes that were shared before the rewrite: the sharing this file
        /// gave up (spec section 2.6 — compress everything, report it).
        /// Counted from the BEFORE state, and exact for both v1 routes:
        /// the btrfs defrag rewrites every extent it is asked to, and the
        /// copy-swap rewrite rewrites the whole data-range list — so
        /// everything shared in PRE is precisely what the rewrite
        /// privatized. Only a future route that rewrites a *subset* of
        /// the ranges would have to count before-vs-after instead.
        unshared: u64,
    },
    /// Every data extent already carries the filesystem's compressed
    /// marker; a second run over the same tree lands here (spec section
    /// 2.5, as amended: skipped regardless of the requested algorithm —
    /// algorithm conversion is out of scope for v1).
    AlreadyCompressed,
    /// The decompress pass found no compressed marker: the file is
    /// already plain, a second `--algo none` run lands here (the mirror
    /// of [`Outcome::AlreadyCompressed`]).
    AlreadyUncompressed,
    Skipped(SkipKind),
}

/// Everything a backend needs to know about one file. The handle is open
/// and its identity was verified against the walk's `FileId` by the
/// orchestrator, so the backend acts on it without re-statting.
pub struct FileCtx {
    /// The path — the copy-swap route needs the NAME for the atomic
    /// exchange (the fd follows the inode; the rename follows the name).
    pub path: PathBuf,
    pub file: File,
    pub size: u64,
    pub extents: Vec<Extent>,
    pub dry_run: bool,
    pub algo: Option<(Algo, Option<i8>)>,
    pub skip_shared: bool,
    /// f2fs only (spec §5a): after compressing, also
    /// `F2FS_IOC_RELEASE_COMPRESS_BLOCKS` the held clusters so `st_blocks`
    /// shows the real saving — at the price of the kernel write-lock,
    /// reverted only by `F2FS_IOC_RESERVE_COMPRESS_BLOCKS`. False on every
    /// other backend's route.
    pub release_blocks: bool,
}

/// A filesystem that can recompress a file's stored representation.
pub trait Backend {
    /// Classify one file and — unless the context is a dry-run — make its
    /// stored representation use the filesystem's compression. The context
    /// is exclusive (`&mut`) so a route that swaps the inode (f2fs) can
    /// retire the stale handle: an open fd on the replaced original breaks
    /// f2fs's RELEASE ioctl with EBUSY.
    fn process_file(&self, ctx: &mut FileCtx) -> io::Result<Outcome>;
}

/// On-disk usage in bytes: `st_blocks` counts 512-byte sectors, and on the
/// target filesystems it reflects the compressed allocation. Windows
/// placeholder: std's metadata carries no allocation figure, and the real
/// answer (`GetFileInformationByHandleEx` compression sizes) lands with
/// the Windows backend in wave 2. Never reached in v1 — off Linux every
/// file reports the unsupported skip before any backend call — and
/// `len()` keeps the signature honest rather than pretending.
pub fn allocated_bytes(md: &Metadata) -> u64 {
    core::cfg_select! {
        unix => md.blocks() * 512,
        _ => md.len(),
    }
}
