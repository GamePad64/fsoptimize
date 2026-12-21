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
//! `core::fs::model` — the arrow is one-way, tools → core; core never
//! imports this tree. What remains genuinely model-side: the decision
//! SITES (the per-file plan/rewrite mechanics live in the models and
//! the contract modules). What is still tool-side here: the ROUTING —
//! `kind::detect` called directly per file, a hand-written kind →
//! backend table (`backend_for` with its cfg arms), the per-FS
//! `--algo` rejection table, and the factory consult only for
//! btrfs/ntfs3 route selection. The conversion of that routing to the
//! model factory is deferred follow-up debt, not a claim this layout
//! already makes.
//!
//! Off every routed platform, the orchestrator reports every file as an
//! `unsupported-fs` skip — loudly, never as a silent success.

pub mod macos_backend;
pub mod rewrite;
pub mod run;
