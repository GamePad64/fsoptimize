//! Every compression algorithm the compress phase names, and every
//! per-platform parameter each one carries — THE single place where
//! per-platform algorithm parameters live (user mandate): the level
//! ranges the parser validates against, btrfs's `compress_type` byte,
//! f2fs's mount-option algorithm ids, Windows WOF's
//! `FILE_PROVIDER_COMPRESSION_*` ids, and macOS decmpfs's xattr types.
//! The backends route their per-algo constants through the `impl Algo`
//! methods instead of keeping their own tables.
//!
//! No `Other` variant: an unknown `--algo` name is a parse error, and
//! every platform parameter is an `Option` (a level-less algorithm, or
//! one with no route on a platform, answers `None`).
// crate-level API surface: items here serve other platform routes,
// alternate frontends, or tests that the single fsoptimize binary does not
// construct in its own build. Kept pub deliberately (family convention: the
// module tree is the public contract).

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::str::FromStr;
use std::sync::OnceLock;

/// The composed report reasons, memoized: each (template, algo-name) pair
/// is formatted and leaked exactly once per process, on first use. The
/// report keys are `&'static str` (spec section 5), so the composed
/// strings must live forever; the table bounds the total at
/// templates x algos (4 x 8) strings for the whole process.
static REJECTION_REASONS: OnceLock<HashMap<(&'static str, &'static str), &'static str>> =
    OnceLock::new();

/// Builds a report reason that names the rejected algorithm, from the
/// memoized table above.
pub fn rejected_reason(template: &'static str, algo: &Algo) -> &'static str {
    let table = REJECTION_REASONS.get_or_init(|| {
        let mut m = HashMap::new();
        type ReasonTemplate = (&'static str, fn(&str) -> String);
        let templates: [ReasonTemplate; 6] = [
            ("zfs", |n| {
                format!("algo-rejected-zfs-{n} (remedy: zfs set compression=<algo> <dataset>)")
            }),
            ("bcachefs", |n| {
                format!(
                    "algo-rejected-bcachefs-{n} (remedy: bcachefs set-fs-option compress=<algo>)"
                )
            }),
            ("ntfs", |n| {
                format!("algo-rejected-ntfs-{n} (remedy: run on Windows, or use --algo lznt1)")
            }),
            ("btrfs", |n| {
                format!("algo-rejected-btrfs-{n} (remedy: use --algo zstd|zlib|lzo)")
            }),
            ("f2fs", |n| {
                format!(
                    "algo-rejected-f2fs-{n} (remedy: remount with compress_algorithm=<algo> and compress_mode=user)"
                )
            }),
            ("macos", |n| {
                format!("algo-rejected-macos-{n} (remedy: --algo lzfse|zlib)")
            }),
        ];
        let names: [&'static str; 10] = [
            "zstd",
            "zlib",
            "lzo",
            "lz4",
            "lznt1",
            "xpress4k",
            "xpress8k",
            "xpress16k",
            "lzx",
            "lzfse",
        ];
        for (tpl, fmt) in templates {
            for name in names {
                let reason: &'static str = Box::leak(fmt(name).into_boxed_str());
                m.insert((tpl, name), reason);
            }
        }
        m
    });
    let name = algo.name();
    table[&(template, name)]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    /// `--algo none`: remove the filesystem's compression from the file —
    /// the inverse pass. No dialect mapper answers for it; the backends
    /// special-case it as the decompress request.
    None,
    Zstd,
    Zlib,
    Lzo,
    Lz4,
    Lznt1,
    Xpress4k,
    Xpress8k,
    Xpress16k,
    Lzx,
    /// LZFSE via libcompression — the macOS decmpfs fork route (no level).
    Lzfse,
}

/// btrfs `enum btrfs_compression_type` (fs/btrfs/fs.h): the
/// `compress_type` byte the defrag-range ioctl's union carries. Mirrored
/// here so the parameter table lives in ONE place on every platform; the
/// const-assert block below pins the mirrors to `os::linux::btrfs_ffi`'s
/// originals on Linux, so the two cannot drift apart.
pub const BTRFS_COMPRESS_ZLIB: u8 = 1;
pub const BTRFS_COMPRESS_LZO: u8 = 2;
pub const BTRFS_COMPRESS_ZSTD: u8 = 3;

#[cfg(target_os = "linux")]
const _: () = {
    assert!(BTRFS_COMPRESS_ZSTD == crate::core::fs::os::linux::btrfs_ffi::BTRFS_COMPRESS_ZSTD);
    assert!(BTRFS_COMPRESS_ZLIB == crate::core::fs::os::linux::btrfs_ffi::BTRFS_COMPRESS_ZLIB);
    assert!(BTRFS_COMPRESS_LZO == crate::core::fs::os::linux::btrfs_ffi::BTRFS_COMPRESS_LZO);
};

/// Windows WOF FILE-provider algorithm ids (`FILE_PROVIDER_COMPRESSION_*`,
/// winioctl.h, verified live on Windows: XPRESS4K=0, LZX=1, XPRESS8K=2,
/// XPRESS16K=3). Mirrored here so the parameter table builds (and is
/// unit-tested) on every platform; the const-assert block pins the mirrors
/// to fs-core's windows-sys re-exports on Windows.
pub const WOF_ALGO_XPRESS4K: u32 = 0;
pub const WOF_ALGO_XPRESS8K: u32 = 2;
pub const WOF_ALGO_XPRESS16K: u32 = 3;
pub const WOF_ALGO_LZX: u32 = 1;

#[cfg(target_os = "windows")]
const _: () = {
    assert!(WOF_ALGO_XPRESS4K == crate::core::fs::os::windows::FILE_PROVIDER_COMPRESSION_XPRESS4K);
    assert!(WOF_ALGO_XPRESS8K == crate::core::fs::os::windows::FILE_PROVIDER_COMPRESSION_XPRESS8K);
    assert!(
        WOF_ALGO_XPRESS16K == crate::core::fs::os::windows::FILE_PROVIDER_COMPRESSION_XPRESS16K
    );
    assert!(WOF_ALGO_LZX == crate::core::fs::os::windows::FILE_PROVIDER_COMPRESSION_LZX);
};

/// macOS decmpfs xattr compression types (xnu's decmpfs; the primitives
/// live in `core::fs::os::macos::decmpfs`): zlib inline (type 3) and the
/// LZFSE resource fork (type 12). Mirrored here like the WOF ids;
/// const-asserted against the OS-layer originals on macOS.
pub const DECMPFS_TYPE_ZLIB_XATTR: u32 = 3;
pub const DECMPFS_TYPE_LZFSE_RESOURCE_FORK: u32 = 12;

#[cfg(target_os = "macos")]
const _: () = {
    assert!(DECMPFS_TYPE_ZLIB_XATTR == crate::core::fs::os::macos::decmpfs::CMP_ZLIB_XATTR);
    assert!(
        DECMPFS_TYPE_LZFSE_RESOURCE_FORK
            == crate::core::fs::os::macos::decmpfs::CMP_LZFSE_RESOURCE_FORK
    );
};

/// f2fs `enum compress_algorithm_type` (fs/f2fs/f2fs.h): the numeric ids
/// behind the `compress_algorithm` mount option (LZO=0, LZ4=1, ZSTD=2).
pub const F2FS_COMPRESS_LZO: u32 = 0;
pub const F2FS_COMPRESS_LZ4: u32 = 1;
pub const F2FS_COMPRESS_ZSTD: u32 = 2;

impl Algo {
    /// The `--algo` spelling, for report keys and messages.
    pub fn name(self) -> &'static str {
        match self {
            Algo::None => "none",
            Algo::Zstd => "zstd",
            Algo::Zlib => "zlib",
            Algo::Lzo => "lzo",
            Algo::Lz4 => "lz4",
            Algo::Lznt1 => "lznt1",
            Algo::Xpress4k => "xpress4k",
            Algo::Xpress8k => "xpress8k",
            Algo::Xpress16k => "xpress16k",
            Algo::Lzx => "lzx",
            Algo::Lzfse => "lzfse",
        }
    }

    /// The accepted `--algo name:level` range, `None` for the level-less
    /// algorithms: zstd -15..=15 (negatives trade ratio for speed), zlib
    /// 1..=9 (Linux btrfs), lz4 3..=16 (the f2fs mount-option range);
    /// lzo, lznt1, the WOF names and lzfse take no level at all.
    pub fn level_range(self) -> Option<RangeInclusive<i8>> {
        match self {
            Algo::Zstd => Some(-15..=15),
            Algo::Zlib => Some(1..=9),
            Algo::Lz4 => Some(3..=16),
            Algo::None
            | Algo::Lzo
            | Algo::Lznt1
            | Algo::Xpress4k
            | Algo::Xpress8k
            | Algo::Xpress16k
            | Algo::Lzx
            | Algo::Lzfse => None,
        }
    }

    /// The btrfs `compress_type` byte for the defrag-range ioctl's union
    /// (Linux btrfs). The mount-option algorithms only; every other name
    /// has no btrfs route and answers `None`.
    pub fn btrfs_compress_type(self) -> Option<u8> {
        match self {
            Algo::Zstd => Some(BTRFS_COMPRESS_ZSTD),
            Algo::Zlib => Some(BTRFS_COMPRESS_ZLIB),
            Algo::Lzo => Some(BTRFS_COMPRESS_LZO),
            Algo::None
            | Algo::Lz4
            | Algo::Lznt1
            | Algo::Xpress4k
            | Algo::Xpress8k
            | Algo::Xpress16k
            | Algo::Lzx
            | Algo::Lzfse => None,
        }
    }

    /// The f2fs `compress_algorithm` id (fs/f2fs/f2fs.h). The f2fs
    /// mount-option algorithms only; everything else answers `None`.
    pub fn f2fs_algorithm_id(self) -> Option<u32> {
        match self {
            Algo::Lz4 => Some(F2FS_COMPRESS_LZ4),
            Algo::Zstd => Some(F2FS_COMPRESS_ZSTD),
            Algo::Lzo => Some(F2FS_COMPRESS_LZO),
            Algo::None
            | Algo::Zlib
            | Algo::Lznt1
            | Algo::Xpress4k
            | Algo::Xpress8k
            | Algo::Xpress16k
            | Algo::Lzx
            | Algo::Lzfse => None,
        }
    }

    /// The Windows WOF FILE-provider algorithm identifier
    /// (`FILE_PROVIDER_COMPRESSION_*`) for `FSCTL_SET_EXTERNAL_BACKING`.
    /// The four XPRESS/LZX names only; lznt1 has its own ioctl and the
    /// rest are not NTFS names at all — all answer `None`.
    pub fn wof_provider_algorithm(self) -> Option<u32> {
        match self {
            Algo::Xpress4k => Some(WOF_ALGO_XPRESS4K),
            Algo::Xpress8k => Some(WOF_ALGO_XPRESS8K),
            Algo::Xpress16k => Some(WOF_ALGO_XPRESS16K),
            Algo::Lzx => Some(WOF_ALGO_LZX),
            Algo::None
            | Algo::Lznt1
            | Algo::Zstd
            | Algo::Zlib
            | Algo::Lzo
            | Algo::Lz4
            | Algo::Lzfse => None,
        }
    }

    /// The macOS decmpfs xattr compression type: LZFSE's resource fork
    /// (type 12) and zlib's inline xattr (type 3). Every other algorithm
    /// has no decmpfs route and answers `None`.
    pub fn decmpfs_type(self) -> Option<u32> {
        match self {
            Algo::Lzfse => Some(DECMPFS_TYPE_LZFSE_RESOURCE_FORK),
            Algo::Zlib => Some(DECMPFS_TYPE_ZLIB_XATTR),
            Algo::None
            | Algo::Zstd
            | Algo::Lzo
            | Algo::Lz4
            | Algo::Lznt1
            | Algo::Xpress4k
            | Algo::Xpress8k
            | Algo::Xpress16k
            | Algo::Lzx => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AlgoError {
    #[error(
        "unknown algorithm {0:?}; expected zstd, zlib, lzo, lz4, lznt1, xpress4k, xpress8k, xpress16k, lzx or lzfse"
    )]
    Unknown(String),
    #[error("{algo} takes no level; use --algo {algo}")]
    LevelNotAllowed { algo: String },
    #[error("{algo} level {level} is out of range {lo}..={hi}")]
    LevelOutOfRange {
        algo: String,
        level: i8,
        lo: i8,
        hi: i8,
    },
    #[error("{algo} level {level:?} is not a number")]
    BadLevel { algo: String, level: String },
}

/// Parses a bare algorithm name (`"zstd"`, `"lzfse"`, …). Name:level
/// forms go through [`parse_algo`], which also validates the level
/// against [`Algo::level_range`].
impl std::str::FromStr for Algo {
    type Err = AlgoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Algo::None),
            "zstd" => Ok(Algo::Zstd),
            "zlib" => Ok(Algo::Zlib),
            "lzo" => Ok(Algo::Lzo),
            "lz4" => Ok(Algo::Lz4),
            "lznt1" => Ok(Algo::Lznt1),
            "xpress4k" => Ok(Algo::Xpress4k),
            "xpress8k" => Ok(Algo::Xpress8k),
            "xpress16k" => Ok(Algo::Xpress16k),
            "lzx" => Ok(Algo::Lzx),
            "lzfse" => Ok(Algo::Lzfse),
            _ => Err(AlgoError::Unknown(s.to_owned())),
        }
    }
}

/// Parses the `name[:level]` shape the btrfs mount option uses. The level
/// is validated against the algorithm's own [`Algo::level_range`].
pub fn parse_algo(s: &str) -> Result<(Algo, Option<i8>), AlgoError> {
    let (name, level) = match s.split_once(':') {
        Some((n, l)) => (n, Some(l)),
        None => (s, None),
    };
    let algo = Algo::from_str(name)?;
    match (level, algo.level_range()) {
        (None, _) => Ok((algo, None)),
        (Some(_), None) => Err(AlgoError::LevelNotAllowed {
            algo: name.to_owned(),
        }),
        (Some(l), Some(range)) => match l.parse::<i8>() {
            Ok(v) if range.contains(&v) => Ok((algo, Some(v))),
            Ok(v) => Err(AlgoError::LevelOutOfRange {
                algo: name.to_owned(),
                level: v,
                lo: *range.start(),
                hi: *range.end(),
            }),
            Err(_) => Err(AlgoError::BadLevel {
                algo: name.to_owned(),
                level: l.to_owned(),
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    #[test]
    fn none_parses_and_takes_no_level() {
        assert_eq!(Algo::from_str("none").unwrap(), Algo::None);
        assert_eq!(Algo::None.name(), "none");
        assert_eq!(parse_algo("none").unwrap(), (Algo::None, None));
        assert!(matches!(
            parse_algo("none:5"),
            Err(AlgoError::LevelNotAllowed { .. })
        ));
    }

    #[test]
    fn none_has_no_dialect_mapping() {
        assert_eq!(Algo::None.level_range(), None);
        assert_eq!(Algo::None.btrfs_compress_type(), None);
        assert_eq!(Algo::None.f2fs_algorithm_id(), None);
        assert_eq!(Algo::None.wof_provider_algorithm(), None);
        assert_eq!(Algo::None.decmpfs_type(), None);
    }

    use super::*;

    // --- parse_algo: the name[:level] contract ---

    #[test]
    fn zstd_takes_negative_and_positive_levels() {
        assert_eq!(parse_algo("zstd:15"), Ok((Algo::Zstd, Some(15))));
        assert_eq!(parse_algo("zstd:-1"), Ok((Algo::Zstd, Some(-1))));
    }

    #[test]
    fn zstd_level_range_is_15_to_15() {
        assert_eq!(parse_algo("zstd:-15"), Ok((Algo::Zstd, Some(-15))));
        assert_eq!(parse_algo("zstd:0"), Ok((Algo::Zstd, Some(0))));
        assert!(matches!(
            parse_algo("zstd:16"),
            Err(AlgoError::LevelOutOfRange {
                level: 16,
                lo: -15,
                hi: 15,
                ..
            })
        ));
        assert!(matches!(
            parse_algo("zstd:-16"),
            Err(AlgoError::LevelOutOfRange { level: -16, .. })
        ));
    }

    #[test]
    fn zlib_level_range_is_one_to_nine() {
        assert_eq!(parse_algo("zlib:1"), Ok((Algo::Zlib, Some(1))));
        assert_eq!(parse_algo("zlib:9"), Ok((Algo::Zlib, Some(9))));
        assert!(matches!(
            parse_algo("zlib:10"),
            Err(AlgoError::LevelOutOfRange {
                level: 10,
                lo: 1,
                hi: 9,
                ..
            })
        ));
        assert!(matches!(
            parse_algo("zlib:0"),
            Err(AlgoError::LevelOutOfRange { level: 0, .. })
        ));
    }

    #[test]
    fn lzo_takes_no_level() {
        assert_eq!(parse_algo("lzo"), Ok((Algo::Lzo, None)));
        assert!(matches!(
            parse_algo("lzo:3"),
            Err(AlgoError::LevelNotAllowed { .. })
        ));
        // A bare colon is still a level part, empty or not.
        assert!(matches!(
            parse_algo("lzo:"),
            Err(AlgoError::LevelNotAllowed { .. })
        ));
    }

    #[test]
    fn algo_without_level_means_filesystem_default() {
        assert_eq!(parse_algo("zstd"), Ok((Algo::Zstd, None)));
        assert_eq!(parse_algo("zlib"), Ok((Algo::Zlib, None)));
    }

    #[test]
    fn unknown_algo_name_is_rejected() {
        assert!(matches!(parse_algo("garbage"), Err(AlgoError::Unknown(_))));
        assert!(matches!(parse_algo(""), Err(AlgoError::Unknown(_))));
    }

    #[test]
    fn non_numeric_level_is_rejected() {
        assert!(matches!(
            parse_algo("zstd:abc"),
            Err(AlgoError::BadLevel { .. })
        ));
        // For an algorithm with levels, an empty level part is not a number.
        assert!(matches!(
            parse_algo("zstd:"),
            Err(AlgoError::BadLevel { .. })
        ));
    }

    #[test]
    fn lz4_parses_with_levels_3_to_16() {
        assert_eq!(parse_algo("lz4"), Ok((Algo::Lz4, None)));
        assert_eq!(parse_algo("lz4:7"), Ok((Algo::Lz4, Some(7))));
        assert!(matches!(
            parse_algo("lz4:2"),
            Err(AlgoError::LevelOutOfRange { lo: 3, hi: 16, .. })
        ));
        assert!(matches!(
            parse_algo("lz4:17"),
            Err(AlgoError::LevelOutOfRange { .. })
        ));
        assert!(matches!(
            parse_algo("lz4:x"),
            Err(AlgoError::BadLevel { .. })
        ));
    }

    #[test]
    fn lz4_name_roundtrips() {
        assert_eq!(Algo::Lz4.name(), "lz4");
    }

    #[test]
    fn ntfs_algorithms_parse_without_level() {
        for (s, want) in [
            ("lznt1", Algo::Lznt1),
            ("xpress4k", Algo::Xpress4k),
            ("xpress8k", Algo::Xpress8k),
            ("xpress16k", Algo::Xpress16k),
            ("lzx", Algo::Lzx),
            ("lzfse", Algo::Lzfse),
        ] {
            let (algo, level) = parse_algo(s).unwrap_or_else(|e| panic!("{s}: {e}"));
            assert_eq!(algo, want);
            assert_eq!(level, None, "{s} takes no level");
        }
    }

    #[test]
    fn ntfs_algorithms_reject_levels() {
        for s in ["lznt1:9", "xpress8k:3", "lzx:1", "lzfse:1"] {
            assert!(
                matches!(parse_algo(s), Err(AlgoError::LevelNotAllowed { .. })),
                "{s} must be rejected as level-taking"
            );
        }
    }

    #[test]
    fn algo_name_roundtrips() {
        for (algo, name) in [
            (Algo::Lznt1, "lznt1"),
            (Algo::Xpress4k, "xpress4k"),
            (Algo::Xpress8k, "xpress8k"),
            (Algo::Xpress16k, "xpress16k"),
            (Algo::Lzx, "lzx"),
            (Algo::Zstd, "zstd"),
            (Algo::Zlib, "zlib"),
            (Algo::Lzo, "lzo"),
            (Algo::Lz4, "lz4"),
            (Algo::Lzfse, "lzfse"),
        ] {
            assert_eq!(algo.name(), name);
        }
    }

    #[test]
    fn unknown_message_names_the_new_set() {
        let err = parse_algo("brotli").unwrap_err();
        assert!(err.to_string().contains("lznt1"), "message: {err}");
    }

    // --- the per-platform parameter tables ---

    #[test]
    fn level_ranges_match_the_mount_options() {
        assert_eq!(Algo::Zstd.level_range(), Some(-15..=15));
        assert_eq!(Algo::Zlib.level_range(), Some(1..=9));
        assert_eq!(Algo::Lz4.level_range(), Some(3..=16));
        for algo in [
            Algo::Lzo,
            Algo::Lznt1,
            Algo::Xpress4k,
            Algo::Xpress8k,
            Algo::Xpress16k,
            Algo::Lzx,
            Algo::Lzfse,
        ] {
            assert_eq!(algo.level_range(), None, "{algo:?} takes no level");
        }
    }

    #[test]
    fn btrfs_compress_type_names_the_mount_option_algorithms() {
        assert_eq!(Algo::Zstd.btrfs_compress_type(), Some(BTRFS_COMPRESS_ZSTD));
        assert_eq!(Algo::Zlib.btrfs_compress_type(), Some(BTRFS_COMPRESS_ZLIB));
        assert_eq!(Algo::Lzo.btrfs_compress_type(), Some(BTRFS_COMPRESS_LZO));
        for algo in [
            Algo::Lz4,
            Algo::Lznt1,
            Algo::Xpress4k,
            Algo::Xpress8k,
            Algo::Xpress16k,
            Algo::Lzx,
            Algo::Lzfse,
        ] {
            assert_eq!(algo.btrfs_compress_type(), None, "{algo:?} is not btrfs");
        }
    }

    #[test]
    fn f2fs_algorithm_id_names_the_mount_option_algorithms() {
        assert_eq!(Algo::Lz4.f2fs_algorithm_id(), Some(F2FS_COMPRESS_LZ4));
        assert_eq!(Algo::Zstd.f2fs_algorithm_id(), Some(F2FS_COMPRESS_ZSTD));
        assert_eq!(Algo::Lzo.f2fs_algorithm_id(), Some(F2FS_COMPRESS_LZO));
        for algo in [
            Algo::Zlib,
            Algo::Lznt1,
            Algo::Xpress4k,
            Algo::Xpress8k,
            Algo::Xpress16k,
            Algo::Lzx,
            Algo::Lzfse,
        ] {
            assert_eq!(algo.f2fs_algorithm_id(), None, "{algo:?} is not f2fs");
        }
    }

    #[test]
    fn wof_provider_algorithm_names_the_xpress_lzx_family() {
        assert_eq!(
            Algo::Xpress4k.wof_provider_algorithm(),
            Some(WOF_ALGO_XPRESS4K)
        );
        assert_eq!(
            Algo::Xpress8k.wof_provider_algorithm(),
            Some(WOF_ALGO_XPRESS8K)
        );
        assert_eq!(
            Algo::Xpress16k.wof_provider_algorithm(),
            Some(WOF_ALGO_XPRESS16K)
        );
        assert_eq!(Algo::Lzx.wof_provider_algorithm(), Some(WOF_ALGO_LZX));
        for algo in [
            Algo::Lznt1,
            Algo::Zstd,
            Algo::Zlib,
            Algo::Lzo,
            Algo::Lz4,
            Algo::Lzfse,
        ] {
            assert_eq!(algo.wof_provider_algorithm(), None, "{algo:?} is not WOF");
        }
    }

    #[test]
    fn decmpfs_type_names_lzfse_and_zlib() {
        assert_eq!(
            Algo::Lzfse.decmpfs_type(),
            Some(DECMPFS_TYPE_LZFSE_RESOURCE_FORK)
        );
        assert_eq!(Algo::Zlib.decmpfs_type(), Some(DECMPFS_TYPE_ZLIB_XATTR));
        for algo in [
            Algo::Zstd,
            Algo::Lzo,
            Algo::Lz4,
            Algo::Lznt1,
            Algo::Xpress4k,
            Algo::Xpress8k,
            Algo::Xpress16k,
            Algo::Lzx,
        ] {
            assert_eq!(algo.decmpfs_type(), None, "{algo:?} is not decmpfs");
        }
    }
}

#[test]
fn from_str_parses_bare_names_and_rejects_level_forms() {
    use std::str::FromStr;
    assert_eq!(Algo::from_str("lz4"), Ok(Algo::Lz4));
    assert_eq!(Algo::from_str("lzfse"), Ok(Algo::Lzfse));
    assert!(
        Algo::from_str("lz4:7").is_err(),
        "levels belong to parse_algo"
    );
    assert!(matches!(
        Algo::from_str("nope"),
        Err(AlgoError::Unknown(ref n)) if n == "nope"
    ));
}
