//! Advisory evaluation checks; callers retain responsibility for admission and policy.

use std::fmt;

use chrono::{DateTime, Utc};

use super::{
    ClaimPhase, ClaimStage, ComputeAvailabilitySnapshot, ComputeClaim, HostAvailability,
    HostAvailabilityView, HostRole,
};

/// Why an evaluation candidate or claim cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvaluationCandidateError {
    NoRecommendation,
    LocalRecommendation,
    MissingHost,
    Stale,
    Expired,
    State(HostAvailability),
    Attachment,
    Power,
    MissingHeadroom,
    InsufficientHeadroom { available: u64, required: u64 },
    ClaimHost,
    ClaimInactive,
    ClaimMissing,
    SharedClaim,
    ObservedWorkload,
    BootMismatch,
    InvalidCapBounds,
}

impl fmt::Display for EvaluationCandidateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRecommendation => f.write_str("no recommended host"),
            Self::LocalRecommendation => f.write_str("recommended host is local"),
            Self::MissingHost => f.write_str("host is absent from snapshot"),
            Self::Stale => f.write_str("host telemetry is stale"),
            Self::Expired => f.write_str("host telemetry is expired or missing expiry"),
            Self::State(state) => write!(f, "host state is {state:?}"),
            Self::Attachment => f.write_str("host attachment is not confirmed"),
            Self::Power => f.write_str("host AC power is not confirmed"),
            Self::MissingHeadroom => f.write_str("host headroom is unknown"),
            Self::InsufficientHeadroom {
                available,
                required,
            } => {
                write!(
                    f,
                    "available memory {available} bytes is below {required} bytes"
                )
            }
            Self::ClaimHost => f.write_str("claim host does not match"),
            Self::ClaimInactive => f.write_str("claim is expired or inactive"),
            Self::ClaimMissing => f.write_str("claim is absent from snapshot"),
            Self::SharedClaim => f.write_str("evaluation requires an exclusive claim"),
            Self::ObservedWorkload => f.write_str("adjacent host has an observed workload"),
            Self::BootMismatch => f.write_str("claim boot does not match telemetry"),
            Self::InvalidCapBounds => f.write_str("minimum memory cap exceeds maximum"),
        }
    }
}

impl std::error::Error for EvaluationCandidateError {}

/// Check telemetry freshness and role-specific attachment and power.
pub fn check_health(
    view: &HostAvailabilityView,
    now: DateTime<Utc>,
) -> Result<(), EvaluationCandidateError> {
    if view.stale || view.observed_at.is_none_or(|observed| observed > now) {
        return Err(EvaluationCandidateError::Stale);
    }
    if view.expires_at.is_none_or(|expires| expires <= now) {
        return Err(EvaluationCandidateError::Expired);
    }
    let adjacent = view.role == HostRole::Adjacent;
    if view.attached == Some(false) || (adjacent && view.attached != Some(true)) {
        return Err(EvaluationCandidateError::Attachment);
    }
    if view.ac_power == Some(false) || (adjacent && view.ac_power != Some(true)) {
        return Err(EvaluationCandidateError::Power);
    }
    Ok(())
}

/// Inspect only the recommended remote host; this does not reserve capacity.
pub fn candidate<'a>(
    snapshot: &'a ComputeAvailabilitySnapshot,
    local_host: &str,
    now: DateTime<Utc>,
    min_bytes: u64,
) -> Result<(&'a str, u64), EvaluationCandidateError> {
    let host = snapshot
        .recommended_host
        .as_deref()
        .ok_or(EvaluationCandidateError::NoRecommendation)?;
    if host == local_host {
        return Err(EvaluationCandidateError::LocalRecommendation);
    }
    let view = snapshot
        .hosts
        .get(host)
        .ok_or(EvaluationCandidateError::MissingHost)?;
    if view.host != host {
        return Err(EvaluationCandidateError::MissingHost);
    }
    check_health(view, now)?;
    if view.state != HostAvailability::Free {
        return Err(EvaluationCandidateError::State(view.state));
    }
    let headroom = view
        .remaining_headroom_bytes
        .ok_or(EvaluationCandidateError::MissingHeadroom)?;
    if headroom < min_bytes {
        return Err(EvaluationCandidateError::InsufficientHeadroom {
            available: headroom,
            required: min_bytes,
        });
    }
    Ok((host, headroom))
}

/// Restore only this snapshot's pending claim debit, retaining all other debits.
/// This checks accounting only. Use [`qualify_claim`] before dispatch.
pub(super) fn post_claim_headroom_bytes(
    view: &HostAvailabilityView,
    claim: &ComputeClaim,
) -> Result<u64, EvaluationCandidateError> {
    if claim.host != view.host || !view.active_claims.contains(claim) {
        return Err(EvaluationCandidateError::ClaimMissing);
    }
    let own = if claim.phase == ClaimPhase::Active
        && claim.stage == ClaimStage::PendingStart
        && view.pending_start_reserved_bytes != u64::MAX
        && (view.remaining_headroom_bytes != Some(0) || view.usable_headroom_bytes.is_some())
    {
        claim.reserved_bytes.min(view.pending_start_reserved_bytes)
    } else {
        0
    };
    let other = view.pending_start_reserved_bytes.saturating_sub(own);
    let remaining = view
        .remaining_headroom_bytes
        .map(|bytes| bytes.saturating_add(own));
    // A zero remaining value can hide a deficit. Reapply both pre-debit
    // ceilings rather than crediting the full reservation against zero.
    let budget = match view.role {
        HostRole::Primary => view.usable_budget_bytes,
        HostRole::Adjacent => None,
    };
    let usable = view
        .usable_headroom_bytes
        .map(|bytes| bytes.saturating_sub(other));
    let headroom = remaining
        .into_iter()
        .chain(usable)
        .min()
        .ok_or(EvaluationCandidateError::MissingHeadroom)?;
    Ok(match budget {
        Some(bytes) => headroom.min(bytes.saturating_sub(other)),
        None => headroom,
    })
}

/// Compute 90% of headroom, clamped to caller bounds and available headroom.
pub fn memory_cap(headroom: u64, min: u64, max: u64) -> Result<u64, EvaluationCandidateError> {
    if min > max {
        return Err(EvaluationCandidateError::InvalidCapBounds);
    }
    let ninety_percent = (headroom / 10) * 9 + (headroom % 10) * 9 / 10;
    Ok(ninety_percent.clamp(min.min(headroom), max.min(headroom)))
}

/// Verify a live exclusive claim and return its credited headroom if its scope cap fits.
pub fn qualify_claim(
    snapshot: &ComputeAvailabilitySnapshot,
    claim: &ComputeClaim,
    host: &str,
    now: DateTime<Utc>,
    required_bytes: u64,
    min_cap: u64,
    max_cap: u64,
) -> Result<u64, EvaluationCandidateError> {
    if claim.host != host {
        return Err(EvaluationCandidateError::ClaimHost);
    }
    if !claim.active_at(now) {
        return Err(EvaluationCandidateError::ClaimInactive);
    }
    // The scope may use more than the reservation, so it cannot share the host.
    if !claim.exclusive {
        return Err(EvaluationCandidateError::SharedClaim);
    }
    let view = snapshot
        .hosts
        .get(host)
        .ok_or(EvaluationCandidateError::MissingHost)?;
    if view.host != host {
        return Err(EvaluationCandidateError::ClaimHost);
    }
    check_health(view, now)?;
    if !matches!(view.state, HostAvailability::Free | HostAvailability::Busy) {
        return Err(EvaluationCandidateError::State(view.state));
    }
    // Older trackers report the exclusive claim before checking pressure.
    if view.state == HostAvailability::Busy {
        if let Some((state, _)) =
            super::pressure_block(view.role, view.memory_full_avg10, view.max_memory_full_psi)
        {
            return Err(EvaluationCandidateError::State(state));
        }
    }
    // Busy can mean our own claim or an intervening workload. A pending
    // evaluation has not started yet and cannot account for that workload.
    if view.role == HostRole::Adjacent
        && claim.stage == ClaimStage::PendingStart
        && !view.observed_workloads.is_empty()
    {
        return Err(EvaluationCandidateError::ObservedWorkload);
    }
    if view.boot_id.as_deref() != Some(claim.host_boot_id.as_str()) || claim.host_boot_id.is_empty()
    {
        return Err(EvaluationCandidateError::BootMismatch);
    }
    let headroom = post_claim_headroom_bytes(view, claim)?;
    let cap = memory_cap(headroom, min_cap, max_cap)?;
    if cap < required_bytes {
        return Err(EvaluationCandidateError::InsufficientHeadroom {
            available: cap,
            required: required_bytes,
        });
    }
    Ok(headroom)
}
