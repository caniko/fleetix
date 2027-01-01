# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Inspect VPN profiles and run commands in existing WireGuard namespaces with
  `fleetix-network` or `fleetix::network_exec`. The `network-exec` NixOS module
  restricts access to the configured operator and runs workloads as a separate user.

## [0.20.0] - 2026-12-23

### Added

- Declare offload pools in `Supply.clusters`. `fleetix::compute::cluster`
  reserves slots against live capacity and fences expired workers. A slot
  stays unavailable until the controller confirms the pod and volume are idle.
- `Supply::cluster_pools_for_runner` finds cluster pools by forge host and
  runner label in declaration order.

### Changed

- Only `ci-trusted` and `ci-public` cluster pools can bind a `runnerPool`.

## [0.19.0] - 2026-12-18

### Added

- The `nixos` feature exposes rebuild routing, staged activation, recovery checkpoints, deployment leases, SSH probes and dependency-ordered activation waves.

### Changed

- Operations default to `$XDG_STATE_HOME/fleetix/ops`. Pass `--spool` to inspect or heal a previously configured spool.
- `lib.services.resolveLocalHttpBackend` derives a loopback listener and
  HTTPS origin from an endpoint and site on the same host.
  `lib.hitkeep.serviceConfig` maps those values to HitKeep's NixOS options.
- `lib.modelRoles.resolve` selects a catalog route and effort for a role.
  It checks the protocol, capabilities and privacy against the caller's
  requirements. A requested profile must specify a supported effort.

## [0.18.0] - 2026-12-12

### Added

- `fleetix::compute::evaluation` checks worker availability and calculates
  evaluation memory limits without counting the caller's reservation twice.
- `fleetix::deployment::gate` orders checks before speculative preparation
  and provides Nix arguments for remote evaluation and local builds.
- `fleetix mcp-serve --supply-only` serves only the supply tools (requires
  `--supply-root` and `--supply-inventory`, conflicts with `[PATH]`), skipping
  topology Pkl evaluation and omitting the base topology and host tools from
  discovery and dispatch.
- `fleetix::mcp_server::serve_handler_stdio` and
  `fleetix::mcp_server::serve_handler_io` expose the bounded newline-delimited
  JSON-RPC transport for downstream `rmcp::ServerHandler` servers.

### Changed

- The native build train skips dependencies behind restored outputs and
  checks store paths in batches. The coordinator now records changes in a
  write-ahead log. On upgrade it discards the old version 2 scheduling
  journal and starts empty. The client wire protocol remains at version 2.
- **Breaking (Rust API, `cli` + `mcp-server` features):**
  `fleetix::cli::Command::McpServe.path` changed from `PathBuf` to
  `Option<PathBuf>` and `Command::McpServe` gained `supply_only: bool`.
  Existing shell invocations remain compatible; Rust callers constructing,
  exhaustively matching, or reading `path` from `Command::McpServe` must update.
- Bounded MCP stdio framing now operates on raw bytes while keeping the
  inclusive 1 MiB (`MAX_STDIO_LINE_LENGTH`) wire cap across LF and CRLF frames:
  invalid UTF-8 lines are now handled by `rmcp` like other unparsable input
  (leaving the connection open instead of closing it), and unterminated EOF
  tails are discarded instead of dispatched.

### Security

- Update the native build train's `nix-manager-core` dependency to resolve
  RUSTSEC-2026-0620.
- Update `serde_json` in `Cargo.lock` to `1.0.157` to resolve RUSTSEC-2026-0649
  and RUSTSEC-2026-0650.
- Update `p521` in `Cargo.lock` to `0.14.1` to resolve RUSTSEC-2026-0662.

## [0.17.0] - 2026-11-25

### Added

- `fleetix::healing` provides generic, fleet-agnostic auto-healing primitives
  available with `default-features = false`:
  - `ProcessIdentity`, `ProcStat`, `Liveness`, `DeadReason`,
    `parse_proc_stat_bytes`, `read_proc_stat`, `evaluate_liveness`,
    `wait_channel`, `cmdline_summary`, and `descendant_pids` for PID-reuse-safe,
    reboot-aware, fail-closed Linux process liveness and stall diagnostics.
  - `WatchdogPolicy`, `ProgressSample`, `StallWatchdog`, `WatchdogVerdict`,
    `observe_files`, `observe_process_tree`, `observe_cgroup`,
    `cgroup_live_pids`, and `diagnose_stuck_pids` for progress-based stall
    detection.
  - `KeyedItem`, `CoalescePolicy`, `CoalescePlan`, and `coalesce_keyed` for
    last-writer-wins collapsing of stacked keyed requests while preserving
    multi-key siblings and causal ordering.
  - `RetryPolicy`, `RetryState`, `FailureKind`, and `RetryDecision` for bounded
    exponential backoff and circuit-breaker quarantine.
  - `StrandedObservation`, `RecoveryAction`, `classify_stranded`, `YieldPolicy`,
    `YieldDecision`, and `YieldTracker` for fail-closed stranded-run
    reconciliation and bounded interactive-priority fairness.
  - Zero-dependency `sd_notify` helper for systemd `READY=1`/`WATCHDOG=1`/
    `STOPPING=1` notifications.
- `fleetix::ops` gains `DROPPING`, `running`, `phase_exists`, atomic
  idempotent `requeue`, `complete_dropping`, `SpoolSummary`, and `summarize`.
  The `fleetix` CLI gains `fleetix ops inspect` and `fleetix ops heal`.
- `fleetix::build_train` gains opt-in coordinator self-healing:
  - `HealReport` and pure scheduler helpers (`cancel_superseded`,
    `expire_held`, `expired_terminal`, `has_live_interest`,
    `requeue_cancelled`), plus automatic release of a drained fence when its
    owner cancels.
  - `runtime::HealingConfig`, `Command::Heal`, `fleetix build-train heal`,
    cooperative worker cancellation via `Backend::realise_cancellable`
    (wired to `nix-manager-core 0.4.9`'s `Native::realise_cancellable`),
    clean cancellation of orphaned/timed-out/shutting-down workers without
    poisoning shared derivations, non-wedging timed-out planners, and periodic
    systemd `WATCHDOG=1` heartbeats.
  - `nixosModules.build-train` adds `heldTtlSeconds` (default `1800`),
    `terminalTtlSeconds` (default `3600`), `autoCancelSuperseded` (default
    `true`), `cancelOrphanedWorkers` (default `true`), `workerMaxSeconds`
    (default `0`), and `watchdogSeconds` (default `120`, setting
    `NotifyAccess = "main"` and `WatchdogSec`).

- Fleet topology can model DNS zones across multiple providers, record
  migration targets, and configure dynamic DNS by address family
  ([#62](https://github.com/caniko/fleetix/pull/62)).
- `fleetix::compute` adds topology-neutral placement contracts and tracks
  reservations, reconciliation, and wait queues. Callers retain control of
  placement and recommendation order
  ([#63](https://github.com/caniko/fleetix/pull/63)).

### Changed

- `build_train::RequestRecord` gains defaulted `updated_at`,
  `build_train::runtime::Config` gains defaulted `healing` (omitted from JSON
  when disabled), and `build_train::runtime::Reply` gains defaulted
  `healed: Option<Box<HealReport>>`. Code that constructs these structs by
  literal must set the new fields. Existing persisted journals and v2 policy
  contracts stay backward compatible.
- Optional `build-train-native` dependency `nix-manager-core` updated from
  `0.4.2` to `0.4.9` for cooperative build cancellation.
- `fleetix` and `fleetix-sidecar` now share Rust and Clippy lints without
  changing their public APIs or wire formats
  ([#64](https://github.com/caniko/fleetix/pull/64)).

## [0.16.0] - 2026-11-23

### Added

- `fleetix::oauth_client` provides Google OAuth 2.0 client credential
  validation, canonicalization (`{"installed": ...}`), Bitwarden (`rbw`) raw
  item parsing and retrieval, prioritized resolution across explicit files,
  encrypted stores (`SecretDecryptor`/`SecretEncryptor`), and `rbw`, private
  `0600` materialization wiped on drop, `gcloud`-backed GCP project and Drive
  API bootstrap (`bootstrap_gcp_drive_project`), and automated download
  discovery/capture with secure plaintext removal. Exposes
  `fleetix oauth google-client validate` and `bootstrap` under the `cli`
  feature.
- `Gpu.passthrough` reserves GPUs for VFIO guests (`GpuPassthrough`: PCI
  address, `vendor:device` ID, vendor, VBIOS source `device`/`vfct`,
  `repeatable`). Pkl, Rust validation and `lib.gpu.forHost` reject duplicate
  addresses and bad names; Rust validation and `lib.gpu.forHost` also reject
  the host's own render or media device. The Nix projection exposes
  `passthrough` (`{}` when absent). Rust `Gpu` gains a defaulted
  `passthrough` map.

## [0.15.0] - 2026-11-18

### Added

- **Breaking:** `Link.devices` lists non-host clients (such as phones) that
  join a link as WireGuard peers. Validation requires them to be clients with
  a public key, a unique address in the subnet and a name no host uses.
- `Topology::next_free_link_address` and `Topology::link_device_wg_config`
  allocate a device address and render its wg-quick configuration.

## [0.14.0] - 2026-11-17

### Changed

- **Breaking:** the transaction spool is `fleetix::ops`, replacing
  `fleetix::rops`: attended work the operator approves, not only root work.
  `Op` and `Request` carry `steps`, each a `Step { argv, note, root }`, in
  place of `commands` and `notes`. Every step needs a printable note, and
  `root` is explicit; a step without it runs as the approving operator.
  `Op::needs_root` tells the approver whether to ask for privilege at all.
  The spool moves under the operator’s XDG state directory. Old `rops` spool files are
  not read.

## [0.13.0] - 2026-11-17

### Added

- `rops::Op` and `rops::Request` carry `notes`, what each step does: one
  printable note per command, or none. Spool files without notes load as
  before and are written without the field. Code that builds either struct by
  literal must set it.

## [0.12.0] - 2026-11-16

### Added

- `supply::check_follows` refuses pins a consumer cannot lock. Observation
  records, on each direct flake input, the input names the repository's own
  `follows` reach through it (`follows`); the check compares them with the
  producer's root inputs in the `flake.lock` at the target revision, read from
  the producer's checkout. A behind direct consumer that follows a removed
  input is `blocked` with `dangling-follows: <input>/<name>`; an unreadable
  target is `unknown` and blocks nothing.
- `fleetix_supply_consumers` reports `follows`, `followsCheck` and `blocked`
  per item. `fleetix_supply_land` issues no work item for a blocked consumer
  and returns it under `blocked`, shaped like a landing command's skipped item;
  with only blocked consumers it runs nothing (`reason: "all-blocked"`). Land
  fetches a target revision the producer's checkout lacks (60 s bound).
- A producer without an observed checkout (a superproject component such as
  harbor-rs) is checked through a bare cache repository beside the snapshot,
  `producers/<sha256(coordinate)>.git`. Land fetches the target commit into it
  from `https://<coordinate>.git` or an alias, shallow and blobless;
  `fleetix_supply_consumers` reads the cache and never fetches.

### Changed

- `supply::ConsumerItem` gains `follows`, `follows_check` and `blocked`, and
  `supply::ConsumersReport` gains `follows_unknown`. Code that builds these
  structs by literal must set them. The `fleetix.supply-work-items.v1` file is
  unchanged.

### Fixed

- `rops::Source::from_env` leaves out a harness id the spool would refuse
  (T3's `mcp:launch:…` thread ids) instead of failing the request.

## [0.11.2] - 2026-11-14

### Added

- `fleetix::rops` owns the root-transaction ("rops") spool contract: `Op`,
  `Source`, `queue`, `validate`, `load`, `pending` and the `pending/`,
  `running/`, `done/` and `watch/` state names. It writes the exact files
  the operator approves, so another tool can queue a transaction; host
  lookup, approval, sudo and watchers stay with the caller.

## [0.11.1] - 2026-11-14

### Fixed

- Release `fleetix-sidecar` at the workspace version. 0.11.0 was tagged with the
  sidecar still at 0.10.2, so its crates never published; 0.11.1 ships the
  crash-only build train.
- `supply::observe` keys transitive flake pins by producer
  (`flake-input:transitive:<producer>`) instead of renumbered lock node keys,
  so refresh diffs no longer report pins that did not move, and producer
  aliases fold inside those ids.

## [0.11.0] - 2026-11-14

### Added

- `fleetix.services.buildTrain.fenceSeconds` (default 3600, 1–86400) bounds an
  activation fence. Every scheduling tick and startup drops an expired fence, so
  a dead owner cannot block builders forever; the owning attempt refreshes it.
- `build_train::runtime::POLICY_CHANGED` and `runtime::is_policy_changed` let
  clients tell a coordinator policy/protocol change from a transport error.

### Changed

- The build-train coordinator is crash-only. Startup discards a journal from
  another version, policy or aging value, an unparsable journal, or an
  interrupted handover marker, logs one line naming the old version, policy,
  request count and fence, and removes `train.json`, `rollover.json`, `archive/`
  and `rollovers/`. A fresh train then prunes every coordinator-owned request and
  output GC root it does not own. Caller-owned `attempts/` roots and
  `preparation/` are untouched.
- `release-fence` is idempotent: a token which no longer holds the fence is
  already released.
- `Retire` keeps an archive only while the root release is outstanding and
  removes it once that is durable; retiring an unknown attempt is a successful
  no-op. The NixOS module no longer pins `restartIfChanged`/`stopIfChanged`, so a
  policy change restarts the unit.

### Removed

- `fleetix build-train rollover` and the offline policy-handover machinery,
  including `build_train::native::rollover` and
  `fleetix.services.buildTrain.retainedDeployment` (now a removed option).

## [0.10.2] - 2026-11-13

### Added

- `fleetix_supply_consumers` takes `directOnly` to leave out transitive pins,
  which can make the result several times larger.
- Add the `fleetix_supply_land` Write MCP tool: it turns behind direct
  consumers of a producer revision into a `fleetix.supply-work-items.v1` file
  and runs an operator-configured landing command, enabled only by
  `--supply-land` alongside the supply flags.

### Fixed

- Build-train coordinator: a slow loop turn no longer drops queued replies,
  which clients saw as `truncated coordinator reply`. The IO deadline now
  bounds the peer, not the coordinator, and a turn's completions are
  journaled with one save instead of one per derivation.

## [0.10.1] - 2026-11-12

### Fixed

- Release archives: the GitHub release now builds and publishes the signed
  cargo-binstall archives (the previous tag's release workflow failed).

## [0.10.0] - 2026-11-11

### Added

- Add `nixosModules.boot-operations`: declarative one-shot operations that run
  during boot, before `systemd-user-sessions.service`, for migrations that are
  only safe while no session holds the affected paths. A live `switch` leaves
  them pending; each runs once per definition and failures retry on the next
  boot without blocking logins.
- Add `fleetix::status`: the serialized fleet operations snapshot (per-host
  health and running revision, service alerts read from Gatus endpoint
  statuses, pending privileged operations and the last nightly update run)
  with the judgements derived from it. The module performs no I/O.
- Add paired full-stack dev/prod service surfaces: optional host topology
  declarations, NixOS host/guest modules, immutable-output promotion and guarded
  recovery through the standalone `fleetix-surfaces` frontend. Persistent data
  and credentials stay surface-local; promotion never rebuilds or copies state.
  Exhaustive Rust `Host` literals must add `service_surfaces: None` or use
  `..Default::default()`; serialized hosts without the field remain compatible.
- Add the optional `mcp-server` feature: a composable Rust MCP server built on
  the official `rmcp` SDK (re-exported as `fleetix::mcp_server::rmcp`), and
  `fleetix mcp-serve PATH`, which serves an operator-selected topology snapshot,
  evaluated once at startup, over stdio. The packaged `fleetix` binary enables
  the feature. Downstream applications register typed handlers with their own
  authorization. See [MCP server](MCP_SERVER.md).
- `fleetix mcp-serve`: `fleetix_show` accepts a `fields` filter, and three
  read-only tools report the serving host's live memory
  (`fleetix_host_metrics`), cgroup v2 accounting (`fleetix_host_cgroups`) and
  kernel OOM kills (`fleetix_host_events`).
- Supply observation and history: `supply::observe` reads committed
  `flake.lock` and `Cargo.lock` pins through git with no network or Nix
  evaluation; producer nodes and aliases fold renamed repositories and mirrors
  into one canonical coordinate; capability documents gain optional
  `usageKinds` scoping; `Graph` deserializes so snapshots can be read back.
- Add `supply::diff`, the per-root snapshot store, and `supply::consumers`,
  with `fleetix supply observe`, `supply consumers` and `supply diff`. See
  [Supply facts](SUPPLY.md).
- `fleetix mcp-serve --supply-root DIR --supply-inventory FILE
  [--supply-facts F...]` registers the read-only `fleetix_supply_consumers`
  and `fleetix_supply_refresh` tools. Without the flags the catalog is
  unchanged. See [MCP server](MCP_SERVER.md).
- `fleetix.homeModules.mcp`: `fleetix.mcp.topologyServer.{enable,file}` registers
  `fleetix mcp-serve` as the `fleetix` server with `pkl` and `journalctl` on its
  `PATH`, so consumers stop wiring the binary by hand.
- `fleetix.services.buildTrain.serviceScope = "user"` runs the build-train
  coordinator under the operator's user manager (lingering enabled, controlled
  with `systemctl --user`, no sudo). The default stays `"system"`. User mode
  requires `security.allowUserNamespaces`, and changing scope needs the guarded
  rollover handover with `retainedDeployment.serviceScope`; see
  [BUILD_TRAIN.md](BUILD_TRAIN.md#operator-user-service).
- Publish prebuilt `cargo-binstall` archives from release tags: static musl
  binaries for `x86_64` and `aarch64` Linux, so `cargo binstall fleetix` and
  `cargo binstall fleetix-sidecar` install without a Rust toolchain.

### Fixed

- Build-train requests no longer root every planned path. A request roots its
  source and requested derivations; outputs are rooted in a shared namespace
  once they exist (or just before the build that produces them) and pruned
  with their last owning node. Startup, `retire` and failed builds reconcile
  roots, removing abandoned request directories and older per-path roots. A
  full-fleet request previously left ~115k roots, about 31k pointing at
  unbuilt outputs, which `nh clean` spent hours deleting each night; an output
  built after such a run stayed unrooted until the coordinator restarted.
- `build-train rollover` can adopt a stopped, idle journal which never took a
  drain fence. A fence requires a live request, so a train which finished and
  retired its work before the policy changed could not be handed over at all and
  the coordinator crash-looped on the persisted policy mismatch. Without a fence
  the handover still holds the coordinator and socket leases and rejects pending
  or running work; an existing fence still requires its exact token. `--token` is
  now optional and is rejected when no fence exists.

### Security

- Release `SHA256SUMS.txt` checksum manifests are minisign-signed and verified
  against the committed `keys/minisign.pub` trust root; release archives also
  carry cosign signatures and provenance attestations.
- Require tokio 1.53.3 for the AsyncFd I/O safety fix (RUSTSEC-2026-0386).

## [0.9.1] - 2026-11-07

### Added

- Add recoverable, opt-in NixOS and standalone Home Manager deployments:
  verifier-bound admission, retained original generations, trial activation,
  consecutive health checks, durable recovery and explicit maintenance retry.
  The pure `deployment` contract needs no default features; `deployment-cli`
  builds the target-local `fleetix-deploy` worker. See [DEPLOYMENT.md](DEPLOYMENT.md).

### Fixed

- Preserve Nix multicall command names when pinning immutable executables;
  classify recovery lock contention as deferred rather than failed activation.
- Document timer-based NixOS boot triggers to avoid activation self-waits and
  qualify worker-kill, reboot and no-sudo boundaries in a real disposable VM.

## [0.9.0] - 2026-10-31

### Added

- Add the optional `forge` feature and `fleetix::forge`, which lists Forgejo,
  GitHub and GitLab namespace repositories as normalized `Repository` records
  (size in bytes, visibility, fork, mirror, archived, empty, last update).
  `Filter` selects repositories by those fields, `pull_request_totals` counts
  Forgejo pull requests in any state, and `quota` returns the Forgejo user
  quota. Callers supply tokens.

## [0.8.0] - 2026-10-27

### Added

- `ProxyAction.fallbackEndpoints` lists ordered endpoints tried after
  `endpoint` when it is unavailable. Each is validated like the primary;
  repeats fail as `site.route_duplicate_fallback_endpoint` and differing
  `transport`/`tlsServerName` as `site.route_fallback_transport_mismatch`.
  The Nix `services.resolveProxyEndpoints` helper resolves the ordered set.
- `"lan"` `IngressScope` and `HttpAccess` values for private LAN ingress. LAN
  sites skip managed CNAME synthesis and public probes, and managed DNS fails
  as `site.lan_managed_dns`.
- Add `fleetix::supply`, which merges versioned `fleetix.supply-facts.v1`
  documents (nodes, edges, capability rows and errors) from independent
  producers into one graph. `gaps` reports each uncovered usage with its
  blocker as `fleetix.supply-gaps.v1`, and `walk` follows dependencies forward
  or backward as `fleetix.supply-path.v1`. The module needs only serde, so it
  builds without the `cli` or `pkl` features. [SUPPLY.md](SUPPLY.md)
  specifies the contract and a recommended blocker vocabulary.
- Add an optional topology `supply` section with `RunnerPool{forgeHost,
  labels, service?, metered}`, `BinaryCache{url, service?}` and
  `Budget{pools, minutesPerMonth}`. All default to empty, so existing
  topologies are unchanged. Validation adds `supply.unknown_service`,
  `supply.duplicate_runner_label` and `supply.unknown_budget_pool`. Supply facts
  join runner and cache nodes against it and report `unknown-runner` and
  `unknown-cache` (R6).
- Add `fleetix supply gaps|path|graph`. `gaps` groups by blocker or
  repository. `path` walks forward, or backward with `--reverse` (for example,
  who pins a revision). `graph` dumps the merged graph. Each `--facts` file
  holds one document or an array. `--topology` enables the runner and cache
  join, and `--max-age-days` warns about stale facts. Human output is Markdown
  tables; `--format json` prints the versioned report.
- Add `fleetix supply budget`, a `fleetix.supply-budget.v1` forecast per
  topology budget. It sums observed workflow minutes scaled to 30 days, plus
  planned updater qualification runs on metered pools. It also ranks reduction
  candidates (`duplicate-trigger`, `heavy-on-pr`, `failure-waste`,
  `timeout-waste`) by estimated savings.

### Changed

- **Breaking:** `IngressScope::Lan`, `HttpAccess::Lan` and the
  `HttpAction::Proxy::fallback_endpoints` field break exhaustive Rust matches
  and struct-literal construction.
- Run the CI, Nix build and prebuild workflows on push only for `trunk` and
  the simit updater's `simit/update/**` candidate refs. Pull request heads are
  validated once, by the `pull_request` run, which roughly halves the jobs per
  push to a PR branch. Trunk pushes still publish to Attic.

### Fixed

- Declare `BodyAssertion.operator` through a `BodyOperator` typealias so Pklr 5
  evaluates assigned operators; required inline string-literal unions fail
  there (jdx/pklr#332).

## [0.7.0] - 2026-10-18

### Changed

- Require pklx 0.2.1 and Pklr 5.2 for imported schema constraints.
  Evaluation options now accept a Ureq
  `agent` instead of a Reqwest `client`. HTTP rewrites and the CLI proxy option
  retain their existing interfaces. Evaluation runs on Tokio's blocking pool.
- Trace binary file reads and environment enumeration in persistent sidecar
  cache receipts as well as text reads, imports and globs.
- Use published Nix Manager Core 0.4.2 for the optional native build backend,
  sharing the current Forgejo and terminal dependency cohort with consumers.

### Fixed

- Remove the vulnerable ZIP 8 extraction implementation through ZIP 9.0.5
  and update Rustls to 0.23.46 for its four October advisories.
- Update rustls-webpki to 0.103.16 and webpki-root-certs to 1.0.10 for
  RUSTSEC-2026-0382 and RUSTSEC-2026-0383.

## [0.6.1] - 2026-10-08

### Added

- Add filtered frontier dispatch for caller-owned build placement. Excluded goals
  stay pending while dependency readiness, fairness, independent failures and
  named-output builder deduplication retain their existing semantics.

### Changed

- Generate bounded exact-source Nix qualification and independent workspace
  archive publishing with Simit 0.20.0. Candidate builds carry no publishing
  credential; protected publication verifies the signed source and releases the
  sidecar prerequisite before Fleetix.

### Fixed

- Declare the sidecar's existing README in its crates.io package metadata.
- Update the locked QUIC protocol dependency to address five upstream advisories
  and replace the yanked ChaCha20 dependency with its compatible patch release.

## [0.6.0] - 2026-10-07

### Added

- Expose native shared construction directly from Fleetix, with optional native
  and CLI features, standalone held registration/admission/completion, activation
  fencing and recovery commands, and a builder-local NixOS module.
- Bound completion waits across socket delivery and polling. Timeout and signals
  detach without cancelling durable work; unsuccessful terminal waits fail the
  process while status retains their evidence.
- Add `fleetix-sidecar`, an independent Rust CLI and library in a Fleetix Cargo
  workspace. Generate Pkl-to-Nix files without running Nix; check exact output
  bytes without rewriting sidecars or cache entries.

### Changed

- Preserve version-2 service/policy/protocol contracts while moving the generic
  native adapter into Fleetix. Existing ownership locations remain defaults;
  deployers can explicitly select their private directories and root namespace.
- Coordinate workspace publication in dependency order through Simit, with both
  crates using version 0.6.0 so the sidecar prerequisite publishes before Fleetix.
- Move the existing renderer, dependency-aware cache and atomic sidecar writer
  into the shared crate. Preserve `fleetix::pkl_to_nix` and the Fleetix CLI so
  Downstream configuration commands retain the same implementation and output.
- Qualify both workspace members in the Rust Nix gates and expose the standalone
  `fleetix-sidecar` package. Registry rollout requires publishing that prerequisite
  before its consuming Fleetix release.

### Fixed

- Prune fully detached registration waiters while preparation continues, freeing
  per-attempt and global connection budgets without cancelling durable requests
  or dropping live clients that have only closed their write half.
- Validate native intake identities before journaling, so a rejected malformed
  request cannot become an unrecoverable startup-retention obligation. Enforce
  Nix's store-name length and leading-component rules at that same boundary.
- Explicitly release drained coordinator leases on graceful stop so temporary
  fork-inherited file descriptions cannot block the replacement coordinator.
- Reject non-normalized GC-root namespaces during NixOS option checking, before
  invalid tmpfiles paths can reach activation.
- Reject noncanonical source, derivation and output-root evidence before creating
  request namespaces; unsuccessful terminal registration reattachments now fail
  the standalone command while preserving status evidence.
- Pin the active service executable, connection, operator and unit resource
  policy with `retainedDeployment` while staging an offline policy change.
  Bind operator identity inside the version-2 admission component and reject
  in-place operator custody transfers.
- Validate and durably journal initial intake before retaining source/derivation
  roots. Invalid or unjournaled requests create no roots; partial initial
  retention failure remains a known, retirable terminal request.
- Preserve the private runtime directory when the NixOS service stops, retaining
  the operator-owned socket lease namespace required for offline rollover.
- Persist the full planning ownership graph before creating dependency/output
  roots, so cancelled, timed-out and partially failed preparation can be retired
  after restart without orphaning roots. Dispatch stays held through retention.
- Let standalone registration use an explicit, interruptible `--wait-seconds`
  deadline (default 86400) covering queueing and planning instead of truncating
  valid service preparation to five minutes. Expiry detaches without cancellation.
- Keep existing unbounded library waits interruptible during stalled socket
  delivery, so legacy clients detach promptly without cancelling construction.
- Reject unrepresentable drain durations before establishing an activation fence
  instead of panicking in the library frontend.

## [0.5.2] - 2026-10-07

### Fixed

- Add an explicit offline policy rollover for a stopped, drained coordinator with
  an exact retained fence and terminal requests. Preserve the old journal,
  supersession, failures and archives before root release and initialize the new
  policy only after retirement succeeds. Interrupted handovers block startup and
  can be retried with the same checksum-bound evidence.
- Allow old-policy status and retirement against completed historical archives,
  while rejecting old request intake, admission, retry and activation. Keep IPC
  and journal version 2, and prevent repeated rollover from resetting new work.

## [0.5.1] - 2026-10-06

### Fixed

- Keep a failed build-train request terminal when its output is materialized by
  another worker or observed during restart. Capture the original failure in the
  request journal before importing store evidence; only that request's explicit
  retry clears it and activation still requires caller admission.
- Preserve these failures when recovering existing version-2 journals that stored
  the error only in a shared node, without changing the journal or IPC version.

## [0.5.0] - 2026-10-06

- Add a dependency-aware shared-construction library and optional authenticated
  builder-local coordinator, with late joins, bounded fairness, independent
  request completion, exact-output sharing, restart reconciliation, cancellation,
  durable activation fences and exact preparation receipts. The implementation
  retains separate consumer gates for production Nix and performance acceptance.
- Prepare graphs on bounded independent planners, keep control commands responsive,
  and recover held preparation across restart. Count active requests separately
  from terminal history; explicit retirement archives evidence before releasing
  request-owned roots and preserves activation supersession tombstones.
- Introduce the construction API in a new minor after the topology-only `0.4.0`
  release, preserving protocol and journal version 2.
- Bound root-output evidence before admission and return explicit oversized-reply
  errors. Keep terminal diagnostics readable over IPC while retaining their full
  detail in the durable journal.

## [0.4.0] - 2026-10-02

### Fixed

- Reject unknown GPU inventory vendors and media vendors absent from the
  declared inventory, matching the Nix route validation contract.

### Added

- Independent rendering routes with stable PCI render-node identities, shared
  Pkl/Rust/Nix conformance fixtures, and purpose-specific Nix route projections.
- Installed-system management routes with independent public recovery addresses,
  declared SSH ports, shared-link candidates, and enrolled runtime host-key checks.
- Explicit DNS-only publication targets, static address projections, and
  validation against competing DDNS, Pages, and explicit address-record writers.

### Changed

- GPU media routes now require stable PCI aliases instead of probe-order DRM
  node numbers. GPU inventory and compute vocabulary are constrained in Pkl.
- Rust consumers using `default-features = false` must enable `pkl` for
  evaluation/export and trust patching, or `health` for live probes. The default
  CLI retains both; lightweight GPU identity consumers need neither.
- Rust `Gpu` struct literals must supply the new `render` field or use defaults.
- Rust struct literals for `Host`, `Domains`, and `HttpSite` must supply the new
  management/publication fields or use their available defaults. Serialized
  topology remains compatible through defaulted fields.

## [0.3.0] - 2026-09-30

### Added

- Backend-neutral service profiles with visibility, domain affiliation,
  lifecycle exclusions, owned endpoint/site references, and typed health checks.
- Gatus inventory selection, public diagnostic redaction, stable history keys,
  collision detection, and endpoint/site coverage reporting.
- A host-local health library for systemd units, recent successful jobs,
  consumer health contracts, and literal-loopback HTTP/TCP readiness checks.
  Publication uses runtime bearer credentials, bounded concurrency, and external
  endpoint heartbeats, without redirects or proxy-environment credential leakage.

## [0.2.0] - 2026-09-30

### Added

- Optional `mcp` library feature with shared harness adapters and managed-entry
  reconciliation, also available through the standalone CLI.

### Fixed

- Render Hermes MCP timeouts as integer seconds, rounding fractional seconds up
  to match its NixOS option type without shortening the configured timeout.

### Changed

- The portable topology schema and Rust model include SSH access policy and
  public virtual-address placement, allowing consumers to import one schema.
- Pkl evaluation and sidecar generation now follow the entrypoint's declared
  imports, regardless of its filename. Use named imports (`import "Host.pkl"
as H`) in aggregates. The automatic fleet-specific flattening workaround is
  removed; custom sections and schema metadata are preserved in raw exports.
  Nix consumers can use the existing normalization facade for nullable fields.

## [0.1.0] - 2026-09-27

### Fixed

- Lock `rustls` at 0.23.45 to address RUSTSEC-2026-0285 before the first release.
- Reject DNS-dependent WireGuard endpoints and non-IPv4 NAT-PMP gateways before
  isolated namespace deployment
- Quote dynamic host keys in Pkl attribute syntax (`hub` -> `["hub"]`) in
  topology fixtures and Nix checks

### Added

- Local-access policies: opt-in `deployment.localAccess` schema, Rust bindings,
  validation, Nix helpers, and a NixOS reconciler that routes selected overlay
  traffic over a verified on-link path with SSH host-key-checked target probes
- Host-local generic VPN profiles with tagged WireGuard connection and NAT-PMP
  port-forwarding models, Rust and Nix accessors, and topology validation
- VPN-bound service endpoints in the Pkl schema and Rust topology model
- GitHub Actions verification and crates.io publication workflows generated by
  Simit, with fmt, Clippy, test, audit, docs, and package checks
- Cached Pkl-to-Nix Rust library API and standalone CLI, including dependency
  invalidation for modular topology inputs
- Registry-based `pklx` dependency so downstream Rust clients can install the
  `fleetix` crate from crates.io
- Pre-commit hooks for treefmt, cargo fmt, clippy, audit, MSRV, and nix flake
  check
- simit project metadata configuration

[Unreleased]: https://github.com/caniko/fleetix/compare/0.20.0...HEAD
[0.20.0]: https://github.com/caniko/fleetix/compare/0.19.0...0.20.0
[0.19.0]: https://github.com/caniko/fleetix/compare/0.18.0...0.19.0
[0.18.0]: https://github.com/caniko/fleetix/compare/0.17.0...0.18.0
[0.10.2]: https://github.com/caniko/fleetix/compare/0.10.1...0.10.2
[0.10.1]: https://github.com/caniko/fleetix/compare/0.10.0...0.10.1
[0.10.0]: https://github.com/caniko/fleetix/compare/0.9.1...0.10.0
[0.9.1]: https://github.com/caniko/fleetix/compare/0.9.0...0.9.1
[0.9.0]: https://github.com/caniko/fleetix/compare/0.8.0...0.9.0
[0.8.0]: https://github.com/caniko/fleetix/compare/0.7.0...0.8.0
[0.7.0]: https://github.com/caniko/fleetix/compare/0.6.0...0.7.0
[0.6.0]: https://github.com/caniko/fleetix/compare/0.5.2...0.6.0
[0.5.0]: https://github.com/caniko/fleetix/compare/0.4.0...0.5.0
