# Product boundaries

Fleetix targets topology, validation, planning, export, trust, shared adapters,
and configurable deployment with a conventional NixOS backend. It provides
a generic fleet Rust library and standalone CLI.

The opt-in [deployment slice](DEPLOYMENT.md) exposes recoverable NixOS and
standalone Home Manager activation. The service-surfaces backend pairs persistent
NixOS service guests and promotes exact outputs with a separate versioned
policy/journal. See [SERVICE_SURFACES.md](SERVICE_SURFACES.md). Existing
`Deployment` topology describes service intent/ingress, not operation state.

The optional `build-train-native` construction layer composes published
`nix-manager-core` and provides explicit immutable service and connection
contracts, a standalone lifecycle, and a NixOS module. See
[BUILD_TRAIN.md](BUILD_TRAIN.md). Callers own publication, target transfer, live
resource admission, and activation until those deployment slices are extracted.

## Layering

- Fleetix runs independently of canix-toolbelt and Canix. Explicit topology,
  source, state, tool, and policy inputs replace assumptions about paths, users,
  repos, or fleet names.
- canix-toolbelt layers architecture conventions and reusable integrations on
  Fleetix. It must not contain a second generic deployment engine.
- Canix calls shared libraries with its own fleet data and policy.
- Specialist engines (Nix management, secrets, Crossbow, Harbor) keep ownership.
  Fleetix need not absorb every crate.

Simit CI publishes public Rust libraries to crates.io for versioned Cargo
dependencies. Flakes supply Nix modules and packaging, not Rust sources.
Libraries return typed results and errors; frontends own parsing and presentation.
Reuse libraries directly, not via another product's CLI or consumer globals.

## Extraction acceptance

Extract vertical slices; migrate the consumer immediately after publication.
Keep command/output/role contracts, attempt identities, checkpoint schemas,
GC roots, stage order, and resume behavior. Frontends activating the same host
must contend on the same kernel lock. Consumer guards stay explicit extensions with stable
identities.
Remote delegation requires protocol compatibility and builder-first rollout.

Test independent synthetic consumers using registry dependencies, without a
Canix checkout or Nix source injection. Library compilation and pure operations must
work without Nix; deployment may call explicitly configured Nix/SSH tools.
Track implementation and target status separately until all gates pass.

## Construction policy upgrades

The optional build-train runtime uses wire protocol version 2 and on-disk journal
version 3 (`train.json` snapshot + epoch-tagged `train.wal` and `train.wal.commit`).
Policy is an immutable execution/admission identity, not editable under queued
work. The crash-only coordinator journals scheduling state for one policy; Nix
already deduplicates store outputs.

On startup, a different journal version (including v2), policy or aging value,
an unparsable journal or WAL, or an interrupted handover marker triggers a
reset. For a parsed snapshot rejected at startup, the coordinator logs its
version, policy, request count and fence. Other discards log the reason. It
then removes `train.json`, `train.wal`, `train.wal.commit`, `rollover.json`,
`archive/` and legacy `rollovers/`. It starts empty and prunes all
coordinator-owned request/output GC roots absent from the fresh journal, leaving
caller-owned `attempts/` roots and `preparation/` untouched. Policy changes need
only an ordinary unit restart;
there is no drain, fence token, snapshot, or offline handover for the change.

Fences record deadlines and expire so dead owners cannot block dispatch forever.
The owning attempt refreshes the fence while it holds it. Retirement archives
last only until their roots are released.

## Generic auto-healing primitives (`fleetix::healing` and `fleetix::ops`)

`fleetix::healing` provides fleet-agnostic supervision and recovery with
`default-features = false`:

- `healing::liveness`: verify `(pid, start_ticks, boot_id)` across PID reuse and
  reboots. Parse raw Linux `/proc/<pid>/stat` bytes; fail closed
  (`Liveness::Indeterminate`) if `/proc` cannot be verified.
- `healing::watchdog`: multi-signal stall detector (`output_bytes`, `mtime`,
  `cpu_ticks`, `io_bytes`, `live_processes` across process trees or cgroup v2)
  with bounded kernel `wchan` and `cmdline` diagnostics.
- `healing::coalesce`: order-preserving last-writer-wins batching per key. Preserve
  sibling keys in multi-key items, exclude superseded items from solo fallback,
  and cap deferrals to prevent starvation.
- `healing::retry`: bounded exponential-backoff retry and quarantine state
  machine separating `Transient`, `Stalled`, and `Terminal` failures.
- `healing::reconcile`: fail-closed classification of stranded work. Auto-heal
  finished workers, unstarted non-mutating runs, interrupted drops, and stalled
  non-mutating workers. Require operator reconciliation for dispatched external
  mutations without verified outcomes. `YieldTracker` keeps interactive-priority
  yielding bounded and fair.
- `fleetix::ops`: spool inspection (`running`, `phase_exists`, `summarize`) and
  safe recovery (`requeue`, `complete_dropping`), exposed via `fleetix ops inspect`
  and `fleetix ops heal`.
