//! fsoptimize: composes the fsparse, fscompress, and fsdedup libraries so
//! one invocation takes a tree to its optimal state — holes punched, files
//! compressed, extents maximally shared — in the fixed order
//! sparse -> compress -> dedup (spec §2.2).
//!
//! Like the rest of the family, a thin binary over the libraries: `main`
//! parses the command line, validates the configuration, wires the
//! progress and the stop flag, prints the plan and the reports, and maps
//! the outcome to an exit code. The phases run in the engine.

mod cli;
mod engine;
mod plan;

use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};

use cli::{Args, Config};
use engine::PhaseCtx;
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
    let _ = std::io::stdout().flush();

    // Interruption is safe at any point: every phase's writes are atomic
    // at their boundaries (fsparse's punch is one metadata call, fscompress
    // swaps a fully written temporary in, fsdedup dedupes whole extents),
    // so the filesystem stays consistent — the first signal only sets the
    // stop flag (work in flight finishes, nothing new starts, the reports
    // print, exit 130). A second signal must still end the process
    // immediately: no hang is acceptable when the user has asked twice.
    // `register_conditional_shutdown` goes BEFORE `flag::register` on the
    // same signal, and the order is part of the contract (fsdedup's
    // convention, explained there).
    let stop = Arc::new(AtomicBool::new(false));
    if let Err(e) = register_signals(&stop) {
        eprintln!("fsoptimize: {e:#}");
        return ExitCode::from(1);
    }

    // Each phase shows its own native spinner (they run one after
    // another, so they never fight for the line), honoring --no-progress;
    // a dry run is quiet: it changes nothing and must not look busy.
    let bar = (!cfg.no_progress && !cfg.dry_run).then(|| {
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template("{spinner:.green} {bytes} ({bytes_per_sec})")
                .expect("static template is valid"),
        );
        Bar(bar)
    });
    let (sparse_progress, dedup_progress): (
        &dyn fsparse::run::Progress,
        &dyn fsdedup::report::Progress,
    ) = match &bar {
        Some(b) => (b, b),
        None => (&(), &()),
    };
    let ctx = PhaseCtx {
        cfg: &cfg,
        stop: Arc::clone(&stop),
        sparse_progress,
        dedup_progress,
    };

    let result = engine::run_phases(&plan, &ctx);
    if let Some(b) = &bar {
        b.0.finish_and_clear();
    }
    match result {
        Ok(reports) => {
            print!("{}", render_reports(&cfg, &reports));
            let _ = std::io::stdout().flush();
            if reports.interrupted {
                eprintln!("fsoptimize: interrupted; the filesystem is in a consistent state");
            }
            ExitCode::from(engine::exit_code(&cfg, &reports))
        }
        Err(e) => {
            eprintln!("fsoptimize: {e:#}");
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

/// Bridge between `indicatif` and the two phases' `Progress` traits: the
/// libraries know only their own trait, so the dependency on the bar does
/// not leave `main` (the family convention).
struct Bar(ProgressBar);

impl fsparse::run::Progress for Bar {
    fn inc(&self, bytes: u64) {
        self.0.inc(bytes);
    }
}

impl fsdedup::report::Progress for Bar {
    fn inc(&self, bytes: u64) {
        self.0.inc(bytes);
    }
}

/// The per-phase reports, each phase speaking its own tool's shapes (spec
/// §3). A dry run's sparse counts speak in woulds.
fn render_reports(cfg: &Config, reports: &engine::PhaseReports) -> String {
    let mut out = String::new();
    if let Some(s) = &reports.sparse {
        let (punch, release) = if cfg.dry_run {
            ("would punch", "would release")
        } else {
            ("holes punched", "space released")
        };
        out.push_str(&format!(
            "{punch}: {}\n{release}: {}\n",
            s.holes,
            fsdedup::report::format_bytes(s.bytes_released)
        ));
        out.push_str(&format!(
            "sparse files: processed {}, skipped {}",
            s.processed,
            s.skipped()
        ));
        if s.skipped() > 0 {
            out.push_str(&format!(
                " (unsupported-fs {}, io-error {})",
                s.skipped_unsupported, s.skipped_io_error
            ));
        }
        out.push('\n');
    }
    if let Some(c) = &reports.compress {
        let compress_cfg = engine::compress_config(cfg).expect("the mapping that ran the phase");
        out.push_str(&fscompress::run::render(
            &c.stats,
            &compress_cfg,
            c.walk_errors,
            c.swept,
        ));
    }
    if let Some(d) = &reports.dedup {
        out.push_str(&d.render(cfg.dry_run));
    }
    out
}

fn init_tracing(verbose: u8) {
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        // The phases' libraries too: their warnings (walk errors, skips)
        // are the run's detail.
        tracing_subscriber::EnvFilter::new(format!(
            "fsoptimize={level},fs_core={level},fsparse={level},fscompress={level},fsdedup={level}"
        ))
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sparse_section_speaks_woulds_only_when_dry() {
        let summary = fsparse::run::Summary {
            processed: 2,
            holes: 3,
            bytes_released: 384 * 1024,
            bytes_read: 0,
            skipped_unsupported: 1,
            skipped_io_error: 0,
            interrupted: false,
        };
        let mut cfg = Config::from_args(&Args::parse_from([
            "fsoptimize",
            "--phases",
            "sparse",
            "/data",
        ]))
        .unwrap();

        let reports = engine::PhaseReports {
            sparse: Some(summary),
            ..Default::default()
        };

        cfg.dry_run = true;
        let dry = render_reports(&cfg, &reports);
        assert!(dry.contains("would punch: 3"), "{dry}");
        assert!(dry.contains("would release: 384.0 KiB"), "{dry}");
        assert!(dry.contains("sparse files: processed 2, skipped 1"), "{dry}");
        assert!(!dry.contains("holes punched"), "{dry}");

        cfg.dry_run = false;
        let wet = render_reports(&cfg, &reports);
        assert!(wet.contains("holes punched: 3"), "{wet}");
        assert!(wet.contains("space released: 384.0 KiB"), "{wet}");
        assert!(wet.contains("(unsupported-fs 1, io-error 0)"), "{wet}");
    }

    #[test]
    fn an_empty_report_renders_nothing() {
        let cfg = Config::from_args(&Args::parse_from(["fsoptimize", "/data"])).unwrap();
        assert_eq!(render_reports(&cfg, &engine::PhaseReports::default()), "");
    }
}
