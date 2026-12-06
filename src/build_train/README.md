# Shared construction trains

`build_train` schedules dependencies across independent deployment requests.
Optional `build-train-runtime` adds a Linux builder-local coordinator,
authenticated Unix-socket library client, durable state, and exact-identity
preparation receipts. The backend owns Nix mechanics; consumers own fleet
policy and deployment stages.

## Contract

- Each coordinator has an immutable builder/store/admission policy and rejects
  mismatched protocols or policies. Private directories/socket and Linux peer
  credentials initially limit operators to one effective UID.
- Attempt, exact derivation/named-output goal, and train identity are distinct.
  Frozen revisions can share identical compatible goals. Requests carry no
  credentials or arbitrary commands.
- `Register` joins and prepares the graph without admission. `Admit` follows live safety
  checks; `Submit` combines both in one API for callers that passed admission.
- Intake durably reserves exact identity and activation order before planning.
  Wire protocol version 2 preserves client compatibility. On-disk journal
  version 3 (`train.json` + epoch-tagged WAL) keeps older coordinators from
  reading snapshots without replaying deltas. Bounded dedicated planners keep
  completions and controls responsive. A planning timeout fails only its request;
  the planner keeps its slot and roots until exit. Retry returns the request to
  held admission.
- Requests and replies fit a one-MiB frame. Before admission, planning rejects
  oversized root-output evidence and exposes the terminal failure through
  status. Wire diagnostics truncate at UTF-8 boundaries; full detail stays in
  the journal. Oversized retained replies return an explicit error rather than
  dropping a durable operation's acknowledgement.
- Capacity counts pending requests, including held/preparing work, not terminal
  history. Explicit `Retire` releases request-owned roots idempotently; unknown
  attempts are successful no-ops. The archive exposes status and blocks
  resubmission until release is durable. Retirement rejects live planners,
  running interests, and fence owners. Failed releases remain retryable after
  restart. Other requests and caller attempts keep their own pins; backends
  without scoped release keep roots.
  Activation tombstones prevent retirement from promoting older requests.
- Dispatch only ready frontier goals. Shared-first orders pending work; bounded
  aging eventually gives the oldest ready goal precedence. Ready roots win ties so requests finish
  independently. Running work continues.
- Restore-only parents prune build-only dependencies. Backends must prevent
  restoration from compiling source. Static named multi-output graphs work;
  unsupported forms return explicit errors. Joins change only needed outputs:
  unselected siblings and pruned dependencies cannot reclassify another request's
  pending source work. First use of an output can replace an unused plan.
- One derivation's named outputs occupy at most one worker at a time. On completion, recheck
  sibling outputs in the store before scheduling again. Shared-build priority counts each
  admitted request once across those outputs; restoration keeps exact-output priority.
- Disconnect detaches; cancellation removes one request's interests. Running goals
  finish, including work others still need. Failures propagate only through required
  dependencies; independent branches continue. Explicit retry returns to held
  admission. When retrying shared failures, other failed requests keep their
  terminal outcomes and capacity accounting until they explicitly retry, even
  after restart or successful shared reconstruction.
- Before dispatch, journal worker receipts with monotonically increasing
  generations. On restart, reconcile store validity and retained GC roots before
  redispatch. Old acknowledgements cannot complete a new generation.
- Journal intake before retaining source and requested-derivation roots. Root
  existing outputs in a shared namespace. Startup and retirement prune roots no
  journaled request or node owns. Retirement removes its archive when release
  is durable, bounding history.
- The newest submitted activating request supersedes older requests for the same
  target. Build-only requests do not supersede. Frontends authorize immediately
  before mutation under their shared target activation lease.

## Builder activation fence

`Fence` atomically stops dispatch, not intake. The caller waits a bounded time
for affected workers to drain, takes the existing target lease, activates,
reconciles the backend/policy, and releases the exact token. Timeout or failed activation
does not itself release the fence; the owner must verify the outcome before explicit release.
`release-fence` treats a token that no longer holds the fence as already released.

Fences record a deadline (`fenceSeconds`, default 3600). Each scheduling tick
and startup drops expired fences and resumes dispatch, so dead owners cannot
block builders forever. The holding attempt refreshes its deadline; other
attempts are refused. The drain deadline bounds socket connection, request
delivery, and status replies even with slow or partial replies. Zero wait allows
a five-second fence round trip but no worker wait. After an ambiguous reply,
inspect the request's existing fence before retrying.

## Crash-only policy changes

The journal caches scheduling state for one builder policy, not recovery
evidence; Nix already deduplicates store outputs. Startup resets if the journal
version differs (including a v2 journal), the policy or aging value differs,
an interrupted online handover marker exists, or the journal or WAL cannot be
parsed. For a parsed snapshot rejected at startup, the coordinator logs its
version, policy, request count, and fence. Other discards log the reason.
It removes the journal, `rollover.json`, `archive/`, and legacy
`rollovers/`. It starts empty and prunes all coordinator-owned request/output
roots absent from the fresh journal.
Caller-owned `attempts/` roots and `preparation/` stay intact. Policy changes
need only an ordinary unit restart. Policy or protocol mismatch returns
`runtime::POLICY_CHANGED` (`runtime::is_policy_changed`) to clients.

## Preparation receipts

Evaluation keys cover frozen source/input identity, attribute, evaluator, and
settings. Cargo keys cover immutable source, lockfile, toolchain, target,
features, exact command, and effective environment. Per-key kernel leases own
tasks. Reuse only passes; skips, failures, and interruptions are distinct and
never count as passes. Acquire evaluation leases only inside the work callback
and release before Cargo or realization.

## Verification and rollout

```sh
cargo test --no-default-features --features build-train-cli --test build_train --test build_train_runtime
cargo clippy --no-default-features --features build-train-cli --all-targets -- -D warnings
treefmt --ci
```

Tests cover late joins changing actual coordinator worker order, independent
completion, restored-parent pruning, cancellation, failure isolation, exact
outputs/revisions, same-target supersession, bounded fairness, held admission,
durable and expiring fences, foreign-journal discard with history and root
pruning, bounded retirement archives, restart reconciliation, typed policy
mismatch and preparation reuse.

Fixtures verify scheduling and lifecycle, not throughput gains. Qualifying real Nix
dispatch, builder-host activation, and performance requires the integration gate. Compare
per-host candidate/deployment latency, total completion time, preparation,
overhead, resource pressure, and fairness against sequential rebuilds and
ordinary concurrent Nix requests with identical source/cache conditions. Nix
already reuses identical store outputs.
