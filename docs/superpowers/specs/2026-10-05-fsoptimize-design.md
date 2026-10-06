# fsoptimize — the whole-tree optimizer (design)

Date: 2026-10-05
Status: design approved in discussion, pending spec review
The fourth and smartest member of the fsdedup family. The dumb tools each do
one thing to everything in scope; fsoptimize composes their libraries into
one pass with an ordering policy and shared-cost accounting, so a tree ends
up compressed, holed, and maximally shared in a single invocation.

## 1. Context and goal

Running the three dumb tools by hand in the wrong order undoes their work:
compression breaks dedup sharing, hole-punching after dedup un-shares zero
regions that were already shared, deduplicating before compression shares
extents that compression would immediately split. Getting a tree into its
optimal state — holes punched, files compressed, extents maximally shared —
is an ordering problem plus an accounting problem, and that is exactly what
fsoptimize owns.

Success criteria:

- `fsoptimize --dry-run /data` produces a phase plan with per-phase
  estimates and changes nothing.
- One invocation takes a tree from any state to: zero-runs are holes, data
  is compressed under the filesystem's current properties, identical content
  shares physical extents — and a second invocation is a near no-op (warm
  hashfile, all files already in shape).
- No phase undoes a previous phase's work (the ordering contract, §3).
- Every byte of sharing broken by the compress phase is reported, as in
  fscompress.

## 2. Decisions and rationale

### 2.1 Library orchestration, not subprocess calls

fsoptimize links `fs-core` plus the libraries of fscompress, fsparse, and
fsdedup and runs the phases in one process: one shared hashfile, one shared
hashfile, phase transitions without re-executing or re-parsing anything (amended 2026-10-06: v1 ships per-phase walks — each library entry walks the tree itself; the walk is metadata-cheap next to phase work, and the shared hashfile is what actually carries state between phases). The three
dumb binaries remain for manual use; fsoptimize is their composed form, not
their wrapper. This is what makes the cost/benefit accounting possible —
the phases share extent maps, file identity, and the database.

### 2.2 The order is sparse → compress → dedup

Fixed in v1, not configurable:

1. **Sparse first.** Zero runs become holes at zero cost (fsparse's punch is
   a metadata operation). Doing this first means the compress phase never
   wastes work compressing zeros, and the dedup phase never shares zero
   extents that are about to become holes.
2. **Compress second.** Compression rewrites data extents under the current
   filesystem properties; holes survive it untouched (they are not data).
3. **Dedup last.** Sharing only makes sense on the final layout, and
   compressed extents can only be shared with identically-compressed
   extents — deduplicating before compressing would share extents that the
   compress phase immediately splits. Dedup is also the only phase whose
   warm re-run behavior depends on the hashfile, so it benefits most from
   being the final phase.

### 2.3 No compressibility prediction — the filesystem already has heuristics

zstd and the filesystems carry their own incompressibility heuristics, and
they are the authority: a tool-side sample-compression estimator would
duplicate them, disagree with them, and mislead the user. Two practical
consequences:

- On btrfs, fscompress's ioctl path (`BTRFS_IOC_DEFRAG_RANGE` with the
  compress flag) carries `defrag -c` semantics, which — per the btrfs
  documentation, to be re-verified on live btrfs during implementation —
  applies compression without the write-path heuristic. That is the
  by-file answer to the well-known pain of `compress=zstd` silently
  rejecting compressible files and users resorting to `compress-force`.
  Where the heuristic *should* win (truly incompressible data), the user
  opts out per invocation with `--algo` absent.
- fsoptimize's reporting shows what actually happened (allocated-before →
  allocated-after per phase), not what was predicted.

### 2.4 The "smart" in v1: ordering, accounting, thresholds — not predictions

fsoptimize decides: the phase order, which files go to which phase (already-
compressed files skip phase 2; unchanged files skip everything warm), and
it surfaces the one real trade-off with numbers — the compress phase's
broken-sharing total next to its compression win — so the human decides
whether the net was worth it. It does not predict ratios, and it does not
auto-skip files whose sharing outweighs compression: that judgment needs
the actual numbers, which exist only after the phase ran.

### 2.5 Flags, not a config file

All thresholds and options are CLI flags, consistent with the family. A
policy file arrives when the set of knobs has settled.

## 3. Architecture

```
fsoptimize (single binary)

 one shared hashfile; each phase walks the tree itself
   │
   ├─ Phase 1: fsparse library — punch zero runs ≥ threshold
   ├─ Phase 2: fscompress library — recompress under current FS properties
   │            (reports bytes newly unshared per file)
   ├─ Phase 3: fsdedup library — hash changed files into the shared hashfile,
   │            match and FIDEDUPERANGE the final layout
   │
   └─ per-phase and total report: holes, allocation delta, sharing broken,
      dedup savings, skips
```

- The hashfile is the same single database (fs-core `files` table +
  `dedup.*`/`sparse.*` namespaces): phase 1's seen-cache and phase 3's
  anchors coexist per the shared-database ownership rules.
- Phases run sequentially in-process; within a phase, parallelism is the
  phase's own (`-j`). Phase boundaries are natural progress/checkpoints.
- `--dry-run` plans all three phases (walk + detection, no mutations) and
  prints the plan with per-phase estimates — including which phases would
  be no-ops on this tree.
- `--phases` selects a subset (e.g. `--phases sparse,dedup`) for reruns.

## 4. CLI (sketch — finalized in the implementation plan)

```
fsoptimize [OPTIONS] <PATHS>...

  --dry-run            plan and report; change nothing
  --phases LIST        subset of sparse,compress,dedup (default: all, in order)
  --hashfile FILE      shared database (sparse cache + dedup anchors);
                       absent: no warm behavior, honest one-shot
  --min-hole-size SZ   passthrough to the sparse phase (default: fs block)
  --algo ALGO[:LEVEL]  passthrough to the compress phase (btrfs-only, §2.3)
  --skip-shared        compress phase: leave shared-extent files alone
  --min-match, --block-size, --anchor-rate   passthrough to the dedup phase
  --exclude, --one-file-system, -j, --strict, -v, --no-progress
```

## 5. Testing

- **Ordering contract** (the core invariant): a fake-backend fixture where
  the naive order (dedup → compress) loses work and the fixed order does
  not; the test pins that dedup runs strictly after compress completes and
  compress after sparse.
- **Phase composition on shared state**: a file punched in phase 1 is not
  re-counted or re-read in phase 2; a file compressed in phase 2 is deduped
  in phase 3 against identically-compressed content only.
- **Dry-run plan**: phases that would be no-ops are reported as such.
- **Integration**: three-invocation manual equivalence (fsparse + fscompress
  + fsdedup by hand) versus one `fsoptimize` on identical fixtures —
  same end state.
- Per the KNOWN-ISSUES testing rule: positive tests run once disabled
  (must fail); absence tests once against triggering fixtures (must fail).

## 6. Explicit non-goals (v1)

Compression-ratio prediction (§2.3 — the filesystem's heuristics are the
authority); automatic skip decisions from cost/benefit predictions (§2.4);
a config/policy file (§2.5); scheduling, daemons, systemd units; mutating
filesystem/dataset properties (fscompress §2.1 ruling applies here too);
btrfs snapshot hash-copying; anything cross-filesystem.

## 7. Placement

Binary crate `fsoptimize` in the workspace; depends on `fs-core` and the
libraries of the three dumb tools. Spec travels to its own branch when
implementation starts (after fsparse and fscompress, per the roadmap).
