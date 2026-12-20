pub mod config;
pub mod macos;
pub mod index;
pub mod match_sql;
pub mod pipeline;
pub mod report;
pub mod setup;
pub mod stage;
pub mod types;
pub mod walk_filter;

/// Re-exported so `fsdedup::fs::...` paths keep resolving for the test suite;
/// library code names `fs_core::fs` directly.
pub use fs_core::fs;
