//! fscompress: recompress existing files with filesystem-native compression.
//!
//! Sibling of fsdedup, sharing the `fs-core` workspace crate. No database,
//! no stat cache — the filesystem is the index (spec section 2.5).
//!
//! The routes are per-platform mechanisms: the btrfs defrag and the
//! copy-swap rewrite are Linux (`btrfs`, `rewrite`); on Windows the NTFS
//! route speaks `FSCTL_SET_COMPRESSION` (`windows`). Off both, the
//! orchestrator reports every file as an `unsupported-fs` skip — loudly,
//! never as a silent success. macOS is wave 2.

pub mod algo;
pub mod backend;
#[cfg(target_os = "linux")]
pub mod btrfs;
pub mod config;
pub mod decide;
#[cfg(target_os = "linux")]
pub mod ffi;
#[cfg(any(target_os = "macos", test))]
pub mod macos_backend;
#[cfg(target_os = "macos")]
pub mod macos_compress;
// The shim's imports resolve into `core::fs::os::macos`, which only
// compiles on macOS — even under `test` on Linux the module must stay
// gated out (the route's Linux tests reach its policy surface via
// `macos_backend` only).
#[cfg(target_os = "linux")]
pub mod ntfs_probe;
pub mod rewrite;
pub mod run;
#[cfg(any(target_os = "windows", test))]
pub mod windows;
