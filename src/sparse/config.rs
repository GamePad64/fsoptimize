//! The sparse phase's validated run configuration. Later stages (probe,
//! cache, pipeline) read this rather than the command line, so the parsing
//! rules and invariants live in one place. Built by the composed tool's
//! engine (engine.rs); sizes parse through [`crate::core::parse_size`].
// crate-level API surface: items here serve other platform routes,
// alternate frontends, or tests that the single fsoptimize binary does not
// construct in its own build. Kept pub deliberately (family convention: the
// module tree is the public contract).
#![allow(dead_code)]

use std::path::PathBuf;

/// Validated run configuration for the sparse phase.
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

/// Parses a size like `4096`, `4K`, `64K`, `1M`, `1G`.
/// Suffixes are binary (1K == 1024); case does not matter.
///
/// The shared implementation lives in fs-core, so every tool's size flags
/// speak the same language.
pub fn parse_size(s: &str) -> Result<u64, String> {
    crate::core::parse_size(s)
}

#[cfg(test)]
mod tests {
    use super::*;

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
