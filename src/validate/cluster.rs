use super::{ValidationReport, valid_hostname};
use crate::topology::{ClusterFeature, ClusterPool, ClusterTrust, Supply};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

// Parse only an origin, without URL normalization that could hide a path,
// credentials or a non-canonical numeric host. Health/reqwest is optional.
fn gateway_origin(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !authority.ends_with(']') => (host, Some(port)),
        _ => (authority, None),
    };
    if port.is_some_and(|p| {
        !p.bytes().all(|b| b.is_ascii_digit()) || !matches!(p.parse::<u16>(), Ok(1..))
    }) {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return ip.parse::<Ipv6Addr>().is_ok();
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    let last = name.rsplit('.').next().unwrap_or_default();
    if last.bytes().all(|b| b.is_ascii_digit())
        || last
            .strip_prefix("0x")
            .or_else(|| last.strip_prefix("0X"))
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    valid_hostname(name)
}

fn extended_resource(value: &str) -> bool {
    let Some((domain, name)) = value.split_once('/') else {
        return false;
    };
    valid_hostname(domain)
        && !domain.bytes().any(|b| b.is_ascii_uppercase())
        && domain != "kubernetes.io"
        && !domain.ends_with(".kubernetes.io")
        && domain != "k8s.io"
        && !domain.ends_with(".k8s.io")
        && !domain.starts_with("requests.")
        && name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.ends_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl Supply {
    pub(crate) fn validate_clusters(&self, report: &mut ValidationReport) {
        for (cluster_id, cluster) in &self.clusters {
            let path = format!("supply.clusters.{cluster_id}");
            for (field, value) in [
                ("id", cluster_id),
                ("region", &cluster.region),
                ("oidcAudience", &cluster.oidc_audience),
            ] {
                if value.trim().is_empty() {
                    report.error(
                        "supply.invalid_cluster_identity",
                        Some(format!("{path}.{field}")),
                        None,
                        format!("{path}.{field} must not be blank"),
                    );
                }
            }
            if !gateway_origin(&cluster.gateway) {
                report.error(
                    "supply.invalid_gateway",
                    Some(format!("{path}.gateway")),
                    None,
                    format!("{path}.gateway must be an HTTPS origin without credentials, path, query or fragment"),
                );
            }
            let mut namespaces = HashMap::new();
            for (id, pool) in &cluster.pools {
                let path = format!("{path}.pools.{id}");
                if namespaces
                    .insert(&pool.namespace, pool.trust)
                    .is_some_and(|trust| trust != pool.trust)
                {
                    report.error(
                        "supply.mixed_namespace_trust",
                        Some(format!("{path}.namespace")),
                        Some(pool.namespace.clone()),
                        format!(
                            "{path} shares namespace '{}' across trust levels",
                            pool.namespace
                        ),
                    );
                }
                if let Some(name) = &pool.runner_pool {
                    if !self.runner_pools.contains_key(name) {
                        report.error(
                            "supply.unknown_runner_pool",
                            Some(format!("{path}.runnerPool")),
                            Some(name.clone()),
                            format!("{path} references unknown runner pool '{name}'"),
                        );
                    }
                    if !matches!(pool.trust, ClusterTrust::CiTrusted | ClusterTrust::CiPublic) {
                        report.error(
                            "supply.runner_pool_trust",
                            Some(format!("{path}.runnerPool")),
                            pool.runner_pool.clone(),
                            format!(
                                "{path} binds runnerPool '{}' on non-CI trust level {:?}",
                                name, pool.trust
                            ),
                        );
                    }
                }
                validate_pool(id, pool, &path, report);
            }
        }
    }
}

fn validate_pool(id: &str, pool: &ClusterPool, path: &str, report: &mut ValidationReport) {
    use ClusterFeature::{GpuAmd, GpuNvidia, UsernsNixSandbox};
    let mut error = |code: &str, field: &str, reason: &str| {
        let field = format!("{path}.{field}");
        report.error(
            code,
            Some(field.clone()),
            None,
            format!("{field}: {reason}"),
        );
    };
    for (field, value) in [
        ("id", id),
        ("system", &pool.system),
        ("storageClass", &pool.storage_class),
    ] {
        if value.trim().is_empty() {
            error("supply.invalid_pool_identity", field, "must not be blank");
        }
    }
    if !valid_hostname(&pool.namespace)
        || pool.namespace.contains('.')
        || pool.namespace.bytes().any(|b| b.is_ascii_uppercase())
    {
        error(
            "supply.invalid_namespace",
            "namespace",
            "expected a DNS label",
        );
    }
    for (field, value) in [
        ("slots", pool.slots),
        ("cpuMillis", pool.cpu_millis),
        ("memoryMiB", pool.memory_mib),
        ("storageGiB", pool.storage_gib),
    ] {
        if value == 0 {
            error("supply.invalid_slot_capacity", field, "must be positive");
        }
    }
    let features = &pool.features;
    if pool.trust == ClusterTrust::CiPublic
        && (!pool.device_resources.is_empty() || features.iter().any(|f| *f != UsernsNixSandbox))
    {
        error(
            "supply.public_device",
            "trust",
            "ci-public cannot grant devices",
        );
    }
    for (index, feature) in features.iter().enumerate() {
        if features[..index].contains(feature) {
            error(
                "supply.duplicate_cluster_feature",
                "features",
                &format!("duplicate feature {feature:?}"),
            );
            break;
        }
        if *feature != UsernsNixSandbox && !pool.device_resources.contains_key(feature) {
            error(
                "supply.missing_device",
                "deviceResources",
                &format!("missing extended resource for {feature:?}"),
            );
        }
    }
    for (feature, name) in &pool.device_resources {
        if *feature == UsernsNixSandbox || !features.contains(feature) || !extended_resource(name) {
            error(
                "supply.invalid_device",
                "deviceResources",
                &format!(
                    "{feature:?} requires a declared feature and a qualified extended resource name"
                ),
            );
        }
    }
    let nvidia = features.contains(&GpuNvidia);
    let amd = features.contains(&GpuAmd);
    if nvidia && amd {
        error(
            "supply.multiple_gpu_vendors",
            "features",
            "gpu-nvidia and gpu-amd are mutually exclusive",
        );
    }
    if !matches!(
        (nvidia || amd, pool.gpu_memory_mib),
        (true, Some(1..)) | (false, None)
    ) {
        error(
            "supply.invalid_gpu_memory",
            "gpuMemoryMiB",
            "a positive VRAM floor is required exactly when a GPU is declared",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Topology, validate};
    use serde_json::{Value, json};

    fn topology() -> Topology {
        serde_json::from_value(json!({
            "schemaVersion": 2, "links": {}, "hosts": {}, "domains": {}, "services": {},
            "supply": {"clusters": {"cloud": {
                "gateway": "https://gateway.example.test", "region": "east", "oidcAudience": "cloud",
                "pools": {"cpu": {"system": "x86_64-linux", "namespace": "work", "trust": "dev",
                    "slots": 1, "cpuMillis": 4000, "memoryMiB": 32768, "storageClass": "rwo", "storageGiB": 64}}
            }}}
        })).unwrap()
    }

    fn rejects(topology: &Topology, code: &str) {
        let report = validate(topology);
        assert!(
            report.errors().any(|e| e.code == code
                && e.path
                    .as_deref()
                    .unwrap()
                    .starts_with("supply.clusters.cloud.")),
            "{report:?}"
        );
    }

    #[test]
    fn accepts_only_https_origins() {
        let mut t = topology();
        for gateway in [
            "https://gateway:443/",
            "https://[::1]:8443",
            "https://192.0.2.1",
            "https://gateway.example.test.",
        ] {
            t.supply.clusters["cloud"].gateway = gateway.into();
            assert!(validate(&t).is_ok(), "{gateway}");
        }
        for gateway in [
            "http://gateway",
            "https://",
            "https:///",
            "https://:443",
            "https://a@b",
            "https://g?x",
            "https://g#x",
            "https://g/.",
            "https://g/path",
            "https://g:0",
            "https://g:65536",
            "https://999.1.1.1",
            "https://[bad]",
            "https://a b",
            "https://127.0.0.1.",
        ] {
            t.supply.clusters["cloud"].gateway = gateway.into();
            rejects(&t, "supply.invalid_gateway");
        }
    }

    #[test]
    fn scopes_namespace_trust_to_cluster() {
        let mut t = topology();
        let mut other = t.supply.clusters["cloud"].clone();
        other.pools["cpu"].trust = ClusterTrust::CiTrusted;
        t.supply.clusters.insert("other".into(), other);
        let pools = &mut t.supply.clusters["cloud"].pools;
        pools.insert("second".into(), pools["cpu"].clone());
        assert!(validate(&t).is_ok());
        t.supply.clusters["cloud"].pools["second"].trust = ClusterTrust::CiPublic;
        rejects(&t, "supply.mixed_namespace_trust");
    }

    #[test]
    fn rejects_invalid_pool_declarations() {
        let mut t = topology();
        let base = serde_json::to_value(&t.supply.clusters["cloud"].pools["cpu"]).unwrap();
        for (code, patch) in [
            ("invalid_namespace", json!({"namespace":"a.b"})),
            ("invalid_pool_identity", json!({"system":" "})),
            (
                "invalid_device",
                json!({"features":["userns-nix-sandbox"],"deviceResources":{"userns-nix-sandbox":"example.org/device"}}),
            ),
            ("unknown_runner_pool", json!({"runnerPool":"missing"})),
            ("invalid_slot_capacity", json!({"slots":0})),
            (
                "duplicate_cluster_feature",
                json!({"features":["userns-nix-sandbox","userns-nix-sandbox"]}),
            ),
            ("missing_device", json!({"features":["kvm"]})),
            (
                "invalid_device",
                json!({"features":["kvm"],"deviceResources":{"kvm":" "}}),
            ),
            (
                "invalid_device",
                json!({"deviceResources":{"kvm":"devices.kubevirt.io/kvm"}}),
            ),
            (
                "invalid_device",
                json!({"features":["kvm"],"deviceResources":{"kvm":"k8s.io/kvm"}}),
            ),
            (
                "invalid_device",
                json!({"features":["kvm"],"deviceResources":{"kvm":"devices.k8s.io/kvm"}}),
            ),
            (
                "invalid_device",
                json!({"features":["kvm"],"deviceResources":{"kvm":"kubernetes.io/kvm"}}),
            ),
            (
                "invalid_device",
                json!({"features":["kvm"],"deviceResources":{"kvm":"devices.kubernetes.io/kvm"}}),
            ),
            (
                "multiple_gpu_vendors",
                json!({"features":["gpu-nvidia","gpu-amd"],"gpuMemoryMiB":1024,"deviceResources":{"gpu-amd":"amd.com/gpu","gpu-nvidia":"nvidia.com/gpu"}}),
            ),
            (
                "invalid_gpu_memory",
                json!({"features":["gpu-amd"],"deviceResources":{"gpu-amd":"amd.com/gpu"}}),
            ),
            (
                "invalid_gpu_memory",
                json!({"features":["gpu-amd"],"deviceResources":{"gpu-amd":"amd.com/gpu"},"gpuMemoryMiB":0}),
            ),
            ("invalid_gpu_memory", json!({"gpuMemoryMiB":1024})),
            (
                "public_device",
                json!({"trust":"ci-public","features":["kvm"],"deviceResources":{"kvm":"devices.kubevirt.io/kvm"}}),
            ),
            (
                "public_device",
                json!({"trust":"ci-public","features":["userns-nix-sandbox"],"deviceResources":{"userns-nix-sandbox":"example.org/device"}}),
            ),
        ] {
            let mut pool = base.clone();
            let Value::Object(fields) = patch else {
                unreachable!()
            };
            pool.as_object_mut().unwrap().extend(fields);
            t.supply.clusters["cloud"].pools["cpu"] = serde_json::from_value(pool).unwrap();
            rejects(&t, &format!("supply.{code}"));
        }
        let mut valid_pool = base;
        valid_pool["features"] = json!(["kvm"]);
        valid_pool["deviceResources"] = json!({"kvm": "mykubernetes.io/kvm"});
        t.supply.clusters["cloud"].pools["cpu"] = serde_json::from_value(valid_pool).unwrap();
        assert!(validate(&t).is_ok());
    }

    #[cfg(feature = "pkl")]
    async fn codefloe_topology() -> Topology {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/supply/codefloe-runner-topology.pkl");
        crate::load_topology(&path).await.unwrap()
    }

    #[cfg(feature = "pkl")]
    #[tokio::test]
    async fn restricts_runner_bindings_to_ci_pools() {
        let mut t = codefloe_topology().await;
        assert_eq!(
            t.supply.clusters["cloud"].pools["nix"].trust,
            ClusterTrust::CiTrusted
        );
        for trust in [ClusterTrust::CiTrusted, ClusterTrust::CiPublic] {
            t.supply.clusters["cloud"].pools["nix"].trust = trust;
            let report = validate(&t);
            assert!(report.is_ok(), "{report:?}");
            let matches = t
                .supply
                .cluster_pools_for_runner("codefloe.com", "canix-k8s-forgejo-v1");
            let [("cloud", "nix", pool)] = matches.as_slice() else {
                panic!("unexpected runner pools: {matches:?}");
            };
            assert_eq!(pool.namespace, "canix-forgejo-trusted");
            assert_eq!(pool.trust, trust);
        }
        for trust in [ClusterTrust::Dev, ClusterTrust::Inference] {
            t.supply.clusters["cloud"].pools["nix"].trust = trust;
            let report = validate(&t);
            assert!(
                report.errors().any(|e| e.code == "supply.runner_pool_trust"
                    && e.path.as_deref() == Some("supply.clusters.cloud.pools.nix.runnerPool")
                    && e.value.as_deref() == Some("codefloe-k8s-nix")),
                "{report:?}"
            );
        }
    }

    #[cfg(feature = "pkl")]
    #[tokio::test]
    async fn resolves_only_bound_runners_in_cluster_and_pool_order() {
        let mut supply = codefloe_topology().await.supply;
        let label = "canix-k8s-forgejo-v1";
        for (host, query) in [("other.test", label), ("codefloe.com", "other")] {
            assert_eq!(supply.cluster_pools_for_runner(host, query), []);
        }

        let other = supply.clusters["cloud"].clone();
        supply.clusters.insert("backup".into(), other);
        let pools = &mut supply.clusters["cloud"].pools;
        pools.insert("extra".into(), pools["nix"].clone());
        let mut unbound = pools["nix"].clone();
        unbound.runner_pool = None;
        pools.insert("unbound".into(), unbound);
        assert!(matches!(
            supply
                .cluster_pools_for_runner("codefloe.com", label)
                .as_slice(),
            [
                ("cloud", "nix", _),
                ("cloud", "extra", _),
                ("backup", "nix", _)
            ]
        ));

        supply.runner_pools.clear();
        assert_eq!(supply.cluster_pools_for_runner("codefloe.com", label), []);
    }

    #[cfg(feature = "pkl")]
    #[tokio::test]
    async fn decodes_cluster_and_legacy_supply() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/supply");
        let t = crate::load_topology(&fixtures.join("cluster-topology.pkl"))
            .await
            .unwrap();
        let pool = &t.supply.clusters["east"].pools["worker"];
        assert_eq!(pool.gpu_memory_mib, Some(16384));
        assert_eq!(
            pool.device_resources[&ClusterFeature::GpuNvidia],
            "nvidia.com/gpu"
        );
        assert_eq!(pool.runner_pool.as_deref(), Some("linux"));
        let old = crate::load_topology(&fixtures.join("budget-topology.pkl"))
            .await
            .unwrap();
        assert!(old.supply.clusters.is_empty());
    }
}
