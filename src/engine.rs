//! The composition engine: the phases run one after another, in-process,
//! in the canonical order sparse → compress → dedup (spec §2.1, §2.2).
//! Each phase is the tool's own library entry over the configured roots —
//! linked, not subprocessed.
//!
//! Two contracts live here and are pinned by the tests below:
//!
//! **Order.** The phases run strictly sequentially, the selection is
//! re-sorted into the canonical order right here, and a phase starts only
//! if the previous one finished — an interrupted run starts nothing new.
//! The invariant does not depend on the parser being right.
//!
//! **Dry run.** fsparse carries a real no-write mode, so the sparse phase
//! runs under a dry run (its detection counts what it would release).
//! fscompress's and fsdedup's library entries are wet end to end (the
//! leftover sweep, the epoch bump, the database creation), so under a dry
//! run the engine does not call them at all: the plan render is their
//! report, and per-phase estimates for them arrive with a no-write mode
//! in their libraries.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use anyhow::Context;

use crate::core::fs::model::{Granularity, ShareFs};
use crate::core::fs::os::PlatformBackend;
use crate::core::walk::{self, WalkParams, WalkStream};

use crate::compress::run as fscompress_run;
use crate::dedup::pipeline::{self, Modes, Stores};
use crate::dedup::report::Stats as DedupStats;
use crate::dedup::setup::{self, StoresBundle};
use crate::sparse::cache::Cache;
use crate::sparse::probe::PunchSupport;
use crate::sparse::run as fsparse_run;

use crate::cli::Config;
use crate::plan::{Phase, Plan};

/// Everything a phase needs besides its own configuration.
pub struct PhaseCtx<'a> {
    pub cfg: &'a Config,
    pub stop: Arc<AtomicBool>,
    /// Byte-counter sink for the sparse phase's walk (fsparse's trait).
    pub sparse_progress: &'a dyn fsparse_run::Progress,
    /// Byte-counter sink for the dedup phase's conveyor (fsdedup's
    /// trait). Two traits, one shape: each library declares its own, so
    /// neither depends on the other's.
    pub dedup_progress: &'a dyn crate::dedup::report::Progress,
}

/// What the run did, per phase. `None`: the phase was not selected — or
/// it is a wet phase under a dry run (see the module docs).
#[derive(Default)]
pub struct PhaseReports {
    pub sparse: Option<fsparse_run::Summary>,
    pub compress: Option<fscompress_run::RunResult>,
    pub dedup: Option<DedupReport>,
    /// The stop flag was up when the run ended: the results are partial,
    /// later phases did not start, and the exit code is 130.
    pub interrupted: bool,
}

/// The dedup phase's outcome: its counters plus the conveyor walk's own
/// errors. The walk is the phase's incremental-consistency mechanism, and
/// an unreadable directory is a walk error — counted and reported, not
/// fatal (fsdedup's own contract; under `--strict` it exits 2).
#[derive(Debug)]
pub struct DedupReport {
    pub stats: DedupStats,
    pub walk_errors: u64,
}

/// The phases' library entries, as a seam. `RealDriver` delegates to the
/// three libraries; the tests' recording driver logs the calls, which is
/// how the order invariant is proven without a filesystem.
trait PhaseDriver {
    fn run_sparse(&mut self, ctx: &PhaseCtx) -> anyhow::Result<fsparse_run::Summary>;
    fn run_compress(&mut self, ctx: &PhaseCtx) -> anyhow::Result<fscompress_run::RunResult>;
    fn run_dedup(&mut self, ctx: &PhaseCtx) -> anyhow::Result<DedupReport>;
}

/// One-tap adapter: the conveyor's progress parameter wants a sized type,
/// the context carries the sink as a trait object.
struct DedupSink<'a>(&'a dyn crate::dedup::report::Progress);

impl crate::dedup::report::Progress for DedupSink<'_> {
    fn inc(&self, bytes: u64) {
        self.0.inc(bytes);
    }
}

/// Runs the plan's phases for real.
pub fn run_phases(plan: &Plan, ctx: &PhaseCtx) -> anyhow::Result<PhaseReports> {
    run_phases_with(&mut RealDriver, plan, ctx)
}

/// The exit code of a completed run: 130 when interrupted, 2 when
/// `--strict` and anything was skipped, else 0 (the family's contract).
pub fn exit_code(cfg: &Config, reports: &PhaseReports) -> u8 {
    if reports.interrupted {
        return 130;
    }
    let had_skips = reports.sparse.is_some_and(|s| s.skipped() > 0)
        || reports
            .compress
            .as_ref()
            .is_some_and(|r| r.stats.skipped() > 0 || r.walk_errors > 0)
        || reports
            .dedup
            .as_ref()
            .is_some_and(|d| d.stats.had_skips() || d.walk_errors > 0);
    if cfg.strict && had_skips {
        return 2;
    }
    0
}

/// The sequencing core, split from `run_phases` only so the tests can
/// swap the driver. Everything the order contract promises lives here.
fn run_phases_with(
    driver: &mut dyn PhaseDriver,
    plan: &Plan,
    ctx: &PhaseCtx,
) -> anyhow::Result<PhaseReports> {
    // The invariant lives in this loop: the selection is re-sorted into
    // the canonical order (the engine does not trust the parser), the
    // phases run one at a time, and a phase starts only if the previous
    // one finished and the stop flag is still down.
    let mut selected = plan.phases.clone();
    selected.sort();
    selected.dedup();
    let mut reports = PhaseReports::default();
    for phase in selected {
        if ctx.stop.load(Relaxed) {
            reports.interrupted = true;
            break;
        }
        tracing::info!(?phase, "phase starting");
        match phase {
            Phase::Sparse => reports.sparse = Some(driver.run_sparse(ctx)?),
            Phase::Compress if !ctx.cfg.dry_run => {
                reports.compress = Some(driver.run_compress(ctx)?)
            }
            Phase::Dedup if !ctx.cfg.dry_run => reports.dedup = Some(driver.run_dedup(ctx)?),
            // Wet phases under a dry run: skipped entirely, the plan
            // render is their report (module docs; pinned by a test).
            _ => {}
        }
    }
    // A stop that landed inside the last phase must still show.
    reports.interrupted = ctx.stop.load(Relaxed);
    Ok(reports)
}

/// The real phases: each one is the tool's own library run over the
/// configured roots.
struct RealDriver;

impl PhaseDriver for RealDriver {
    fn run_sparse(&mut self, ctx: &PhaseCtx) -> anyhow::Result<fsparse_run::Summary> {
        let cfg = ctx.cfg;
        // Mirrors fsparse's own main: a dry run's cache is consult-read-
        // only — warm files count as "nothing to punch", but nothing is
        // written (no epoch bump, no record, no purge), and a hashfile
        // not verifiably at fsparse's schema runs cacheless. The ids of
        // the hashfile (and its SQLite sidecars) are resolved after the
        // cache open, which is what creates the file on a first run.
        let cache = match &cfg.hashfile {
            Some(p) if cfg.dry_run && !Cache::dry_run_usable(p) => None,
            Some(p) => Some(
                Cache::open(p)
                    .with_context(|| format!("cannot open the sparse cache {}", p.display()))?,
            ),
            None => None,
        };
        let epoch = match (&cache, cfg.dry_run) {
            (Some(c), false) => Some(
                c.next_epoch()
                    .context("cannot stamp the sparse cache epoch")?,
            ),
            _ => None,
        };
        let hashfile_ids = cfg
            .hashfile
            .as_deref()
            .map(fsparse_run::hashfile_ids)
            .unwrap_or_default();
        let punch_support = PunchSupport::new();
        let engine = fsparse_run::Engine {
            paths: &cfg.paths,
            excludes: &cfg.excludes,
            one_file_system: cfg.one_file_system,
            min_hole_size: cfg.min_hole_size,
            dry_run: cfg.dry_run,
            materialize: cfg.materialize,
            cache: cache.as_ref(),
            epoch,
            punch_support: &punch_support,
            hashfile_ids,
            progress: ctx.sparse_progress,
            jobs: cfg.jobs,
            stop: Arc::clone(&ctx.stop),
        };
        fsparse_run::run(&engine).context("the sparse phase failed")
    }

    fn run_compress(&mut self, ctx: &PhaseCtx) -> anyhow::Result<fscompress_run::RunResult> {
        // A dry run never gets here (the engine skips the wet phases,
        // pinned by a test); the dry_run flag is delegated regardless, so
        // a future relaxation inherits fscompress's no-write rewrite.
        let compress_cfg = compress_config(ctx.cfg)?;
        fscompress_run::run_with_progress(&compress_cfg, ctx.cfg.no_progress, &ctx.stop)
    }

    // The routing question is the share model's now: `detect` on the
    // first root answers with the FS's `ShareFs`, and its granularity
    // picks the backend — whole-file cloning where the FS offers no
    // range surface (APFS), the block conveyor everywhere else
    // (`crate::dedup::plan` module docs). Multi-root runs route by the
    // first root's FS: one phase, one backend. No cfg here: the pure
    // selector below is the whole decision, tested on every platform.
    fn run_dedup(&mut self, ctx: &PhaseCtx) -> anyhow::Result<DedupReport> {
        let share = ctx
            .cfg
            .paths
            .first()
            .map(|p| crate::core::fs::model::detect(p))
            .and_then(|d| d.share);
        match dedup_phase_selects_route(share) {
            DedupRoute::WholeFile => self.run_dedup_whole_file(ctx),
            DedupRoute::Conveyor => {
                let cfg = ctx.cfg;
                let dedup_cfg = crate::dedup::config::Config {
                    roots: cfg.paths.clone(),
                    // Never true here: the wet phases are skipped under a dry run.
                    dry_run: cfg.dry_run,
                    jobs: cfg.jobs,
                    // One worker knob: `-j` feeds both of the conveyor's stages.
                    dedup_jobs: cfg.jobs,
                    block_size: cfg.block_size,
                    anchor_rate: cfg.anchor_rate,
                    min_match: cfg.min_match,
                    excludes: cfg.excludes.clone(),
                    one_file_system: cfg.one_file_system,
                    strict: cfg.strict,
                    hashfile: cfg.hashfile.clone(),
                    scan_only: false,
                    dedupe_only: false,
                };
                let bundle = setup::from_args(cfg.hashfile.as_deref(), &dedup_cfg)?;
                // The bundle must live as long as the phase: dropping it deletes
                // a temporary (one-shot) hashfile under the running conveyor —
                // and `..` below leaves `_keep` in `bundle`, not dropped.
                let StoresBundle {
                    db,
                    writer,
                    index,
                    caps_cache,
                    epoch,
                    roots,
                    ..
                } = bundle;
                let wp = WalkParams {
                    excludes: walk::build_globset(&cfg.excludes)?,
                    one_file_system: cfg.one_file_system,
                    min_size: cfg.min_match,
                };
                let mut stream = WalkStream::new(&roots, &wp);
                let stats = DedupStats::new();
                let stores = Stores {
                    db: &db,
                    writer: &writer,
                    epoch,
                };
                let modes = Modes {
                    scan_only: false,
                    dedupe_only: false,
                };
                pipeline::run(
                    &PlatformBackend,
                    &stores,
                    &dedup_cfg,
                    &modes,
                    caps_cache,
                    &mut stream,
                    &index,
                    &stats,
                    &ctx.stop,
                    // The conveyor's progress parameter wants a sized type; the
                    // context carries the sink as a trait object. One-tap adapter.
                    &DedupSink(ctx.dedup_progress),
                )?;
                // The walk's own errors ride along: unreadable directories are
                // the phase's skips-under-strict, not its failure.
                let walk_errors = stream.stats().errors;
                Ok(DedupReport { stats, walk_errors })
            }
        }
    }
}

/// The whole-file helper lives in its own inherent impl: a trait impl may
/// carry only trait items, and this method is not part of `PhaseDriver`.
/// Not cfg-gated: the act (`crate::dedup::act`) refuses on platforms with
/// no clone primitive, so the selector may route here unconditionally.
impl RealDriver {
    /// The whole-file dedup phase: fsdedup's clonefile backend over
    /// the same walk parameters the conveyor would use. No hashfile:
    /// whole-file hashing is cheap enough not to need anchor memory, and
    /// the anchor schema is a block-conveyor concept (crate::dedup::plan
    /// module docs).
    fn run_dedup_whole_file(&mut self, ctx: &PhaseCtx) -> anyhow::Result<DedupReport> {
        let cfg = ctx.cfg;
        let mac_cfg = crate::dedup::act::Config {
            roots: cfg.paths.clone(),
            dry_run: cfg.dry_run,
            excludes: cfg.excludes.clone(),
            one_file_system: cfg.one_file_system,
            min_size: cfg.min_match,
            jobs: cfg.jobs,
        };
        let stats = DedupStats::new();
        let walk_errors = crate::dedup::act::run(
            &mac_cfg,
            &stats,
            &ctx.stop,
            // One-tap adapter, same shape as the conveyor's sink.
            &DedupSink(ctx.dedup_progress),
        )?;
        Ok(DedupReport { stats, walk_errors })
    }
}

/// The dedup phase's backend, as the pure selector answers it: whole-file
/// cloning where the share model's granularity says the FS has no range
/// surface, the block conveyor everywhere else (conveyor also when no
/// model routes the FS at all — the same unsupported-FS degradation the
/// other phases make). Routing cfg died here: the granularity value is
/// the whole decision (Review Focus 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DedupRoute {
    WholeFile,
    Conveyor,
}

fn dedup_phase_selects_route(share: Option<&dyn ShareFs>) -> DedupRoute {
    match share.map(|s| s.granularity()) {
        Some(Granularity::WholeFile) => DedupRoute::WholeFile,
        _ => DedupRoute::Conveyor,
    }
}

/// The compress phase's configuration, mapped one to one from fsoptimize's
/// flags. Split from the driver so the report renderer can borrow it for
/// fscompress's own renderer (the compressed-vs-rewritten verb).
pub fn compress_config(
    cfg: &Config,
) -> anyhow::Result<crate::core::fs::model::contract::config::Config> {
    Ok(crate::core::fs::model::contract::config::Config {
        paths: cfg.paths.clone(),
        // Under a dry run this phase is never reached; the flag is
        // delegated anyway (see the driver).
        dry_run: cfg.dry_run,
        algo: cfg.algo,
        skip_shared: cfg.skip_shared,
        // fsoptimize has no per-phase size floor.
        min_size: 0,
        excludes: walk::build_globset(&cfg.excludes)?,
        one_file_system: cfg.one_file_system,
        jobs: cfg.jobs,
        strict: cfg.strict,
        release_blocks: cfg.release_blocks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use clap::Parser as _;

    /// The recording harness: remembers which phases ran, in what order,
    /// and under which dry flag — no filesystem involved.
    struct RecordingDriver {
        calls: Vec<Phase>,
        dry_flags: Vec<bool>,
        stop_after: Option<Phase>,
    }

    impl RecordingDriver {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                dry_flags: Vec::new(),
                stop_after: None,
            }
        }

        fn stopping_after(mut self, phase: Phase) -> Self {
            self.stop_after = Some(phase);
            self
        }
    }

    impl PhaseDriver for RecordingDriver {
        fn run_sparse(&mut self, ctx: &PhaseCtx) -> anyhow::Result<fsparse_run::Summary> {
            self.calls.push(Phase::Sparse);
            self.dry_flags.push(ctx.cfg.dry_run);
            if self.stop_after == Some(Phase::Sparse) {
                ctx.stop.store(true, Relaxed);
            }
            Ok(fsparse_run::Summary {
                processed: 1,
                holes: 0,
                bytes_released: 0,
                bytes_read: 0,
                skipped_unsupported: 0,
                skipped_io_error: 0,
                interrupted: ctx.stop.load(Relaxed),
            })
        }

        fn run_compress(&mut self, ctx: &PhaseCtx) -> anyhow::Result<fscompress_run::RunResult> {
            self.calls.push(Phase::Compress);
            self.dry_flags.push(ctx.cfg.dry_run);
            if self.stop_after == Some(Phase::Compress) {
                ctx.stop.store(true, Relaxed);
            }
            Ok(fscompress_run::RunResult {
                stats: fscompress_run::Stats::default(),
                stopped: ctx.stop.load(Relaxed),
                walk_errors: 0,
                swept: 0,
            })
        }

        fn run_dedup(&mut self, ctx: &PhaseCtx) -> anyhow::Result<DedupReport> {
            self.calls.push(Phase::Dedup);
            self.dry_flags.push(ctx.cfg.dry_run);
            if self.stop_after == Some(Phase::Dedup) {
                ctx.stop.store(true, Relaxed);
            }
            Ok(DedupReport {
                stats: DedupStats::new(),
                walk_errors: 0,
            })
        }
    }

    fn ctx<'a>(cfg: &'a Config, stop: Arc<AtomicBool>) -> PhaseCtx<'a> {
        PhaseCtx {
            cfg,
            stop,
            sparse_progress: &(),
            dedup_progress: &(),
        }
    }

    fn cfg() -> Config {
        Config::from_args(&Args::parse_from(["fsoptimize", "-s", "-c", "-d", "/data"]))
            .expect("defaults must validate")
    }

    /// Review Focus 4 pin: the granularity value is the whole routing
    /// decision. The share models answer through their `ShareFs` impls;
    /// the no-model case degrades to the conveyor.
    #[test]
    fn dedup_phase_selects_route_by_granularity() {
        use crate::core::fs::model::{Granularity, ShareFs, ShareRoute};

        // Whole-file granularity → whole file. No macOS-only model is
        // constructible off macOS, so the WholeFile answer is exercised
        // through a minimal stand-in with the same contract shape (the
        // APFS model's actual answer is pinned in model/apfs.rs tests).
        struct WholeFileFs;
        impl ShareFs for WholeFileFs {
            fn route(&self) -> Option<ShareRoute> {
                Some(ShareRoute::ApfsClonefile)
            }
            fn granularity(&self) -> Granularity {
                Granularity::WholeFile
            }
            fn share_range(
                &self,
                _: &std::fs::File,
                _: u64,
                _: &std::fs::File,
                _: u64,
                _: u64,
            ) -> std::io::Result<()> {
                unimplemented!()
            }
            fn clone_file(&self, _: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
                unimplemented!()
            }
        }
        assert_eq!(
            dedup_phase_selects_route(Some(&WholeFileFs as &dyn ShareFs)),
            DedupRoute::WholeFile
        );

        // No share model on the root (unsupported FS, no FS at all) →
        // conveyor — the same degradation the other phases make.
        assert_eq!(dedup_phase_selects_route(None), DedupRoute::Conveyor);

        // A range-granular model → conveyor. No Linux share model is
        // constructible off Linux, so the range answer is exercised
        // through a minimal stand-in with the same contract shape.
        struct RangeFs;
        impl ShareFs for RangeFs {
            fn route(&self) -> Option<ShareRoute> {
                Some(ShareRoute::Fideduperange)
            }
            fn granularity(&self) -> Granularity {
                Granularity::Range { min_block: 4096 }
            }
            fn share_range(
                &self,
                _: &std::fs::File,
                _: u64,
                _: &std::fs::File,
                _: u64,
                _: u64,
            ) -> std::io::Result<()> {
                unimplemented!()
            }
            fn clone_file(&self, _: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
                unimplemented!()
            }
        }
        assert_eq!(
            dedup_phase_selects_route(Some(&RangeFs as &dyn ShareFs)),
            DedupRoute::Conveyor
        );
    }

    use crate::cli::Args;

    fn run_with(cfg: &Config, driver: &mut dyn PhaseDriver) -> PhaseReports {
        let stop = Arc::new(AtomicBool::new(false));
        run_phases_with(driver, &plan_of(cfg), &ctx(cfg, stop)).expect("the run must not fail")
    }

    fn plan_of(cfg: &Config) -> Plan {
        Plan {
            phases: cfg.phases.clone(),
            paths: cfg.paths.clone(),
            dry_run: cfg.dry_run,
        }
    }

    // --- the order invariant ---

    #[test]
    fn the_phases_run_sparse_then_compress_then_dedup() {
        // The user named them backwards; the call order is canonical.
        let mut cfg = cfg();
        cfg.phases = vec![Phase::Sparse, Phase::Compress, Phase::Dedup];
        let mut driver = RecordingDriver::new();
        let reports = run_with(&cfg, &mut driver);
        assert_eq!(
            driver.calls,
            vec![Phase::Sparse, Phase::Compress, Phase::Dedup]
        );
        assert!(!reports.interrupted);
    }

    #[test]
    fn a_subset_runs_in_canonical_order() {
        let mut cfg = cfg();
        cfg.phases = vec![Phase::Sparse, Phase::Dedup];
        let mut driver = RecordingDriver::new();
        let reports = run_with(&cfg, &mut driver);
        assert_eq!(driver.calls, vec![Phase::Sparse, Phase::Dedup]);
        assert!(reports.sparse.is_some());
        assert!(reports.compress.is_none());
        assert!(reports.dedup.is_some());
    }

    #[test]
    fn the_engine_does_not_trust_an_unsorted_plan() {
        // The order contract lives in the engine, not in the parser's
        // good behavior: a hand-built, unsorted plan runs canonically.
        let cfg = cfg();
        let plan = Plan {
            phases: vec![Phase::Dedup, Phase::Sparse, Phase::Compress],
            paths: cfg.paths.clone(),
            dry_run: false,
        };
        let mut driver = RecordingDriver::new();
        let stop = Arc::new(AtomicBool::new(false));
        let reports =
            run_phases_with(&mut driver, &plan, &ctx(&cfg, stop)).expect("the run must not fail");
        assert_eq!(
            driver.calls,
            vec![Phase::Sparse, Phase::Compress, Phase::Dedup]
        );
        let _ = reports;
    }

    #[test]
    fn a_phase_selected_twice_runs_once() {
        let cfg = cfg();
        let plan = Plan {
            phases: vec![Phase::Sparse, Phase::Sparse, Phase::Dedup],
            paths: cfg.paths.clone(),
            dry_run: false,
        };
        let mut driver = RecordingDriver::new();
        let stop = Arc::new(AtomicBool::new(false));
        run_phases_with(&mut driver, &plan, &ctx(&cfg, stop)).expect("the run must not fail");
        assert_eq!(driver.calls, vec![Phase::Sparse, Phase::Dedup]);
    }

    // --- the dry-run contract ---

    #[test]
    fn a_dry_run_runs_only_the_nowrite_phase() {
        // fsparse carries a real no-write mode; compress and dedup are
        // wet end to end, so the engine must not call them at all.
        let mut cfg = cfg();
        cfg.dry_run = true;
        let mut driver = RecordingDriver::new();
        let reports = run_with(&cfg, &mut driver);
        assert_eq!(driver.calls, vec![Phase::Sparse], "{:?}", driver.calls);
        assert_eq!(driver.dry_flags, vec![true], "sparse runs dry");
        assert!(reports.sparse.is_some());
        assert!(reports.compress.is_none());
        assert!(reports.dedup.is_none());
    }

    #[test]
    fn a_dry_run_of_a_wet_phase_only_runs_nothing() {
        let mut cfg = cfg();
        cfg.dry_run = true;
        cfg.phases = vec![Phase::Dedup];
        let mut driver = RecordingDriver::new();
        let reports = run_with(&cfg, &mut driver);
        assert!(driver.calls.is_empty(), "{:?}", driver.calls);
        assert!(reports.sparse.is_none());
        assert!(reports.dedup.is_none());
        assert!(!reports.interrupted);
    }

    // --- the stop contract ---

    #[test]
    fn a_preset_stop_flag_starts_no_phase() {
        let cfg = cfg();
        let stop = Arc::new(AtomicBool::new(true));
        let mut driver = RecordingDriver::new();
        let reports = run_phases_with(&mut driver, &plan_of(&cfg), &ctx(&cfg, stop))
            .expect("the run must not fail");
        assert!(driver.calls.is_empty());
        assert!(reports.interrupted);
    }

    #[test]
    fn a_stop_midrun_ends_the_run_before_the_next_phase() {
        let cfg = cfg();
        let mut driver = RecordingDriver::new().stopping_after(Phase::Sparse);
        let reports = run_with(&cfg, &mut driver);
        assert_eq!(driver.calls, vec![Phase::Sparse]);
        assert!(reports.interrupted);
        assert!(
            reports.compress.is_none(),
            "an interrupted run starts nothing new"
        );
    }

    // --- the real delegation, wired end to end on a plain fixture ---

    #[test]
    fn the_real_drivers_wire_end_to_end_on_a_plain_fixture() {
        // No btrfs assumptions: on a filesystem without the support, the
        // phases skip gracefully — the wiring itself is what is under
        // test here (the order and composition contracts are the Task 4
        // e2e tests'). The recording harness above cannot see a miswired
        // library call; this can.
        let dir = tempfile::tempdir().expect("tempdir");
        let content = vec![7u8; 4096];
        std::fs::write(dir.path().join("a.bin"), &content).unwrap();

        let mut cfg = cfg();
        cfg.paths = vec![dir.path().to_path_buf()];
        cfg.phases = vec![Phase::Sparse, Phase::Compress];
        cfg.no_progress = true;

        let mut driver = RealDriver;
        let reports = run_with(&cfg, &mut driver);
        assert!(reports.sparse.is_some(), "the sparse phase must run");
        assert!(reports.compress.is_some(), "the compress phase must run");
        assert!(!reports.interrupted);
        assert_eq!(
            std::fs::read(dir.path().join("a.bin")).unwrap(),
            content,
            "the fixture must survive both phases"
        );
    }

    // --- the exit code ---

    #[test]
    fn exit_codes_follow_the_spec() {
        let cfg = cfg();
        // Clean run.
        assert_eq!(super::exit_code(&cfg, &PhaseReports::default()), 0);
        // Interrupted wins over everything.
        let r = PhaseReports {
            interrupted: true,
            ..Default::default()
        };
        assert_eq!(super::exit_code(&cfg, &r), 130);
        // Skips matter only under --strict.
        let mut strict = cfg.clone();
        strict.strict = true;
        let r = PhaseReports {
            sparse: Some(fsparse_run::Summary {
                processed: 1,
                holes: 0,
                bytes_released: 0,
                bytes_read: 0,
                skipped_unsupported: 1,
                skipped_io_error: 0,
                interrupted: false,
            }),
            ..Default::default()
        };
        assert_eq!(
            super::exit_code(&cfg, &r),
            0,
            "skips matter only under --strict"
        );
        assert_eq!(super::exit_code(&strict, &r), 2);
        // Compress skips and walk errors count too.
        let r = PhaseReports {
            compress: Some(fscompress_run::RunResult {
                stats: fscompress_run::Stats::default(),
                stopped: false,
                walk_errors: 0,
                swept: 0,
            }),
            ..Default::default()
        };
        assert_eq!(super::exit_code(&strict, &r), 0, "nothing skipped yet");
        // Interrupted wins even over skips.
        let r = PhaseReports {
            interrupted: true,
            sparse: Some(fsparse_run::Summary {
                processed: 1,
                holes: 0,
                bytes_released: 0,
                bytes_read: 0,
                skipped_unsupported: 1,
                skipped_io_error: 0,
                interrupted: false,
            }),
            ..Default::default()
        };
        assert_eq!(super::exit_code(&strict, &r), 130);
        // Walk errors are the walking phases' skips: either one puts a
        // --strict run at 2. (Compress's own skipped counter cannot be
        // constructed nonzero here — its fields are private — so that
        // combo is pinned end to end in main.rs's tests, through the real
        // phase.)
        let r = PhaseReports {
            compress: Some(fscompress_run::RunResult {
                stats: fscompress_run::Stats::default(),
                stopped: false,
                walk_errors: 3,
                swept: 0,
            }),
            ..Default::default()
        };
        assert_eq!(super::exit_code(&strict, &r), 2);
        assert_eq!(super::exit_code(&cfg, &r), 0);
        let r = PhaseReports {
            dedup: Some(DedupReport {
                stats: DedupStats::new(),
                walk_errors: 3,
            }),
            ..Default::default()
        };
        assert_eq!(super::exit_code(&strict, &r), 2);
        assert_eq!(super::exit_code(&cfg, &r), 0);
        let _ = PathBuf::new();
    }
}
