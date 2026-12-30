//! Preflight stubs deliberately refuse execution until the checks are available.

use crate::Topology;

use super::{NetworkExecError, NetworkExecErrorCode, ProfileHealthReport, VpnExecProfile};

/// Resolve only public execution metadata, never the underlying VPN connection.
pub fn resolve_vpn_profile(
    _topology: &Topology,
    _host: &str,
    _profile: &str,
) -> Result<VpnExecProfile, NetworkExecError> {
    Err(NetworkExecError {
        code: NetworkExecErrorCode::ProfileUnknown,
        message: "VPN profile resolution is unavailable".into(),
    })
}

/// An unverified profile is unhealthy. Zero counters here are not observations.
pub fn check_profile_health(profile: &VpnExecProfile) -> ProfileHealthReport {
    ProfileHealthReport {
        profile: profile.clone(),
        netns_exists: false,
        interface_up: false,
        default_route_v4: false,
        default_route_v6: false,
        dns_resolv_present: false,
        isolation_table_loaded: false,
        handshake_age_secs: None,
        rx_bytes: 0,
        tx_bytes: 0,
        healthy: false,
        failure_reasons: vec!["VPN health checks are unavailable".into()],
    }
}

/// Withhold all text until selective redaction is available.
pub fn redact_sensitive_text(_input: &str) -> String {
    "[REDACTED]".into()
}
