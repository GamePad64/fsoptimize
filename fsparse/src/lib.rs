//! fsparse: punches holes into zero runs of existing files.
//!
//! A library plus a thin binary, like the rest of the family: the pieces
//! stay unit-testable, and `main` only wires the walk → punch pipeline
//! together.

pub mod cli;
pub mod probe;
pub mod punch;
pub mod zeros;
