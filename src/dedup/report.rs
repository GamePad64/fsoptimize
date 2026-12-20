// Platform arms and Linux-only routes are kept pub as the module API surface;
// the Windows build does not construct them.
#![allow(dead_code)]
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

/// Причина, по которой файл или совпадение не были обработаны.
/// Порядок вариантов задаёт порядок строк в отчёте.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkipReason {
    Permission,
    ReadOnly,
    Busy,
    Unsupported,
    /// Файл исчез или был подменён между обходом и открытием.
    Vanished,
    /// `FileId` не совпал с тем, что видели при обходе.
    Changed,
    /// Ядро сообщило, что данные разошлись. Штатный исход, не ошибка.
    Differs,
    /// `EINVAL` или `EBADE`: наш код передал ядру невыровненный или иначе
    /// некорректный запрос. Это не ФС и не диск — это баг в fsdedup.
    /// Отдельный вариант, а не `Io`, чтобы такая регрессия не выглядела в
    /// отчёте как обычная ошибка ввода-вывода.
    Internal,
    Io,
}

impl SkipReason {
    fn label(self) -> &'static str {
        match self {
            SkipReason::Permission => "permission denied",
            SkipReason::ReadOnly => "read-only target",
            SkipReason::Busy => "file busy",
            SkipReason::Unsupported => "dedup unsupported",
            SkipReason::Vanished => "file vanished",
            SkipReason::Changed => "file changed during scan",
            SkipReason::Differs => "data differed at dedup time",
            SkipReason::Internal => "internal error (bug in fsdedup, please report)",
            SkipReason::Io => "I/O error",
        }
    }
}

/// Счётчики прогона. Все поля публичные и атомарные: конвейер обновляет их
/// из многих потоков без блокировок.
#[derive(Debug, Default)]
pub struct Stats {
    pub files_scanned: AtomicU64,
    pub bytes_scanned: AtomicU64,
    pub anchors: AtomicU64,
    pub candidates: AtomicU64,
    pub matches: AtomicU64,
    pub already_shared: AtomicU64,
    pub dedups: AtomicU64,
    pub bytes_saved: AtomicU64,
    /// Files the incremental filter classified as warm: the hashfile stat
    /// matched, the content was not re-read, the committed anchors were
    /// kept. The report line lands in Task 9.
    pub warm_skipped: AtomicU64,
    /// Files deduplicated as whole-file clones (the macOS backend); a
    /// subset of `dedups`, reported on its own line when nonzero.
    pub whole_file_dedups: AtomicU64,
    skips: Mutex<BTreeMap<SkipReason, u64>>,
}

impl Stats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn skip(&self, reason: SkipReason) {
        *self.skips.lock().unwrap().entry(reason).or_insert(0) += 1;
    }

    pub fn had_skips(&self) -> bool {
        !self.skips.lock().unwrap().is_empty()
    }

    /// Sorts an I/O error into a skip reason.
    pub fn classify(e: &std::io::Error) -> SkipReason {
        // Error kinds first — they are portable: `ErrorKind::Unsupported`
        // is what the not-yet-ported platforms' stubs answer (os-port
        // tasks 2-4). On Linux std decodes EOPNOTSUPP — and also ENOSYS —
        // into that kind. ENOSYS never answers this tool's syscall surface
        // (open, pread, fstat, the FIEMAP/FIDEDUPERANGE ioctls: a
        // filesystem that cannot service an ioctl answers ENOTTY or
        // EOPNOTSUPP), so the early return is behavior-identical to the
        // errno arm it replaces here. The kind check stays ahead of the
        // table anyway, so the Unsupported mapping is explicit and
        // deliberate rather than an errno-table accident.
        // `PermissionDenied` covers EACCES/EPERM ahead of the errno table.
        match e.kind() {
            std::io::ErrorKind::Unsupported => return SkipReason::Unsupported,
            std::io::ErrorKind::PermissionDenied => return SkipReason::Permission,
            _ => {}
        }
        #[cfg(target_os = "linux")]
        let reason = {
            use rustix::io::Errno;
            match crate::core::fs::os::linux::ffi::errno_of(e) {
                Some(Errno::ACCESS | Errno::PERM) => SkipReason::Permission,
                Some(Errno::ROFS) => SkipReason::ReadOnly,
                Some(Errno::TXTBSY | Errno::BUSY) => SkipReason::Busy,
                Some(Errno::OPNOTSUPP | Errno::NOTTY) => SkipReason::Unsupported,
                Some(Errno::NOENT | Errno::STALE) => SkipReason::Vanished,
                // EINVAL — a misaligned or otherwise malformed request to
                // the kernel. FIDEDUPERANGE answers EBADE when the length
                // is unaligned and the range does not end at the target
                // file's EOF (see os/linux.rs). Both are caller bugs, not
                // filesystem or disk properties.
                Some(Errno::INVAL | Errno::BADE) => SkipReason::Internal,
                _ => SkipReason::Io,
            }
        };
        // Off Linux there is no errno table: whatever the kind check
        // above did not recognize honestly stays an I/O error.
        #[cfg(not(target_os = "linux"))]
        let reason = SkipReason::Io;
        reason
    }

    pub fn render(&self, dry_run: bool) -> String {
        let mut s = String::new();
        if dry_run {
            s.push_str("=== dry run: nothing was modified ===\n");
        }
        let _ = writeln!(s, "files scanned:    {}", self.files_scanned.load(Relaxed));
        // Files the incremental filter kept warm: the hashfile stat matched
        // and the content was not re-read. Sits right under the scan count,
        // which it explains.
        let _ = writeln!(
            s,
            "skipped (unchanged): {} files",
            self.warm_skipped.load(Relaxed)
        );
        let _ = writeln!(
            s,
            "bytes scanned:    {}",
            format_bytes(self.bytes_scanned.load(Relaxed))
        );
        let _ = writeln!(s, "anchors indexed:  {}", self.anchors.load(Relaxed));
        let _ = writeln!(s, "candidates:       {}", self.candidates.load(Relaxed));
        let _ = writeln!(s, "matches:          {}", self.matches.load(Relaxed));
        let _ = writeln!(s, "already shared:   {}", self.already_shared.load(Relaxed));
        let _ = writeln!(
            s,
            "{:<17} {}",
            if dry_run { "would dedup:" } else { "deduped:" },
            self.dedups.load(Relaxed)
        );
        let whole = self.whole_file_dedups.load(Relaxed);
        if whole > 0 {
            let _ = writeln!(
                s,
                "files deduplicated (whole-file clones): {}",
                whole
            );
        }
        let _ = writeln!(
            s,
            "{:<17} {}",
            if dry_run { "would free:" } else { "freed:" },
            format_bytes(self.bytes_saved.load(Relaxed))
        );

        let skips = self.skips.lock().unwrap();
        if !skips.is_empty() {
            s.push_str("skipped:\n");
            for (reason, count) in skips.iter() {
                let _ = writeln!(s, "  {}: {}", reason.label(), count);
            }
        }
        s
    }
}

/// Приёмник прогресса. Существует, чтобы конвейер не зависел от `indicatif`.
pub trait Progress: Sync {
    fn inc(&self, bytes: u64);
}

impl Progress for () {
    fn inc(&self, _bytes: u64) {}
}

pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn unsupported_kind_is_classified_as_unsupported() {
        // What the stub backends of the not-yet-ported platforms answer
        // (and what EOPNOTSUPP decodes to on Linux): the unsupported skip,
        // never a silent pass.
        let e = std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stub platform: not implemented",
        );
        assert_eq!(Stats::classify(&e), SkipReason::Unsupported);
    }

    // The errno table (and the raw values it is pinned against) is
    // Linux's; `Errno::BADE` and friends do not exist off it.
    #[cfg(target_os = "linux")]
    #[test]
    fn errno_is_classified() {
        use rustix::io::Errno;
        let e = |n| std::io::Error::from_raw_os_error(n);
        assert_eq!(
            Stats::classify(&e(Errno::ACCESS.raw_os_error())),
            SkipReason::Permission
        );
        assert_eq!(
            Stats::classify(&e(Errno::PERM.raw_os_error())),
            SkipReason::Permission
        );
        assert_eq!(
            Stats::classify(&e(Errno::ROFS.raw_os_error())),
            SkipReason::ReadOnly
        );
        assert_eq!(
            Stats::classify(&e(Errno::TXTBSY.raw_os_error())),
            SkipReason::Busy
        );
        assert_eq!(
            Stats::classify(&e(Errno::OPNOTSUPP.raw_os_error())),
            SkipReason::Unsupported
        );
        assert_eq!(
            Stats::classify(&e(Errno::NOENT.raw_os_error())),
            SkipReason::Vanished
        );
        assert_eq!(
            Stats::classify(&e(Errno::INVAL.raw_os_error())),
            SkipReason::Internal
        );
        assert_eq!(
            Stats::classify(&e(Errno::BADE.raw_os_error())),
            SkipReason::Internal
        );
        assert_eq!(
            Stats::classify(&e(Errno::IO.raw_os_error())),
            SkipReason::Io
        );
    }

    #[test]
    fn skips_are_counted_per_reason() {
        let s = Stats::new();
        s.skip(SkipReason::Permission);
        s.skip(SkipReason::Permission);
        s.skip(SkipReason::Io);
        assert!(s.had_skips());
        let text = s.render(false);
        assert!(text.contains("permission denied: 2"), "{text}");
        assert!(text.contains("I/O error: 1"), "{text}");
    }

    #[test]
    fn fresh_stats_report_no_skips() {
        let s = Stats::new();
        assert!(!s.had_skips());
    }

    #[test]
    fn warm_files_are_reported_as_unchanged() {
        let s = Stats::new();
        s.warm_skipped.store(2, Relaxed);
        let text = s.render(false);
        assert!(text.contains("skipped (unchanged): 2 files"), "{text}");
    }

    #[test]
    fn render_shows_counters_and_marks_dry_run() {
        let s = Stats::new();
        s.files_scanned.store(10, Relaxed);
        s.bytes_scanned.store(1024 * 1024, Relaxed);
        s.dedups.store(3, Relaxed);
        s.bytes_saved.store(2048, Relaxed);

        let wet = s.render(false);
        assert!(wet.contains("files scanned:"), "{wet}");
        assert!(wet.contains("10"), "{wet}");
        assert!(!wet.to_lowercase().contains("dry run"), "{wet}");

        let dry = s.render(true);
        assert!(dry.to_lowercase().contains("dry run"), "{dry}");
    }

    #[test]
    fn bytes_are_formatted_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}
