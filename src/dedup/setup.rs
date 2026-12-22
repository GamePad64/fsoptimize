//! Hashfile wiring: everything the conveyor needs, built from a hashfile
//! path. Extracted from `main` so the composed tool can wire the same
//! stores without owning this binary; `main` calls the same entry.
// Items kept pub as the module API surface: platform arms and alternate
// routes the single fsoptimize binary does not exercise in this build.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use dashmap::DashMap;

use crate::core::db::{Db, DbWriter, Write};
use crate::core::fs::Capabilities;
use crate::core::fs::probe::probe;
use crate::core::id::FileId;

use crate::dedup::config::{Config, ConfigError};
use crate::dedup::index::sqlite::{PendingClaim, SqliteIndex};
use crate::dedup::pipeline::CapsCache;

/// Everything the conveyor needs for one run. Constructed by
/// [`from_hashfile`]; the caller keeps the bundle alive for the whole run
/// — dropping it deletes a temporary hashfile under the run.
pub struct StoresBundle {
    pub db: Arc<Db>,
    pub writer: Arc<DbWriter>,
    pub index: SqliteIndex,
    /// The pending-claims window shared between the index and the writer's
    /// eviction callback. Kept here for completeness; the index holds its
    /// own clone.
    pub pending: Arc<DashMap<u64, PendingClaim>>,
    pub caps_cache: Arc<CapsCache>,
    /// This run's epoch: bumped for a scan run, reused from the hashfile
    /// for a dedupe-only run.
    pub epoch: i64,
    /// The effective scan roots: as given, or the hashfile's inventory for
    /// a dedupe-only run (the caller walks these).
    pub roots: Vec<PathBuf>,
    /// Keeps the temporary hashfile alive; dropping it deletes the
    /// database (one-shot behavior). `None` when the caller named a
    /// persistent hashfile.
    _keep: Option<tempfile::NamedTempFile>,
}

/// Opens (or creates) the hashfile database and wires everything the
/// conveyor needs: the pending window, the batched writer, the anchor
/// index, the run epoch, the parameter fingerprint, the capability probe,
/// and the per-device capability cache.
///
/// `path` is where the database lives — `None` means a temporary one that
/// dies with the bundle (one-shot behavior); it should agree with
/// `cfg.hashfile`, which stays untouched for the rest of the run.
///
/// `dry_run` is the caller's no-write promise. This wiring performs only
/// the writes fsdedup has always performed at startup (the epoch bump and
/// the fingerprint's first store), and none of them are gated on it:
/// fsdedup's behavior is preserved exactly. A caller with a stricter
/// no-write contract (the composed tool's dry run) enforces it above this
/// layer.
pub fn from_hashfile(
    path: Option<&Path>,
    cfg: &Config,
    dry_run: bool,
) -> anyhow::Result<StoresBundle> {
    let _ = dry_run; // see above: the wiring is dry-run-invariant today

    // The hashfile: the given path, or a temporary one that is deleted at
    // exit (one-shot behavior). `_keep` must live to the end of the run —
    // dropping it deletes the database under the run.
    let (_keep, db_path): (Option<tempfile::NamedTempFile>, PathBuf) = match path {
        Some(p) => (None, p.to_path_buf()),
        None => {
            let f = tempfile::NamedTempFile::new().context("cannot create a temporary hashfile")?;
            let p = f.path().to_path_buf();
            (Some(f), p)
        }
    };

    let db = Arc::new(
        Db::open(&db_path)
            .with_context(|| format!("cannot open the hashfile database {}", db_path.display()))?,
    );

    // Dedupe-only takes its inventory from the database, not the command
    // line: populate the roots before validation, so an empty set there can
    // only mean "the hashfile holds no files" — remapped into exactly that
    // message below, instead of "no paths given". The caller's `Config` is
    // borrowed immutable; the effective one carries the populated roots.
    let mut effective = cfg.clone();
    if cfg.dedupe_only {
        effective.roots = db
            .paths()
            .context("cannot read the scanned files from the hashfile")?
            .into_iter()
            .map(PathBuf::from)
            .collect();
    }

    effective.validate().map_err(|e| {
        if e == ConfigError::NoRoots && cfg.dedupe_only {
            anyhow::anyhow!("the hashfile contains no scanned files; nothing to deduplicate")
        } else {
            e.into()
        }
    })?;

    // Parameter memory (spec §6): committed anchors mean something only
    // under the parameters and scope that produced them. The first run
    // stores the fingerprint; every later run must repeat it, or delete the
    // hashfile and rebuild. Dedupe-only skips the check: its roots were read
    // back from this very database, and its parameters were checked by the
    // scan run that filled it.
    if !cfg.dedupe_only {
        let fp = effective.params_fingerprint();
        match db
            .get_meta("dedup.params")
            .context("cannot read dedup.params from the hashfile")?
        {
            None => db
                .set_meta("dedup.params", &fp)
                .context("cannot store dedup.params in the hashfile")?,
            Some(stored) if stored != fp => bail!(
                "the hashfile {} was built with different parameters (meta key \
                 dedup.params: stored {stored}, this run {fp}); delete the hashfile \
                 to rebuild it",
                db_path.display()
            ),
            Some(_) => {}
        }
    }

    // Dedupe-only skips the probe: it hashes nothing, so the filesystem's
    // block size is irrelevant, and its files' devices are probed lazily
    // inside the conveyor (see `CapsCache`).
    let caps = if cfg.dedupe_only {
        None
    } else {
        let caps = probe_all(&effective.roots)?;
        effective.validate_against_fs(caps.block_size)?;
        Some(caps)
    };

    // Spec §5 ties the run-epoch bump to the walk: dedupe-only walks
    // nothing, so it reuses the stored epoch. Nothing is stamped with it in
    // this mode — stamping happens in the walk filter and the hashing stage
    // — and nothing may be purged for not having been seen.
    let epoch = if effective.dedupe_only {
        db.get_meta("dedup.run_epoch")
            .context("cannot read the run epoch from the hashfile")?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    } else {
        db.run_epoch_bump().context("cannot stamp the run epoch")?
    };

    // The pinned eviction closure (Task 5): as each batch commits, every
    // Anchor hash it contains leaves the pending window — strictly after
    // the commit landed, never before.
    let pending: Arc<DashMap<u64, PendingClaim>> = Arc::new(DashMap::new());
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
    let index = SqliteIndex::new(Arc::clone(&db), Arc::clone(&writer), Arc::clone(&pending))
        .context("cannot open the anchor index")?;

    // The roots are probed already (scan runs): seed their devices so the
    // dedup stage does not re-probe them. Other devices (a file that crossed
    // a filesystem boundary, or every file of a dedupe-only run) are probed
    // lazily inside the conveyor.
    let mut seeded = HashMap::new();
    if let Some(caps) = caps {
        for root in &effective.roots {
            // `from_walk`, not `from_metadata`: on Windows std's metadata
            // carries no identity, so `from_walk` opens the root instead —
            // which succeeds for a file root but FAILS for a directory
            // root (directories need FILE_FLAG_BACKUP_SEMANTICS, which
            // std does not pass). A no-op seed is fine: the per-device
            // cache then fills lazily from the conveyor's first probe on
            // that device. On Unix `from_walk` is the plain stat, so the
            // seed is free there, as it has always been.
            if let Ok(id) = std::fs::metadata(root).and_then(|md| FileId::from_walk(&md, root)) {
                seeded.insert(id.dev, caps);
            }
        }
    }
    let caps_cache = Arc::new(CapsCache::new(seeded));

    Ok(StoresBundle {
        db,
        writer,
        index,
        pending,
        caps_cache,
        epoch,
        roots: effective.roots,
        _keep,
    })
}

/// The CLI-shaped convenience: the same wiring, with the dry-run flag
/// taken from the configuration (what the fsdedup binary passes).
pub fn from_args(path: Option<&Path>, cfg: &Config) -> anyhow::Result<StoresBundle> {
    from_hashfile(path, cfg, cfg.dry_run)
}

/// The directory worth probing for FS capabilities for a given root.
///
/// `probe` creates a temporary file via `tempfile_in`, which requires a
/// directory. A file root (`fsdedup scan a.bin b.bin`) is not a directory
/// itself, so we probe its parent. A bare file name with no explicit
/// directory (`a.bin`) gives `parent() == Some("")` — an empty path that
/// `tempfile_in` will not accept, so that case also reduces to the current
/// directory.
fn probe_dir(root: &Path) -> PathBuf {
    if root.is_dir() {
        return root.to_path_buf();
    }
    match root.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Probes each root and requires that all of them sit on FSes with dedup
/// and the same block size.
pub fn probe_all(roots: &[PathBuf]) -> anyhow::Result<Capabilities> {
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
                "{} is on a filesystem that does not support block-sharing dedup",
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
