//! Command-line surface: argument parsing and the validated run
//! configuration.

use std::path::PathBuf;

use clap::Parser;

/// The `fsparse` command line (spec §4).
#[derive(Parser)]
#[command(
    name = "fsparse",
    version,
    about = "Punch holes into zero runs of existing files"
)]
pub struct Args {
    /// Directories or files to process
    pub paths: Vec<PathBuf>,

    /// Report what would be punched; change nothing
    #[arg(long)]
    pub dry_run: bool,

    /// Smallest zero run to punch, e.g. 4K
    /// (default: the filesystem block size, resolved per file)
    #[arg(long, value_name = "SZ")]
    pub min_hole_size: Option<String>,

    /// Shared hashfile for the unchanged-file cache
    /// (absent: one-shot, always re-read)
    #[arg(long, value_name = "FILE")]
    pub hashfile: Option<PathBuf>,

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

/// Validated run configuration. Later stages (probe, cache, pipeline) read
/// this rather than `Args`, so the parsing rules and invariants live in one
/// place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub paths: Vec<PathBuf>,
    pub dry_run: bool,
    /// Smallest zero run worth punching, already parsed. `None` means the
    /// default: the block size of the filesystem each file lives on. That
    /// default cannot be resolved at parse time — it belongs to where the
    /// filesystem is known, so it stays `None` until then.
    pub min_hole_size: Option<u64>,
    /// Persistent hashfile backing the unchanged-file cache; `None` means
    /// one-shot: every file is re-read.
    pub hashfile: Option<PathBuf>,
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
    #[error("no paths given")]
    NoPaths,
    #[error("--min-hole-size: {0}")]
    MinHoleSize(String),
}

impl Config {
    /// Converts and validates the parsed command line.
    pub fn from_args(args: &Args) -> Result<Self, ConfigError> {
        let cfg = Config {
            paths: args.paths.clone(),
            dry_run: args.dry_run,
            min_hole_size: match &args.min_hole_size {
                Some(s) => Some(parse_size(s).map_err(ConfigError::MinHoleSize)?),
                None => None,
            },
            hashfile: args.hashfile.clone(),
            excludes: args.excludes.clone(),
            one_file_system: args.one_file_system,
            jobs: args.jobs.unwrap_or_else(default_jobs),
            strict: args.strict,
            verbose: args.verbose,
            no_progress: args.no_progress,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Checks that need no filesystem access. Everything file-dependent
    /// (such as the block-size default for `min_hole_size`) is resolved
    /// later, where the filesystem is known.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.paths.is_empty() {
            return Err(ConfigError::NoPaths);
        }
        Ok(())
    }
}

/// Worker-count default for `-j/--jobs`: the CPU count, falling back to 4
/// when the platform cannot tell (fsdedup's convention).
fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// Parses a size like `4096`, `4K`, `64K`, `1M`, `1G`.
/// Suffixes are binary (1K == 1024); case does not matter.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let last = t.chars().last().ok_or_else(|| "empty size".to_string())?;
    let (digits, mult) = match last.to_ascii_uppercase() {
        'K' => (&t[..t.len() - 1], 1024u64),
        'M' => (&t[..t.len() - 1], 1024 * 1024),
        'G' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    digits
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("invalid size {s:?}: {e}"))?
        .checked_mul(mult)
        .ok_or_else(|| format!("size {s:?} overflows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(paths: &[&str]) -> Args {
        Args {
            paths: paths.iter().map(PathBuf::from).collect(),
            dry_run: false,
            min_hole_size: None,
            hashfile: None,
            excludes: Vec::new(),
            one_file_system: false,
            jobs: None,
            strict: false,
            verbose: 0,
            no_progress: false,
        }
    }

    #[test]
    fn defaults_are_valid() {
        let cfg = Config::from_args(&args(&["/tmp"])).expect("defaults must validate");
        assert_eq!(
            cfg.min_hole_size, None,
            "default is resolved per file later"
        );
        assert_eq!(
            cfg.jobs,
            std::thread::available_parallelism().map_or(4, |n| n.get()),
            "jobs default to the CPU count"
        );
    }

    #[test]
    fn paths_are_required() {
        assert_eq!(Config::from_args(&args(&[])), Err(ConfigError::NoPaths));
    }

    #[test]
    fn flags_carry_into_config() {
        let mut a = args(&["/data", "/data2/file.bin"]);
        a.dry_run = true;
        a.min_hole_size = Some("64K".to_string());
        a.hashfile = Some(PathBuf::from("/var/fsparse.db"));
        a.excludes = vec!["*.tmp".to_string(), "lost+found".to_string()];
        a.one_file_system = true;
        a.jobs = Some(3);
        a.strict = true;
        a.verbose = 2;
        a.no_progress = true;

        let cfg = Config::from_args(&a).expect("must validate");
        assert_eq!(
            cfg.paths,
            vec![PathBuf::from("/data"), PathBuf::from("/data2/file.bin")]
        );
        assert!(cfg.dry_run);
        assert_eq!(cfg.min_hole_size, Some(64 * 1024));
        assert_eq!(cfg.hashfile, Some(PathBuf::from("/var/fsparse.db")));
        assert_eq!(cfg.excludes, vec!["*.tmp", "lost+found"]);
        assert!(cfg.one_file_system);
        assert_eq!(cfg.jobs, 3);
        assert!(cfg.strict);
        assert_eq!(cfg.verbose, 2);
        assert!(cfg.no_progress);
    }

    #[test]
    fn min_hole_size_parses_suffixes() {
        let mut a = args(&["/tmp"]);
        a.min_hole_size = Some("4K".to_string());
        assert_eq!(Config::from_args(&a).unwrap().min_hole_size, Some(4096));
        a.min_hole_size = Some("1M".to_string());
        assert_eq!(
            Config::from_args(&a).unwrap().min_hole_size,
            Some(1024 * 1024)
        );
    }

    #[test]
    fn garbage_min_hole_size_is_rejected() {
        let mut a = args(&["/tmp"]);
        a.min_hole_size = Some("4X".to_string());
        assert!(matches!(
            Config::from_args(&a),
            Err(ConfigError::MinHoleSize(_))
        ));
    }

    #[test]
    fn plain_numbers_parse_as_bytes() {
        assert_eq!(parse_size("4096"), Ok(4096));
        assert_eq!(parse_size(" 512 "), Ok(512));
    }

    #[test]
    fn suffixes_are_binary_and_case_insensitive() {
        assert_eq!(parse_size("4K"), Ok(4096));
        assert_eq!(parse_size("4k"), Ok(4096));
        assert_eq!(parse_size("64K"), Ok(65536));
        assert_eq!(parse_size("1M"), Ok(1024 * 1024));
        assert_eq!(parse_size("1G"), Ok(1024 * 1024 * 1024));
    }

    #[test]
    fn garbage_sizes_are_rejected() {
        assert!(parse_size("").is_err());
        assert!(parse_size("abc").is_err());
        assert!(parse_size("4X").is_err());
        assert!(parse_size("-1").is_err());
        assert!(parse_size("17179869184G").is_err(), "must not overflow");
    }
}
