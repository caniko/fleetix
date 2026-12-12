# Recoverable deployment

Fleetix's opt-in worker deploys NixOS and standalone Home Manager, but cannot
make arbitrary configuration changes safe to deploy unattended.

The lifecycle is **admit → retain recovery targets → trial → verify → commit**.
After a failed or interrupted trial, the worker restores and verifies the
original identities. It never recaptures the candidate as the old generation.

## Authority

Run `fleetix-deploy` as a target-local system or user service with a fixed,
administrator-controlled policy path. Never grant passwordless `fleetix-deploy`
access with caller-selected policies. Requests nominate candidates, not
commands, privilege, health checks, or approval flags.

The installed admission verifier must approve the exact request and observed
previous generations. It checks trusted source, qualification evidence,
configuration-only effects, and rollback compatibility. It must reject unknown
effects, destructive hooks, and incompatible state migrations. Its receipt
binds candidate, target, backend, request digest, and expiry. Root ownership
of a Nix store object does **not** authorize its code.

No-sudo activation uses the same request/worker boundary and verifier. Toolbelt's
opt-in `requestUsers` lets named users write to a dedicated watched inbox.
Publishing a request starts the fixed root worker; inbox access permits
nomination only, not selection of privileged policy or argv. Home Manager uses
an equivalent same-owner user service. Neither needs generic sudo/polkit grants;
system submitters cannot access private recovery state.

Policy fixes the health command: check the deployed service and its dependencies,
not just activation success or a running timer. Commands require explicit argv
and deadlines, never credential prompts. After GC-root retention, admission must
still cover the configured activation budget or the worker refuses activation.

## Recovery boundary

NixOS trials use `switch-to-configuration test` without changing the boot profile.
The worker persists only verified candidates. Recovery restores the previous running system
and boot profile, which can differ. Home Manager trials activate the candidate
generation and retain the previous one for restoration.

Before mutation, the worker GC-roots both generations, itself, and its policy.
It writes a private, fsynced journal before each mutating phase. Keep a
target-local failure/boot recovery service installed: the deploying terminal
does not control recovery. All activation frontends must share the configured
kernel lock. Never delete its anchor to resolve contention.

Generation rollback restores managed configuration, **not arbitrary data**.
Admit candidates only if the previous version can safely use the new version's
state. Backups do not authorize discarding acknowledged writes. Database
upgrades, destructive migrations, secret rotations, and recovery/authorization
changes require separate qualified maintenance. Fleetix does not initialize or
restore application databases.

Recovery never overwrites unrelated generations. The worker records failed
restoration as a recovery failure requiring operator action, never as healthy.

Run and recovery commands exit 75 only for a busy activation lock. Recovery
units must treat it as a deferred scan, not a service failure that would disrupt
healthy NixOS activation. The periodic timer retries; deferral does not certify
restoration. Recovery failures still exit 1 and remain visible.

Trigger NixOS workers at boot through timers, not `multi-user.target.wants`.
The switcher starts active targets and otherwise waits for its activation
oneshot. Set `restartIfChanged = false` so unit changes cannot kill running
transactions. NixOS resets failed-unit state during activation; confirm restoration
with terminal journal state and health, not a failed-unit flag.

Inspect `fleetix-deploy status --policy POLICY` before retrying with
`fleetix-deploy recover --policy POLICY --retry-failed`. Normal recovery timers
never clear terminal restoration failures. Even explicit maintenance retries
never overwrite unrelated current generations.

On INT/TERM/HUP, the worker settles its current child before restoration.
Install with `KillMode=control-group`: SIGKILL cannot be handled, and process
groups cannot replace service-level descendant containment. If the worker cannot
reap a terminated child, it withholds automatic restoration and journals the need
for operator inspection.

## Evaluation gates

Use `compute::evaluation::candidate` to check the recommended worker before
requesting an exclusive claim. An adjacent worker needs fresh telemetry, confirmed
attachment and AC power. After admission, call `qualify_claim` with a fresh
snapshot. It checks the claim, boot and memory cap. A recommendation alone
does not reserve capacity.

`deployment::gate::before_prepare` lets the check use evaluation capacity
first. Signal readiness only after releasing that capacity. A cache hit can
return success without signalling. If the check fails after signalling, the
caller still receives the preparation handle and must settle the work.

For evaluation-only workers, pass `evaluation_args` a frozen `.drvPath`
installable. Use only a worker you trust to evaluate that input. Check the
returned derivation path and its presence on the build host after import
before using `local_realise_args`. Neither helper proves the derivation came
from the requested input. The caller owns transport, worker policy and
cleanup. Confirm the remote scope has stopped before retrying locally.

## Integration

Build `deployment-cli` or use the `fleetix-deploy` flake package. The pure
contract API works with `default-features = false`. `canix-toolbelt` supplies
optional fixed-policy system and user units. Consumers own inventory, allowed
effects, and application-specific verifiers. Harbor-DB owns database custody
and compatibility.

Enabling this feature alone neither migrates existing integrated Home Manager profiles nor enables unattended
deployment on a host. Adoption requires reviewed policy and restoration qualification.
There is no Canix runtime dependency.
