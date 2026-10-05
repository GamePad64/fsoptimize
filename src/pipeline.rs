use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use rayon::prelude::*;

use crate::config::Config;
use fs_core::fs::{Capabilities, Extent, FsBackend};
use crate::index::memory::MemoryIndex;
use crate::index::Index;
use crate::report::{Progress, SkipReason, Stats};
use crate::stage::dedup::{self, DedupParams, PlannedRanges};
use crate::stage::hash::{self, HashParams};
use crate::stage::matcher::{self, MatchParams};
use fs_core::walk::WalkEntry;
use crate::types::{FileRef, Location};

/// Вариант A: параллелизм по файлам, дедуп выполняется на месте.
///
/// Стадии в `crate::stage` ничего не знают об этом модуле — вся оркестрация
/// сосредоточена здесь, чтобы переход на акторный конвейер потребовал
/// переписать только этот файл.
pub fn run<B: FsBackend, P: Progress>(
    backend: &B,
    cfg: &Config,
    caps: &Capabilities,
    candidates: &[WalkEntry],
    stats: &Stats,
    stop: &AtomicBool,
    progress: &P,
) -> anyhow::Result<()> {
    // Дедуп между устройствами невозможен, поэтому индекс — свой на каждое.
    let devs: HashSet<u64> = candidates.iter().map(|c| c.id.dev).collect();
    let indices: HashMap<u64, MemoryIndex> =
        devs.into_iter().map(|d| (d, MemoryIndex::new())).collect();
    let planned = PlannedRanges::new();

    let ctx = Ctx {
        backend,
        cfg,
        caps,
        stats,
        stop,
        progress,
        indices: &indices,
        planned: &planned,
    };

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(cfg.jobs.max(1))
        .build()?;

    pool.install(|| {
        candidates.par_iter().for_each(|c| {
            if ctx.stop.load(Relaxed) {
                return;
            }
            if let Err(e) = process_file(&ctx, c) {
                tracing::warn!(path = %c.path.display(), error = %e, "file skipped");
                ctx.stats.skip(Stats::classify(&e));
            }
        });
    });

    Ok(())
}

struct Ctx<'a, B: FsBackend, P: Progress> {
    backend: &'a B,
    cfg: &'a Config,
    caps: &'a Capabilities,
    stats: &'a Stats,
    stop: &'a AtomicBool,
    progress: &'a P,
    indices: &'a HashMap<u64, MemoryIndex>,
    planned: &'a PlannedRanges,
}

fn process_file<B: FsBackend, P: Progress>(ctx: &Ctx<'_, B, P>, c: &WalkEntry) -> io::Result<()> {
    let h = ctx.backend.open_ro(&c.path)?;

    // Между обходом и открытием файл могли переименовать или подменить.
    // Путь ненадёжен, идентичность проверяем по dev/ino.
    if ctx.backend.file_id(&h)? != c.id {
        ctx.stats.skip(SkipReason::Changed);
        return Ok(());
    }

    let size = ctx.backend.size(&h)?;
    let extents = ctx.backend.extents(&h)?;
    let file = FileRef::new(c.id, c.path.clone());

    let hp = HashParams {
        block_size: ctx.cfg.block_size,
        anchor_mask: ctx.cfg.anchor_mask(),
    };
    let found = hash::anchors(ctx.backend, &h, &file, &extents, size, &hp)?;

    ctx.stats.files_scanned.fetch_add(1, Relaxed);
    ctx.stats.bytes_scanned.fetch_add(size, Relaxed);
    ctx.stats.anchors.fetch_add(found.len() as u64, Relaxed);
    ctx.progress.inc(size);

    let index = &ctx.indices[&c.id.dev];

    for anchor in found {
        if ctx.stop.load(Relaxed) {
            break;
        }
        let Some(prev) = index.insert_or_get(anchor.hash, anchor.loc.clone()) else {
            continue;
        };
        ctx.stats.candidates.fetch_add(1, Relaxed);

        // Источник — тот, кто попал в индекс первым; цель — текущий файл.
        if let Err(e) = try_dedup(ctx, &prev, &anchor.loc, &h, size, &extents) {
            tracing::warn!(error = %e, "dedup attempt failed");
            ctx.stats.skip(Stats::classify(&e));
        }
    }

    Ok(())
}

fn try_dedup<B: FsBackend, P: Progress>(
    ctx: &Ctx<'_, B, P>,
    src: &Location,
    dst: &Location,
    dst_h: &B::Handle,
    dst_size: u64,
    dst_extents: &[Extent],
) -> io::Result<()> {
    // При плотной анкеровке множество якорей может лечь внутри одного и
    // того же продублированного региона; каждый из них независимо
    // расширился бы до всего региона. Проверяем это первым делом, чтобы
    // отбросить такой якорь без единого системного вызова.
    if ctx.planned.covers(dst.file.id, dst.offset) {
        return Ok(());
    }

    let src_h = ctx.backend.open_ro(&src.file.path)?;
    if ctx.backend.file_id(&src_h)? != src.file.id {
        ctx.stats.skip(SkipReason::Changed);
        return Ok(());
    }
    let src_size = ctx.backend.size(&src_h)?;

    let mp = MatchParams {
        block_size: ctx.cfg.block_size,
        min_match: ctx.cfg.min_match,
    };
    let Some(m) = matcher::extend_match(
        ctx.backend,
        &src_h,
        src,
        src_size,
        dst_h,
        dst,
        dst_size,
        &mp,
        ctx.stop,
    )?
    else {
        return Ok(());
    };

    let dp = DedupParams {
        block_size: ctx.caps.block_size,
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
    // дедуплицированным файлам холостым. Карта экстентов цели снята до
    // начала прогона и может устареть после предыдущих дедупов этого же
    // файла. Это безопасно: устаревшая карта даёт ложное «не расшарено», и
    // мы просто выполним идемпотентную операцию — от которой теперь
    // дополнительно защищает `ctx.planned`.
    let src_extents = ctx.backend.extents(&src_h)?;
    if dedup::already_shared(
        &src_extents,
        p.src_off,
        dst_extents,
        p.dst_off,
        p.len,
        ctx.caps.block_size,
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

    let out = dedup::execute(
        ctx.backend,
        &src_h,
        &dst_rw,
        &p,
        ctx.caps.block_size,
        ctx.stop,
    )?;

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
    use crate::config::Config;
    use fs_core::fs::fake::{FakeBackend, FakeHandle};
    use fs_core::fs::{ffi, Capabilities, DedupOutcome, Extent, ExtentFlags};
    use fs_core::walk::WalkEntry;
    use crate::types::FileId;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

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
            // jobs = 1: большинство тестов проверяют точные, детерминированные
            // счётчики, а `insert_or_get` резолвит гонки по хешу, а не по
            // файлу — при нескольких потоках два идентичных файла могут
            // расщепить владение блоками и продедупить друг друга в обе
            // стороны (см. `dedup_race_with_multiple_jobs_stays_bounded`
            // ниже, которая намеренно гоняет jobs = 2).
            jobs: 1,
            block_size: BS,
            // anchor_rate = 1 индексирует каждый блок: тестам нужен
            // детерминизм, а не экономия памяти.
            anchor_rate: 1,
            min_match: BS as u64,
            excludes: vec![],
            one_file_system: false,
            strict: false,
        }
    }

    fn cfg_with_jobs(dry_run: bool, jobs: usize) -> Config {
        Config {
            jobs,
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

        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        run(&be, &cfg(false), &caps(), &cands, &stats, &stop, &()).unwrap();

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

        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        run(&be, &cfg(false), &caps(), &cands, &stats, &stop, &()).unwrap();

        assert!(be.ops().is_empty());
        assert_eq!(stats.bytes_saved.load(Relaxed), 0);
    }

    #[test]
    fn dry_run_changes_nothing_but_reports_savings() {
        let data = pattern(1, 32 * BS as usize);
        let be = FakeBackend::new();
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data.clone(), FileId { dev: 1, ino: 2 });

        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        run(&be, &cfg(true), &caps(), &cands, &stats, &stop, &()).unwrap();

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

        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2), ("/c", 3)]);
        run(&be, &cfg(true), &caps(), &cands, &stats, &stop, &()).unwrap();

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
            flags: ExtentFlags(ffi::FIEMAP_EXTENT_LAST),
        }];
        be.set_extents("/a", shared.clone());
        be.set_extents("/b", shared);

        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        run(&be, &cfg(false), &caps(), &cands, &stats, &stop, &()).unwrap();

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

        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        run(&be, &cfg(false), &caps(), &cands, &stats, &stop, &()).unwrap();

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

        let stats = Stats::new();
        let stop = AtomicBool::new(true); // остановлено ещё до старта
        let cands = candidates(&be, &[("/a", 1), ("/b", 2)]);
        run(&be, &cfg(false), &caps(), &cands, &stats, &stop, &()).unwrap();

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

        let stats = Stats::new();
        let stop = AtomicBool::new(false);
        let cands = candidates(&be, &[("/a", 1), ("/b", 2), ("/c", 3)]);
        run(
            &be,
            &cfg_with_jobs(true, 2),
            &caps(),
            &cands,
            &stats,
            &stop,
            &(),
        )
        .unwrap();

        assert!(
            stats.bytes_saved.load(Relaxed) <= 2 * data.len() as u64,
            "экономия завышена: {}",
            stats.bytes_saved.load(Relaxed)
        );
    }
}
