//! fscompress: recompress existing files with filesystem-native compression.
//!
//! Sibling of fsdedup, sharing the `fs-core` workspace crate. No database,
//! no stat cache — the filesystem is the index (spec section 2.5).

pub mod backend;
pub mod btrfs;
pub mod cli;
pub mod decide;
pub mod ffi;
pub mod fskind;
pub mod rewrite;
pub mod run;
