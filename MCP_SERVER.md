# Composable MCP server

`mcp-server` adds an opt-in Rust MCP server for Fleetix and downstream apps;
`mcp` reconciles client registrations. Neither enables the other. The server
uses the official Rust MCP SDK (`rmcp`), not a second JSON-RPC implementation.
Use its re-exported route types at `fleetix::mcp_server::rmcp`.

## Composition and authorization

Create one `fleetix::mcp_server::Server`; pass `&mut Server` to each consumer's
registration function. Register an explicit `Effect` and SDK `ToolRoute<()>`
per tool. Handlers capture typed dependencies; upstream crates neither import
nor invoke downstream executables. Duplicate names fail without replacing handlers.

`Server::new` denies calls until the embedding app installs an authorizer via
`with_authorizer`. Every call, even after policy changes, passes the authorizer
an `Invocation` with the registered name, effect and untrusted arguments. Tool
annotations, `approved` arguments, and names like `show` or `apply` don't
authorize anything. Validate target/root access and operation-specific approval
separately. Never allow calls unconditionally on servers with privileged tools.

Example registration:

```rust,ignore
use fleetix::mcp_server::{Effect, Server};
use fleetix::mcp_server::rmcp::handler::server::router::tool::ToolRoute;

fn register_extension(server: &mut Server, route: ToolRoute<()>)
    -> Result<(), fleetix::mcp_server::rmcp::ErrorData>
{
    server.register(Effect::Read, route)
}
```

`Parameters<T>` checks serde types, not arbitrary JSON Schema constraints.
Before side effects, handlers must validate ranges, path containment,
cross-field rules, and other domain constraints. Derive schemas from the same
parameter types and use
`#[serde(deny_unknown_fields)]` where unknown fields should be rejected.

## Execution contract

- Register before serving. The catalog is static and deterministic; it doesn't
  advertise live registration or list-change notifications.
- `serve_stdio`, `serve_handler_stdio`, and `serve_handler_io` cap input lines
  and reserve stdout for protocol messages. Downstream wrappers implementing
  `rmcp::ServerHandler` (such as profile-filtered servers) can use
  `serve_handler_stdio` to keep the same close-on-overflow framing without
  reimplementing the transport. Oversized frames close the connection rather
  than leave callers waiting. Handlers must return values rather than print
  them; send secret-free diagnostics to stderr.
- Handlers receive SDK request context (including cancellation and progress
  metadata) and own cancellation safety. Cancellation doesn't prove rollback.
  Reuse durable operation identities, checkpoints and locks.
- Denied calls return tool errors without running handlers.
- Return `CallToolResult::error` or `CallToolResult::structured_error` for
  expected validation or lookup failures. Bare `ErrorData` from a dynamic route
  is a protocol error, not a user-visible tool error. Use it only for
  protocol/routing faults or internal failures.
- No shell runner, HTTP listener, credential store, sampling, or prompt execution.

Authorization covers the embedding app and its stdio process, with no
authenticated per-client identity or HTTP/multi-principal authorization.

## Standalone topology server

Run the opt-in CLI:

```sh
cargo run --features mcp-server -- mcp-serve examples/Topology.pkl
cargo run --features mcp-server -- mcp-serve examples/Topology.pkl \
  --supply-root /workspace --supply-inventory /workspace/inventory.json \
  --supply-facts harbor-facts.json
cargo run --features mcp-server -- mcp-serve --supply-only \
  --supply-root /workspace --supply-inventory /workspace/inventory.json \
  --supply-land /usr/local/bin/land-pins --supply-land-arg --quiet
```

Supply the topology path at startup (or omit it with `--supply-only`). In
topology-path mode, the server evaluates Pkl once; tool arguments cannot change
the path or reevaluate it, and connected clients can read the topology,
including private network metadata (never supply credential-bearing material).
Restart to load a new snapshot. With `--supply-only`, Pkl evaluation is skipped
and only the supply tools are registered.

The server registers six typed read tools by default:

| Tool | Arguments | Result |
| --- | --- | --- |
| `fleetix_show` | Optional `host`, optional `fields` | Topology or selected host, optionally only the named top-level keys |
| `fleetix_links` | Optional `name` | Link definitions and derived addresses |
| `fleetix_validate` | Empty object | Cross-reference validation report |
| `fleetix_host_metrics` | Empty object | Live memory, swap, PSI, load, uptime and VRAM of the serving host |
| `fleetix_host_cgroups` | Optional `depth`, `min_bytes`, `limit` | Live cgroup v2 memory accounting, largest first |
| `fleetix_host_events` | Optional `since` (journalctl syntax) | Kernel OOM kills with cgroup, victim and killed-process counts |

Supply `--supply-root` and `--supply-inventory` together to register two more read tools;
omit both to leave them absent. Pass `--supply-only` (without a topology path) to serve
only the supply tools without registering the six topology/host tools or evaluating Pkl.
Repeat `--supply-facts` to merge producer documents. All paths are startup-only, not tool arguments.

| Tool | Arguments | Result |
| --- | --- | --- |
| `fleetix_supply_consumers` | `producer`, optional `target` revision, optional `directOnly` | `fleetix.supply-consumers.v1`: repositories that pin the producer, their relative paths, locked revisions, whether each is behind the target, and for a behind direct consumer `followsCheck` (`satisfied`, `dangling`, `unknown`) and a `blocked` reason |
| `fleetix_supply_refresh` | Empty object | Observes the configured workspace, stores the snapshot, and returns its `fleetix.supply-diff.v1` change set |

`fleetix_supply_consumers` reads the snapshot, observing once if missing. With
a target, it checks behind direct consumers' `follows` against the producer's
`flake.lock` at that revision ([SUPPLY.md](SUPPLY.md#snapshots-and-consumers)).
It never fetches: a target missing from checkout and cache yields `unknown`.
`fleetix_supply_refresh` always observes and replaces the snapshot at
`$XDG_STATE_HOME/fleetix/supply/<root-digest>/graph.json`. Observation reads
committed locks via `git`, without network or Nix evaluation. Repository git or
parse failures go in `errors` without failing refresh.

### Landing behind consumers

`--supply-land PROGRAM` requires `--supply-root` and `--supply-inventory` and
adds one Write tool, `fleetix_supply_land`. Without it the tool is absent and all
Write calls stay denied; Destructive effects always stay denied. Repeat
`--supply-land-arg ARG` to pass arguments before the file. The server runs
`PROGRAM ARG... <work-item-file>` directly without a shell, in the server's
environment. Only startup configuration selects `PROGRAM`, never tool arguments.

| Tool | Arguments | Result |
| --- | --- | --- |
| `fleetix_supply_land` | `producer`, `target` (40-hex revision), optional `coordinates` | `workItems` path, the work items, `blocked` consumers, `followsUnknown`, `exitCode`, `success` and the command's `stdout` (parsed JSON when it parses) and `stderr`, each capped at 64 KiB |

After observing the workspace and saving the snapshot, the handler selects
behind direct consumers, one per coordinate (a later call lands the second
direct input of that producer). Optional coordinates filter the set; errors
name unknown coordinates. Unsatisfied `follows` yield no work item and appear
under `blocked` as
`{coordinate, input, target, "phase": "skipped", "reason": "dangling-follows: harbor-rs/git-hooks"}`,
the landing command's skipped-item shape, without blocking others. The check
fetches missing targets into the producer's checkout (cache without a checkout).
An unreadable lock blocks nothing; `followsUnknown` explains why. No items
means no command and a result of
`{"items": [], "landed": false, "reason": "nothing-behind"}` (or
`"reason": "all-blocked"` plus `blocked`).
Otherwise it atomically writes a mode-0600 `fleetix.supply-work-items.v1` file
beside the snapshot, named `work-items-<nanos>-<pid>.json` so concurrent calls
never share it, then runs `PROGRAM ARG... <file>` unless already cancelled:

```json
{"contract":"fleetix.supply-work-items.v1","producer":"github.com/caniko/harbor-rs","target":"<rev>","items":[{"coordinate":"github.com/caniko/app","relativePath":"projects/app","input":"harbor-rs","target":"<rev>"}]}
```

A non-zero exit returns a structured `success: false` result, not a protocol
error. The operator's program defines work-item meaning; Fleetix doesn't
interpret its output.

Name the snapshot in `fleetix.homeModules.mcp` to register the server in all
enabled harnesses. The module supplies the packaged binary, `pkl` and `journalctl`:

```nix
fleetix.mcp.topologyServer = {
  enable = true;
  file = "${inputs.self}/lib/topology/Topology.pkl";
};
```

`fleetix_host_*` reads the serving host, not topology:
`/proc`, `/sys/fs/cgroup`, DRM sysfs and the kernel journal, with the server
process's permissions. It skips unreadable sources; `null` limits mean an
explicit unlimited `max`.

Validation failures return structured tool errors. Unknown selections and
malformed arguments don't stop the server.
The `fleetix mcp --manifest ... --state ...` writer and flags are unchanged.

## Downstream boundary

Fleetix owns the protocol and composition API; consumers own handlers,
credentials and authorization policy. Don't embed a full CLI dispatcher or
authorize operations using name-derived safety metadata.

## Validation

```sh
cargo test --no-default-features --features mcp-server --test mcp_server
cargo test --features mcp-server
cargo check --no-default-features --lib
cargo clippy --all-targets --features mcp-server -- -D warnings
```

Use the approved project environment and format with treefmt. The SDK declares
Rust 1.88, matching Fleetix. Qualify the full resolved graph on 1.88 before release.

Protocol reference: <https://modelcontextprotocol.io/specification/2026-07-28>.
SDK source: <https://github.com/modelcontextprotocol/rust-sdk/tree/rmcp-v3.9.0>.

The workspace locks `uuid` 1.26.1 for Rust 1.88; the SDK's broader range
otherwise selects releases needing Rust 1.89. Downstream apps don't inherit
this lockfile. For Rust 1.88, use MSRV-aware resolution or select `uuid` 1.26.1
with `cargo update -p uuid --precise 1.26.1`, then verify the graph on 1.88.
