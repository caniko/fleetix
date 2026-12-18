//! Reconcile a lost activation reply against the candidate and rollback identity.
use serde::Serialize;

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum TargetObservation {
    Active,
    Inactive { current_system: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Activated,
    ActivatedDegraded,
    Retryable,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Activated => "activated",
            Self::ActivatedDegraded => "activated-degraded",
            Self::Retryable => "retryable",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "activated" => Some(Self::Activated),
            "activated-degraded" => Some(Self::ActivatedDegraded),
            "retryable" => Some(Self::Retryable),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum Decision {
    Settle(Outcome),
    Keep,
    RetainUnknown,
}

/// Even an operator override must agree with the observed running generation.
pub fn decide(
    candidate: &str,
    previous: Option<&str>,
    observation: &TargetObservation,
    force: Option<Outcome>,
) -> Decision {
    let TargetObservation::Inactive { current_system } = observation else {
        return Decision::Keep;
    };
    let candidate = current_system == candidate;
    match (force, candidate) {
        (None | Some(Outcome::Activated), true) => Decision::Settle(Outcome::Activated),
        (Some(Outcome::ActivatedDegraded), true) => Decision::Settle(Outcome::ActivatedDegraded),
        (Some(outcome @ (Outcome::Retryable | Outcome::Failed)), false) => {
            Decision::Settle(outcome)
        }
        (None, false) if previous == Some(current_system.as_str()) => {
            Decision::Settle(Outcome::Retryable)
        }
        _ => Decision::RetainUnknown,
    }
}
