use std::collections::HashMap;
use std::os::linux::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::{Args, Parser, Subcommand};
use dashmap::DashMap;
use indicatif::{ProgressBar, ProgressStyle};

use fs_core::db::{Db, DbWriter, Write};
use fs_core::fs::linux::LinuxBackend;
use fs_core::fs::probe::probe;
use fs_core::fs::Capabilities;
use fs_core::walk::{self, WalkParams};
use fsdedup::config::{parse_size, Config};
use fsdedup::index::sqlite::SqliteIndex;
use fsdedup::pipeline::{self, CapsCache, Modes, Stores};
use fsdedup::report::{format_bytes, Progress, Stats};
use fsdedup::types::Location;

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
    /// Directories or files to scan
    #[arg(required = true)]
    paths: Vec<PathBuf>,

    /// Report what would be deduplicated without changing anything
    #[arg(long)]
    dry_run: bool,

    /// Worker threads (default: number of CPUs)
    #[arg(short = 'j', long)]
    jobs: Option<usize>,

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
        jobs: args
            .jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get())),
        block_size: u32::try_from(block_size)
            .context("--block-size is too large to fit in 32 bits")?,
        anchor_rate: args.anchor_rate,
        min_match: parse_size(&args.min_match).map_err(anyhow::Error::msg)?,
        excludes: args.excludes.clone(),
        one_file_system: args.one_file_system,
        strict: args.strict,
    };
    cfg.validate()?;

    let caps = probe_all(&cfg.roots)?;
    cfg.validate_against_fs(caps.block_size)?;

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
    let mut stream = walk::WalkStream::new(&cfg.roots, &wp);

    // Until Task 9 wires `--hashfile`, the hashfile is a temp file deleted
    // at exit: every run goes through the real database path already, the
    // file just does not outlive the process.
    let dbfile = tempfile::NamedTempFile::new().context("cannot create a temporary hashfile")?;
    let db = Arc::new(Db::open(dbfile.path()).context("cannot open the hashfile database")?);
    let epoch = db.run_epoch_bump().context("cannot stamp the run epoch")?;

    // The pinned eviction closure (Task 5): as each batch commits, every
    // Anchor hash it contains leaves the pending window — strictly after
    // the commit landed, never before.
    let pending: Arc<DashMap<u64, Location>> = Arc::new(DashMap::new());
    let pending_for_writer = Arc::clone(&pending);
    let writer = DbWriter::spawn(
        Arc::clone(&db),
        Box::new(move |batch: &[Write]| {
            for msg in batch {
                if let Write::Anchor { hash, .. } = msg {
                    pending_for_writer.remove(hash);
                }
            }
        }),
    );
    let index = SqliteIndex::new(Arc::clone(&db), Arc::clone(&writer), pending)
        .context("cannot open the anchor index")?;

    // The roots are probed already: seed their devices so the dedup stage
    // does not re-probe them. Other devices (a file that crossed a
    // filesystem boundary) are probed lazily inside the conveyor.
    let mut seeded = HashMap::new();
    for root in &cfg.roots {
        if let Ok(md) = std::fs::metadata(root) {
            seeded.insert(md.st_dev(), caps);
        }
    }
    let caps_cache = Arc::new(CapsCache::new(seeded));

    let stats = Stats::new();
    let backend = LinuxBackend;
    let modes = Modes {
        scan_only: false,
        dedupe_only: false,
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

/// Каталог, который стоит пробовать возможностями ФС для данного корня.
///
/// `probe` создаёт временный файл через `tempfile_in`, а это требует
/// каталога. Корень-файл (`fsdedup scan a.bin b.bin`) сам каталогом не
/// является, поэтому пробуем его родителя. Голое имя файла без явного
/// каталога (`a.bin`) даёт `parent() == Some("")` — пустой путь, который
/// `tempfile_in` не примет, поэтому такой случай тоже сводим к текущему
/// каталогу.
fn probe_dir(root: &Path) -> PathBuf {
    if root.is_dir() {
        return root.to_path_buf();
    }
    match root.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Пробует каждый корень и требует, чтобы все они лежали на ФС с дедупом
/// и одинаковым размером блока.
fn probe_all(roots: &[PathBuf]) -> anyhow::Result<Capabilities> {
    let mut acc: Option<Capabilities> = None;
    for root in roots {
        // `probe_dir` treats "not a directory" as "must be a file" and falls
        // back to the parent — which also succeeds for a root that does not
        // exist at all, since a missing path isn't a directory either. Reject
        // that case up front, before `probe_dir` gets a chance to paper over
        // it against the parent. `symlink_metadata` rather than `metadata` so
        // a dangling symlink is caught here too, instead of silently
        // resolving to "does not exist" deeper in the walk.
        std::fs::symlink_metadata(root)
            .with_context(|| format!("cannot access {}", root.display()))?;
        let c = probe(&probe_dir(root))
            .with_context(|| format!("capability probe failed for {}", root.display()))?;
        if !c.dedup {
            bail!(
                "{} is on a filesystem that does not support FIDEDUPERANGE",
                root.display()
            );
        }
        match acc {
            None => acc = Some(c),
            Some(prev) if prev.block_size != c.block_size => bail!(
                "paths span filesystems with different block sizes ({} and {}); \
                 run fsdedup separately for each",
                prev.block_size,
                c.block_size
            ),
            _ => {}
        }
    }
    Ok(acc.expect("Config::validate guarantees at least one root"))
}
