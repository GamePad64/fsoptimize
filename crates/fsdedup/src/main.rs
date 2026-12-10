use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};

use fs_core::fs::os::PlatformBackend;
use fs_core::walk::{self, WalkParams};
use fsdedup::config::{parse_size, Config};
use fsdedup::pipeline::{self, Modes, Stores};
use fsdedup::report::{format_bytes, Progress, Stats};
use fsdedup::setup::{self, StoresBundle};

#[derive(Parser)]
#[command(
    name = "fsdedup",
    version,
    about = "Block-level deduplicator for reflink filesystems"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Scan paths and share identical blocks between files
    Scan(ScanArgs),
}

#[derive(Args)]
struct ScanArgs {
    /// Directories or files to scan (ignored by --dedupe-only, which takes
    /// its inventory from the hashfile)
    paths: Vec<PathBuf>,

    /// Path to the SQLite hashfile; without it a temporary database is
    /// created and deleted at exit
    #[arg(long)]
    hashfile: Option<PathBuf>,

    /// Walk and hash only; nothing is deduplicated
    #[arg(long)]
    scan_only: bool,

    /// Deduplicate from an existing hashfile without a walk
    #[arg(long)]
    dedupe_only: bool,

    /// Report what would be deduplicated without changing anything
    #[arg(long)]
    dry_run: bool,

    /// Hashing workers (default: number of CPUs)
    #[arg(short = 'j', long)]
    jobs: Option<usize>,

    /// Dedup workers (default: number of CPUs)
    #[arg(long)]
    dedup_jobs: Option<usize>,

    /// Hashing block size, e.g. 4K
    #[arg(long, default_value = "4K")]
    block_size: String,

    /// Index one block in N; must be a power of two
    #[arg(long, default_value_t = 32)]
    anchor_rate: u32,

    /// Ignore matches shorter than this, e.g. 64K
    #[arg(long, default_value = "64K")]
    min_match: String,

    /// Skip paths matching this glob (repeatable)
    #[arg(long = "exclude")]
    excludes: Vec<String>,

    /// Do not cross filesystem boundaries
    #[arg(long)]
    one_file_system: bool,

    /// Exit non-zero if anything was skipped
    #[arg(long)]
    strict: bool,

    /// Increase log verbosity (repeatable)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Disable the progress bar
    #[arg(long)]
    no_progress: bool,
}

/// Мост между `indicatif` и конвейером: конвейер знает только трейт
/// `Progress`, поэтому зависимость на прогресс-бар не выходит за main.
struct Bar(ProgressBar);

impl Progress for Bar {
    fn inc(&self, bytes: u64) {
        self.0.inc(bytes);
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let Cmd::Scan(args) = cli.cmd;
    match scan(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("fsdedup: {e:#}");
            ExitCode::from(1)
        }
    }
}

/// Worker-count default shared by `--jobs` and `--dedup-jobs`.
fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

fn init_tracing(verbose: u8) {
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(format!("fsdedup={level}")));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn scan(args: ScanArgs) -> anyhow::Result<ExitCode> {
    init_tracing(args.verbose);

    let block_size = parse_size(&args.block_size).map_err(anyhow::Error::msg)?;

    let cfg = Config {
        roots: args.paths.clone(),
        dry_run: args.dry_run,
        jobs: args.jobs.unwrap_or_else(default_jobs),
        dedup_jobs: args.dedup_jobs.unwrap_or_else(default_jobs),
        block_size: u32::try_from(block_size)
            .context("--block-size is too large to fit in 32 bits")?,
        anchor_rate: args.anchor_rate,
        min_match: parse_size(&args.min_match).map_err(anyhow::Error::msg)?,
        excludes: args.excludes.clone(),
        one_file_system: args.one_file_system,
        strict: args.strict,
        hashfile: args.hashfile.clone(),
        scan_only: args.scan_only,
        dedupe_only: args.dedupe_only,
    };

    // The hashfile and everything the conveyor needs: database, roots,
    // validation, fingerprint, epoch, pending window, writer, index,
    // capabilities. The bundle must live to the end of `scan` — dropping
    // it deletes a temporary hashfile under the run (a future
    // `drop(bundle)` here would silently unlink a one-shot temp DB).
    let bundle = setup::from_args(args.hashfile.as_deref(), &cfg)?;
    let StoresBundle {
        db,
        writer,
        index,
        caps_cache,
        epoch,
        roots,
        ..
    } = bundle;

    // Прерывание безопасно в любой момент: файловая система консистентна
    // после каждого вызова ядра, поэтому достаточно взвести флаг — конвейер
    // доделывает текущий кусок работы и печатает отчёт. Но если что-то всё
    // же зависло (например, сам ioctl не возвращается), у пользователя
    // должен быть выход помимо SIGKILL: второй такой же сигнал обязан
    // завершить процесс немедленно.
    //
    // `register_conditional_shutdown` регистрируется РАНЬШЕ `flag::register`
    // на тот же сигнал: обработчики одного сигнала выполняются в порядке
    // регистрации, поэтому на первом сигнале проверка условия видит ещё не
    // взведённый флаг (процесс не завершается) — и только после неё
    // `flag::register` взводит его. Начиная со второго сигнала проверка
    // видит уже `true` и завершает процесс. Порядок регистрации здесь —
    // часть контракта `register_conditional_shutdown`, а не случайность.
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

    let wp = WalkParams {
        excludes: walk::build_globset(&cfg.excludes)?,
        one_file_system: cfg.one_file_system,
        min_size: cfg.min_match,
    };
    // Streaming: the conveyor consumes the walk as it discovers files, no
    // intermediate vector. `run` gets `&mut stream` (an Iterator), so the
    // stream — and its walk statistics — stay alive here for the report.
    // (Dedupe-only ignores the stream inside `run`: its inventory comes
    // from the database. Its roots are the bundle's, read back from the
    // hashfile.)
    let mut stream = walk::WalkStream::new(&roots, &wp);

    let stats = Stats::new();
    let backend = PlatformBackend;
    let modes = Modes {
        scan_only: cfg.scan_only,
        dedupe_only: cfg.dedupe_only,
    };
    let stores = Stores {
        db: &db,
        writer: &writer,
        epoch,
    };

    if args.no_progress {
        pipeline::run(
            &backend,
            &stores,
            &cfg,
            &modes,
            caps_cache,
            &mut stream,
            &index,
            &stats,
            &stop,
            &(),
        )?;
    } else {
        // The walk is streaming, so the total byte count is unknown up
        // front — a byte counter on a spinner instead of a progress bar
        // (spec §3).
        let bar = ProgressBar::new_spinner();
        bar.set_style(
            ProgressStyle::with_template("{spinner:.green} {bytes} ({bytes_per_sec})")
                .expect("static template is valid"),
        );
        let p = Bar(bar);
        pipeline::run(
            &backend,
            &stores,
            &cfg,
            &modes,
            caps_cache,
            &mut stream,
            &index,
            &stats,
            &stop,
            &p,
        )?;
        p.0.finish_and_clear();
    }

    let wstats = stream.stats().clone();

    print!("{}", stats.render(cfg.dry_run));
    if wstats.errors > 0 {
        println!("walk errors: {}", wstats.errors);
    }
    println!(
        "index: {} anchors over {}",
        stats.anchors.load(Relaxed),
        format_bytes(stats.bytes_scanned.load(Relaxed))
    );

    if stop.load(Relaxed) {
        eprintln!("fsdedup: interrupted; the filesystem is in a consistent state");
        return Ok(ExitCode::from(130));
    }
    if cfg.strict && (stats.had_skips() || wstats.errors > 0) {
        return Ok(ExitCode::from(2));
    }
    Ok(ExitCode::SUCCESS)
}
