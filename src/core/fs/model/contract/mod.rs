//! The shared per-file contracts the compress tool's routes implement and
//! every FS model's backend speaks (Tasks 3-9): the algorithm/parameter
//! table with the per-platform `--algo` rejection reasons ([`algo`]), the
//! per-file request/result vocabulary ([`backend`]), the pure extent
//! decision ([`decide`]) and the config ([`config`]). Physically in core
//! because the dependency arrow is single: tools -> core — the models
//! live here, so the contracts they implement travel with them (spec §3).
//!
//! The tmp-swap rewrite protocol is an OS primitive:
//! `core::fs::os::linux::swap` (generic Linux VFS plumbing beside
//! `swap_ffi`, fix round 2 of Task 9). The f2fs and ntfs3 model backends
//! call its helpers directly; the tool layer (`compress::rewrite`)
//! adds the temp-prefix sweep on top.

pub mod algo;
pub mod backend;
pub mod config;
pub mod decide;
