//! Re-export shim: the compress orchestrator lives in
//! `core::fs::model::run` (Task 9 — the models implement its `Backend`
//! trait, so the module travels with them to keep the arrow tools →
//! core). The composed binary's `crate::compress::run::*` paths keep
//! working unchanged.

pub use crate::core::fs::model::run::*;
