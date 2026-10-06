//! The `fscompress` binary: parsing, signal wiring, exit codes. The
//! orchestration itself lives in the library (`fscompress::run`), so the
//! composed tool can drive the same pass without a subprocess.

use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::Parser;

use fscompress::run;

fn main() -> ExitCode {
    let args = fscompress::cli::Args::parse();
    init_tracing(args.verbose);
    let cfg = match args.to_config() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("fscompress: {e}");
            return ExitCode::from(1);
        }
    };

    // Interruption is safe at every file boundary: the filesystem is
    // consistent after each backend call, so setting the flag is enough —
    // the pool finishes the current file and the report prints. But if
    // something hangs (an ioctl that never returns), the user needs an exit
    // besides SIGKILL: the second identical signal must kill immediately.
    // `register_conditional_shutdown` is registered BEFORE `flag::register`
    // on the same signal: handlers run in registration order, so on the
    // first signal the condition check sees a not-yet-set flag (the process
    // stays alive) and only then does `flag::register` set it; from the
    // second signal on the check sees `true` and exits. The order here is
    // part of that contract, not a coincidence (same wiring as fsdedup).
    let stop = Arc::new(AtomicBool::new(false));
    if let Err(e) = register_signals(&stop) {
        eprintln!("fscompress: {e:#}");
        return ExitCode::from(1);
    }

    match run::run_with_progress(&cfg, args.no_progress, &stop) {
        Ok(result) => {
            print!(
                "{}",
                run::render(&result.stats, &cfg, result.walk_errors, result.swept)
            );
            if result.stopped {
                eprintln!("fscompress: interrupted; the filesystem is in a consistent state");
            }
            ExitCode::from(run::exit_code(&cfg, &result))
        }
        Err(e) => {
            eprintln!("fscompress: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn register_signals(stop: &Arc<AtomicBool>) -> anyhow::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    signal_hook::flag::register_conditional_shutdown(SIGINT, 130, Arc::clone(stop))?;
    signal_hook::flag::register_conditional_shutdown(SIGTERM, 130, Arc::clone(stop))?;
    signal_hook::flag::register(SIGINT, Arc::clone(stop))?;
    signal_hook::flag::register(SIGTERM, Arc::clone(stop))?;
    Ok(())
}

fn init_tracing(verbose: u8) {
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(format!("fscompress={level}")));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}
