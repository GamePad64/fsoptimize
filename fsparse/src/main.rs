use std::process::ExitCode;

use clap::Parser;

mod cli;

use cli::{Args, Config};

fn main() -> ExitCode {
    let args = Args::parse();
    let cfg = match Config::from_args(&args) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("fsparse: {e}");
            return ExitCode::from(1);
        }
    };
    run(&cfg)
}

/// Placeholder until the walk + punch pipeline lands (plan Task 5): print
/// the validated configuration so the skeleton is checkable by hand.
fn run(cfg: &Config) -> ExitCode {
    println!("fsparse: nothing to do yet, parsed {cfg:?}");
    ExitCode::SUCCESS
}
