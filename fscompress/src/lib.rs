//! fscompress: recompress existing files with filesystem-native compression.
//!
//! Sibling of fsdedup, sharing the `fs-core` workspace crate. No database,
//! no stat cache — the filesystem is the index (spec section 2.5).
//!
//! v1 is Linux-only (os-port spec §1, §8): the btrfs defrag and the
//! copy-swap rewrite are Linux mechanisms. Off Linux the modules below
//! that speak to the kernel are not built at all, and the orchestrator
//! reports every file as an `unsupported-fs` skip — loudly, never as a
//! silent success. The macOS/Windows routes are wave 2.

pub mod backend;
#[cfg(target_os = "linux")]
pub mod btrfs;
pub mod cli;
pub mod decide;
#[cfg(target_os = "linux")]
pub mod ffi;
pub mod fskind;
pub mod rewrite;
pub mod run;
