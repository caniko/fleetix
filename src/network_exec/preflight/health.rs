use std::fs::{self, File};
use std::net::IpAddr;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use super::valid_name;
use crate::network_exec::{ProfileHealthReport, VpnExecProfile};

const ISOLATION: &str = "fleetix_netexec_isolation";

trait Probes {
    fn query(&self, args: &[&str]) -> Option<Value>;
    fn resolv_conf(&self, namespace: &str) -> Option<String>;
}

struct Namespace(File);

impl Namespace {
    fn open(name: &str) -> Option<Self> {
        let path = Path::new("/var/run/netns").join(name);
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let file = File::open(path).ok()?;
        distinct_netns(&file).then_some(Self(file))
    }
}

#[cfg(target_os = "linux")]
fn distinct_netns(file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;

    // A named bind mount can alias the daemon's own namespace.
    let (Ok(target), Ok(current)) = (file.metadata(), fs::metadata("/proc/self/ns/net")) else {
        return false;
    };
    target.dev() == current.dev() && target.ino() != current.ino()
}

#[cfg(not(target_os = "linux"))]
fn distinct_netns(_: &File) -> bool {
    false
}

impl Probes for Namespace {
    fn query(&self, args: &[&str]) -> Option<Value> {
        // Pass the same pinned namespace as fd 0 to every probe. Never retry
        // without nsenter, even if the name disappears or setns is denied.
        let output = Command::new("nsenter")
            .args(["--net=/proc/self/fd/0", "--"])
            .args(args)
            .stdin(self.0.try_clone().ok()?)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        serde_json::from_slice(&output.stdout).ok()
    }

    fn resolv_conf(&self, namespace: &str) -> Option<String> {
        let path = Path::new("/etc/netns").join(namespace).join("resolv.conf");
        let resolved = path.canonicalize().ok()?;
        // NixOS manages /etc entries through immutable store links.
        if (resolved != path && !resolved.starts_with("/nix/store")) || !resolved.is_file() {
            return None;
        }
        fs::read_to_string(resolved).ok()
    }
}

/// Check a named VPN without joining it in the daemon or querying key material.
pub fn check_profile_health(profile: &VpnExecProfile) -> ProfileHealthReport {
    check(profile, Namespace::open)
}

fn check<P: Probes>(
    profile: &VpnExecProfile,
    open: impl FnOnce(&str) -> Option<P>,
) -> ProfileHealthReport {
    let mut report = ProfileHealthReport {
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
        failure_reasons: Vec::new(),
    };
    let failures = &mut report.failure_reasons;
    let iface = profile.interface.as_str();
    if !valid_name(&profile.profile)
        || profile.namespace.strip_prefix("vpn-") != Some(&profile.profile)
        || iface.strip_prefix("wg-") != Some(&profile.profile)
    {
        failures.push("Invalid VPN profile, namespace or interface name".into());
        return report;
    }
    let Some(ns) = open(&profile.namespace) else {
        failures.push("Network namespace missing, inaccessible or not isolated".into());
        return report;
    };
    report.netns_exists = true;

    let link = ns.query(&["ip", "-j", "-d", "-s", "link", "show", "dev", iface]);
    match link.as_ref().and_then(Value::as_array).map(Vec::as_slice) {
        Some([link]) if link["ifname"] == iface && link["linkinfo"]["info_kind"] == "wireguard" => {
            report.interface_up = link_up(link);
            if !report.interface_up {
                failures.push("WireGuard interface is not UP and LOWER_UP".into());
            }
            let stats = link.get("stats64").unwrap_or(&link["stats"]);
            match (stats["rx"]["bytes"].as_u64(), stats["tx"]["bytes"].as_u64()) {
                (Some(rx), Some(tx)) => (report.rx_bytes, report.tx_bytes) = (rx, tx),
                _ => failures.push("Unreadable WireGuard RX/TX byte counters".into()),
            }
        }
        _ => failures.push("WireGuard interface missing, wrong type or unreadable".into()),
    }

    report.default_route_v4 = default_route(&ns, "-4", iface) == Some(true);
    if !report.default_route_v4 {
        failures.push("IPv4 default route missing, unreadable or not exclusively via VPN".into());
    }
    // IPv6 is optional, but a second egress path is not.
    match default_route(&ns, "-6", iface) {
        Some(present) => report.default_route_v6 = present,
        None => failures.push("IPv6 default routes unreadable or not exclusively via VPN".into()),
    }
    report.dns_resolv_present = ns
        .resolv_conf(&profile.namespace)
        .is_some_and(|text| has_nameserver(&text, &profile.dns_servers, &ns, iface));
    if !report.dns_resolv_present {
        failures
            .push("Namespace resolv.conf lacks a configured nameserver routed via the VPN".into());
    }
    let tables = ns.query(&["nft", "-j", "list", "tables"]);
    report.isolation_table_loaded = tables
        .as_ref()
        .and_then(|output| output["nftables"].as_array())
        .is_some_and(|tables| {
            tables.iter().any(|entry| {
                entry["table"]["family"] == "inet" && entry["table"]["name"] == ISOLATION
            })
        });
    if !report.isolation_table_loaded {
        failures.push(format!(
            "Isolation table inet {ISOLATION} missing or unreadable"
        ));
    }
    report.healthy = failures.is_empty();
    report
}

fn link_up(link: &Value) -> bool {
    matches!(link["operstate"].as_str(), Some("UP" | "UNKNOWN"))
        && link["flags"].as_array().is_some_and(|flags| {
            flags.iter().any(|flag| flag == "UP") && flags.iter().any(|flag| flag == "LOWER_UP")
        })
}

// Only a successful empty listing proves absence. Reject ambiguous multipath
// and indirect nexthops rather than trusting a single top-level device.
fn default_route(ns: &impl Probes, family: &str, iface: &str) -> Option<bool> {
    let output = ns.query(&[
        "ip", "-j", family, "route", "show", "table", "all", "exact", "default",
    ])?;
    let routes = output.as_array()?;
    let mut main = false;
    for route in routes {
        if route["dst"] != "default"
            || route["dev"] != iface
            || route.get("type").is_some_and(|kind| kind != "unicast")
            || route.get("nexthops").is_some()
            || route.get("nhid").is_some()
        {
            return None;
        }
        main |= route.get("table").is_none_or(|t| t == "main" || t == 254);
    }
    (main || routes.is_empty()).then_some(main)
}

fn has_nameserver(text: &str, servers: &[String], ns: &impl Probes, iface: &str) -> bool {
    // glibc ignores servers beyond MAXNS. Check the actual route, since
    // a resolver may have a specific route even without an IPv6 default.
    let resolvers = text.lines().filter_map(|line| {
        let mut words = line.split_ascii_whitespace();
        if words.next()? != "nameserver" {
            return None;
        }
        let address = words.next()?.parse::<IpAddr>().ok()?;
        let valid = words.next().is_none_or(|word| word.starts_with(['#', ';']));
        Some((address, valid))
    });
    resolvers.take(3).any(|(address, valid)| {
        if !valid || !servers.iter().any(|ip| ip.parse() == Ok(address)) {
            return false;
        }
        let family = if address.is_ipv4() { "-4" } else { "-6" };
        let route = ns.query(&["ip", "-j", family, "route", "get", &address.to_string()]);
        matches!(route.as_ref().and_then(Value::as_array).map(Vec::as_slice),
            Some([route]) if route["dev"] == iface
                && route.get("type").is_none_or(|kind| kind == "unicast"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile() -> VpnExecProfile {
        VpnExecProfile {
            host: "node".into(),
            profile: "eu".into(),
            namespace: "vpn-eu".into(),
            interface: "wg-eu".into(),
            dns_servers: vec!["192.0.2.1".into(), "2001:db8::1".into()],
        }
    }

    struct Snapshot {
        links: Value,
        v4: Value,
        v6: Value,
        dns: Option<&'static str>,
        tables: Value,
    }

    impl Probes for Snapshot {
        fn query(&self, args: &[&str]) -> Option<Value> {
            let result = match args {
                ["ip", "-j", "-d", "-s", "link", "show", "dev", "wg-eu"] => &self.links,
                [
                    "ip",
                    "-j",
                    "-4",
                    "route",
                    "show",
                    "table",
                    "all",
                    "exact",
                    "default",
                ] => &self.v4,
                [
                    "ip",
                    "-j",
                    "-6",
                    "route",
                    "show",
                    "table",
                    "all",
                    "exact",
                    "default",
                ] => &self.v6,
                ["ip", "-j", "-4", "route", "get", "192.0.2.1"] => &self.v4,
                ["ip", "-j", "-6", "route", "get", "2001:db8::1"] => &self.v6,
                ["nft", "-j", "list", "tables"] => &self.tables,
                _ => panic!("unexpected probe {args:?}"),
            };
            (!result.is_null()).then(|| result.clone())
        }

        fn resolv_conf(&self, namespace: &str) -> Option<String> {
            assert_eq!(namespace, "vpn-eu");
            self.dns.map(str::to_owned)
        }
    }

    fn healthy() -> Snapshot {
        Snapshot {
            links: json!([{
                "ifname": "wg-eu", "operstate": "UNKNOWN", "flags": ["UP", "LOWER_UP"],
                "linkinfo": {"info_kind": "wireguard"},
                "stats64": {"rx": {"bytes": 0}, "tx": {"bytes": 4_294_967_297_u64}}
            }]),
            v4: json!([{"dst": "default", "dev": "wg-eu", "table": "main"}]),
            v6: json!([]),
            dns: Some("# generated\nnameserver 192.0.2.1 ; primary\n"),
            tables: json!({"nftables": [
                {"table": {"family": "inet", "name": "fleetix_netexec_isolation"}}
            ]}),
        }
    }

    fn rejected(snapshot: Snapshot, reason: &str) {
        let report = check(&profile(), |_| Some(snapshot));
        assert!(!report.healthy);
        assert!(
            report.failure_reasons.iter().any(|r| r.contains(reason)),
            "{report:?}"
        );
    }

    #[test]
    fn wireguard_unknown_or_up_with_readable_counters() {
        let report = check(&profile(), |_| Some(healthy()));
        assert!(report.healthy && report.failure_reasons.is_empty());
        assert!(report.netns_exists && report.interface_up && report.default_route_v4);
        assert!(report.dns_resolv_present && report.isolation_table_loaded);
        assert!(!report.default_route_v6);
        assert_eq!((report.rx_bytes, report.tx_bytes), (0, 4_294_967_297));

        let mut dual = healthy();
        dual.links[0]["operstate"] = json!("UP");
        dual.v6 = json!([{"dst": "default", "dev": "wg-eu"}]);
        dual.dns = Some("nameserver 2001:0db8::1");
        let report = check(&profile(), |_| Some(dual));
        assert!(report.healthy && report.default_route_v6);
    }

    #[test]
    fn refuses_missing_namespace_and_forged_profiles_before_probing() {
        let report = check(&profile(), |_| None::<Snapshot>);
        assert!(!report.healthy && !report.netns_exists);
        assert!(report.failure_reasons[0].contains("namespace"));
        for (name, namespace, iface) in [
            ("../x", "vpn-../x", "wg-../x"),
            ("eu", "../../host", "wg-eu"),
            ("eu", "vpn-eu", "eth0"),
        ] {
            let mut p = profile();
            p.profile = name.into();
            p.namespace = namespace.into();
            p.interface = iface.into();
            let report = check(&p, |_| -> Option<Snapshot> {
                panic!("opened invalid namespace")
            });
            assert!(!report.healthy && report.failure_reasons[0].contains("Invalid"));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_the_current_namespace_and_ordinary_files() {
        assert!(!distinct_netns(&File::open("/proc/self/ns/net").unwrap()));
        assert!(!distinct_netns(&tempfile::tempfile().unwrap()));
    }

    #[test]
    fn rejects_missing_down_or_impostor_links_and_bad_counters() {
        for (pointer, value, reason) in [
            ("", json!([]), "interface"),
            ("/0/ifname", json!("eth0"), "interface"),
            ("/0/linkinfo/info_kind", json!("veth"), "interface"),
            ("/0/operstate", json!("DOWN"), "interface"),
            ("/0/flags", json!(["UP"]), "interface"),
            ("/0/flags", json!(["LOWER_UP"]), "interface"),
            ("/0/stats64/rx/bytes", json!(-1), "counters"),
            ("/0/stats64/tx", json!({}), "counters"),
        ] {
            let mut ns = healthy();
            *ns.links.pointer_mut(pointer).unwrap() = value;
            rejected(ns, reason);
        }
    }

    #[test]
    fn every_default_must_use_the_vpn() {
        for v4 in [
            json!([]),
            json!([{"dst":"default","dev":"eth0"}]),
            json!([{"dst":"default","dev":"wg-eu"}, {"dst":"default","dev":"eth0","table":100}]),
            json!([{"dst":"default","dev":"wg-eu","nexthops":[{"dev":"eth0"}]}]),
            json!([{"dst":"default","dev":"wg-eu","nhid":1}]),
            json!([{"dst":"default","dev":"wg-eu","type":"unreachable"}]),
            json!([{"dst":"default","dev":"wg-eu","table":100}]),
            json!([{"dst":"192.0.2.0/24","dev":"wg-eu"}]),
        ] {
            rejected(Snapshot { v4, ..healthy() }, "IPv4");
        }
        let v6 = json!([{"dst":"default","dev":"eth0"}]);
        rejected(Snapshot { v6, ..healthy() }, "IPv6");
    }

    #[test]
    fn requires_a_real_matching_nameserver() {
        for dns in [
            None,
            Some("# nameserver 192.0.2.1"),
            Some("nameserver 192.0.2.11"),
            Some("nameserver 192.0.2.1 invalid"),
            Some("nameserver nonsense"),
            Some("nameserver 2001:db8::1"),
            Some(
                "nameserver 192.0.2.2\nnameserver 192.0.2.3\nnameserver 192.0.2.4\nnameserver 192.0.2.1",
            ),
        ] {
            rejected(Snapshot { dns, ..healthy() }, "resolv.conf");
        }
        let mut no_dns = profile();
        no_dns.dns_servers.clear();
        let report = check(&no_dns, |_| Some(healthy()));
        assert!(!report.dns_resolv_present && !report.healthy);
    }

    #[test]
    fn requires_the_exact_inet_isolation_table() {
        for tables in [
            json!({"nftables":[]}),
            json!({"nftables":[{"table":{"family":"ip","name":ISOLATION}}]}),
            json!({"nftables":[{"table":{"family":"inet","name":"other"}}]}),
        ] {
            rejected(
                Snapshot {
                    tables,
                    ..healthy()
                },
                "Isolation",
            );
        }
    }

    #[test]
    fn records_each_failed_probe_without_assuming_defaults() {
        let report = check(&profile(), |_| {
            Some(Snapshot {
                links: Value::Null,
                v4: Value::Null,
                v6: Value::Null,
                dns: None,
                tables: Value::Null,
            })
        });
        assert!(!report.healthy);
        for reason in ["interface", "IPv4", "IPv6", "resolv.conf", "Isolation"] {
            assert!(report.failure_reasons.iter().any(|r| r.contains(reason)));
        }
    }
}
