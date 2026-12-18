//! Capture once, validate bindings on every reuse, never recapture over uncertain evidence.
/// Activation recovery evidence. `previous_system` is always required;
/// `previous_profile` is required exactly when the action persists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationCheckpoint {
    pub target: String,
    pub attempt_id: String,
    pub candidate: String,
    pub action: String,
    pub previous_system: Option<String>,
    pub previous_profile: Option<String>,
}

/// What a checkpoint must match to authorize an activation attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointExpectation<'a> {
    pub target: &'a str,
    pub attempt_id: &'a str,
    pub candidate: &'a str,
    pub action: &'a str,
    pub requires_profile: bool,
}

/// Whether the target created checkpoint evidence for this attempt or
/// reused a pre-existing file. A fresh file on an attempt that already
/// ran is suspicious on its own; callers combine this with prior-record
/// state to decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Fresh,
    Reused,
}

/// Distinguished read outcomes. Only [`CheckpointRead::Valid`] may
/// authorize anything, and errors never silently become absence.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckpointRead {
    /// No checkpoint file exists.
    Absent,
    /// Fully validated record.
    Valid(ActivationCheckpoint),
    /// Well-formed record for a different operation.
    Incompatible(String),
    /// Malformed record.
    Corrupt(String),
    /// Storage failed trust checks (symlink, owner, mode).
    Untrusted(String),
    /// Any other I/O failure.
    Io(String),
}

/// Canonical text encoding, shared by local writes and the remote capture
/// script. Exact line order; empty identities encode as empty values.
pub fn encode_checkpoint(schema: &str, checkpoint: &ActivationCheckpoint) -> String {
    format!(
        "{}\ntarget={}\nattempt={}\ncandidate={}\naction={}\nsystem={}\nprofile={}\n",
        schema,
        checkpoint.target,
        checkpoint.attempt_id,
        checkpoint.candidate,
        checkpoint.action,
        checkpoint.previous_system.as_deref().unwrap_or(""),
        checkpoint.previous_profile.as_deref().unwrap_or(""),
    )
}

/// Parse structure only; identity is checked by [`validate_checkpoint`].
fn parse_checkpoint_text(schema: &str, text: &str) -> Result<ActivationCheckpoint, String> {
    let mut lines = text.lines();
    let field = |line: Option<&str>, prefix: &str| -> Result<Option<String>, String> {
        match line {
            None => Err("truncated checkpoint record".to_string()),
            Some(raw) => match raw.trim().strip_prefix(prefix) {
                Some(value) if !value.is_empty() => Ok(Some(value.to_string())),
                Some(_) => Ok(None),
                None => Err(format!("checkpoint line missing {prefix:?} prefix")),
            },
        }
    };
    if lines.next().map(str::trim) != Some(schema) {
        return Err("unknown checkpoint schema".to_string());
    }
    // Order is part of the contract: target, attempt, candidate, action,
    // system, profile.
    let target = field(lines.next(), "target=")?;
    let attempt_id = field(lines.next(), "attempt=")?;
    let candidate = field(lines.next(), "candidate=")?;
    let action = field(lines.next(), "action=")?;
    let previous_system = field(lines.next(), "system=")?;
    let previous_profile = field(lines.next(), "profile=")?;
    if lines.next().is_some() {
        return Err("trailing data after checkpoint record".to_string());
    }
    Ok(ActivationCheckpoint {
        target: target.ok_or_else(|| "checkpoint missing target".to_string())?,
        attempt_id: attempt_id.ok_or_else(|| "checkpoint missing attempt".to_string())?,
        candidate: candidate.ok_or_else(|| "checkpoint missing candidate".to_string())?,
        action: action.ok_or_else(|| "checkpoint missing action".to_string())?,
        previous_system,
        previous_profile,
    })
}

/// Validate a parsed record against the expected operation. Values must be
/// single-line with no whitespace (store paths always satisfy this).
pub fn validate_checkpoint(
    checkpoint: &ActivationCheckpoint,
    expected: &CheckpointExpectation<'_>,
) -> Result<(), String> {
    let mismatch = |what: &str| format!("checkpoint {what} mismatch");
    if checkpoint.target != expected.target {
        return Err(mismatch("target"));
    }
    if checkpoint.attempt_id != expected.attempt_id {
        return Err(mismatch("attempt"));
    }
    if checkpoint.candidate != expected.candidate {
        return Err(mismatch("candidate"));
    }
    if checkpoint.action != expected.action {
        return Err(mismatch("action"));
    }
    check_required_identities(checkpoint, expected.requires_profile)
}

/// Required-identity rules shared by freshly captured and stored records:
/// the system identity always exists; the profile identity exists exactly
/// when the action persists it. Values must be single-line with no
/// whitespace (store paths always satisfy this).
fn check_required_identities(
    checkpoint: &ActivationCheckpoint,
    requires_profile: bool,
) -> Result<(), String> {
    let Some(system) = checkpoint.previous_system.as_deref() else {
        return Err("checkpoint missing required system identity".to_string());
    };
    if system.is_empty() || system.chars().any(char::is_whitespace) {
        return Err("checkpoint identity contains whitespace".to_string());
    }
    if requires_profile {
        match checkpoint.previous_profile.as_deref() {
            Some(profile) if !profile.is_empty() && !profile.chars().any(char::is_whitespace) => {}
            _ => return Err("checkpoint missing required profile identity".to_string()),
        }
    }
    Ok(())
}

/// Parse and validate raw checkpoint text in one step, mapping every
/// failure to its distinguished outcome.
pub fn read_checkpoint_text(
    schema: &str,
    text: &str,
    expected: &CheckpointExpectation<'_>,
) -> CheckpointRead {
    match parse_checkpoint_text(schema, text) {
        Err(reason) => {
            // A wrong schema belongs to another protocol, not corruption.
            if reason == "unknown checkpoint schema" {
                CheckpointRead::Incompatible(reason)
            } else {
                CheckpointRead::Corrupt(reason)
            }
        }
        Ok(checkpoint) => match validate_checkpoint(&checkpoint, expected) {
            Ok(()) => CheckpointRead::Valid(checkpoint),
            Err(reason) => {
                // Identity mismatches mean "not our record"; missing
                // required identities mean "malformed record".
                if reason.ends_with("mismatch") {
                    CheckpointRead::Incompatible(reason)
                } else {
                    CheckpointRead::Corrupt(reason)
                }
            }
        },
    }
}

/// Resolve rollback evidence under the caller's target lease. The storage adapter
/// distinguishes absence from corruption, permission errors and failed reads.
#[allow(
    clippy::result_large_err,
    reason = "preserve typed checkpoint failures"
)]
pub fn resolve(
    schema: &str,
    expected: &CheckpointExpectation<'_>,
    allow_fresh: bool,
    read: impl FnOnce() -> Result<String, CheckpointRead>,
    capture: impl FnOnce() -> Result<(Option<String>, Option<String>), String>,
    store: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(ActivationCheckpoint, Freshness), CheckpointRead> {
    match read() {
        Ok(text) => match read_checkpoint_text(schema, &text, expected) {
            CheckpointRead::Valid(checkpoint) => Ok((checkpoint, Freshness::Reused)),
            other => Err(other),
        },
        Err(CheckpointRead::Absent) if allow_fresh => {
            let (previous_system, previous_profile) = capture().map_err(CheckpointRead::Corrupt)?;
            let checkpoint = ActivationCheckpoint {
                target: expected.target.to_string(),
                attempt_id: expected.attempt_id.to_string(),
                candidate: expected.candidate.to_string(),
                action: expected.action.to_string(),
                previous_system,
                previous_profile,
            };
            check_required_identities(&checkpoint, expected.requires_profile)
                .map_err(CheckpointRead::Corrupt)?;
            store(&encode_checkpoint(schema, &checkpoint)).map_err(CheckpointRead::Io)?;
            Ok((checkpoint, Freshness::Fresh))
        }
        Err(other) => Err(other),
    }
}
