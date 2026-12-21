//! The shared per-file contracts the compress tool's routes implement and
//! every FS model's backend speaks (Tasks 3-9): the algorithm/parameter
//! table ([`algo`]), the per-file request/result vocabulary
//! ([`backend`]), the pure extent decision ([`decide`]) and the
//! tmp-swap rewrite protocol ([`rewrite`]). Physically in core because
//! the dependency arrow is single: tools -> core — the models live here,
//! so the contracts they implement travel with them (spec §3).
//!
//! These were the old flat `compress/{algo,backend,decide,rewrite}.rs`;
//! `compress/` keeps only its genuine tool logic (config resolution,
//! the orchestrator's run/report, the macOS route executor).

pub mod algo;
pub mod backend;
pub mod config;
pub mod decide;
pub mod rewrite;
