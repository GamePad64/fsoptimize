//! The conveyor: three stages joined by bounded channels.
//!
//! A plain walk thread filters and tags each discovered file and hands the
//! ones needing a hash to a rayon pool (`to_hash`); hashing workers turn
//! files into anchor claims against the index and hand candidate pairs to
//! dedup workers (`pairs`); dedup workers verify, plan and execute. Every
//! hand-off is a bounded channel: the bound *is* the backpressure, no stage
//! can outrun the next one into unbounded RAM.
//!
//! The stages in `crate::dedup::stage` still know nothing about this module — all
//! orchestration, the database funnel (`Stores`) and the stop protocol live
//! here.
//!
//! Granularity: this conveyor IS the `Granularity::Range` branch of
//! `ShareFs::granularity()` — anchor-block indexing is what a range-
//! granular share route (`FIDEDUPERANGE`, ReFS block cloning) means. The
//! whole-file branch never reaches this module: the engine's pure
//! selector (`engine::dedup_phase_selects_route`) routes those roots to
//! [`super::act`] before a walk starts. The block sizes this module reads
//! (`cfg.block_size`, `caps.block_size`) are the Range route's
//! `min_block` as the config and the per-device probe report them.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};

use rayon::prelude::*;

use crate::core::db::{Db, DbWriter, Write};
use crate::core::fs::{Capabilities, FsBackend};
use crate::core::walk::WalkEntry;
use crate::dedup::config::Config;
use crate::dedup::index::Index;
use crate::dedup::report::{Progress, SkipReason, Stats};
use crate::dedup::stage::dedup::{self, DedupParams, PlannedRanges};
use crate::dedup::stage::hash::{self, HashParams};
use crate::dedup::stage::matcher::{self, MatchParams};
use crate::dedup::types::{FileRef, Pair};
use crate::dedup::walk_filter::{self, Decision};

/// Run modes.
#[derive(Debug, Clone, Copy, Default)]
pub struct Modes {
    /// Hash and commit anchors, but never deduplicate.
    pub scan_only: bool,
    /// Deduplicate from already-committed anchors without a walk: no walk
    /// thread, no hashing workers — a single producer derives the pairs from
    /// the database and feeds the same pair channel. Takes precedence over
    /// `scan_only` (the CLI refuses the combination; Task 9). The `files`
    /// iterator passed to [`run`] is ignored in this mode: the inventory
    /// comes from the database, not the walk.
    pub dedupe_only: bool,
}

/// Everything the stages need to touch the database. Built by the caller
/// (`main`/tests): `writer` is the single funnel for every row write, `db`
/// serves the filter's lookups, `epoch` tags this run.
pub struct Stores<'a> {
    pub db: &'a Db,
    pub writer: &'a DbWriter,
    pub epoch: i64,
}

/// Filesystem capabilities per device.
///
/// The caller seeds the roots' devices up front (`main` probes them before
/// the conveyor starts); a file that crossed onto another filesystem with
/// `one_file_system` off is probed lazily on the first dedup attempt against
/// it — and cached by `dev`.
pub struct CapsCache {
    inner: Mutex<HashMap<u64, Capabilities>>,
}

impl CapsCache {
    pub fn new(seeded: HashMap<u64, Capabilities>) -> Self {
        Self {
            inner: Mutex::new(seeded),
        }
    }

    /// Only successful probes are cached: a failure is often specific to a
    /// directory (permissions), not to the whole device, and must not
    /// poison the device's cache entry. The error goes to the caller and
    /// lands in the regular skip accounting.
    pub fn get(&self, dev: u64, dir: &Path) -> io::Result<Capabilities> {
        if let Some(c) = self.inner.lock().unwrap().get(&dev) {
            return Ok(*c);
        }
        // Probe without holding the lock: it creates a temp file and issues
        // an ioctl, and another worker may be asking about a different
        // device meanwhile. The race simply probes twice.
        let caps = crate::core::fs::probe::probe(dir)?;
        self.inner.lock().unwrap().entry(dev).or_insert(caps);
        Ok(caps)
    }
}

/// `SyncSender` is `!Sync`, but the hashing pool shares one sender across
/// its workers (`par_bridge` requires the shared closure to be `Sync`). The
/// lock is uncontended in the common case; when the channel fills, it
/// becomes the queue of blocked senders — sender-side backpressure.
struct PairTx(Mutex<mpsc::SyncSender<Pair>>);

impl PairTx {
    fn new(tx: mpsc::SyncSender<Pair>) -> Self {
        Self(Mutex::new(tx))
    }

    fn send(&self, p: Pair) -> Result<(), mpsc::SendError<Pair>> {
        self.0.lock().expect("pair channel mutex poisoned").send(p)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run<B: FsBackend, P: Progress>(
    backend: &B,
    stores: &Stores,
    cfg: &Config,
    modes: &Modes,
    caps: Arc<CapsCache>,
    files: impl Iterator<Item = WalkEntry> + Send,
    index: &dyn Index,
    stats: &Stats,
    stop: &AtomicBool,
    progress: &P,
) -> anyhow::Result<()> {
    let (pair_tx, pair_rx) = mpsc::sync_channel::<Pair>(4096);

    let planned = PlannedRanges::new();
    // The dedup context is declared before the scope: data borrowed by
    // scoped threads must outlive the scope itself, not just the closure
    // body.
    let d_ctx = DedupCtx {
        backend,
        cfg,
        caps: &caps,
        stats,
        stop,
        planned: &planned,
    };

    std::thread::scope(|s| -> anyhow::Result<()> {
        // --- dedup stage: pair_rx -> verify/plan/execute ------------------
        // `mpsc::Receiver` is not cloneable: the workers share one receiver
        // behind a lock. The lock is held only for the `recv` itself —
        // while a worker processes a pair, the receiver stays free for the
        // others.
        let pair_rx = Arc::new(Mutex::new(pair_rx));
        // `--dedup-jobs`: the count bounds how many pairs execute
        // concurrently. Receives are serialized on the shared channel lock;
        // the verify/plan/execute work between them is not.
        let dedup_hs: Vec<_> = (0..cfg.dedup_jobs.max(1))
            .map(|_| {
                let rx = Arc::clone(&pair_rx);
                let ctx = &d_ctx;
                s.spawn(move || {
                    loop {
                        let p = match rx.lock().expect("pair channel mutex poisoned").recv() {
                            Ok(p) => p,
                            Err(_) => break, // senders are gone: nothing left to drain
                        };
                        if ctx.stop.load(Relaxed) {
                            // Invariant: drain-and-discard on stop, never exit.
                            // The receivers must outlive the senders — a hash
                            // worker blocked on a full pair channel wakes only
                            // when a receiver takes an item, so a dedup stage
                            // that quit on its first post-stop pair would turn
                            // any stop into a deadlock the moment the dedup
                            // and hashing worker counts diverge (Task 9's
                            // `--dedup-jobs`). Discarding is correct: after a
                            // stop nothing further may execute anyway, and the
                            // hashing stage sheds its own queued work per file.
                            continue;
                        }
                        if let Err(e) = try_dedup(ctx, &p) {
                            tracing::warn!(error = %e, "dedup attempt failed");
                            ctx.stats.skip(Stats::classify(&e));
                        }
                    }
                })
            })
            .collect();

        // --- pair source: SQL matcher or walk + hashing --------------------
        let source_result = if modes.dedupe_only {
            // Dedupe-only: no walk, no hashing. The file inventory is the
            // database's (`files` + committed `anchors`), not the filesystem's
            // — `files` and `index` go unused. Spec §5 ties the run-epoch
            // bump (main) and the purge to the walk: nothing was walked, so
            // neither runs here and no row may be pruned for not being seen.
            let tx = PairTx::new(pair_tx);
            let producer = s.spawn(move || -> rusqlite::Result<usize> {
                let mut sink = |p: Pair| {
                    // After a stop the remaining pairs are worthless — drop
                    // them instead of queueing discard work for the dedup
                    // stage.
                    if !stop.load(Relaxed) {
                        stats.candidates.fetch_add(1, Relaxed);
                        // Blocking send = backpressure; an error cannot
                        // happen here: the receivers outlive this thread
                        // (drain-on-stop below).
                        let _ = tx.send(p);
                    }
                };
                crate::dedup::match_sql::pairs_from_db_until(stores.db, Some(stop), &mut sink)
            });
            // The producer's sender drops with the thread, so the dedup
            // workers drain the channel, then see Disconnected and exit —
            // the same end-of-stage liveness as the hashing path.
            match producer.join().expect("sql matcher thread") {
                Ok(_) => Ok(()),
                // Spec §8: SQLite failures are fatal — a broken hashfile must
                // take the run down, never silently shorten the pair list.
                Err(e) => Err(anyhow::anyhow!(
                    "cannot derive pairs from the hashfile: {e}"
                )),
            }
        } else {
            let (to_hash_tx, to_hash_rx) = mpsc::sync_channel::<WalkEntry>(1024);
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(cfg.jobs.max(1))
                .build()?;

            // --- walk: filter + tag, feeds the hashing stage --------------
            let w_tx = to_hash_tx.clone();
            let walk_h = s.spawn(move || {
                // Prune only what a COMPLETED walk disproves. An interrupted
                // walk must not purge: the unvisited files' rows are exactly
                // what makes the next run warm. (Per-entry errors don't stop
                // the walk — the stream still exhausts, so pruning stays
                // correct for them.)
                //
                // The purge cannot orphan a pending claim: a claim always
                // references a file this run walked and stamped — the hashing
                // worker sends EnsureFile before any anchor of that file, and
                // the writer applies in FIFO order, so the row is either
                // stamped with this epoch before the purge lands or
                // re-inserted right after it. Should a claim still outlive
                // its row, its `INSERT OR IGNORE ... SELECT` merely no-ops: a
                // sparser index, never a wrong shared byte.
                let mut completed = true;
                for e in files {
                    if stop.load(Relaxed) {
                        completed = false;
                        break;
                    }
                    match walk_filter::filter(stores.db, stores.writer, stores.epoch, &e) {
                        Ok(Decision::Hash) => {
                            if w_tx.send(e).is_err() {
                                completed = false;
                                break;
                            }
                        }
                        Ok(Decision::Warm) => {
                            stats.warm_skipped.fetch_add(1, Relaxed);
                            progress.inc(e.size);
                        }
                        Err(err) => {
                            tracing::warn!(path = %e.path.display(), error = %err, "filter failed");
                            stats.skip(SkipReason::Internal);
                        }
                    }
                }
                if completed {
                    stores.writer.send(Write::PurgeStale {
                        epoch: stores.epoch,
                    });
                }
            });

            // Hashing ends with the walk: the receiver is exhausted when the
            // last sender — the walk thread — dies.
            drop(to_hash_tx);

            // --- hashing stage (rayon): to_hash -> anchors -> pairs -------
            // `install`, not `spawn`: the closure borrows from `run`, while
            // the pool's `spawn` demands `'static`. The calling thread joins
            // the pool's work and blocks until it is done.
            pool.install(|| {
                let h_ctx = HashCtx {
                    backend,
                    stores,
                    cfg,
                    index,
                    stats,
                    stop,
                    progress,
                    // scan-only never constructs a pair: the sender does not
                    // exist, so there is no dedup work anywhere downstream —
                    // the dedup workers below exit on the disconnected
                    // receiver.
                    pairs: (!modes.scan_only).then(|| PairTx::new(pair_tx)),
                };
                to_hash_rx.into_iter().par_bridge().for_each(|w| {
                    if h_ctx.stop.load(Relaxed) {
                        return;
                    }
                    if let Err(e) = hash_file(&h_ctx, w) {
                        tracing::warn!(error = %e, "file skipped");
                        h_ctx.stats.skip(Stats::classify(&e));
                    }
                });
            });

            walk_h.join().expect("walk thread");
            Ok(())
        };

        for h in dedup_hs {
            h.join().expect("dedup worker");
        }
        source_result?;
        // Durability: anchors and row stamps are committed — and the pinned
        // eviction closure has run over them — before the run reports
        // success.
        stores.writer.flush();
        Ok(())
    })
}

struct HashCtx<'a, B: FsBackend, P: Progress> {
    backend: &'a B,
    stores: &'a Stores<'a>,
    cfg: &'a Config,
    index: &'a dyn Index,
    stats: &'a Stats,
    stop: &'a AtomicBool,
    progress: &'a P,
    pairs: Option<PairTx>,
}

/// Hashes one file: the same order of guarantees as the old `process_file`
/// — open, `FileId` check, extents, anchors, per-anchor `insert_or_get`,
/// pair or drop, progress/stats, `EnsureFile` and `FileDone`.
fn hash_file<B: FsBackend, P: Progress>(ctx: &HashCtx<B, P>, w: WalkEntry) -> io::Result<()> {
    let h = ctx.backend.open_ro(&w.path)?;

    // Между обходом и открытием файл могли переименовать или подменить.
    // Путь ненадёжен, идентичность проверяем по dev/ino.
    if ctx.backend.file_id(&h)? != w.id {
        ctx.stats.skip(SkipReason::Changed);
        return Ok(());
    }

    let size = ctx.backend.size(&h)?;
    let extents = ctx.backend.extents(&h)?;
    let file = FileRef::new(w.id, w.path.clone());

    // New files get their row here (the filter sent EnsureFile only for
    // changed ones; for those this is an idempotent re-stamp of the same
    // stat).
    ctx.stores.writer.send(Write::EnsureFile {
        id: w.id,
        path: w.path.to_string_lossy().into_owned(),
        size,
        mtime_ns: w.mtime_ns,
        epoch: ctx.stores.epoch,
    });

    let hp = HashParams {
        block_size: ctx.cfg.block_size,
        anchor_mask: ctx.cfg.anchor_mask(),
    };
    let found = hash::anchors(ctx.backend, &h, &file, &extents, size, &hp)?;

    // A stop that arrived while reading must not present the file as
    // scanned-and-done: nothing is counted and no FileDone is sent, so the
    // row stays at status 0 and the next run re-hashes it (its committed
    // anchors survive — the stat is unchanged). Pin:
    // stop_set_during_hashing_stops_before_run_completes.
    if ctx.stop.load(Relaxed) {
        return Ok(());
    }

    ctx.stats.files_scanned.fetch_add(1, Relaxed);
    ctx.stats.bytes_scanned.fetch_add(size, Relaxed);
    ctx.stats.anchors.fetch_add(found.len() as u64, Relaxed);
    ctx.progress.inc(size);

    for anchor in found {
        // Review Focus #1: per-anchor stop check — hashing one file must not
        // run minutes past the Ctrl-C.
        if ctx.stop.load(Relaxed) {
            return Ok(());
        }
        let Some(prev) = ctx.index.insert_or_get(anchor.hash, anchor.loc.clone()) else {
            continue;
        };
        ctx.stats.candidates.fetch_add(1, Relaxed);

        // Источник — тот, кто попал в индекс первым; цель — текущий файл.
        if let Some(pairs) = &ctx.pairs {
            // Blocking send = backpressure. An error means the dedup stage
            // is gone, which only happens after a stop: leave the file
            // un-done (no FileDone), the next run re-hashes it.
            if pairs
                .send(Pair {
                    src: prev,
                    dst: anchor.loc,
                })
                .is_err()
            {
                return Ok(());
            }
        }
    }

    ctx.stores.writer.send(Write::FileDone { id: w.id });
    Ok(())
}

struct DedupCtx<'a, B: FsBackend> {
    backend: &'a B,
    cfg: &'a Config,
    caps: &'a CapsCache,
    stats: &'a Stats,
    stop: &'a AtomicBool,
    planned: &'a PlannedRanges,
}

/// Executes one candidate pair on a dedup worker. It opens both handles
/// itself: the pair may have sat in the channel while either file vanished
/// or changed, so both source and target are verified against what is
/// visible now, and the target's extent map is taken right here, before
/// `already_shared`.
fn try_dedup<B: FsBackend>(ctx: &DedupCtx<B>, pair: &Pair) -> io::Result<()> {
    // При плотной анкеровке множество якорей может лечь внутри одного и
    // того же продублированного региона; каждый из них независимо
    // расширился бы до всего региона. Проверяем это первым делом, чтобы
    // отбросить такой якорь без единого системного вызова.
    if ctx.planned.covers(pair.dst.file.id, pair.dst.offset) {
        return Ok(());
    }

    let src_h = ctx.backend.open_ro(&pair.src.file.path)?;
    if ctx.backend.file_id(&src_h)? != pair.src.file.id {
        ctx.stats.skip(SkipReason::Changed);
        return Ok(());
    }
    let src_size = ctx.backend.size(&src_h)?;

    let dst_h = ctx.backend.open_ro(&pair.dst.file.path)?;
    if ctx.backend.file_id(&dst_h)? != pair.dst.file.id {
        ctx.stats.skip(SkipReason::Changed);
        return Ok(());
    }
    let dst_size = ctx.backend.size(&dst_h)?;

    let mp = MatchParams {
        block_size: ctx.cfg.block_size,
        min_match: ctx.cfg.min_match,
    };
    let Some(m) = matcher::extend_match(
        ctx.backend,
        &src_h,
        &pair.src,
        src_size,
        &dst_h,
        &pair.dst,
        dst_size,
        &mp,
        ctx.stop,
    )?
    else {
        return Ok(());
    };

    // Capabilities are looked up for the target's device: the block size is
    // per-device, and the device may not be any of the probed roots — then
    // it is probed lazily and cached.
    let dst_dir = match pair.dst.file.path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        // A single-component relative path ("a.bin") — probe the current
        // directory (the same concession as `probe_dir` in main).
        _ => Path::new("."),
    };
    let caps = ctx.caps.get(pair.dst.file.id.dev, dst_dir)?;

    let dp = DedupParams {
        block_size: caps.block_size,
        min_match: ctx.cfg.min_match,
    };
    let Some(p) = dedup::plan(&m, &dp) else {
        return Ok(());
    };

    // Две независимые защиты от повторной работы, каждая на своём уровне.
    // `ctx.planned` (проверен выше) не даёт повторно обработать один и тот
    // же участок в рамках текущего прогона — это внутрипроцессное состояние,
    // которое обнуляется при следующем запуске программы. `already_shared`
    // ниже сравнивает физические адреса по FIEMAP и поэтому переживает
    // перезапуск: именно она делает повторный прогон по уже
    // дедуплицированным файлам холостым. The target's extent map is taken
    // right before this check and can still be stale by execute time — due
    // to earlier dedups of the same file within this run, or concurrent
    // writes. Это безопасно: устаревшая карта даёт ложное «не расшарено», и
    // мы просто выполним идемпотентную операцию — от которой теперь
    // дополнительно защищает `ctx.planned`.
    let src_extents = ctx.backend.extents(&src_h)?;
    let dst_extents = ctx.backend.extents(&dst_h)?;
    if dedup::already_shared(
        &src_extents,
        p.src_off,
        &dst_extents,
        p.dst_off,
        p.len,
        caps.block_size,
    ) {
        ctx.stats.already_shared.fetch_add(1, Relaxed);
        // Регион уже физически расшарен — экономить нечего, но следующий
        // якорь того же региона не должен повторять эту же дорогую проверку
        // (полное расширение совпадения плюс FIEMAP), поэтому отмечаем
        // покрытие, не считая его сбережённым.
        ctx.planned.add(m.dst.file.id, p.dst_off, p.len);
        return Ok(());
    }

    ctx.stats.matches.fetch_add(1, Relaxed);

    if ctx.cfg.dry_run {
        let fresh = ctx.planned.add(m.dst.file.id, p.dst_off, p.len);
        if fresh > 0 {
            ctx.stats.dedups.fetch_add(1, Relaxed);
            ctx.stats.bytes_saved.fetch_add(fresh, Relaxed);
        }
        return Ok(());
    }

    // Цель открываем на запись: непривилегированный FIDEDUPERANGE требует
    // либо владения файлом, либо дескриптора, открытого на запись.
    let dst_rw = ctx.backend.open_rw(&m.dst.file.path)?;
    if ctx.backend.file_id(&dst_rw)? != m.dst.file.id {
        ctx.stats.skip(SkipReason::Changed);
        return Ok(());
    }

    let out = dedup::execute(ctx.backend, &src_h, &dst_rw, &p, caps.block_size, ctx.stop)?;

    // Засчитываем в bytes_saved только то, что ядро расшарило фактически, а
    // не то, что было запрошено.
    let fresh = ctx.planned.add(m.dst.file.id, p.dst_off, out.deduped);
    if fresh > 0 {
        ctx.stats.dedups.fetch_add(1, Relaxed);
        ctx.stats.bytes_saved.fetch_add(fresh, Relaxed);
    }

    // Покрытие региона не должно зависеть от того, каким из своих исходов
    // `execute` вернула Ok. Она могла остановиться и без Differs/Unsupported
    // — например, ядро сообщило нулевой или невыровненный частичный прогресс
    // без явной ошибки (это законный исход, см. доккомментарий
    // `FsBackend::dedup`). Не пометив регион покрытым в этом случае, мы
    // оставляем его открытым — тот же квадратичный взрыв, ради устранения
    // которого `execute` был приучен останавливаться на нулевом прогрессе в
    // задаче 10: там никто не спросил, что вызывающий код делает с этим
    // результатом. Помечаем целиком, не начисляя лишнего кредита — он уже
    // начислен выше, и только за фактически расшаренное.
    //
    // Исключение — не Ok, а `?` на самом вызове `execute` выше. Если
    // `backend.dedup` вернёт ошибку не на первом куске плана, накопленный
    // внутри `execute` прогресс теряется вместе с `out`, и весь этот блок —
    // включая начисление `bytes_saved` и разметку покрытия — просто не
    // выполняется: регион остаётся открытым, и следующий якорь того же
    // региона повторит `extend_match` и FIEMAP заново, упершись в ту же
    // ошибку ioctl. Это поведение старше текущей серии правок и не входит в
    // её объём — здесь только зафиксировано как известное исключение.
    if out.deduped < p.len {
        ctx.planned.add(m.dst.file.id, p.dst_off, p.len);
    }

    if out.differs {
        ctx.stats.skip(SkipReason::Differs);
    }
    if out.unsupported {
        ctx.stats.skip(SkipReason::Unsupported);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::fake::{FakeBackend, FakeHandle};
    use crate::core::fs::{Capabilities, DedupOutcome, Extent, ExtentFlags, FIEMAP_EXTENT_LAST};
    use crate::core::walk::WalkEntry;
    use crate::dedup::config::Config;
    use crate::dedup::index::memory::MemoryIndex;
    use crate::dedup::index::sqlite::{PendingClaim, SqliteIndex};
    use crate::dedup::types::{FileId, Location};
    use dashmap::DashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    use std::time::Duration;

    const BS: u32 = 4096;

    fn caps() -> Capabilities {
        Capabilities {
            dedup: true,
            block_size: BS,
        }
    }

    fn cfg(dry_run: bool) -> Config {
        Config {
            roots: vec![PathBuf::from("/")],
            dry_run,
            // jobs = 1 sizes BOTH worker pools: большинство тестов
            // проверяют точные, детерминированные счётчики, а
            // `insert_or_get` резолвит гонки по хешу, а не по файлу — при
            // нескольких потоках два идентичных файла могут расщепить
            // владение блоками и продедупить друг друга в обе стороны
            // (см. `dedup_race_with_multiple_jobs_stays_bounded` ниже,
            // которая намеренно гоняет jobs = 2). In the conveyor `jobs`
            // sizes the hashing pool AND the dedup worker count: a single
            // dedup worker takes pairs in send order, so region coverage
            // stays deterministic.
            jobs: 1,
            // The dedup stage is sized like the hashing stage here, exactly
            // as the conveyor did before `--dedup-jobs` split them apart.
            dedup_jobs: 1,
            block_size: BS,
            // anchor_rate = 1 индексирует каждый блок: тестам нужен
            // детерминизм, а не экономия памяти.
            anchor_rate: 1,
            min_match: BS as u64,
            excludes: vec![],
            one_file_system: false,
            strict: false,
            hashfile: None,
            scan_only: false,
            dedupe_only: false,
        }
    }

    fn cfg_with_jobs(dry_run: bool, jobs: usize) -> Config {
        Config {
            jobs,
            dedup_jobs: jobs,
            ..cfg(dry_run)
        }
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    fn candidates<B: FsBackend>(be: &B, paths: &[(&str, u64)]) -> Vec<WalkEntry> {
        paths
            .iter()
            .map(|(p, ino)| {
                let h = be.open_ro(std::path::Path::new(p)).unwrap();
                WalkEntry {
                    path: PathBuf::from(p),
                    id: FileId { dev: 1, ino: *ino },
                    size: be.size(&h).unwrap(),
                    mtime_ns: 0,
                }
            })
            .collect()
    }

    /// Per-test conveyor rig: a tempdir `Db` + writer wired with the pinned
    /// Task 5 eviction closure (the pending window is pruned strictly after
    /// the commit) + `MemoryIndex` as `&dyn Index` — exactly what
    /// production builds in `main`, except the index implementation.
    struct Rig {
        _dir: tempfile::TempDir,
        db: Arc<Db>,
        writer: Arc<DbWriter>,
        pending: Arc<DashMap<u64, PendingClaim>>,
        index: MemoryIndex,
        epoch: i64,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("h.db")).unwrap());
        let epoch = db.run_epoch_bump().unwrap();
        let pending: Arc<DashMap<u64, PendingClaim>> = Arc::new(DashMap::new());
        let for_writer = Arc::clone(&pending);
        let writer = DbWriter::spawn(
            Arc::clone(&db),
            Box::new(move |batch: &[Write]| {
                for msg in batch {
                    if let Write::Anchor { hash, .. } = msg {
                        for_writer.remove(hash);
                    }
                }
            }),
        );
        Rig {
            _dir: dir,
            db,
            writer,
            pending,
            index: MemoryIndex::new(),
            epoch,
        }
    }

    fn stores(r: &Rig) -> Stores<'_> {
        Stores {
            db: &r.db,
            writer: &r.writer,
            epoch: r.epoch,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drive<B: FsBackend>(
        be: &B,
        r: &Rig,
        cfg: &Config,
        modes: &Modes,
        index: &dyn Index,
        files: Vec<WalkEntry>,
        stats: &Stats,
        stop: &AtomicBool,
    ) {
        // dev 1 is seeded: the FakeBackend world lives on one device, and
        // `get` must never reach a real filesystem probe.
        let seeded = HashMap::from([(1u64, caps())]);
        run(
            be,
            &stores(r),
            cfg,
            modes,
            Arc::new(CapsCache::new(seeded)),
            files.into_iter(),
            index,
            stats,
            stop,
            &(),
        )
        .unwrap();
    }

    /// Бэкенд-дублёр вокруг `FakeBackend`, у которого `dedup()` всегда
    /// сообщает нулевой прогресс (`Deduped(0)`) без `Differs`/`Unsupported` —
    /// именно ту "тихую" комбинацию, которую `dedup::execute` пропускает без
    /// ошибки (см. `execute_stops_when_kernel_reports_zero_progress` в
    /// `stage::dedup`). Нужен, чтобы обнажить баг #2 финального ревью:
    /// `try_dedup` обязан пометить регион покрытым даже тогда, когда
    /// фактически расшарено 0 байт, иначе каждый следующий якорь того же
    /// региона повторяет дорогие `extend_match` + FIEMAP заново.
    struct ZeroProgressBackend {
        inner: FakeBackend,
        dedup_calls: AtomicU32,
    }

    impl ZeroProgressBackend {
        fn new(inner: FakeBackend) -> Self {
            Self {
                inner,
                dedup_calls: AtomicU32::new(0),
            }
        }
    }

    impl FsBackend for ZeroProgressBackend {
        type Handle = FakeHandle;

        fn open_ro(&self, path: &Path) -> io::Result<FakeHandle> {
            self.inner.open_ro(path)
        }

        fn open_rw(&self, path: &Path) -> io::Result<FakeHandle> {
            self.inner.open_rw(path)
        }

        fn file_id(&self, h: &FakeHandle) -> io::Result<FileId> {
            self.inner.file_id(h)
        }

        fn size(&self, h: &FakeHandle) -> io::Result<u64> {
            self.inner.size(h)
        }

        fn extents(&self, h: &FakeHandle) -> io::Result<Vec<Extent>> {
            self.inner.extents(h)
        }

        fn read_at(&self, h: &FakeHandle, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            self.inner.read_at(h, buf, offset)
        }

        fn dedup(
            &self,
            _src: &FakeHandle,
            _src_off: u64,
            _dst: &FakeHandle,
            _dst_off: u64,
            _len: u64,
        ) -> io::Result<DedupOutcome> {
            self.dedup_calls.fetch_add(1, Relaxed);
            Ok(DedupOutcome::Deduped(0))
        }
    }

    #[test]
    fn identical_files_are_deduplicated() {
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data.clone(), FileId { dev: 1, ino: 2 });

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        let ops = be.ops();
        assert!(!ops.is_empty(), "дедуп не выполнен");
        assert_eq!(
            ops.len(),
            1,
            "лишние якоря того же региона должны быть отсеяны без вызова ядра"
        );
        assert_eq!(ops.iter().map(|o| o.len).sum::<u64>(), data.len() as u64);
        assert_eq!(stats.bytes_saved.load(Relaxed), data.len() as u64);
        // Содержимое не изменилось.
        assert_eq!(be.content("/a"), data);
        assert_eq!(be.content("/b"), data);
    }

    #[test]
    fn distinct_files_produce_no_operations() {
        let be = FakeBackend::new();
        be.add_file(
            "/a",
            pattern(1, 32 * BS as usize),
            FileId { dev: 1, ino: 1 },
        );
        be.add_file(
            "/b",
            pattern(200, 32 * BS as usize),
            FileId { dev: 1, ino: 2 },
        );

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        assert!(be.ops().is_empty());
        assert_eq!(stats.bytes_saved.load(Relaxed), 0);
    }

    #[test]
    fn dry_run_changes_nothing_but_reports_savings() {
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data.clone(), FileId { dev: 1, ino: 2 });

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        drive(
            &be,
            &r,
            &cfg(true),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        assert!(be.ops().is_empty(), "сухой прогон не должен ничего менять");
        assert_eq!(stats.bytes_saved.load(Relaxed), data.len() as u64);
    }

    #[test]
    fn dry_run_does_not_double_count_the_same_region() {
        // Три одинаковых файла: второй и третий оба «сэкономят» относительно
        // первого, но каждый байт цели должен быть засчитан ровно один раз.
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        for (i, p) in ["/a", "/b", "/c"].iter().enumerate() {
            be.add_file(
                *p,
                data.clone(),
                FileId {
                    dev: 1,
                    ino: i as u64 + 1,
                },
            );
        }

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2), ("/c", 3)]);
        drive(
            &be,
            &r,
            &cfg(true),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        // Ровно два файла по размеру данных (b и c относительно a): учёт
        // покрытых диапазонов детерминирует итог независимо от того, в
        // каком порядке потоки обработали кандидатов.
        assert_eq!(stats.bytes_saved.load(Relaxed), 2 * data.len() as u64);
    }

    #[test]
    fn already_shared_regions_are_skipped() {
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data.clone(), FileId { dev: 1, ino: 2 });
        // Делаем вид, что оба файла уже указывают на одни физические блоки.
        let shared = vec![Extent {
            logical: 0,
            physical: 1 << 40,
            len: data.len() as u64,
            flags: ExtentFlags(FIEMAP_EXTENT_LAST),
        }];
        be.set_extents("/a", shared.clone());
        be.set_extents("/b", shared);

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        assert!(be.ops().is_empty(), "повторный дедуп уже расшаренного");
        // Ровно одно срабатывание: покрытие региона после первого же
        // попадания должно отсеять оставшиеся 31 якорь без повторной дорогой
        // проверки (расширение совпадения + FIEMAP).
        assert_eq!(stats.already_shared.load(Relaxed), 1);
    }

    #[test]
    fn zero_progress_dedup_still_marks_the_region_covered() {
        // `ZeroProgressBackend::dedup` всегда возвращает `Deduped(0)` без
        // Differs/Unsupported — до фикса `try_dedup` вызывал
        // `planned.add(.., 0)`, который для нулевой длины возвращается сразу
        // же, ничего не помечая (см. `PlannedRanges::add`). Регион оставался
        // непокрытым, и все 32 якоря, приходящиеся на одно и то же
        // 32-блочное совпадение (anchor_rate = 1 в `cfg()`), заново вызывали
        // extend_match + FIEMAP + dedup(). После фикса регион помечается
        // целиком независимо от того, сколько байт реально расшарено, и
        // dedup() должен позваться ровно один раз.
        let data = pattern(1, 32 * BS as usize);
        let inner = FakeBackend::new();
        inner.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        inner.add_file("/b", data, FileId { dev: 1, ino: 2 });
        let be = ZeroProgressBackend::new(inner);

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        // Ничего фактически не расшарено — кредит только за реальную работу.
        assert_eq!(stats.bytes_saved.load(Relaxed), 0);
        assert_eq!(
            be.dedup_calls.load(Relaxed),
            1,
            "непокрытый регион после нулевого прогресса заставил повторные \
             якоря того же региона снова звать dedup()"
        );
    }

    #[test]
    fn stop_flag_aborts_the_run() {
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data, FileId { dev: 1, ino: 2 });

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(true); // stopped before the start
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        assert!(be.ops().is_empty());
        assert_eq!(stats.files_scanned.load(Relaxed), 0);
    }

    #[test]
    fn dedup_race_with_multiple_jobs_stays_bounded() {
        // `insert_or_get` резолвит гонки по хешу, а не по файлу: с несколькими
        // потоками два идентичных файла могут расщепить владение блоками
        // между собой и продедупить друг друга в обе стороны — `PlannedRanges`
        // это не предотвращает, поскольку для каждого из файлов это законное
        // первое попадание в роли цели. Здесь нет точного детерминированного
        // числа, но какой бы ни была раскладка гонки, итог не может превысить
        // экономию по объёму двух файлов относительно третьего.
        // jobs = 2 in the conveyor means two hashing workers AND two dedup
        // workers — the pair-level race layout is exercised for real.
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        for (i, p) in ["/a", "/b", "/c"].iter().enumerate() {
            be.add_file(
                *p,
                data.clone(),
                FileId {
                    dev: 1,
                    ino: i as u64 + 1,
                },
            );
        }

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2), ("/c", 3)]);
        drive(
            &be,
            &r,
            &cfg_with_jobs(true, 2),
            &Modes::default(),
            &r.index,
            cands,
            &stats,
            &stop,
        );

        assert!(
            stats.bytes_saved.load(Relaxed) <= 2 * data.len() as u64,
            "экономия завышена: {}",
            stats.bytes_saved.load(Relaxed)
        );
    }

    #[test]
    fn scan_only_commits_anchors_but_never_dedups() {
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data.clone(), FileId { dev: 1, ino: 2 });

        let r = rig();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes {
                scan_only: true,
                ..Modes::default()
            },
            &r.index,
            cands,
            &stats,
            &stop,
        );

        assert!(be.ops().is_empty(), "scan-only must not dedup");
        assert!(stats.anchors.load(Relaxed) > 0, "anchors must be committed");
    }

    /// Three identical files. Route A: one fused run. Route B: scan-only
    /// (anchors committed, nothing deduplicated) followed by dedupe-only
    /// (pairs derived from the committed anchors). The SQL matcher must
    /// reconstruct the same pairs, so both routes converge on the same
    /// number of dedup operations and the same savings. The `SqliteIndex` is
    /// load-bearing here: unlike the `MemoryIndex` it commits anchor rows —
    /// the matcher's only input.
    #[test]
    fn dedupe_only_matches_fused_outcome() {
        let data_len = 32 * BS as usize;
        let three_files = || {
            let data = pattern(1, data_len);
            let be = FakeBackend::new();
            for (i, p) in ["/a", "/b", "/c"].iter().enumerate() {
                be.add_file(
                    *p,
                    data.clone(),
                    FileId {
                        dev: 1,
                        ino: i as u64 + 1,
                    },
                );
            }
            be
        };

        // Route A: fused.
        let be = three_files();
        let r = rig();
        let fused = {
            let stats = Stats::new();
            let stop = AtomicBool::new(false);
            let ix = SqliteIndex::new(
                Arc::clone(&r.db),
                Arc::clone(&r.writer),
                Arc::clone(&r.pending),
            )
            .unwrap();
            let cands = candidates(&be, &[("/a", 1), ("/b", 2), ("/c", 3)]);
            drive(
                &be,
                &r,
                &cfg(false),
                &Modes::default(),
                &ix,
                cands,
                &stats,
                &stop,
            );
            (
                be.ops().len(),
                stats.dedups.load(Relaxed),
                stats.bytes_saved.load(Relaxed),
            )
        };
        assert_eq!(fused.0, 2, "fused: one op per non-owner file");
        assert_eq!(fused.2, 2 * data_len as u64, "fused savings");

        // Route B: scan-only, then dedupe-only over the same hashfile. The
        // empty walk input is the point: nothing is hashed, pairs come from
        // the database.
        let be = three_files();
        let r = rig();
        let phased = {
            let stats = Stats::new();
            let stop = AtomicBool::new(false);
            let ix = SqliteIndex::new(
                Arc::clone(&r.db),
                Arc::clone(&r.writer),
                Arc::clone(&r.pending),
            )
            .unwrap();
            let cands = candidates(&be, &[("/a", 1), ("/b", 2), ("/c", 3)]);
            drive(
                &be,
                &r,
                &cfg(false),
                &Modes {
                    scan_only: true,
                    ..Modes::default()
                },
                &ix,
                cands,
                &stats,
                &stop,
            );
            assert!(be.ops().is_empty(), "scan-only must not dedup");
            drive(
                &be,
                &r,
                &cfg(false),
                &Modes {
                    dedupe_only: true,
                    ..Modes::default()
                },
                &ix,
                Vec::new(),
                &stats,
                &stop,
            );
            (
                be.ops().len(),
                stats.dedups.load(Relaxed),
                stats.bytes_saved.load(Relaxed),
            )
        };

        assert_eq!(
            fused, phased,
            "scan-only + dedupe-only must equal one fused run"
        );
    }

    /// Backend double: the very first `read_at` arms the stop flag,
    /// simulating a Ctrl-C in the middle of reading a file.
    struct StopMidFile<B> {
        inner: B,
        stop: Arc<AtomicBool>,
    }

    impl<B: FsBackend> FsBackend for StopMidFile<B> {
        type Handle = B::Handle;

        fn open_ro(&self, path: &Path) -> io::Result<B::Handle> {
            self.inner.open_ro(path)
        }

        fn open_rw(&self, path: &Path) -> io::Result<B::Handle> {
            self.inner.open_rw(path)
        }

        fn file_id(&self, h: &B::Handle) -> io::Result<FileId> {
            self.inner.file_id(h)
        }

        fn size(&self, h: &B::Handle) -> io::Result<u64> {
            self.inner.size(h)
        }

        fn extents(&self, h: &B::Handle) -> io::Result<Vec<Extent>> {
            self.inner.extents(h)
        }

        fn read_at(&self, h: &B::Handle, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            self.stop.store(true, Relaxed);
            self.inner.read_at(h, buf, offset)
        }

        fn dedup(
            &self,
            src: &B::Handle,
            src_off: u64,
            dst: &B::Handle,
            dst_off: u64,
            len: u64,
        ) -> io::Result<DedupOutcome> {
            self.inner.dedup(src, src_off, dst, dst_off, len)
        }
    }

    #[test]
    fn stop_set_during_hashing_stops_before_run_completes() {
        // One 8 MiB file (2048 blocks, anchor_rate = 1); the very first
        // `read_at` arms stop mid-file. The run must return promptly (no
        // hang in the anchor loop), the file must not be reported as
        // scanned, and its row must not be reported as done.
        let data = pattern(1, 8 << 20);
        let inner = FakeBackend::new();
        inner.add_file("/big", data, FileId { dev: 1, ino: 1 });
        let stop = Arc::new(AtomicBool::new(false));
        let be = StopMidFile {
            inner,
            stop: Arc::clone(&stop),
        };

        let r = rig();
        let stats = Stats::new();
        let cands = candidates(&be, &[("/big", 1)]);
        let c = cfg(false);
        let modes = Modes::default();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let seeded = HashMap::from([(1u64, caps())]);
                run(
                    &be,
                    &stores(&r),
                    &c,
                    &modes,
                    Arc::new(CapsCache::new(seeded)),
                    cands.into_iter(),
                    &r.index,
                    &stats,
                    &stop,
                    &(),
                )
                .unwrap();
                done_tx.send(()).unwrap();
            });
            // Generous timeout: a hung anchor loop must fail the test
            // with a clear diagnosis, not silently eat the CI budget.
            let done = done_rx.recv_timeout(Duration::from_secs(30));
            assert!(
                done.is_ok(),
                "the run hung instead of honouring the mid-file stop"
            );
        });

        assert_eq!(
            stats.files_scanned.load(Relaxed),
            0,
            "stop observed inside the first file's read loop must keep it uncounted"
        );
        assert_eq!(stats.bytes_scanned.load(Relaxed), 0);
        assert!(
            be.inner.ops().is_empty(),
            "nothing may reach dedup after a stop"
        );
        // The row stays at status 0 (EnsureFile recorded, FileDone not):
        // the next run must re-hash the file rather than trust a "done"
        // that never happened.
        let st = r.db.lookup(FileId { dev: 1, ino: 1 }).unwrap().unwrap();
        assert_eq!(st.status, 0, "a stopped file must not be marked done");
    }

    /// Index wrapper that arms the stop flag on the first `insert_or_get`:
    /// the only way to reach the anchor loop with stop already armed
    /// mid-file. The read-time wrapper (`StopMidFile`) arms it before the
    /// loop ever runs, so it cannot tell a missing per-anchor check from a
    /// present one.
    struct StopOnFirstClaim {
        inner: MemoryIndex,
        stop: Arc<AtomicBool>,
    }

    impl Index for StopOnFirstClaim {
        fn insert_or_get(&self, hash: u64, loc: Location) -> Option<Location> {
            // The first claim stays legitimate; everything after it must
            // stop before it can claim or pair.
            let prev = self.inner.insert_or_get(hash, loc);
            self.stop.store(true, Relaxed);
            prev
        }

        fn len(&self) -> usize {
            self.inner.len()
        }
    }

    #[test]
    fn stop_armed_inside_the_anchor_loop_stops_before_the_next_anchor() {
        // The per-anchor stop check is load-bearing: once stop is armed
        // inside the anchor loop, no further anchor may be claimed or
        // paired. The file's first two blocks are identical, so its second
        // anchor WOULD pair against the first (candidates == 1) if the
        // check went missing. ops stay empty either way — with
        // drain-on-stop the dedup workers discard post-stop pairs — which
        // is exactly why `candidates` is the asserted flip.
        let mut data = pattern(7, BS as usize);
        let block = data.clone();
        data.extend_from_slice(&block); // block 1 duplicates block 0
        data.extend(pattern(9, 6 * BS as usize));
        let be = FakeBackend::new();
        be.add_file("/dup", data, FileId { dev: 1, ino: 1 });

        let r = rig();
        let stats = Stats::new();
        let stop = Arc::new(AtomicBool::new(false));
        let ix = StopOnFirstClaim {
            inner: MemoryIndex::new(),
            stop: Arc::clone(&stop),
        };
        let cands = candidates(&be, &[("/dup", 1)]);
        let c = cfg(false);

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let seeded = HashMap::from([(1u64, caps())]);
                run(
                    &be,
                    &stores(&r),
                    &c,
                    &Modes::default(),
                    Arc::new(CapsCache::new(seeded)),
                    cands.into_iter(),
                    &ix,
                    &stats,
                    &stop,
                    &(),
                )
                .unwrap();
                done_tx.send(()).unwrap();
            });
            // Generous timeout: a run that keeps claiming or pairing past
            // the armed stop must fail here with a clear diagnosis.
            let done = done_rx.recv_timeout(Duration::from_secs(30));
            assert!(
                done.is_ok(),
                "the run hung after a stop armed inside the anchor loop"
            );
        });

        assert_eq!(
            stats.candidates.load(Relaxed),
            0,
            "no anchor after the first claim may pair"
        );
        assert!(be.ops().is_empty(), "no post-stop pair may execute");
        assert_eq!(
            stats.files_scanned.load(Relaxed),
            1,
            "the file was scanned before the stop armed"
        );
    }

    fn warm_entry(ino: u64, path: &str) -> WalkEntry {
        WalkEntry {
            path: PathBuf::from(path),
            id: FileId { dev: 1, ino },
            size: 100,
            mtime_ns: 5,
        }
    }

    /// Seeding for the purge tests: file A (ino 1) is stamped as seen by
    /// this run, file B (ino 2) keeps last run's stamp (DEFAULT 0) plus one
    /// committed anchor. A's warm path opens no files, so no real file
    /// needs to exist behind "/warm-a".
    fn seeded_purge_rig() -> Rig {
        let r = rig();
        let ida = FileId { dev: 1, ino: 1 };
        let idb = FileId { dev: 1, ino: 2 };
        r.db.upsert_file(ida, "/warm-a", 100, 5, 1).unwrap();
        r.writer.send(Write::TagSeen {
            id: ida,
            epoch: r.epoch,
        });
        r.db.upsert_file(idb, "/gone-b", 100, 5, 1).unwrap();
        r.writer.send(Write::Anchor {
            hash: 7,
            id: idb,
            path: "/gone-b".into(),
            offset: 0,
        });
        r.writer.flush();
        r
    }

    #[test]
    fn completed_walk_purges_entries_not_seen_this_run() {
        let r = seeded_purge_rig();
        let ida = FileId { dev: 1, ino: 1 };
        let idb = FileId { dev: 1, ino: 2 };

        // Anchor counts go through the real index, not raw SQL: the
        // cascade removes both rows and anchors in one purge.
        let ix = SqliteIndex::new(
            Arc::clone(&r.db),
            Arc::clone(&r.writer),
            Arc::clone(&r.pending),
        )
        .unwrap();
        assert_eq!(ix.len(), 1, "B's anchor is committed before the run");

        let be = FakeBackend::new();
        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes::default(),
            &ix,
            vec![warm_entry(1, "/warm-a")],
            &stats,
            &stop,
        );

        assert!(r.db.lookup(ida).unwrap().is_some(), "seen file survives");
        assert!(
            r.db.lookup(idb).unwrap().is_none(),
            "a completed walk purges what it disproved"
        );
        assert_eq!(ix.len(), 0, "the purge cascades the purged file's anchors");
        assert_eq!(
            stats.files_scanned.load(Relaxed),
            0,
            "warm path hashes nothing"
        );
    }

    #[test]
    fn interrupted_walk_does_not_purge() {
        // Same seeding, but the walk is stopped before the first file.
        // Purging there would make the next run re-hash everything the
        // walk never got to see — exactly what makes resume useless.
        let r = seeded_purge_rig();
        let ida = FileId { dev: 1, ino: 1 };
        let idb = FileId { dev: 1, ino: 2 };

        let ix = SqliteIndex::new(
            Arc::clone(&r.db),
            Arc::clone(&r.writer),
            Arc::clone(&r.pending),
        )
        .unwrap();

        let be = FakeBackend::new();
        let stats = Stats::new();
        let stop = AtomicBool::new(true); // stopped before the walk starts
        drive(
            &be,
            &r,
            &cfg(false),
            &Modes::default(),
            &ix,
            vec![warm_entry(1, "/warm-a")],
            &stats,
            &stop,
        );

        assert!(r.db.lookup(ida).unwrap().is_some());
        assert!(
            r.db.lookup(idb).unwrap().is_some(),
            "an interrupted walk must not purge"
        );
        assert_eq!(ix.len(), 1, "B's anchor survives together with its row");
        assert_eq!(stats.files_scanned.load(Relaxed), 0);
    }
}
