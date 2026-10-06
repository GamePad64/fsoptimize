use std::process::ExitCode;

use clap::Parser;

use fscompress::cli::Args;

fn main() -> ExitCode {
    let args = Args::parse();
    init_tracing(args.verbose);
    match args.to_config() {
        // Placeholder for the walk/backend wiring of the next tasks: a valid
        // invocation already gets this far, an invalid one dies here.
        Ok(cfg) => {
            println!("fscompress: {} paths", cfg.paths.len());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("fscompress: {e}");
            ExitCode::from(1)
        }
    }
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
