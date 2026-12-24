//! Single-writer cluster admission. Only the gateway supplies observations,
//! authenticated principals, resource floors, issuer time and quiescence evidence.
//! No cluster slot is a host in the Hub's placement domain.

use super::{
    ClaimKind, ClaimOutcome, ClaimStage, ComputeClaim, ComputeError, ComputeTracker,
    HeartbeatRequest, HostRole, HostTelemetrySample, PersistedState, PlacementRequest,
    SCHEMA_VERSION, evaluation,
};
use crate::{ClusterFeature, ClusterPool, ClusterTrust, Supply, ValidationReport};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const LEASE_SECS: u64 = 60;
pub const HEARTBEAT_SECS: u64 = 15;
pub const MAX_OBSERVATION_AGE: TimeDelta =
    TimeDelta::seconds(super::MAX_TELEMETRY_TTL_SECS.cast_signed());
const TRANSFER_IDLE: TimeDelta = TimeDelta::seconds(120);
const STAGING_LIMIT: TimeDelta = TimeDelta::minutes(10);
const RETENTION: TimeDelta = TimeDelta::hours(24);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolId {
    pub cluster_id: String,
    pub pool_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClusterLane {
    Cargo,
    NixJob,
    NixBuilder,
}

impl ClusterLane {
    fn kind(self) -> ClaimKind {
        match self {
            Self::Cargo => ClaimKind::Generic,
            Self::NixJob | Self::NixBuilder => ClaimKind::NixOffload,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BlockReason {
    Stale,
    Untested,
    Draining,
    OverQuota,
    Unschedulable,
    Busy,
    MissingFeature,
    InsufficientMemory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PoolReadiness {
    ReadySlots(u32),
    /// Installed, admission-tested and able to wake, but not a ready device.
    ScaleFromZeroCapable,
    Blocked(BlockReason),
}

/// Live evidence, never restored from the durable snapshot. `ReadySlots` is
/// total schedulable capacity, before subtracting this writer's own leases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolObservation {
    pub tested_at: DateTime<Utc>,
    pub observed_at: DateTime<Utc>,
    pub baseline_tested: bool,
    pub admission_tested: BTreeSet<ClusterFeature>,
    pub currently_usable: BTreeSet<ClusterFeature>,
    pub capacity: PoolReadiness,
    pub reserved_overhead_bytes: u64,
}

impl PoolObservation {
    // Test results and live capacity have independent clocks. At the same
    // test timestamp an expiring proof can only remove permissions.
    fn supersedes(&self, old: &Self) -> bool {
        (self.tested_at > old.tested_at
            || (self.tested_at == old.tested_at
                && (!self.baseline_tested || old.baseline_tested)
                && self.admission_tested.is_subset(&old.admission_tested)))
            && (self.observed_at > old.observed_at
                || (self.observed_at == old.observed_at
                    && self.currently_usable == old.currently_usable
                    && self.capacity == old.capacity
                    && self.reserved_overhead_bytes == old.reserved_overhead_bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolAvailability {
    pub readiness: PoolReadiness,
    pub features: BTreeSet<ClusterFeature>,
}

struct Pools<'a> {
    supply: &'a Supply,
    freshness: TimeDelta,
    observations: BTreeMap<PoolId, PoolObservation>,
}

impl Pools<'_> {
    fn pool(&self, id: &PoolId) -> Result<&ClusterPool, ClusterError> {
        self.supply
            .clusters
            .get(&id.cluster_id)
            .and_then(|c| c.pools.get(&id.pool_id))
            .ok_or(ClusterError::UnknownPool)
    }

    fn availability(
        &self,
        id: &PoolId,
        state: &ClusterSnapshot,
        held: u32,
        now: DateTime<Utc>,
    ) -> Result<PoolAvailability, ClusterError> {
        let pool = self.pool(id)?;
        let blocked = |reason| {
            Ok(PoolAvailability {
                readiness: PoolReadiness::Blocked(reason),
                features: BTreeSet::new(),
            })
        };
        let Some(obs) = self.observations.get(id) else {
            return blocked(BlockReason::Stale);
        };
        if state.watermark(id) != Some(obs) {
            return blocked(BlockReason::Stale);
        }
        // A renamed or removed pool can still have pods in this namespace.
        // Legacy records without a namespace hold the cluster until drained.
        if state.active.values().any(|r| {
            r.grant.pool.cluster_id == id.cluster_id
                && (r.namespace.is_empty()
                    || (r.namespace == pool.namespace && r.grant.trust != pool.trust))
        }) {
            return blocked(BlockReason::Draining);
        }
        if [obs.tested_at, obs.observed_at]
            .iter()
            .any(|&at| at > now || now - at >= self.freshness)
        {
            return blocked(BlockReason::Stale);
        }
        if !obs.baseline_tested {
            return blocked(BlockReason::Untested);
        }
        if obs.reserved_overhead_bytes >= u64::from(pool.memory_mib) << 20 {
            return blocked(BlockReason::InsufficientMemory);
        }
        let readiness = match obs.capacity {
            PoolReadiness::ReadySlots(total) => {
                let ready = total.min(pool.slots).saturating_sub(held);
                if ready == 0 {
                    return blocked(BlockReason::Busy);
                }
                PoolReadiness::ReadySlots(ready)
            }
            other => {
                return Ok(PoolAvailability {
                    readiness: other,
                    features: BTreeSet::new(),
                });
            }
        };
        let features = pool
            .features
            .iter()
            .copied()
            .filter(|feature| {
                obs.admission_tested.contains(feature) && obs.currently_usable.contains(feature)
            })
            .collect();
        Ok(PoolAvailability {
            readiness,
            features,
        })
    }
}

/// Gateway-authorized reservation payload. The authenticated owner is supplied
/// separately. `evaluator` applies the configured floor and ceiling at both gates.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterRequest {
    pub request_id: String,
    pub repo_id: String,
    pub mode: String,
    pub pool: PoolId,
    pub lane: ClusterLane,
    pub trust: ClusterTrust,
    pub system: String,
    pub required_bytes: u64,
    pub required_features: BTreeSet<ClusterFeature>,
    pub evaluator: Option<Evaluator>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evaluator {
    pub minimum_slot_bytes: u64,
    pub ceiling_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReconcileReason {
    StartPending,
    CancelRequested,
    LeaseExpired,
    TransferIdle,
    StagingLimit,
    PoolChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RequestState {
    Reserved,
    Staged,
    Reconciling(ReconcileReason),
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartBinding {
    pub manifest_digest: String,
    pub operation_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Execution {
    pub binding: StartBinding,
    pub job_name: String,
    pub pod_uid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterSlotGrant {
    pub request_id: String,
    pub pool: PoolId,
    pub slot: u32,
    pub slot_epoch: u64,
    pub lane: ClusterLane,
    pub trust: ClusterTrust,
    pub claim: ComputeClaim,
    pub state: RequestState,
    pub execution: Option<Execution>,
}

/// All three components must match the issuer's current grant.
#[derive(Debug, Clone, Copy)]
pub struct Fence<'a> {
    pub claim_id: &'a str,
    pub generation: u64,
    pub slot_epoch: u64,
}

impl ClusterSlotGrant {
    pub fn fence(&self) -> Fence<'_> {
        Fence {
            claim_id: &self.claim.id,
            generation: self.claim.generation,
            slot_epoch: self.slot_epoch,
        }
    }

    fn pod_uid(&self) -> Option<&str> {
        self.execution.as_ref()?.pod_uid.as_deref()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reservation {
    Granted(ClusterSlotGrant),
    Replay(ClusterSlotGrant),
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartOutcome {
    /// Only this outcome authorizes creation of the deterministic job.
    Bound(Execution),
    Replay(Execution),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClusterError {
    UnknownPool,
    UnknownClaim,
    Forbidden,
    /// Identity or payload mismatch (HTTP 409).
    Conflict,
    Fenced,
    InvalidRequest,
    Unavailable(BlockReason),
    Compute(ComputeError),
    Evaluation(evaluation::EvaluationCandidateError),
    Storage(String),
}

impl fmt::Display for ClusterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cluster admission: {self:?}")
    }
}

impl std::error::Error for ClusterError {}

impl From<ComputeError> for ClusterError {
    fn from(error: ComputeError) -> Self {
        Self::Compute(error)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    grant: ClusterSlotGrant,
    request_digest: [u8; 32],
    request: ClusterRequest,
    #[serde(default)]
    namespace: String,
    last_transfer: DateTime<Utc>,
    #[serde(default)]
    last_worker_heartbeat: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
}

impl Record {
    fn revoke(&mut self, state: RequestState, now: DateTime<Utc>) {
        self.grant.claim.reconcile(now);
        self.grant.state = state;
        // The claim's lease timestamp alone may outlive a cancellation or a
        // staging timeout. Neither grants authority while reconciling.
        self.revoked_at = Some(now);
    }

    fn writer(&self, pod_uid: &str) -> Result<(), ClusterError> {
        if self.grant.state == RequestState::Running && self.grant.pod_uid() == Some(pod_uid) {
            Ok(())
        } else {
            Err(ClusterError::Fenced)
        }
    }

    fn advance(&mut self, now: DateTime<Utc>) {
        if self.revoked_at.is_some() {
            return;
        }
        let claim = &self.grant.claim;
        let mut deadline = (claim.expires_at, ReconcileReason::LeaseExpired);
        if self.grant.state != RequestState::Running {
            for (at, reason) in [
                (
                    claim.claimed_at.checked_add_signed(STAGING_LIMIT),
                    ReconcileReason::StagingLimit,
                ),
                (
                    self.last_transfer
                        .checked_add_signed(TRANSFER_IDLE)
                        .filter(|_| self.grant.state == RequestState::Reserved),
                    ReconcileReason::TransferIdle,
                ),
            ] {
                if let Some(at) = at.filter(|at| *at < deadline.0) {
                    deadline = (at, reason);
                }
            }
        }
        if deadline.0 <= now {
            self.revoke(RequestState::Reconciling(deadline.1), deadline.0);
        }
    }
}

/// JSON-safe durable state. The live records are the tracker claims, not a
/// second ledger. Synthetic samples and their watermarks are transaction-local.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterSnapshot {
    next_generation: u64,
    // Cluster -> pool -> slot; absent slots start at epoch 1.
    epochs: BTreeMap<String, BTreeMap<String, BTreeMap<u32, u64>>>,
    // Replay fences only: on restart a new live observation is still required.
    #[serde(default)]
    watermarks: BTreeMap<String, BTreeMap<String, PoolObservation>>,
    active: BTreeMap<String, Record>,
    // Owner -> request ID. Retain the final status for recovery by ID.
    retired: BTreeMap<String, BTreeMap<String, Record>>,
}

impl Default for ClusterSnapshot {
    fn default() -> Self {
        Self {
            next_generation: 1,
            epochs: BTreeMap::new(),
            watermarks: BTreeMap::new(),
            active: BTreeMap::new(),
            retired: BTreeMap::new(),
        }
    }
}

/// Serialize writers across the owner/request index, generation and pool state.
/// For example, lock the snapshot row with SELECT FOR UPDATE, deserialize,
/// sample the trusted issuer clock under the lock, call `update` exactly once
/// with that timestamp, save and COMMIT before returning its value. A storage
/// failure must not publish the value. Even a denied operation may expire a
/// lease; the closure's return value is not a transaction rollback signal.
pub trait ClusterStateStore {
    type Error: fmt::Display;
    fn transaction<T>(
        &mut self,
        update: impl FnOnce(&mut ClusterSnapshot, DateTime<Utc>) -> T,
    ) -> Result<T, Self::Error>;
}

impl ClusterSnapshot {
    fn watermark(&self, id: &PoolId) -> Option<&PoolObservation> {
        self.watermarks.get(&id.cluster_id)?.get(&id.pool_id)
    }

    fn advance(&mut self, pools: &Pools<'_>, now: DateTime<Utc>) {
        for record in self.active.values_mut() {
            record.advance(now);
            if record.revoked_at.is_none()
                && !pools.pool(&record.grant.pool).is_ok_and(|pool| {
                    pool.namespace == record.namespace
                        && pool.trust == record.grant.trust
                        && pool.system == record.request.system
                })
            {
                record.revoke(RequestState::Reconciling(ReconcileReason::PoolChanged), now);
            }
        }
        self.retired.retain(|_, requests| {
            requests.retain(|_, record| record.revoked_at.is_none_or(|at| now - at < RETENTION));
            !requests.is_empty()
        });
    }

    fn lookup(&self, owner: &str, request_id: &str) -> Option<&Record> {
        self.active
            .values()
            .find(|r| r.grant.claim.owner_principal == owner && r.grant.request_id == request_id)
            .or_else(|| self.retired.get(owner)?.get(request_id))
    }

    fn checked(&self, owner: &str, fence: Fence<'_>) -> Result<&Record, ClusterError> {
        let record = self
            .active
            .get(fence.claim_id)
            .ok_or(ClusterError::UnknownClaim)?;
        let grant = &record.grant;
        if grant.claim.owner_principal != owner {
            return Err(ClusterError::Forbidden);
        }
        if grant.claim.generation != fence.generation
            || grant.claim.host_boot_id.parse::<u64>() != Ok(fence.slot_epoch)
            || grant.slot_epoch != fence.slot_epoch
            || self.epoch(&grant.pool, grant.slot) != fence.slot_epoch
        {
            return Err(ClusterError::Fenced);
        }
        Ok(record)
    }

    fn live(
        &self,
        owner: &str,
        fence: Fence<'_>,
        now: DateTime<Utc>,
    ) -> Result<&Record, ClusterError> {
        let record = self.checked(owner, fence)?;
        let claim = &record.grant.claim;
        if record.revoked_at.is_some()
            || !claim.active_at(now)
            || now < claim.heartbeat_at
            || now < record.last_transfer
            || claim.started_at.is_some_and(|started| now < started)
        {
            return Err(ClusterError::Fenced);
        }
        Ok(record)
    }

    fn epoch(&self, id: &PoolId, slot: u32) -> u64 {
        self.epochs
            .get(&id.cluster_id)
            .and_then(|pools| pools.get(&id.pool_id))
            .and_then(|slots| slots.get(&slot))
            .copied()
            .unwrap_or(1)
    }

    fn held<'a>(&'a self, id: &'a PoolId) -> impl Iterator<Item = &'a ClusterSlotGrant> {
        self.active
            .values()
            .map(|r| &r.grant)
            .filter(move |g| g.pool == *id)
    }

    // Rehydrate one isolated tracker under the row lock. Only materialize
    // occupied slots and the candidate, even for a very large declared pool.
    fn tracker(
        &self,
        id: &PoolId,
        slot: u32,
        now: DateTime<Utc>,
    ) -> Result<ComputeTracker, ClusterError> {
        let mut allowed = BTreeMap::from([(slot.to_string(), HostRole::Primary)]);
        let claims = self
            .held(id)
            .map(|g| {
                allowed.insert(g.slot.to_string(), HostRole::Primary);
                g.claim.clone()
            })
            .collect();
        let persisted = PersistedState {
            schema_version: SCHEMA_VERSION,
            next_generation: self.next_generation,
            claims,
            host_watermarks: BTreeMap::new(),
        };
        Ok(ComputeTracker::from_persisted(
            allowed,
            self.next_generation.to_string(),
            persisted,
            now,
        )?)
    }

    fn placement(
        &self,
        pools: &Pools<'_>,
        owner: &str,
        request: &ClusterRequest,
        existing: Option<&ClusterSlotGrant>,
        now: DateTime<Utc>,
    ) -> Result<(u32, u64, ComputeClaim), ClusterError> {
        let id = &request.pool;
        let pool = pools.pool(id)?;
        if request.trust != pool.trust || request.system != pool.system {
            return Err(ClusterError::Forbidden);
        }
        let held: BTreeSet<_> = self
            .held(id)
            .filter(|g| existing.is_none_or(|own| g.claim.id != own.claim.id))
            .map(|g| g.slot)
            .collect();
        let available =
            pools.availability(id, self, u32::try_from(held.len()).unwrap_or(u32::MAX), now)?;
        match available.readiness {
            PoolReadiness::ReadySlots(_) => {}
            PoolReadiness::ScaleFromZeroCapable => {
                return Err(ClusterError::Unavailable(BlockReason::Unschedulable));
            }
            PoolReadiness::Blocked(reason) => return Err(ClusterError::Unavailable(reason)),
        }
        if !request.required_features.is_subset(&available.features) {
            return Err(ClusterError::Unavailable(BlockReason::MissingFeature));
        }
        let slot = if let Some(grant) = existing {
            if grant.slot > pool.slots || held.contains(&grant.slot) {
                return Err(ClusterError::Fenced);
            }
            grant.slot
        } else {
            (1..=pool.slots)
                .find(|slot| !held.contains(slot))
                .ok_or(ClusterError::Unavailable(BlockReason::Busy))?
        };
        let epoch = self.epoch(id, slot);
        let cap = u64::from(pool.memory_mib) << 20;
        let headroom = cap.saturating_sub(pools.observations[id].reserved_overhead_bytes);
        let required = request.evaluator.map_or(request.required_bytes, |eval| {
            request.required_bytes.max(eval.ceiling_bytes)
        });
        if headroom < required
            || request
                .evaluator
                .is_some_and(|eval| cap < eval.minimum_slot_bytes)
        {
            return Err(ClusterError::Unavailable(BlockReason::InsufficientMemory));
        }
        let mut tracker = self.tracker(id, slot, now)?;
        let host = slot.to_string();
        tracker.record_sample(slot_sample(&host, epoch, cap, headroom, now), now)?;
        let claim = if let Some(grant) = existing {
            grant.claim.clone()
        } else {
            let placement = PlacementRequest {
                idempotency_key: format!("{}:{owner}{}", owner.len(), request.request_id),
                holder: owner.into(),
                project: Some(request.repo_id.clone()),
                kind: request.lane.kind(),
                prefer: vec![host.clone()],
                required_bytes: required,
                exclusive: Some(true),
                ttl_secs: LEASE_SECS,
                ..PlacementRequest::default()
            };
            let id = format!("cluster-{}", self.next_generation);
            let ClaimOutcome::Granted(claim) = tracker.try_claim(placement, id, owner, now)? else {
                return Err(ClusterError::Unavailable(BlockReason::Busy));
            };
            claim
        };
        if let Some(eval) = request.evaluator {
            evaluation::qualify_claim(
                &tracker.snapshot(now),
                &claim,
                &host,
                now,
                required,
                0,
                eval.ceiling_bytes,
            )
            .map_err(ClusterError::Evaluation)?;
        }
        Ok((slot, epoch, claim))
    }
}

// A projection valid only for this admission decision. No synthetic empty
// inventory may release an expired claim; only the quiescence API can do so.
fn slot_sample(
    host: &str,
    epoch: u64,
    cap: u64,
    headroom: u64,
    now: DateTime<Utc>,
) -> HostTelemetrySample {
    HostTelemetrySample {
        schema_version: SCHEMA_VERSION,
        host: host.into(),
        role: HostRole::Primary,
        boot_id: epoch.to_string(),
        sequence: 1,
        observed_at: now,
        ttl_secs: 1,
        attached: None,
        ac_power: None,
        mem_total_bytes: Some(cap),
        mem_available_bytes: None,
        reserve_bytes: Some(cap - headroom),
        committed_bytes: None,
        usable_headroom_bytes: Some(headroom),
        usable_budget_bytes: Some(cap),
        contract_memory_max_bytes: None,
        amc_source: None,
        amc_admissible: None,
        memory_full_avg10: None,
        max_memory_full_psi: None,
        local_slots: Some(1),
        occupied_slots: Some(0),
        fence_generation: Some(epoch),
        active_workloads: Vec::new(),
        workload_inventory_complete: false,
        projects: BTreeMap::new(),
        probed_by: None,
    }
}

/// One issuer. Restarting with the same store restores claims, not telemetry.
pub struct ClusterAdmission<'a, S> {
    pools: Pools<'a>,
    store: &'a mut S,
}

impl<'a, S: ClusterStateStore> ClusterAdmission<'a, S> {
    pub fn new(
        supply: &'a Supply,
        store: &'a mut S,
        freshness: TimeDelta,
    ) -> Result<Self, ValidationReport> {
        let mut report = ValidationReport::default();
        supply.validate_clusters(&mut report);
        if freshness <= TimeDelta::zero() || freshness > MAX_OBSERVATION_AGE {
            report.error(
                "compute.invalid_observation_freshness",
                None,
                Some(freshness.to_string()),
                "cluster observation freshness must be positive and at most 300 seconds",
            );
        }
        if !report.is_ok() {
            return Err(report);
        }
        Ok(Self {
            pools: Pools {
                supply,
                freshness,
                observations: BTreeMap::new(),
            },
            store,
        })
    }

    fn transact<T>(
        &mut self,
        now: DateTime<Utc>,
        update: impl FnOnce(&mut ClusterSnapshot, &Pools<'_>, DateTime<Utc>) -> Result<T, ClusterError>,
    ) -> Result<T, ClusterError> {
        self.store
            .transaction(|state, locked_at| {
                let now = now.max(locked_at);
                state.advance(&self.pools, now);
                update(state, &self.pools, now)
            })
            .map_err(|error| ClusterError::Storage(error.to_string()))?
    }

    /// Replace the complete observation, never unioning previous capabilities.
    pub fn observe(
        &mut self,
        id: PoolId,
        observation: PoolObservation,
    ) -> Result<(), ClusterError> {
        self.pools.pool(&id)?;
        self.store
            .transaction(|state, _| {
                if let Some(old) = state.watermark(&id) {
                    if !observation.supersedes(old) {
                        return Err(ClusterError::Compute(ComputeError::StaleSequence));
                    }
                    if *old == observation {
                        return Ok(());
                    }
                }
                state
                    .watermarks
                    .entry(id.cluster_id.clone())
                    .or_default()
                    .insert(id.pool_id.clone(), observation.clone());
                Ok(())
            })
            .map_err(|error| ClusterError::Storage(error.to_string()))??;
        self.pools.observations.insert(id, observation);
        Ok(())
    }

    pub fn availability(
        &mut self,
        id: &PoolId,
        now: DateTime<Utc>,
    ) -> Result<PoolAvailability, ClusterError> {
        self.transact(now, |state, pools, now| {
            let held = u32::try_from(state.held(id).count()).unwrap_or(u32::MAX);
            pools.availability(id, state, held, now)
        })
    }

    /// Run from the issuer's timer even when requests are idle. Return all
    /// quarantined and unresolved starts for the gateway's reconciliation loop.
    pub fn reconcile(&mut self, now: DateTime<Utc>) -> Result<Vec<ClusterSlotGrant>, ClusterError> {
        self.transact(now, |state, _, _| {
            Ok(state
                .active
                .values()
                .filter(|r| {
                    r.revoked_at.is_some() || matches!(r.grant.state, RequestState::Reconciling(_))
                })
                .map(|r| r.grant.clone())
                .collect())
        })
    }

    pub fn status(
        &mut self,
        owner: &str,
        request_id: &str,
        now: DateTime<Utc>,
    ) -> Result<ClusterSlotGrant, ClusterError> {
        self.transact(now, |state, _, _| {
            state
                .lookup(owner, request_id)
                .map(|r| r.grant.clone())
                .ok_or(ClusterError::UnknownClaim)
        })
    }

    pub fn reserve(
        &mut self,
        owner: &str,
        request: ClusterRequest,
        now: DateTime<Utc>,
    ) -> Result<Reservation, ClusterError> {
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &request).map_err(|_| ClusterError::InvalidRequest)?;
        let digest: [u8; 32] = hash.finalize().into();
        self.transact(now, |state, pools, now| {
            if let Some(record) = state.lookup(owner, &request.request_id) {
                if record.request_digest != digest {
                    return Err(ClusterError::Conflict);
                }
                if record.revoked_at.is_some() {
                    return Err(ClusterError::Fenced);
                }
                state.live(owner, record.grant.fence(), now)?;
                return Ok(Reservation::Replay(record.grant.clone()));
            }
            if [owner, &request.request_id, &request.repo_id, &request.mode]
                .iter()
                .any(|s| s.trim().is_empty())
                || request.required_bytes == 0
                || request
                    .evaluator
                    .is_some_and(|e| e.ceiling_bytes == 0 || request.lane != ClusterLane::NixJob)
            {
                return Err(ClusterError::InvalidRequest);
            }
            let (slot, slot_epoch, claim) = state.placement(pools, owner, &request, None, now)?;
            // try_claim already checked the increment for overflow.
            state.next_generation = claim.generation + 1;
            let grant = ClusterSlotGrant {
                request_id: request.request_id.clone(),
                pool: request.pool.clone(),
                slot,
                slot_epoch,
                lane: request.lane,
                trust: request.trust,
                claim,
                state: RequestState::Reserved,
                execution: None,
            };
            state.active.insert(
                grant.claim.id.clone(),
                Record {
                    grant: grant.clone(),
                    request_digest: digest,
                    namespace: pools.pool(&request.pool)?.namespace.clone(),
                    request,
                    last_transfer: now,
                    last_worker_heartbeat: None,
                    revoked_at: None,
                },
            );
            Ok(Reservation::Granted(grant))
        })
    }

    /// Call only for verified transfer progress. A heartbeat is not progress.
    pub fn source_progress(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        complete: bool,
        now: DateTime<Utc>,
    ) -> Result<(), ClusterError> {
        self.transact(now, |state, _, now| {
            let record = state.live(owner, fence, now)?;
            if record.grant.state != RequestState::Reserved {
                return Err(ClusterError::Conflict);
            }
            let record = state.active.get_mut(fence.claim_id).unwrap();
            record.last_transfer = now;
            if complete {
                record.grant.state = RequestState::Staged;
            }
            Ok(())
        })
    }

    /// Bind once before issuing the Job create. A lost acknowledgement must be
    /// reconciled by job name, not by launching another execution.
    pub fn bind_start(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        binding: StartBinding,
        now: DateTime<Utc>,
    ) -> Result<StartOutcome, ClusterError> {
        self.transact(now, |state, pools, now| {
            let record = state.live(owner, fence, now)?;
            if let Some(execution) = &record.grant.execution {
                if execution.binding != binding {
                    return Err(ClusterError::Conflict);
                }
                return Ok(StartOutcome::Replay(execution.clone()));
            }
            if record.grant.state != RequestState::Staged {
                return Err(ClusterError::Conflict);
            }
            if binding.manifest_digest.trim().is_empty()
                || binding.operation_digest.trim().is_empty()
            {
                return Err(ClusterError::InvalidRequest);
            }
            state.placement(pools, owner, &record.request, Some(&record.grant), now)?;
            let execution = Execution {
                binding,
                job_name: format!("fleetix-{}", fence.generation),
                pod_uid: None,
            };
            let grant = &mut state.active.get_mut(fence.claim_id).unwrap().grant;
            grant.execution = Some(execution.clone());
            grant.state = RequestState::Reconciling(ReconcileReason::StartPending);
            Ok(StartOutcome::Bound(execution))
        })
    }

    /// Trusted scheduler evidence, not a worker-supplied label. Record the
    /// observed UID even if a concurrent cancellation or expiry won the race.
    pub fn confirm_running(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        pod_uid: &str,
        now: DateTime<Utc>,
    ) -> Result<(), ClusterError> {
        self.transact(now, |state, pools, now| {
            let grant = &state.checked(owner, fence)?.grant;
            if pod_uid.trim().is_empty()
                || grant.execution.is_none()
                || grant.pod_uid().is_some_and(|uid| uid != pod_uid)
            {
                return Err(ClusterError::Conflict);
            }
            let record = state.active.get_mut(fence.claim_id).unwrap();
            let execution = record.grant.execution.as_mut().unwrap();
            execution.pod_uid.get_or_insert_with(|| pod_uid.into());
            let record = state.live(owner, fence, now)?;
            if record.grant.state == RequestState::Running {
                return Ok(());
            }
            let (_, _, mut claim) =
                state.placement(pools, owner, &record.request, Some(&record.grant), now)?;
            claim.stage = ClaimStage::Running;
            claim.started_at = Some(now);
            claim.unit = Some(pod_uid.into());
            let grant = &mut state.active.get_mut(fence.claim_id).unwrap().grant;
            grant.claim = claim;
            grant.state = RequestState::Running;
            Ok(())
        })
    }

    /// Renew every 15 seconds. Only the broker renews staging work (`None`);
    /// for running work the supervisor supplies a fresh pod heartbeat.
    pub fn heartbeat(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        worker: Option<(&str, DateTime<Utc>)>,
        now: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, ClusterError> {
        self.transact(now, |state, _, now| {
            let record = state.live(owner, fence, now)?;
            let grant = &record.grant;
            let worker_at = match (grant.state, worker) {
                (RequestState::Running, Some((uid, at)))
                    if grant.pod_uid() == Some(uid)
                        && record.last_worker_heartbeat.is_none_or(|prev| at > prev)
                        && grant.claim.started_at.is_some_and(|start| at >= start)
                        && at <= now
                        && now - at < TimeDelta::seconds(HEARTBEAT_SECS.cast_signed()) =>
                {
                    Some(at)
                }
                (
                    RequestState::Reserved
                    | RequestState::Staged
                    | RequestState::Reconciling(ReconcileReason::StartPending),
                    None,
                ) => None,
                _ => return Err(ClusterError::Fenced),
            };
            let mut tracker = state.tracker(&grant.pool, grant.slot, now)?;
            let claim = tracker.heartbeat(
                fence.claim_id,
                HeartbeatRequest {
                    holder: owner.into(),
                    ttl_secs: Some(LEASE_SECS),
                    stage: None,
                    unit: None,
                },
                owner,
                now,
            )?;
            let expires_at = claim.expires_at;
            let record = state.active.get_mut(fence.claim_id).unwrap();
            record.grant.claim = claim;
            if let Some(at) = worker_at {
                record.last_worker_heartbeat = Some(at);
            }
            Ok(expires_at)
        })
    }

    /// Check at each result or cache-write commit, never cache a positive answer.
    pub fn authorize_write(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        pod_uid: &str,
        now: DateTime<Utc>,
    ) -> Result<(), ClusterError> {
        self.transact(now, |state, _, now| {
            state.live(owner, fence, now)?.writer(pod_uid)
        })
    }

    /// A terminal result closes write authority, not the RWO fence.
    pub fn finish(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        pod_uid: &str,
        succeeded: bool,
        now: DateTime<Utc>,
    ) -> Result<(), ClusterError> {
        self.transact(now, |state, _, now| {
            state.live(owner, fence, now)?.writer(pod_uid)?;
            let result = if succeeded {
                RequestState::Succeeded
            } else {
                RequestState::Failed
            };
            state
                .active
                .get_mut(fence.claim_id)
                .unwrap()
                .revoke(result, now);
            Ok(())
        })
    }

    pub fn cancel(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        now: DateTime<Utc>,
    ) -> Result<(), ClusterError> {
        self.transact(now, |state, _, now| {
            let record = state.checked(owner, fence)?;
            if record.revoked_at.is_none() {
                state.active.get_mut(fence.claim_id).unwrap().revoke(
                    RequestState::Reconciling(ReconcileReason::CancelRequested),
                    now,
                );
            }
            Ok(())
        })
    }

    /// Trusted controller only. Verify the pod/process is gone AND the writable
    /// volume is quiescent. `None` attests no pod was ever created and no create
    /// can still succeed, not merely that the pod was absent from a listing.
    pub fn confirm_pod_and_volume_quiescent(
        &mut self,
        owner: &str,
        fence: Fence<'_>,
        pod_uid: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<u64, ClusterError> {
        self.transact(now, |state, _, _| {
            let record = state.checked(owner, fence)?;
            if record.revoked_at.is_none() || record.grant.pod_uid() != pod_uid {
                return Err(ClusterError::Fenced);
            }
            let epoch = fence
                .slot_epoch
                .checked_add(1)
                .ok_or(ClusterError::Fenced)?;
            let mut record = state.active.remove(fence.claim_id).unwrap();
            let grant = &mut record.grant;
            if matches!(grant.state, RequestState::Reconciling(_)) {
                grant.state = RequestState::Cancelled;
            }
            state
                .epochs
                .entry(grant.pool.cluster_id.clone())
                .or_default()
                .entry(grant.pool.pool_id.clone())
                .or_default()
                .insert(grant.slot, epoch);
            state
                .retired
                .entry(owner.into())
                .or_default()
                .insert(grant.request_id.clone(), record);
            Ok(epoch)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClusterFeature::{GpuAmd, GpuNvidia, Kvm, UsernsNixSandbox};
    use serde_json::json;

    const GIB: u64 = 1 << 30;
    const OWNER: &str = "owner";

    fn time(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    // Each operation must survive a round trip through a single JSON row.
    #[derive(Default)]
    struct Row {
        bytes: Option<Vec<u8>>,
        fail_commit: bool,
        locked_at: DateTime<Utc>,
    }

    impl ClusterStateStore for Row {
        type Error = &'static str;

        fn transaction<T>(
            &mut self,
            update: impl FnOnce(&mut ClusterSnapshot, DateTime<Utc>) -> T,
        ) -> Result<T, Self::Error> {
            let mut snapshot = self
                .bytes
                .as_deref()
                .map(|bytes| serde_json::from_slice(bytes).unwrap())
                .unwrap_or_default();
            let result = update(&mut snapshot, self.locked_at);
            if self.fail_commit {
                return Err("commit failed");
            }
            self.bytes = Some(serde_json::to_vec(&snapshot).unwrap());
            Ok(result)
        }
    }

    fn supply(slots: u32, gib: u32) -> Supply {
        serde_json::from_value(json!({"clusters": {"east": {
            "gateway": "https://gateway.test", "oidcAudience": "build", "region": "east",
            "pools": {"build": {
                "system": "x86_64-linux", "namespace": "dev", "trust": "dev",
                "features": ["kvm", "gpu-amd", "userns-nix-sandbox"],
                "deviceResources": {"kvm":"devices.kubevirt.io/kvm","gpu-amd":"amd.com/gpu"},
                "gpuMemoryMiB": 16384, "slots": slots, "cpuMillis": 4000,
                "memoryMiB": gib * 1024, "storageClass": "rwo", "storageGiB": 128
            }}
        }}}))
        .unwrap()
    }

    fn pool() -> PoolId {
        PoolId {
            cluster_id: "east".into(),
            pool_id: "build".into(),
        }
    }

    fn observation(at: i64) -> PoolObservation {
        PoolObservation {
            tested_at: time(at),
            observed_at: time(at),
            baseline_tested: true,
            admission_tested: BTreeSet::from([Kvm, GpuAmd, GpuNvidia]),
            currently_usable: BTreeSet::from([Kvm, UsernsNixSandbox, GpuNvidia]),
            capacity: PoolReadiness::ReadySlots(2),
            reserved_overhead_bytes: 4 * GIB,
        }
    }

    fn request(id: &str) -> ClusterRequest {
        ClusterRequest {
            request_id: id.into(),
            repo_id: "example".into(),
            mode: "remote".into(),
            pool: pool(),
            system: "x86_64-linux".into(),
            trust: ClusterTrust::Dev,
            lane: ClusterLane::Cargo,
            required_bytes: GIB,
            required_features: BTreeSet::new(),
            evaluator: None,
        }
    }

    fn binding() -> StartBinding {
        StartBinding {
            manifest_digest: "manifest".into(),
            operation_digest: "check".into(),
        }
    }

    type Issuer<'a> = ClusterAdmission<'a, Row>;
    fn issuer<'a>(supply: &'a Supply, row: &'a mut Row) -> Issuer<'a> {
        let mut writer = ClusterAdmission::new(supply, row, TimeDelta::seconds(30)).unwrap();
        writer.observe(pool(), observation(0)).unwrap();
        writer
    }

    fn granted(result: Result<Reservation, ClusterError>) -> ClusterSlotGrant {
        let Reservation::Granted(grant) = result.unwrap() else {
            panic!("unexpected replay")
        };
        grant
    }

    fn running(writer: &mut Issuer<'_>) -> ClusterSlotGrant {
        let grant = granted(writer.reserve(OWNER, request("job"), time(0)));
        let f = grant.fence();
        writer.source_progress(OWNER, f, true, time(1)).unwrap();
        writer.bind_start(OWNER, f, binding(), time(2)).unwrap();
        writer.confirm_running(OWNER, f, "uid", time(3)).unwrap();
        writer.status(OWNER, "job", time(3)).unwrap()
    }

    #[test]
    fn changed_trust_fences_the_old_worker_until_namespace_quiescence() {
        for rename in [false, true] {
            let mut supply = supply(2, 32);
            let mut row = Row::default();
            let old = running(&mut issuer(&supply, &mut row));
            let pools = &mut supply.clusters["east"].pools;
            let mut config = pools.shift_remove("build").unwrap();
            config.trust = ClusterTrust::CiTrusted;
            let mut next = request("trusted");
            next.trust = config.trust;
            if rename {
                next.pool.pool_id = "another".into();
            }
            pools.insert(next.pool.pool_id.clone(), config);
            let mut writer = ClusterAdmission::new(&supply, &mut row, MAX_OBSERVATION_AGE).unwrap();
            writer.observe(next.pool.clone(), observation(4)).unwrap();
            assert_eq!(
                writer.heartbeat(OWNER, old.fence(), Some(("uid", time(4))), time(4)),
                Err(ClusterError::Fenced)
            );
            assert_eq!(
                writer.authorize_write(OWNER, old.fence(), "uid", time(4)),
                Err(ClusterError::Fenced)
            );
            assert_eq!(
                writer.reserve(OWNER, next.clone(), time(4)),
                Err(ClusterError::Unavailable(BlockReason::Draining))
            );
            writer
                .confirm_pod_and_volume_quiescent(OWNER, old.fence(), Some("uid"), time(5))
                .unwrap();
            assert_eq!(
                granted(writer.reserve(OWNER, next, time(5))).trust,
                ClusterTrust::CiTrusted
            );
        }
    }

    #[test]
    fn later_delivery_cannot_restore_a_withdrawn_test_or_drained_capacity() {
        let supply = supply(2, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let mut failed = observation(10);
        failed.admission_tested.remove(&Kvm);
        writer.observe(pool(), failed.clone()).unwrap();
        for tested in [9, 10] {
            let older = PoolObservation {
                tested_at: time(tested),
                ..observation(11)
            };
            assert_eq!(
                writer.observe(pool(), older),
                Err(ClusterError::Compute(ComputeError::StaleSequence))
            );
        }
        let mut needs_kvm = request("vm");
        needs_kvm.required_features.insert(Kvm);
        assert_eq!(
            writer.reserve(OWNER, needs_kvm, time(11)),
            Err(ClusterError::Unavailable(BlockReason::MissingFeature))
        );
        failed.observed_at = time(12);
        failed.capacity = PoolReadiness::Blocked(BlockReason::Draining);
        writer.observe(pool(), failed).unwrap();
        let mut restarted = ClusterAdmission::new(&supply, &mut row, MAX_OBSERVATION_AGE).unwrap();
        for observed in [11, 12] {
            assert_eq!(
                restarted.observe(pool(), observation(observed)),
                Err(ClusterError::Compute(ComputeError::StaleSequence))
            );
        }
        assert_eq!(
            restarted.reserve(OWNER, request("job"), time(13)),
            Err(ClusterError::Unavailable(BlockReason::Stale))
        );
        restarted.observe(pool(), observation(13)).unwrap();
        granted(restarted.reserve(OWNER, request("job"), time(13)));
    }

    #[test]
    fn expiry_during_transaction_wait_precedes_renewal() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let grant = granted(writer.reserve(OWNER, request("job"), time(0)));
        writer.store.locked_at = time(61);
        assert_eq!(
            writer.heartbeat(OWNER, grant.fence(), None, time(59)),
            Err(ClusterError::Fenced)
        );
        assert_eq!(
            writer.reconcile(time(61)).unwrap()[0].state,
            RequestState::Reconciling(ReconcileReason::LeaseExpired)
        );
    }

    #[test]
    fn cluster_freshness_cannot_exceed_tracker_ceiling() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        for invalid in [
            TimeDelta::seconds(-1),
            TimeDelta::zero(),
            TimeDelta::seconds(301),
            TimeDelta::days(2),
        ] {
            assert!(ClusterAdmission::new(&supply, &mut row, invalid).is_err());
        }
        let mut writer = ClusterAdmission::new(&supply, &mut row, TimeDelta::seconds(300)).unwrap();
        writer.observe(pool(), observation(0)).unwrap();
        assert_eq!(
            writer.availability(&pool(), time(299)).unwrap().readiness,
            PoolReadiness::ReadySlots(1)
        );
        assert_eq!(
            writer.availability(&pool(), time(300)).unwrap().readiness,
            PoolReadiness::Blocked(BlockReason::Stale)
        );
    }

    #[test]
    fn replay_cannot_return_a_grant_from_a_future_heartbeat() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let grant = granted(writer.reserve(OWNER, request("job"), time(0)));
        writer
            .heartbeat(OWNER, grant.fence(), None, time(15))
            .unwrap();
        assert_eq!(
            writer.reserve(OWNER, request("job"), time(14)),
            Err(ClusterError::Fenced)
        );
        assert!(matches!(
            writer.reserve(OWNER, request("job"), time(15)),
            Ok(Reservation::Replay(_))
        ));
    }

    #[test]
    fn intersects_proofs_and_expires_either_observation() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let view = writer.availability(&pool(), time(29)).unwrap();
        assert_eq!(view.features, BTreeSet::from([Kvm]));
        assert_eq!(view.readiness, PoolReadiness::ReadySlots(1));
        for feature in [GpuAmd, UsernsNixSandbox, GpuNvidia] {
            let mut req = request("job");
            req.required_features.insert(feature);
            assert_eq!(
                writer.reserve(OWNER, req, time(29)),
                Err(ClusterError::Unavailable(BlockReason::MissingFeature))
            );
        }
        for (tested, observed) in [(30, 0), (0, 30), (31, 31)] {
            let mut row = Row::default();
            let mut writer = issuer(&supply, &mut row);
            writer
                .observe(
                    pool(),
                    PoolObservation {
                        tested_at: time(tested),
                        ..observation(observed)
                    },
                )
                .unwrap();
            let view = writer.availability(&pool(), time(30)).unwrap();
            assert!(view.features.is_empty());
            assert_eq!(view.readiness, PoolReadiness::Blocked(BlockReason::Stale));
            assert_eq!(
                writer.reserve(OWNER, request("job"), time(30)),
                Err(ClusterError::Unavailable(BlockReason::Stale))
            );
        }
    }

    #[test]
    fn installed_zero_nodes_are_not_a_device_or_a_grant() {
        let supply = supply(1, 32);
        for capacity in [
            PoolReadiness::ScaleFromZeroCapable,
            PoolReadiness::Blocked(BlockReason::Draining),
            PoolReadiness::Blocked(BlockReason::OverQuota),
            PoolReadiness::Blocked(BlockReason::Unschedulable),
        ] {
            let mut row = Row::default();
            let mut writer =
                ClusterAdmission::new(&supply, &mut row, TimeDelta::seconds(30)).unwrap();
            writer
                .observe(
                    pool(),
                    PoolObservation {
                        capacity,
                        ..observation(0)
                    },
                )
                .unwrap();
            let view = writer.availability(&pool(), time(0)).unwrap();
            assert_eq!(view.readiness, capacity);
            assert!(view.features.is_empty());
            assert!(matches!(
                writer.reserve(OWNER, request("job"), time(0)),
                Err(ClusterError::Unavailable(_))
            ));
        }
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        writer
            .observe(
                pool(),
                PoolObservation {
                    baseline_tested: false,
                    ..observation(1)
                },
            )
            .unwrap();
        assert_eq!(
            writer.availability(&pool(), time(1)).unwrap().readiness,
            PoolReadiness::Blocked(BlockReason::Untested)
        );
        writer
            .observe(
                pool(),
                PoolObservation {
                    reserved_overhead_bytes: 32 * GIB,
                    ..observation(2)
                },
            )
            .unwrap();
        assert_eq!(
            writer.availability(&pool(), time(2)).unwrap().readiness,
            PoolReadiness::Blocked(BlockReason::InsufficientMemory)
        );
    }

    #[test]
    fn evaluator_requalifies_exclusive_headroom_at_launch() {
        let mut req = request("eval");
        req.lane = ClusterLane::NixJob;
        req.evaluator = Some(Evaluator {
            minimum_slot_bytes: 32 * GIB,
            ceiling_bytes: 24 * GIB,
        });
        for gib in [16, 30] {
            let small = supply(1, gib);
            let mut row = Row::default();
            assert_eq!(
                issuer(&small, &mut row).reserve(OWNER, req.clone(), time(0)),
                Err(ClusterError::Unavailable(BlockReason::InsufficientMemory))
            );
        }
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let grant = granted(writer.reserve(OWNER, req, time(0)));
        assert!(grant.claim.exclusive);
        assert_eq!(grant.claim.reserved_bytes, 24 * GIB);
        assert_eq!(grant.claim.kind, ClaimKind::NixOffload);
        assert_eq!(grant.lane, ClusterLane::NixJob);
        let f = grant.fence();
        writer.source_progress(OWNER, f, true, time(1)).unwrap();
        // The raw 25 GiB fits, but the evaluator's 90% cap no longer does.
        writer
            .observe(
                pool(),
                PoolObservation {
                    reserved_overhead_bytes: 7 * GIB,
                    ..observation(2)
                },
            )
            .unwrap();
        assert!(matches!(
            writer.bind_start(OWNER, f, binding(), time(2)),
            Err(ClusterError::Evaluation(
                evaluation::EvaluationCandidateError::InsufficientHeadroom { .. }
            ))
        ));
        writer.observe(pool(), observation(3)).unwrap();
        assert!(matches!(
            writer.bind_start(OWNER, f, binding(), time(3)),
            Ok(StartOutcome::Bound(_))
        ));
    }

    #[test]
    fn owner_keys_span_pools_but_slot_numbers_do_not() {
        let mut supply = supply(2, 32);
        supply
            .clusters
            .insert("west".into(), supply.clusters["east"].clone());
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let first = granted(writer.reserve(OWNER, request("id"), time(0)));
        assert_eq!(first.claim.kind, ClaimKind::Generic);
        assert_eq!(first.claim.expires_at, time(60));
        assert_eq!(
            writer.reserve(OWNER, request("id"), time(1)),
            Ok(Reservation::Replay(first.clone()))
        );
        let second = granted(writer.reserve("other", request("id"), time(1)));
        assert_eq!((first.slot, second.slot), (1, 2));
        assert_eq!(
            writer.reserve(OWNER, request("extra"), time(1)),
            Err(ClusterError::Unavailable(BlockReason::Busy))
        );
        let mut west = request("id");
        west.pool.cluster_id = "west".into();
        west.lane = ClusterLane::NixBuilder;
        writer.observe(west.pool.clone(), observation(1)).unwrap();
        assert_eq!(
            writer.reserve(OWNER, west.clone(), time(1)),
            Err(ClusterError::Conflict)
        );
        west.request_id = "new".into();
        let third = granted(writer.reserve(OWNER, west, time(1)));
        assert_eq!(third.slot, 1);
        assert_eq!(third.claim.kind, ClaimKind::NixOffload);
        assert_eq!(third.trust, ClusterTrust::Dev);
        assert!(third.claim.generation > second.claim.generation);
    }

    #[test]
    fn bind_once_across_restart_and_fence_stale_attempts() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let grant = granted(writer.reserve(OWNER, request("job"), time(0)));
        let f = grant.fence();
        assert_eq!(
            writer.bind_start(OWNER, f, binding(), time(0)),
            Err(ClusterError::Conflict)
        );
        writer.source_progress(OWNER, f, true, time(1)).unwrap();
        assert_eq!(
            writer.bind_start("other", f, binding(), time(1)),
            Err(ClusterError::Forbidden)
        );
        for invalid in [
            Fence {
                generation: f.generation + 1,
                ..f
            },
            Fence {
                slot_epoch: f.slot_epoch + 1,
                ..f
            },
        ] {
            assert_eq!(
                writer.bind_start(OWNER, invalid, binding(), time(1)),
                Err(ClusterError::Fenced)
            );
        }
        writer.store.fail_commit = true;
        assert!(matches!(
            writer.bind_start(OWNER, f, binding(), time(2)),
            Err(ClusterError::Storage(_))
        ));
        writer.store.fail_commit = false;
        let StartOutcome::Bound(execution) =
            writer.bind_start(OWNER, f, binding(), time(3)).unwrap()
        else {
            panic!()
        };
        let mut writer = ClusterAdmission::new(&supply, &mut row, TimeDelta::seconds(30)).unwrap();
        assert_eq!(
            writer.reconcile(time(4)).unwrap()[0].state,
            RequestState::Reconciling(ReconcileReason::StartPending)
        );
        assert_eq!(
            writer.bind_start(OWNER, f, binding(), time(4)),
            Ok(StartOutcome::Replay(execution))
        );
        for different in [
            StartBinding {
                operation_digest: "other".into(),
                ..binding()
            },
            StartBinding {
                manifest_digest: "other".into(),
                ..binding()
            },
        ] {
            assert_eq!(
                writer.bind_start(OWNER, f, different, time(4)),
                Err(ClusterError::Conflict)
            );
        }
        assert_eq!(
            writer.confirm_running(OWNER, f, "uid", time(4)),
            Err(ClusterError::Unavailable(BlockReason::Stale))
        );
        assert_eq!(
            writer.authorize_write(OWNER, f, "uid", time(4)),
            Err(ClusterError::Fenced)
        );
        writer.observe(pool(), observation(5)).unwrap();
        assert_eq!(
            writer.confirm_running(OWNER, f, "replacement", time(5)),
            Err(ClusterError::Conflict)
        );
        writer.confirm_running(OWNER, f, "uid", time(5)).unwrap();
        assert_eq!(
            writer
                .status(OWNER, "job", time(5))
                .unwrap()
                .claim
                .unit
                .as_deref(),
            Some("uid")
        );
        assert_eq!(
            writer.authorize_write("other", f, "uid", time(5)),
            Err(ClusterError::Forbidden)
        );
        assert_eq!(
            writer.finish(OWNER, f, "replacement", true, time(5)),
            Err(ClusterError::Fenced)
        );
    }

    #[test]
    fn cancelled_start_fences_a_late_pod_even_after_tombstone_ttl() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let grant = granted(writer.reserve(OWNER, request("job"), time(0)));
        let f = grant.fence();
        writer.source_progress(OWNER, f, true, time(1)).unwrap();
        writer.bind_start(OWNER, f, binding(), time(2)).unwrap();
        writer.cancel(OWNER, f, time(3)).unwrap();
        assert_eq!(
            writer.confirm_running(OWNER, f, "late", time(4)),
            Err(ClusterError::Fenced)
        );
        assert_eq!(
            writer.authorize_write(OWNER, f, "late", time(4)),
            Err(ClusterError::Fenced)
        );
        let mut writer = issuer(&supply, &mut row);
        writer.observe(pool(), observation(90_000)).unwrap();
        assert_eq!(
            writer.reserve(OWNER, request("new"), time(90_000)),
            Err(ClusterError::Unavailable(BlockReason::Busy))
        );
        assert_eq!(
            writer.confirm_pod_and_volume_quiescent(OWNER, f, None, time(90_000)),
            Err(ClusterError::Fenced)
        );
        writer.store.fail_commit = true;
        assert!(matches!(
            writer.confirm_pod_and_volume_quiescent(OWNER, f, Some("late"), time(90_000)),
            Err(ClusterError::Storage(_))
        ));
        writer.store.fail_commit = false;
        assert_eq!(
            writer.confirm_pod_and_volume_quiescent(OWNER, f, Some("late"), time(90_000)),
            Ok(2)
        );
    }

    #[test]
    fn expiry_quarantines_through_restart_and_rotates_only_after_proof() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let grant = running(&mut writer);
        let f = grant.fence();
        assert_eq!(grant.claim.host_boot_id, f.slot_epoch.to_string());
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(1))), time(4)),
            Err(ClusterError::Fenced)
        );
        assert_eq!(
            writer.heartbeat(OWNER, f, None, time(15)),
            Err(ClusterError::Fenced)
        );
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(15))), time(15)),
            Ok(time(75))
        );
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(15))), time(30)),
            Err(ClusterError::Fenced)
        );
        writer.authorize_write(OWNER, f, "uid", time(74)).unwrap();
        assert_eq!(
            writer.authorize_write(OWNER, f, "uid", time(75)),
            Err(ClusterError::Fenced)
        );
        assert_eq!(
            writer.finish(OWNER, f, "uid", true, time(75)),
            Err(ClusterError::Fenced)
        );
        assert_eq!(
            writer.bind_start(OWNER, f, binding(), time(75)),
            Err(ClusterError::Fenced)
        );
        let mut writer = issuer(&supply, &mut row);
        writer.observe(pool(), observation(76)).unwrap();
        let pending = writer.reconcile(time(76)).unwrap();
        assert_eq!(
            pending[0].state,
            RequestState::Reconciling(ReconcileReason::LeaseExpired)
        );
        assert_eq!(pending[0].claim.host_boot_id, grant.claim.host_boot_id);
        for (fence, uid) in [
            (f, None),
            (f, Some("wrong")),
            (Fence { slot_epoch: 2, ..f }, Some("uid")),
        ] {
            assert_eq!(
                writer.confirm_pod_and_volume_quiescent(OWNER, fence, uid, time(76)),
                Err(ClusterError::Fenced)
            );
        }
        assert_eq!(
            writer.reserve(OWNER, request("next"), time(76)),
            Err(ClusterError::Unavailable(BlockReason::Busy))
        );
        assert_eq!(
            writer.confirm_pod_and_volume_quiescent(OWNER, f, Some("uid"), time(77)),
            Ok(2)
        );
        assert_eq!(
            writer.status(OWNER, "job", time(77)).unwrap().state,
            RequestState::Cancelled
        );
        assert_eq!(
            writer.reserve(OWNER, request("job"), time(75 + 86399)),
            Err(ClusterError::Fenced)
        );
        writer.observe(pool(), observation(75 + 86400)).unwrap();
        let next = granted(writer.reserve(OWNER, request("job"), time(75 + 86400)));
        assert_eq!(next.slot, grant.slot);
        assert_eq!(next.claim.host_boot_id, "2");
        assert!(next.claim.generation > f.generation);
        assert!(
            writer
                .finish(OWNER, f, "uid", true, time(75 + 86400))
                .is_err()
        );
    }

    #[test]
    fn worker_heartbeat_tracks_worker_timestamp_independently_of_receipt_clock() {
        let supply = supply(1, 32);
        let mut row = Row::default();
        let mut writer = issuer(&supply, &mut row);
        let grant = granted(writer.reserve(OWNER, request("job"), time(0)));
        let f = grant.fence();
        writer.source_progress(OWNER, f, true, time(1)).unwrap();
        writer.bind_start(OWNER, f, binding(), time(2)).unwrap();
        writer.heartbeat(OWNER, f, None, time(3)).unwrap();
        writer.confirm_running(OWNER, f, "uid", time(3)).unwrap();
        // First running heartbeat at started_at succeeds even if a staging heartbeat ran at the same second.
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(3))), time(3)),
            Ok(time(63))
        );
        // A lagged heartbeat followed by a strictly newer worker heartbeat must not be fenced by receipt lag.
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(15))), time(20)),
            Ok(time(80))
        );
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(19))), time(21)),
            Ok(time(81))
        );
        // Replaying the same worker timestamp is still fenced.
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(19))), time(22)),
            Err(ClusterError::Fenced)
        );
        // Exact HEARTBEAT_SECS staleness is still fenced.
        assert_eq!(
            writer.heartbeat(OWNER, f, Some(("uid", time(20))), time(35)),
            Err(ClusterError::Fenced)
        );
    }

    #[test]
    fn terminal_results_and_cancellation_hold_the_volume() {
        let supply = supply(1, 32);
        for result in [
            RequestState::Succeeded,
            RequestState::Failed,
            RequestState::Cancelled,
        ] {
            let mut row = Row::default();
            let mut writer = issuer(&supply, &mut row);
            let grant = running(&mut writer);
            let f = grant.fence();
            assert_eq!(
                writer.cancel("other", f, time(3)),
                Err(ClusterError::Forbidden)
            );
            assert_eq!(
                writer.confirm_pod_and_volume_quiescent(OWNER, f, Some("uid"), time(3)),
                Err(ClusterError::Fenced)
            );
            if result == RequestState::Cancelled {
                writer.cancel(OWNER, f, time(4)).unwrap();
            } else {
                writer
                    .finish(OWNER, f, "uid", result == RequestState::Succeeded, time(4))
                    .unwrap();
            }
            assert_eq!(
                writer.authorize_write(OWNER, f, "uid", time(4)),
                Err(ClusterError::Fenced)
            );
            assert_eq!(
                writer.reserve(OWNER, request("new"), time(4)),
                Err(ClusterError::Unavailable(BlockReason::Busy))
            );
            writer
                .confirm_pod_and_volume_quiescent(OWNER, f, Some("uid"), time(5))
                .unwrap();
            assert_eq!(writer.status(OWNER, "job", time(5)).unwrap().state, result);
        }
    }

    #[test]
    fn staging_heartbeats_do_not_override_idle_or_absolute_deadlines() {
        let supply = supply(1, 32);
        for (deadline, reason) in [
            (120, ReconcileReason::TransferIdle),
            (600, ReconcileReason::StagingLimit),
        ] {
            let mut row = Row::default();
            let mut writer = issuer(&supply, &mut row);
            let grant = granted(writer.reserve(OWNER, request("job"), time(0)));
            let f = grant.fence();
            for at in (15..deadline).step_by(15) {
                assert_eq!(
                    writer.heartbeat(OWNER, f, None, time(at)),
                    Ok(time(at + 60))
                );
                if deadline == 600 {
                    writer.source_progress(OWNER, f, false, time(at)).unwrap();
                }
            }
            assert_eq!(
                writer.source_progress(OWNER, f, true, time(deadline)),
                Err(ClusterError::Fenced)
            );
            assert_eq!(
                writer.status(OWNER, "job", time(deadline)).unwrap().state,
                RequestState::Reconciling(reason)
            );
            assert_eq!(
                writer.confirm_pod_and_volume_quiescent(OWNER, f, None, time(deadline)),
                Ok(2)
            );
        }
    }
}
