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

    // Each phase shows its own native spinner, honoring --no-progress.
    // Known TTY wrinkle: this outer bar stays alive through the compress
    // phase, so fscompress's own spinner can garble it on a TTY (finishing
    // the outer bar early, or MultiProgress, is the future fix). A dry run
    // is quiet: it changes nothing and must not look busy.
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
        out.push_str(&d.stats.render(cfg.dry_run));
        // fsdedup's own closing lines: the walk's unreadable entries, and
        // what the index ended up holding (fsdedup's main is the shape).
        if d.walk_errors > 0 {
            out.push_str(&format!("walk errors: {}\n", d.walk_errors));
        }
        out.push_str(&format!(
            "index: {} anchors over {}\n",
            d.stats.anchors.load(std::sync::atomic::Ordering::Relaxed),
            fsdedup::report::format_bytes(
                d.stats
                    .bytes_scanned
                    .load(std::sync::atomic::Ordering::Relaxed)
            )
        ));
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
        assert!(
            dry.contains("sparse files: processed 2, skipped 1"),
            "{dry}"
        );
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

    #[test]
    fn the_dedup_section_carries_the_walk_errors_and_the_index_line() {
        let cfg = Config::from_args(&Args::parse_from(["fsoptimize", "/data"])).unwrap();
        let reports = engine::PhaseReports {
            dedup: Some(engine::DedupReport {
                stats: fsdedup::report::Stats::new(),
                walk_errors: 3,
            }),
            ..Default::default()
        };
        let text = render_reports(&cfg, &reports);
        assert!(text.contains("walk errors: 3\n"), "{text}");
        assert!(text.contains("index: 0 anchors over 0 B\n"), "{text}");
    }
}

/// End-to-end tests on real btrfs tempdirs: the composed engine against
/// the manual composition of the three tools, the ordering contract read
/// back from the data, the dry run's no-write promise, and the stop flag.
/// The environment gates follow the family's convention (fscompress's
/// suite): skip only explicitly, and honor the appliance's own gates.
// The end-to-end suite drives the real Linux phases (FIEMAP, fallocate,
// the btrfs ioctls); on other targets there is nothing live to compose
// yet, so the module is built where the machinery is.
#[cfg(all(test, target_os = "linux"))]
mod e2e {
    use std::fs::File;
    use std::os::linux::fs::MetadataExt as LinuxMetadataExt; // st_blocks
    use std::os::unix::fs::MetadataExt; // mtime_nsec
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use fs_core::fs::os::linux::LinuxBackend;
    use fs_core::fs::{
        FsBackend, FIEMAP_EXTENT_ENCODED, FIEMAP_EXTENT_LAST, FIEMAP_EXTENT_MERGED,
        FIEMAP_EXTENT_SHARED,
    };

    use super::*;
    use crate::plan::Plan;

    fn test_root() -> PathBuf {
        std::env::var_os("FSOPTIMIZE_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn skip_if_not_allowed(test: &str) -> bool {
        if std::env::var_os("FSOPTIMIZE_ALLOW_NO_BTRFS").is_some() {
            eprintln!("skip: {test} (FSOPTIMIZE_ALLOW_NO_BTRFS is set)");
            true
        } else {
            false
        }
    }

    /// Whether this kernel can show compression state differences at all;
    /// the devenv appliance marks every extent encoded at full
    /// allocation. fscompress's convention, reused where an assertion
    /// would depend on it.
    fn compression_classification_skipped() -> bool {
        std::env::var_os("FSCOMPRESS_ALLOW_NO_COMPRESSION").is_some()
    }

    /// The sibling binaries, built by the same cargo run that builds
    /// these tests. Primary resolution: the test binary's own directory's
    /// grandparent — on default layouts that is `target/debug`, exactly
    /// where this build put the bins (freshest possible). With a
    /// redirected build dir (this machine's `build.build-dir`), the final
    /// artifacts are hardlinked into the workspace's `target/debug` while
    /// the test binary runs from the build dir, so the manifest-relative
    /// path is the fallback there.
    fn sibling_bin(name: &str) -> PathBuf {
        let exe = std::env::current_exe().expect("current_exe");
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(dir) = exe.parent().and_then(Path::parent) {
            candidates.push(dir.join(name));
        }
        candidates.push(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../target/debug")
                .join(name),
        );
        let path = candidates
            .into_iter()
            .find(|p| p.exists())
            .unwrap_or_else(|| {
                panic!(
                    "{name} is not built next to the test binary or in the workspace target dir; \
                     the workspace gates build it"
                )
            });
        path
    }

    fn run_bin(bin: &Path, args: &[&str]) {
        let out = Command::new(bin).args(args).output().expect("spawn");
        assert!(
            out.status.success(),
            "{} {:?} failed:\nstdout: {}\nstderr: {}",
            bin.display(),
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // --- fixtures ---

    /// Deterministically pseudo-random (incompressible) bytes.
    fn random_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x243F6A8885A308D3u64;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    /// A compressible pattern: strongly redundant, like source or logs.
    fn compressible_bytes(len: usize) -> Vec<u8> {
        let block = b"the quick brown fox keeps jumping over the lazy dog; ";
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let take = (len - out.len()).min(block.len());
            out.extend_from_slice(&block[..take]);
        }
        out
    }

    const MIB: usize = 1 << 20;

    /// The shared fixture: identical content across fixtures, with pairs
    /// inside each fixture for dedup, a compressible pair for the
    /// compress->dedup ordering, and a zero run for sparse.
    fn write_fixture(dir: &Path) {
        let random = random_bytes(MIB);
        let compressible = compressible_bytes(2 * MIB);
        let mut zero_heavy = compressible_bytes(MIB / 2);
        zero_heavy.resize(MIB, 0); // half a MiB of zeros at the tail
        for (name, data) in [
            ("random-a.bin", &random),
            ("random-b.bin", &random),
            ("compressible-a.bin", &compressible),
            ("compressible-b.bin", &compressible),
            ("zero-heavy.bin", &zero_heavy),
        ] {
            let mut f = File::create(dir.join(name)).unwrap();
            f.write_all(data).unwrap();
            f.sync_all().unwrap();
        }
    }

    // --- engine driving ---

    fn cfg_for(args: &[&str]) -> Config {
        let mut full: Vec<&str> = vec!["fsoptimize"];
        full.extend_from_slice(args);
        Config::from_args(&Args::parse_from(full)).expect("arguments must validate")
    }

    fn run_engine(cfg: &Config, stop: Arc<AtomicBool>) -> engine::PhaseReports {
        let plan = Plan {
            phases: cfg.phases.clone(),
            paths: cfg.paths.clone(),
            dry_run: cfg.dry_run,
        };
        let ctx = PhaseCtx {
            cfg,
            stop,
            sparse_progress: &(),
            dedup_progress: &(),
        };
        engine::run_phases(&plan, &ctx).expect("the composed run must not fail")
    }

    // --- end-state inspection ---

    /// The file's physical end state: allocation and the extent map as
    /// (logical, length, flags), adjacent same-flag extents coalesced —
    /// the layout, not the addresses (those differ between fixtures by
    /// construction). `FIEMAP_EXTENT_LAST` (one extent per ioctl walk,
    /// wherever the kernel stops splitting) and `_MERGED` are reporting
    /// artifacts and masked out: the kernel splits the same layout
    /// differently between two otherwise identical trees, which is the
    /// documented nondeterminism of this comparison.
    fn end_state(path: &Path) -> (u64, Vec<(u64, u64, u32)>) {
        const REPORTING: u32 = FIEMAP_EXTENT_LAST | FIEMAP_EXTENT_MERGED;
        let be = LinuxBackend;
        let h = be.open_ro(path).unwrap();
        let md = std::fs::metadata(path).unwrap();
        let mut out: Vec<(u64, u64, u32)> = Vec::new();
        for e in be.extents(&h).unwrap() {
            let flags = e.flags.0 & !REPORTING;
            match out.last_mut() {
                Some(last) if last.2 == flags && last.0 + last.1 == e.logical => {
                    last.1 += e.len;
                }
                _ => out.push((e.logical, e.len, flags)),
            }
        }
        (LinuxMetadataExt::st_blocks(&md), out)
    }

    /// (name, len, mtime, bytes) for every file, sorted — the full state
    /// a no-write run must preserve.
    fn snapshot(dir: &Path) -> Vec<(String, u64, i64, Vec<u8>)> {
        let mut out: Vec<(String, u64, i64, Vec<u8>)> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_type().unwrap().is_file())
            .map(|e| {
                let p = e.path();
                let md = std::fs::metadata(&p).unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                (name, md.len(), md.mtime_nsec(), std::fs::read(&p).unwrap())
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    // --- (a) equivalence with the manual composition ---

    #[test]
    fn fsoptimize_equals_manual_composition() {
        if skip_if_not_allowed("fsoptimize_equals_manual_composition") {
            return;
        }
        let dir_a = tempfile::tempdir_in(test_root()).unwrap();
        let dir_b = tempfile::tempdir_in(test_root()).unwrap();
        write_fixture(dir_a.path());
        write_fixture(dir_b.path());

        // Fixture A: one fsoptimize invocation, all three phases.
        let cfg = cfg_for(&["--no-progress", dir_a.path().to_str().unwrap()]);
        let reports = run_engine(&cfg, Arc::new(AtomicBool::new(false)));
        assert!(!reports.interrupted);
        assert!(reports.sparse.is_some(), "sparse must run");
        assert!(reports.compress.is_some(), "compress must run");
        assert!(reports.dedup.is_some(), "dedup must run");

        // Fixture B: the three tools by hand, in the documented order —
        // what a user does without fsoptimize.
        let dir_s = dir_b.path().to_str().unwrap();
        run_bin(&sibling_bin("fsparse"), &["--no-progress", dir_s]);
        run_bin(&sibling_bin("fscompress"), &["--no-progress", dir_s]);
        run_bin(&sibling_bin("fsdedup"), &["scan", "--no-progress", dir_s]);

        // Same end state, file by file: block counts, hole/extent maps,
        // content. Physical addresses differ by construction; every
        // environment gate applies to both sides, so the comparison is
        // self-normalizing.
        for name in [
            "random-a.bin",
            "random-b.bin",
            "compressible-a.bin",
            "compressible-b.bin",
            "zero-heavy.bin",
        ] {
            let (blocks_a, ext_a) = end_state(&dir_a.path().join(name));
            let (blocks_b, ext_b) = end_state(&dir_b.path().join(name));
            assert_eq!(blocks_a, blocks_b, "{name}: block counts differ");
            assert_eq!(ext_a, ext_b, "{name}: extent maps differ");
            assert_eq!(
                std::fs::read(dir_a.path().join(name)).unwrap(),
                std::fs::read(dir_b.path().join(name)).unwrap(),
                "{name}: content differs"
            );
        }
    }

    // --- (b) the ordering contract, read back from the data ---

    #[test]
    fn ordering_dedup_last_shares_the_final_layout() {
        if skip_if_not_allowed("ordering_dedup_last_shares_the_final_layout") {
            return;
        }
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        let compressible = compressible_bytes(4 * MIB);
        for name in ["a.bin", "b.bin"] {
            let mut f = File::create(dir.path().join(name)).unwrap();
            f.write_all(&compressible).unwrap();
            f.sync_all().unwrap();
        }

        let cfg = cfg_for(&["--no-progress", dir.path().to_str().unwrap()]);
        let reports = run_engine(&cfg, Arc::new(AtomicBool::new(false)));
        assert!(
            reports.compress.is_some(),
            "the compress phase must run (the ordering pin is self-contained on appliances where it is a no-op)"
        );
        reports.dedup.expect("the dedup phase must run");

        // After the composed run, every data extent of both copies is
        // shared. That is the ordering pin: dedup ran last, on the layout
        // the compress phase left behind — had dedup run first, the
        // compress phase's rewrite would have split the sharing again.
        // (Where compression is a no-op — the appliance — the composed
        // run still has to produce the shared layout; the encoding pin
        // below is the half that carries the compress-phase state.)
        let be = LinuxBackend;
        for name in ["a.bin", "b.bin"] {
            let h = be.open_ro(&dir.path().join(name)).unwrap();
            let exts = be.extents(&h).unwrap();
            assert!(!exts.is_empty(), "{name}: no extents");
            for e in &exts {
                assert!(
                    e.flags.contains(FIEMAP_EXTENT_SHARED),
                    "{name}: extent at {} is not shared (flags {:#x})",
                    e.logical,
                    e.flags.0
                );
            }
            // The shared extents carry the compress phase's state. On
            // kernels that encode nothing (the appliance marks everything
            // encoded at full allocation), this half is skipped,
            // explicitly, by fscompress's convention.
            if !compression_classification_skipped() {
                for e in &exts {
                    assert!(
                        e.flags.contains(FIEMAP_EXTENT_ENCODED),
                        "{name}: shared extent at {} is not the compress phase's output (flags {:#x})",
                        e.logical,
                        e.flags.0
                    );
                }
            }
        }
    }

    // --- (c) the dry run writes nothing, anywhere ---

    #[test]
    fn dry_run_writes_nothing() {
        if skip_if_not_allowed("dry_run_writes_nothing") {
            return;
        }
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        write_fixture(dir.path());
        let before = snapshot(dir.path());

        // The hashfile does not exist yet: a dry run must not create it —
        // no database, no sparse cache, no SQLite sidecars.
        let hashfile = dir.path().join("h.db");
        let cfg = cfg_for(&[
            "--dry-run",
            "--no-progress",
            "--hashfile",
            hashfile.to_str().unwrap(),
            dir.path().to_str().unwrap(),
        ]);
        let reports = run_engine(&cfg, Arc::new(AtomicBool::new(false)));

        assert!(
            reports.sparse.is_some(),
            "the sparse phase runs its no-write mode"
        );
        assert!(reports.compress.is_none(), "the wet phases do not run");
        assert!(reports.dedup.is_none(), "the wet phases do not run");

        assert_eq!(
            snapshot(dir.path()),
            before,
            "a dry run must not touch the fixture"
        );
        assert!(!hashfile.exists(), "a dry run must not create the hashfile");
        for sidecar in ["h.db-wal", "h.db-shm", "h.db-journal"] {
            assert!(
                !dir.path().join(sidecar).exists(),
                "{sidecar} must not exist after a dry run"
            );
        }
    }

    // --- (d) the stop flag ---

    #[test]
    fn a_preset_stop_flag_runs_nothing_and_exits_130() {
        if skip_if_not_allowed("a_preset_stop_flag_runs_nothing_and_exits_130") {
            return;
        }
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        write_fixture(dir.path());
        let before = snapshot(dir.path());

        let cfg = cfg_for(&["--no-progress", dir.path().to_str().unwrap()]);
        let reports = run_engine(&cfg, Arc::new(AtomicBool::new(true)));

        assert!(reports.interrupted);
        assert!(reports.sparse.is_none(), "no phase starts");
        assert!(reports.compress.is_none(), "no phase starts");
        assert!(reports.dedup.is_none(), "no phase starts");
        assert_eq!(engine::exit_code(&cfg, &reports), 130);
        assert_eq!(snapshot(dir.path()), before, "nothing was changed");
    }

    /// A progress sink that puts the stop flag up as soon as the first
    /// file's bytes were counted — a deterministic mid-run stop, through
    /// the real delegation.
    struct StopOnFirstInc {
        stop: Arc<AtomicBool>,
        fired: std::sync::atomic::AtomicBool,
    }

    impl fsparse::run::Progress for StopOnFirstInc {
        fn inc(&self, _bytes: u64) {
            if !self.fired.swap(true, std::sync::atomic::Ordering::Relaxed) {
                self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn a_midrun_stop_prints_the_partial_report_and_exits_130() {
        if skip_if_not_allowed("a_midrun_stop_prints_the_partial_report_and_exits_130") {
            return;
        }
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        let data = random_bytes(256 * 1024);
        for name in ["a.bin", "b.bin", "c.bin", "d.bin"] {
            let mut f = File::create(dir.path().join(name)).unwrap();
            f.write_all(&data).unwrap();
            f.sync_all().unwrap();
        }

        let stop = Arc::new(AtomicBool::new(false));
        let sink = StopOnFirstInc {
            stop: Arc::clone(&stop),
            fired: std::sync::atomic::AtomicBool::new(false),
        };
        let cfg = cfg_for(&["--no-progress", dir.path().to_str().unwrap()]);
        let plan = Plan {
            phases: cfg.phases.clone(),
            paths: cfg.paths.clone(),
            dry_run: cfg.dry_run,
        };
        let ctx = PhaseCtx {
            cfg: &cfg,
            stop: Arc::clone(&stop),
            sparse_progress: &sink,
            dedup_progress: &(),
        };
        let reports = engine::run_phases(&plan, &ctx).expect("the run must not fail");

        // The stop landed inside the sparse phase: its partial counts are
        // real (the first file was counted before the flag came up), the
        // wet phases never started, the exit is 130.
        assert!(reports.interrupted);
        let s = reports
            .sparse
            .as_ref()
            .expect("the sparse phase ran and was stopped mid-run");
        assert!(
            s.processed >= 1,
            "the first file was counted before the stop landed"
        );
        assert!(reports.compress.is_none(), "nothing new starts");
        assert!(reports.dedup.is_none(), "nothing new starts");
        assert_eq!(engine::exit_code(&cfg, &reports), 130);
        // The report half: the partial report prints (main prints it
        // before the interrupted notice, also on 130).
        let text = render_reports(&cfg, &reports);
        assert!(text.contains("sparse files: processed"), "{text}");
        assert!(text.contains("holes punched:"), "{text}");
    }

    // --- routed: dedup walk errors are strict-skips ---

    #[test]
    fn strict_counts_dedup_walk_errors_and_exits_two() {
        if skip_if_not_allowed("strict_counts_dedup_walk_errors_and_exits_two") {
            return;
        }
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        write_fixture(dir.path());
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("secret.bin"), b"x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Restores the mode on every exit path, so the tempdir can be
        // deleted even when an assertion below fails.
        struct Perms(PathBuf);
        impl Drop for Perms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _guard = Perms(locked.clone());
        // For root nothing is unreadable and the pin would be vacuous:
        // say so and skip, explicitly.
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!(
                "skip: the unreadable-dir pin (this user reads through 000 modes; running as root?)"
            );
            return;
        }

        let cfg = cfg_for(&["--no-progress", "--strict", dir.path().to_str().unwrap()]);
        let reports = run_engine(&cfg, Arc::new(AtomicBool::new(false)));
        let d = reports.dedup.as_ref().expect("the dedup phase must run");
        // The locked directory independently triggers compress walk
        // errors and fsparse io-error skips too; the dedup-specific
        // attribution rests on this report field plus the engine's
        // exit-code unit pin.
        assert!(
            d.walk_errors >= 1,
            "the locked directory must count as a dedup walk error"
        );
        assert_eq!(
            engine::exit_code(&cfg, &reports),
            2,
            "--strict with walk errors exits 2"
        );
        let text = render_reports(&cfg, &reports);
        assert!(text.contains("walk errors:"), "{text}");
    }

    // --- routed: the compress skipped>0 arm ---

    #[test]
    fn strict_compress_counts_its_skips_toward_exit_two() {
        // The compress skipped>0 -> 2 arm, reachable on every machine: a
        // procfs file is an unsupported-fs skip for sure, no dependence
        // on this appliance's encoding habits.
        let cfg = cfg_for(&[
            "--no-progress",
            "--phases",
            "compress",
            "--strict",
            "/proc/version",
        ]);
        let reports = run_engine(&cfg, Arc::new(AtomicBool::new(false)));
        let c = reports
            .compress
            .as_ref()
            .expect("the compress phase must run");
        assert!(
            c.stats.skipped() >= 1,
            "the unsupported file must be skipped"
        );
        assert_eq!(engine::exit_code(&cfg, &reports), 2);
    }

    #[test]
    fn strict_compress_skip_shared_rerun_after_dedup() {
        if skip_if_not_allowed("strict_compress_skip_shared_rerun_after_dedup") {
            return;
        }
        let dir = tempfile::tempdir_in(test_root()).unwrap();
        let data = random_bytes(MIB);
        for name in ["a.bin", "b.bin"] {
            let mut f = File::create(dir.path().join(name)).unwrap();
            f.write_all(&data).unwrap();
            f.sync_all().unwrap();
        }

        // The initial run produces the sharing: dedup alone, so the pair
        // is shared but NOT compressed.
        let cfg1 = cfg_for(&[
            "--no-progress",
            "--phases",
            "dedup",
            dir.path().to_str().unwrap(),
        ]);
        let r1 = run_engine(&cfg1, Arc::new(AtomicBool::new(false)));
        r1.dedup.expect("the dedup phase must run");

        // The rerun: compress only, leaving shared files alone, strict.
        let cfg2 = cfg_for(&[
            "--no-progress",
            "--phases",
            "compress",
            "--skip-shared",
            "--strict",
            dir.path().to_str().unwrap(),
        ]);
        let r2 = run_engine(&cfg2, Arc::new(AtomicBool::new(false)));
        let c = r2.compress.as_ref().expect("the compress phase must run");
        // Both worlds agree here: the dedup-produced shares do not read
        // all-encoded (fresh files do, which is why fscompress's own
        // skip_shared test needs its classification gate), so the
        // decision reaches the SkipShared arm — the pair is skipped, not
        // rewritten, and --strict exits 2.
        assert!(
            c.stats.skipped() >= 2,
            "the shared pair must be skip-shared, not rewritten"
        );
        assert_eq!(engine::exit_code(&cfg2, &r2), 2);
    }
}
