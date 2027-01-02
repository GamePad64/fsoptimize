# AGENTS.md

Guidance for AI coding agents working in this repository.

## What this is

`fsoptimize` is a whole-tree optimizer: one invocation composes the sparse,
compress, and dedup phases in the fixed order **sparse → compress → dedup**.
It is the umbrella binary over the fsparse / fscompress / fsdedup family:
a thin binary (`src/main.rs`) over libraries — it parses the CLI, validates
config, wires progress + stop flag, prints the plan and reports, and maps
the outcome to an exit code. All real work lives in the phase modules.

## Layout

- `src/main.rs`, `src/cli.rs`, `src/plan.rs`, `src/engine.rs` — binary
  entry, arg parsing/config, plan rendering, phase orchestration.
- `src/sparse/` — punch/materialize zero regions (`fallocate(PUNCH_HOLE)`
  and per-OS equivalents), zero detection, cache, probe.
- `src/compress/` — per-OS compression backends (btrfs, f2fs, ntfs3/WOF,
  APFS decmpfs), decompress (`--algo none`).
- `src/dedup/` — block-level dedup via reflink ioctls (`FIDEDUPERANGE`,
  `FSCTL_DUPLICATE_EXTENTS_TO_FILE`, `clonefile`), SQLite hashfile
  conveyor, matching, planning, acting.
- `src/core/` — shared plumbing: walking (`walk.rs`), SQLite db (`db.rs`,
  `db/`), filesystem primitives (`fs/`, per-OS under `fs/os/`).
- `src/testsupport/` — shared test helpers (incl. Windows VHD harness).
- `docs/KNOWN-ISSUES.md` — standing record of deliberate limitations and
  known imperfections. Read before "fixing" anything listed there.
- `docs/superpowers/specs/` — design specs with rationale, one per major
  feature. Read the relevant spec before touching its area.

## Commands

```bash
cargo build                     # build
cargo nextest run               # tests (nextest, not cargo test; CI uses it)
cargo clippy -- -D clippy::all -D warnings -A clippy::pedantic   # lint gate
cargo fmt --all                 # formatting gate
cargo deny check                # licenses/advisories gate
prek run                        # all pre-commit hooks (clippy, fmt, deny + file checks)
```

- Toolchain: `rust-toolchain.toml` is the single source of truth (stable,
  minimal profile); keep in sync with `rust-version` (MSRV) in Cargo.toml.
- Tests use `proptest` where noted; regression seeds land in
  `proptest-regressions/` — commit them when generated.

## Platform rules

- Code must build on **Linux, macOS, and Windows**. Never `#[cfg(unix)]`
  logic without considering the other targets. macOS links the system
  sqlite3 (rusqlite without `bundled`); Linux/Windows use `bundled` — see
  the `cfg(not(target_os = "macos"))` blocks in Cargo.toml before touching
  rusqlite features.
- **Probes, not allowlists.** Filesystem capability is decided empirically:
  try the real operation on a scratch file and let the kernel/volume
  answer, per volume. Do not add or trust filesystem-name allowlists, and
  never silently approximate an unsupported operation — skip loudly with a
  named reason in the report (e.g. `unsupported-fs`, `dedup unsupported`).
- Phase order is a design invariant: sparse → compress → dedup. Compression
  and sparseness compete; don't reorder without reading the design spec.

## Design invariants worth respecting

- Byte-misaligned duplicates are intentionally never found (fixed-offset
  blocks); tests assert this absence. See KNOWN-ISSUES.md.
- The report's `freed` is bytes newly shared per destination file, not a
  physical `df` delta. See KNOWN-ISSUES.md.
- Interruption must be safe at any point — every phase's writes are atomic.
- Writes are atomic / copy-swap where the filesystem lacks in-place
  ioctls; keep that pattern for new backends.

## Conventions

- Commits follow Conventional Commits; releases via release-plz, changelog
  via git-cliff (`cliff.toml`).
- End every file with a newline (`end-of-file-fixer` hook).

## Memory notes for this repo

- Always `git pull --rebase` before pushing; don't ask.
