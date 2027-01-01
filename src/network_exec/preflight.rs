//! Resolve public VPN metadata and verify isolation before execution.

mod health;
mod redact;

use crate::Topology;

use super::{NetworkExecError, NetworkExecErrorCode, VpnExecProfile};

pub use health::check_profile_health;
pub use redact::redact_sensitive_text;

fn valid_name(name: &str) -> bool {
    let alphanumeric = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    // Linux permits 15 bytes including the "wg-" prefix.
    name.len() <= 12
        && name.bytes().next().is_some_and(alphanumeric)
        && name.bytes().skip(1).all(|b| alphanumeric(b) || b == b'-')
}

/// Resolve only public execution metadata, never the underlying VPN connection.
pub fn resolve_vpn_profile(
    topology: &Topology,
    host: &str,
    profile: &str,
) -> Result<VpnExecProfile, NetworkExecError> {
    let vpn = topology
        .hosts
        .get(host)
        .filter(|_| valid_name(profile))
        .and_then(|host| host.vpn_profiles.get(profile))
        .ok_or_else(|| NetworkExecError {
            code: NetworkExecErrorCode::ProfileUnknown,
            message: "Invalid or unknown VPN profile for this host".into(),
        })?;
    Ok(VpnExecProfile {
        host: host.into(),
        profile: profile.into(),
        namespace: format!("vpn-{profile}"),
        interface: format!("wg-{profile}"),
        dns_servers: vpn.dns_servers.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn topology(name: &str) -> Topology {
        let mut topology = Topology::default();
        topology.hosts.insert(
            "node".into(),
            serde_json::from_value(json!({
                "system": "x86_64-linux",
                "vpnProfiles": { (name): {
                    "provider": "example",
                    "dnsServers": ["192.0.2.1", "2001:db8::1"],
                    "connection": {
                        "type": "wireguard", "addresses": [], "peers": [],
                        "privateKeyRef": "must-not-escape"
                    }
                }}
            }))
            .unwrap(),
        );
        topology
    }

    #[test]
    fn resolves_only_public_profile_data() {
        for name in ["0", "eu-1", &"a".repeat(12)] {
            let profile = resolve_vpn_profile(&topology(name), "node", name).unwrap();
            assert_eq!(
                serde_json::to_value(profile).unwrap(),
                json!({
                    "host": "node", "profile": name,
                    "namespace": format!("vpn-{name}"), "interface": format!("wg-{name}"),
                    "dns_servers": ["192.0.2.1", "2001:db8::1"]
                })
            );
        }
    }

    #[test]
    fn rejects_invalid_names_even_when_configured_and_unknown_lookups() {
        for name in [
            "",
            "..",
            "a/b",
            "a b",
            "A",
            "-a",
            "a_b",
            "a\n",
            "é",
            &"a".repeat(13),
        ] {
            let error = resolve_vpn_profile(&topology(name), "node", name).unwrap_err();
            assert_eq!(error.code, NetworkExecErrorCode::ProfileUnknown);
        }
        let topology = topology("eu");
        for (host, name) in [("other", "eu"), ("node", "us")] {
            let error = resolve_vpn_profile(&topology, host, name).unwrap_err();
            assert_eq!(error.code, NetworkExecErrorCode::ProfileUnknown);
        }
    }
}
