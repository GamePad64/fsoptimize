//! The compress phase's resolved run configuration: parsed algorithm, built
//! glob set, defaulted worker count. Everything checkable without touching
//! the filesystem is settled here, so a bad invocation dies before the walk
//! starts. Built by the composed tool's engine (engine.rs); the algorithm
//! names parse through [`crate::compress::algo::parse_algo`].
// crate-level API surface: items here serve other platform routes,
// alternate frontends, or tests that the single fsoptimize binary does not
// construct in its own build. Kept pub deliberately (family convention: the
// module tree is the public contract).
#![allow(dead_code)]

use globset::GlobSet;

use crate::compress::algo::Algo;

/// Resolved run configuration for the compress phase.
#[derive(Debug, Clone)]
pub struct Config {
    pub paths: Vec<std::path::PathBuf>,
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

#[cfg(test)]
mod tests {
    use crate::core::walk::build_globset;

    #[test]
    fn excludes_become_a_globset() {
        let excludes = build_globset(&["*.o".to_string()]).unwrap();
        assert!(excludes.is_match("cache/foo.o"));
        assert!(!excludes.is_match("cache/foo.c"));
    }

    #[test]
    fn bad_glob_is_an_error() {
        assert!(build_globset(&["[".to_string()]).is_err());
    }
}
