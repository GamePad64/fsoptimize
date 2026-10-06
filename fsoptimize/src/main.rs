//! fsoptimize: composes the fsparse, fscompress, and fsdedup libraries so
//! one invocation takes a tree to its optimal state — holes punched, files
//! compressed, extents maximally shared — in the fixed order
//! sparse -> compress -> dedup (spec §2.2).
//!
//! Like the rest of the family, a thin binary over the libraries: `main`
//! parses the command line, validates the configuration, renders the
//! plan, and maps the outcome to an exit code. The phases run in the
//! composition engine, wired in a later task of the implementation plan.

mod cli;
mod plan;

use std::process::ExitCode;

use clap::Parser;

use cli::{Args, Config};
use plan::{render, Plan};

fn main() -> ExitCode {
    let args = Args::parse();
    let cfg = match Config::from_args(&args) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("fsoptimize: {e}");
            return ExitCode::from(1);
        }
    };
    init_tracing(cfg.verbose);

    let plan = Plan {
        phases: cfg.phases.clone(),
        paths: cfg.paths.clone(),
        dry_run: cfg.dry_run,
    };
    print!("{}", render(&plan));
    let _ = std::io::Write::flush(&mut std::io::stdout());

    if !cfg.dry_run {
        // Until the engine lands, a wet invocation must not pretend to
        // have optimized anything: the plan is shown, nothing more.
        eprintln!("fsoptimize: the composition engine is not wired yet; nothing was changed");
    }
    ExitCode::SUCCESS
}

fn init_tracing(verbose: u8) {
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        // fs_core too: walk errors (unreadable directories, vanished
        // files) log there (fsparse's convention).
        tracing_subscriber::EnvFilter::new(format!("fsoptimize={level},fs_core={level}"))
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}
