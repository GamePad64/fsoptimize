use std::collections::HashMap;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::core::fs::{DedupOutcome, Extent, FsBackend};
use crate::dedup::types::{FileId, Match};

/// Потолок длины одного вызова FIDEDUPERANGE. Ядро само режет длинные
/// запросы, но явное разбиение делает прогресс наблюдаемым и позволяет
/// проверять флаг остановки между кусками.
pub const MAX_DEDUP_CHUNK: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct DedupParams {
    pub block_size: u32,
    pub min_match: u64,
}

/// Выровненный диапазон, готовый к передаче в ядро.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub src_off: u64,
    pub dst_off: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecOutcome {
    pub deduped: u64,
    pub differs: bool,
    pub unsupported: bool,
}

/// Приводит найденное совпадение к требованиям FIDEDUPERANGE.
pub fn plan(m: &Match, params: &DedupParams) -> Option<Plan> {
    let bs = params.block_size as u64;
    // Округление длины ниже (`& !(bs - 1)`) — это маскирование битов и
    // корректно только для степени двойки. У всех реальных ФС размер блока
    // ею является, а `probe` отвергает файловые системы, для которых это не
    // так, но здесь предположение стоит зафиксировать явно.
    debug_assert!(
        bs.is_power_of_two(),
        "block_size обязан быть степенью двойки"
    );
    let residue = m.src.offset % bs;

    // Оба смещения сдвигаются на одну величину, поэтому выровнять их
    // одновременно можно только при равных остатках.
    if residue != m.dst.offset % bs {
        return None;
    }

    let head = (bs - residue) % bs;
    if head >= m.len {
        return None;
    }
    let len = (m.len - head) & !(bs - 1);
    if len < params.min_match {
        return None;
    }

    Some(Plan {
        src_off: m.src.offset + head,
        dst_off: m.dst.offset + head,
        len,
    })
}

/// Физический адрес, соответствующий логическому смещению.
fn phys_at(extents: &[Extent], off: u64) -> Option<u64> {
    extents
        .iter()
        .find(|e| off >= e.logical && off < e.logical.saturating_add(e.len))
        .map(|e| e.physical.saturating_add(off - e.logical))
}

/// Указывают ли оба диапазона уже на одни и те же физические блоки.
///
/// Это единственный дешёвый способ не тратить работу на то, что уже
/// дедуплицировано: без root обратного маппинга у нас нет, но сравнить
/// физические адреса из FIEMAP мы можем.
///
/// Гарантия здесь не в том, что означает `fe_physical` — на сжатом экстенте
/// (флаг `FIEMAP_EXTENT_ENCODED`) это внутреннее представление ядра, а не
/// «физический адрес» в обычном понимании. Гарантия в **симметрии**: к
/// обеим сторонам применяется одна и та же формула, и сравнение даёт верный
/// ответ ровно тогда, когда карты экстентов обеих сторон устроены
/// одинаково, — а это именно то состояние, которое создаёт успешный дедуп.
/// На btrfs `FIDEDUPERANGE` копирует file-extent item, и после этого оба
/// файла получают идентичные `disk_bytenr` и смещение внутри экстента,
/// сжатые они или нет. Проверено вручную на каталоге с `chattr +c`:
/// повторный прогон по уже дедуплицированным сжатым данным даёт `already
/// shared: 1, deduped: 0` — идемпотентность держится и там.
///
/// Ошибиться эта проверка может на дублях, сдвинутых блоками внутри сжатых
/// данных, или когда экстенты по двум сторонам разбиты по-разному. Цена
/// промаха в обе стороны безопасна: ложноотрицательный результат стоит
/// одного лишнего, но идемпотентного вызова ядра; ложноположительный —
/// пропущенной возможности дедупа. Ни один не может повредить данные: к
/// моменту вызова этой функции `extend_match` уже сверил байты диапазона, а
/// решение ниже — только звать ли ядро, которое сверит их ещё раз само.
pub fn already_shared(
    src_ex: &[Extent],
    src_off: u64,
    dst_ex: &[Extent],
    dst_off: u64,
    len: u64,
    block_size: u32,
) -> bool {
    let bs = block_size as u64;
    let mut off = 0;
    while off < len {
        match (
            phys_at(src_ex, src_off + off),
            phys_at(dst_ex, dst_off + off),
        ) {
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
        off += bs;
    }
    true
}

/// Выполняет план, разбивая его на куски не длиннее `MAX_DEDUP_CHUNK`.
///
/// `stop` проверяется между кусками, а не только между файлами или
/// якорями: один якорь на паре многогигабайтных дублей может дать план в
/// тысячи кусков, и без этой проверки прерывание ждало бы, пока весь план
/// не будет выполнен. Остановка на `stop` — не ошибка: функция просто
/// возвращает то, что успела сделать, как и при нулевом прогрессе от ядра.
pub fn execute<B: FsBackend>(
    backend: &B,
    src_h: &B::Handle,
    dst_h: &B::Handle,
    p: &Plan,
    block_size: u32,
    stop: &AtomicBool,
) -> io::Result<ExecOutcome> {
    let bs = block_size as u64;
    let mut out = ExecOutcome::default();
    let mut done = 0u64;

    while done < p.len {
        if stop.load(Relaxed) {
            break;
        }
        let want = (p.len - done).min(MAX_DEDUP_CHUNK);
        match backend.dedup(src_h, p.src_off + done, dst_h, p.dst_off + done, want)? {
            DedupOutcome::Deduped(n) => {
                out.deduped += n;
                done += n;
                // Ядро вправе расшарить меньше запрошенного. Если остаток
                // перестал быть блочно-выровненным, продолжать нельзя —
                // следующий вызов вернул бы EINVAL.
                if n == 0 || !done.is_multiple_of(bs) {
                    break;
                }
            }
            DedupOutcome::Differs => {
                out.differs = true;
                break;
            }
            DedupOutcome::Unsupported => {
                out.unsupported = true;
                break;
            }
        }
    }

    Ok(out)
}

/// Учёт уже запланированных или выполненных в рамках текущего прогона
/// диапазонов файла-цели.
///
/// В `--dry-run` без него оценка экономии завышается: ничего реально не
/// расшаривается, поэтому один и тот же участок файла-цели может стать
/// кандидатом многократно и быть засчитан несколько раз. В боевом режиме он
/// же не даёт повторно обрабатывать один участок: при плотной анкеровке
/// (низкий `anchor_rate`) внутри одного продублированного региона попадает
/// много якорей, и каждый независимо расширяется до всего региона — без
/// этого учёта каждый такой якорь заново читал бы файлы и звал ядро.
#[derive(Default)]
pub struct PlannedRanges {
    inner: Mutex<HashMap<FileId, Vec<(u64, u64)>>>,
}

impl PlannedRanges {
    pub fn new() -> Self {
        Self::default()
    }

    /// Регистрирует диапазон-цель и возвращает, сколько его байт ещё не
    /// были запланированы раньше.
    pub fn add(&self, file: FileId, start: u64, len: u64) -> u64 {
        if len == 0 {
            return 0;
        }
        let end = start + len;
        let mut guard = self.inner.lock().unwrap();
        let ranges = guard.entry(file).or_default();

        let overlap: u64 = ranges
            .iter()
            .map(|&(s, e)| {
                let lo = s.max(start);
                let hi = e.min(end);
                hi.saturating_sub(lo)
            })
            .sum();

        ranges.push((start, end));
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for &(s, e) in ranges.iter() {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        *ranges = merged;

        len - overlap
    }

    /// Покрыт ли уже этот байт цели ранее выполненной или запланированной операцией.
    pub fn covers(&self, file: FileId, offset: u64) -> bool {
        let guard = self.inner.lock().unwrap();
        match guard.get(&file) {
            Some(ranges) => ranges.iter().any(|&(s, e)| offset >= s && offset < e),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::fake::FakeBackend;
    use crate::core::fs::{ExtentFlags, FIEMAP_EXTENT_LAST, FsBackend};
    use crate::dedup::types::{FileId, FileRef, Location, Match};

    const BS: u32 = 4096;

    fn params(min_match: u64) -> DedupParams {
        DedupParams {
            block_size: BS,
            min_match,
        }
    }

    fn m(src_off: u64, dst_off: u64, len: u64) -> Match {
        let a = FileId { dev: 1, ino: 1 };
        let b = FileId { dev: 1, ino: 2 };
        Match {
            src: Location {
                file: FileRef::new(a, "/a"),
                offset: src_off,
            },
            dst: Location {
                file: FileRef::new(b, "/b"),
                offset: dst_off,
            },
            len,
        }
    }

    fn ext(logical: u64, physical: u64, len: u64) -> Extent {
        Extent {
            logical,
            physical,
            len,
            flags: ExtentFlags(FIEMAP_EXTENT_LAST),
        }
    }

    /// Флаг остановки, который никогда не взводится — для тестов, которым
    /// прерывание не интересно.
    fn no_stop() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn aligned_match_passes_through_unchanged() {
        let p = plan(&m(0, 8192, 65536), &params(4096)).unwrap();
        assert_eq!(
            p,
            Plan {
                src_off: 0,
                dst_off: 8192,
                len: 65536
            }
        );
    }

    #[test]
    fn unaligned_start_is_trimmed_on_both_sides_equally() {
        // Оба смещения дают остаток 100, значит сдвиг на 3996 выравнивает оба.
        let p = plan(&m(100, 4096 + 100, 65536), &params(4096)).unwrap();
        assert_eq!(p.src_off, 4096);
        assert_eq!(p.dst_off, 8192);
        assert_eq!(p.len % 4096, 0);
        assert_eq!(p.len, 61440);
    }

    #[test]
    fn mismatched_residues_are_rejected() {
        // Такого не должно возникать, но чистая функция обязана защищаться.
        assert!(plan(&m(100, 200, 1 << 20), &params(4096)).is_none());
    }

    #[test]
    fn tail_shorter_than_a_block_is_dropped() {
        let p = plan(&m(0, 4096, 4096 + 100), &params(4096)).unwrap();
        assert_eq!(p.len, 4096);
    }

    #[test]
    fn result_shorter_than_min_match_is_rejected() {
        assert!(plan(&m(0, 4096, 8192), &params(65536)).is_none());
        assert!(plan(&m(100, 4196, 4096), &params(4096)).is_none());
    }

    #[test]
    fn already_shared_detects_identical_physical_layout() {
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(0, 1 << 30, 1 << 20)];
        assert!(already_shared(&a, 0, &b, 0, 1 << 20, BS));
    }

    #[test]
    fn already_shared_is_false_for_distinct_extents() {
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(0, 2 << 30, 1 << 20)];
        assert!(!already_shared(&a, 0, &b, 0, 1 << 20, BS));
    }

    #[test]
    fn already_shared_is_false_when_only_a_prefix_matches() {
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(0, 1 << 30, 1 << 19), ext(1 << 19, 3 << 30, 1 << 19)];
        assert!(!already_shared(&a, 0, &b, 0, 1 << 20, BS));
    }

    #[test]
    fn already_shared_handles_shifted_offsets() {
        // Один и тот же физический блок, но на разных логических смещениях.
        let a = vec![ext(0, 1 << 30, 1 << 20)];
        let b = vec![ext(1 << 20, 1 << 30, 1 << 20)];
        assert!(already_shared(&a, 0, &b, 1 << 20, 1 << 20, BS));
    }

    #[test]
    fn execute_splits_long_ranges_into_chunks() {
        let be = FakeBackend::new();
        let len = 40 * 1024 * 1024u64; // 40 МиБ — больше MAX_DEDUP_CHUNK
        let data = vec![0x5Au8; len as usize];
        be.add_file("/a", data.clone(), FileId { dev: 1, ino: 1 });
        be.add_file("/b", data, FileId { dev: 1, ino: 2 });

        let ha = be.open_ro(std::path::Path::new("/a")).unwrap();
        let hb = be.open_rw(std::path::Path::new("/b")).unwrap();
        let p = Plan {
            src_off: 0,
            dst_off: 0,
            len,
        };

        let out = execute(&be, &ha, &hb, &p, BS, &no_stop()).unwrap();
        assert_eq!(out.deduped, len);
        assert!(!out.differs);

        let ops = be.ops();
        assert_eq!(ops.len(), 3, "40 МиБ должны лечь в три вызова по <=16 МиБ");
        assert!(ops.iter().all(|o| o.len <= MAX_DEDUP_CHUNK));
        assert_eq!(ops.iter().map(|o| o.len).sum::<u64>(), len);
    }

    #[test]
    fn execute_stops_on_differs() {
        let be = FakeBackend::new();
        be.add_file("/a", vec![1u8; 1 << 20], FileId { dev: 1, ino: 1 });
        be.add_file("/b", vec![2u8; 1 << 20], FileId { dev: 1, ino: 2 });

        let ha = be.open_ro(std::path::Path::new("/a")).unwrap();
        let hb = be.open_rw(std::path::Path::new("/b")).unwrap();
        let out = execute(
            &be,
            &ha,
            &hb,
            &Plan {
                src_off: 0,
                dst_off: 0,
                len: 1 << 20,
            },
            BS,
            &no_stop(),
        )
        .unwrap();

        assert!(out.differs);
        assert_eq!(out.deduped, 0);
        assert!(be.ops().is_empty());
    }

    /// Бэкенд-дублёр, отвечающий заранее заданной последовательностью
    /// исходов `dedup`. `FakeBackend` не может смоделировать частичный или
    /// нулевой прогресс — она либо расшаривает весь запрошенный диапазон
    /// (байты совпали), либо целиком возвращает `Differs`. А именно нулевой
    /// прогресс без ошибки — риск, отмеченный в доккомментарии
    /// `FsBackend::dedup`: `execute` обязана воспринять `n == 0` как сигнал
    /// остановиться, а не как повод повторить попытку.
    struct ScriptedBackend {
        outcomes: Mutex<std::collections::VecDeque<DedupOutcome>>,
        calls: Mutex<u32>,
    }

    impl ScriptedBackend {
        fn new(outcomes: Vec<DedupOutcome>) -> Self {
            Self {
                outcomes: Mutex::new(outcomes.into()),
                calls: Mutex::new(0),
            }
        }

        fn call_count(&self) -> u32 {
            *self.calls.lock().unwrap()
        }
    }

    impl FsBackend for ScriptedBackend {
        type Handle = ();

        fn open_ro(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() не вызывает open_ro")
        }

        fn open_rw(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() не вызывает open_rw")
        }

        fn file_id(&self, _h: &()) -> io::Result<FileId> {
            unimplemented!("execute() не вызывает file_id")
        }

        fn size(&self, _h: &()) -> io::Result<u64> {
            unimplemented!("execute() не вызывает size")
        }

        fn extents(&self, _h: &()) -> io::Result<Vec<Extent>> {
            unimplemented!("execute() не вызывает extents")
        }

        fn read_at(&self, _h: &(), _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
            unimplemented!("execute() не вызывает read_at")
        }

        fn dedup(
            &self,
            _src: &(),
            _src_off: u64,
            _dst: &(),
            _dst_off: u64,
            _len: u64,
        ) -> io::Result<DedupOutcome> {
            *self.calls.lock().unwrap() += 1;
            Ok(self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("сценарий исчерпан"))
        }
    }

    #[test]
    fn execute_stops_when_kernel_reports_zero_progress() {
        // Первый вызов — частичный, но блочно-выровненный прогресс: цикл
        // обязан продолжить со второго куска. Второй вызов — нулевой
        // прогресс: цикл обязан остановиться, а не повторять попытку (иначе
        // — зависание) и не считать это дополнительным прогрессом.
        let be = ScriptedBackend::new(vec![
            DedupOutcome::Deduped(BS as u64),
            DedupOutcome::Deduped(0),
        ]);
        let p = Plan {
            src_off: 0,
            dst_off: 0,
            len: 3 * BS as u64,
        };

        let out = execute(&be, &(), &(), &p, BS, &no_stop()).unwrap();

        assert_eq!(out.deduped, BS as u64);
        assert!(!out.differs);
        assert!(!out.unsupported);
        // Если бы `n == 0` не останавливал цикл, третий вызов упёрся бы в
        // исчерпанный сценарий (панику) вместо аккуратной остановки на двух
        // вызовах.
        assert_eq!(be.call_count(), 2);
    }

    /// Бэкенд, у которого `dedup()` сам взводит переданный ему `stop` —
    /// имитирует SIGINT, случившийся прямо во время вызова ядра, и всегда
    /// сообщает прогресс ровно в один блок, чтобы `execute` был обязан
    /// сделать несколько кусков для покрытия всего плана.
    struct StopDuringCall<'a> {
        stop: &'a AtomicBool,
        calls: Mutex<u32>,
    }

    impl FsBackend for StopDuringCall<'_> {
        type Handle = ();

        fn open_ro(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() не вызывает open_ro")
        }

        fn open_rw(&self, _path: &std::path::Path) -> io::Result<()> {
            unimplemented!("execute() не вызывает open_rw")
        }

        fn file_id(&self, _h: &()) -> io::Result<FileId> {
            unimplemented!("execute() не вызывает file_id")
        }

        fn size(&self, _h: &()) -> io::Result<u64> {
            unimplemented!("execute() не вызывает size")
        }

        fn extents(&self, _h: &()) -> io::Result<Vec<Extent>> {
            unimplemented!("execute() не вызывает extents")
        }

        fn read_at(&self, _h: &(), _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
            unimplemented!("execute() не вызывает read_at")
        }

        fn dedup(
            &self,
            _src: &(),
            _src_off: u64,
            _dst: &(),
            _dst_off: u64,
            _len: u64,
        ) -> io::Result<DedupOutcome> {
            *self.calls.lock().unwrap() += 1;
            self.stop.store(true, Relaxed);
            Ok(DedupOutcome::Deduped(BS as u64))
        }
    }

    #[test]
    fn execute_checks_the_stop_flag_between_chunks() {
        // На паре многогигабайтных дублей один якорь даёт план в тысячи
        // кусков по MAX_DEDUP_CHUNK; без проверки внутри цикла Ctrl-C
        // ждал бы, пока весь план не будет выполнен. Здесь план всего в 3
        // блока, но `StopDuringCall` взводит флаг прямо во время первого
        // вызова ядра — так же, как настоящий SIGINT мог бы случиться
        // посреди ioctl — и второго вызова быть не должно.
        let stop = AtomicBool::new(false);
        let be = StopDuringCall {
            stop: &stop,
            calls: Mutex::new(0),
        };
        let p = Plan {
            src_off: 0,
            dst_off: 0,
            len: 3 * BS as u64,
        };

        let out = execute(&be, &(), &(), &p, BS, &stop).unwrap();

        assert_eq!(out.deduped, BS as u64, "первый кусок остаётся в зачёте");
        assert!(!out.differs && !out.unsupported, "остановка — не ошибка");
        assert_eq!(
            *be.calls.lock().unwrap(),
            1,
            "флаг, выставленный во время первого вызова, обязан предотвратить второй"
        );
    }

    #[test]
    fn planned_ranges_counts_each_byte_once() {
        let f = FileId { dev: 1, ino: 1 };
        let pr = PlannedRanges::new();
        assert_eq!(pr.add(f, 0, 1000), 1000);
        // Полное повторение не приносит новой экономии.
        assert_eq!(pr.add(f, 0, 1000), 0);
        // Частичное пересечение: новыми являются только 500 байт.
        assert_eq!(pr.add(f, 500, 1000), 500);
        // Непересекающийся диапазон засчитывается целиком.
        assert_eq!(pr.add(f, 5000, 100), 100);
    }

    #[test]
    fn planned_ranges_merges_adjacent_intervals() {
        let f = FileId { dev: 1, ino: 1 };
        let pr = PlannedRanges::new();
        pr.add(f, 0, 100);
        pr.add(f, 100, 100);
        // Диапазон, накрывающий оба слитых интервала, не даёт нового.
        assert_eq!(pr.add(f, 0, 200), 0);
    }

    #[test]
    fn planned_ranges_are_per_file() {
        let a = FileId { dev: 1, ino: 1 };
        let b = FileId { dev: 1, ino: 2 };
        let pr = PlannedRanges::new();
        assert_eq!(pr.add(a, 0, 1000), 1000);
        assert_eq!(pr.add(b, 0, 1000), 1000);
    }

    #[test]
    fn covers_reflects_recorded_ranges() {
        let f = FileId { dev: 1, ino: 1 };
        let pr = PlannedRanges::new();
        assert!(!pr.covers(f, 500), "ничего ещё не записано");
        pr.add(f, 500, 1000);
        assert!(!pr.covers(f, 499), "перед началом диапазона");
        assert!(pr.covers(f, 500), "начало диапазона включительно");
        assert!(pr.covers(f, 1499), "конец диапазона включительно");
        assert!(!pr.covers(f, 1500), "конец диапазона исключительно");
        assert!(!pr.covers(FileId { dev: 1, ino: 2 }, 500), "другой файл");
    }
}
