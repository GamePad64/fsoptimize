use std::io;
use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};

use fsparse::cache::Cache;
use fsparse::cli::{Args, Config};
use fsparse::probe::PunchSupport;
use fsparse::run::{self, Engine, Progress, Summary};

fn main() -> ExitCode {
    let args = Args::parse();
    let cfg = match Config::from_args(&args) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("fsparse: {e}");
            return ExitCode::from(1);
        }
    };
    init_tracing(cfg.verbose);
    match run(&cfg) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("fsparse: {e:#}");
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
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        // fs_core too: walk errors (unreadable directories, vanished
        // files) log there, and the report's io-error count owes the
        // user their detail.
        tracing_subscriber::EnvFilter::new(format!("fsparse={level},fs_core={level}"))
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn run(cfg: &Config) -> std::io::Result<ExitCode> {
    // Interruption is safe at any point: a punch is one atomic metadata
    // call, so the filesystem stays consistent — the first signal only
    // sets the stop flag (files in flight finish, nothing new starts, the
    // report prints, exit 130). A second signal must still end the process
    // immediately: no hang is acceptable when the user has asked twice.
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register_conditional_shutdown(
        signal_hook::consts::SIGINT,
        130,
        Arc::clone(&stop),
    )?;
    signal_hook::flag::register_conditional_shutdown(
        signal_hook::consts::SIGTERM,
        130,
        Arc::clone(&stop),
    )?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&stop))?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&stop))?;

    // The cache of a dry run is consult-read-only: warm files count as
    // "already processed, nothing to punch", but nothing is written — no
    // epoch bump, no freshen, no record, no purge (the pipeline and the
    // engine gate those on dry_run). Opening a cache writes — Db::open
    // sets WAL and the schema guard rebuilds the table on a mismatch —
    // so a dry run consults only hashfiles already verifiably at
    // fsparse's schema (the probe is read-only and covers the
    // missing-file case) and runs cacheless otherwise.
    let cache = match &cfg.hashfile {
        Some(p) if cfg.dry_run && !Cache::dry_run_usable(p) => None,
        Some(p) => Some(Cache::open(p).map_err(io::Error::other)?),
        None => None,
    };
    // One epoch per run: stamped into every record; the purge at the end
    // of a completed run forgets what this run did not refresh. A dry run
    // never bumps it.
    let epoch = match (&cache, cfg.dry_run) {
        (Some(c), false) => Some(c.next_epoch().map_err(io::Error::other)?),
        _ => None,
    };
    // The hashfile itself — and its SQLite sidecars — are never walked,
    // even when they live inside the walked tree: their freelist/tail
    // zero pages are punch bait, and a punch racing the database's writer
    // would destroy pages. Excluded by FileId — paths are alias-unsafe.
    // Resolved after the cache open, which is what creates the file on a
    // first run.
    let hashfile_ids = cfg
        .hashfile
        .as_deref()
        .map(fsparse::run::hashfile_ids)
        .unwrap_or_default();
    let punch_support = PunchSupport::new();

    // Progress (spec §4): a byte counter on a spinner — the walk streams,
    // so no total is known up front (fsdedup's convention). Off under
    // --no-progress and for dry runs, which change nothing and must not
    // look busy.
    let bar = (!cfg.no_progress && !cfg.dry_run).then(|| {
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template("{spinner:.green} {bytes} ({bytes_per_sec})")
                .expect("static template is valid"),
        );
        Bar(bar)
    });
    let idle = ();
    let progress: &dyn Progress = match &bar {
        Some(b) => b,
        None => &idle,
    };

    let engine = Engine {
        paths: &cfg.paths,
        excludes: &cfg.excludes,
        one_file_system: cfg.one_file_system,
        min_hole_size: cfg.min_hole_size,
        dry_run: cfg.dry_run,
        cache: cache.as_ref(),
        epoch,
        punch_support: &punch_support,
        hashfile_ids,
        progress,
        jobs: cfg.jobs,
        stop: Arc::clone(&stop),
    };
    let result = run::run(&engine);
    if let Some(b) = &bar {
        b.0.finish_and_clear();
    }
    let summary = result?;

    print!("{}", render_report(&summary, cfg.dry_run));
    let _ = std::io::stdout().flush();

    if summary.interrupted {
        eprintln!("fsparse: interrupted; the filesystem is in a consistent state");
        return Ok(ExitCode::from(exit_code(
            true,
            cfg.strict,
            summary.skipped() > 0,
        )));
    }
    Ok(ExitCode::from(exit_code(
        false,
        cfg.strict,
        summary.skipped() > 0,
    )))
}

/// Bridge between `indicatif` and the engine: the engine knows only the
/// `Progress` trait, so the dependency on the bar does not leave `main`
/// (fsdedup's convention).
struct Bar(ProgressBar);

impl Progress for Bar {
    fn inc(&self, bytes: u64) {
        self.0.inc(bytes);
    }
}

/// Exit codes (spec §3): 0 ok, 130 interrupted, 2 skips under `--strict`.
/// Usage errors are clap's own surface and also exit 2, with a usage
/// message on stderr — the same coexistence as fsdedup and fscompress;
/// the message is what tells them apart.
fn exit_code(interrupted: bool, strict: bool, had_skips: bool) -> u8 {
    if interrupted {
        return 130;
    }
    if strict && had_skips {
        return 2;
    }
    0
}

/// The spec §5 report. A dry run speaks in woulds: it punched nothing, and
/// the counts say what the next real run would do about the zeros found.
fn render_report(summary: &Summary, dry_run: bool) -> String {
    let mut out = String::new();
    if dry_run {
        out.push_str(&format!("would punch: {}\n", summary.holes));
        out.push_str(&format!(
            "would release: {}\n",
            format_bytes(summary.bytes_released)
        ));
    } else {
        out.push_str(&format!("holes punched: {}\n", summary.holes));
        out.push_str(&format!(
            "space released: {}\n",
            format_bytes(summary.bytes_released)
        ));
    }
    out.push_str(&format!(
        "files: processed {}, skipped {}",
        summary.processed,
        summary.skipped()
    ));
    if summary.skipped() > 0 {
        out.push_str(&format!(
            " (skips by reason: unsupported-fs {}, io-error {})",
            summary.skipped_unsupported, summary.skipped_io_error
        ));
    }
    out.push('\n');
    out
}

/// Binary units with one decimal, like `du` speaks them (spec §5: `41.3 GiB`).
fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KIB {
        return format!("{bytes} B");
    }
    if b < KIB * KIB {
        return format!("{:.1} KiB", b / KIB);
    }
    if b < KIB * KIB * KIB {
        return format!("{:.1} MiB", b / (KIB * KIB));
    }
    if b < KIB * KIB * KIB * KIB {
        return format!("{:.1} GiB", b / (KIB * KIB * KIB));
    }
    format!("{:.1} TiB", b / (KIB * KIB * KIB * KIB))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_spec() {
        assert_eq!(exit_code(false, false, false), 0);
        assert_eq!(
            exit_code(false, false, true),
            0,
            "skips matter only under --strict"
        );
        assert_eq!(exit_code(false, true, false), 0);
        assert_eq!(exit_code(false, true, true), 2);
        assert_eq!(exit_code(true, false, false), 130);
        assert_eq!(
            exit_code(true, true, true),
            130,
            "an interrupt wins over strict"
        );
    }

    #[test]
    fn byte_formatting_is_binary_with_one_decimal() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(41 * 1024 * 1024 * 1024 / 10 + 3), "4.1 GiB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024 * 1024), "5.0 TiB");
    }

    fn summary_with_skips() -> Summary {
        Summary {
            processed: 2,
            holes: 3,
            bytes_released: 384 * 1024,
            bytes_read: 0,
            skipped_unsupported: 1,
            skipped_io_error: 0,
            interrupted: false,
        }
    }

    #[test]
    fn the_report_speaks_the_spec_shapes() {
        let s = summary_with_skips();

        let wet = render_report(&s, false);
        assert!(wet.contains("holes punched: 3"), "{wet}");
        assert!(wet.contains("space released: 384.0 KiB"), "{wet}");
        assert!(wet.contains("files: processed 2, skipped 1"), "{wet}");
        assert!(
            wet.contains("skips by reason: unsupported-fs 1, io-error 0"),
            "{wet}"
        );
        assert!(!wet.contains("would"), "{wet}");

        // A dry run speaks in woulds (spec §5), like fsdedup's "would
        // dedup:" — it punched nothing.
        let dry = render_report(&s, true);
        assert!(dry.contains("would punch: 3"), "{dry}");
        assert!(dry.contains("would release: 384.0 KiB"), "{dry}");
        assert!(!dry.contains("holes punched"), "{dry}");
        assert!(dry.contains("files: processed 2, skipped 1"), "{dry}");
    }

    #[test]
    fn a_clean_report_omits_the_skip_breakdown() {
        let s = Summary {
            processed: 1,
            holes: 0,
            bytes_released: 0,
            bytes_read: 0,
            skipped_unsupported: 0,
            skipped_io_error: 0,
            interrupted: false,
        };
        let wet = render_report(&s, false);
        assert!(wet.contains("files: processed 1, skipped 0"), "{wet}");
        assert!(!wet.contains("skips by reason"), "{wet}");
    }
}
