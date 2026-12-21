//! fscompress: recompress existing files with filesystem-native compression.
//!
//! Sibling of fsdedup, sharing the `fs-core` workspace crate. No database,
//! no stat cache — the filesystem is the index (spec section 2.5).
//!
//! What remains here is the TOOL layer: configuration resolution
//! and the orchestrator entry the composed binary drives
//! ([`run`] — walk, route, report). The per-FS backends and their shared
//! contracts live in `core::fs::model` (spec §3); the orchestrator moved
//! there with them (the arrow must stay tools → core).
//!
//! Off every routed platform, the orchestrator reports every file as an
//! `unsupported-fs` skip — loudly, never as a silent success.

pub mod run;
