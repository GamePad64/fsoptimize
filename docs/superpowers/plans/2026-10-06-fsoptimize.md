# fsoptimize Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The `fsoptimize` binary: one invocation takes a tree to its optimal state — holes punched, files compressed, extents maximally shared — by composing the fsparse, fscompress, and fsdedup libraries in the fixed order sparse → compress → dedup, with per-phase and total reporting.

**Architecture:** Library orchestration (spec §2.1): fsoptimize walks once and drives each phase's per-file library functions directly; the dedup phase delegates to fsdedup's conveyor (which performs its own incremental walk — that walk is its hashfile-consistency mechanism and is cheap after phases 1-2 touched only some files). Prerequisite refactor: fscompress's orchestration moves from main.rs into its library (`fscompress::run::run(Config) -> RunResult`) mirroring fsparse's `Engine`+`run` shape, and a per-file entry is exposed for the composed walk; fsdedup gains a `setup` helper that builds its Stores/index/writer from a hashfile path (extracted from main.rs, which already does this wiring).

**Tech Stack:** Rust 2021, clap 4, rayon 1, fs-core + fsparse + fscompress + fsdedup (workspace crates), anyhow/thiserror, tracing, indicatif, signal-hook.

**Spec:** `docs/superpowers/specs/2026-10-05-fsoptimize-design.md` — read it first; §2.2 (fixed order), §2.3 (no compressibility prediction), §2.4 (ordering + accounting, not auto-skip) are binding.

## Global Constraints

- All new comments, doc comments, commit messages: **American English**.
- Phase order is FIXED: sparse → compress → dedup (spec §2.2). `--phases` selects a subset; within a subset the relative order is preserved.
- The tool inherits the no-property-mutation ruling (fscompress §2.1) and never mutates filesystem/dataset properties.
- A dry run writes nothing: no epoch bumps, no cache writes, no punches, no compressions, no dedup anchors (mirrors fsparse's dry-run no-write invariant, enforced at the same gate sites).
- Exit codes: 0 ok, 1 fatal, 2 skips under `--strict`, 130 interrupted.
- Environment: per-session `--build-dir`/CARGO_BUILD_BUILD_DIR; plain `/usr/bin/git` only; the appliance gates `FSCOMPRESS_ALLOW_NO_COMPRESSION=1` and `FSPARSE_ALLOW_NO_PUNCH` are honored by the underlying libraries and must be passed through in gate runs.
- This controller session may be registration-pinned to a worktree: if a `git` command against the fsoptimize worktree is refused, dispatch the file/command to the fsoptimize implementer (the owner-of-slot pattern).

## Review Focus

1. **Ordering invariant** — dedup never runs before compress completes; compress never before sparse; enforced structurally (sequential phases in one function), not by convention. Pinned by Task 4's ordering test.
2. **Phase composition correctness** — a file punched in phase 1 is not double-counted or re-read as "uncompressed" in phase 2; a file compressed in phase 2 dedups in phase 3 only against identically-compressed content. Pinned by Task 4.
3. **Dry-run writes nothing anywhere** — across all three phases' libraries, including the dedup hashfile (no epoch bump, no cache creation) and fsparse's cache. Pinned by Task 4.
4. **Equivalence with manual composition** — `fsoptimize` on a fixture ≡ `fsparse` + `fscompress` + `fsdedup` run by hand on an identical fixture (same end state, same counts within documented nondeterminism). Pinned by Task 4/5.

---

### Task 1: crate skeleton + CLI + plan rendering

**Files:**
- Create: `fsoptimize/Cargo.toml`, `fsoptimize/src/main.rs`, `fsoptimize/src/cli.rs`
- Modify: root `Cargo.toml` (members += "fsoptimize"; deps: fs-core, fsparse, fscompress, fsdedup path deps + clap/anyhow/thiserror/tracing/indicatif/signal-hook)

**Interfaces:**
- Produces: `cli::Args`: `paths: Vec<PathBuf>` (required), `--dry-run`, `--phases LIST` (default "sparse,compress,dedup"; parse/validate subset+order), `--hashfile FILE` (optional; enables fsparse cache + fsdedup anchors), `--min-hole-size SZ`, `--algo ALGO[:LEVEL]`, `--skip-shared`, `--min-match SZ`, `--block-size SZ`, `--anchor-rate N`, `--exclude GLOB` (repeatable), `--one-file-system`, `-j/--jobs`, `--strict`, `-v` (count), `--no-progress`.
- Produces: `plan::Plan { phases: Vec<Phase>, ... }` + `plan::render(&Plan) -> String` (the dry-run plan text: selected phases in order, one line each with what it will do).

- [ ] **Step 1: skeleton** (parse → validate → render plan → exit 0 placeholder)
- [ ] **Step 2: config/plan tests (TDD)** — phases parse+order+subset validation ("dedup,sparse" → reordered to canonical; unknown phase → error; empty → error); algo parse delegates to fscompress's parser shapes
- [ ] **Step 3: gates; commit** `feat(fsoptimize): crate skeleton, CLI, and phase-plan rendering`

### Task 2: library entry extraction (fscompress run; fsdedup setup)

**Files:**
- Modify: `fscompress/src/main.rs` + new `fscompress/src/run.rs` (extract orchestration into `fscompress::run::run(cfg: &Config, stop: &AtomicBool) -> Result<RunResult>`; main.rs keeps only parsing/exit codes)
- Modify: `src/main.rs` (fsdedup) + new `src/setup.rs` (extract the hashfile wiring from main: `fsdedup::setup::from_hashfile(path: Option<&Path>, cfg: &Config, dry_run: bool) -> Result<Stores-ish>` — Db open, epoch bump, fingerprint check, index+writer+pending construction, CapsCache seeding; exactly what main.rs:75-130 does today)
- Verify: `fsparse::run::Engine` is already library-shaped (no change expected)

**Interfaces:**
- Produces: `fscompress::run::run(&Config, &AtomicBool) -> anyhow::Result<RunResult>` (Config gains `paths`/`dry_run` fields — already has them)
- Produces: `fsdedup::setup::StoresBundle` — Db, DbWriter, SqliteIndex, pending map, CapsCache, epoch — plus `fsdedup::setup::from_args(...)`;
- Constraint: **behavior-preserving for both binaries** — `fsdedup` and `fscompress` CLIs must pass their entire existing suites unmodified (this is the same extraction pattern as A's Task 2).

- [ ] **Step 1: fscompress extraction** (move, don't rewrite; suite green unmodified) — RED not applicable (refactor), gates prove
- [ ] **Step 2: fsdedup setup extraction** (same; suite green unmodified)
- [ ] **Step 3: gates; commit** `refactor: library-run entries for fscompress and fsdedup setup`

### Task 3: composition engine

**Files:**
- Create: `fsoptimize/src/engine.rs`
- Modify: `fsoptimize/src/main.rs`

**Interfaces:**
- Consumes: `fsparse::run::{Engine, run}`, `fsparse::process::process_file` is internal to fsparse's Engine — the sparse phase drives `fsparse::run` scoped to its phases via Engine config; the compress phase drives `fscompress::run::run`; dedup drives `fsdedup::pipeline::run` via the setup bundle.
- Produces: `engine::run_phases(plan: &Plan, ...) -> PhaseReports` — sequential phases, each report aggregated; per-phase `--phases` filtering; total report per spec §3.

- [ ] **Step 1: engine with real phase delegation** (each phase = the tool's library run over the configured roots) + unit test: order invariant (a recording harness proves sparse→compress→dedup call order)
- [ ] **Step 2: dry-run plumbing test** — a Plan with dry_run propagates no-write into every phase (delegate each library's dry_run flag)
- [ ] **Step 3: gates; commit** `feat(fsoptimize): phase composition engine`

### Task 4: e2e — equivalence, ordering, dry-run

**Files:**
- Modify: `fsoptimize/src/main.rs` (e2e tests module)

**Interfaces:**
- Consumes: the composed engine on real btrfs tempdirs.

- [ ] **Step 1: e2e tests** — (a) `fsoptimize_equals_manual_composition`: fixture A via fsoptimize vs fixture B via fsparse+fscompress+fsdedup manual runs → same end state (block counts, hole maps, shared extents) within documented nondeterminism; (b) `ordering_dedup_last_shares_the_final_layout`: shared+compressed fixture — dedup only shares extents that phase 2 produced (pin: shared extents post-run have the phase-2 compression); (c) `dry_run_writes_nothing`: fixture stat/hash snapshot before+after — identical, including no hashfile creation and no cache writes; (d) stop-flag → 130 with report. RED→GREEN where applicable.
- [ ] **Step 2: gates; commit** `test(fsoptimize): equivalence, ordering, and dry-run invariants`

### Task 5: README + final verification

**Files:**
- Modify: `README.md` (new "fsoptimize" section: the fixed order rationale — spec §2.2 in user terms, per-phase flags passthrough, the compress-broke-sharing report line, dry-run plan; every documented flag matches the parser via --help diff)

- [ ] **Step 1: docs; flag diff**
- [ ] **Step 2: full gates + release build; live smoke on btrfs** (fsoptimize full run on a fixture tree; second run = no-ops); commit `docs: fsoptimize usage`
