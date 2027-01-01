//! Command-line surface: argument parsing and the validated run
//! configuration.

use std::path::PathBuf;

use clap::Parser;

use crate::core::fs::model::contract::algo::{Algo, AlgoError, parse_algo};

use crate::plan::Phase;

/// The `fsoptimize` command line (spec §4). The per-phase flags are
/// passthroughs: they are validated here as far as possible without
/// touching the filesystem, and their filesystem-dependent checks belong
/// to the phases' own libraries.
#[derive(Parser, Debug)]
#[command(
    name = "fsoptimize",
    version,
    about = "Compose fsparse, fscompress, and fsdedup: holes, compression, and sharing in one ordered pass"
)]
pub struct Args {
    /// Directories or files to optimize
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,

    /// Plan and report; change nothing
    #[arg(long)]
    pub dry_run: bool,

    /// Punch holes into zero runs (the sparse phase)
    #[arg(short = 's', long)]
    pub sparse: bool,

    /// Recompress with filesystem-native compression (the compress phase)
    #[arg(short = 'c', long)]
    pub compress: bool,

    /// Share identical blocks via reflinks (the dedup phase)
    #[arg(short = 'd', long)]
    pub dedup: bool,

    /// Shared hashfile: the sparse phase's unchanged-file cache and the
    /// dedup phase's anchors (absent: no warm behavior, honest one-shot)
    #[arg(long, value_name = "FILE")]
    pub hashfile: Option<PathBuf>,

    /// Sparse phase: smallest zero run to punch, e.g. 4K
    /// (default: the filesystem block size, resolved per file)
    #[arg(long, value_name = "SZ")]
    pub min_hole_size: Option<String>,

    /// Compress phase: algorithm and optional level, e.g. zstd:15
    /// (btrfs only; absent: whatever the filesystem is configured with)
    #[arg(long, value_name = "ALGO[:LEVEL]")]
    pub algo: Option<String>,

    /// Compress phase: leave files with shared extents alone (report them)
    #[arg(long)]
    pub skip_shared: bool,

    /// Compress phase: after compressing on f2fs, release the held
    /// clusters' space (F2FS_IOC_RELEASE_COMPRESS_BLOCKS) so the saving
    /// shows in `du`. f2fs-only — files on any other filesystem skip with
    /// `release-blocks-unsupported` — and each released file is
    /// write-locked until F2FS_IOC_RESERVE_COMPRESS_BLOCKS reverts the
    /// release.
    #[arg(long)]
    pub release_blocks: bool,

    /// Sparse phase's inverse: materialize punched holes back into real
    /// allocated space (un-sparse). Linux: one `fallocate(mode=0)` per
    /// file; Windows/macOS: a plain rewrite. Incompatible with the punch
    /// parameters and with the spend-side phases (`--compress`,
    /// `--dedup`) — this is the recover direction, it runs alone.
    /// Beware: materializing a file whose holes are large allocates the
    /// disk space they represent — check `--dry-run` first.
    #[arg(long)]
    pub materialize: bool,

    /// Dedup phase: ignore matches shorter than this, e.g. 64K
    #[arg(long, value_name = "SZ", default_value = "64K")]
    pub min_match: String,

    /// Dedup phase: hashing block size, e.g. 4K
    #[arg(long, value_name = "SZ", default_value = "4K")]
    pub block_size: String,

    /// Dedup phase: index one block in N; must be a power of two
    #[arg(long, value_name = "N", default_value_t = 32)]
    pub anchor_rate: u32,

    /// Skip paths matching this glob (repeatable)
    #[arg(long = "exclude", value_name = "GLOB")]
    pub excludes: Vec<String>,

    /// Do not cross mount points
    #[arg(long)]
    pub one_file_system: bool,

    /// Worker threads (default: number of CPUs)
    #[arg(short = 'j', long, value_name = "N")]
    pub jobs: Option<usize>,

    /// Exit 2 if anything was skipped
    #[arg(long)]
    pub strict: bool,

    /// Increase log verbosity (repeatable)
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Disable the progress bar
    #[arg(long)]
    pub no_progress: bool,
}

/// Validated run configuration. Later stages (plan, engine) read this
/// rather than `Args`, so the parsing rules and invariants live in one
/// place: everything checkable without touching the filesystem is settled
/// here, and a bad invocation dies before any phase starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub paths: Vec<PathBuf>,
    pub dry_run: bool,
    /// Selected phases, in canonical run order.
    pub phases: Vec<Phase>,
    /// Shared hashfile; `None` means one-shot: no warm behavior in any
    /// phase (no sparse cache, no dedup anchors).
    pub hashfile: Option<PathBuf>,
    /// Smallest zero run worth punching, already parsed. `None` means the
    /// default: the block size of the filesystem each file lives on. That
    /// default cannot be resolved at parse time — it belongs to where the
    /// filesystem is known (fsparse's convention).
    pub min_hole_size: Option<u64>,
    /// Algorithm and level for the compress phase; `None` means "whatever
    /// the filesystem is currently configured with".
    pub algo: Option<(Algo, Option<i8>)>,
    pub skip_shared: bool,
    /// Compress phase: release f2fs's held clusters after compressing
    /// (see the flag's doc above for the write-lock caveat).
    pub release_blocks: bool,
    /// Sparse phase's inverse: un-sparse, materialize the holes.
    pub materialize: bool,
    pub min_match: u64,
    pub block_size: u32,
    pub anchor_rate: u32,
    pub excludes: Vec<String>,
    pub one_file_system: bool,
    /// Worker threads (`-j/--jobs`).
    pub jobs: usize,
    pub strict: bool,
    pub verbose: u8,
    pub no_progress: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// No phase was selected: `-s/-c/-d` are all absent.
    #[error("nothing to do: pick at least one phase (-s/--sparse, -c/--compress, -d/--dedup)")]
    NoPhases,
    #[error(transparent)]
    Algo(#[from] AlgoError),
    #[error("--min-hole-size: {0}")]
    MinHoleSize(String),
    #[error("--min-match: {0}")]
    MinMatch(String),
    #[error("--block-size: {0}")]
    BlockSize(String),
    #[error("--block-size is too large to fit in 32 bits")]
    BlockSizeTooLarge,
    #[error("--anchor-rate must be a power of two, got {0}")]
    AnchorRateNotPowerOfTwo(u32),
    #[error("--block-size must be a power of two, got {0}")]
    BlockSizeNotPowerOfTwo(u32),
    #[error("--min-match ({min_match}) must be at least --block-size ({block_size})")]
    MinMatchTooSmall { min_match: u64, block_size: u32 },
    /// `--release-blocks` releases f2fs's held clusters after compressing;
    /// `--algo none` uncompresses. The pair is contradictory.
    #[error(
        "--release-blocks and --algo none are contradictory: one releases compressed clusters, the other uncompresses"
    )]
    ReleaseBlocksConflictsWithNone,
    /// `--materialize` is the recover direction; it runs alone — the
    /// punch parameters and the spend-side phases do not compose with it.
    #[error("--materialize runs alone: it conflicts with --min-hole-size, --compress and --dedup")]
    MaterializeConflicts,
}

impl Config {
    /// Converts and validates the parsed command line.
    pub fn from_args(args: &Args) -> Result<Self, ConfigError> {
        // One size parser for every passthrough (they are the same shape
        // in fsparse and fsdedup; fsparse's is quoted here).
        let min_hole_size = match &args.min_hole_size {
            Some(s) => {
                Some(crate::sparse::config::parse_size(s).map_err(ConfigError::MinHoleSize)?)
            }
            None => None,
        };
        let algo = match &args.algo {
            // Delegated to fscompress: one parser, one set of level rules,
            // so `fsoptimize --algo` can never disagree with `fscompress
            // --algo`.
            Some(s) => Some(parse_algo(s)?),
            None => None,
        };
        let min_match =
            crate::sparse::config::parse_size(&args.min_match).map_err(ConfigError::MinMatch)?;
        let block_size =
            crate::sparse::config::parse_size(&args.block_size).map_err(ConfigError::BlockSize)?;
        let block_size = u32::try_from(block_size).map_err(|_| ConfigError::BlockSizeTooLarge)?;
        let cfg = Config {
            paths: args.paths.clone(),
            dry_run: args.dry_run,
            phases: {
                // The flags are the selection; the canonical order is not
                // configurable (plan.rs sorts by declaration order).
                let mut picked = Vec::new();
                if args.sparse {
                    picked.push(Phase::Sparse);
                }
                if args.compress {
                    picked.push(Phase::Compress);
                }
                if args.dedup {
                    picked.push(Phase::Dedup);
                }
                picked
            },
            hashfile: args.hashfile.clone(),
            min_hole_size,
            algo,
            skip_shared: args.skip_shared,
            release_blocks: args.release_blocks,
            materialize: args.materialize,
            min_match,
            block_size,
            anchor_rate: args.anchor_rate,
            excludes: args.excludes.clone(),
            one_file_system: args.one_file_system,
            jobs: args.jobs.unwrap_or_else(default_jobs),
            strict: args.strict,
            verbose: args.verbose,
            no_progress: args.no_progress,
        };
        if args.sparse || args.compress || args.dedup {
            cfg.validate()?;
        } else {
            return Err(ConfigError::NoPhases);
        }
        Ok(cfg)
    }

    /// Checks that need no filesystem access. What depends on the
    /// filesystem (the dedup block size against the filesystem's block
    /// size, the compress algorithm against the filesystem kind) is
    /// validated by the phases' own libraries, where it is known.
    pub fn validate(&self) -> Result<(), ConfigError> {
        // The dedup phase's parameters (fsdedup's own rules, checked here
        // so a bad invocation dies before the sparse phase touches
        // anything).
        if !self.anchor_rate.is_power_of_two() {
            return Err(ConfigError::AnchorRateNotPowerOfTwo(self.anchor_rate));
        }
        if !self.block_size.is_power_of_two() {
            return Err(ConfigError::BlockSizeNotPowerOfTwo(self.block_size));
        }
        if self.min_match < self.block_size as u64 {
            return Err(ConfigError::MinMatchTooSmall {
                min_match: self.min_match,
                block_size: self.block_size,
            });
        }
        if self.release_blocks && self.algo == Some((Algo::None, None)) {
            return Err(ConfigError::ReleaseBlocksConflictsWithNone);
        }
        if self.materialize
            && (self.min_hole_size.is_some()
                || self.phases.contains(&Phase::Compress)
                || self.phases.contains(&Phase::Dedup))
        {
            return Err(ConfigError::MaterializeConflicts);
        }
        Ok(())
    }
}

/// Worker-count default for `-j/--jobs`: the CPU count, falling back to 4
/// when the platform cannot tell (the family convention).
fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a command line into a validated config, flattening both the
    /// clap and the config error into a message.
    fn cli(args: &[&str]) -> Result<Config, String> {
        let full: Vec<&str> = std::iter::once("fsoptimize")
            .chain(args.iter().copied())
            .collect();
        match Args::try_parse_from(&full) {
            Ok(a) => Config::from_args(&a).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn parse(args: &[&str]) -> Config {
        // The tests below care about the other flags, not the phase
        // selection: one phase is included so the NoPhases gate passes —
        // unless the test itself picks phases.
        let has_phase = args
            .iter()
            .any(|a| ["-s", "-c", "-d", "--sparse", "--compress", "--dedup"].contains(a));
        let full: Vec<&str> = std::iter::once("fsoptimize")
            .chain(if has_phase { vec![] } else { vec!["-s"] })
            .chain(args.iter().copied())
            .collect();
        match Args::try_parse_from(&full) {
            Ok(a) => Config::from_args(&a).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
        .expect("arguments must parse into a config")
    }

    const ALL: [Phase; 3] = [Phase::Sparse, Phase::Compress, Phase::Dedup];

    #[test]
    fn one_path_is_enough_and_defaults_are_valid() {
        let cfg = parse(&["/data"]);
        assert_eq!(cfg.paths, vec![PathBuf::from("/data")]);
        assert_eq!(
            cfg.phases,
            vec![Phase::Sparse],
            "the test harness adds -s; a bare invocation is rejected by NoPhases"
        );
        assert!(!cfg.dry_run);
        assert_eq!(cfg.hashfile, None);
        assert_eq!(
            cfg.min_hole_size, None,
            "the block-size default is resolved per file, later"
        );
        assert_eq!(
            cfg.algo, None,
            "absent --algo means the filesystem's current configuration"
        );
        assert!(!cfg.skip_shared);
        assert_eq!(cfg.min_match, 64 * 1024);
        assert_eq!(cfg.block_size, 4096);
        assert_eq!(cfg.anchor_rate, 32);
        assert!(cfg.excludes.is_empty());
        assert!(!cfg.one_file_system);
        assert!(cfg.jobs > 0);
        assert!(!cfg.strict);
        assert_eq!(cfg.verbose, 0);
        assert!(!cfg.no_progress);
    }

    #[test]
    fn paths_are_required() {
        assert!(Args::try_parse_from(["fsoptimize"]).is_err());
        assert!(Args::try_parse_from(["fsoptimize", "/data"]).is_ok());
    }

    #[test]
    fn every_flag_reaches_the_config() {
        let cfg = parse(&[
            "--dry-run",
            "-d",
            "-s",
            "--hashfile",
            "/var/optimize.db",
            "--min-hole-size",
            "64K",
            "--algo",
            "zstd:15",
            "--skip-shared",
            "--min-match",
            "128K",
            "--block-size",
            "8K",
            "--anchor-rate",
            "16",
            "--exclude",
            "*.tmp",
            "--exclude",
            "lost+found",
            "--one-file-system",
            "-j",
            "3",
            "--strict",
            "-vv",
            "--no-progress",
            "/data",
            "/data2",
        ]);
        assert!(cfg.dry_run);
        assert_eq!(
            cfg.phases,
            vec![Phase::Sparse, Phase::Dedup],
            "flag order is irrelevant; canonical order enforced"
        );
        assert_eq!(cfg.hashfile, Some(PathBuf::from("/var/optimize.db")));
        assert_eq!(cfg.min_hole_size, Some(64 * 1024));
        assert_eq!(cfg.algo, Some((Algo::Zstd, Some(15))));
        assert!(cfg.skip_shared);
        assert_eq!(cfg.min_match, 128 * 1024);
        assert_eq!(cfg.block_size, 8 * 1024);
        assert_eq!(cfg.anchor_rate, 16);
        assert_eq!(cfg.excludes, vec!["*.tmp", "lost+found"]);
        assert!(cfg.one_file_system);
        assert_eq!(cfg.jobs, 3);
        assert!(cfg.strict);
        assert_eq!(cfg.verbose, 2);
        assert!(cfg.no_progress);
        assert_eq!(
            cfg.paths,
            vec![PathBuf::from("/data"), PathBuf::from("/data2")]
        );
    }

    #[test]
    fn phase_flags_pick_the_selection() {
        // Any subset runs; the canonical order comes from the enum.
        assert_eq!(
            parse(&["-d", "-s", "/data"]).phases,
            vec![Phase::Sparse, Phase::Dedup]
        );
        assert_eq!(
            parse(&["--compress", "/data"]).phases,
            vec![Phase::Compress]
        );
        assert_eq!(
            parse(&["--sparse", "--compress", "--dedup", "/data"]).phases,
            ALL
        );
        // Rejected: an empty selection is nothing to do.
        assert!(cli(&["/data"]).is_err());
        // All three flags at once are accepted, long or short.
        assert_eq!(parse(&["-s", "-c", "-d", "/data"]).phases, ALL);
    }

    #[test]
    fn algo_parsing_delegates_to_fscompress() {
        assert_eq!(
            parse(&["--algo", "none", "/data"]).algo,
            Some((Algo::None, None)),
            "--algo none is the decompress request, accepted like any algorithm"
        );
        assert!(
            cli(&["--algo", "none:5", "/data"]).is_err(),
            "none takes no level"
        );
        assert_eq!(
            parse(&["--algo", "zstd:-1", "/data"]).algo,
            Some((Algo::Zstd, Some(-1)))
        );
        assert_eq!(
            parse(&["--algo", "lzo", "/data"]).algo,
            Some((Algo::Lzo, None))
        );
        assert!(
            cli(&["--algo", "zlib:10", "/data"]).is_err(),
            "out-of-range level"
        );
        assert!(
            cli(&["--algo", "lzo:3", "/data"]).is_err(),
            "lzo takes no level"
        );
        assert!(
            cli(&["--algo", "garbage", "/data"]).is_err(),
            "unknown algorithm"
        );
    }

    #[test]
    fn release_blocks_passes_through_to_the_compress_phase() {
        // Default off; the flag flips the passthrough. Whether the volume
        // can honor it is the compress phase's business (fscompress skips
        // `release-blocks-unsupported` off f2fs).
        assert!(!parse(&["--compress", "/data"]).release_blocks);
        assert!(parse(&["--compress", "--release-blocks", "/data"]).release_blocks);
    }

    #[test]
    fn release_blocks_conflicts_with_algo_none() {
        // --release-blocks releases f2fs's HELD clusters after compressing;
        // --algo none uncompresses. Together they are contradictory.
        assert!(
            cli(&["--compress", "--algo", "none", "--release-blocks", "/data"]).is_err(),
            "--algo none and --release-blocks must be a parse-time conflict"
        );
        // Without --algo none the pair stays legal.
        assert!(
            cli(&[
                "--compress",
                "--algo",
                "zstd:15",
                "--release-blocks",
                "/data"
            ])
            .is_ok()
        );
    }

    #[test]
    fn materialize_conflicts_are_parse_time_errors() {
        // The punch parameters make no sense for un-sparse...
        assert!(
            cli(&[
                "--sparse",
                "--materialize",
                "--min-hole-size",
                "4K",
                "/data"
            ])
            .is_err(),
            "--materialize with --min-hole-size must be a parse-time conflict"
        );
        // ...and the other phases are spend-side; undo is recover-side.
        assert!(
            cli(&["--sparse", "--materialize", "--compress", "/data"]).is_err(),
            "--materialize with --compress must be a parse-time conflict"
        );
        assert!(
            cli(&["--sparse", "--materialize", "--dedup", "/data"]).is_err(),
            "--materialize with --dedup must be a parse-time conflict"
        );
        // Alone with the sparse phase it parses.
        let cfg = parse(&["--sparse", "--materialize", "/data"]);
        assert!(cfg.materialize);
    }

    #[test]
    fn dedup_parameters_are_validated_before_any_phase_runs() {
        assert!(cli(&["--anchor-rate", "31", "/data"]).is_err());
        assert!(
            cli(&["--block-size", "3K", "/data"]).is_err(),
            "not a power of two"
        );
        assert!(
            cli(&["--min-match", "1K", "/data"]).is_err(),
            "below the block size"
        );
        assert!(
            cli(&["--block-size", "999999999G", "/data"]).is_err(),
            "does not fit in 32 bits"
        );
        let cfg = parse(&["--min-match", "64K", "--block-size", "64K", "/data"]);
        assert_eq!(cfg.min_match, cfg.block_size as u64, "equal is allowed");
    }

    #[test]
    fn min_hole_size_parses_or_is_rejected() {
        assert_eq!(
            parse(&["--min-hole-size", "4K", "/data"]).min_hole_size,
            Some(4096)
        );
        assert!(cli(&["--min-hole-size", "4X", "/data"]).is_err());
    }

    #[test]
    fn help_names_every_flag_of_the_contract() {
        // The self-review made mechanical: every flag the task brief lists
        // must appear in --help, honestly named.
        let help = Args::try_parse_from(["fsoptimize", "--help"])
            .expect_err("--help exits the parser")
            .to_string();
        for flag in [
            "--dry-run",
            "-s, --sparse",
            "-c, --compress",
            "-d, --dedup",
            "--hashfile",
            "--min-hole-size",
            "--algo",
            "--skip-shared",
            "--min-match",
            "--block-size",
            "--anchor-rate",
            "--exclude",
            "--one-file-system",
            "-j, --jobs",
            "--strict",
            "-v, --verbose",
            "--no-progress",
        ] {
            assert!(help.contains(flag), "help must mention {flag}:\n{help}");
        }
        assert!(
            help.contains("<PATHS>..."),
            "paths are positional and required:\n{help}"
        );
    }
}
