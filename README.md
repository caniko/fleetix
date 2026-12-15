# fleetix

<!-- simit:badges:start -->

[![CI](https://img.shields.io/badge/CI-managed-2088ff)](.github/workflows/ci.yaml) [![Nix](https://img.shields.io/badge/Nix-drift-5277c3)](flake.nix) [![docs](https://img.shields.io/badge/docs-enabled-6f42c1)](https://docs.rs/fleetix) [![crates.io](https://img.shields.io/badge/crates.io-publishable-f46623)](https://crates.io/crates/fleetix) [![artifacts](https://img.shields.io/badge/artifacts-configured-2ea44f)](.github/workflows/release.yml)

<!-- simit:badges:end -->

`fleetix` provides a typed Pkl schema, Rust bindings, and export CLI for fleet
hosts, links, domains, and services. The consuming flake owns topology data
and generated sidecars. Fleetix modules expose the generated topology to NixOS
and Home Manager.

See the [changelog](CHANGELOG.md) for release notes.

Use [service surfaces](SERVICE_SURFACES.md) for paired full-stack dev/prod
deployments and exact-output promotion. Opt-in NixOS modules and the
`fleetix-surfaces` CLI keep each surface's data and credentials separate.

## Layout

- `Cargo.toml` — Fleetix and sidecar Cargo workspace.
- `src/` — `fleetix` Rust crate: topology types, accessors, and CLI.
- `crates/fleetix-sidecar/` — standalone Pkl-to-Nix library and Rust executable.
- `examples/Topology.pkl` — self-contained synthetic topology example.
- `lib/topology/` — generic Pkl schema, no production fleet data.
- `modules/nixos.nix` and `modules/home-manager.nix` — consumer modules.

## Nix Helpers

[MCP adapters](MCP.md) provide shared server declarations and client
configuration: `fleetix.lib.mcp`, `fleetix.homeModules.mcp`, and the `fleetix mcp`
managed-entry reconciler.

The separate opt-in `mcp-server` Cargo feature provides a composable Rust server.
`fleetix mcp-serve PATH` serves a selected topology snapshot over stdio.
Applications can register typed handlers and own authorization. See
[MCP server](MCP_SERVER.md) for the API and trust boundary.

`fleetix.lib` derives runtime data from generated sidecars with pure helpers:

- `hosts.resolveHostAddress` resolves hosts by explicit ordered policy, e.g.
  `[ "lan" "direct-link" "wg-home" ]`.
- `hosts.vpnProfile` looks up a host-local VPN profile by host and profile name.
- `services.resolveEndpoint` deterministically picks a local endpoint or its
  declared LAN `remoteVia` endpoint for an ingress host.
- `services.resolveProxyEndpoints` resolves a proxy action's `endpoint`, then its
  ordered `fallbackEndpoints`, the same way for failover. Each fallback must
  be a unique reachable HTTP endpoint matching the primary's `transport` and
  `tlsServerName`.
- `services.endpointsForHost`, `services.serviceHosts`, and
  `services.managedDnsCnameIntents` derive host, HTTP-site, and DNS views.
  Like `vpn` sites, `lan` sites (in `lan`-scope ingress groups) get no managed
  CNAMEs or public probes. Validation rejects `dnsPublication = "managed"` for
  these private sites; consumers publish explicit records.
- `services.resolveLocalHttpBackend { topology, hostName, endpointName, siteName }`
  returns `loopbackAddress`, `port`, `hostname` and the HTTPS `origin` for a
  service behind a reverse proxy on the same host. The site's final catch-all
  route must proxy to the selected HTTP endpoint without stripping a prefix.
  The helper selects the local listener, never a relay or fallback endpoint.
- `hitkeep.serviceConfig` takes the same arguments and maps those facts to
  HitKeep's `port`, `publicUrl` and `trustedProxies`. The [NixOS example](examples/hitkeep.nix)
  enables the service and supplies a runtime key path.
- `domains.publicationAddressIntents` renders A/AAAA ownership intents for
  explicit static destinations and directly published apexes.
- `domains.zoneProvider` returns a declared zone's primary provider ID.
  `domains.dynamicUpdaters` groups hosts by provider IDs of their most specific
  managed zone, including `migrateTo` during overlap. Dynamic hosts use IPv4 and
  IPv6 by default; set Pkl `families = new Listing { "ipv4" }` instead for IPv4
  only. Existing zones default to Cloudflare. HTTP access `"proxied"` (legacy
  `"cloudflare"`) requires proxy-capable providers on both sides of migration.
- `adapters.infernix.mkFleetNodes` converts fleet host topology plus
  consumer-owned node overlays into Infernix node definitions.

Fleetix adapters derive network and service data. Consumers such as Infernix
own workload semantics, model inventory, scheduling, and application defaults.

Host `rebuild.buildCache` records backend-neutral policy: whether to use a fleet
build cache for selected package attributes. The consuming flake picks the cache.

## Cloud management and publication (0.4)

`Host.management` separates installed-system SSH facts from LAN and public
service DNS. Optional `publicAddress` is a literal unicast recovery IP;
`sshPort` overrides the fleet default and `link` selects a declared host binding.
Explicit routes need an enrolled `hostPubkey`; installer keys and bootstrap ports
stay installer-owned. `Topology::management_routes` returns a shared-link
candidate, then independent public recovery. Callers supply source/target names
and the default port, probe candidates, and apply their own routing policy.

`Domains.publicationTargets` maps names to `PublicationTarget` values
(`hostname`, `targetHost`, `ipv4`, optional `ipv6`): desired, non-secret facts
promoted into topology, not live provider state. An HTTP site's optional
`publicationTarget` requires managed DNS-only public access and the target host
in its ingress group. CNAMEs point to the destination hostname; apex and
destination-hostname sites get address records instead. A null selector keeps
legacy zone-apex CNAME synthesis. Pages destinations stay independent.

Validate topology before rendering or applying DNS. Validation rejects unknown
destinations/hosts, duplicate destination names, invalid addresses, and competing
DDNS, Pages, or explicit/excluded A/AAAA/CNAME ownership. The Nix helper exposes
address intents. Omit AAAA for IPv4-only publication but keep managing the record
type so reconciliation can remove stale IPv6.

These contracts require Fleetix `0.4` or later; verify registry publication
before adding production callers. Serialized topology stays compatible. Rust
literals for `Host`, `Domains`, and `HttpSite` need new fields or available defaults.

## Primary GPU compute

Optional `gpu.render = new S.GpuRender { renderNode = "/dev/dri/by-path/pci-0000:03:00.0-render" }`
sets the default game/3D device, independent of video-decoding `gpu.media` and
compute. Use a stable PCI alias, not a probe-order name like `renderD128`.
Consumers must verify accessibility, PCI identity, and driver support at runtime;
topology declares intent, not proof of rendering.

`lib/topology/GpuContract.pkl` exports the stable-node pattern, vendor/backend
vocabulary, and shared conformance fixtures. Regenerate its Rust/Nix consumer
with `pkl eval --format json lib/topology/GpuContract.pkl -o
lib/generated/gpu-contract.json`. Tests check producer drift and compare official
Pkl constraints with Rust parsing. They require official `pkl` on PATH; Nix Cargo
checks supply it.

`fleetix.lib.gpu.routes` derives independent render, media, and compute defaults
from a host GPU record. `fleetix.lib.gpu.forHost` also keeps inventory and legacy
aliases. Absent routes stay disabled. Consumers map roles to framework controls
and validate live devices.

Use `fleetix::gpu::pci_selector` with `default-features = false` to exclude the
Pkl evaluator and Tokio. Enable `pkl` for loading/exporting Pkl and trust-source
patching, and `health` for live probes. The default CLI enables both.

Optional `gpu.compute = new S.GpuCompute { backend = "oneapi" }` targets the
dGPU if present, otherwise the iGPU. Validation requires `oneapi` on Intel,
`rocm` on AMD, or `cuda` on NVIDIA. Omit `compute` to keep existing consumer
policy. The requested stack does not prove runtime availability. The consuming
application/configuration selects packages and verifies hardware.

`gpu.passthrough` reserves GPUs for VFIO guests, keyed by a `[a-z][a-z0-9-]*`
name:

```pkl
passthrough {
  ["igpu"] { address = "0000:7d:00.0"; id = "1002:13c0"; vendor = "amd"; rom = "vfct" }
}
```

Consumers bind these devices to vfio-pci at boot and hand them to VMs; the host
never drives them. `rom = "vfct"` makes the guest VMM supply VBIOS from the host
ACPI VFCT table (AMD APUs); the default `"device"` uses onboard ROM.
`repeatable = true` records a proven second VM start in one host boot; until proven,
consumers should refuse that second start. Validation rejects duplicate addresses and host render
or media devices. `forHost(...).passthrough` fills defaults and returns `{}` if absent.

## Pkl Helpers

Add `fleetix = { version = "0.18", default-features = false, features = ["pkl"] }`
to Cargo dependencies and call `fleetix::pkl_to_nix::write_with_cache_sync` or
its async counterpart. Published `pklx` evaluates Pkl; the Rust generator needs
no Fleetix flake input. Use the flake for NixOS/Home Manager modules and Nix helpers.

Enable `mcp` for harness adapter APIs or `cli` for the standalone executable.
Generate verification and crates.io publication workflows with Simit `0.20.0`:
`simit init ci --platform github --runtime nix --workspace --publish-crates`.
Release tags are signed package versions. Simit generates member publishing
from `simit.toml` workspace policy. Regenerate with the command above; verify
with `simit init ci --workspace --check --diff`.

- `.github/workflows/ci.yaml` aggregates verification.
- `.github/workflows/nix-builds.yaml` keeps revision/tree-bound evidence for
  production packages and Nix checks.
- Signed-tag `.github/workflows/publish-workspace.yaml` builds credential-free
  archives for both members at the same version.
- Independent `.github/workflows/trusted-publish-workspace.yaml` admits those
  archives, publishes `fleetix-sidecar` first, resolves its exact registry
  version, then publishes Fleetix.

Before enrolling publication, pin `SIMIT_PUBLISHER_REVISION` to an independently
qualified immutable Simit revision. Store `CRATES_IO_API_TOKEN` only in the
`simit-crates-io` environment restricted to protected `trunk`. Never expose
repository or organization credentials to the tag-controlled workflow. For release
recovery, retry the original signed-tag run.

Canix needs Fleetix `0.6.1` or later for `Train::dispatch_where`; verify
publication before upgrading the Cargo dependency. CI retains repository Nix
module checks; Rust consumers resolve and build the published library through
Cargo alone.
See [product boundaries](ARCHITECTURE.md) for the deployment extraction contract.
See [shared native construction](BUILD_TRAIN.md) for the optional build-train
library, standalone request lifecycle and builder-local NixOS service.

`fleetix::pkl` offers Rust helpers for crates with canonical Pkl config:

- `load(path).await` evaluates a Pkl file and deserializes into any serde model.
- `load_sync(path)` does the same for synchronous CLI code.
- `string_literal(value)` safely renders strings for generated Pkl.

Generate Nix files with the standalone Rust CLI from this workspace:

```bash
cargo install fleetix-sidecar --path crates/fleetix-sidecar --locked
fleetix-sidecar generate examples/Topology.pkl topology.nix
fleetix-sidecar check examples/Topology.pkl topology.nix
# Existing Fleetix command remains compatible:
fleetix pkl-to-nix examples/Topology.pkl topology.nix
```

The [sidecar crate](crates/fleetix-sidecar/README.md) owns evaluation, rendering,
dependency caching, and atomic writes. It needs no Fleetix topology, Canix, Nix,
or external Pkl executable. Standalone `check` compares bytes without writing
output or cache; drift exits 2. Compare evaluated Nix values to allow formatting
changes, as Canix does.

`fleetix::pkl_to_nix` re-exports the library for existing callers, including
`canix config generate`, `canix config check`, and `canix config render`.
Library-only consumers can use `fleetix-sidecar` directly with defaults off
after verifying publication. Publish the sidecar before dependent Fleetix
releases. Nix packages/apps support installation and qualification; generation
does not evaluate a flake.

Rust exposes the same generator as `fleetix::pkl_to_nix::{render, write, write_sync}`.
Writes preserve unchanged files and reuse a private dependency-checked cache
under `$XDG_CACHE_HOME/fleetix/pkl-to-nix` (or `~/.cache/fleetix/pkl-to-nix`).
Content changes in imports or flattened modular topology sources invalidate
the cache. Evaluations that read the environment or remote resources are never cached. Use
`--no-cache` to force reevaluation, e.g. for reproducibility checks.

Keep using `export-nix` for Fleetix's normalized topology rendering.

## Validation and module integration

Validate topology before use. Human diagnostics are the default; automation can
request stable JSON with `severity`, `code`, `path`, `value`, and `message`
per issue:

```bash
fleetix validate examples/Topology.pkl --format json
```

`fleetix.source = null` disables the NixOS module by default. Set
`fleetix.source` to a generated Nix sidecar to populate `fleetix.topology`:

```nix
{ config, ... }:
{
  imports = [ fleetix.nixosModules.topology ];
  fleetix.source = ./lib/generated/topology.nix;
}
```

The Home Manager module has one integration mode: with `osConfig`, it mirrors
`osConfig.fleetix.topology`; standalone stays empty and opt-in.
Consumers own machine data and deployment policy.

The resolved `pklr` dependency sets the declared Rust MSRV to 1.88. CI also
checks pinned current stable Rust 1.96.1 to test minimum compatibility and
modern compiler behavior separately.

## Boot operations

`nixosModules.boot-operations` runs one-shot host maintenance at boot, before
user sessions or services hold affected state. Use it to rename trees live
processes reference by path, retire compatibility symlinks, or rewrite state a
user service keeps open. Oneshot units run before `systemd-user-sessions.service`
and require `ConditionPathExists=/run/nologin`, which systemd creates only at
boot. A live `switch` leaves new operations pending until reboot.

```nix
{ pkgs, ... }:
{
  imports = [ fleetix.nixosModules.boot-operations ];
  fleetix.bootOperations.rename-data = {
    user = "alice";
    commands = [ [ "${pkgs.coreutils}/bin/mv" "-T" "/srv/old" "/srv/new" ] ];
    requiresMountsFor = [ "/srv" ];
  };
}
```

Operations run once per definition (`once = false` runs every boot). Success
records a marker under `/var/lib/fleetix/boot-operations/`, keyed by a hash of
user, commands, environment, and path. Changing any reschedules the operation.
Failed operations leave no marker and retry next boot. An operation never delays logins beyond its
`timeoutSeconds`. Inspect with `systemctl status fleetix-boot-op-<name>`.

## Supply facts

`fleetix::supply` merges producer facts (`fleetix.supply-facts.v1`), such as
Simit usage facts and operator enrollment overlays, into one graph. It reports
usages without an upgrade path and why. See
[Supply facts](SUPPLY.md).

```bash
fleetix supply gaps --facts facts.json --topology Topology.pkl --by repo
fleetix supply path rev:github.com/example/tool@<sha> --reverse --facts facts.json
fleetix supply graph --facts facts.json --facts overlay.json
fleetix supply budget --facts facts.json --facts overlay.json --topology Topology.pkl
```

## Auto-healing

`fleetix::healing` provides fleet-agnostic recovery with no extra Cargo
dependencies, even with `default-features = false`:

- `ProcessIdentity` and `evaluate_liveness` verify PID liveness with
  `(pid, start_ticks, boot_id)`; unreadable `/proc` fails closed.
- `StallWatchdog`, `observe_process_tree`, `observe_cgroup`, and
  `diagnose_stuck_pids` detect silent hangs from progress (logs, CPU ticks, I/O)
  and capture kernel `wchan` and cmdline diagnostics.
- `coalesce_keyed` applies last-writer-wins to stacked updates per key while
  preserving multi-key batches and causal order.
- `RetryPolicy`/`RetryState` add bounded exponential backoff and circuit-breaker
  quarantine; `classify_stranded` and `YieldTracker` enforce fail-closed
  stranded-run recovery and bounded interactive-priority yielding.
- `sd_notify` emits systemd `READY=1`, `WATCHDOG=1`, and `STOPPING=1` datagrams
  over `$NOTIFY_SOCKET`.

`fleetix ops inspect` and `fleetix ops heal` summarize attended-operation spools
and complete provably safe interrupted drops without touching live or mutating
work. See [shared native construction](BUILD_TRAIN.md) for periodic coordinator
healing, cooperative worker cancellation, and systemd watchdog options in
`nixosModules.build-train`.

## License

Choose either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
