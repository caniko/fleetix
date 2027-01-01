//! Network execution contract. Each frame is one LF-terminated UTF-8 JSON object.
//! `type` selects the frame; payload fields are inline. One operation per stream:
//! `inspect` returns `inspect_result` or `error`. An `exec` that fails before
//! `started` returns `error` without evidence, including `timeout` or `cancelled`.
//! After `started`, `cancel` targets that execution by ID on the same stream.
//! Zero or more output events precede a single `completed`, even on timeout or
//! cancellation. The first cause to stop the process sets its evidence flag;
//! never send a `timeout` or `cancelled` error after `started`.
//! Requests and output can contain secrets; never log raw frames.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub mod client;
pub mod daemon;
pub mod preflight;

/// The daemon resolves profiles against its own host and topology, not the caller's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    pub host: String,
    pub topology_path: PathBuf,
    pub socket_path: PathBuf,
}

/// Controller-side transport selection, never part of an execution request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum NetworkExecTarget {
    Local {
        socket_path: PathBuf,
    },
    Ssh {
        target: String,
        user: String,
        remote_bin: PathBuf,
    },
}

/// Public identity and DNS settings only. Do not embed topology credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VpnExecProfile {
    pub host: String,
    pub profile: String,
    pub namespace: String,
    pub interface: String,
    pub dns_servers: Vec<String>,
}

/// A missing isolation table always precludes execution. `None` means no known handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "The wire report records independent probes, including simultaneous failures"
)]
pub struct ProfileHealthReport {
    pub profile: VpnExecProfile,
    pub netns_exists: bool,
    pub interface_up: bool,
    pub default_route_v4: bool,
    pub default_route_v6: bool,
    pub dns_resolv_present: bool,
    pub isolation_table_loaded: bool,
    pub handshake_age_secs: Option<u64>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub healthy: bool,
    pub failure_reasons: Vec<String>,
}

/// Direct program invocation, not a shell command. Paths on the wire must be UTF-8.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkExecRequest {
    pub profile: String,
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub timeout_secs: u64,
    /// Per-stream byte limit, before JSON escaping.
    pub max_output_bytes: usize,
}

impl fmt::Debug for NetworkExecRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkExecRequest")
            .field("timeout_secs", &self.timeout_secs)
            .field("max_output_bytes", &self.max_output_bytes)
            .finish_non_exhaustive()
    }
}

/// Controller to daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DaemonRequest {
    Inspect { profile: String },
    Exec(NetworkExecRequest),
    Cancel { exec_id: String },
}

/// Daemon to controller. Output chunks preserve stream identity and are not log-safe.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DaemonEvent {
    InspectResult(ProfileHealthReport),
    Started {
        exec_id: String,
        pid: u32,
        started_at_unix: u64,
    },
    Stdout {
        chunk: String,
    },
    Stderr {
        chunk: String,
    },
    Completed(NetworkExecEvidence),
    Error {
        code: NetworkExecErrorCode,
        message: String,
    },
}

impl fmt::Debug for DaemonEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InspectResult(_) => f.write_str("InspectResult(..)"),
            Self::Started { .. } => f.write_str("Started { .. }"),
            Self::Stdout { .. } => f.write_str("Stdout { .. }"),
            Self::Stderr { .. } => f.write_str("Stderr { .. }"),
            Self::Completed(_) => f.write_str("Completed(..)"),
            Self::Error { code, .. } => f
                .debug_struct("Error")
                .field("code", code)
                .finish_non_exhaustive(),
        }
    }
}

/// Stable wire codes. Never infer the failure class from diagnostic text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkExecErrorCode {
    Unauthorized,
    ProfileUnknown,
    ProfileUnhealthy,
    IsolationMissing,
    Timeout,
    Cancelled,
    ControllerDisconnected,
    SpawnFailed,
    ProtocolError,
}

/// Local equivalent of an error frame. Producers must supply a redacted message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkExecError {
    pub code: NetworkExecErrorCode,
    pub message: String,
}

impl NetworkExecError {
    fn unavailable(operation: &'static str) -> Self {
        Self {
            code: NetworkExecErrorCode::ProtocolError,
            message: format!("{operation} is unavailable"),
        }
    }
}

impl fmt::Display for NetworkExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for NetworkExecError {}

/// Terminal record. Unix timestamps are seconds; duration uses a monotonic clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "The wire format reports termination and per-stream truncation separately"
)]
pub struct NetworkExecEvidence {
    pub exec_id: String,
    pub host: String,
    pub profile: String,
    pub namespace: String,
    pub interface: String,
    /// Redacted program followed by redacted arguments. Never include the environment.
    pub command: Vec<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub started_at_unix: u64,
    pub finished_at_unix: u64,
    pub duration_ms: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn round_trip<T: for<'de> Deserialize<'de> + Serialize>(frame: &Value) -> T {
        let decoded = T::deserialize(frame).unwrap();
        assert_eq!(&serde_json::to_value(&decoded).unwrap(), frame);
        decoded
    }

    #[test]
    fn request_frames_keep_arguments_and_environment_separate() {
        let inspect = round_trip::<DaemonRequest>(&json!({"type":"inspect", "profile":"vpn"}));
        assert!(matches!(inspect, DaemonRequest::Inspect { .. }));
        let exec = round_trip::<DaemonRequest>(&json!({
            "type":"exec", "profile":"vpn", "program":"tool", "args":["two words", ""],
            "env":{"TOKEN":"sensitive"}, "cwd":"/tmp", "timeout_secs":30, "max_output_bytes":4096
        }));
        assert!(!format!("{exec:?}").contains("sensitive"));
        let DaemonRequest::Exec(request) = exec else {
            panic!("expected an exec request");
        };
        assert_eq!(request.args, ["two words", ""]);
        assert_eq!(request.env["TOKEN"], "sensitive");
        let cancel = round_trip::<DaemonRequest>(&json!({"type":"cancel", "exec_id":"job"}));
        assert!(matches!(cancel, DaemonRequest::Cancel { .. }));
    }

    fn inspection() -> Value {
        json!({
            "type":"inspect_result",
            "profile":{
                "host":"node", "profile":"vpn", "namespace":"ns", "interface":"wg0",
                "dns_servers":["192.0.2.1"]
            },
            "netns_exists":true, "interface_up":true, "default_route_v4":true,
            "default_route_v6":false, "dns_resolv_present":true, "isolation_table_loaded":false,
            "handshake_age_secs":null, "rx_bytes":0, "tx_bytes":0,
            "healthy":false, "failure_reasons":["missing isolation"]
        })
    }

    #[test]
    fn inspection_preserves_failed_checks_without_credentials() {
        let DaemonEvent::InspectResult(report) = round_trip(&inspection()) else {
            panic!("expected an inspection result");
        };
        assert!(!report.healthy);
        assert_eq!(report.handshake_age_secs, None);
        let mut frame = inspection();
        frame["profile"]["private_key_ref"] = json!("unexpected");
        assert!(serde_json::from_value::<DaemonEvent>(frame).is_err());
    }

    #[test]
    fn execution_events_distinguish_streams_and_signal_termination() {
        let started = round_trip::<DaemonEvent>(&json!({
            "type":"started", "exec_id":"job", "pid":42, "started_at_unix":100
        }));
        assert!(matches!(started, DaemonEvent::Started { .. }));
        let stdout = round_trip::<DaemonEvent>(&json!({"type":"stdout", "chunk":"one\ntwo"}));
        assert!(matches!(stdout, DaemonEvent::Stdout { .. }));
        let stderr = round_trip::<DaemonEvent>(&json!({"type":"stderr", "chunk":"diagnostic"}));
        assert!(matches!(stderr, DaemonEvent::Stderr { .. }));
        for (timed_out, cancelled) in [(true, false), (false, true)] {
            let DaemonEvent::Completed(evidence) = round_trip(&json!({
                "type":"completed", "exec_id":"job", "host":"node", "profile":"vpn",
                "namespace":"ns", "interface":"wg0", "command":["tool", "[REDACTED]"],
                "exit_code":null, "signal":15, "timed_out":timed_out, "cancelled":cancelled,
                "started_at_unix":100, "finished_at_unix":101, "duration_ms":1050,
                "stdout_truncated":true, "stderr_truncated":false
            })) else {
                panic!("expected completion evidence");
            };
            assert_eq!((evidence.exit_code, evidence.signal), (None, Some(15)));
            assert_eq!(evidence.timed_out, timed_out);
            assert_eq!(evidence.cancelled, cancelled);
        }
    }

    #[test]
    fn error_frames_preserve_each_failure_class() {
        use NetworkExecErrorCode::*;
        for (code, name) in [
            (Unauthorized, "unauthorized"),
            (ProfileUnknown, "profile_unknown"),
            (ProfileUnhealthy, "profile_unhealthy"),
            (IsolationMissing, "isolation_missing"),
            (Timeout, "timeout"),
            (Cancelled, "cancelled"),
            (ControllerDisconnected, "controller_disconnected"),
            (SpawnFailed, "spawn_failed"),
            (ProtocolError, "protocol_error"),
        ] {
            let event = round_trip::<DaemonEvent>(&json!({
                "type":"error", "code":name, "message":"denied"
            }));
            assert!(matches!(event, DaemonEvent::Error { code: actual, .. } if actual == code));
        }
    }

    #[test]
    fn reject_unknown_fields_in_control_and_payload_frames() {
        for frame in [
            json!({"type":"inspect", "profile":"vpn", "host":"other"}),
            json!({
                "type":"exec", "profile":"vpn", "program":"tool", "args":[], "env":{},
                "cwd":null, "timeout_secs":1, "max_output_bytes":10, "namespace":"other"
            }),
        ] {
            assert!(serde_json::from_value::<DaemonRequest>(frame).is_err());
        }
        let event = json!({"type":"stdout", "chunk":"text", "extra":true});
        assert!(serde_json::from_value::<DaemonEvent>(event).is_err());
    }
}
