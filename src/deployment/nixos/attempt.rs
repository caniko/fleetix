//! Stage records parameterized by the consumer's persisted stage identifiers.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StageStatus {
    Running,
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageRecord<S> {
    pub stage: S,
    pub status: StageStatus,
    pub input_hash: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub artifact_json: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
    pub started_at: String,
    pub finished_at: String,
}

impl<S> StageRecord<S> {
    /// A dynamic guard or explicit restart invalidates even an otherwise matching pass.
    pub fn reusable(
        &self,
        input_hash: &str,
        resume: bool,
        dynamic: bool,
        restart: Option<&S>,
    ) -> bool
    where
        S: PartialEq,
    {
        resume
            && !dynamic
            && restart != Some(&self.stage)
            && self.status == StageStatus::Pass
            && self.input_hash == input_hash
    }

    pub fn running(
        stage: S,
        input_hash: String,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let started_at = started_at.to_rfc3339();
        Self {
            stage,
            status: StageStatus::Running,
            input_hash,
            artifact_json: Value::Null,
            error_summary: None,
            log_tail: None,
            started_at: started_at.clone(),
            finished_at: started_at,
        }
    }

    pub fn success(stage: S, input_hash: String, artifact_json: Value) -> Self {
        Self::success_since(stage, input_hash, artifact_json, chrono::Utc::now())
    }

    pub fn success_since(
        stage: S,
        input_hash: String,
        artifact_json: Value,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let finished_at = chrono::Utc::now().to_rfc3339();
        Self {
            stage,
            status: StageStatus::Pass,
            input_hash,
            artifact_json,
            error_summary: None,
            log_tail: None,
            started_at: started_at.to_rfc3339(),
            finished_at,
        }
    }

    pub fn skip(stage: S, input_hash: String, artifact_json: Value) -> Self {
        Self::skip_since(stage, input_hash, artifact_json, chrono::Utc::now())
    }

    pub fn skip_since(
        stage: S,
        input_hash: String,
        artifact_json: Value,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let finished_at = chrono::Utc::now().to_rfc3339();
        Self {
            stage,
            status: StageStatus::Skip,
            input_hash,
            artifact_json,
            error_summary: None,
            log_tail: None,
            started_at: started_at.to_rfc3339(),
            finished_at,
        }
    }

    /// Failure record carrying observed state (previous/observed generation
    /// and profile). Failed reads are `Value::Null`: explicitly unknown,
    /// never silently omitted.
    pub fn failure_with_artifact_since(
        stage: S,
        input_hash: String,
        error: String,
        artifact_json: Value,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let finished_at = chrono::Utc::now().to_rfc3339();
        Self {
            stage,
            status: StageStatus::Fail,
            input_hash,
            artifact_json,
            error_summary: Some(error),
            log_tail: None,
            started_at: started_at.to_rfc3339(),
            finished_at,
        }
    }
}

/// Bind a new run to a consumer-defined key without substituting the library version.
pub fn fresh_id(key: &impl Serialize) -> String {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    stable_hash_json(&(
        key,
        chrono::Utc::now().timestamp_nanos_opt(),
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ))
}

pub fn stable_hash_json<T: Serialize>(value: &T) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "<unserializable>".to_string());
    stable_hash_str(&raw)
}

pub fn stable_hash_str(value: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// An inherited lease is settled by its driver. Ambiguous dispatch is never released by Drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseState {
    Held,
    Inherited,
    Dispatched,
    InheritedDispatch,
    Completed(&'static str),
    Released,
}

impl LeaseState {
    pub fn acquired(owned: bool) -> Self {
        if owned { Self::Held } else { Self::Inherited }
    }

    pub fn inherited(self) -> bool {
        matches!(self, Self::Inherited | Self::InheritedDispatch)
    }
    pub fn dispatched(self) -> bool {
        matches!(self, Self::Dispatched | Self::InheritedDispatch)
    }

    /// Also used after an uncertain durability result, until reconciliation proves completion.
    pub fn dispatch(&mut self) {
        *self = if self.inherited() {
            Self::InheritedDispatch
        } else {
            Self::Dispatched
        };
    }

    pub fn finish(&mut self, outcome: &'static str) {
        *self = if self.inherited() {
            Self::Inherited
        } else {
            Self::Completed(outcome)
        };
    }

    /// A failed release keeps its evidence and remains retryable.
    pub fn release<E>(
        &mut self,
        settle: impl FnOnce(Option<&'static str>) -> Result<(), E>,
    ) -> Result<bool, E> {
        match *self {
            Self::Held => settle(None)?,
            Self::Completed(outcome) => settle(Some(outcome))?,
            _ => return Ok(false),
        }
        *self = Self::Released;
        Ok(true)
    }
}
