//! Dependency-aware construction shared by independent deployment attempts.
//!
//! This engine neither evaluates flakes nor activates machines. A backend supplies
//! an exact output graph; frontends retain their source, credentials and safety
//! stages. One train has one immutable builder/store policy. All clocks are supplied
//! by the caller, making fairness and restart behavior reproducible.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[cfg(all(unix, feature = "build-train-runtime"))]
pub mod runtime;

/// Native Nix construction and immutable deployment contracts.
#[cfg(all(unix, feature = "build-train-native"))]
pub mod native;

/// Standalone coordinator frontend, also reusable by architecture adapters.
#[cfg(all(unix, feature = "build-train-cli"))]
pub mod cli;

/// Version of the coordinator wire protocol and retirement archives.
pub const VERSION: u32 = 2;

/// Version of the persisted on-disk snapshot (`train.json` + WAL).
/// Kept distinct from wire [`VERSION`] so an older version-2 coordinator cannot
/// roll back onto a snapshot whose durable failures or receipts live in `train.wal`.
pub const JOURNAL_VERSION: u32 = 3;

/// Exact backend derivation and named output, never a package name or revision.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Goal {
    pub derivation: String,
    pub output: String,
}

impl fmt::Display for Goal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}^{}", self.derivation, self.output)
    }
}

impl From<Goal> for String {
    fn from(value: Goal) -> Self {
        value.to_string()
    }
}

impl TryFrom<String> for Goal {
    type Error = String;
    fn try_from(value: String) -> Result<Self, String> {
        let (derivation, output) = value.split_once('^').ok_or("goal must name an output")?;
        if derivation.is_empty() || output.is_empty() || output.contains('^') {
            return Err("invalid goal identity".into());
        }
        Ok(Self {
            derivation: derivation.into(),
            output: output.into(),
        })
    }
}

/// Restore-only work cannot fall through to source compilation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Build,
    Restore,
}

/// Immutable backend evidence plus the current realization plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definition {
    pub output_path: String,
    pub dependencies: BTreeSet<Goal>,
    pub operation: Operation,
}

/// Full static output graph. Restore nodes prune their build-only dependencies.
pub type Graph = BTreeMap<Goal, Definition>;

fn execution_goals(roots: &BTreeSet<Goal>, graph: &Graph) -> BTreeSet<Goal> {
    let mut selected = BTreeSet::new();
    let mut todo: Vec<_> = roots.iter().cloned().collect();
    while let Some(goal) = todo.pop() {
        let Some(definition) = graph.get(&goal) else {
            continue;
        };
        if selected.insert(goal) && definition.operation == Operation::Build {
            todo.extend(definition.dependencies.iter().cloned());
        }
    }
    selected
}

/// Request-scoped identity. Adding train membership never rewrites an attempt ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub attempt: String,
    pub target: String,
    pub source: String,
    pub roots: BTreeSet<Goal>,
    pub activates: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestRecord {
    pub request: Request,
    pub sequence: u64,
    pub cancelled: bool,
    pub admitted: bool,
    /// Old journals contain fully planned requests; new intake is held durably.
    #[serde(default = "prepared_by_default")]
    pub prepared: bool,
    /// Request-local failure, including construction failures preserved when
    /// another request explicitly retries a shared failed goal.
    #[serde(default)]
    pub preparation_error: Option<String>,
    /// Unix timestamp of the last lifecycle transition for TTL auto-reaping.
    /// `0` in pre-0.17 journals is initialized to startup time on reconcile.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub updated_at: u64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde predicates take the field by reference"
)]
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// Summary of actions taken during an automatic or on-demand healing sweep.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealReport {
    pub expired_fences: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancelled_superseded: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expired_held: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_terminal: Vec<String>,
    pub cancelled_orphan_dispatches: usize,
    pub timed_out_dispatches: usize,
}

impl HealReport {
    pub fn is_empty(&self) -> bool {
        self.expired_fences == 0
            && self.cancelled_superseded.is_empty()
            && self.expired_held.is_empty()
            && self.retired_terminal.is_empty()
            && self.cancelled_orphan_dispatches == 0
            && self.timed_out_dispatches == 0
    }
}

fn prepared_by_default() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeState {
    Pending,
    Running { serial: u64 },
    Complete,
    Failed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Node {
    pub definition: Definition,
    pub state: NodeState,
    pub queued_at: u64,
}

/// Receipt for one dispatched goal. Old generations cannot acknowledge new work.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Dispatch {
    pub goal: Goal,
    pub definition: Definition,
    pub serial: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Pending,
    Ready,
    Cancelled,
    Failed(String),
}

/// Durable fence survives client disconnect. It expires so a dead owner cannot
/// block dispatch forever; a pre-expiry journal (no recorded deadline) is expired.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fence {
    pub token: String,
    pub attempt: String,
    #[serde(default)]
    pub expires_at: u64,
}

/// Builder-local state. Mutation is serialized by the coordinator, not clients.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Train {
    pub version: u32,
    pub policy: String,
    pub requests: BTreeMap<String, RequestRecord>,
    pub nodes: BTreeMap<Goal, Node>,
    pub fence: Option<Fence>,
    /// After this bounded wait, oldest-ready wins over shared-first.
    pub aging_seconds: u64,
    sequence: u64,
    dispatch_serial: u64,
    latest_activation: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    planned_requests: BTreeSet<String>,
    #[serde(default)]
    wal_epoch: u64,
}

impl Train {
    pub fn new(policy: String, aging_seconds: u64) -> Self {
        Self {
            version: JOURNAL_VERSION,
            policy,
            requests: BTreeMap::new(),
            nodes: BTreeMap::new(),
            fence: None,
            aging_seconds,
            sequence: 0,
            dispatch_serial: 0,
            latest_activation: BTreeMap::new(),
            planned_requests: BTreeSet::new(),
            wal_epoch: 0,
        }
    }

    /// Reserve identity and activation order before asynchronous graph preparation.
    pub fn register(&mut self, request: Request, admitted: bool) -> Result<(), String> {
        if request.attempt.is_empty()
            || request.target.is_empty()
            || request.source.is_empty()
            || request.roots.is_empty()
        {
            return Err("request identity and roots must be nonempty".into());
        }
        if let Some(previous) = self.requests.get(&request.attempt) {
            if previous.request != request {
                return Err("attempt has a different frozen identity".into());
            }
            return Ok(());
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or("request sequence exhausted")?;
        if request.activates {
            self.latest_activation
                .insert(request.target.clone(), request.attempt.clone());
        }
        self.requests.insert(
            request.attempt.clone(),
            RequestRecord {
                request,
                sequence,
                cancelled: false,
                admitted,
                prepared: false,
                preparation_error: None,
                updated_at: 0,
            },
        );
        self.sequence = sequence;
        Ok(())
    }

    /// Validate the entire join before mutating durable state.
    pub fn submit(&mut self, request: Request, graph: Graph, now: u64) -> Result<(), String> {
        validate_graph(&request.roots, &graph)?;
        if self
            .requests
            .get(&request.attempt)
            .is_some_and(|record| record.request != request)
        {
            return Err("attempt has a different frozen identity".into());
        }
        for (goal, definition) in &graph {
            if let Some(previous) = self.nodes.get(goal) {
                let pruned = |def: &Definition| {
                    def.operation == Operation::Restore && def.dependencies.is_empty()
                };
                if previous.definition.output_path != definition.output_path
                    || (previous.definition.dependencies != definition.dependencies
                        && !pruned(&previous.definition)
                        && !pruned(definition))
                {
                    return Err(format!("conflicting backend evidence for {goal}"));
                }
            }
        }
        // A full derivation graph includes outputs that this request will never
        // need: cached parents prune source dependencies and siblings may be
        // unselected. Their dry-run classification cannot alter another request.
        let selected = execution_goals(&request.roots, &graph);
        let previously_needed: BTreeSet<_> = self
            .requests
            .iter()
            .filter(|(id, record)| {
                !record.cancelled
                    && (record.prepared
                        || (*id != &request.attempt
                            && self.planned_requests.contains(*id)
                            && record.preparation_error.is_none()))
            })
            .flat_map(|(_, record)| self.needed(&record.request.roots))
            .collect();
        let attempt = request.attempt.clone();
        self.register(request, true)?;
        for (goal, definition) in graph {
            let may_replan = selected.contains(&goal)
                && (definition.operation == Operation::Restore
                    || !previously_needed.contains(&goal));
            self.nodes
                .entry(goal)
                .and_modify(|node| {
                    // New substitutes may prune required builds; source work may
                    // replace only an unused plan, never a promised restoration.
                    if node.state == NodeState::Pending && may_replan {
                        if definition.operation == Operation::Build
                            && node.definition.operation == Operation::Restore
                            && node.definition.dependencies.is_empty()
                        {
                            node.definition
                                .dependencies
                                .clone_from(&definition.dependencies);
                        }
                        node.definition.operation = definition.operation;
                    }
                })
                .or_insert(Node {
                    definition,
                    state: NodeState::Pending,
                    queued_at: now,
                });
        }
        let record = self
            .requests
            .get_mut(&attempt)
            .ok_or("missing prepared request")?;
        record.prepared = true;
        record.preparation_error = None;
        record.updated_at = now;
        self.planned_requests.insert(attempt);
        Ok(())
    }

    pub fn preparation_failed(&mut self, attempt: &str, error: String) -> Result<(), String> {
        self.requests
            .get_mut(attempt)
            .ok_or("unknown request")?
            .preparation_error = Some(error);
        Ok(())
    }

    /// Full evidence closure used for retention, including build-only dependencies.
    pub fn retained_graph(&self, attempt: &str) -> Result<Graph, String> {
        let record = self.requests.get(attempt).ok_or("unknown request")?;
        let mut graph = Graph::new();
        let mut todo: Vec<_> = record.request.roots.iter().cloned().collect();
        while let Some(goal) = todo.pop() {
            if graph.contains_key(&goal) {
                continue;
            }
            if let Some(node) = self.nodes.get(&goal) {
                todo.extend(node.definition.dependencies.iter().cloned());
                graph.insert(goal, node.definition.clone());
            }
        }
        Ok(graph)
    }

    /// Explicitly release terminal membership after the coordinator archives evidence.
    /// Activation tombstones remain, so retiring a newer request never promotes an older one.
    pub fn retire(&mut self, attempt: &str) -> Result<RequestRecord, String> {
        if self.outcome(attempt)? == Outcome::Pending {
            return Err("pending request cannot be retired".into());
        }
        if self
            .fence
            .as_ref()
            .is_some_and(|fence| fence.attempt == attempt)
        {
            return Err("fence owner cannot be retired".into());
        }
        if self
            .retained_graph(attempt)?
            .keys()
            .any(|goal| matches!(self.nodes[goal].state, NodeState::Running { .. }))
        {
            return Err("request still owns running work".into());
        }
        let record = self.requests.remove(attempt).ok_or("unknown request")?;
        self.planned_requests.remove(attempt);
        let mut retained: BTreeSet<_> = self
            .requests
            .keys()
            .map(|id| self.retained_graph(id))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flat_map(BTreeMap::into_keys)
            .collect();
        let builders: BTreeSet<_> = self
            .nodes
            .iter()
            .filter(|(goal, node)| {
                node.definition.operation == Operation::Build
                    && (retained.contains(*goal) || matches!(node.state, NodeState::Running { .. }))
            })
            .map(|(goal, _)| goal.derivation.clone())
            .collect();
        // Archive only the retiring request's evidence, but keep sibling
        // reservations (and their evidence) for remaining or interrupted builds.
        let mut todo: Vec<_> = self
            .nodes
            .iter()
            .filter(|(goal, node)| {
                builders.contains(&goal.derivation)
                    || matches!(node.state, NodeState::Running { .. })
            })
            .map(|(goal, _)| goal.clone())
            .collect();
        while let Some(goal) = todo.pop() {
            if retained.insert(goal.clone()) {
                if let Some(node) = self.nodes.get(&goal) {
                    todo.extend(node.definition.dependencies.iter().cloned());
                }
            }
        }
        self.nodes.retain(|goal, _| retained.contains(goal));
        Ok(record)
    }

    pub fn cancel(&mut self, attempt: &str) -> Result<(), String> {
        self.requests
            .get_mut(attempt)
            .ok_or("unknown request")?
            .cancelled = true;
        // If this attempt already holds the activation fence and no workers are
        // running, release the fence immediately so cancelling an activation
        // does not leave dispatch frozen until fence expiry.
        if self.drained()
            && self
                .fence
                .as_ref()
                .is_some_and(|fence| fence.attempt == attempt)
        {
            self.fence = None;
        }
        Ok(())
    }

    /// Intake and graph preparation may precede the caller's live safety stages.
    pub fn hold(&mut self, attempt: &str) -> Result<(), String> {
        self.requests
            .get_mut(attempt)
            .ok_or("unknown request")?
            .admitted = false;
        Ok(())
    }

    pub fn admit(&mut self, attempt: &str) -> Result<(), String> {
        let record = self.requests.get_mut(attempt).ok_or("unknown request")?;
        if record.cancelled {
            return Err("cancelled request requires an explicit retry".into());
        }
        record.admitted = true;
        Ok(())
    }

    /// Retry is explicit; the frontend still reruns its own required live stages.
    pub fn retry(&mut self, attempt: &str) -> Result<(), String> {
        let roots = self
            .requests
            .get(attempt)
            .ok_or("unknown request")?
            .request
            .roots
            .clone();
        let prepared = self.requests[attempt].prepared;
        let failed: BTreeSet<_> = if prepared {
            self.needed(&roots)
        } else {
            BTreeSet::new()
        }
        .into_iter()
        .filter(|goal| matches!(self.nodes[goal].state, NodeState::Failed(_)))
        .collect();
        // Resetting a shared node must not implicitly retry every request that
        // failed on it, restoring their admission/priority or exceeding capacity.
        // Preserve their terminal outcomes in the existing request-error field;
        // only their own explicit retry may clear that durable failure.
        self.capture_failures();
        for goal in failed {
            let node = self.nodes.get_mut(&goal).ok_or("missing retry goal")?;
            node.state = NodeState::Pending;
        }
        let record = self.requests.get_mut(attempt).ok_or("unknown request")?;
        record.cancelled = false;
        record.admitted = false;
        record.preparation_error = None;
        if !prepared {
            self.planned_requests.remove(attempt);
        }
        Ok(())
    }

    /// Failure is propagated only through dependencies actually needed for building.
    pub fn outcome(&self, attempt: &str) -> Result<Outcome, String> {
        let record = self.requests.get(attempt).ok_or("unknown request")?;
        if record.cancelled {
            return Ok(Outcome::Cancelled);
        }
        if let Some(error) = &record.preparation_error {
            return Ok(Outcome::Failed(error.clone()));
        }
        if !record.prepared {
            return Ok(Outcome::Pending);
        }
        let needed = self.needed(&record.request.roots);
        for goal in &needed {
            if let NodeState::Failed(detail) = &self.nodes[goal].state {
                return Ok(Outcome::Failed(format!("{goal}: {detail}")));
            }
        }
        if record
            .request
            .roots
            .iter()
            .all(|goal| self.nodes[goal].state == NodeState::Complete)
        {
            Ok(Outcome::Ready)
        } else {
            Ok(Outcome::Pending)
        }
    }

    fn needed(&self, roots: &BTreeSet<Goal>) -> BTreeSet<Goal> {
        let mut needed = BTreeSet::new();
        let mut todo: Vec<_> = roots.iter().cloned().collect();
        while let Some(goal) = todo.pop() {
            if !needed.insert(goal.clone()) {
                continue;
            }
            let node = &self.nodes[&goal];
            if node.state != NodeState::Complete && node.definition.operation == Operation::Build {
                todo.extend(node.definition.dependencies.iter().cloned());
            }
        }
        needed
    }

    /// Select from the ready frontier; running goals are never reprioritized.
    pub fn dispatch(&mut self, now: u64) -> Result<Option<Dispatch>, String> {
        self.dispatch_where(now, |_, _| true)
    }

    /// Select eligible work from the ready frontier without consuming excluded
    /// goals. The caller owns placement and execution capacity; this predicate
    /// does not reserve either. Dependency readiness, fairness, independent
    /// request interests and derivation-level named-output deduplication retain
    /// exactly the same semantics as [`Self::dispatch`].
    pub fn dispatch_where(
        &mut self,
        now: u64,
        eligible: impl Fn(&Goal, &Definition) -> bool,
    ) -> Result<Option<Dispatch>, String> {
        if self.fence.is_some() {
            return Ok(None);
        }
        let mut interests: BTreeMap<Goal, usize> = BTreeMap::new();
        let mut build_interests: BTreeMap<String, usize> = BTreeMap::new();
        let mut roots = BTreeSet::new();
        // Native Nix may produce several named outputs in one builder process.
        // A second output of that derivation must not occupy another worker.
        let running_derivations: BTreeSet<_> = self
            .nodes
            .iter()
            .filter(|(_, node)| matches!(node.state, NodeState::Running { .. }))
            .map(|(goal, _)| goal.derivation.as_str())
            .collect();
        for (id, record) in &self.requests {
            if !record.admitted || !record.prepared {
                continue;
            }
            if self.outcome(id)? != Outcome::Pending {
                continue;
            }
            roots.extend(record.request.roots.iter().cloned());
            let mut request_builds = BTreeSet::new();
            for goal in self.needed(&record.request.roots) {
                if self.nodes[&goal].definition.operation == Operation::Build {
                    request_builds.insert(goal.derivation.clone());
                }
                *interests.entry(goal).or_default() += 1;
            }
            // Distinct named outputs still share one native builder. Count each
            // interested request once; restore-only goals retain exact-output priority.
            for derivation in request_builds {
                *build_interests.entry(derivation).or_default() += 1;
            }
        }
        let chosen = interests
            .iter()
            .filter(|(goal, _)| {
                let node = &self.nodes[*goal];
                node.state == NodeState::Pending
                    && eligible(goal, &node.definition)
                    && !running_derivations.contains(goal.derivation.as_str())
                    && (node.definition.operation == Operation::Restore
                        || node
                            .definition
                            .dependencies
                            .iter()
                            .all(|dep| self.nodes[dep].state == NodeState::Complete))
            })
            .min_by_key(|(goal, count)| {
                let node = &self.nodes[*goal];
                let aged = now.saturating_sub(node.queued_at) >= self.aging_seconds;
                let count = if node.definition.operation == Operation::Build {
                    build_interests[&goal.derivation]
                } else {
                    **count
                };
                (
                    !aged,
                    if aged { node.queued_at } else { 0 },
                    if aged { 0 } else { usize::MAX - count },
                    !roots.contains(*goal),
                    node.queued_at,
                    (*goal).clone(),
                )
            })
            .map(|(goal, _)| goal.clone());
        let Some(goal) = chosen else {
            return Ok(None);
        };
        self.dispatch_serial = self
            .dispatch_serial
            .checked_add(1)
            .ok_or("dispatch sequence exhausted")?;
        let node = self.nodes.get_mut(&goal).ok_or("missing dispatched node")?;
        node.state = NodeState::Running {
            serial: self.dispatch_serial,
        };
        Ok(Some(Dispatch {
            goal,
            definition: node.definition.clone(),
            serial: self.dispatch_serial,
        }))
    }

    pub fn finish(&mut self, dispatch: &Dispatch, result: Result<(), String>) {
        self.finish_with_failures(dispatch, result);
    }

    fn finish_with_failures(
        &mut self,
        dispatch: &Dispatch,
        result: Result<(), String>,
    ) -> Vec<(String, String)> {
        let mut failed = false;
        if let Some(node) = self.nodes.get_mut(&dispatch.goal) {
            if node.state
                == (NodeState::Running {
                    serial: dispatch.serial,
                })
            {
                failed = result.is_err();
                node.state = result.map_or_else(NodeState::Failed, |()| NodeState::Complete);
            }
        }
        if failed {
            return self.capture_failures();
        }
        Vec::new()
    }

    // Capture request outcomes before store evidence or shared-node retries can
    // replace a failure. The existing version-2 request-error field keeps this
    // compatible with legacy journals and is cleared only by that request's retry.
    fn capture_failures(&mut self) -> Vec<(String, String)> {
        let failures: Vec<_> = self
            .requests
            .iter()
            .filter(|(_, record)| record.preparation_error.is_none())
            .filter_map(|(id, _)| match self.outcome(id) {
                Ok(Outcome::Failed(error)) => Some((id.clone(), error)),
                _ => None,
            })
            .collect();
        for (id, error) in &failures {
            if let Some(record) = self.requests.get_mut(id) {
                record.preparation_error = Some(error.clone());
            }
        }
        failures
    }

    /// Store evidence replaces interrupted receipts, including vanished complete outputs.
    /// Failed requests retain their original outcomes until explicit retry. The
    /// backend must retain GC roots before passing this evidence.
    pub fn reconcile(&mut self, valid: &BTreeSet<Goal>) {
        self.capture_failures();
        for (goal, node) in &mut self.nodes {
            if valid.contains(goal) {
                node.state = NodeState::Complete;
            } else if matches!(node.state, NodeState::Running { .. } | NodeState::Complete) {
                node.state = NodeState::Pending;
            }
        }
    }

    pub fn running(&self) -> usize {
        self.nodes
            .values()
            .filter(|node| matches!(node.state, NodeState::Running { .. }))
            .count()
    }

    pub fn drained(&self) -> bool {
        self.running() == 0
    }

    /// Take or refresh the activation fence. Dispatch stays closed while the
    /// fence is live, and another attempt cannot take it from its owner.
    pub fn fence(&mut self, attempt: &str, now: u64, seconds: u64) -> Result<String, String> {
        if !self.requests.contains_key(attempt) {
            return Err("unknown request".into());
        }
        let expires_at = now.saturating_add(seconds);
        if let Some(fence) = &mut self.fence {
            if fence.expires_at > now {
                return if fence.attempt == attempt {
                    fence.expires_at = expires_at;
                    Ok(fence.token.clone())
                } else {
                    Err(format!("builder fenced by {}", fence.attempt))
                };
            }
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("fence sequence exhausted")?;
        let token = format!("{}-{}", attempt, self.sequence);
        self.fence = Some(Fence {
            token: token.clone(),
            attempt: attempt.into(),
            expires_at,
        });
        Ok(token)
    }

    /// Drop a fence whose deadline passed. Returns whether dispatch reopened.
    pub fn expire_fence(&mut self, now: u64) -> bool {
        if self
            .fence
            .as_ref()
            .is_some_and(|fence| fence.expires_at <= now)
        {
            self.fence = None;
            return true;
        }
        false
    }

    /// Idempotent: a token which no longer holds the fence is already released.
    pub fn release_fence(&mut self, token: &str) -> Result<(), String> {
        if self.fence.as_ref().is_none_or(|fence| fence.token != token) {
            return Ok(());
        }
        if !self.drained() {
            return Err("builder workers have not drained".into());
        }
        self.fence = None;
        Ok(())
    }

    /// Newest submitted activating request wins. Build-only requests never supersede.
    /// Frontends call this while holding the existing target activation lease.
    pub fn authorize_activation(&self, attempt: &str) -> Result<(), String> {
        let record = self.requests.get(attempt).ok_or("unknown request")?;
        if !record.request.activates {
            return Err("build-only request cannot activate".into());
        }
        if !record.admitted {
            return Err("request has not passed caller admission".into());
        }
        if self
            .latest_activation
            .get(&record.request.target)
            .map(String::as_str)
            != Some(attempt)
        {
            return Err("superseded by a newer activation request for this target".into());
        }
        if self.outcome(attempt)? != Outcome::Ready {
            return Err("construction is not ready".into());
        }
        Ok(())
    }

    /// Record a lifecycle timestamp on a request for TTL auto-reaping.
    pub fn touch_request(&mut self, attempt: &str, now: u64) {
        if let Some(record) = self.requests.get_mut(attempt) {
            record.updated_at = now;
        }
    }

    /// Stamp legacy v2 journal records that have `updated_at == 0` so they do
    /// not immediately expire on upgrade.
    pub fn touch_missing_timestamps(&mut self, now: u64) {
        for record in self.requests.values_mut() {
            if record.updated_at == 0 {
                record.updated_at = now;
            }
        }
    }

    /// Whether an activating request has been superseded by a newer activating
    /// request for the same target.
    pub fn is_superseded(&self, attempt: &str) -> bool {
        let Some(record) = self.requests.get(attempt) else {
            return false;
        };
        record.request.activates
            && self
                .latest_activation
                .get(&record.request.target)
                .map(String::as_str)
                != Some(attempt)
    }

    /// Auto-cancel pending activating requests that are already superseded by a
    /// newer activating request for the same target. Already-ready requests are
    /// left intact for retirement.
    pub fn cancel_superseded(&mut self, now: u64) -> Vec<String> {
        let superseded: Vec<String> = self
            .requests
            .keys()
            .filter(|id| self.is_superseded(id) && self.outcome(id).ok() == Some(Outcome::Pending))
            .cloned()
            .collect();
        for id in &superseded {
            let _ = self.cancel(id);
            self.touch_request(id, now);
        }
        superseded
    }

    /// Auto-cancel abandoned held (`!admitted && !cancelled`) requests whose
    /// caller never admitted them within `ttl_seconds`.
    pub fn expire_held(&mut self, now: u64, ttl_seconds: u64) -> Vec<String> {
        if ttl_seconds == 0 {
            return Vec::new();
        }
        let expired: Vec<String> = self
            .requests
            .iter()
            .filter(|(id, record)| {
                !record.admitted
                    && !record.cancelled
                    && record.updated_at > 0
                    && now.saturating_sub(record.updated_at) >= ttl_seconds
                    && self.outcome(id).ok() == Some(Outcome::Pending)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            let _ = self.cancel(id);
            self.touch_request(id, now);
        }
        expired
    }

    /// List terminal (`Ready`, `Failed`, `Cancelled`) requests older than
    /// `ttl_seconds` that neither own the active fence nor have running nodes,
    /// so the coordinator can auto-retire them and prune their GC roots.
    pub fn expired_terminal(&self, now: u64, ttl_seconds: u64) -> Vec<String> {
        if ttl_seconds == 0 {
            return Vec::new();
        }
        self.requests
            .iter()
            .filter(|(id, record)| {
                record.updated_at > 0
                    && now.saturating_sub(record.updated_at) >= ttl_seconds
                    && self
                        .fence
                        .as_ref()
                        .is_none_or(|fence| fence.attempt != **id)
                    && self
                        .outcome(id)
                        .is_ok_and(|outcome| outcome != Outcome::Pending)
                    && self.retained_graph(id).is_ok_and(|graph| {
                        !graph
                            .keys()
                            .any(|goal| matches!(self.nodes[goal].state, NodeState::Running { .. }))
                    })
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Whether at least one admitted, prepared, pending request still needs
    /// `goal` (or any sibling output of the same derivation for a build).
    pub fn has_live_interest(&self, goal: &Goal) -> bool {
        let is_build = self
            .nodes
            .get(goal)
            .is_some_and(|node| node.definition.operation == Operation::Build);
        for (id, record) in &self.requests {
            if !record.admitted || !record.prepared || record.cancelled {
                continue;
            }
            if self.outcome(id).ok() != Some(Outcome::Pending) {
                continue;
            }
            let needed = self.needed(&record.request.roots);
            if needed.contains(goal)
                || (is_build
                    && needed
                        .iter()
                        .any(|candidate| candidate.derivation == goal.derivation))
            {
                return true;
            }
        }
        false
    }

    /// Return a running dispatch back to `Pending` when cancelled by the
    /// coordinator (shutdown or orphaned-work cancellation), avoiding poisoning
    /// shared nodes with `NodeState::Failed`.
    pub fn requeue_cancelled(&mut self, dispatch: &Dispatch) -> bool {
        if let Some(node) = self.nodes.get_mut(&dispatch.goal) {
            if node.state
                == (NodeState::Running {
                    serial: dispatch.serial,
                })
            {
                node.state = NodeState::Pending;
                return true;
            }
        }
        false
    }
}

fn validate_graph(roots: &BTreeSet<Goal>, graph: &Graph) -> Result<(), String> {
    if roots.iter().any(|root| !graph.contains_key(root)) {
        return Err("missing root definition".into());
    }
    let mut remaining: BTreeMap<_, _> = graph
        .iter()
        .map(|(goal, def)| (goal.clone(), def.dependencies.len()))
        .collect();
    let mut users: BTreeMap<Goal, Vec<Goal>> = BTreeMap::new();
    for (goal, definition) in graph {
        if definition.output_path.is_empty() {
            return Err(format!("missing output for {goal}"));
        }
        for dep in &definition.dependencies {
            if !graph.contains_key(dep) {
                return Err(format!("missing dependency {dep}"));
            }
            users.entry(dep.clone()).or_default().push(goal.clone());
        }
    }
    let mut ready: Vec<_> = remaining
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(g, _)| g.clone())
        .collect();
    let mut visited = 0;
    while let Some(goal) = ready.pop() {
        visited += 1;
        for user in users.get(&goal).into_iter().flatten() {
            let n = remaining.get_mut(user).ok_or("missing graph node")?;
            *n -= 1;
            if *n == 0 {
                ready.push(user.clone());
            }
        }
    }
    if visited != graph.len() {
        return Err("dependency cycle".into());
    }
    Ok(())
}
