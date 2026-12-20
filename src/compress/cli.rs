// crate-level API surface: items here serve other platform routes,
// alternate frontends, or tests that the single fsoptimize binary does not
// construct in its own build. Kept pub deliberately (family convention: the
// module tree is the public contract).
#![allow(dead_code)]
use std::path::PathBuf;

use clap::Parser;
use globset::GlobSet;

use crate::core::walk::build_globset;

/// Command line of `fscompress`: walk the given paths and make each file's
/// stored representation use the filesystem's compression.
#[derive(Parser)]
#[command(
    name = "fscompress",
    version,
    about = "Recompress existing files with filesystem-native compression"
)]
pub struct Args {
    /// Directories or files to recompress
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,

    /// Report what would be recompressed without changing anything (the
    /// only exception: fscompress's own leftover .fscompress-tmp-*
    /// temporaries are removed)
    #[arg(long)]
    pub dry_run: bool,

    /// Algorithm and optional level, e.g. zstd:15, zstd:-1, zlib:9, lzo
    /// (btrfs only; rejected on filesystems without a per-file knob)
    #[arg(long)]
    pub algo: Option<String>,

    /// Do not touch files with shared extents (report them instead)
    #[arg(long)]
    pub skip_shared: bool,

    /// Skip files smaller than this, in bytes
    #[arg(long, default_value_t = 0)]
    pub min_size: u64,

    /// Skip paths matching this glob (repeatable)
    #[arg(long = "exclude", value_name = "GLOB")]
    pub excludes: Vec<String>,

    /// Do not cross mount points
    #[arg(long)]
    pub one_file_system: bool,

    /// Worker threads (default: number of CPUs)
    #[arg(short = 'j', long)]
    pub jobs: Option<usize>,

    /// Exit 2 if anything was skipped
    #[arg(long)]
    pub strict: bool,

    /// After compressing on f2fs, release the held clusters' space
    /// (F2FS_IOC_RELEASE_COMPRESS_BLOCKS) so the saving shows in `du`.
    /// f2fs-only; the file is write-locked until
    /// F2FS_IOC_RESERVE_COMPRESS_BLOCKS reverts the release.
    #[arg(long)]
    pub release_blocks: bool,

    /// Increase log verbosity (repeatable)
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Disable the progress bar
    #[arg(long)]
    pub no_progress: bool,
}

/// Compression algorithm named by `--algo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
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

impl Algo {
    /// The `--algo` spelling, for report keys and messages.
    pub fn name(self) -> &'static str {
        match self {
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

/// Parses the `name[:level]` shape the btrfs mount option uses. The level is
/// validated per algorithm: zstd -15..=15 (negatives trade ratio for speed),
/// zlib 1..=9, lz4 3..=16 (the f2fs mount-option range), lzo takes no level
/// at all.
pub fn parse_algo(s: &str) -> Result<(Algo, Option<i8>), AlgoError> {
    let (name, level) = match s.split_once(':') {
        Some((n, l)) => (n, Some(l)),
        None => (s, None),
    };
    let (algo, range) = match name {
        "zstd" => (Algo::Zstd, Some((-15, 15))),
        "zlib" => (Algo::Zlib, Some((1, 9))),
        "lzo" => (Algo::Lzo, None),
        "lz4" => (Algo::Lz4, Some((3, 16))),
        "lznt1" => (Algo::Lznt1, None),
        "xpress4k" => (Algo::Xpress4k, None),
        "xpress8k" => (Algo::Xpress8k, None),
        "xpress16k" => (Algo::Xpress16k, None),
        "lzx" => (Algo::Lzx, None),
        "lzfse" => (Algo::Lzfse, None),
        _ => return Err(AlgoError::Unknown(name.to_owned())),
    };
    match (level, range) {
        (None, _) => Ok((algo, None)),
        (Some(_), None) => Err(AlgoError::LevelNotAllowed {
            algo: name.to_owned(),
        }),
        (Some(l), Some((lo, hi))) => match l.parse::<i8>() {
            Ok(v) if (lo..=hi).contains(&v) => Ok((algo, Some(v))),
            Ok(v) => Err(AlgoError::LevelOutOfRange {
                algo: name.to_owned(),
                level: v,
                lo,
                hi,
            }),
            Err(_) => Err(AlgoError::BadLevel {
                algo: name.to_owned(),
                level: l.to_owned(),
            }),
        },
    }
}

/// Resolved run configuration: parsed algorithm, built glob set, defaulted
/// worker count. Everything checkable without touching the filesystem is
/// settled here, so a bad invocation dies before the walk starts.
#[derive(Debug, Clone)]
pub struct Config {
    pub paths: Vec<PathBuf>,
    pub dry_run: bool,
    /// Algorithm and level from `--algo`; `None` means "whatever the
    /// filesystem is currently configured with".
    pub algo: Option<(Algo, Option<i8>)>,
    pub skip_shared: bool,
    pub min_size: u64,
    pub excludes: GlobSet,
    pub one_file_system: bool,
    pub jobs: usize,
    pub strict: bool,
    /// `--release-blocks`: f2fs-only release of the held clusters after a
    /// compress (spec §5a). Enforced at routing: set on any other
    /// filesystem, the file skips with `release-blocks-unsupported`.
    pub release_blocks: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(transparent)]
    Algo(#[from] AlgoError),
    #[error("invalid --exclude pattern: {0}")]
    Exclude(#[from] globset::Error),
}

impl Args {
    pub fn to_config(&self) -> Result<Config, ConfigError> {
        let algo = match &self.algo {
            Some(s) => Some(parse_algo(s)?),
            None => None,
        };
        Ok(Config {
            paths: self.paths.clone(),
            dry_run: self.dry_run,
            algo,
            skip_shared: self.skip_shared,
            min_size: self.min_size,
            excludes: build_globset(&self.excludes)?,
            one_file_system: self.one_file_system,
            jobs: self.jobs.unwrap_or_else(default_jobs),
            strict: self.strict,
            release_blocks: self.release_blocks,
        })
    }
}

/// Worker-count default, shared with fsdedup: the CPU count, or 4 when the
/// platform does not tell.
fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Args {
        Args {
            paths: vec![PathBuf::from("/tmp")],
            dry_run: false,
            algo: None,
            skip_shared: false,
            min_size: 0,
            excludes: vec![],
            one_file_system: false,
            jobs: None,
            strict: false,
            release_blocks: false,
            verbose: 0,
            no_progress: false,
        }
    }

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

    // --- Args -> Config ---

    #[test]
    fn config_defaults() {
        let cfg = args().to_config().unwrap();
        assert_eq!(cfg.paths, vec![PathBuf::from("/tmp")]);
        assert_eq!(cfg.algo, None);
        assert!(!cfg.dry_run);
        assert!(!cfg.skip_shared);
        assert_eq!(cfg.min_size, 0);
        assert!(cfg.excludes.is_empty());
        assert!(!cfg.one_file_system);
        assert!(!cfg.strict);
        assert!(!cfg.release_blocks);
    }

    #[test]
    fn jobs_default_is_positive_and_override_wins() {
        assert!(args().to_config().unwrap().jobs > 0);
        let mut a = args();
        a.jobs = Some(3);
        assert_eq!(a.to_config().unwrap().jobs, 3);
    }

    #[test]
    fn algo_flows_into_config() {
        let mut a = args();
        a.algo = Some("zstd:15".into());
        assert_eq!(a.to_config().unwrap().algo, Some((Algo::Zstd, Some(15))));

        let mut a = args();
        a.algo = Some("zlib:10".into());
        assert!(matches!(a.to_config(), Err(ConfigError::Algo(_))));
    }

    #[test]
    fn excludes_become_a_globset() {
        let mut a = args();
        a.excludes = vec!["*.o".into()];
        let cfg = a.to_config().unwrap();
        assert!(cfg.excludes.is_match("cache/foo.o"));
        assert!(!cfg.excludes.is_match("cache/foo.c"));
    }

    #[test]
    fn bad_glob_is_a_config_error() {
        let mut a = args();
        a.excludes = vec!["[".into()];
        assert!(matches!(a.to_config(), Err(ConfigError::Exclude(_))));
    }

    #[test]
    fn clap_requires_at_least_one_path() {
        assert!(Args::try_parse_from(["fscompress"]).is_err());
        assert!(Args::try_parse_from(["fscompress", "/data"]).is_ok());
    }
}
