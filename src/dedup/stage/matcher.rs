use std::io;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::core::fs::cursor::{BackwardCursor, ForwardCursor};
use crate::core::fs::{FsBackend, read_exact_at};
use crate::dedup::types::{Location, Match};

/// Размер порции при побайтовом сравнении. Читать по одному байту было бы
/// катастрофически медленно, читать всё целиком — расточительно по памяти.
const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct MatchParams {
    pub block_size: u32,
    /// Совпадения короче отбрасываются: выигрыш не окупает фрагментацию.
    pub min_match: u64,
}

/// Длина общего префикса двух срезов равной длины.
///
/// Ядро — широкое (32 байта за итерацию). `multiversion` компилирует функции
/// в двух версиях и выбирает подходящую в рантайме: на AVX2-машинах `u8x32`
/// ложится на один 256-битный `vpcmpeqb`, на остальных — на два 128-битных
/// сравнения; в любом случае бинарник остаётся переносимым.
#[multiversion::multiversion(targets("x86_64+avx+avx2", "aarch64+neon"))]
pub fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 32 <= n {
        let x = wide::u8x32::from_array(a[i..i + 32].try_into().unwrap());
        let y = wide::u8x32::from_array(b[i..i + 32].try_into().unwrap());
        let mask = x.simd_eq(y).to_bitmask();
        if mask != 0xFFFF_FFFF {
            // Бит N маски соответствует байту N окна: длина совпадающего
            // префикса внутри окна — число единичных битов подряд от
            // младшего, т.е. trailing_ones (первый нулевой бит — первое
            // расхождение).
            return i + mask.trailing_ones() as usize;
        }
        i += 32;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

/// Длина общего суффикса двух срезов равной длины.
#[multiversion::multiversion(targets("x86_64+avx+avx2", "aarch64+neon"))]
pub fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 32 <= n {
        let s = n - i - 32;
        let x = wide::u8x32::from_array(a[s..s + 32].try_into().unwrap());
        let y = wide::u8x32::from_array(b[s..s + 32].try_into().unwrap());
        let mask = x.simd_eq(y).to_bitmask();
        if mask != 0xFFFF_FFFF {
            // Окно читается с конца среза, поэтому байт N окна — это
            // байт (N-31) от конца: длина общего суффикса — число
            // единичных битов перед первым нулевым, т.е. leading_ones.
            return i + mask.leading_ones() as usize;
        }
        i += 32;
    }
    while i < n && a[n - 1 - i] == b[n - 1 - i] {
        i += 1;
    }
    i
}

/// Расширяет совпадение якорных блоков до максимального совпадающего региона.
///
/// Возвращает `None`, если якорные блоки на самом деле различаются (хеш
/// совпал случайно) или если итоговый регион короче `min_match`.
///
/// `stop` проверяется на каждой итерации обоих циклов расширения: на паре
/// многогигабайтных дублей один якорь может дать совпадение на весь файл, и
/// без этой проверки прерывание ждало бы, пока расширение не упрётся в
/// границу файла. Остановка на `stop` — не ошибка: расширение просто
/// прекращается там, где было, и возвращает то, что уже нашло (или `None`,
/// если это меньше `min_match`), а не сигнализирует сбой.
#[allow(clippy::too_many_arguments)]
pub fn extend_match<B: FsBackend>(
    backend: &B,
    src_h: &B::Handle,
    src: &Location,
    src_size: u64,
    dst_h: &B::Handle,
    dst: &Location,
    dst_size: u64,
    params: &MatchParams,
    stop: &AtomicBool,
) -> io::Result<Option<Match>> {
    let bs = params.block_size as u64;
    if src.offset + bs > src_size || dst.offset + bs > dst_size {
        return Ok(None);
    }

    // Шаг 1: убеждаемся, что якорные блоки действительно одинаковы.
    // Совпадение хешей этого не гарантирует, а вся дальнейшая арифметика
    // опирается на равенство.
    let mut ba = vec![0u8; bs as usize];
    let mut bb = vec![0u8; bs as usize];
    read_exact_at(backend, src_h, &mut ba, src.offset)?;
    read_exact_at(backend, dst_h, &mut bb, dst.offset)?;
    if ba != bb {
        return Ok(None);
    }

    // Правое и левое расширения идут в разные стороны — каждой стороне
    // свой направленный курсор: форвардный движется вперёд окнами и
    // prefetch'ит следующее, бэквардный — окнами назад. Прямые pread в
    // циклах заменились одним syscall'ом на окно 512 KiB.
    let mut fwd_src = ForwardCursor::new(backend, src_h);
    let mut fwd_dst = ForwardCursor::new(backend, dst_h);
    let mut bwd_src = BackwardCursor::new(backend, src_h);
    let mut bwd_dst = BackwardCursor::new(backend, dst_h);

    // Шаг 2: вправо, до первого расхождения, до EOF любого из файлов или до
    // сигнала остановки.
    let mut right = 0u64;
    loop {
        if stop.load(Relaxed) {
            break;
        }
        let pa = src.offset + bs + right;
        let pb = dst.offset + bs + right;
        let avail = (src_size - pa).min(dst_size - pb).min(CHUNK as u64);
        if avail == 0 {
            break;
        }
        let n = avail as usize;
        let mut ca = vec![0u8; n];
        let mut cb = vec![0u8; n];
        fwd_src.read_exact_at(&mut ca, pa)?;
        fwd_dst.read_exact_at(&mut cb, pb)?;
        let eq = common_prefix(&ca, &cb);
        right += eq as u64;
        if eq < n {
            break;
        }
    }

    // Шаг 3: влево, до первого расхождения, до начала любого из файлов или
    // до сигнала остановки.
    let mut left = 0u64;
    loop {
        if stop.load(Relaxed) {
            break;
        }
        let avail = (src.offset - left).min(dst.offset - left).min(CHUNK as u64);
        if avail == 0 {
            break;
        }
        let n = avail as usize;
        let mut ca = vec![0u8; n];
        let mut cb = vec![0u8; n];
        bwd_src.read_exact_before(&mut ca, src.offset - left)?;
        bwd_dst.read_exact_before(&mut cb, dst.offset - left)?;
        let eq = common_suffix(&ca, &cb);
        left += eq as u64;
        if eq < n {
            break;
        }
    }

    let start_src = src.offset - left;
    let start_dst = dst.offset - left;
    let mut len = left + bs + right;

    // Внутри одного файла диапазоны не имеют права пересекаться: ядро
    // отвергнет такой FIDEDUPERANGE с EINVAL. Подрезаем до стыка.
    if src.file.id == dst.file.id {
        let lo = start_src.min(start_dst);
        let hi = start_src.max(start_dst);
        if lo + len > hi {
            len = hi - lo;
        }
    }

    // Клэмп внутри одного файла может выродить регион в нулевую длину
    // (якори совпадают): инвариант "не отдаём пустой Match" должен
    // держаться сам по себе, а не только потому, что `min_match` больше 0.
    if len == 0 {
        return Ok(None);
    }

    if len < params.min_match {
        return Ok(None);
    }

    Ok(Some(Match {
        src: Location {
            file: src.file.clone(),
            offset: start_src,
        },
        dst: Location {
            file: dst.file.clone(),
            offset: start_dst,
        },
        len,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::FsBackend;
    use crate::core::fs::fake::FakeBackend;
    use crate::dedup::types::{FileId, FileRef, Location};

    const BS: u32 = 4096;

    fn params(min_match: u64) -> MatchParams {
        MatchParams {
            block_size: BS,
            min_match,
        }
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    struct Env {
        be: FakeBackend,
        a: FileRef,
        b: FileRef,
    }

    fn env(da: Vec<u8>, db: Vec<u8>) -> Env {
        let be = FakeBackend::new();
        let ia = FileId { dev: 1, ino: 1 };
        let ib = FileId { dev: 1, ino: 2 };
        be.add_file("/a", da, ia);
        be.add_file("/b", db, ib);
        Env {
            be,
            a: FileRef::new(ia, "/a"),
            b: FileRef::new(ib, "/b"),
        }
    }

    fn run(e: &Env, off_a: u64, off_b: u64, min_match: u64) -> Option<crate::dedup::types::Match> {
        let ha = e.be.open_ro(e.a.path.as_ref()).unwrap();
        let hb = e.be.open_ro(e.b.path.as_ref()).unwrap();
        let sa = e.be.size(&ha).unwrap();
        let sb = e.be.size(&hb).unwrap();
        extend_match(
            &e.be,
            &ha,
            &Location {
                file: e.a.clone(),
                offset: off_a,
            },
            sa,
            &hb,
            &Location {
                file: e.b.clone(),
                offset: off_b,
            },
            sb,
            &params(min_match),
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn common_prefix_and_suffix_are_correct() {
        assert_eq!(common_prefix(b"abcd", b"abxd"), 2);
        assert_eq!(common_prefix(b"abcd", b"abcd"), 4);
        assert_eq!(common_prefix(b"", b""), 0);
        assert_eq!(common_suffix(b"abcd", b"xxcd"), 2);
        assert_eq!(common_suffix(b"abcd", b"abcd"), 4);
        assert_eq!(common_suffix(b"abcd", b"abcx"), 0);
    }

    #[test]
    fn identical_files_match_entirely() {
        let data = pattern(1, 16 * BS as usize);
        let e = env(data.clone(), data.clone());
        let m = run(&e, 8 * BS as u64, 8 * BS as u64, BS as u64).expect("совпадение");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.dst.offset, 0);
        assert_eq!(m.len, data.len() as u64);
    }

    #[test]
    fn extension_stops_at_differing_bytes() {
        let mut da = pattern(1, 16 * BS as usize);
        let mut db = da.clone();
        // Портим байт до якоря и байт после.
        da[3 * BS as usize] ^= 0xFF;
        db[13 * BS as usize] ^= 0xFF;
        let e = env(da, db);
        let m = run(&e, 8 * BS as u64, 8 * BS as u64, BS as u64).expect("совпадение");
        assert_eq!(m.src.offset, 3 * BS as u64 + 1);
        assert_eq!(m.src.offset + m.len, 13 * BS as u64);
    }

    #[test]
    fn hash_collision_is_caught_by_byte_comparison() {
        // Якорные блоки различаются — расширение обязано вернуть None,
        // не полагаясь на то, что хеши совпали.
        let da = pattern(1, 4 * BS as usize);
        let db = pattern(2, 4 * BS as usize);
        let e = env(da, db);
        assert!(run(&e, 0, 0, BS as u64).is_none());
    }

    #[test]
    fn match_shorter_than_min_match_is_rejected() {
        let mut da = pattern(1, 8 * BS as usize);
        let db = da.clone();
        // Оставляем совпадающими ровно два блока вокруг якоря.
        da[3 * BS as usize] ^= 0xFF;
        da[6 * BS as usize] ^= 0xFF;
        let e = env(da, db);
        assert!(run(&e, 4 * BS as u64, 4 * BS as u64, 64 * 1024).is_none());
        assert!(run(&e, 4 * BS as u64, 4 * BS as u64, BS as u64).is_some());
    }

    #[test]
    fn anchor_at_file_start_extends_right_only() {
        let data = pattern(7, 4 * BS as usize);
        let e = env(data.clone(), data);
        let m = run(&e, 0, 0, BS as u64).expect("совпадение");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.len, 4 * BS as u64);
    }

    #[test]
    fn extension_spans_multiple_chunks() {
        // Файл больше 2*CHUNK: обе стороны расширения обязаны пройти через
        // цикл больше одного раза, иначе продвижение курсора внутри цикла
        // (`+ right` / `- left`) никогда не проверяется.
        let data = pattern(1, 3 * CHUNK);
        let e = env(data.clone(), data.clone());
        let anchor = (data.len() / 2) as u64;
        let m = run(&e, anchor, anchor, BS as u64).expect("совпадение");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.len, data.len() as u64);
    }

    #[test]
    fn files_of_different_length_stop_at_the_shorter_eof() {
        let long = pattern(3, 16 * BS as usize);
        let short = long[..6 * BS as usize].to_vec();
        let e = env(long, short);
        let m = run(&e, 2 * BS as u64, 2 * BS as u64, BS as u64).expect("совпадение");
        assert_eq!(m.src.offset, 0);
        assert_eq!(m.len, 6 * BS as u64);
    }

    #[test]
    fn ranges_within_one_file_never_overlap() {
        // Один и тот же блок повторён 8 раз: наивное расширение выдало бы
        // пересекающиеся диапазоны, которые ядро отвергнет с EINVAL.
        let block = pattern(11, BS as usize);
        let data: Vec<u8> = std::iter::repeat_n(block, 8).flatten().collect();

        let be = FakeBackend::new();
        let id = FileId { dev: 1, ino: 1 };
        be.add_file("/a", data, id);
        let f = FileRef::new(id, "/a");
        let h = be.open_ro(f.path.as_ref()).unwrap();
        let size = be.size(&h).unwrap();

        let m = extend_match(
            &be,
            &h,
            &Location {
                file: f.clone(),
                offset: 0,
            },
            size,
            &h,
            &Location {
                file: f.clone(),
                offset: BS as u64,
            },
            size,
            &params(BS as u64),
            &AtomicBool::new(false),
        )
        .unwrap()
        .expect("совпадение");

        let (lo, hi) = if m.src.offset < m.dst.offset {
            (m.src.offset, m.dst.offset)
        } else {
            (m.dst.offset, m.src.offset)
        };
        assert!(lo + m.len <= hi, "диапазоны пересекаются: {m:?}");
    }

    #[test]
    fn stop_flag_prevents_extension_beyond_the_anchor_block() {
        // Без стопа расширение нашло бы весь файл целиком, ровно как в
        // `identical_files_match_entirely` ниже. С флагом, взведённым
        // заранее (эмулируя SIGINT, случившийся до расширения), оба цикла
        // обязаны остановиться на первой же итерации — расширение не должно
        // выйти за пределы уже провалидированного якорного блока.
        let data = pattern(1, 16 * BS as usize);
        let e = env(data.clone(), data);
        let ha = e.be.open_ro(e.a.path.as_ref()).unwrap();
        let hb = e.be.open_ro(e.b.path.as_ref()).unwrap();
        let sa = e.be.size(&ha).unwrap();
        let sb = e.be.size(&hb).unwrap();
        let stop = AtomicBool::new(true);

        let m = extend_match(
            &e.be,
            &ha,
            &Location {
                file: e.a.clone(),
                offset: 8 * BS as u64,
            },
            sa,
            &hb,
            &Location {
                file: e.b.clone(),
                offset: 8 * BS as u64,
            },
            sb,
            &params(BS as u64),
            &stop,
        )
        .unwrap()
        .expect("якорный блок сам по себе всё ещё совпадает");

        assert_eq!(
            m.len, BS as u64,
            "расширение продолжилось несмотря на выставленный стоп"
        );
    }
}

#[cfg(test)]
mod props {
    use super::*;
    use crate::core::fs::FsBackend;
    use crate::core::fs::fake::FakeBackend;
    use crate::dedup::types::{FileId, FileRef, Location};
    use proptest::prelude::*;

    const BS: u32 = 64;

    proptest! {
        #[test]
        fn extension_is_maximal(
            head_a in prop::collection::vec(any::<u8>(), 0..256),
            head_b in prop::collection::vec(any::<u8>(), 0..256),
            common in prop::collection::vec(any::<u8>(), 64..512),
            tail_a in prop::collection::vec(any::<u8>(), 0..256),
            tail_b in prop::collection::vec(any::<u8>(), 0..256),
        ) {
            // Выравниваем головы на границу блока, чтобы якорь оказался
            // блочно-выровненным в обоих файлах — так же, как это делает
            // стадия хеширования.
            let pad = |mut v: Vec<u8>| {
                while !v.len().is_multiple_of(BS as usize) { v.push(0xAA); }
                v
            };
            let head_a = pad(head_a);
            let head_b = pad(head_b);

            let mut da = head_a.clone(); da.extend_from_slice(&common); da.extend_from_slice(&tail_a);
            let mut db = head_b.clone(); db.extend_from_slice(&common); db.extend_from_slice(&tail_b);

            let be = FakeBackend::new();
            let ia = FileId { dev: 1, ino: 1 };
            let ib = FileId { dev: 1, ino: 2 };
            be.add_file("/a", da.clone(), ia);
            be.add_file("/b", db.clone(), ib);
            let fa = FileRef::new(ia, "/a");
            let fb = FileRef::new(ib, "/b");
            let ha = be.open_ro(fa.path.as_ref()).unwrap();
            let hb = be.open_ro(fb.path.as_ref()).unwrap();

            let res = extend_match(
                &be,
                &ha, &Location { file: fa, offset: head_a.len() as u64 }, da.len() as u64,
                &hb, &Location { file: fb, offset: head_b.len() as u64 }, db.len() as u64,
                &MatchParams { block_size: BS, min_match: BS as u64 },
                &AtomicBool::new(false),
            ).unwrap();

            let m = res.expect("общий блок длиннее BS, совпадение обязано найтись");
            let (s, d, l) = (m.src.offset as usize, m.dst.offset as usize, m.len as usize);

            // Найденный диапазон действительно совпадает...
            prop_assert_eq!(&da[s..s + l], &db[d..d + l]);
            // ...и не может быть расширен ни влево, ни вправо.
            if s > 0 && d > 0 {
                prop_assert_ne!(da[s - 1], db[d - 1]);
            }
            if s + l < da.len() && d + l < db.len() {
                prop_assert_ne!(da[s + l], db[d + l]);
            }
        }
    }
}
