# Paired dev/prod service surfaces

Fleetix's opt-in backend runs two complete, persistent NixOS guests per machine.
Databases, workers, mail, DNS, VPN and ingress belong inside the guests, not in
an implicitly shared dependency layer. The host retains machine boot and control.

Dev and prod boot one **already-realized guest system output** from the same
store path, with separate roots, machine identities, credentials and bindings.
Promotion selects the prod build without swapping containers, copying dev data
or rebuilding a source ref. Expect guest restarts, not zero downtime or host HA.

## Configure the guest once

Build standalone NixOS with `fleetix.nixosModules.service-surface-guest` and
all workload modules:

```nix
fleetix.serviceSurface = {
  services = ["database" "web" "worker"];
  healthCheck = "${fullStackHealth}/bin/check";
};
```

`healthCheck` runs inside the guest with `SURFACE EXPECTED_SYSTEM_OUTPUT`.
Check application readiness, databases and background jobs, not just an HTTP
landing page. The guest embeds the executable and a versioned
`fleetix-surface.json` inventory that includes all enabled system units.
Logical services must exactly match host policy.

Don't bake dev/prod addresses, domains or credentials into separate builds.
The host supplies addresses before guest init and mounts:

- `/run/fleetix-surface/bindings.json`: non-secret `{version, host, surface,
  bindings}` with per-surface domains and callback URLs.
- `/run/fleetix-surface/credentials`: per-surface read-only runtime secrets.
- `/run/fleetix-surface/resolv.conf`: explicit per-surface DNS; `/etc/resolv.conf`
  points here, not to the host's loopback stub.

Read bindings at runtime. Both guests use neutral hostname `fleetix` in
separate namespaces. Their separate persistent roots allow identical state
paths *inside* the guests.

## Configure the host

Import `fleetix.nixosModules.service-surfaces` and set all services, an immutable
**operator-owned admission executable**, explicit addresses and disjoint
credential directories:

```nix
fleetix.serviceSurfaces = {
  enable = true;
  services = ["database" "web" "worker"];
  admissionCheck = "${deploymentPolicy}/bin/admit";
  dev = {
    hostAddress = "10.233.1.1";
    localAddress = "10.233.1.2";
    credentialsDirectory = "/run/service-credentials/dev";
  };
  prod = {
    hostAddress = "10.233.2.1";
    localAddress = "10.233.2.2";
    credentialsDirectory = "/run/service-credentials/prod";
  };
};
```

These fixture addresses aren't fleet allocations; choose nonconflicting ones
from consumer topology. Optional Pkl `Host.serviceSurfaces` supplies service
inventory and container names. `Deployment` ingress/intent isn't a runtime journal.

Default names: `fleetix-dev` and `fleetix-prod`. Roots stay in
`/var/lib/nixos-containers/`; the private journal, GC roots and selected system
links live in `/var/lib/fleetix-surfaces/`. Never clone rootfs trees or hand-edit
links or journal. Policy changes invalidate historical operation authorization
and need a separately reviewed migration.

Dev defaults to 2 GiB memory and 100% CPU ceilings; size both for the full
stack. Dev has a 1024-task ceiling and lower relative IO weight. Prod omits
the CPU quota; `infinity` is invalid. Both guests have private networks and
user namespaces, with no host Nix daemon socket. The backend denies dev
forwarding (including to prod) and unsolicited guest-to-host access. Reach dev
through the host, e.g. an SSH tunnel. Prod egress needs explicit
`productionEgressInterface` and `prod.nameservers`. Consumers own public ingress
and external integration bindings. Use sandbox/sink destinations for dev, never
prod credentials or delivery targets.

Set `enableTun = true` only if both stacks' VPN services need
TUN/network-administration capability. Changed bindings, addresses, resolvers
and credentials apply at the next controlled restart/promotion, not unrelated
host rebuilds. Keep credential directories outside container roots. All `/nix`
bind sources and credentials need filesystems supporting idmapped mounts.
The qualification VM uses a native ext4 root disk, not the default shared/overlay
store, for host Nix database registration while the guest store remains read-only
and idmapped.
Preserve numeric rootfs ownership in backups: it records nspawn's chosen
user-namespace range.

Containers share the host kernel and read-only Nix store; they don't isolate
hostile kernel workloads. Exclusive devices, physical networking and services
that can't use independent state need explicit supported adaptations. Admission
must reject hosts until *all* configured services are covered. The module
doesn't move existing host services or migrate data.

## Admission and data safety

`admissionCheck` runs on the **host**, independent of candidate code:

```text
OPERATION SURFACE PREVIOUS_OUTPUT_OR_EMPTY CANDIDATE_OUTPUT CONTAINER_NAME
```

An `abort` before activation passes the retained baseline as PREVIOUS (empty
for an initial install) and the cancelled candidate.

The check must be read-only and idempotent. Verify live schema compatibility,
backup/recovery readiness, required service coverage, runtime-binding isolation,
capacity and hardware support. Fail closed if any required evidence is missing. Authorize recovery
and rollback against *current data*: an old binary may not read a newly migrated
database. There's no default passing hook or automatic destructive migration.

Apply separately authorized migrations with the application's existing guarded
mechanism. A NixOS generation rollback restores code/configuration, **not data**.

## Operate exact outputs

The standalone binary requires Cargo feature `service-surfaces-cli` and ships
in Fleetix's production package. The pure contract needs no Nix;
`service-surfaces-runtime` exposes the durable runtime library. Run host
operations as root; the production journal is private.

```sh
fleetix-surfaces --policy /etc/fleetix-surfaces/policy.json status
fleetix-surfaces --policy /etc/fleetix-surfaces/policy.json deploy-dev /nix/store/OUTPUT-nixos-system-fleetix
fleetix-surfaces --policy /etc/fleetix-surfaces/policy.json promote --expected-dev /nix/store/OUTPUT-nixos-system-fleetix
fleetix-surfaces --policy /etc/fleetix-surfaces/policy.json recover
fleetix-surfaces --policy /etc/fleetix-surfaces/policy.json resume
fleetix-surfaces --policy /etc/fleetix-surfaces/policy.json rollback
```

Use a realized store output, not the placeholder, `.drv`, flake ref or mutable
result link. Build and transfer separately via the consumer's usual build/cache
workflow. Promotion never evaluates or compiles.

Promotion needs the expected dev output, fresh live dev health and unchanged
prod baseline. The write-ahead journal blocks new operations after interruption.
Explicit recovery uses the same independent admission policy; prior outputs stay
rooted. Unknown live state never counts as an empty slot.

- Before activation intent, guarded `recover` can cancel failed admissions only
  if live state matches the journal: the prior release, or confirmed inactivity
  with no selected release for first installs.
- After activation intent, first installs have no rollback baseline. Use guarded
  `resume` to complete the exact candidate.
- Once outstanding systemd jobs finish, `boot` can start known stopped
  deployments before a new deployment. Reboot starts only committed surfaces
  under the configured host activation lock. A pending operation blocks its own
  surface; reboot reports the refusal and still starts the other committed surface.

All host-activation frontends must share `lockPath`. Never remove a persistent
anchor to clear contention. Set `manageLockAnchor = false` if the host already
owns that exact anchor; Canix does this and rejects divergent paths. Existing
root-owned read-only anchors work without mode changes.

The Linux native backend needs pidfds and `close_range(CLOEXEC)` (Linux 5.11+
or equivalent backports). Commands get no extra host descriptors or inherited
host environment, only trusted PATH and explicit admission context. A host-only
keeper holds the calling thread's lease across worker crashes for at most the
command timeout plus one second. Guest code can't release or hold it
indefinitely. The backend checks PID 1's outstanding container jobs separately:
killing a `systemctl` client doesn't cancel them. It uses stable profile links
and `systemctl`, **not** `nixos-container update`, which builds from source and
ignores `--system-path` on updates. See the authoritative
[container module](https://github.com/NixOS/nixpkgs/blob/nixos-unstable/nixos/modules/virtualisation/nixos-containers.nix)
and [container CLI](https://github.com/NixOS/nixpkgs/blob/nixos-unstable/pkgs/by-name/ni/nixos-container/nixos-container.pl).

## Qualification and downstream adoption

Rust tests cover exact-artifact promotion, drift, failed admission, interruption
and guarded recovery. `checks.<system>.service-surfaces-module` checks NixOS
contracts; `checks.<system>.service-surfaces-vm` exercises real containers,
PostgreSQL, workers, network fencing, isolated credentials, rollback and reboot.
Evaluate fixtures locally; run heavy VM/package gates in PR CI.

Toolbelt's `nixosModules.service-surfaces` aliases options to this engine.
First pin a published Fleetix revision exporting the module. Canix's prepared
adapter retains `/run/lock/canix/switch.lock`; current host defaults don't import
it until published inputs and service/data migration qualify. There's no
local-checkout dependency or second promoter.
