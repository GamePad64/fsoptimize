//! fsparse: punches holes into zero runs of existing files.
//!
//! A library plus a thin binary, like the rest of the family: the pieces
//! stay unit-testable, and `main` only parses the command line, wires the
//! pieces together, and maps the outcome to an exit code.

pub mod cache;
pub mod config;
pub mod materialize;
pub mod probe;
pub mod process;
pub mod punch;
pub mod run;
pub mod zeros;
