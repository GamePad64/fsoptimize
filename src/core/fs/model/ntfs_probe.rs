//! The Linux ntfs3 empirical probe (spec section 5): before rewriting
//! anything, ask the actual mounted filesystem whether it compresses —
//! ntfs3 only compresses on write since kernel 6.15, and no version
//! answers a `st_blocks`-free question honestly. The probe writes two
//! ~1 MiB scratch files of maximally compressible data into the target
//! directory, one with the NTFS compressed attribute set and one control,
//! and compares their `st_blocks` allocation: on a compressing ntfs3 the
//! flagged write shrinks; on a pre-6.15 ntfs3 (or any other filesystem)
//! both stay full-size. Content identity is verified by hashing — the
//! metric is meaningless if the bytes did not survive.
//!
//! The compressed attribute travels as an xattr: `system.ntfs_attrib`,
//! a little-endian u32 bitmask with `FILE_ATTRIBUTE_COMPRESSED` (0x800)
//! in bit 0x0800. Live-verified in the design session: ntfs3 accepts
//! `struct.pack('<I', 0x800)` — a 4-byte little-endian u32.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// The attribute value bytes: 0x800 (FILE_ATTRIBUTE_COMPRESSED) as a
/// little-endian u32.
pub fn flag_value_bytes() -> [u8; 4] {
    0x800u32.to_le_bytes()
}

/// The probe arithmetic: compression happened iff the flagged write
/// allocated strictly less than both the control write (same bytes, same
/// directory, no flag) and the logical size. The control comparison is
/// the discriminator (ntfs3 < 6.15 writes both full-size); the logical
/// comparison guards against a filesystem reporting nonsense in the
/// flagged direction.
pub fn probe_verdict(flagged_alloc: u64, control_alloc: u64, logical: u64) -> bool {
    flagged_alloc < control_alloc && flagged_alloc < logical
}

/// Sets the NTFS compressed attribute on `path` via the
/// `system.ntfs_attrib` xattr (Linux ntfs3). Call on an empty or freshly
/// written file before the data lands — ntfs3 compresses on write.
pub fn set_ntfs_compressed_flag(path: &Path) -> std::io::Result<()> {
    xattr::set(path, "system.ntfs_attrib", &flag_value_bytes())
}

/// Probe result cache, keyed by the directory's `st_dev`: different dev
/// numbers mean different filesystems, so a verdict for one cannot stand
/// for another; same dev (the common case — one volume per run) probes
/// once per process. A `OnceLock<bool>` would be WRONG across volumes.
fn probe_cache() -> &'static Mutex<HashMap<u64, bool>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The cached wrapper the backend calls: one real probe per `st_dev`.
pub fn ntfs3_supports_compress_cached(dir: &Path) -> std::io::Result<bool> {
    let dev = std::fs::metadata(dir)?.dev();
    let mut cache = probe_cache().lock().unwrap();
    if let Some(&v) = cache.get(&dev) {
        return Ok(v);
    }
    let verdict = ntfs3_supports_compress(dir)?;
    cache.insert(dev, verdict);
    Ok(verdict)
}

/// The empirical probe itself: ~2 MiB of scratch writes into `dir`,
/// then the [`probe_verdict`] arithmetic on the two allocations.
///
/// Cost note: this is ~2 MiB of writes plus syncs, once per volume per
/// process through [`ntfs3_supports_compress_cached`] — cheap next to
/// rewriting real files, and it cannot be trusted across processes
/// (kernel upgrades, remounts).
///
/// Any failure to even set the flag (a non-ntfs3 filesystem, a kernel
/// without the xattr, a read-only mount) answers `false` — unsupported,
/// not an error: the caller skips the file with a reason either way.
pub fn ntfs3_supports_compress(dir: &Path) -> std::io::Result<bool> {
    const PAYLOAD: usize = 1 << 20;
    let data = vec![b'A'; PAYLOAD];
    let temp = tempfile::tempdir_in(dir)?;

    let flagged_path = temp.path().join("probe-flagged");
    let control_path = temp.path().join("probe-control");

    // Flagged write: the attribute set BEFORE the data lands, so the
    // kernel compresses on write (that is how ntfs3 works).
    let mut flagged = std::fs::File::create(&flagged_path)?;
    if let Err(e) = set_ntfs_compressed_flag(&flagged_path) {
        tracing::debug!(
            dir = %dir.display(),
            error = %e,
            "the compressed attribute is not settable here; the ntfs3 probe answers unsupported"
        );
        return Ok(false);
    }
    flagged.write_all(&data)?;
    flagged.sync_all()?;
    drop(flagged);

    // Control write: identical bytes, no flag, same directory.
    let mut control = std::fs::File::create(&control_path)?;
    control.write_all(&data)?;
    control.sync_all()?;
    drop(control);

    // The metric is meaningless if the bytes did not survive; read both
    // back and compare before trusting any st_blocks difference.
    let mut read_back = Vec::with_capacity(PAYLOAD);
    std::fs::File::open(&flagged_path)?.read_to_end(&mut read_back)?;
    if read_back != data {
        tracing::warn!(
            dir = %dir.display(),
            "the probe's flagged write did not read back identical; answering unsupported"
        );
        return Ok(false);
    }
    let mut read_back = Vec::with_capacity(PAYLOAD);
    std::fs::File::open(&control_path)?.read_to_end(&mut read_back)?;
    if read_back != data {
        tracing::warn!(
            dir = %dir.display(),
            "the probe's control write did not read back identical; answering unsupported"
        );
        return Ok(false);
    }

    let flagged_alloc = std::fs::metadata(&flagged_path)?.blocks() * 512;
    let control_alloc = std::fs::metadata(&control_path)?.blocks() * 512;
    Ok(probe_verdict(flagged_alloc, control_alloc, PAYLOAD as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_discriminates_compressing_from_not() {
        // flagged_alloc, control_alloc, logical
        assert!(
            probe_verdict(256 * 512, 2048 * 512, 1024 * 1024),
            "flagged write shrank"
        );
        assert!(
            !probe_verdict(2048 * 512, 2048 * 512, 1024 * 1024),
            "both full-size: no compression"
        );
        assert!(
            !probe_verdict(2048 * 512, 256 * 512, 1024 * 1024),
            "control smaller than flagged: nonsense, reject"
        );
    }

    #[test]
    fn flag_bytes_are_little_endian_u32() {
        let want = [0x00, 0x08, 0x00, 0x00]; // 0x800 LE
        assert_eq!(flag_value_bytes(), want);
    }

    /// Without ntfs3 anywhere, the probe must not answer "supported".
    /// On this repo's btrfs (or ext4, or tmpfs) the `system.ntfs_attrib`
    /// xattr either fails to set or the two allocations come out equal —
    /// both paths land on `Ok(false)`.
    #[test]
    fn the_probe_answers_unsupported_without_ntfs3() {
        let dir = tempfile::tempdir().unwrap();
        match ntfs3_supports_compress(dir.path()) {
            Ok(supported) => assert!(
                !supported,
                "a non-ntfs3 filesystem must not pass the compression probe"
            ),
            Err(e) => panic!("the probe must answer Ok(false), not error: {e}"),
        }
    }

    /// The live ntfs3 harness (spec Step 5): gated on `FSCOMPRESS_NTFS_TEST_DIR`
    /// pointing at an already-mounted ntfs3 directory; absent, the test
    /// eprintln-skips (the FSDEDUP_TEST_DIR convention). NO st_blocks
    /// assertions here — the ntfs3 metric gotcha (spec §2 fact 4) is that
    /// st_blocks can stay constant across a compressed rewrite. What must
    /// hold everywhere: content hash and size unchanged, the compressed
    /// attribute present, the flag+swap pipeline through the real
    /// machinery (the full copy-swap protocol with the flag hook).
    #[cfg(target_os = "linux")]
    #[test]
    fn live_ntfs3_flag_swap_pipeline() {
        use std::io::Write as _;

        let Some(dir) = std::env::var_os("FSCOMPRESS_NTFS_TEST_DIR") else {
            eprintln!(
                "skip: live_ntfs3_flag_swap_pipeline (FSCOMPRESS_NTFS_TEST_DIR is not set; no ntfs3 to test against)"
            );
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let path = dir.join("fscompress-live-ntfs3");
        let data = vec![b'A'; 1 << 20];
        std::fs::write(&path, &data).unwrap();

        // The same pipeline the NTFS backend drives: probe, then the full
        // copy-swap protocol with the flag hook on the fresh temporary.
        let supports = ntfs3_supports_compress(&dir).unwrap();
        eprintln!("ntfs3 probe on {}: {supports}", dir.display());
        if supports {
            let ranges = [(0u64, data.len() as u64)];
            crate::core::fs::model::contract::rewrite::swap::swap_rewrite_with(
                &path,
                &ranges,
                false,
                Some(&|p: &Path| set_ntfs_compressed_flag(p)),
            )
            .unwrap();
        } else {
            // No on-write compression here (pre-6.15 kernel, or mount
            // options that defeat it — observed with `prealloc`). The
            // flag itself must still set and survive: live-verified,
            // ntfs3 accepts system.ntfs_attrib ONLY on an empty file
            // (EOPNOTSUPP on a non-empty one), so recreate flag-first.
            std::fs::remove_file(&path).unwrap();
            let mut f = std::fs::File::create(&path).unwrap();
            set_ntfs_compressed_flag(&path).unwrap();
            f.write_all(&data).unwrap();
            f.sync_all().unwrap();
        }

        // Content and size untouched by the rewrite.
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, data.len());
        // The compressed attribute is on: 0x800, or 0x820 with the
        // archive bit (0x20) ntfs3 may keep set alongside.
        let value = xattr::get(&path, "system.ntfs_attrib").unwrap().unwrap();
        let bits = u32::from_le_bytes(value[..4].try_into().unwrap());
        assert!(
            bits & 0x800 == 0x800,
            "compressed bit must be set, got 0x{bits:08x}"
        );
        std::fs::remove_file(&path).unwrap();
    }
}
