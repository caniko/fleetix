# Shared MCP adapters

These adapters manage client registrations, not execution. See
[MCP server](MCP_SERVER.md) for the optional composable Rust server and the `fleetix mcp-serve` CLI.

Fleetix owns the server contract, dialects and managed-entry writer; consumers
own packages, endpoints, credentials and enablement. The module is opt-in and
independent of inference services and OpenPencil.

```nix
{
  imports = [ inputs.fleetix.homeModules.mcp ];
  fleetix.mcp = {
    enable = true;
    harnesses = {
      opencode.enable = true; # native OpenCode V2
      omp.enable = true;      # native ~/.omp/agent/mcp.json
      codex.enable = true;    # merge into writable config.toml
      claude = { enable = true; autoDetect = true; };
    };
    servers = {
      graph.url = "http://127.0.0.1:8781/mcp";
      drawing = {
        command = "${pkgs.drawing-mcp}/bin/drawing-mcp";
        args = [ "--stdio" ];
        enabled = false;
        timeoutMs = 210000;
        overrides.claude.timeoutMs = null;
      };
    };
  };
}
```

## Contract

Set exactly one of `command` (stdio: `args`, `env`, `cwd`) and `url`
(Streamable HTTP: `headers`). `enabled` controls connection.
`harnesses = [ "codex" ]` selects named clients (`null` selects all).
`overrides.<harness>` changes canonical fields before rendering. The renderer converts
millisecond timeouts to seconds for Codex and Hermes. Unsupported timeouts or working directories
fail evaluation; explicitly override to `null` to accept client defaults.

Dialects: OpenCode V2, Codex, Claude Code, OMP, Gemini CLI, Antigravity, Kiro,
Copilot CLI, Zed and Hermes. Rendering omits disabled servers for clients
without a persistent disable field (Claude, Gemini, Antigravity, Copilot, Hermes).

Secrets stay outside the store:

```nix
servers.local = {
  command = "/path/to/server";
  env.API_TOKEN.file = "/run/keys/api-token";
};
servers.remote = {
  url = "https://example.org/mcp";
  headers.Authorization.env = "MCP_AUTHORIZATION"; # whole header value
  harnesses = [ "opencode" "codex" "claude" "gemini" ];
  overrides.opencode.extraSettings.oauth = false;
};
```

Home Manager wraps runtime environment files (native interpolation for OpenCode).
Environment-backed headers use client references; unsupported clients reject them.
Set OAuth/client options in `overrides.<client>.extraSettings`; clients own auth state.

## Delivery and extension

- `native`: one Home Manager owner for OpenCode, OMP or Zed.
- `merge`: owned entries in writable strict JSON or TOML.
- `export`: `fleetix.mcp.rendered.<harness>` for another native owner (e.g.
  Hermes services or clients with fully managed config).

Never merge into declaratively owned config. JSONC needs native/export.
Pure rendering: `inputs.fleetix.lib.mcp.render
{ harness; servers; }` for documents, `renderServers` for server maps.
Use literal environment strings; file wrapping needs Home Manager.

[Antigravity CLI](https://antigravity.google/docs/cli/gcli-migration/) defaults to
`~/.gemini/config/mcp_config.json`. For T3 Code ACP, set
`fleetix.mcp.harnesses.antigravity.configPath` to the absolute profile
`config/mcp_config.json` path and `delivery = "merge"`.

Reuse a dialect with a harness entry containing `dialect`, `root`, `configPath`,
`format` and `delivery`. Add new dialects in `lib/mcp/` and fixtures in
`tests/mcp.nix`; server declarations stay unchanged. Edit the catalogue
`lib/mcp/Harnesses.pkl`, then run
`fleetix pkl-to-nix lib/mcp/Harnesses.pkl lib/mcp/harnesses.nix`, then treefmt.

## Writable configuration

`fleetix mcp --manifest plan.json --state /absolute/state.json --dry-run`
previews changes without writes; omit `--dry-run` to apply. Version-1 `targets`:
`name`, absolute `path`, `format`, nonempty `root` path, rendered `servers`.
Home Manager exposes `fleetix.mcp.manifest` and writes after generation linking.

The ledger holds ownership hashes, not credentials. The writer can adopt
identical existing entries; differing entries and edits to owned entries
conflict. Fix the entry, not the ledger. For migration, `adopt` explicitly
transfers ownership of selected keys; `retire` removes legacy keys only on
matching executable suffix and argument prefix.

The writer parses all destinations and checks conflicts before writing.
A persistent kernel lock serializes writers; atomic replacements preserve
permissions. Zero-byte JSON means an empty object; malformed non-empty JSON
fails. The journal accepts pre/post-write values after interruption. Unrelated
JSON values, TOML settings/comments and unchanged file bytes survive. The writer
rejects symlinks and aborts on observed concurrent client edits. Clients don't
share the lock: no multi-file transaction with arbitrary client writes.

To prune owned entries, disable a harness or remove servers and keep
`fleetix.mcp.enable = true` for one activation. Removing the module skips
cleanup; removing auto-detected executables also prunes their entries.

## Validation

Run `cargo test --all-features`, `cargo clippy --all-features --all-targets --
-D warnings`, and treefmt. `tests/mcp.nix` covers dialects and unsupported
capabilities; `tests/mcp-home.nix` evaluates against pinned Home Manager/nixpkgs.
`checks.<system>.mcp-adapters` exposes the pure evaluation gate.

References: [OpenCode V2](https://opencode.ai/v2/docs/mcp-servers), the pinned
Home Manager `modules/lib/mcp.nix`, and OMP's
`packages/coding-agent/src/mcp/types.ts` (milliseconds).
