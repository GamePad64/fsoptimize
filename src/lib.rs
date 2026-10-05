pub mod config;
pub mod index;
pub mod pipeline;
pub mod report;
pub mod stage;
pub mod types;

/// Re-exported so `fsdedup::fs::...` paths keep resolving for the test suite;
/// library code names `fs_core::fs` directly.
pub use fs_core::fs;
