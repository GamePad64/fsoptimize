//! The shared per-file contracts the compress tool's routes implement and
//! every FS model's backend speaks (Tasks 3-9): the algorithm/parameter
//! table with the per-platform `--algo` rejection reasons ([`algo`]), the
//! per-file request/result vocabulary ([`backend`]), the pure extent
//! decision ([`decide`]) and the config ([`config`]). Physically in core
//! because the dependency arrow is single: tools -> core — the models
//! live here, so the contracts they implement travel with them (spec §3).
//!
//! Note on the tmp-swap rewrite protocol: it is tool-side mechanics and
//! physically lives in `compress::rewrite` (fix round 1 of Task 9). The
//! f2fs and ntfs3 model backends call its helper functions (temp paths,
//! metadata copy, the swap itself) — core calling into the tool tree for
//! a mechanical helper is the one wrinkle of this layout; the contracts
//! the models IMPLEMENT (the `Backend` vocabulary) all stay here.

pub mod algo;
pub mod backend;
pub mod config;
pub mod decide;
