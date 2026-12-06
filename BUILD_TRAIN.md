# Shared native construction

Fleetix coordinates independent deployment attempts on the builder. When a
second admitted request joins, shared ready dependencies gain priority. The
coordinator never preempts running work; bounded aging prevents starvation.
Each request is ready as soon as its own exact outputs are valid.

## Features and ownership

| Cargo feature | Capability |
| --- | --- |
| `build-train-runtime` | Private coordinator, client, durable journal and preparation receipts |
| `build-train-native` | Native Nix backend, connection/service contracts and policy identity |
| `build-train-cli` | Typed standalone lifecycle commands; combine with `cli` for the `fleetix` executable |

The production `fleetixCrate` enables `cli,build-train-cli`. Pure scheduler
users can disable default features. Native graph discovery, substitution, and
realization use published `nix-manager-core`, without Toolbelt or Canix checkouts.

The caller freezes and roots source, evaluates exact derivations, runs live
preflight and host admission, publishes/transfers outputs, and owns target
activation and its execution lease. Construction success is not deployment
acceptance. `MemoryMax` limits coordinator-side processes; external admission
policy controls Nix daemon builders.

## Builder service

Import `fleetix.nixosModules.build-train` and configure an existing operator:

```nix
fleetix.services.buildTrain = {
  enable = true;
  user = "operator";
  builder = "builder";
  admissionContract = qualifiedHostAdmissionIdentity;
  workers = 2;
};
```

The flake module defaults to its production package; direct imports of
`modules/build-train.nix` require `package`. The socket accepts only the service
UID. Configure root/operator routing and external resource admission explicitly.

Defaults preserve existing deployments:

- service: `fleetix-build-train.service`;
- socket: `/run/fleetix-train/coordinator.sock`;
- durable state: `/var/lib/fleetix-train`;
- contracts: `/etc/fleetix-train/connection.json` and `service.json`;
- direct roots: `/nix/var/nix/gcroots/per-user/<operator>/fleetix-train`.

Set ownership locations with `runtimeDirectory`, `stateDirectory`, and `gcRoots`.
The NixOS service keeps its private runtime directory on stop, preserving the
socket lease inode and operator-owned parent across restarts. Reboot clears
`/run`; start and stop the service to reprovision its private runtime directory. Any coordinator
configuration change restarts the unit. A policy change discards the foreign
journal rather than failing closed.

### Operator user service

Set `fleetix.services.buildTrain.serviceScope = "user"` to run the coordinator
under the operator's user manager. The default `"system"` preserves system-mode
policy identities. User mode enables lingering for the selected operator and
restricts the global user unit with `ConditionUser`. Use
`systemctl --user start|stop|restart fleetix-build-train.service` and
`journalctl --user -u fleetix-build-train.service`, without sudo.

Socket, journal, preparation, and GC-root paths stay unchanged. System tmpfiles
creates their private operator-owned directories, including `/run` after each
boot. The user unit avoids `RuntimeDirectory` and `StateDirectory` so stopping it
preserves recovery state and lock anchors. Private temp directories require user
namespaces (`security.allowUserNamespaces`). Nix clients use the system daemon
socket; ordering against user `nix-daemon.service` does not order the system daemon.

Changing manager scope changes policy. Activate the new configuration and restart
the selected unit. The coordinator discards the old journal; no offline handover
is needed. The initial handoff still requires permission to stop the old unit
and activate its replacement configuration. Never run both managers on one journal.

User mode keeps the coordinator memory ceiling and stop/retention semantics,
without moving Nix daemon builders or granting host-resource authority. Before
enabling it, qualify cgroup ancestors, aggregate host budget, CPU/IO/swap policy,
and network routing. A per-user ceiling alone cannot preserve a system-slice
aggregate budget. Record effective policies in `admissionContract`.

## Request lifecycle

Clients use the selected builder's connection contract. Requests join the same
coordinator with separate attempts and sources, without manual train names or
request merging.

The caller supplies a JSON `Request`, using exact store identities:

```json
{
  "attempt": "deployment-attempt-unique-id",
  "target": "host-a",
  "source": "/nix/store/…-source#nixosConfigurations.host-a",
  "roots": ["/nix/store/…-nixos-system-host-a.drv^out"],
  "activates": true
}
```

Replace ellipses with immutable store paths. Dynamic and floating outputs are
unsupported. Restoration-only work never falls back to compilation. Sibling
outputs of one derivation cannot compile concurrently.

```text
fleetix build-train register --connection /etc/fleetix-train/connection.json --request request.json
```

Registration durably holds source/derivation evidence without scheduling priority
or dispatch. Side-effect-free native source and derivation/named-output
validation precedes durable intake. Malformed identities create no
journaled request or root namespace. The coordinator journals valid intake before creating initial roots
and the full ownership graph before creating dependency/output roots. Preparation stays
held until retention finishes. Cancellation, timeout, and partial retention
failure leave enough evidence to retire after planner exit, even across restart.

`register --wait-seconds N` bounds delivery, planner queueing, and preparation
(default 86400, range 1–86400). Allow for the planning deadline and expected
queueing. Timeout, SIGINT, or SIGTERM only detaches. Check the same attempt with
`status` before retrying; repeat `register` with the same frozen request to await
preparation. `Client::register_for` applies the same explicit, interruptible
deadline. Pruning fully disconnected registration sockets frees capacity for
reattachment and controls without dropping durable requests.

After the caller's live checks pass:

```text
fleetix build-train admit --connection /etc/fleetix-train/connection.json --attempt deployment-attempt-unique-id
fleetix build-train wait --connection /etc/fleetix-train/connection.json --attempt deployment-attempt-unique-id --wait-seconds 3600
```

`wait` observes only that request. Timeout, SIGINT, or SIGTERM detaches without
cancelling construction. Failed completion and cancellation return nonzero.
`status` succeeds with terminal evidence even on failure.

Explicit `cancel` removes only that request's interests; running shared work
finishes. Explicit `retry` clears only that request's terminal failure and
returns it to held admission. Rerun live checks before `admit`. `retire` releases
only that attempt's train-owned roots and is idempotent: unknown attempts are
successful no-ops. Callers own their deployment roots.

`requests/<sha256(attempt)>/` roots only the request's source and requested
derivations; planned derivations are in their closure. Shared `outputs/` roots
reserve every live named output just before its derivation builds and reroot it
when the store confirms it exists. Reservations dangle during builds and, on
failure, until node retirement. Startup reserves outputs of interrupted
dispatches. Failed completions reroot every existing live output because partial
substitution can fetch other nodes' outputs. Merely planned outputs have no
roots, so dangling-root cleaners (`nh clean`) cannot strip pending retention.
Startup and every `retire` prune request directories and output roots no
journaled request or node owns, including directories left without release
and older per-path roots. Non-root entries stay for inspection. Retirement
archives last only until root release is durable, bounding history.

## Activation and recovery

`drain --attempt ID --wait-seconds N` sets a durable activation fence before
waiting for workers. On timeout or uncertain delivery, inspect status; never
assume release. `authorize-activation` checks construction readiness without
acquiring the host execution lease or activating. `release-fence --token TOKEN`
is idempotent: release retries succeed if that token no longer holds the fence.

Fences record deadlines (`fenceSeconds`, default 3600). Each scheduling tick
and startup drops expired fences and resumes dispatch, so dead owners cannot
block builders forever. Cancelling a drained owner releases its fence immediately.
The holding attempt refreshes its deadline; other attempts are refused
(`builder fenced by …`). Allow more time than the expected drain and activation.

## Auto-healing

The coordinator sweeps periodically. Run `fleetix build-train heal --connection PATH`
or `Command::Heal` for an on-demand sweep with a structured `HealReport`:

- **Superseded activation pruning (`autoCancelSuperseded`, default `true` in the NixOS module):**
  cancel pending activating requests superseded by a newer activating request for the same
  target so obsolete closures don't consume builder capacity.
- **Abandoned held-request expiry (`heldTtlSeconds`, default `1800`):**
  cancel held `Register` requests whose caller vanished without `Admit`, freeing
  `queueLimit` capacity and preventing indefinite GC-root retention.
- **Terminal request auto-retirement (`terminalTtlSeconds`, default `3600`):**
  retire `Ready`, `Failed`, or `Cancelled` requests with no active fence or
  running work and prune their request/output GC roots.
- **Orphaned & shutdown worker cancellation (`cancelOrphanedWorkers`, default `true`):**
  when a dispatch loses all live interests or the coordinator gets `SIGTERM`/`SIGINT`,
  the native backend cancels the worker process group (`SIGINT` → `SIGKILL` drain
  via `nix-manager-core`) and returns the node to `Pending` without marking
  shared nodes `Failed`.
- **Coordinator worker deadline (`workerMaxSeconds`, optional):** enforces a
  per-dispatch coordinator ceiling even for non-native backends.
- **Non-wedging planner timeouts:** a timed-out planner retains its per-attempt
  `Retry`/`Retire` safety lock until exit without starving unrelated registrations.
- **Systemd liveness watchdog (`watchdogSeconds`, default `120`):** the
  coordinator emits `READY=1`, periodic `WATCHDOG=1`, and `STOPPING=1` over
  `$NOTIFY_SOCKET` so systemd automatically restarts a wedged coordinator.

`HealingConfig` lifecycle settings are omitted from service JSON when disabled
and do not change the version-2 `policy_identity` digest.

The crash-only coordinator journals scheduling state for one policy, not
recovery evidence. Nix already deduplicates store outputs. Startup resets a
journal with the wrong version (currently version 3; v2 is discarded), policy
or aging value, an unparsable journal or WAL, or an interrupted handover marker.
For a parsed snapshot rejected at startup, the coordinator logs its version,
policy, request count, and fence to stderr. Other discards log the reason. It
removes `train.json`, `train.wal`, `train.wal.commit`, `rollover.json`,
`archive/`, and legacy `rollovers/`; starts empty; and prunes all coordinator-owned
GC roots absent from the fresh journal. Caller-owned `attempts/` roots and
`preparation/` stay intact. Policy changes need only an ordinary unit restart,
not drain, a fence token, or offline handover.

Use `build_train::native::{Connection, Service, serve, policy_identity}` and
`build_train::runtime::Client` directly. Replies from another policy or protocol
fail with `runtime::POLICY_CHANGED`; `runtime::is_policy_changed` separates that
from transport errors. Frontends can present typed `build_train::cli::execute`
results themselves. Wire protocol and positional policy serialization stay
at version 2; on-disk journal snapshots (`train.json` + WAL) use version 3. A
missing fence deadline counts as expired.
