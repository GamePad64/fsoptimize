//! fscompress: recompress existing files with filesystem-native compression.
//!
//! Sibling of fsdedup, sharing the `fs-core` workspace crate. No database,
//! no stat cache — the filesystem is the index (spec section 2.5).
//!
//! This is the TOOL layer (spec §2): configuration resolution, the
//! orchestrator ([`run`] — walk, route, report), the macOS route
//! executor ([`macos_backend`], which implements the core contract's
//! `Backend` trait) and the tmp-swap rewrite protocol ([`rewrite`],
//! whose temporaries are also swept by the Linux and macOS routes).
//! The per-FS models and the contracts they speak live in
//! `core::fs::model`; this tree consumes them only through the trait
//! seam and the `detect()` factory — the arrow is tools → core, and
//! core never imports this tree.
//!
//! Off every routed platform, the orchestrator reports every file as an
//! `unsupported-fs` skip — loudly, never as a silent success.

pub mod macos_backend;
pub mod rewrite;
pub mod run;
