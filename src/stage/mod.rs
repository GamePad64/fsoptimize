pub mod dedup;
pub mod hash;
pub mod matcher;

/// Re-exported so `fsdedup::stage::walk::...` paths keep resolving for the
/// test suite; library code names `fs_core::walk` directly.
pub use fs_core::walk;
