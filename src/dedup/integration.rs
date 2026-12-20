// The suite drives the real Linux dedup machinery end to end (FIDEDUPERANGE,
// FIEMAP, fallocate) — nothing on other targets to compose yet, so the file
// is not even compiled there (os-port Task 1 review: it cannot build off
// Linux, where the backend module does not exist).
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::linux::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

use dashmap::DashMap;
use crate::core::db::{Db, DbWriter, Write as DbWrite};
use crate::dedup::config::Config;
use crate::core::fs::os::linux::LinuxBackend;
use crate::core::fs::probe::probe;
use crate::core::fs::{Capabilities, Extent, FsBackend};
use crate::dedup::index::memory::MemoryIndex;
use crate::dedup::pipeline::{self, CapsCache, Modes, Stores};
use crate::dedup::report::Stats;
use crate::core::walk::{self, WalkParams};
use crate::dedup::types::Location;

fn test_root() -> PathBuf {
    std::env::var("FSDEDUP_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Возвращает `None`, если ФС не поддерживает дедуп: тогда сценарий
/// пропускается, а не падает.
fn caps_or_skip(dir: &Path) -> Option<Capabilities> {
    match probe(dir) {
        Ok(c) if c.dedup => Some(c),
        Ok(_) => {
            eprintln!("skip: {} has no dedup support", dir.display());
            None
        }
        Err(e) => {
            eprintln!("skip: probe failed on {}: {e}", dir.display());
            None
        }
    }
}

fn payload(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

/// Как `payload`, но без короткого периода.
///
/// `payload` намеренно периодична с периодом 251 байт (см. пояснение про
/// 7.0 МиБ в `tests/cli.rs`). `block_size = 4096` и `gcd(4096, 251) == 1`
/// значит, что в области крупнее ~1 МиБ (`251 * 4096` байт) блоки на
/// РАЗНЫХ смещениях внутри ОДНОГО файла начинают буквально совпадать
/// побайтно — не подстроенно, а взаправду. Используется вместо `payload`
/// везде, где сценарию нужна гарантия про МЕЖФАЙЛОВОЕ/направленное
/// совпадение, а внутрифайловые повторы способны эту гарантию исказить:
/// - `duplicate_shifted_by_a_partial_block_is_not_found` — нужен нулевой
///   счёт случайных совпадений;
/// - `partial_overlap_is_deduplicated_only_where_it_matches` — верхняя
///   граница экономии (`saved <= common.len()`) верна, только если в самом
///   `common` нет внутренних повторов;
/// - `duplicate_shifted_by_whole_blocks_is_found` — без этого `a.bin` САМ
///   ПО СЕБЕ, без единого `b.bin` в каталоге, уже давал
///   `bytes_saved = 3 166 208` за счёт собственной периодичности — тест
///   «сдвиг найден» проходил вне зависимости от того, работает ли вообще
///   обнаружение межфайлового сдвига (проверено: убрать запись `b.bin` и
///   прогнать сценарий в одиночку).
///
/// В `partial_overlap_is_deduplicated_only_where_it_matches` хвосты
/// (`payload(50, …)` / `payload(90, …)`, по 1 МиБ = 256 блоков) намеренно
/// остались на `payload`: разные seed сдвигают все байты на константу по
/// модулю 256, так что хвосты никогда не совпадают ни друг с другом, ни со
/// случайным `common`. Но 256 блоков > периода в 251 блок, так что у
/// каждого хвоста ЕСТЬ собственные внутренние повторы — они безвредны
/// только потому, что максимально возможное такое совпадение (сдвиг ровно
/// на период, 251 блок) укладывается в оставшийся хвост лишь на 5 блоков =
/// 20 480 байт, что структурно меньше `min_match = 65536` и отбрасывается
/// matcher'ом. Если `min_match` понизят или хвосты вырастут больше чем на
/// период, это условие нужно будет пересмотреть.
///
/// Xorshift64 с 64-битным состоянием даёт период, на много порядков
/// превышающий любой файл в этом наборе тестов, так что случайных
/// повторов внутри одного прогона не возникает.
fn unique_payload(seed: u8, len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ (seed as u64);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xff) as u8
        })
        .collect()
}

fn write(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let p = dir.join(name);
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(data).unwrap();
    f.sync_all().unwrap();
    p
}

/// Снимок содержимого всех файлов каталога — для проверки главного инварианта.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        if e.file_type().is_file() {
            out.insert(e.path().to_path_buf(), std::fs::read(e.path()).unwrap());
        }
    }
    out
}

fn cfg(dir: &Path, dry_run: bool, min_match: u64) -> Config {
    Config {
        roots: vec![dir.to_path_buf()],
        dry_run,
        jobs: 4,
        dedup_jobs: 4,
        block_size: 4096,
        anchor_rate: 32,
        min_match,
        excludes: vec![],
        one_file_system: false,
        strict: false,
        hashfile: None,
        scan_only: false,
        dedupe_only: false,
    }
}

fn run(dir: &Path, cfg: &Config, caps: &Capabilities) -> Stats {
    // Per-run conveyor rig: temp Db + writer with the pinned eviction
    // closure (Task 5: committed anchor hashes leave the pending window,
    // strictly after the commit) + in-memory index — the same shape main
    // builds, except the index implementation. A fresh database per call
    // keeps every scenario below measuring the real hashing/dedup path,
    // not the warm shortcut of a shared hashfile.
    let db_dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open(&db_dir.path().join("h.db")).unwrap());
    let epoch = db.run_epoch_bump().unwrap();
    let pending: Arc<DashMap<u64, Location>> = Arc::new(DashMap::new());
    let for_writer = Arc::clone(&pending);
    let writer = DbWriter::spawn(
        Arc::clone(&db),
        Box::new(move |batch: &[DbWrite]| {
            for msg in batch {
                if let DbWrite::Anchor { hash, .. } = msg {
                    for_writer.remove(hash);
                }
            }
        }),
    );
    let stores = Stores {
        db: &db,
        writer: &writer,
        epoch,
    };

    // The scenario directory's device is seeded from the caller's probe:
    // `CapsCache` must never reach a real re-probe.
    let dev = std::fs::metadata(dir).unwrap().st_dev();
    let caps_cache = Arc::new(CapsCache::new(HashMap::from([(dev, *caps)])));

    let wp = WalkParams {
        excludes: walk::build_globset(&[]).unwrap(),
        one_file_system: false,
        min_size: cfg.min_match,
    };
    let stats = Stats::new();
    let stop = AtomicBool::new(false);
    let index = MemoryIndex::new();
    pipeline::run(
        &LinuxBackend,
        &stores,
        cfg,
        &Modes::default(),
        caps_cache,
        walk::WalkStream::new(&[dir.to_path_buf()], &wp),
        &index,
        &stats,
        &stop,
        &(),
    )
    .unwrap();
    stats
}

#[test]
fn two_identical_files_are_deduplicated_without_data_loss() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(1, 8 << 20);
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before, "содержимое изменилось");
    assert!(stats.bytes_saved.load(Relaxed) > 0, "ничего не сэкономлено");

    // Физически файлы должны сойтись.
    let be = LinuxBackend;
    let ea = be
        .extents(&be.open_ro(&dir.path().join("a.bin")).unwrap())
        .unwrap();
    let eb = be
        .extents(&be.open_ro(&dir.path().join("b.bin")).unwrap())
        .unwrap();
    assert_eq!(ea[0].physical, eb[0].physical);
}

#[test]
fn partial_overlap_is_deduplicated_only_where_it_matches() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    // `unique_payload` for `common`, not `payload`: the bound below assumes
    // `common` has no internal repeats of its own (see the comment on
    // `unique_payload` for why `payload` doesn't hold that here).
    let common = unique_payload(2, 4 << 20);
    let mut a = common.clone();
    a.extend_from_slice(&payload(50, 1 << 20));
    let mut b = common.clone();
    b.extend_from_slice(&payload(90, 1 << 20));
    write(dir.path(), "a.bin", &a);
    write(dir.path(), "b.bin", &b);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before);
    let saved = stats.bytes_saved.load(Relaxed);
    assert!(saved > 0, "общая часть не найдена");
    assert!(
        saved <= common.len() as u64,
        "сэкономлено {saved} при общей части {} — расширение ушло за пределы совпадения",
        common.len()
    );
}

#[test]
fn duplicate_shifted_by_whole_blocks_is_found() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    // `unique_payload` for `common`, not `payload`: without it this test
    // cannot fail against the regression it names — `payload`'s internal
    // repeats alone produced `bytes_saved > 0` even with no `b.bin` at all
    // (verified: 3,166,208 bytes "saved" from `a.bin` in isolation). See
    // the comment on `unique_payload`.
    let common = unique_payload(3, 4 << 20);
    let mut b = payload(77, 8 * 4096); // сдвиг на 8 полных блоков
    b.extend_from_slice(&common);
    write(dir.path(), "a.bin", &common);
    write(dir.path(), "b.bin", &b);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before);
    assert!(
        stats.bytes_saved.load(Relaxed) > 0,
        "блочный сдвиг не найден"
    );
}

#[test]
fn duplicate_shifted_by_a_partial_block_is_not_found() {
    // Осознанное ограничение схемы с якорями на фиксированных границах.
    // Тест фиксирует его, чтобы изменение поведения было замечено.
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    // `unique_payload` for `common`, not `payload`: this assertion needs a
    // hard guarantee of zero accidental matches, which `payload`'s 251-byte
    // period cannot give at this size (see the comment on `unique_payload`).
    let common = unique_payload(4, 4 << 20);
    let mut b = payload(77, 100); // сдвиг на 100 байт
    b.extend_from_slice(&common);
    write(dir.path(), "a.bin", &common);
    write(dir.path(), "b.bin", &b);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);

    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(
        stats.bytes_saved.load(Relaxed),
        0,
        "невыровненный сдвиг найден — значит появился CDC, обнови документацию"
    );
}

#[test]
fn second_run_is_a_no_op() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(5, 8 << 20);
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);

    // jobs = 1: this test isolates the `already_shared` guard, not the
    // scheduler. `insert_or_get` resolves races by hash, not by file (see
    // `dedup_race_with_multiple_jobs_stays_bounded` in pipeline.rs) — under
    // multiple threads two identical files can split block ownership
    // between them and not reach full physical convergence in one pass, so
    // a second run would legitimately still find work. That's the
    // scheduler's doing, not the guard's; jobs = 1 makes the first run
    // deterministically exhaustive so this test actually measures the
    // guard alone.
    let single_threaded = Config {
        jobs: 1,
        dedup_jobs: 1,
        ..cfg(dir.path(), false, 65536)
    };

    let first = run(dir.path(), &single_threaded, &caps);
    assert!(first.bytes_saved.load(Relaxed) > 0);
    let before = snapshot(dir.path());

    let second = run(dir.path(), &single_threaded, &caps);
    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(
        second.bytes_saved.load(Relaxed),
        0,
        "повторный прогон снова дедуплицировал — guard по физадресам не работает"
    );
    assert!(second.already_shared.load(Relaxed) > 0);
}

#[test]
fn sparse_files_survive_intact() {
    use std::io::Seek;

    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let block = payload(6, 1 << 20);
    for name in ["a.bin", "b.bin"] {
        let mut f = std::fs::File::create(dir.path().join(name)).unwrap();
        f.write_all(&block).unwrap();
        f.seek(std::io::SeekFrom::Start((1 << 20) + (8 << 20)))
            .unwrap();
        f.write_all(&block).unwrap();
        f.sync_all().unwrap();
    }
    let before = snapshot(dir.path());

    run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before, "sparse-файл повреждён");
}

#[test]
fn files_below_min_match_are_left_alone() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(7, 8192); // меньше min_match = 64K
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);
    let before = snapshot(dir.path());

    let stats = run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(stats.bytes_saved.load(Relaxed), 0);
}

#[test]
fn read_only_file_is_skipped_without_failing_the_run() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(8, 8 << 20);
    write(dir.path(), "a.bin", &data);
    let b = write(dir.path(), "b.bin", &data);

    let mut perms = std::fs::metadata(&b).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(true);
    std::fs::set_permissions(&b, perms).unwrap();

    let before = snapshot(dir.path());
    // Прогон обязан завершиться штатно, а не паникой.
    run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before);

    // Возвращаем права, иначе tempdir не удалится.
    let mut perms = std::fs::metadata(&b).unwrap().permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&b, perms).unwrap();
}

#[test]
fn dry_run_prediction_matches_the_real_run() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let data = payload(9, 8 << 20);
    write(dir.path(), "a.bin", &data);
    write(dir.path(), "b.bin", &data);
    write(dir.path(), "c.bin", &data);
    let before = snapshot(dir.path());

    // `FIDEDUPERANGE` preserves file contents by design — that's the whole
    // point of reflink dedup — so a regression where `--dry-run` fell
    // through to a real run would still leave every byte identical, and
    // the content-only `snapshot` check below would stay green. The
    // physical layout is the thing that would actually move, so capture
    // each file's extent map before the dry run and require it to be
    // byte-for-byte the same set of (offset, physical, length) triples
    // afterwards — not just "some extents exist", the literal map.
    let be = LinuxBackend;
    let extents_of = |name: &str| -> Vec<Extent> {
        be.extents(&be.open_ro(&dir.path().join(name)).unwrap())
            .unwrap()
    };
    let extents_before: Vec<(&str, Vec<Extent>)> = ["a.bin", "b.bin", "c.bin"]
        .into_iter()
        .map(|name| (name, extents_of(name)))
        .collect();

    // jobs = 1: same reasoning as `second_run_is_a_no_op` above —
    // `insert_or_get` resolves races by hash, not by file, so under
    // multiple threads two identical files can split block ownership and
    // dedup each other in both directions, double-counting savings. Three
    // identical files at `jobs: 4` made this assertion a latent flake: it
    // was pinned to `jobs: 1` everywhere else this race matters (the
    // pipeline unit tests and `second_run_is_a_no_op`, each with this same
    // comment) but was missed here.
    let dry_cfg = Config {
        jobs: 1,
        dedup_jobs: 1,
        ..cfg(dir.path(), true, 65536)
    };
    let wet_cfg = Config {
        jobs: 1,
        dedup_jobs: 1,
        ..cfg(dir.path(), false, 65536)
    };

    let dry = run(dir.path(), &dry_cfg, &caps);
    assert_eq!(snapshot(dir.path()), before, "сухой прогон изменил файлы");

    for (name, extents_before) in &extents_before {
        let extents_after = extents_of(name);
        // Structural comparison via `Extent`'s `PartialEq`, not a
        // formatted/debug-string comparison: the point is that the actual
        // offsets and lengths line up, not that their textual rendering
        // happens to match.
        assert_eq!(
            &extents_after, extents_before,
            "экстенты {name} изменились при --dry-run — флаг не соблюдён, дошло до реального дедупа"
        );
    }

    let wet = run(dir.path(), &wet_cfg, &caps);
    assert_eq!(snapshot(dir.path()), before);
    assert_eq!(
        dry.bytes_saved.load(Relaxed),
        wet.bytes_saved.load(Relaxed),
        "предсказание --dry-run разошлось с фактом"
    );
}

#[test]
fn duplicates_inside_a_single_file_are_handled() {
    let dir = tempfile::tempdir_in(test_root()).unwrap();
    let Some(caps) = caps_or_skip(dir.path()) else {
        return;
    };

    let chunk = payload(10, 4 << 20);
    let mut data = chunk.clone();
    data.extend_from_slice(&chunk);
    write(dir.path(), "self.bin", &data);
    let before = snapshot(dir.path());

    // Главное — не EINVAL от пересекающихся диапазонов и целые данные.
    run(dir.path(), &cfg(dir.path(), false, 65536), &caps);
    assert_eq!(snapshot(dir.path()), before);
}
