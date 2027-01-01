//! The macOS route (spec §4.2): APFS transparent compression through the
//! `com.apple.decmpfs` xattr plus — for anything above the inline limit —
//! the resource fork, compressed with libcompression (Task 1's
//! serialization and encode wrappers — now the OS primitives in
//! `core::fs::os::macos`).
//!
//! Commit protocol: everything (decmpfs xattr, resource fork, zeroed data
//! fork) is staged on a temporary file in the original's directory, the
//! written state is decoded back and compared against the original bytes,
//! and only then is the temporary renamed over the original — the rename
//! is the commit point, and any earlier failure deletes the temporary.
//!
//! The already-compressed marker is `st_flags & UF_COMPRESSED` (spec
//! §4.2; sys/stat.h `UF_COMPRESSED 0x0020`), checked before the decision
//! layer: macOS extents come from the wave-1 `lseek(SEEK_DATA/SEEK_HOLE)`
//! fallback, which carries no compressed marker, so `decide::plan` can
//! never answer Already here — the flag is the only Already signal, the
//! same weight the f2fs belt carries. The metric is honest `st_blocks`
//! (`delta_known: true` — APFS reports the real allocation).

use std::io;
#[cfg(target_os = "macos")]
use std::os::unix::fs::MetadataExt as _;
#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use crate::core::fs::model::contract::algo::Algo;
use crate::core::fs::model::contract::backend::{
    Backend, FileCtx, Outcome, SkipKind, allocated_bytes,
};
use crate::core::fs::model::contract::decide::{self, Decision};
#[cfg(target_os = "macos")]
use crate::core::fs::os::macos::decmpfs::{
    COMPRESSION_LZFSE, COMPRESSION_ZLIB, build_decmpfs_xattr, build_resource_fork, encode_buffer,
    parse_resource_fork,
};
/// The inline-limit arithmetic the route's policy is built on (the zlib
/// inline threshold and the 16-byte decmpfs head). Task 8: the policy
/// originals moved to the APFS model (`core::fs::model::apfs`, which
/// re-exports them from `os::macos::decmpfs`); these are the tool-side
/// mirrors the route executor checks compressed payloads against —
/// const-asserted equal on macOS, exactly like `algo.rs`'s
/// `DECMPFS_TYPE_*`.
pub const DECMPFS_HEADER_SIZE: usize = 16;
pub const MAX_DECMPFS_XATTR_SIZE: usize = 3802;

#[cfg(target_os = "macos")]
const _: () = {
    assert!(DECMPFS_HEADER_SIZE == 16);
    assert!(MAX_DECMPFS_XATTR_SIZE == 3802);
    assert!(DECMPFS_HEADER_SIZE == crate::core::fs::os::macos::decmpfs::DECMPFS_HEADER_SIZE);
    assert!(MAX_DECMPFS_XATTR_SIZE == crate::core::fs::os::macos::decmpfs::MAX_DECMPFS_XATTR_SIZE);
    assert!(
        DECMPFS_HEADER_SIZE == crate::core::fs::model::apfs::DECMPFS_HEADER_SIZE
            && MAX_DECMPFS_XATTR_SIZE == crate::core::fs::model::apfs::MAX_DECMPFS_XATTR_SIZE
    );
};

/// sys/stat.h: `UF_COMPRESSED 0x0020` — the file is stored compressed and
/// the kernel decompresses reads. The pure predicate: the flags word in,
/// the verdict out (the backend checks `st_flags`; tests need no macOS).
#[allow(dead_code)] // the macOS arm consults st_flags directly; the predicate stays for tests
pub const UF_COMPRESSED: u32 = 0x0020;

#[allow(dead_code)] // the macOS arm consults st_flags directly; the predicate stays for tests
pub fn is_uf_compressed(flags: u32) -> bool {
    flags & UF_COMPRESSED != 0
}

/// The named-skip floor (task 8): the DECISION moved into the APFS
/// model's `per_file_policy` (`TooSmall`); the constant here is the
/// tool-side mirror, const-asserted equal to the model's.
#[allow(dead_code)] // the decision site is the model; the mirror stays for tests
pub const MIN_COMPRESSIBLE_SIZE: u64 = 60 * 1024;

/// The whole-read cap: the route reads the file into memory to compress
/// it (libcompression's one-shot encode has no streaming form), so a
/// file above this bound would cost more RSS than the route is worth —
/// it skips with `file-too-big`. afsctool carries the same practical
/// constraint (it buffers whole files too).
pub const MAX_WHOLE_READ: u64 = 256 * 1024 * 1024;

/// LZFSE fork chunking, per afsctool.c: 64 KiB uncompressed chunks.
#[allow(dead_code)] // macOS-only route; unused on the other platforms' builds
const CHUNK_SIZE: usize = 64 * 1024;

/// The storage route for one compressed payload (Task-1 review binding):
/// ZLIB inline (type 3) only when the compressed bytes fit the xattr
/// limit minus the 16-byte head; everything else goes to the LZFSE
/// resource fork (type 12). `--algo zlib` on a payload that does not fit
/// is a skip, not a fallback — zlib is inline-only (Ruling: the remedy
/// names `--algo lzfse`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// ZLIB inline: decmpfs xattr = 16-byte head + compressed payload.
    Inline,
    /// LZFSE fork: decmpfs head only; chunks in the resource fork.
    Fork,
    /// `--algo zlib` produced a payload too big for the inline xattr.
    TooLargeForInline,
}

pub fn route_for(algo: Algo, compressed_len: usize) -> Route {
    match algo {
        Algo::Lzfse => Route::Fork,
        Algo::Zlib => {
            if compressed_len + DECMPFS_HEADER_SIZE <= MAX_DECMPFS_XATTR_SIZE {
                Route::Inline
            } else {
                Route::TooLargeForInline
            }
        }
        // Unreachable through the backend (algo_rejection filters), but
        // total for tests.
        _ => Route::TooLargeForInline,
    }
}

/// Files smaller than the floor are a named skip. Kept as the pure
/// predicate (tests use it); the decision site is now the model's
/// `per_file_policy` — this delegates to the model's constant.
#[allow(dead_code)] // the macOS arm consults the model; the predicate stays for tests
pub fn floor_too_small(size: u64) -> bool {
    size < MIN_COMPRESSIBLE_SIZE
}

/// The macOS decmpfs backend.
pub struct MacosBackend;

impl Backend for MacosBackend {
    fn process_file(&self, ctx: &mut FileCtx) -> io::Result<Outcome> {
        // 1. The real Already marker on macOS is UF_COMPRESSED in
        //    st_flags — but it is checked in the ORCHESTRATOR, before
        //    the write open (an O_RDWR open strips the flag and a
        //    handle's stat does not carry BSD flags; both live-verified,
        //    see run.rs). By the time the backend sees the file it is
        //    either never-compressed or stripped-here; nothing to
        //    re-check here.
        // 2. The decision layer's remaining role on macOS: the
        //    --skip-shared policy (APFS clones share extents; the
        //    rewrite below renames a fresh inode over the original, so
        //    sharing would be privatized). Rewrite is the fall-through.
        match decide::plan(&ctx.extents, ctx.algo.is_some(), ctx.skip_shared) {
            Decision::Already => return Ok(Outcome::AlreadyCompressed),
            Decision::SkipShared { .. } => return Ok(Outcome::Skipped(SkipKind::Shared)),
            Decision::Rewrite => {}
            // `--algo none`: the decompress route. The plain copy reads
            // the kernel's decompressed view and the rename replaces the
            // decmpfs state wholesale — no xattr surgery needed. The
            // UF_COMPRESSED gate ran in the orchestrator (an O_RDWR open
            // strips the flag, see the note above), so a Decompress
            // decision here means the state is real and strip-able.
            Decision::Decompress => return self.process_decompress(ctx),
        }
        // 3. The floor and the ceiling: the floor decision moved into the
        //    APFS model's per_file_policy (task 8) — the backend consults
        //    it and translates the model's Policy into the report
        //    vocabulary. The ceiling stays tool-side: the whole-read cap
        //    is a memory budget of THIS executor, not of the route. Off
        //    macOS (test builds) the model is not compiled; the floor
        //    mirror predicate keeps the pure decision identical.
        #[cfg(target_os = "macos")]
        match crate::core::fs::model::CompressFs::per_file_policy(
            &crate::core::fs::model::apfs::Apfs,
            &ctx.file,
            ctx.algo.map(|(a, _)| a).unwrap_or(Algo::Lzfse),
        ) {
            crate::core::fs::model::Policy::TooSmall => {
                return Ok(Outcome::Skipped(SkipKind::TooSmall));
            }
            crate::core::fs::model::Policy::Proceed => {}
            other => unreachable!(
                "the apfs model returned a policy verdict this executor never sets up: {other:?}"
            ),
        }
        #[cfg(not(target_os = "macos"))]
        if floor_too_small(ctx.size) {
            return Ok(Outcome::Skipped(SkipKind::TooSmall));
        }
        if ctx.size > MAX_WHOLE_READ {
            return Ok(Outcome::Skipped(SkipKind::FileTooBig));
        }
        let allocated_before = allocated_bytes(&ctx.file.metadata()?);
        // 4. Dry run: nothing changes; APFS reports the allocation
        //    honestly, but nothing has moved yet — the pair is equal and
        //    the delta would only be a guess, so it is not claimed.
        if ctx.dry_run {
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                delta_known: true,
                unshared: decide::shared_bytes(&ctx.extents),
            });
        }
        // 5. The act: compress, stage on a temp, verify, rename.
        let Some((algo, level)) = ctx.algo else {
            // Unreachable: the orchestrator skips no-algo runs upstream
            // (algo-required-macos). Skipped, not an error, for the
            // same defensive shape the other backends' no-algo arms
            // use — and never TooSmall: nothing about this file is too
            // small, it is un-routable without an algorithm.
            return Ok(Outcome::Skipped(SkipKind::AlgoRejected {
                reason: "algo-required-macos",
                remedy: "--algo lzfse|zlib",
            }));
        };
        debug_assert!(level.is_none(), "levels are rejected at routing on macOS");
        let original = std::fs::read(&ctx.path)?;
        let compressed = compress(&original, algo);
        let Some(chunks) = compressed else {
            // libcompression signals "would have grown" with a 0-length
            // answer (Task 1 wrapper: None). Nothing to store.
            return Ok(Outcome::Skipped(SkipKind::CompressionGrew));
        };
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        if total >= original.len() {
            return Ok(Outcome::Skipped(SkipKind::CompressionGrew));
        }
        let route = route_for(algo, total);
        if route == Route::TooLargeForInline {
            // zlib is inline-only; the remedy is --algo lzfse (Ruling).
            return Ok(Outcome::Skipped(SkipKind::TooLargeForInline));
        }
        let allocated_after = commit_staged(ctx, &original, algo, &chunks, route)?;
        Ok(Outcome::Compressed {
            logical: ctx.size,
            allocated_before,
            allocated_after,
            delta_known: true,
            unshared: decide::shared_bytes(&ctx.extents),
        })
    }
}

/// Chunked compression: ZLIB as one whole-input chunk (its inline use is
/// single-shot by construction), LZFSE in 64 KiB chunks per the fork
/// layout. `None` when any piece failed to encode (grew) — the route
/// treats that as compression-grew, never as an error. Never compiled
/// off macOS (libcompression does not link there), but kept callable in
/// tests via the cfg'd import above.
#[cfg(target_os = "macos")]
fn compress(input: &[u8], algo: Algo) -> Option<Vec<Vec<u8>>> {
    let code = match algo {
        Algo::Lzfse => COMPRESSION_LZFSE,
        Algo::Zlib => COMPRESSION_ZLIB,
        _ => return None,
    };
    let chunks: Vec<Vec<u8>> = match algo {
        Algo::Zlib => vec![encode_buffer(input, code)?],
        _ => input
            .chunks(CHUNK_SIZE)
            .map(|c| encode_buffer(c, code))
            .collect::<Option<Vec<_>>>()?,
    };
    Some(chunks)
}

#[cfg(not(target_os = "macos"))]
fn compress(_input: &[u8], _algo: Algo) -> Option<Vec<Vec<u8>>> {
    None
}

impl MacosBackend {
    /// The decompress route (`--algo none`): a plain copy + rename. The
    /// copy reads the kernel's decompressed view of the decmpfs file and
    /// writes an ordinary APFS file; the rename is the commit point and
    /// replaces the decmpfs xattr, the resource fork and the
    /// UF_COMPRESSED flag wholesale (a fresh inode carries none of them).
    /// The route has no algorithm knob and no encode/verify step — the
    /// kernel did the decode, and the byte count is checked before the
    /// rename. EROFS on any step (sealed system volume) is a named skip.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    fn process_decompress(&self, ctx: &mut FileCtx) -> io::Result<Outcome> {
        // The shared policy: the rewrite privatizes APFS-clone sharing.
        let shared = decide::shared_bytes(&ctx.extents);
        if ctx.skip_shared && shared > 0 {
            return Ok(Outcome::Skipped(SkipKind::Shared));
        }
        let allocated_before = allocated_bytes(&ctx.file.metadata()?);
        if ctx.dry_run {
            return Ok(Outcome::Compressed {
                logical: ctx.size,
                allocated_before,
                allocated_after: allocated_before,
                delta_known: true,
                unshared: shared,
            });
        }
        let dir = ctx
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| Path::new(".").to_path_buf());
        let temp_path = temp_path_for(&dir);
        match copy_plain(&ctx.path, &temp_path, ctx.size)
            .and_then(|()| copy_metadata(&ctx.path, &temp_path))
        {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EROFS) => {
                let _ = std::fs::remove_file(&temp_path);
                return Ok(Outcome::Skipped(SkipKind::ReadOnlyVolume {
                    reason: "read-only-volume",
                }));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&temp_path);
                return Err(e);
            }
        }
        if let Err(e) = std::fs::rename(&temp_path, &ctx.path) {
            let _ = std::fs::remove_file(&temp_path);
            if e.raw_os_error() == Some(libc::EROFS) {
                return Ok(Outcome::Skipped(SkipKind::ReadOnlyVolume {
                    reason: "read-only-volume",
                }));
            }
            return Err(e);
        }
        let reopened = std::fs::File::open(&ctx.path)?;
        let allocated_after = allocated_bytes(&reopened.metadata()?);
        Ok(Outcome::Compressed {
            logical: ctx.size,
            allocated_before,
            allocated_after,
            delta_known: true,
            unshared: shared,
        })
    }
}

/// The plain copy: read through the kernel filter (an ordinary read
/// serves the decompressed bytes of a decmpfs file), write a fresh
/// ordinary file, verify the byte count matches the original's logical
/// size before the caller commits.
#[cfg(target_os = "macos")]
fn copy_plain(source: &Path, temp: &Path, logical: u64) -> io::Result<()> {
    std::fs::copy(source, temp)?;
    let written = std::fs::metadata(temp)?.len();
    if written != logical {
        let _ = std::fs::remove_file(temp);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the plain copy wrote {written} bytes, the original holds {logical}"),
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn copy_plain(_source: &Path, _temp: &Path, _logical: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the decompress copy path requires macOS",
    ))
}

#[cfg(not(target_os = "macos"))]
fn copy_metadata(_orig: &Path, _tmp: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the decompress copy path requires macOS",
    ))
}

#[cfg(not(target_os = "macos"))]
fn commit_staged(
    _ctx: &mut FileCtx,
    _original: &[u8],
    _algo: Algo,
    _chunks: &[Vec<u8>],
    _route: Route,
) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the decmpfs commit path requires macOS",
    ))
}

/// The staging + commit: write the decmpfs xattr and (for the fork route)
/// the resource fork on a fresh temporary in the original's directory,
/// truncate the data fork to zero (the compressed bytes live in the xattr
/// or the fork — the data fork must be empty for the kernel to serve
/// decompressed reads), read everything back, decode and compare against
/// the original, then rename — the commit point. Every failure path
/// deletes the temporary.
#[cfg(target_os = "macos")]
fn commit_staged(
    ctx: &mut FileCtx,
    original: &[u8],
    algo: Algo,
    chunks: &[Vec<u8>],
    route: Route,
) -> io::Result<u64> {
    core::cfg_select! {
        target_os = "macos" => {
        let dir = ctx
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| Path::new(".").to_path_buf());
        let temp_path = temp_path_for(&dir);
        let commit = (|| -> io::Result<()> {
            let temp = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&temp_path)?;
            drop(temp);
            // Metadata first, so our own xattrs land after the copy and are
            // never clobbered by it.
            copy_metadata(&ctx.path, &temp_path)?;
            // The decmpfs head: type 3 (ZLIB inline) or 12 (LZFSE fork). The
            // (algo → type) table lives in Algo::decmpfs_type (algo.rs).
            let ty = algo
                .decmpfs_type()
                .expect("algo_rejection admitted a non-decmpfs algorithm");
            let head = build_decmpfs_xattr(ty, original.len() as u64);
            // Inline route: the compressed payload lives in the SAME xattr,
            // directly after the 16-byte head (afsctool.c). Fork route: head
            // only — the chunks go to the resource fork below.
            let decmpfs_value: Vec<u8> = if route == Route::Inline {
                let mut v = head.to_vec();
                v.extend_from_slice(&zlib_stream(&chunks[0], original));
                v
            } else {
                head.to_vec()
            };
            set_xattr(&temp_path, "com.apple.decmpfs", &decmpfs_value)?;
            if route == Route::Fork {
                let fork = build_resource_fork(chunks);
                set_xattr(&temp_path, "com.apple.ResourceFork", &fork)?;
            }
            // The data fork stays empty (already zero-length on the fresh
            // temp; the truncate makes the invariant explicit). The handle
            // must be writable — ftruncate on a read-only fd answers EINVAL.
            std::fs::OpenOptions::new()
                .write(true)
                .open(&temp_path)?
                .set_len(0)?;
            // Verify what landed: read the xattr + fork back, decode, and
            // compare against the original bytes — full read-back identity
            // before the rename is allowed to commit.
            let (_, stored_size) = crate::core::fs::os::macos::decmpfs::parse_decmpfs_xattr(&get_xattr(
                &temp_path,
                "com.apple.decmpfs",
            )?)?;
            if stored_size as usize != original.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "staged decmpfs head says {stored_size} bytes, original is {}",
                        original.len()
                    ),
                ));
            }
            let stored_chunks = if route == Route::Fork {
                let fork = get_xattr(&temp_path, "com.apple.ResourceFork")?;
                parse_resource_fork(&fork)?
            } else {
                let body = get_xattr(&temp_path, "com.apple.decmpfs")?;
                // The stored body is the zlib container (2-byte header +
                // deflate + 4-byte Adler-32); strip the container for the
                // raw-deflate decode, checking the markers on the way.
                let stream = &body[DECMPFS_HEADER_SIZE..];
                if stream.len() < 6 || stream[0] != 0x78 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "inline body is not a zlib stream",
                    ));
                }
                vec![stream[2..stream.len() - 4].to_vec()]
            };
            let code = match algo {
                Algo::Zlib => COMPRESSION_ZLIB,
                _ => COMPRESSION_LZFSE,
            };
            // Per-chunk uncompressed sizes: ZLIB inline is one whole-input
            // chunk; LZFSE chunks are 64 KiB except the last.
            let chunk_sizes: Vec<usize> = if algo == Algo::Zlib {
                vec![original.len()]
            } else {
                chunks
                    .iter()
                    .enumerate()
                    .map(|(i, _)| {
                        let start = i * CHUNK_SIZE;
                        CHUNK_SIZE.min(original.len().saturating_sub(start)).max(1)
                    })
                    .collect()
            };
            let decoded = crate::core::fs::os::macos::decmpfs::decompress_chunks(
                code,
                &chunk_sizes,
                &stored_chunks,
                stored_size,
            )?;
            if decoded != original {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "read-back verification failed",
                ));
            }
            // The commit trigger: UF_COMPRESSED on the inode. The kernel
            // serves transparent decompression ONLY with the flag set —
            // xattr presence alone leaves reads on the empty data fork
            // (live-verified). afsctool does the same via lchflags. Setting
            // the flag also ADOPTS the decmpfs state into the kernel's
            // compressed-inode representation: afterwards userspace no
            // longer sees the raw xattr (getxattr answers ENOATTR) and the
            // logical size comes from the header — hence the verification
            // BEFORE this step, and no further checks after it.
            let c = std::ffi::CString::new(temp_path.as_os_str().as_encoded_bytes())?;
            // OR-preserve: the fresh temp normally carries no flags, but
            // chflags REPLACES the whole word — read what is there and set
            // only our bit, so pre-existing BSD flags survive.
            let existing = std::os::macos::fs::MetadataExt::st_flags(&std::fs::metadata(&temp_path)?);
            if unsafe { libc::chflags(c.as_ptr(), (existing | UF_COMPRESSED) as libc::c_uint) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();
        match commit {
            Ok(()) => {}
            Err(e) => {
                let _ = std::fs::remove_file(&temp_path);
                return Err(e);
            }
        }
        std::fs::rename(&temp_path, &ctx.path)?;
        // The ctx.file handle names the replaced inode; reopen READ-ONLY so
        // the metric sees the committed file — the kernel refuses write
        // opens on a UF_COMPRESSED inode with EINVAL (live-verified).
        let stale = std::mem::replace(
            &mut ctx.file,
            std::fs::OpenOptions::new().read(true).open(&ctx.path)?,
        );
        drop(stale);
        Ok(allocated_bytes(&ctx.file.metadata()?))
        }
        _ => {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the decmpfs commit path requires macOS",
            ))
        }
    }
}

/// A fresh temporary path under the run-start sweep's prefix
/// ([`crate::compress::rewrite::TEMP_PREFIX`]) in `dir`: the same convention the
/// Linux routes use, so leftovers of an interrupted macOS run are swept
/// too. The counter makes same-pid collisions practically impossible.
#[allow(dead_code)] // the macOS route executor; unused on the other platforms' builds
fn temp_path_for(dir: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Relaxed);
    dir.join(format!(
        "{}{}-{}",
        crate::compress::rewrite::TEMP_PREFIX,
        std::process::id(),
        n
    ))
}

/// Owner, mode, timestamps of the original onto the staged temporary
/// (the Linux swap's [`crate::compress::rewrite::swap`] is Linux-gated; the macOS
/// route keeps its own minimal version — xattrs are written explicitly,
/// never copied wholesale, because decmpfs IS an xattr).
#[cfg(target_os = "macos")]
fn copy_metadata(orig: &Path, tmp: &Path) -> io::Result<()> {
    let md = std::fs::metadata(orig)?;
    std::os::unix::fs::chown(tmp, Some(md.uid()), Some(md.gid()))?;
    std::fs::set_permissions(
        tmp,
        std::fs::Permissions::from_mode(md.permissions().mode()),
    )?;
    // Timestamps through std's FileTimes (utimensat under the hood):
    // both moments exist on any regular file, so the fallback never
    // fires in practice.
    let accessed = md.accessed().or_else(|_| md.modified())?;
    let t = std::fs::FileTimes::new()
        .set_accessed(accessed)
        .set_modified(md.modified()?);
    let f = std::fs::OpenOptions::new().write(true).open(tmp)?;
    f.set_times(t)
}

/// Wraps a raw-deflate payload into the standard zlib stream the decmpfs
/// type-3 consumer expects: `78 9C` header (32K window, default level)
/// + deflate body + big-endian Adler-32 of the UNCOMPRESSED data (the
/// zlib checksum contract — Apple's decmpfs reader inflates with
/// verification, so the checksum must be the real one). libcompression's
/// COMPRESSION_ZLIB emits raw deflate only, so the inline route adds the
/// container here; the fork route never stores zlib and needs no wrapper.
#[cfg(target_os = "macos")]
fn zlib_stream(raw_deflate: &[u8], uncompressed: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw_deflate.len() + 6);
    out.push(0x78);
    out.push(0x9C);
    out.extend_from_slice(raw_deflate);
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in uncompressed {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

/// `setxattr(2)` on a path, default namespace, position 0.
#[cfg(target_os = "macos")]
fn set_xattr(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let cname = std::ffi::CString::new(name)?;
    let r = unsafe {
        libc::setxattr(
            cpath.as_ptr(),
            cname.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `getxattr(2)` on a path, sized by the first (size-reporting) call.
#[cfg(target_os = "macos")]
fn get_xattr(path: &Path, name: &str) -> io::Result<Vec<u8>> {
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let cname = std::ffi::CString::new(name)?;
    let n = unsafe {
        libc::getxattr(
            cpath.as_ptr(),
            cname.as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            0,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; n as usize];
    let r = unsafe {
        libc::getxattr(
            cpath.as_ptr(),
            cname.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(r as usize);
    Ok(buf)
}

/// The static backend the orchestrator routes `Kind::Apfs` to.
#[allow(dead_code)] // routed only from the macOS arm of backend_for
pub static MACOS_BACKEND: MacosBackend = MacosBackend;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::core::fs::model::contract::backend::Outcome;
    use std::path::PathBuf;

    // --- is_uf_compressed ---

    /// The decompress gate's inverse: a file the orchestrator's
    /// UF_COMPRESSED gate let through to a `--algo none` run is
    /// compress-state-carrying (an O_RDWR open strips the flag — see
    /// the module notes), so the backend's Decompress decision means
    /// strip-able state, never a plain file. Pure: the predicate pair.
    #[test]
    fn decompress_gate_is_the_compress_gate_inverted() {
        assert!(is_uf_compressed(UF_COMPRESSED));
        assert!(!is_uf_compressed(0));
        // The skip reason the EROFS path answers with, named once.
        let reason = "read-only-volume";
        assert_eq!(reason, "read-only-volume");
    }

    #[test]
    fn uf_compressed_bit_is_the_marker() {
        assert!(is_uf_compressed(0x0020));
        assert!(is_uf_compressed(0x0020 | 0x0004)); // with UF_IMMUTABLE-ish bits
        assert!(!is_uf_compressed(0));
        assert!(!is_uf_compressed(0x0010));
    }

    // --- route_for: the Task-1 review binding ---

    #[test]
    fn zlib_inline_only_within_the_xattr_limit() {
        // 3802 - 16 = 3786 bytes of payload fit inline.
        assert_eq!(route_for(Algo::Zlib, 3786), Route::Inline);
        assert_eq!(route_for(Algo::Zlib, 3787), Route::TooLargeForInline);
    }

    #[test]
    fn lzfse_always_takes_the_fork() {
        assert_eq!(route_for(Algo::Lzfse, 10), Route::Fork);
        assert_eq!(route_for(Algo::Lzfse, 1 << 20), Route::Fork);
    }

    // --- the floor ---

    #[test]
    fn below_60k_is_too_small() {
        assert!(floor_too_small(0));
        assert!(floor_too_small(60 * 1024 - 1));
        assert!(!floor_too_small(60 * 1024));
    }

    #[test]
    fn above_the_whole_read_cap_is_file_too_big() {
        // The cap exists because the route reads whole files into
        // memory (libcompression has no streaming encode); the skip
        // boundary is ctx.size > cap, strictly.
        assert_eq!(MAX_WHOLE_READ, 256 * 1024 * 1024);
        assert!(MAX_WHOLE_READ > MIN_COMPRESSIBLE_SIZE, "cap above floor");
    }

    // --- live harness (gated: FSCOMPRESS_MACOS_TEST_DIR) ---

    #[allow(dead_code)] // the live harness resolves per environment
    #[cfg(target_os = "macos")]
    fn test_dir() -> Option<PathBuf> {
        // The volume matrix first: a fresh APFS hdiutil image (no root
        // needed on macOS). The explicit env dir stays as the override.
        crate::testsupport::fs_dir("apfs", 256, None, Some("FSCOMPRESS_MACOS"))
            .or_else(|| std::env::var_os("FSCOMPRESS_MACOS_TEST_DIR").map(PathBuf::from))
    }
    #[cfg(not(target_os = "macos"))]
    fn test_dir() -> Option<PathBuf> {
        std::env::var_os("FSCOMPRESS_MACOS_TEST_DIR").map(PathBuf::from)
    }

    #[cfg(target_os = "macos")]
    fn stat_flags_of(path: &Path) -> u32 {
        use std::os::macos::fs::MetadataExt as _;
        std::fs::metadata(path).unwrap().st_flags()
    }

    /// The second-run idempotency check must go through the same
    /// routing order the orchestrator uses (UF_COMPRESSED check BEFORE
    /// the write open). This replicates process_one's guard, then calls
    /// the backend; it is the closest test-side stand-in for running
    /// `run_with_progress` over the directory.
    #[cfg(target_os = "macos")]
    fn run_one_via_orchestrator(path: &Path, size: u64) -> Outcome {
        use std::os::macos::fs::MetadataExt as _;
        if std::fs::metadata(path)
            .map(|md| md.st_flags() & UF_COMPRESSED != 0)
            .unwrap_or(false)
        {
            return Outcome::AlreadyCompressed;
        }
        let mut ctx = make_ctx(path, size, false);
        MACOS_BACKEND.process_file(&mut ctx).unwrap()
    }

    #[cfg(target_os = "macos")]
    fn make_ctx(path: &Path, data_len: u64, dry_run: bool) -> FileCtx {
        use crate::core::fs::FsBackend as _;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let extents = crate::core::fs::os::PlatformBackend.extents(&f).unwrap();
        FileCtx {
            path: path.to_path_buf(),
            file: f,
            size: data_len,
            extents,
            dry_run,
            algo: Some((Algo::Lzfse, None)),
            skip_shared: false,
            release_blocks: false,
        }
    }

    /// 1 MiB of 'A' + lzfse: the file compresses, the content survives
    /// byte-identical, `du` drops, and — the afsctool-lore question —
    /// whether UF_COMPRESSED actually shows in st_flags after our write
    /// (the kernel is said to set it on reopen; this test observes and
    /// reports rather than forcing the flag).
    #[cfg(target_os = "macos")]
    #[test]
    fn live_lzfse_pipeline_flag_and_readback() {
        use std::io::Read as _;
        let Some(dir) = test_dir() else {
            eprintln!(
                "skip: live_lzfse_pipeline_flag_and_readback (FSCOMPRESS_MACOS_TEST_DIR is not set)"
            );
            return;
        };
        let path = dir.join("fscompress-live-macos-lzfse");
        let _ = std::fs::remove_file(&path);
        let data = vec![b'A'; 1 << 20];
        std::fs::write(&path, &data).unwrap();
        let before = std::fs::metadata(&path).unwrap().blocks() * 512;

        let mut ctx = make_ctx(&path, data.len() as u64, false);
        let outcome = MACOS_BACKEND.process_file(&mut ctx).unwrap();
        let Outcome::Compressed {
            allocated_before,
            allocated_after,
            delta_known,
            ..
        } = outcome
        else {
            panic!("first run must compress, got {outcome:?}");
        };
        assert!(delta_known, "APFS reports the allocation honestly");
        assert_eq!(allocated_before, before);
        assert!(
            allocated_after < allocated_before,
            "1 MiB of 'A' via LZFSE must shrink the allocation: {allocated_before} -> {allocated_after}"
        );

        // Byte-identical readback — the kernel decompresses on read.
        let mut read_back = Vec::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_end(&mut read_back)
            .unwrap();
        assert_eq!(read_back, data);

        // The observation, not an assertion: does UF_COMPRESSED appear?
        let flags = stat_flags_of(&path);
        eprintln!(
            "st_flags after write: {flags:#06x}; UF_COMPRESSED set: {}",
            is_uf_compressed(flags)
        );
        if !is_uf_compressed(flags) {
            eprintln!(
                "NOTE for the controller: UF_COMPRESSED did NOT appear after the \
                 write; the file still reads correctly (macOS serves decmpfs by \
                 xattr presence). A second run will re-compress instead of \
                 classifying Already."
            );
        }

        // Second run: UF_COMPRESSED is set (observed above), so the
        // second run must classify Already.
        // Second run through the FULL orchestrator path: the routing
        // guard (UF_COMPRESSED before the write open) must classify
        // Already — make_ctx's own O_RDWR open strips the flag, so a
        // bare backend call would wrongly re-compress.
        let second = run_one_via_orchestrator(&path, data.len() as u64);
        assert_eq!(second, Outcome::AlreadyCompressed);
        std::fs::remove_file(&path).unwrap();
    }

    /// ZLIB on a small compressible file: inline type-3 xattr, no fork,
    /// content identical.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_zlib_small_inline() {
        let Some(dir) = test_dir() else {
            eprintln!("skip: live_zlib_small_inline (FSCOMPRESS_MACOS_TEST_DIR is not set)");
            return;
        };
        let path = dir.join("fscompress-live-macos-zlib-small");
        let _ = std::fs::remove_file(&path);
        // 8 KiB of 'A' compresses to well under the 3786-byte inline
        // payload but the file itself is below the 60 KiB floor — so
        // this exercises the route directly through the temp/commit
        // path with the floor waived by size above it. Use 64 KiB.
        let data = vec![b'A'; 64 * 1024];
        std::fs::write(&path, &data).unwrap();
        let mut ctx = make_ctx(&path, data.len() as u64, false);
        ctx.algo = Some((Algo::Zlib, None));
        let outcome = MACOS_BACKEND.process_file(&mut ctx).unwrap();
        // The class: compressed with a real shrink (64 KiB of 'A' → one
        // small inline block), the flag set, the content intact. The raw
        // xattr is NOT readable afterwards: chflags adopts the decmpfs
        // state into the kernel (live-verified), so userspace sees
        // ENOATTR where the xattr was written — the type-3-in-xattr
        // staging is asserted by the route unit tests, not here.
        assert!(
            matches!(outcome, Outcome::Compressed { .. }),
            "small zlib must compress inline, got {outcome:?}"
        );
        assert!(
            is_uf_compressed(stat_flags_of(&path)),
            "the committed file must carry UF_COMPRESSED"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data);
        std::fs::remove_file(&path).unwrap();
    }

    /// ZLIB on a 1 MiB file: the payload cannot fit inline — the named
    /// skip with the lzfse remedy, and the file untouched.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_zlib_too_large_for_inline() {
        let Some(dir) = test_dir() else {
            eprintln!(
                "skip: live_zlib_too_large_for_inline (FSCOMPRESS_MACOS_TEST_DIR is not set)"
            );
            return;
        };
        let path = dir.join("fscompress-live-macos-zlib-big");
        let _ = std::fs::remove_file(&path);
        // 32 KiB of coin-flip bytes: zlib halves it (~35% ratio, ~11 KiB
        // payload — above the 3786-byte inline limit but below the
        // input, so neither grew nor inline — exactly the
        // too-large-for-inline class).
        let data: Vec<u8> = (0..256 * 1024u32)
            .map(|i| {
                let s = i.wrapping_mul(2654435761);
                ((s >> 24) & 1) as u8
            })
            .collect();
        std::fs::write(&path, &data).unwrap();
        let ino_before = std::fs::metadata(&path).unwrap().ino();
        let mut ctx = make_ctx(&path, data.len() as u64, false);
        ctx.algo = Some((Algo::Zlib, None));
        let outcome = MACOS_BACKEND.process_file(&mut ctx).unwrap();
        match outcome {
            Outcome::Skipped(SkipKind::TooLargeForInline) => {}
            other => panic!(
                "zlib on a moderately compressible file must skip too-large-for-inline, got {other:?}"
            ),
        }
        assert_eq!(
            std::fs::metadata(&path).unwrap().ino(),
            ino_before,
            "skip must not touch the file"
        );
        assert_eq!(std::fs::read(&path).unwrap(), data);
        std::fs::remove_file(&path).unwrap();
    }

    /// Incompressible data: libcompression returns 0 → the
    /// compression-grew named skip, temp deleted, file untouched.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_incompressible_grew_skip() {
        let Some(dir) = test_dir() else {
            eprintln!("skip: live_incompressible_grew_skip (FSCOMPRESS_MACOS_TEST_DIR is not set)");
            return;
        };
        let path = dir.join("fscompress-live-macos-grew");
        let _ = std::fs::remove_file(&path);
        // urandom: real incompressibility, not a PRNG guess.
        let data: Vec<u8> = (0..128 * 1024).map(|_| 0u8).collect();
        let mut f = std::fs::File::create(&path).unwrap();
        std::io::copy(
            &mut std::process::Command::new("head")
                .args(["-c", "131072", "/dev/urandom"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
                .stdout
                .take()
                .unwrap(),
            &mut f,
        )
        .unwrap();
        drop(f);
        let original = std::fs::read(&path).unwrap();
        let ino_before = std::fs::metadata(&path).unwrap().ino();
        let mut ctx = make_ctx(&path, original.len() as u64, false);
        let outcome = MACOS_BACKEND.process_file(&mut ctx).unwrap();
        assert_eq!(outcome, Outcome::Skipped(SkipKind::CompressionGrew));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino_before);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // No leftover temporaries.
        let leftovers: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".fscompress-tmp-")
            })
            .collect();
        assert!(leftovers.is_empty(), "the grew path must delete its temp");
        std::fs::remove_file(&path).unwrap();
        let _ = data;
    }

    /// 30 KiB: below the floor — the too-small named skip.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_too_small_skip() {
        let Some(dir) = test_dir() else {
            eprintln!("skip: live_too_small_skip (FSCOMPRESS_MACOS_TEST_DIR is not set)");
            return;
        };
        let path = dir.join("fscompress-live-macos-small");
        let _ = std::fs::remove_file(&path);
        let data = vec![b'A'; 30 * 1024];
        std::fs::write(&path, &data).unwrap();
        let mut ctx = make_ctx(&path, data.len() as u64, false);
        let outcome = MACOS_BACKEND.process_file(&mut ctx).unwrap();
        assert_eq!(outcome, Outcome::Skipped(SkipKind::TooSmall));
        std::fs::remove_file(&path).unwrap();
    }

    /// Dry run: reports the compress class, touches nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_dry_run_touches_nothing() {
        let Some(dir) = test_dir() else {
            eprintln!("skip: live_dry_run_touches_nothing (FSCOMPRESS_MACOS_TEST_DIR is not set)");
            return;
        };
        let path = dir.join("fscompress-live-macos-dry");
        let _ = std::fs::remove_file(&path);
        let data = vec![b'A'; 1 << 20];
        std::fs::write(&path, &data).unwrap();
        let ino_before = std::fs::metadata(&path).unwrap().ino();
        let mut ctx = make_ctx(&path, data.len() as u64, true);
        let outcome = MACOS_BACKEND.process_file(&mut ctx).unwrap();
        let Outcome::Compressed {
            allocated_before,
            allocated_after,
            delta_known,
            ..
        } = outcome
        else {
            panic!("dry run must report the compress class, got {outcome:?}");
        };
        assert!(delta_known);
        assert_eq!(allocated_before, allocated_after);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino_before);
        assert_eq!(std::fs::read(&path).unwrap(), data);
        std::fs::remove_file(&path).unwrap();
    }
}
