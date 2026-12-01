# Supply facts

`fleetix::supply` merges versioned facts into a graph of upgrade paths and
coverage gaps, with reasons for uncovered usages. Producers write runtime
observations; Fleetix merges them without committing facts to topology.

Fleetix owns `fleetix.supply-facts.v1` and the generic rules. Producers own
usage kinds, attributes and blocker codes: Simit emits `simit.usage-facts.v1`
with its capability matrix; an operator emits `canix.supply-overlay.v1` with
enrollment policy and receipts. Fleetix never interprets producer usage kinds.

## Document

`fleetix::supply::parse` accepts one JSON object per document or a JSON array
of documents. It rejects unknown fields and other `contract` values rather than
misreading a newer contract.

```json
{
  "contract": "fleetix.supply-facts.v1",
  "vocabulary": "simit.usage-facts.v1",
  "producer": {"name": "simit", "version": "0.21.0"},
  "observedAt": "2026-10-26T06:00:00Z",
  "usageKinds": ["flake-input", "ci.primary"],
  "nodes": [],
  "edges": [],
  "capabilities": [],
  "errors": []
}
```

| Item | Fields |
| --- | --- |
| node | `id`, `kind`, `attrs` (object), `expects[{attr, blocker, reason}]`, `blockers[{code, reason, owner?}]` |
| edge | `from`, `to`, `kind`, `attrs` |
| capability | `usageKind`, `match` (string map), `path`, `via`, `lands`, `orchestrator?`, `status` (`implemented`, `planned` or `unsupported`), `blocker?`, `reason`, `fallback?` |
| error | `subject` (a node id or input path), `code`, `message` |

`observedAt` is RFC 3339 UTC. `nodes`, `edges`, `capabilities`, `errors`,
`usageKinds`, `attrs`, `expects` and `blockers` default to empty.

With nonempty `usageKinds`, `parse` rejects the entire document if any capability row names a kind outside the
document's vocabulary, preventing one producer's `flake-input` row from silently
covering another's usage. Empty or omitted `usageKinds` preserves legacy
behavior: a row applies to every usage of its kind.

### Node ids

| Id | Kind |
| --- | --- |
| `repo:<coordinate>` | `repo`; a coordinate is `host/owner/name` and never contains `#` |
| `producer:<coordinate>` | `producer`; a repository that publishes a tool or flake |
| `usage:<coordinate>#<usageKind>[:<locator>]` | `usage`; the repository is everything before `#` |
| `rev:<source>@<revision>` | `rev` |
| `runner:<forgeHost>/<label>` | `runner` |
| `cache:<name>` | `cache` |
| `orchestrator:<kind>/<name>` | `orchestrator` |
| `workflow:<coordinate>#<path>` | `workflow`; one CI workflow file |

Coordinate hosts are case-insensitive and stored lowercase; owner and name
keep their spelling.

Coverage rules read only these attributes and edges:

- `usage` nodes: `attrs.usageKind` (required) and `attrs.state` (`current`,
  `drift`, `hand-rolled`, `absent` or `unknown`). Fleetix skips `absent` usages.
- `repo` nodes: the string attributes named by capability `match` keys, such as
  `forge`, `ciTarget` and `landing`.
- `enrolledIn` edges from a `repo` to an `orchestrator`, with `attrs.enabled`
  and optional `attrs.reason` and `attrs.blocker`. Other edges (`uses`,
  `contains`, `pins`, `runsOn`, `via`) can be walked but carry no rule here.

### Producers and aliases

Declare a producer with `producer:<coordinate>` and these attributes:

| Attribute | Meaning |
| --- | --- |
| `aliases` | Other coordinates that name the same producer: renamed repositories and mirrors |
| `defaultBranch` | The branch observations and landing should follow |
| `tip` | The current producer revision, when known |

Before merging, `build` rewrites aliased coordinates in all node IDs and edge
endpoints (`repo:`, `producer:`, `usage:<coordinate>#…`,
`workflow:<coordinate>#…`, `rev:<coordinate>@…`) to the canonical coordinate.
Thus `codeberg.org/caniko/rs-harbor` and `github.com/caniko/rs-harbor` join
`github.com/caniko/harbor-rs`. Aliases resolve transitively. Two producers
claiming one alias cause a `contract-conflict`; the lexicographically first
canonical coordinate wins.

## Observation

`supply::observe(root, repos)` reads committed `flake.lock` and `Cargo.lock` via
`git show`: try `origin/HEAD`, then the declared default branch, then `HEAD`.
No network, Nix evaluation, or uncommitted or stashed locks. A missing lock
yields no usages; a git or parse failure records a `FactError` and observation
continues for other repositories.

`repos` lists `{coordinate, relativePath, defaultBranch?}`; the CLI and MCP
server use the same inventory shape. Observation emits:

- one `repo:<coordinate>` node with `attrs.relativePath`;
- one usage per git or github input: `usage:<repo>#flake-input:<input>` with
  `usageKind: "flake-input"`, `path`, `input`, `direct`, `lockedRev` and
  `state: "unknown"`. The root input supplies a direct input's key and name.
  Lock keys (`nixpkgs_10`) renumber when locks change, so transitive pins share
  `usage:<repo>#flake-input:transitive:<producer>` per repository and producer:
  `direct: false`, null `input` and `lockedRev`, one `pins` edge per revision.
  `build` resolves producer aliases in that locator too. Array-valued root
  inputs are `follows`, not producers. A direct input's `follows` lists the
  input names the repository's own declarations reach through it
  (`["git-hooks"]` for `follows = "harbor-rs/git-hooks"`), excluding the
  producer's declarations in that input's subtree;
  `path` inputs are never producers;
- one usage per Cargo git dependency: `usage:<repo>#cargo-git:<package>` with
  `path: "Cargo.lock"` and the same revision attribute;
- `uses` (repository to usage) and `pins` (usage to
  `rev:<producer>@<revision>`) edges.

Coordinates come from the lock's `original` spec, falling back to `locked`.
Observation strips `git+`, `ssh://git@`, scp-style `git@host:owner/name` syntax,
queries and `.git` suffixes. Only `build` applies aliases, so producer facts
decide how names join.

## Snapshots and consumers

`store_path(root)` is
`$XDG_STATE_HOME/fleetix/supply/<sha256(root) first 16 hex>/graph.json`
(`~/.local/state` if `XDG_STATE_HOME` is unset). `save_snapshot` writes
atomically; `load_snapshot` reads it. `diff(previous, next)` returns
`fleetix.supply-diff.v1`: per-producer `added`, `removed` and `revisionChanged`
maps keyed by usage id, with each side's pinned revisions.

`consumers(graph, producer, target)` returns `fleetix.supply-consumers.v1`.
Each item is `{coordinate, relativePath, usage, input, direct, lockedRevs,
target, behind}`. Producer aliases resolve to canonical coordinates. `behind`
requires a supplied target revision the usage doesn't pin. MCP:
`fleetix_supply_consumers`.

`check_follows(root, graph, &mut report, fetch)` checks behind direct consumers.
Each `follows` name must be a root input in the producer's `flake.lock` at the
target (`git show <target>:flake.lock` in the observed checkout). `followsCheck`
is `satisfied`, `dangling` or `unknown`. A `dangling` result sets `blocked` to
`dangling-follows: <input>/<name>[, ...]`: relocking fails with "follows a
non-existent input".

With `fetch`, the check fetches missing checkout targets from `origin` (objects
only, 60 s bound). Without an observed checkout (e.g. a superproject component),
it uses the bare cache beside the snapshot, `producers/<sha256(coordinate)>.git`.
For `host/owner/repo` coordinates only, `fetch` populates it from
`https://<coordinate>.git` (shallow, blobless target, then lock blob), trying
aliases in turn on failure. Without `fetch`, that bare cache answers only for commits it already holds.
Unreadable locks (missing revision, missing `flake.lock`, or no checkout and
empty cache) yield `unknown` and block nothing; `followsUnknown` explains why.

`WorkItems` hands `fleetix.supply-work-items.v1` to an operator-configured
landing command: `{contract, producer, target, items}` with the resolved
`producer` coordinate and `target` revision. Each item
`{coordinate, relativePath, input, target}` describes a behind direct consumer
not blocked by `check_follows`. The library builds and serializes the handoff;
the caller writes it and runs the command
(`fleetix_supply_land` writes it beside the snapshot). Fleetix doesn't interpret
the command's output.

## Topology supply

Facts join topology's shared runner pools, binary caches and agent-minute
budgets. Forges and repositories stay out of topology. Pools and caches can
name their `services.catalog` operator. `metered` marks billed pools; pools
share their budget's monthly allowance.

```pkl
supply = new S.Supply {
  runnerPools = new {
    ["builder-nix"] = new S.RunnerPool {
      forgeHost = "git.example.test"
      labels = new Listing { "builder-nix" }
      service = "runner-nix"
      metered = true
    }
  }
  caches = new {
    ["fleet"] = new S.BinaryCache { url = "https://cache.example.test/fleet"; service = "cache" }
  }
  budgets = new {
    ["builder"] = new S.Budget { pools = new Listing { "builder-nix" }; minutesPerMonth = 2500 }
  }
}
```

Validation reports `supply.unknown_service` for missing catalog services,
`supply.duplicate_runner_label` for repeated labels on one forge host, and
`supply.unknown_budget_pool` for undeclared budget pools.

## Rules

- **R1 merge.** Merge nodes by id, edges by `(from, to, kind)`. Null attributes
  neither set nor contradict values. Conflicting kinds or non-null values for
  known attributes keep the first value and report `contract-conflict`.
  Deduplicate expectations, blockers, capabilities and errors.
- **R2 selection.** Per usage and producer, take rows of the usage's kind whose
  `match` entries all equal the owning repository's attributes. The row with the most `match`
  keys wins; distinct tied rows yield `contract-conflict`.
- **R3 coverage.** A winner covers the usage only if its status is `implemented` and `lands` is true.
  Otherwise report the row's `blocker` (default `no-capability`), appending
  `fallback` to the reason. No applicable row also yields `no-capability`.
- **R4 enrollment.** A covering row naming an `orchestrator` kind needs an
  `enrolledIn` edge from the repository to `orchestrator:<kind>/<name>` with
  `enabled: true`. Disabled or unflagged edges yield `operator-disabled` with
  the edge's `reason` and `blocker` as `subcode`; no edge yields `not-enrolled`.
- **R5 expectations.** Missing or null attributes after merge report their
  expectation's blocker. Another producer can set the attribute on the same node.
- **R6 topology.** Given a topology, `build` joins runner/cache nodes to
  `supply`. Match `runner:<forgeHost>/<label>` to a pool offering that label
  on that forge host, and `cache:<name>` to that cache. Report `unknown-runner`
  or `unknown-cache` once per repository with an edge to the unmatched node,
  or once without a repository if none has an edge. Without a topology, R6 performs no join.
- **R7 pass-through.** Node blockers become gaps, owned by the producer by default.

Any producer's winning row can cover a usage. Only uncovered usages report
row failures, one gap per producer.

## Reports

`gaps` returns `fleetix.supply-gaps.v1`:

- `summary`: repository and usage counts, `covered`, and `drift` split into
  `covered` and `uncovered`. `byBlocker` lists distinct repositories and usages
  per blocker; `byRepository` lists blockers per repository.
- `gaps[]`: `{repository, node, usageKind, blocker, subcode?, reason, owner,
  source}`. `source` is the rule family: `merge`, `capability`, `enrollment`,
  `expectation`, `topology` or `producer`. `owner` is the failing fact's
  producer or the blocker's declared owner.
- `errors[]`: unchanged errors with their producer.

`walk` returns `fleetix.supply-path.v1`: breadth-first from a node id
(`repo:<id>` for bare coordinates), forward or backward with `reverse`, up to
`depth` hops. Walk backward from `rev:` for its pins or `runner:` for its
dependents.

## Budgets

`budget` returns `fleetix.supply-budget.v1`, one forecast per topology budget.
It reads `workflow:<coordinate>#<path>` nodes with a `runsOn` edge to a runner
in any of the budget's pools:

- `attrs.observed`: `{windowDays, runs, agentMinutes, byLane, failedMinutes,
  killedMinutes}`, e.g. from an operator's CI observation overlay. `byLane`
  maps lanes (`push:default`, `push:branch`, `pull_request`) to minutes.
  Missing `observed` contributes nothing. Reject unknown keys in `observed`
  or `triggers`, negatives and non-positive `windowDays` (default 30). Minutes
  are per workflow, not per pool: full multi-pool minutes count toward each
  budget touched, making those forecasts upper bounds.
- `attrs.triggers`: static `{events, branches}`, e.g. from Simit. Empty
  `branches` means push runs on any branch.

`observedMinutes` scales workflows to 30 days. `updaterMinutes` adds planned
qualification for workflows on metered pools whose repository has an enabled
`enrolledIn` edge to the given orchestrator kind: `runsPerUpdate` × average
minutes per run × monthly updates. The orchestrator node's `runsPerUpdate`
defaults to 2. `forecastMinutes` sums both; `utilization` divides the forecast
by `minutesPerMonth`.

The report ranks candidates by estimated savings; estimates within a workflow can overlap,
so don't add them.

| Rule | Applies when | Savings |
| --- | --- | --- |
| `duplicate-trigger` | Triggers include push and pull_request, and push isn't limited (no branches, or a bare `*` or `**` pattern) | `push:branch` minutes |
| `heavy-on-pr` | The workflow averages more than 30 minutes per run | `pull_request` minutes |
| `failure-waste` | Any failed runs | `failedMinutes` |
| `timeout-waste` | Any killed or timed-out runs | `killedMinutes` |

## CLI

```bash
fleetix supply gaps --facts F... [--topology P] [--by blocker|repo] [--format human|json] [--max-age-days N]
fleetix supply path <node|coordinate> --facts F... [--reverse] [--depth N] [--format human|json]
fleetix supply graph --facts F...
fleetix supply budget --facts F... --topology P [--updates-per-month N] [--orchestrator KIND] [--format human|json]
fleetix supply observe --root DIR --inventory FILE [--facts F...] [--store] [--format human|json]
fleetix supply consumers PRODUCER [--target REV] (--root DIR | --facts F...) [--format human|json]
fleetix supply diff --from GRAPH --to GRAPH [--format human|json]
```

Each `--facts` file holds one document or a JSON array of documents.
`--topology` loads and validates Pkl for R6 and budgets. `--max-age-days` warns
on stderr when a document's observation exceeds the age limit.
The `observe` inventory is
`[{"coordinate": "...", "relativePath": "...", "defaultBranch": "..."}]`
(`defaultBranch` optional). `--facts` merges producer documents with the
observation. `--store` saves it and prints the diff against the prior snapshot
(empty previous graph on first run). `consumers --root DIR` reads the snapshot
from `observe --root DIR --store`; no facts file is needed after a refresh.
`diff` reads two stored `fleetix.supply-graph.v1` documents.

Human output uses Markdown tables. `--format json` prints the
`fleetix.supply-gaps.v1`, `fleetix.supply-path.v1`,
`fleetix.supply-budget.v1`, `fleetix.supply-diff.v1` or
`fleetix.supply-consumers.v1` report. `graph` prints `fleetix.supply-graph.v1`
JSON with the merged graph, its contract and merge conflicts;
`observe --store --format json` prints `{"graph": ..., "diff": ...}`.

Exit codes: 1 for topology evaluation failure; 2 for invalid facts, unreadable
inventory/graph or budget without topology; 3 for unreadable file; 4 for
unknown `path` node.

## Recommended blocker vocabulary

Producers may add codes beyond this shared vocabulary.

| Blocker | Meaning | Usual source |
| --- | --- | --- |
| `adapter-missing`, `pr-required-unsupported`, `provider-mismatch`, `scope-unsupported` | The best path is not implemented | producer matrix |
| `no-orchestrator` | Implemented, but nothing lands it | producer matrix |
| `manual-pin`, `transitive-pin`, `unpinned-runtime` | Flake inputs, repository variables, command-string pins, floating references | producer matrix |
| `config-unresolved`, `config-not-persistable`, `config-conflict` | Configuration source problems | producer node |
| `unknown-generator-revision` | No receipt or pin proves the generator revision | producer expectation, overlay |
| `not-enrolled`, `operator-disabled` | Enrollment policy | R4 and the operator overlay |
| `unknown-runner`, `unknown-cache` | The topology join failed | R6 |
| `generator-pin-skew`, `snapshot-unavailable` | Orchestrator or snapshot problems | operator overlay |
| `no-capability`, `contract-conflict` | Holes or contradictions in the facts | R1-R3 |

Operator `subcode` values for `operator-disabled` include `provider-mismatch`,
`pr-required`, `credential-denied`, `ruleset-unsupported`,
`plan-admission-unsupported`, `campaign-hold`, `config-error`,
`config-not-persisted`, `actions-disabled`, `local-edits-unreconciled`,
`repository-unready` and `covered-by-profile`.
