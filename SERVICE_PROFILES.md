# Service profiles and Gatus

`Services.catalog` defines dashboard-independent services. Catalog and `health`
keys are stable service/check IDs, respectively. Profiles own references to
existing `endpoints` and `httpSites`, display name, category, disclosure,
optional domain affiliation, and lifecycle.

Active services need checks or explicit `exclusionReason`. `planned`, `retired`,
and `on-demand` services need a reason and skip continuous monitoring. Idle
on-demand jobs aren't failed daemons.

## Health contracts

| Probe | Evidence |
| --- | --- |
| `http` | One owned site or endpoint, path, expected status, optional body assertions |
| `tcp` | Connection to the actual owned endpoint; `tcpProbe = false` is respected |
| `dns` | An A query to a declared host's DNS server with an expected IPv4 answer |
| `unit` | One loaded, active systemd unit |
| `job` | Successful normal exit of a service within `maxAgeSeconds`, observed since boot |
| `contract` | A caller-supplied evaluator for an existing named health contract |

Unit state and HTTP `/` test processes and the website, not database readiness.
Use protocol-specific readiness endpoints, body assertions or an existing
application health contract. For `job` checks, missing post-reboot evidence, running jobs, signals,
failures and expired evidence are unhealthy. Monitor the existing backup
verifier job: WAL receiver activity or a recent backup command alone isn't proof.

The owning host's publisher turns remote loopback checks into external results
automatically. It probes literal loopback, not a relay or LAN address, caps HTTP
bodies and preserves status/body/latency contracts. HTTPS uses hostname-verified
sites instead.

Checks inherit visibility and category; optionally override `visibility`,
`category`, or `displayName`. Internal profiles cannot publish public checks.
Public summaries need public HTTP sites; diagnostics stay internal.

## Nix adapter

```nix
fleetix.lib.gatus.inventory {
  inherit topology;
  hostName = "monitor";
  domains = ["example.org" "staff.example.org"];
  domain = "example.org";
  defaultDomain = "staff.example.org";
  includeInternal = false;
}
```

Infer domains by longest configured suffix on DNS label boundaries. Mixed-domain
services need explicit affiliation; domain-less services use `defaultDomain`.
`includeInternal = true` selects internal checks across all domains and public
checks in the instance's domain. Consumers must authenticate that instance.

The adapter returns `endpoints`, `externalChecks`, `monitors` and documented
`excluded` entries. `gatus.coverage` reports unprofiled endpoint/site additions.
The adapter validates raw Nix inputs, even unselected profiles. Remote loopback
probes yield host-local external results. Check TLS endpoints needing named
certificates via sites.

Gatus keys history by **category and display name**, not catalog IDs. Keep both
labels and the instance's SQLite state directory stable. `gatus.key` follows
Gatus v5.36 trimming, lowercasing and punctuation. The Nix adapter accepts
ASCII labels: Nix can't reproduce Go's Unicode case folding. Use URL-safe
external-result keys: Gatus v5.36 doesn't unescape route parameters. Monitor
key collisions fail evaluation.

## External-result publisher library

`health::collect` takes the host, local-check selection, binary paths, monotonic
uptime and contract evaluator, without discovering global fleet state. The
evaluator gets a timeout budget. Deployment glue must bound the publisher,
including any supplied evaluator.

`health::publish` sends bearer-authenticated external results with rendered
keys, timeouts, no redirects or environment proxies, and bounded verdicts
without probe output or secret paths. Collection and publication batch by eight.
Gatus detects unavailable publishers via its external-endpoint heartbeat
(three polling intervals).

Pass credentials at runtime. Gatus config may hold an environment placeholder,
but never put the credential in topology or a Nix derivation.

Tests: `cargo test --lib --test service_profiles --test health_publish` and
`tests/gatus.nix` evaluated with the flake's nixpkgs library.
