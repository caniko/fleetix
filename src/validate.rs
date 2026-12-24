use crate::topology::{
    DEFAULT_DNS_PROVIDER, DnsPublication, EndpointBind, HttpAccess, HttpAction, IngressScope,
    LinkRole, PathMatch, ServiceLifecycle, ServiceSurfaces, Topology, VpnConnection,
    VpnPortForwarding,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;

mod cluster;
mod management;
mod publication;
mod service_profiles;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ValidationSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationIssue {
    pub severity: ValidationSeverity,
    pub code: String,
    pub path: Option<String>,
    pub value: Option<String>,
    pub message: String,
}

#[derive(Debug, Default, Serialize)]
pub struct ValidationReport {
    pub issues: Vec<ValidationIssue>,
}

impl ValidationReport {
    pub fn is_ok(&self) -> bool {
        self.issues
            .iter()
            .all(|issue| issue.severity != ValidationSeverity::Error)
    }

    pub fn issues(&self) -> impl Iterator<Item = &ValidationIssue> {
        self.issues.iter()
    }

    pub fn errors(&self) -> impl Iterator<Item = &ValidationIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == ValidationSeverity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &ValidationIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == ValidationSeverity::Warning)
    }

    pub(crate) fn error(
        &mut self,
        code: impl Into<String>,
        path: Option<String>,
        value: Option<String>,
        message: impl Into<String>,
    ) {
        self.issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: code.into(),
            path,
            value,
            message: message.into(),
        });
    }

    fn warning(
        &mut self,
        code: impl Into<String>,
        path: Option<String>,
        value: Option<String>,
        message: impl Into<String>,
    ) {
        self.issues.push(ValidationIssue {
            severity: ValidationSeverity::Warning,
            code: code.into(),
            path,
            value,
            message: message.into(),
        });
    }
}

/// Cross-reference validation of a Topology.
pub fn validate(topology: &Topology) -> ValidationReport {
    let mut report = ValidationReport::default();

    if topology.schema_version != 2 {
        report.error(
            "topology.unsupported_schema_version",
            Some("schemaVersion".into()),
            Some(topology.schema_version.to_string()),
            format!(
                "topology schemaVersion must be 2, got {}",
                topology.schema_version
            ),
        );
    }

    validate_identifiers(topology, &mut report);
    validate_domains(topology, &mut report);
    validate_host_hardware(topology, &mut report);
    management::validate(topology, &mut report);
    publication::validate(topology, &mut report);
    validate_vpn_profiles(topology, &mut report);
    validate_deployment(topology, &mut report);
    validate_service_surfaces(topology, &mut report);
    validate_local_access(topology, &mut report);
    validate_services(topology, &mut report);
    validate_supply(topology, &mut report);
    service_profiles::validate(topology, &mut report);

    // 1. Every link has at most one server
    for (link_name, link) in &topology.links {
        if link.port == 0 {
            report.error(
                "link.invalid_port",
                Some(format!("links.{link_name}.port")),
                Some("0".into()),
                format!("link '{link_name}' must use a non-zero port"),
            );
        }
        if parse_cidr(&link.subnet).is_none() {
            report.error(
                "link.invalid_subnet",
                Some(format!("links.{link_name}.subnet")),
                Some(link.subnet.clone()),
                format!("link '{link_name}' has invalid subnet '{}'", link.subnet),
            );
        }
        let servers: Vec<_> = topology
            .hosts
            .iter()
            .filter(|(_, host)| {
                host.links
                    .get(link_name)
                    .is_some_and(|b| b.role == LinkRole::Server)
            })
            .collect();

        if servers.is_empty() {
            report.warning(
                "link.no_server",
                Some(format!("links.{link_name}")),
                None,
                format!("link '{link_name}' has no server — this is fine for peer-to-peer links"),
            );
        } else if servers.len() > 1 {
            report.error(
                "link.multiple_servers",
                Some(format!("links.{link_name}")),
                Some(servers.len().to_string()),
                format!(
                    "link '{}' has {} servers — at most 1 allowed",
                    link_name,
                    servers.len()
                ),
            );
        }

        let mut addresses = HashSet::new();
        for (host_name, binding, base, is_device) in topology
            .hosts
            .iter()
            .filter_map(|(name, host)| {
                host.links.get(link_name).map(|binding| {
                    (
                        name,
                        binding,
                        format!("hosts.{name}.links.{link_name}"),
                        false,
                    )
                })
            })
            .chain(link.devices.iter().map(|(name, binding)| {
                (
                    name,
                    binding,
                    format!("links.{link_name}.devices.{name}"),
                    true,
                )
            }))
        {
            let participant = if is_device { "device" } else { "host" };
            if is_device && topology.hosts.contains_key(host_name) {
                report.error(
                    "link.device_name_collision",
                    Some(base.clone()),
                    Some(host_name.clone()),
                    format!("device '{host_name}' on link '{link_name}' collides with a host name"),
                );
            }
            if is_device && binding.role != LinkRole::Client {
                report.error(
                    "link.device_invalid_role",
                    Some(format!("{base}.role")),
                    None,
                    format!("device '{host_name}' on link '{link_name}' must be a client"),
                );
            }
            if is_device
                && binding
                    .public_key
                    .as_deref()
                    .is_none_or(|key| key.trim().is_empty())
            {
                report.error(
                    "link.device_missing_public_key",
                    Some(format!("{base}.publicKey")),
                    None,
                    format!("device '{host_name}' on link '{link_name}' must declare publicKey"),
                );
            }
            if !addresses.insert(binding.address.as_str()) {
                report.error(
                    "link.duplicate_address",
                    Some(format!("{base}.address")),
                    Some(binding.address.clone()),
                    format!(
                        "link '{link_name}' has duplicate address '{}' ({participant} '{host_name}')",
                        binding.address
                    ),
                );
            }
            if let Some((network, prefix)) = parse_cidr(&link.subnet) {
                match binding.address.parse::<IpAddr>() {
                    Ok(address) if address_in_subnet(address, network, prefix) => {}
                    Ok(_) => report.error(
                        "link.address_outside_subnet",
                        Some(format!("{base}.address")),
                        Some(binding.address.clone()),
                        format!(
                            "{participant} '{host_name}' address '{}' is outside link '{link_name}' subnet '{}'",
                            binding.address, link.subnet
                        ),
                    ),
                    Err(_) => report.error(
                        "link.invalid_address",
                        Some(format!("{base}.address")),
                        Some(binding.address.clone()),
                        format!(
                            "{participant} '{host_name}' on link '{link_name}' has invalid address '{}'",
                            binding.address
                        ),
                    ),
                }
            }
            if !is_device && binding.role == LinkRole::Server && binding.public_key.is_none() {
                report.error(
                    "link.server_missing_public_key",
                    Some(format!("hosts.{host_name}.links.{link_name}.publicKey")),
                    None,
                    format!("server '{host_name}' on link '{link_name}' must declare publicKey"),
                );
            }
        }
    }

    // Bindings must not introduce undeclared links.
    for (host_name, host) in &topology.hosts {
        for peer in &host.network.direct_link_peers {
            if !topology.hosts.contains_key(peer) {
                report.error(
                    "host.invalid_direct_peer",
                    Some(format!("hosts.{host_name}.network.directLinkPeers")),
                    Some(peer.clone()),
                    format!("host '{host_name}' references unknown direct-link peer '{peer}'"),
                );
            }
        }
        for link_name in host.links.keys() {
            if !topology.links.contains_key(link_name) {
                report.error(
                    "host.undeclared_link",
                    Some(format!("hosts.{host_name}.links.{link_name}")),
                    Some(link_name.clone()),
                    format!("host '{host_name}' has binding for undeclared link '{link_name}'"),
                );
            }
        }
    }

    // 2. Every rebuild.build_host references an existing host
    for (host_name, host) in &topology.hosts {
        if let Some(ref build_host) = host.rebuild.build_host {
            if !topology.hosts.contains_key(build_host) {
                report.error(
                    "host.invalid_build_host",
                    Some(format!("hosts.{host_name}.rebuild.buildHost")),
                    Some(build_host.clone()),
                    format!(
                        "host '{host_name}' has rebuild.buildHost '{build_host}' which does not exist in hosts"
                    ),
                );
            }
        }
    }

    // 3. Every dynamic host FQDN is in a declared managed zone. An empty
    // managed-zone list means the general zone list is authoritative.
    let validation_zones = if topology.domains.managed_zones.is_empty() {
        &topology.domains.zones
    } else {
        &topology.domains.managed_zones
    };
    for dynamic_host in &topology.domains.dynamic_hosts {
        if !valid_hostname(&dynamic_host.fqdn) {
            report.error(
                "dns.invalid_hostname",
                Some(format!("domains.dynamicHosts.{}.fqdn", dynamic_host.fqdn)),
                Some(dynamic_host.fqdn.clone()),
                format!(
                    "dynamic host '{}' is not a valid hostname",
                    dynamic_host.fqdn
                ),
            );
        }
        let in_managed = validation_zones
            .iter()
            .any(|zone| Topology::host_in_zone(&dynamic_host.fqdn, zone));
        if !in_managed && !validation_zones.is_empty() {
            report.warning(
                "dns.dynamic_host_outside_managed_zone",
                Some(format!("domains.dynamicHosts.{}.fqdn", dynamic_host.fqdn)),
                Some(dynamic_host.fqdn.clone()),
                format!(
                    "dynamic host '{}' is not in any managed zone",
                    dynamic_host.fqdn
                ),
            );
        }
        if let Some(explicit_zone) = &dynamic_host.zone {
            if !Topology::host_in_zone(&dynamic_host.fqdn, explicit_zone) {
                report.error(
                    "dns.dynamic_host_zone_mismatch",
                    Some(format!("domains.dynamicHosts.{}.zone", dynamic_host.fqdn)),
                    Some(explicit_zone.clone()),
                    format!(
                        "dynamic host '{}' declares zone '{}' but is not inside that zone",
                        dynamic_host.fqdn, explicit_zone
                    ),
                );
            }
            if !validation_zones.contains(explicit_zone) {
                report.error(
                    "dns.dynamic_host_undeclared_zone",
                    Some(format!("domains.dynamicHosts.{}.zone", dynamic_host.fqdn)),
                    Some(explicit_zone.clone()),
                    format!(
                        "dynamic host '{}' declares undeclared zone '{}'",
                        dynamic_host.fqdn, explicit_zone
                    ),
                );
            }
        }
    }

    for redirect in &topology.domains.redirects {
        if !valid_hostname(&redirect.from) {
            report.error(
                "redirect.invalid_source",
                Some(format!("domains.redirects.{}.from", redirect.from)),
                Some(redirect.from.clone()),
                format!(
                    "redirect source '{}' is not a valid hostname",
                    redirect.from
                ),
            );
        }
        if redirect.to.trim().is_empty() {
            report.error(
                "redirect.invalid_target",
                Some(format!("domains.redirects.{}.to", redirect.from)),
                Some(redirect.to.clone()),
                format!("redirect '{}' has an empty target", redirect.from),
            );
        }
        if !(300..=399).contains(&redirect.status) {
            report.error(
                "redirect.invalid_status",
                Some(format!("domains.redirects.{}.status", redirect.from)),
                Some(redirect.status.to_string()),
                format!(
                    "redirect '{}' has invalid status {} (expected 300..=399)",
                    redirect.from, redirect.status
                ),
            );
        }
    }

    // 4. Every link client has a public_key if it's not the only link participant
    for (link_name, _link) in &topology.links {
        let participant_count = topology
            .hosts
            .values()
            .filter(|h| h.links.contains_key(link_name))
            .count();
        if participant_count > 1 {
            for (host_name, host) in &topology.hosts {
                if let Some(binding) = host.links.get(link_name) {
                    if binding.role != LinkRole::Server && binding.public_key.is_none() {
                        report.warning(
                            "link.client_missing_public_key",
                            Some(format!("hosts.{host_name}.links.{link_name}.publicKey")),
                            None,
                            format!(
                                "host '{host_name}' on link '{link_name}' has no publicKey — WireGuard will not work"
                            ),
                        );
                    }
                }
            }
        }
    }

    report
}

fn validate_services(topology: &Topology, report: &mut ValidationReport) {
    for (name, endpoint) in &topology.services.endpoints {
        let base = format!("services.endpoints.{name}");
        if !topology.hosts.contains_key(&endpoint.target_host) {
            report.error(
                "endpoint.unknown_target_host",
                Some(format!("{base}.targetHost")),
                Some(endpoint.target_host.clone()),
                format!(
                    "endpoint '{name}' references unknown host '{}'",
                    endpoint.target_host
                ),
            );
        }
        if endpoint.port == 0 {
            report.error(
                "endpoint.invalid_port",
                Some(format!("{base}.port")),
                Some("0".into()),
                format!("endpoint '{name}' must use a non-zero port"),
            );
        }
        if endpoint.tls_server_name.is_some()
            && endpoint.transport != crate::topology::EndpointTransport::Https
        {
            report.error(
                "endpoint.sni_without_https",
                Some(format!("{base}.tlsServerName")),
                endpoint.tls_server_name.clone(),
                format!("endpoint '{name}' may set tlsServerName only for https transport"),
            );
        }
        if let Some(remote_name) = &endpoint.remote_via {
            if remote_name == name {
                report.error(
                    "endpoint.remote_via_self",
                    Some(format!("{base}.remoteVia")),
                    Some(remote_name.clone()),
                    format!("endpoint '{name}' cannot use itself as remoteVia"),
                );
            } else if let Some(remote) = topology.services.endpoints.get(remote_name) {
                if remote.bind != EndpointBind::Lan || !remote.transport.is_http() {
                    report.error(
                        "endpoint.invalid_remote_via",
                        Some(format!("{base}.remoteVia")),
                        Some(remote_name.clone()),
                        format!(
                            "endpoint '{name}' remoteVia '{remote_name}' must bind to lan with HTTP-capable transport"
                        ),
                    );
                }
            } else {
                report.error(
                    "endpoint.unknown_remote_via",
                    Some(format!("{base}.remoteVia")),
                    Some(remote_name.clone()),
                    format!("endpoint '{name}' references unknown remoteVia '{remote_name}'"),
                );
            }
        }
    }

    let mut hostnames = HashSet::new();
    for (name, site) in &topology.services.http_sites {
        let base = format!("services.httpSites.{name}");
        if !valid_hostname(&site.hostname) {
            report.error(
                "site.invalid_hostname",
                Some(format!("{base}.hostname")),
                Some(site.hostname.clone()),
                format!(
                    "HTTP site '{name}' has invalid hostname '{}'",
                    site.hostname
                ),
            );
        }
        if !hostnames.insert(site.hostname.as_str()) {
            report.error(
                "site.duplicate_hostname",
                Some(format!("{base}.hostname")),
                Some(site.hostname.clone()),
                format!(
                    "HTTP site hostname '{}' is declared more than once",
                    site.hostname
                ),
            );
        }
        let zone = topology.zone_for_host(&site.hostname);
        if site.dns_publication == DnsPublication::Managed && zone.is_none() {
            report.error(
                "site.managed_hostname_outside_zone",
                Some(format!("{base}.hostname")),
                Some(site.hostname.clone()),
                format!(
                    "managed HTTP site '{}' is outside declared DNS zones",
                    site.hostname
                ),
            );
        }
        if site.access.is_proxied() {
            let declared = topology.declared_zone_for_host(&site.hostname);
            // The managed CNAME can target a different zone than an external delegation.
            let managed = zone.filter(|&zone| {
                site.dns_publication == DnsPublication::Managed && Some(zone) != declared
            });
            for zone in declared.into_iter().chain(managed) {
                for id in topology.zone_provider_ids(zone) {
                    if topology
                        .domains
                        .dns_providers
                        .get(id)
                        .is_some_and(|p| !p.kind.supports_proxy())
                    {
                        report.error(
                            "site.unsupported_dns_proxy",
                            Some(format!("{base}.access")),
                            Some(id.into()),
                            format!("DNS provider '{id}' for zone '{zone}' does not support proxying HTTP site '{name}'"),
                        );
                    }
                }
            }
        }

        let ingress = topology.deployment.ingress_groups.get(&site.ingress);
        if let Some(ingress) = ingress {
            let expected = match site.access {
                HttpAccess::Vpn => IngressScope::Vpn,
                HttpAccess::Lan => IngressScope::Lan,
                HttpAccess::Proxied | HttpAccess::Cloudflare | HttpAccess::Direct => {
                    IngressScope::Public
                }
            };
            if ingress.scope != expected {
                report.error(
                    "site.ingress_scope_mismatch",
                    Some(format!("{base}.ingress")),
                    Some(site.ingress.clone()),
                    format!("HTTP site '{name}' access does not match ingress scope"),
                );
            }
        } else {
            report.error(
                "site.unknown_ingress",
                Some(format!("{base}.ingress")),
                Some(site.ingress.clone()),
                format!(
                    "HTTP site '{name}' references unknown ingress '{}'",
                    site.ingress
                ),
            );
        }
        if site.access == HttpAccess::Vpn && site.dns_publication == DnsPublication::Managed {
            report.error(
                "site.vpn_managed_dns",
                Some(format!("{base}.dnsPublication")),
                Some("managed".into()),
                format!("VPN HTTP site '{name}' cannot use managed public DNS"),
            );
        }
        // Managed CNAMEs target the public edge; LAN names get explicit records.
        if site.access == HttpAccess::Lan && site.dns_publication == DnsPublication::Managed {
            report.error(
                "site.lan_managed_dns",
                Some(format!("{base}.dnsPublication")),
                Some("managed".into()),
                format!("LAN HTTP site '{name}' cannot use managed public DNS"),
            );
        }

        validate_http_routes(topology, name, site, ingress, report);
    }
}

fn validate_http_routes(
    topology: &Topology,
    site_name: &str,
    site: &crate::topology::HttpSite,
    ingress: Option<&crate::topology::IngressGroup>,
    report: &mut ValidationReport,
) {
    let base = format!("services.httpSites.{site_name}.routes");
    if site.routes.is_empty() {
        report.error(
            "site.routes_empty",
            Some(base),
            None,
            format!("HTTP site '{site_name}' must declare at least one route"),
        );
        return;
    }

    let mut signatures = HashSet::new();
    let mut fallbacks = Vec::new();
    for (index, route) in site.routes.iter().enumerate() {
        let path = format!("{base}.{index}");
        if route.matcher.paths.is_empty() && route.matcher.absent_query_params.is_empty() {
            fallbacks.push(index);
        }

        let mut path_signature: Vec<_> = route
            .matcher
            .paths
            .iter()
            .map(|matcher| match matcher {
                PathMatch::Exact { value } => (0, value.clone()),
                PathMatch::Prefix { value } => (1, value.clone()),
            })
            .collect();
        path_signature.sort();
        let mut query_signature = route.matcher.absent_query_params.clone();
        query_signature.sort();
        if !signatures.insert((path_signature, query_signature)) {
            report.error(
                "site.route_duplicate_match",
                Some(format!("{path}.match")),
                None,
                format!("HTTP site '{site_name}' has duplicate route match signatures"),
            );
        }

        for (matcher_index, matcher) in route.matcher.paths.iter().enumerate() {
            if !matcher.value().starts_with('/') {
                report.error(
                    "site.route_path_not_absolute",
                    Some(format!("{path}.match.paths.{matcher_index}.value")),
                    Some(matcher.value().to_string()),
                    format!("HTTP site '{site_name}' route paths must be absolute"),
                );
            }
        }
        for (query_index, query) in route.matcher.absent_query_params.iter().enumerate() {
            if query.trim().is_empty() {
                report.error(
                    "site.route_empty_absent_query_param",
                    Some(format!("{path}.match.absentQueryParams.{query_index}")),
                    Some(query.clone()),
                    format!("HTTP site '{site_name}' absent query parameters must not be empty"),
                );
            }
        }
        if route
            .auth_policy
            .as_deref()
            .is_some_and(|policy| policy.trim().is_empty())
        {
            report.error(
                "site.route_empty_auth_policy",
                Some(format!("{path}.authPolicy")),
                route.auth_policy.clone(),
                format!("HTTP site '{site_name}' authPolicy must not be empty"),
            );
        }
        for header in route.response_headers.keys() {
            if header.trim().is_empty() {
                report.error(
                    "site.route_empty_response_header",
                    Some(format!("{path}.responseHeaders")),
                    Some(header.clone()),
                    format!("HTTP site '{site_name}' response header names must not be empty"),
                );
            }
        }

        match &route.action {
            HttpAction::Proxy {
                endpoint,
                fallback_endpoints,
                strip_prefix,
            } => {
                if let Some(strip_prefix) = strip_prefix {
                    if !strip_prefix.starts_with('/') {
                        report.error(
                            "site.route_strip_prefix_not_absolute",
                            Some(format!("{path}.action.stripPrefix")),
                            Some(strip_prefix.clone()),
                            format!("HTTP site '{site_name}' stripPrefix must be absolute"),
                        );
                    }
                }
                let candidates = std::iter::once((format!("{path}.action.endpoint"), endpoint))
                    .chain(fallback_endpoints.iter().enumerate().map(|(index, name)| {
                        (format!("{path}.action.fallbackEndpoints.{index}"), name)
                    }));
                let mut seen = HashSet::new();
                for (location, endpoint) in candidates {
                    if !seen.insert(endpoint.as_str()) {
                        report.error(
                            "site.route_duplicate_fallback_endpoint",
                            Some(location),
                            Some(endpoint.clone()),
                            format!(
                                "HTTP site '{site_name}' lists endpoint '{endpoint}' more than once"
                            ),
                        );
                        continue;
                    }
                    validate_proxy_endpoint(
                        topology, site_name, ingress, &location, endpoint, report,
                    );
                }
                // Caddy has one transport per reverse_proxy, so every upstream an
                // ingress host dials (after remoteVia substitution) must share it.
                // An unset tlsServerName sends the site hostname as SNI.
                let effective = |name: &str, host: &str| {
                    topology
                        .endpoint_for_ingress(name, host)
                        .map(|(_, dialed)| {
                            let sni = (dialed.transport
                                == crate::topology::EndpointTransport::Https)
                                .then(|| {
                                    dialed
                                        .tls_server_name
                                        .clone()
                                        .unwrap_or_else(|| site.hostname.clone())
                                });
                            (dialed.transport, sni)
                        })
                };
                let ingress_hosts: Vec<&String> =
                    ingress.iter().flat_map(|ingress| &ingress.hosts).collect();
                for (index, name) in fallback_endpoints.iter().enumerate() {
                    let mismatch = ingress_hosts.iter().any(|host| {
                        match (effective(endpoint, host), effective(name, host)) {
                            (Some(primary), Some(fallback)) => primary != fallback,
                            _ => false,
                        }
                    });
                    if mismatch {
                        report.error(
                            "site.route_fallback_transport_mismatch",
                            Some(format!("{path}.action.fallbackEndpoints.{index}")),
                            Some(name.clone()),
                            format!(
                                "HTTP site '{site_name}' fallback endpoint '{name}' must share transport and TLS server name with '{endpoint}' as dialed from every ingress host"
                            ),
                        );
                    }
                }
            }
            HttpAction::Files { root_ref, .. } if root_ref.trim().is_empty() => report.error(
                "site.route_empty_root_ref",
                Some(format!("{path}.action.rootRef")),
                Some(root_ref.clone()),
                format!("HTTP site '{site_name}' files rootRef must not be empty"),
            ),
            HttpAction::Redirect { to, status, .. } => {
                if to.trim().is_empty() {
                    report.error(
                        "site.route_empty_redirect",
                        Some(format!("{path}.action.to")),
                        Some(to.clone()),
                        format!("HTTP site '{site_name}' redirect target must not be empty"),
                    );
                }
                if !(300..=399).contains(status) {
                    report.error(
                        "site.route_invalid_redirect_status",
                        Some(format!("{path}.action.status")),
                        Some(status.to_string()),
                        format!("HTTP site '{site_name}' redirect status must be 300..=399"),
                    );
                }
            }
            HttpAction::Respond { status, .. } if !(100..=599).contains(status) => report.error(
                "site.route_invalid_response_status",
                Some(format!("{path}.action.status")),
                Some(status.to_string()),
                format!("HTTP site '{site_name}' response status must be 100..=599"),
            ),
            _ => {}
        }
    }

    if fallbacks.len() != 1 {
        report.error(
            "site.route_fallback_count",
            Some(base),
            Some(fallbacks.len().to_string()),
            format!("HTTP site '{site_name}' must declare exactly one fallback route"),
        );
    } else if fallbacks[0] + 1 != site.routes.len() {
        report.error(
            "site.route_fallback_not_last",
            Some(format!("{base}.{}", fallbacks[0])),
            None,
            format!("HTTP site '{site_name}' fallback route must be last"),
        );
    }
}

fn validate_proxy_endpoint(
    topology: &Topology,
    site_name: &str,
    ingress: Option<&crate::topology::IngressGroup>,
    location: &str,
    endpoint: &str,
    report: &mut ValidationReport,
) {
    let Some(target) = topology.services.endpoints.get(endpoint) else {
        report.error(
            "site.route_unknown_endpoint",
            Some(location.to_string()),
            Some(endpoint.to_string()),
            format!("HTTP site '{site_name}' references unknown endpoint '{endpoint}'"),
        );
        return;
    };
    if !target.transport.is_http() {
        report.error(
            "site.route_non_http_endpoint",
            Some(location.to_string()),
            Some(endpoint.to_string()),
            format!("HTTP site '{site_name}' cannot proxy to TCP endpoint '{endpoint}'"),
        );
    }
    if target.bind == EndpointBind::Loopback && target.remote_via.is_none() {
        for ingress_host in ingress.iter().flat_map(|ingress| &ingress.hosts) {
            if ingress_host != &target.target_host {
                report.error(
                    "site.route_unreachable_endpoint",
                    Some(location.to_string()),
                    Some(endpoint.to_string()),
                    format!(
                        "HTTP site '{site_name}' ingress host '{ingress_host}' cannot reach loopback endpoint '{endpoint}' without remoteVia"
                    ),
                );
            }
        }
    }
}

fn validate_supply(topology: &Topology, report: &mut ValidationReport) {
    let supply = &topology.supply;
    supply.validate_clusters(report);
    let services = supply
        .runner_pools
        .iter()
        .map(|(name, pool)| (format!("runnerPools.{name}"), &pool.service))
        .chain(
            supply
                .caches
                .iter()
                .map(|(name, cache)| (format!("caches.{name}"), &cache.service)),
        );
    for (path, service) in services {
        if let Some(service) = service
            .as_ref()
            .filter(|service| !topology.services.catalog.contains_key(*service))
        {
            report.error(
                "supply.unknown_service",
                Some(format!("supply.{path}.service")),
                Some(service.clone()),
                format!("supply.{path} references unknown service '{service}'"),
            );
        }
    }

    let mut labels = HashSet::new();
    for (name, pool) in &supply.runner_pools {
        for label in &pool.labels {
            if !labels.insert((pool.forge_host.as_str(), label.as_str())) {
                report.error(
                    "supply.duplicate_runner_label",
                    Some(format!("supply.runnerPools.{name}.labels")),
                    Some(label.clone()),
                    format!(
                        "runner label '{label}' on {} is declared more than once",
                        pool.forge_host
                    ),
                );
            }
        }
    }

    for (name, budget) in &supply.budgets {
        if budget.pools.is_empty() {
            report.error(
                "supply.empty_budget_pools",
                Some(format!("supply.budgets.{name}.pools")),
                None,
                format!("budget '{name}' names no runner pools"),
            );
        }
        for pool in &budget.pools {
            if !supply.runner_pools.contains_key(pool) {
                report.error(
                    "supply.unknown_budget_pool",
                    Some(format!("supply.budgets.{name}.pools")),
                    Some(pool.clone()),
                    format!("budget '{name}' references unknown runner pool '{pool}'"),
                );
            }
        }
    }
}

fn validate_deployment(topology: &Topology, report: &mut ValidationReport) {
    const AVAILABILITY_CLASSES: &[&str] = &["unknown", "always-on", "intermittent", "maintenance"];

    for (host_name, host) in &topology.hosts {
        if !host.availability_class.is_empty()
            && !AVAILABILITY_CLASSES.contains(&host.availability_class.as_str())
        {
            report.error(
                "host.invalid_availability_class",
                Some(format!("hosts.{host_name}.availabilityClass")),
                Some(host.availability_class.clone()),
                format!(
                    "host '{host_name}' uses unsupported availability class '{}'",
                    host.availability_class
                ),
            );
        }
    }

    for (name, group) in &topology.deployment.ingress_groups {
        if group.hosts.is_empty() {
            report.error(
                "ingress.empty_hosts",
                Some(format!("deployment.ingressGroups.{name}.hosts")),
                None,
                format!("ingress group '{name}' must contain at least one host"),
            );
        }
        for host in &group.hosts {
            if !topology.hosts.contains_key(host) {
                report.error(
                    "ingress.unknown_host",
                    Some(format!("deployment.ingressGroups.{name}.hosts")),
                    Some(host.clone()),
                    format!("ingress group '{name}' references unknown host '{host}'"),
                );
            }
        }
    }

    let declared_services: HashSet<&str> = topology
        .services
        .endpoints
        .keys()
        .chain(topology.services.http_sites.keys())
        .map(String::as_str)
        .collect();

    let intents = &topology.deployment.service_intents;
    let mut intent_indices = HashMap::new();
    for (index, intent) in intents.iter().enumerate() {
        if intent.name.trim().is_empty() {
            report.error(
                "deployment.empty_intent_name",
                Some(format!("deployment.serviceIntents[{index}].name")),
                Some(intent.name.clone()),
                "service intent names must not be empty",
            );
        }
        if intent_indices.insert(intent.name.clone(), index).is_some() {
            report.error(
                "deployment.duplicate_intent",
                Some(format!("deployment.serviceIntents[{index}].name")),
                Some(intent.name.clone()),
                format!(
                    "service intent '{}' is declared more than once",
                    intent.name
                ),
            );
        }
        if let Some(service_name) = &intent.service_name {
            if !declared_services.contains(service_name.as_str()) {
                report.error(
                    "deployment.unknown_service",
                    Some(format!("deployment.serviceIntents[{index}].serviceName")),
                    Some(service_name.clone()),
                    format!(
                        "service intent '{}' references unknown service '{}',",
                        intent.name, service_name
                    ),
                );
            }
        }
        if let Some(availability) = &intent.required_availability {
            if !AVAILABILITY_CLASSES.contains(&availability.as_str()) {
                report.error(
                    "deployment.invalid_required_availability",
                    Some(format!(
                        "deployment.serviceIntents[{index}].requiredAvailability"
                    )),
                    Some(availability.clone()),
                    format!(
                        "service intent '{}' uses unsupported required availability '{}'",
                        intent.name, availability
                    ),
                );
            }
        }
        for (field, hosts) in [
            ("requiredHosts", &intent.required_hosts),
            ("preferredHosts", &intent.preferred_hosts),
        ] {
            for host_name in hosts {
                if !topology.hosts.contains_key(host_name) {
                    report.error(
                        "deployment.unknown_host",
                        Some(format!("deployment.serviceIntents[{index}].{field}")),
                        Some(host_name.clone()),
                        format!(
                            "service intent '{}' references unknown host '{}'",
                            intent.name, host_name
                        ),
                    );
                }
            }
        }
        if intent.health.required && intent.health.endpoint.as_deref().is_none_or(str::is_empty) {
            report.error(
                "deployment.health_endpoint_required",
                Some(format!(
                    "deployment.serviceIntents[{index}].health.endpoint"
                )),
                None,
                format!(
                    "service intent '{}' requires a health endpoint when health.required is true",
                    intent.name
                ),
            );
        }
    }

    let mut dependents = vec![Vec::new(); intents.len()];
    let mut indegree = vec![0usize; intents.len()];
    for (index, intent) in intents.iter().enumerate() {
        for dependency in &intent.depends_on {
            let Some(&dependency_index) = intent_indices.get(dependency) else {
                report.error(
                    "deployment.unknown_dependency",
                    Some(format!("deployment.serviceIntents[{index}].dependsOn")),
                    Some(dependency.clone()),
                    format!(
                        "service intent '{}' depends on unknown intent '{}'",
                        intent.name, dependency
                    ),
                );
                continue;
            };
            if dependency_index == index {
                report.error(
                    "deployment.self_dependency",
                    Some(format!("deployment.serviceIntents[{index}].dependsOn")),
                    Some(dependency.clone()),
                    format!("service intent '{}' cannot depend on itself", intent.name),
                );
                continue;
            }
            dependents[dependency_index].push(index);
            indegree[index] += 1;
        }
    }

    let mut ready = VecDeque::new();
    for (index, degree) in indegree.iter().enumerate() {
        if *degree == 0 {
            ready.push_back(index);
        }
    }
    let mut processed = 0;
    while let Some(index) = ready.pop_front() {
        processed += 1;
        for dependent in &dependents[index] {
            indegree[*dependent] -= 1;
            if indegree[*dependent] == 0 {
                ready.push_back(*dependent);
            }
        }
    }
    if processed != intents.len() {
        report.error(
            "deployment.dependency_cycle",
            Some("deployment.serviceIntents".to_string()),
            None,
            "service intent dependencies must form an acyclic graph",
        );
    }
}

fn validate_service_surfaces(topology: &Topology, report: &mut ValidationReport) {
    for (host_name, host) in &topology.hosts {
        let Some(surfaces) = &host.service_surfaces else {
            continue;
        };
        let base = format!("hosts.{host_name}.serviceSurfaces");

        if surfaces.services.is_empty() {
            report.error(
                "host.empty_service_surfaces",
                Some(format!("{base}.services")),
                None,
                format!("host '{host_name}' serviceSurfaces must list at least one service"),
            );
        }
        let mut seen = HashSet::new();
        for service in &surfaces.services {
            if !seen.insert(service.as_str()) {
                report.error(
                    "host.duplicate_service_surface",
                    Some(format!("{base}.services")),
                    Some(service.clone()),
                    format!("host '{host_name}' serviceSurfaces lists '{service}' more than once"),
                );
            }
            if service.trim().is_empty() {
                report.error(
                    "host.empty_service_surface_id",
                    Some(format!("{base}.services")),
                    None,
                    format!("host '{host_name}' serviceSurfaces service IDs must not be empty"),
                );
                continue;
            }
            match topology.services.catalog.get(service) {
                None => report.error(
                    "host.unknown_service_surface",
                    Some(format!("{base}.services")),
                    Some(service.clone()),
                    format!(
                        "host '{host_name}' serviceSurfaces references unknown service '{service}'"
                    ),
                ),
                Some(profile)
                    if !matches!(
                        profile.lifecycle,
                        ServiceLifecycle::Active | ServiceLifecycle::OnDemand
                    ) =>
                {
                    report.error(
                        "host.inactive_service_surface",
                        Some(format!("{base}.services")),
                        Some(service.clone()),
                        format!(
                            "host '{host_name}' serviceSurfaces references {:?} service '{service}'; only active or on-demand services may run",
                            profile.lifecycle
                        ),
                    );
                }
                Some(_) => {}
            }
        }

        for (field, container) in [
            ("devContainer", &surfaces.dev_container),
            ("prodContainer", &surfaces.prod_container),
        ] {
            if !ServiceSurfaces::valid_container_name(container) {
                report.error(
                    "host.invalid_service_container",
                    Some(format!("{base}.{field}")),
                    Some(container.clone()),
                    format!(
                        "host '{host_name}' serviceSurfaces.{field} '{container}' must match [a-z][a-z0-9-]* and be at most 12 characters"
                    ),
                );
            }
        }
        if surfaces.dev_container == surfaces.prod_container {
            report.error(
                "host.same_service_containers",
                Some(format!("{base}.prodContainer")),
                Some(surfaces.prod_container.clone()),
                format!(
                    "host '{host_name}' serviceSurfaces devContainer and prodContainer must differ"
                ),
            );
        }
    }
}

fn validate_local_access(topology: &Topology, report: &mut ValidationReport) {
    // (client, destination, proto, port) must be claimed by at most one policy.
    let mut claimed: HashSet<(String, String, String, u16)> = HashSet::new();
    for (name, policy) in &topology.deployment.local_access {
        let base = format!("deployment.localAccess.{name}");
        if name.trim().is_empty() {
            report.error(
                "local_access.empty_name",
                Some("deployment.localAccess".into()),
                Some(name.clone()),
                "local-access policy names must not be empty",
            );
        }
        if policy.clients.is_empty() {
            report.error(
                "local_access.empty_clients",
                Some(format!("{base}.clients")),
                None,
                format!("local-access policy '{name}' must list at least one client host"),
            );
        }
        let mut seen_clients = HashSet::new();
        for client in &policy.clients {
            if !seen_clients.insert(client) {
                report.error(
                    "local_access.duplicate_client",
                    Some(format!("{base}.clients")),
                    Some(client.clone()),
                    format!("local-access policy '{name}' lists client '{client}' more than once"),
                );
            }
            if !topology.hosts.contains_key(client) {
                report.error(
                    "local_access.unknown_client",
                    Some(format!("{base}.clients")),
                    Some(client.clone()),
                    format!(
                        "local-access policy '{name}' references unknown client host '{client}'"
                    ),
                );
            }
            if client == &policy.target_host {
                report.error(
                    "local_access.client_is_target",
                    Some(format!("{base}.clients")),
                    Some(client.clone()),
                    format!("local-access policy '{name}' must not list its target as a client"),
                );
            }
        }
        let Some(target) = topology.hosts.get(&policy.target_host) else {
            report.error(
                "local_access.unknown_target",
                Some(format!("{base}.targetHost")),
                Some(policy.target_host.clone()),
                format!(
                    "local-access policy '{name}' references unknown target host '{}'",
                    policy.target_host
                ),
            );
            continue;
        };
        for (field, link_name) in [
            ("preferredLink", &policy.preferred_link),
            ("fallbackLink", &policy.fallback_link),
        ] {
            if !topology.links.contains_key(link_name) {
                report.error(
                    "local_access.unknown_link",
                    Some(format!("{base}.{field}")),
                    Some(link_name.clone()),
                    format!("local-access policy '{name}' references unknown link '{link_name}'"),
                );
            }
        }
        if policy.preferred_link == policy.fallback_link {
            report.error(
                "local_access.same_links",
                Some(format!("{base}.preferredLink")),
                Some(policy.preferred_link.clone()),
                format!(
                    "local-access policy '{name}' must use different preferred and fallback links"
                ),
            );
        }
        // Default destination is the target's fallback-link address.
        let destination = match &policy.destination {
            Some(destination) => {
                if destination.parse::<IpAddr>().is_err() {
                    report.error(
                        "local_access.invalid_destination",
                        Some(format!("{base}.destination")),
                        Some(destination.clone()),
                        format!(
                            "local-access policy '{name}' destination must be a literal IP address"
                        ),
                    );
                }
                destination.clone()
            }
            None => {
                if let Some(binding) = target.links.get(&policy.fallback_link) {
                    binding.address.clone()
                } else {
                    report.error(
                        "local_access.target_missing_fallback_binding",
                        Some(format!("{base}.fallbackLink")),
                        Some(policy.fallback_link.clone()),
                        format!(
                            "local-access policy '{name}' target '{}' has no '{}' link binding",
                            policy.target_host, policy.fallback_link
                        ),
                    );
                    continue;
                }
            }
        };
        if policy.tcp_ports.is_empty() && policy.udp_ports.is_empty() {
            report.error(
                "local_access.empty_ports",
                Some(base.clone()),
                None,
                format!("local-access policy '{name}' must select at least one TCP or UDP port"),
            );
        }
        for (proto, ports) in [("tcp", &policy.tcp_ports), ("udp", &policy.udp_ports)] {
            let mut seen_ports = HashSet::new();
            for port in ports {
                if *port == 0 {
                    report.error(
                        "local_access.invalid_port",
                        Some(format!("{base}.{proto}Ports")),
                        Some(port.to_string()),
                        format!("local-access policy '{name}' ports must be non-zero"),
                    );
                }
                if !seen_ports.insert(port) {
                    report.error(
                        "local_access.duplicate_port",
                        Some(format!("{base}.{proto}Ports")),
                        Some(port.to_string()),
                        format!(
                            "local-access policy '{name}' lists {proto} port {port} more than once"
                        ),
                    );
                }
                for client in &policy.clients {
                    let claim = (
                        client.clone(),
                        destination.clone(),
                        proto.to_string(),
                        *port,
                    );
                    if !claimed.insert(claim) {
                        report.error(
                            "local_access.overlapping_policy",
                            Some(format!("{base}.{proto}Ports")),
                            Some(port.to_string()),
                            format!(
                                "local-access policy '{name}' overlaps another policy for client '{client}' {proto}/{port} to {destination}"
                            ),
                        );
                    }
                }
            }
        }
        if target.network.lan_ip.is_none() {
            report.warning(
                "local_access.target_missing_lan_ip",
                Some(format!("{base}.preferredLink")),
                None,
                format!(
                    "local-access policy '{name}' target '{}' has no LAN IP; on-link verification may fail",
                    policy.target_host
                ),
            );
        }
    }
}

fn validate_identifiers(topology: &Topology, report: &mut ValidationReport) {
    let mut aliases = HashSet::new();
    for (host_name, host) in &topology.hosts {
        if host_name.trim().is_empty() || host_name.contains('.') || host_name.contains('/') {
            report.error(
                "host.invalid_name",
                Some(format!("hosts.{host_name}")),
                Some(host_name.clone()),
                format!("host identifier '{host_name}' is invalid"),
            );
        }
        if host.system.trim().is_empty() {
            report.error(
                "host.invalid_system",
                Some(format!("hosts.{host_name}.system")),
                None,
                format!("host '{host_name}' must declare system"),
            );
        }
        for alias in &host.host_names {
            if !valid_hostname(alias) && alias != host_name {
                report.error(
                    "host.invalid_alias",
                    Some(format!("hosts.{host_name}.hostNames")),
                    Some(alias.clone()),
                    format!("host '{host_name}' has invalid alias '{alias}'"),
                );
            }
            if !aliases.insert(alias) {
                report.error(
                    "host.duplicate_alias",
                    Some(format!("hosts.{host_name}.hostNames")),
                    Some(alias.clone()),
                    format!("host alias '{alias}' is declared more than once"),
                );
            }
        }
    }
    let mut zones = HashSet::new();
    for zone in topology
        .domains
        .zones
        .iter()
        .chain(topology.domains.managed_zones.iter())
    {
        if !valid_hostname(zone) {
            report.error(
                "dns.invalid_zone",
                Some("domains.zones".into()),
                Some(zone.clone()),
                format!("zone '{zone}' is not a valid hostname"),
            );
        }
        if !zones.insert(zone) {
            report.error(
                "dns.duplicate_zone",
                Some("domains.zones".into()),
                Some(zone.clone()),
                format!("zone '{zone}' is declared more than once"),
            );
        }
    }
}

fn validate_domains(topology: &Topology, report: &mut ValidationReport) {
    for zone in &topology.domains.managed_zones {
        if !topology.domains.zones.contains(zone) {
            report.error(
                "dns.managed_zone_undeclared",
                Some("domains.managedZones".into()),
                Some(zone.clone()),
                format!("managed zone '{zone}' is not in domains.zones"),
            );
        }
    }
    for (index, zone) in topology.domains.dns_zones.iter().enumerate() {
        for (field, id) in [("provider", zone.provider.as_str())]
            .into_iter()
            .chain(zone.migrate_to.as_deref().map(|id| ("migrateTo", id)))
        {
            if !topology.domains.dns_providers.contains_key(id) {
                report.error(
                    "dns.unknown_provider",
                    Some(format!("domains.dnsZones.{index}.{field}")),
                    Some(id.into()),
                    format!(
                        "DNS zone '{}' references unknown provider '{id}'",
                        zone.name
                    ),
                );
            }
        }
    }
    if !topology
        .domains
        .dns_providers
        .contains_key(DEFAULT_DNS_PROVIDER)
    {
        for zone in &topology.domains.zones {
            if !topology
                .domains
                .dns_zones
                .iter()
                .any(|entry| &entry.name == zone)
            {
                report.error(
                    "dns.unknown_provider",
                    Some("domains.zones".into()),
                    Some(DEFAULT_DNS_PROVIDER.into()),
                    format!("DNS zone '{zone}' defaults to an undeclared Cloudflare provider"),
                );
            }
        }
    }
    let mut fqdns = HashSet::new();
    for host in &topology.domains.dynamic_hosts {
        if !fqdns.insert(&host.fqdn) {
            report.error(
                "dns.duplicate_dynamic_host",
                Some("domains.dynamicHosts".into()),
                Some(host.fqdn.clone()),
                format!("dynamic host '{}' is declared more than once", host.fqdn),
            );
        }
    }
    for site in &topology.domains.pages_sites {
        if !valid_hostname(&site.subdomain) {
            report.error(
                "pages.invalid_subdomain",
                Some("domains.pagesSites".into()),
                Some(site.subdomain.clone()),
                format!("Pages relative hostname '{}' is invalid", site.subdomain),
            );
        }
        if !valid_hostname(&site.cname_target) {
            report.error(
                "pages.invalid_cname_target",
                Some("domains.pagesSites".into()),
                Some(site.cname_target.clone()),
                format!("Pages CNAME target '{}' is invalid", site.cname_target),
            );
        }
        if !site.repository.contains('/') {
            report.error(
                "pages.invalid_repository",
                Some("domains.pagesSites".into()),
                Some(site.repository.clone()),
                format!(
                    "Pages repository '{}' must be owner/repository",
                    site.repository
                ),
            );
        }
    }
}

fn valid_gpu_vendor(vendor: &str) -> bool {
    matches!(vendor, "amd" | "intel" | "nvidia")
}

fn validate_host_hardware(topology: &Topology, report: &mut ValidationReport) {
    for (host_name, host) in &topology.hosts {
        for (field, value) in [
            ("dataRoot", host.storage.data_root.as_deref()),
            (
                "projectStateRoot",
                host.storage.project_state_root.as_deref(),
            ),
            ("flakeRoot", host.storage.flake_root.as_deref()),
        ] {
            if let Some(value) = value {
                if !Path::new(value).is_absolute() {
                    report.error(
                        "host.relative_storage_path",
                        Some(format!("hosts.{host_name}.storage.{field}")),
                        Some(value.to_string()),
                        format!("host '{host_name}' storage.{field} must be an absolute path"),
                    );
                }
            }
        }

        for (field, vendor) in [
            ("igpu", host.gpu.igpu.as_deref()),
            ("dgpu", host.gpu.dgpu.as_deref()),
        ] {
            if let Some(vendor) = vendor {
                if !valid_gpu_vendor(vendor) {
                    report.error(
                        "host.invalid_gpu_inventory_vendor",
                        Some(format!("hosts.{host_name}.gpu.{field}")),
                        Some(vendor.to_string()),
                        format!(
                            "host '{host_name}' GPU inventory vendor '{vendor}' is unsupported"
                        ),
                    );
                }
            }
        }

        if let Some(compute) = &host.gpu.compute {
            let primary = host.gpu.dgpu.as_deref().or(host.gpu.igpu.as_deref());
            if primary != Some(compute.backend.vendor()) {
                report.error(
                    "host.incompatible_gpu_compute",
                    Some(format!("hosts.{host_name}.gpu.compute.backend")),
                    Some(format!("{:?}", compute.backend)),
                    format!("host '{host_name}' compute backend requires a {} primary GPU, found {primary:?}", compute.backend.vendor()),
                );
            }
        }

        if let Some(render) = &host.gpu.render {
            let valid = crate::gpu::pci_selector(&render.render_node).is_some();
            if !valid {
                report.error("host.invalid_gpu_render_node",
                    Some(format!("hosts.{host_name}.gpu.render.renderNode")), Some(render.render_node.clone()),
                    format!("host '{host_name}' GPU render route requires a stable /dev/dri/by-path/pci-...-render alias"));
            }
        }

        if let Some(media) = &host.gpu.media {
            if !valid_gpu_vendor(&media.vendor) {
                report.error(
                    "host.invalid_gpu_media_vendor",
                    Some(format!("hosts.{host_name}.gpu.media.vendor")),
                    Some(media.vendor.clone()),
                    format!(
                        "host '{host_name}' GPU media vendor '{}' is unsupported",
                        media.vendor
                    ),
                );
            } else if host.gpu.igpu.as_deref() != Some(media.vendor.as_str())
                && host.gpu.dgpu.as_deref() != Some(media.vendor.as_str())
            {
                report.error(
                    "host.uninventoried_gpu_media_vendor",
                    Some(format!("hosts.{host_name}.gpu.media.vendor")),
                    Some(media.vendor.clone()),
                    format!(
                        "host '{host_name}' GPU media vendor '{}' is absent from its inventory",
                        media.vendor
                    ),
                );
            }
            if crate::gpu::pci_selector(&media.render_node).is_none() {
                report.error(
                    "host.invalid_gpu_media_render_node",
                    Some(format!("hosts.{host_name}.gpu.media.renderNode")),
                    Some(media.render_node.clone()),
                    format!("host '{host_name}' GPU media renderNode must be a stable PCI render-node alias"),
                );
            }
            if media.libva_driver.trim().is_empty() {
                report.error(
                    "host.empty_gpu_media_driver",
                    Some(format!("hosts.{host_name}.gpu.media.libvaDriver")),
                    Some(media.libva_driver.clone()),
                    format!("host '{host_name}' GPU media libvaDriver must not be empty"),
                );
            }
        }

        let host_devices: Vec<String> = [
            host.gpu.render.as_ref().map(|r| r.render_node.as_str()),
            host.gpu.media.as_ref().map(|m| m.render_node.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter_map(crate::gpu::render_node_address)
        .map(str::to_ascii_lowercase)
        .collect();
        let mut seen = HashSet::new();
        for (name, entry) in &host.gpu.passthrough {
            let path = format!("hosts.{host_name}.gpu.passthrough.{name}");
            let lower_hex = |s: &str| !s.bytes().any(|c| c.is_ascii_uppercase());
            let id_valid = entry.id.len() == 9
                && entry.id.as_bytes()[4] == b':'
                && entry
                    .id
                    .bytes()
                    .enumerate()
                    .all(|(i, c)| i == 4 || c.is_ascii_hexdigit());
            let name_valid = name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
            if !name_valid
                || !crate::gpu::pci_address(&entry.address)
                || !id_valid
                || !lower_hex(&entry.address)
                || !lower_hex(&entry.id)
                || !valid_gpu_vendor(&entry.vendor)
            {
                report.error(
                    "host.invalid_gpu_passthrough",
                    Some(path),
                    Some(entry.address.clone()),
                    format!("host '{host_name}' GPU passthrough '{name}' needs a [a-z][a-z0-9-]* name, lower-case PCI address and vendor:device ID, and a known vendor"),
                );
            } else if host_devices.contains(&entry.address) {
                report.error(
                    "host.gpu_passthrough_is_host_device",
                    Some(path),
                    Some(entry.address.clone()),
                    format!("host '{host_name}' GPU passthrough '{name}' is the host's render or media device"),
                );
            } else if !seen.insert(entry.address.as_str()) {
                report.error(
                    "host.duplicate_gpu_passthrough",
                    Some(path),
                    Some(entry.address.clone()),
                    format!(
                        "host '{host_name}' GPU passthrough address {} is declared twice",
                        entry.address
                    ),
                );
            }
        }
    }
}

fn validate_vpn_profiles(topology: &Topology, report: &mut ValidationReport) {
    for (host_name, host) in &topology.hosts {
        for (profile_name, profile) in &host.vpn_profiles {
            let base = format!("hosts.{host_name}.vpnProfiles.{profile_name}");
            if profile.provider.trim().is_empty() {
                report.error(
                    "vpn.empty_provider",
                    Some(format!("{base}.provider")),
                    Some(profile.provider.clone()),
                    format!(
                        "VPN profile '{profile_name}' on host '{host_name}' must declare provider"
                    ),
                );
            }
            if let Some(owner) = &profile.owner {
                if !host.users.contains_key(owner) {
                    report.error(
                        "vpn.unknown_owner",
                        Some(format!("{base}.owner")),
                        Some(owner.clone()),
                        format!(
                            "VPN profile '{profile_name}' on host '{host_name}' references unknown user '{owner}'"
                        ),
                    );
                }
            }
            for (index, server) in profile.dns_servers.iter().enumerate() {
                if server.parse::<IpAddr>().is_err() {
                    report.error(
                        "vpn.invalid_dns_server",
                        Some(format!("{base}.dnsServers.{index}")),
                        Some(server.clone()),
                        format!("VPN profile '{profile_name}' has invalid DNS server '{server}'"),
                    );
                }
            }
            if profile.dns_servers.is_empty() {
                report.error(
                    "vpn.empty_dns_servers",
                    Some(format!("{base}.dnsServers")),
                    None,
                    format!("VPN profile '{profile_name}' must declare at least one DNS server"),
                );
            }

            match &profile.connection {
                VpnConnection::WireGuard(connection) => {
                    if connection.addresses.is_empty() {
                        report.error(
                            "vpn.empty_addresses",
                            Some(format!("{base}.connection.addresses")),
                            None,
                            format!(
                                "VPN profile '{profile_name}' must declare at least one address"
                            ),
                        );
                    }
                    for (index, address) in connection.addresses.iter().enumerate() {
                        if parse_cidr(address).is_none() {
                            report.error(
                                "vpn.invalid_address",
                                Some(format!("{base}.connection.addresses.{index}")),
                                Some(address.clone()),
                                format!(
                                    "VPN profile '{profile_name}' has invalid address '{address}'"
                                ),
                            );
                        }
                    }
                    if connection.private_key_ref.trim().is_empty() {
                        report.error(
                            "vpn.empty_private_key_ref",
                            Some(format!("{base}.connection.privateKeyRef")),
                            Some(connection.private_key_ref.clone()),
                            format!("VPN profile '{profile_name}' privateKeyRef must not be empty"),
                        );
                    }
                    if connection.peers.is_empty() {
                        report.error(
                            "vpn.empty_peers",
                            Some(format!("{base}.connection.peers")),
                            None,
                            format!("VPN profile '{profile_name}' must declare at least one peer"),
                        );
                    }
                    for (index, peer) in connection.peers.iter().enumerate() {
                        let peer_base = format!("{base}.connection.peers.{index}");
                        for (field, value) in [
                            ("publicKey", &peer.public_key),
                            ("endpoint", &peer.endpoint),
                        ] {
                            if value.trim().is_empty() {
                                report.error(
                                    "vpn.empty_peer_field",
                                    Some(format!("{peer_base}.{field}")),
                                    Some(value.clone()),
                                    format!("VPN profile '{profile_name}' peer {field} must not be empty"),
                                );
                            }
                        }
                        if !peer.endpoint.trim().is_empty()
                            && !peer
                                .endpoint
                                .parse::<SocketAddr>()
                                .is_ok_and(|endpoint| endpoint.port() != 0)
                        {
                            report.error(
                                "vpn.invalid_peer_endpoint",
                                Some(format!("{peer_base}.endpoint")),
                                Some(peer.endpoint.clone()),
                                format!(
                                    "VPN profile '{profile_name}' peer endpoint must be a literal IP address and port"
                                ),
                            );
                        }
                        if peer.allowed_ips.is_empty() {
                            report.error(
                                "vpn.empty_allowed_ips",
                                Some(format!("{peer_base}.allowedIps")),
                                None,
                                format!(
                                    "VPN profile '{profile_name}' peer must declare allowedIps"
                                ),
                            );
                        }
                        for (allowed_index, allowed) in peer.allowed_ips.iter().enumerate() {
                            if parse_cidr(allowed).is_none() {
                                report.error(
                                    "vpn.invalid_allowed_ip",
                                    Some(format!("{peer_base}.allowedIps.{allowed_index}")),
                                    Some(allowed.clone()),
                                    format!(
                                        "VPN profile '{profile_name}' peer has invalid allowed IP '{allowed}'"
                                    ),
                                );
                            }
                        }
                    }
                }
            }

            if let Some(VpnPortForwarding::NatPmp(forwarding)) = &profile.port_forwarding {
                if forwarding.gateway.parse::<Ipv4Addr>().is_err() {
                    report.error(
                        "vpn.invalid_port_forwarding_gateway",
                        Some(format!("{base}.portForwarding.gateway")),
                        Some(forwarding.gateway.clone()),
                        format!(
                            "VPN profile '{profile_name}' has invalid port-forwarding gateway '{}'",
                            forwarding.gateway
                        ),
                    );
                }
            }
        }
    }
}

fn valid_hostname(value: &str) -> bool {
    if value.len() > 253 {
        return false;
    }
    value.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    })
}

pub(crate) fn parse_cidr(cidr: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = cidr.split_once('/')?;
    let address = address.parse::<IpAddr>().ok()?;
    let prefix = prefix.parse::<u8>().ok()?;
    let max = match address {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    (prefix <= max).then_some((address, prefix))
}

fn address_in_subnet(address: IpAddr, network: IpAddr, prefix: u8) -> bool {
    match (address, network) {
        (IpAddr::V4(address), IpAddr::V4(network)) => {
            let address = u32::from(address);
            let network = u32::from(network);
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            address & mask == network & mask
        }
        (IpAddr::V6(address), IpAddr::V6(network)) => {
            let address = u128::from(address);
            let network = u128::from(network);
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - prefix)
            };
            address & mask == network & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::{
        Deployment, DnsPublication, Domains, DynamicHost, Endpoint, EndpointBind,
        EndpointTransport, HealthIntent, Host, HttpAccess, HttpAction, HttpMatch, HttpRoute,
        HttpSite, IngressGroup, PagesSite, ServiceIntent, Services, Supply, Trust,
    };
    use indexmap::IndexMap;
    use serde_json::json;

    #[test]
    fn hostname_and_cidr_boundaries() {
        for name in ["", ".", ".example", "example.", "a..b", "-a", "a-", "a_b"] {
            assert!(!valid_hostname(name), "{name:?}");
        }
        assert!(valid_hostname("a.example"));
        assert!(valid_hostname(&"a".repeat(63)));
        assert!(!valid_hostname(&"a".repeat(64)));
        let longest = format!("{}.com", vec!["a".repeat(62); 4].join("."));
        assert!(!valid_hostname(&longest));
        assert!(valid_hostname(&longest[..253]));

        for (cidr, prefix) in [
            ("192.0.2.1/0", 0),
            ("192.0.2.1/32", 32),
            ("::/0", 0),
            ("::1/128", 128),
        ] {
            assert_eq!(parse_cidr(cidr).unwrap().1, prefix);
        }
        for cidr in [
            "192.0.2.1/33",
            "::1/129",
            "::1/256",
            "invalid/24",
            "::1",
            "::1/",
            "::1/64/64",
        ] {
            assert!(parse_cidr(cidr).is_none(), "{cidr}");
        }
    }

    #[test]
    fn validates_dynamic_hosts_against_label_boundaries() {
        let topology = Topology {
            schema_version: 2,
            access: None,
            supply: Supply::default(),
            links: IndexMap::new(),
            hosts: IndexMap::new(),
            domains: Domains {
                zones: vec!["example.test".to_string()],
                dynamic_hosts: vec![
                    DynamicHost {
                        fqdn: "api.example.test".to_string(),
                        proxied: false,
                        zone: None,
                        families: crate::topology::default_ip_families(),
                    },
                    DynamicHost {
                        fqdn: "example.test.evil".to_string(),
                        proxied: false,
                        zone: None,
                        families: crate::topology::default_ip_families(),
                    },
                ],
                pages_sites: vec![PagesSite {
                    subdomain: "apt.modde".to_string(),
                    repository: "caniko/apt-modde".to_string(),
                    cname_target: "caniko.github.io".to_string(),
                }],
                ..Domains::default()
            },
            services: Services::default(),
            deployment: Deployment::default(),
            trust: Trust::default(),
        };

        let report = validate(&topology);
        assert!(report.warnings().any(|warning| {
            warning.message.contains("example.test.evil")
                && warning.message.contains("not in any managed zone")
        }));
        assert!(report.issues.iter().any(|issue| {
            issue.code == "dns.dynamic_host_outside_managed_zone"
                && issue.value.as_deref() == Some("example.test.evil")
        }));
        assert!(
            !report
                .warnings()
                .any(|warning| warning.message.contains("api.example.test"))
        );
    }

    #[test]
    fn rejects_unknown_zone_providers_and_unsupported_site_proxying() {
        let mut topology: Topology = serde_json::from_value(serde_json::json!({
            "schemaVersion": 2,
            "links": {},
            "hosts": {},
            "domains": {
                "zones": ["example.test"],
                "dnsProviders": {
                    "edge": {"kind": "cloudflare"},
                    "cloudflare": {"kind": "hetzner"},
                },
                "dnsZones": [
                    {"name": "example.test", "provider": "edge", "migrateTo": "cloudflare"},
                    {"name": "unused.test", "provider": "missing", "migrateTo": "also-missing"},
                ],
            },
            "services": {"httpSites": {"media": {
                "hostname": "media.example.test",
                "ingress": "public",
                "access": "cloudflare",
                "dnsPublication": "managed",
                "routes": [],
            }}},
        }))
        .unwrap();
        let report = validate(&topology);
        for (code, value) in [
            ("dns.unknown_provider", "missing"),
            ("dns.unknown_provider", "also-missing"),
            ("site.unsupported_dns_proxy", "cloudflare"),
        ] {
            assert!(
                report
                    .errors()
                    .any(|issue| { issue.code == code && issue.value.as_deref() == Some(value) }),
                "{:?}",
                report.issues
            );
        }

        topology.domains.dns_zones[0].migrate_to = None;
        assert!(
            !validate(&topology)
                .errors()
                .any(|issue| issue.code == "site.unsupported_dns_proxy")
        );
        topology.domains.dns_zones[0].provider = "cloudflare".into();
        assert!(
            validate(&topology)
                .errors()
                .any(|issue| issue.code == "site.unsupported_dns_proxy")
        );
        topology.domains.zones.clear();
        topology.services.http_sites["media"].dns_publication = DnsPublication::External;
        assert!(
            validate(&topology)
                .errors()
                .any(|issue| issue.code == "site.unsupported_dns_proxy")
        );
    }

    #[test]
    fn validates_service_intent_placement_and_health() {
        let mut topology = v2_topology();
        topology.hosts.insert(
            "hub".to_string(),
            Host {
                system: "x86_64-linux".to_string(),
                availability_class: "always-on".to_string(),
                ..Default::default()
            },
        );
        topology.services.endpoints.insert(
            "pink-raven".to_string(),
            endpoint("hub", EndpointBind::Loopback),
        );
        topology.deployment.service_intents.push(ServiceIntent {
            name: "pink-raven-runtime".to_string(),
            service_name: Some("pink-raven".to_string()),
            required_hosts: vec!["hub".to_string()],
            required_availability: Some("always-on".to_string()),
            health: HealthIntent {
                required: true,
                endpoint: Some("/healthz".to_string()),
            },
            ..Default::default()
        });

        assert!(validate(&topology).is_ok());
    }

    #[test]
    fn rejects_service_intent_cycles_and_unknown_hosts() {
        let mut topology = v2_topology();
        topology.deployment.service_intents = vec![
            ServiceIntent {
                name: "first".to_string(),
                preferred_hosts: vec!["missing".to_string()],
                depends_on: vec!["second".to_string()],
                ..Default::default()
            },
            ServiceIntent {
                name: "second".to_string(),
                depends_on: vec!["first".to_string()],
                ..Default::default()
            },
        ];

        let report = validate(&topology);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "deployment.unknown_host")
        );
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "deployment.dependency_cycle")
        );
    }

    #[test]
    fn accepts_v2_sites_with_ordered_routes_and_last_fallback() {
        let mut topology = v2_topology();
        topology.hosts.insert(
            "hub".to_string(),
            Host {
                system: "x86_64-linux".to_string(),
                ..Default::default()
            },
        );
        topology.deployment.ingress_groups.insert(
            "public".to_string(),
            IngressGroup {
                scope: IngressScope::Public,
                hosts: vec!["hub".to_string()],
            },
        );
        topology.services.endpoints.insert(
            "foundry".to_string(),
            endpoint("hub", EndpointBind::Loopback),
        );
        topology.services.http_sites.insert(
            "foundry".to_string(),
            HttpSite {
                hostname: "vtt.example.test".to_string(),
                ingress: "public".to_string(),
                access: HttpAccess::Direct,
                dns_publication: DnsPublication::None,
                publication_target: None,
                routes: vec![
                    route(
                        HttpMatch {
                            paths: vec![PathMatch::Prefix {
                                value: "/api".to_string(),
                            }],
                            absent_query_params: vec![],
                        },
                        HttpAction::Proxy {
                            endpoint: "foundry".to_string(),
                            fallback_endpoints: vec![],
                            strip_prefix: None,
                        },
                    ),
                    route(
                        HttpMatch::default(),
                        HttpAction::Respond {
                            status: 404,
                            body: None,
                        },
                    ),
                ],
            },
        );

        assert!(validate(&topology).is_ok());
    }

    #[test]
    fn rejects_invalid_route_refs_and_reachability() {
        let mut topology = v2_topology();
        topology.hosts.insert(
            "ingress".to_string(),
            Host {
                system: "x86_64-linux".to_string(),
                ..Default::default()
            },
        );
        topology.hosts.insert(
            "target".to_string(),
            Host {
                system: "x86_64-linux".to_string(),
                ..Default::default()
            },
        );
        topology.deployment.ingress_groups.insert(
            "public".to_string(),
            IngressGroup {
                scope: IngressScope::Public,
                hosts: vec!["ingress".to_string()],
            },
        );
        topology.services.endpoints.insert(
            "local".to_string(),
            endpoint("target", EndpointBind::Loopback),
        );
        topology.services.endpoints.insert(
            "bad-remote".to_string(),
            Endpoint {
                remote_via: Some("missing-remote".to_string()),
                ..endpoint("target", EndpointBind::Loopback)
            },
        );
        topology
            .services
            .endpoints
            .insert("vpn".to_string(), endpoint("target", EndpointBind::Vpn));
        topology.services.endpoints.insert(
            "bad-vpn-remote".to_string(),
            Endpoint {
                remote_via: Some("vpn".to_string()),
                ..endpoint("target", EndpointBind::Loopback)
            },
        );
        topology.services.http_sites.insert(
            "broken".to_string(),
            HttpSite {
                hostname: "broken.example.test".to_string(),
                ingress: "public".to_string(),
                access: HttpAccess::Direct,
                dns_publication: DnsPublication::None,
                publication_target: None,
                routes: vec![
                    route(
                        HttpMatch::default(),
                        HttpAction::Proxy {
                            endpoint: "local".to_string(),
                            fallback_endpoints: vec![],
                            strip_prefix: None,
                        },
                    ),
                    route(
                        HttpMatch {
                            paths: vec![PathMatch::Exact {
                                value: "api".to_string(),
                            }],
                            absent_query_params: vec![String::new()],
                        },
                        HttpAction::Proxy {
                            endpoint: "missing".to_string(),
                            fallback_endpoints: vec![],
                            strip_prefix: Some("api".to_string()),
                        },
                    ),
                    route(
                        HttpMatch {
                            paths: vec![PathMatch::Exact {
                                value: "api".to_string(),
                            }],
                            absent_query_params: vec![String::new()],
                        },
                        HttpAction::Respond {
                            status: 700,
                            body: None,
                        },
                    ),
                ],
            },
        );

        let report = validate(&topology);
        for code in [
            "site.route_fallback_not_last",
            "site.route_path_not_absolute",
            "site.route_unknown_endpoint",
            "site.route_strip_prefix_not_absolute",
            "site.route_duplicate_match",
            "site.route_empty_absent_query_param",
            "site.route_unreachable_endpoint",
            "site.route_invalid_response_status",
            "endpoint.unknown_remote_via",
            "endpoint.invalid_remote_via",
        ] {
            assert!(
                report.issues.iter().any(|issue| issue.code == code),
                "missing validation issue {code}: {:?}",
                report.issues
            );
        }
    }

    fn proxy_site(ingress: &str, access: HttpAccess, action: HttpAction) -> HttpSite {
        HttpSite {
            hostname: "app.example.test".to_string(),
            ingress: ingress.to_string(),
            access,
            dns_publication: DnsPublication::None,
            publication_target: None,
            routes: vec![route(HttpMatch::default(), action)],
        }
    }

    fn proxy(endpoint: &str, fallbacks: &[&str]) -> HttpAction {
        HttpAction::Proxy {
            endpoint: endpoint.to_string(),
            fallback_endpoints: fallbacks.iter().map(ToString::to_string).collect(),
            strip_prefix: None,
        }
    }

    #[test]
    fn validates_proxy_fallback_endpoints_like_the_primary() {
        let mut topology = v2_topology();
        for host in ["hub", "target"] {
            topology.hosts.insert(
                host.to_string(),
                Host {
                    system: "x86_64-linux".to_string(),
                    ..Default::default()
                },
            );
        }
        topology.deployment.ingress_groups.insert(
            "lan".to_string(),
            IngressGroup {
                scope: IngressScope::Lan,
                hosts: vec!["hub".to_string()],
            },
        );
        let endpoints = &mut topology.services.endpoints;
        endpoints.insert("a".to_string(), endpoint("target", EndpointBind::Lan));
        endpoints.insert("b".to_string(), endpoint("hub", EndpointBind::Loopback));
        endpoints.insert(
            "far".to_string(),
            endpoint("target", EndpointBind::Loopback),
        );
        endpoints.insert(
            "tls".to_string(),
            Endpoint {
                transport: EndpointTransport::Https,
                ..endpoint("target", EndpointBind::Lan)
            },
        );
        endpoints.insert(
            "sni".to_string(),
            Endpoint {
                transport: EndpointTransport::Https,
                tls_server_name: Some("other.example.test".to_string()),
                ..endpoint("target", EndpointBind::Lan)
            },
        );
        endpoints.insert(
            "site-sni".to_string(),
            Endpoint {
                transport: EndpointTransport::Https,
                tls_server_name: Some("app.example.test".to_string()),
                ..endpoint("target", EndpointBind::Lan)
            },
        );
        endpoints.insert(
            "relay-http".to_string(),
            endpoint("target", EndpointBind::Lan),
        );
        endpoints.insert(
            "relay-tls".to_string(),
            Endpoint {
                transport: EndpointTransport::Https,
                ..endpoint("target", EndpointBind::Lan)
            },
        );
        endpoints.insert(
            "via-http".to_string(),
            Endpoint {
                remote_via: Some("relay-http".to_string()),
                ..endpoint("target", EndpointBind::Loopback)
            },
        );
        endpoints.insert(
            "via-tls".to_string(),
            Endpoint {
                remote_via: Some("relay-tls".to_string()),
                ..endpoint("target", EndpointBind::Loopback)
            },
        );
        endpoints.insert(
            "tcp".to_string(),
            Endpoint {
                transport: EndpointTransport::Tcp,
                ..endpoint("target", EndpointBind::Lan)
            },
        );

        topology.services.http_sites.insert(
            "ok".to_string(),
            proxy_site("lan", HttpAccess::Lan, proxy("a", &["b"])),
        );
        assert!(
            validate(&topology).is_ok(),
            "{:?}",
            validate(&topology).issues
        );

        topology.services.http_sites["ok"].routes[0].action =
            proxy("a", &["a", "b", "b", "missing", "tls", "tcp", "far"]);
        let at = |report: &ValidationReport, code: &str, index: usize| {
            report.issues.iter().any(|issue| {
                issue.code == code
                    && issue.path.as_deref()
                        == Some(
                            format!(
                                "services.httpSites.ok.routes.0.action.fallbackEndpoints.{index}"
                            )
                            .as_str(),
                        )
            })
        };
        let report = validate(&topology);
        assert!(at(&report, "site.route_duplicate_fallback_endpoint", 0));
        assert!(at(&report, "site.route_duplicate_fallback_endpoint", 2));
        assert!(at(&report, "site.route_unknown_endpoint", 3));
        assert!(at(&report, "site.route_fallback_transport_mismatch", 4));
        assert!(at(&report, "site.route_non_http_endpoint", 5));
        assert!(at(&report, "site.route_fallback_transport_mismatch", 5));
        assert!(at(&report, "site.route_unreachable_endpoint", 6));
        assert_eq!(report.issues.len(), 7, "{:?}", report.issues);

        // Same transport, different upstream TLS server name.
        topology.services.http_sites["ok"].routes[0].action = proxy("tls", &["sni"]);
        let report = validate(&topology);
        assert!(at(&report, "site.route_fallback_transport_mismatch", 0));
        assert_eq!(report.issues.len(), 1, "{:?}", report.issues);

        // An unset tlsServerName sends the site hostname, so naming it is equivalent.
        topology.services.http_sites["ok"].routes[0].action = proxy("tls", &["site-sni"]);
        let report = validate(&topology);
        assert!(report.is_ok(), "{:?}", report.issues);

        // Matching source endpoints whose remoteVia relays the ingress host
        // actually dials disagree on transport.
        topology.services.http_sites["ok"].routes[0].action = proxy("via-http", &["via-tls"]);
        let report = validate(&topology);
        assert!(at(&report, "site.route_fallback_transport_mismatch", 0));
        assert_eq!(report.issues.len(), 1, "{:?}", report.issues);
    }

    #[test]
    fn lan_sites_need_lan_ingress_and_unmanaged_dns() {
        let mut topology = v2_topology();
        topology.hosts.insert(
            "hub".to_string(),
            Host {
                system: "x86_64-linux".to_string(),
                ..Default::default()
            },
        );
        for (name, scope) in [("lan", IngressScope::Lan), ("public", IngressScope::Public)] {
            topology.deployment.ingress_groups.insert(
                name.to_string(),
                IngressGroup {
                    scope,
                    hosts: vec!["hub".to_string()],
                },
            );
        }
        topology
            .services
            .endpoints
            .insert("app".to_string(), endpoint("hub", EndpointBind::Loopback));
        topology.domains.zones = vec!["example.test".to_string()];
        topology.services.http_sites.insert(
            "app".to_string(),
            proxy_site("lan", HttpAccess::Lan, proxy("app", &[])),
        );
        assert!(
            validate(&topology).is_ok(),
            "{:?}",
            validate(&topology).issues
        );

        let site = &mut topology.services.http_sites["app"];
        site.ingress = "public".to_string();
        site.dns_publication = DnsPublication::Managed;
        let codes: Vec<_> = validate(&topology)
            .issues
            .into_iter()
            .map(|issue| issue.code)
            .collect();
        assert!(
            codes.contains(&"site.ingress_scope_mismatch".into()),
            "{codes:?}"
        );
        assert!(codes.contains(&"site.lan_managed_dns".into()), "{codes:?}");
    }

    #[test]
    fn validates_stable_game_render_routes_independently_of_media() {
        for (node, valid) in [
            ("/dev/dri/by-path/pci-0000:03:00.0-render", true),
            ("/dev/dri/renderD128", false),
            ("/dev/dri/by-path/../renderD128", false),
            ("/dev/dri/by-path/pci-0000:03:00.0-card", false),
        ] {
            let mut topology = v2_topology();
            let gpu = serde_json::from_value(json!({"render": {"renderNode": node}})).unwrap();
            topology.hosts.insert(
                "render".into(),
                Host {
                    system: "x86_64-linux".into(),
                    gpu,
                    ..Default::default()
                },
            );
            let report = validate(&topology);
            assert_eq!(
                !report
                    .issues
                    .iter()
                    .any(|i| i.code == "host.invalid_gpu_render_node"),
                valid,
                "{node}"
            );
            assert_eq!(
                serde_json::to_value(&topology.hosts["render"].gpu).unwrap()["render"]["renderNode"],
                node
            );
        }
    }

    #[test]
    fn validates_primary_gpu_compute_contract() {
        for (igpu, dgpu, backend, valid) in [
            (None, Some("intel"), "oneapi", true),
            (Some("intel"), None, "oneapi", true),
            (Some("intel"), Some("nvidia"), "oneapi", false),
            (Some("amd"), Some("nvidia"), "cuda", true),
            (None, Some("amd"), "rocm", true),
            (None, None, "oneapi", false),
        ] {
            let gpu_json = json!({
                "igpu": igpu, "dgpu": dgpu, "media": null,
                "compute": { "backend": backend }
            });
            let gpu = serde_json::from_value(gpu_json.clone()).unwrap();
            assert_eq!(serde_json::to_value(&gpu).unwrap(), gpu_json);
            let mut topology = v2_topology();
            topology.hosts.insert(
                "compute".to_string(),
                Host {
                    system: "x86_64-linux".to_string(),
                    gpu,
                    ..Default::default()
                },
            );
            let report = validate(&topology);
            assert_eq!(
                !report
                    .issues
                    .iter()
                    .any(|issue| issue.code == "host.incompatible_gpu_compute"),
                valid,
                "{igpu:?}/{dgpu:?}/{backend}: {:?}",
                report.issues
            );
        }
        assert!(
            serde_json::from_value::<crate::topology::Gpu>(json!({
                "dgpu": "intel", "compute": { "backend": "typo" }
            }))
            .is_err()
        );
    }

    #[test]
    fn validates_laptop_media_route_and_storage_paths() {
        let mut topology = v2_topology();
        topology.hosts.insert(
            "spoke".to_string(),
            Host {
                system: "x86_64-linux".to_string(),
                gpu: crate::topology::Gpu {
                    media: Some(crate::topology::GpuMedia {
                        vendor: "vulkan".to_string(),
                        render_node: "/sys/class/drm/renderD128".to_string(),
                        libva_driver: String::new(),
                    }),
                    ..Default::default()
                },
                storage: crate::topology::Storage {
                    project_state_root: Some("ProjectState".to_string()),
                    flake_root: Some("/srv/fleet".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let report = validate(&topology);
        for code in [
            "host.invalid_gpu_media_vendor",
            "host.invalid_gpu_media_render_node",
            "host.empty_gpu_media_driver",
            "host.relative_storage_path",
        ] {
            assert!(
                report.issues.iter().any(|issue| issue.code == code),
                "missing validation issue {code}: {:?}",
                report.issues
            );
        }
    }

    #[test]
    fn validates_gpu_passthrough() {
        let codes = |gpu: serde_json::Value| {
            let mut topology = v2_topology();
            let host =
                serde_json::from_value(json!({ "system": "x86_64-linux", "gpu": gpu })).unwrap();
            topology.hosts.insert("spoke".to_string(), host);
            validate(&topology)
                .issues
                .into_iter()
                .filter(|issue| issue.code.contains("gpu_passthrough"))
                .map(|issue| issue.code)
                .collect::<Vec<_>>()
        };
        let igpu =
            json!({ "address": "0000:7d:00.0", "id": "1002:13c0", "vendor": "amd", "rom": "vfct" });
        assert_eq!(
            codes(json!({ "igpu": "amd", "passthrough": { "igpu": igpu } })),
            [] as [String; 0]
        );
        assert_eq!(
            codes(
                json!({ "passthrough": { "Bad": igpu, "b": { "address": "0000:7D:00.0", "id": "1002:13c0", "vendor": "amd" } } })
            ),
            [
                "host.invalid_gpu_passthrough",
                "host.invalid_gpu_passthrough"
            ]
        );
        assert_eq!(
            codes(json!({ "passthrough": { "a": igpu, "b": igpu } })),
            ["host.duplicate_gpu_passthrough"]
        );
        assert_eq!(
            codes(
                json!({ "render": { "renderNode": "/dev/dri/by-path/pci-0000:7D:00.0-render" }, "passthrough": { "a": igpu } })
            ),
            ["host.gpu_passthrough_is_host_device"]
        );
    }

    #[test]
    fn validates_host_local_vpn_profiles() {
        let topology: Topology = serde_json::from_value(json!({
            "schemaVersion": 2,
            "links": {},
            "hosts": {
                "edge": {
                    "system": "x86_64-linux",
                    "users": { "alice": { "hasAccount": true } },
                    "vpnProfiles": {
                        "empty": {
                            "provider": " ",
                            "owner": "missing",
                            "dnsServers": ["not-an-ip"],
                            "connection": {
                                "type": "wireguard",
                                "addresses": ["not-a-cidr"],
                                "privateKeyRef": "",
                                "peers": [
                                    {
                                        "publicKey": "",
                                        "endpoint": " ",
                                        "allowedIps": ["not-a-cidr"]
                                    },
                                    {
                                        "publicKey": "peer-public-key",
                                        "endpoint": "vpn.example.test:51820",
                                        "allowedIps": []
                                    }
                                ]
                            },
                            "portForwarding": {
                                "type": "nat-pmp",
                                "gateway": "2001:db8::1"
                            }
                        },
                        "missing-network-data": {
                            "provider": "Example VPN",
                            "connection": {
                                "type": "wireguard",
                                "addresses": ["198.51.100.2/32"],
                                "privateKeyRef": "vpn/example/private-key",
                                "peers": []
                            }
                        }
                    }
                },
                "empty-profiles": {
                    "system": "x86_64-linux",
                    "vpnProfiles": {}
                }
            },
            "domains": {},
            "services": {}
        }))
        .unwrap();

        let report = validate(&topology);
        for code in [
            "vpn.empty_provider",
            "vpn.unknown_owner",
            "vpn.invalid_dns_server",
            "vpn.empty_dns_servers",
            "vpn.invalid_address",
            "vpn.empty_private_key_ref",
            "vpn.empty_peers",
            "vpn.empty_peer_field",
            "vpn.invalid_peer_endpoint",
            "vpn.empty_allowed_ips",
            "vpn.invalid_allowed_ip",
            "vpn.invalid_port_forwarding_gateway",
        ] {
            assert!(
                report.issues.iter().any(|issue| issue.code == code),
                "missing validation issue {code}: {:?}",
                report.issues
            );
        }
        assert!(topology.hosts["empty-profiles"].vpn_profiles.is_empty());
    }

    #[test]
    fn validates_local_access_policies() {
        use crate::topology::{Link, LinkBinding, LocalAccessPolicy, Network};
        let mut topology = v2_topology();
        for (name, subnet) in [("lan", "192.0.2.0/24"), ("wg-home", "10.44.0.0/24")] {
            topology.links.insert(
                name.to_string(),
                Link {
                    subnet: subnet.to_string(),
                    port: 51820,
                    endpoint_subdomain: None,
                    exempt_from_proxy: false,
                    devices: IndexMap::new(),
                },
            );
        }
        for (name, lan_ip, wg_ip) in [
            ("hub", Some("192.0.2.1"), Some("10.44.0.1")),
            ("desk", Some("192.0.2.2"), Some("10.44.0.2")),
        ] {
            let mut links = IndexMap::new();
            if let Some(wg_ip) = wg_ip {
                links.insert(
                    "wg-home".to_string(),
                    LinkBinding {
                        address: wg_ip.to_string(),
                        public_key: None,
                        role: LinkRole::Client,
                        external_interface: None,
                        mac_address: None,
                    },
                );
            }
            topology.hosts.insert(
                name.to_string(),
                Host {
                    system: "x86_64-linux".to_string(),
                    network: Network {
                        lan_ip: lan_ip.map(str::to_string),
                        ..Default::default()
                    },
                    links,
                    ..Default::default()
                },
            );
        }
        topology.deployment.local_access.insert(
            "hub-lan".to_string(),
            LocalAccessPolicy {
                clients: vec!["desk".to_string()],
                target_host: "hub".to_string(),
                preferred_link: "lan".to_string(),
                fallback_link: "wg-home".to_string(),
                destination: None,
                tcp_ports: vec![80, 443],
                udp_ports: vec![],
            },
        );
        assert!(validate(&topology).is_ok());

        // Overlapping claim on the same client/destination/port must fail.
        topology.deployment.local_access.insert(
            "hub-lan-dup".to_string(),
            LocalAccessPolicy {
                clients: vec!["desk".to_string()],
                target_host: "hub".to_string(),
                preferred_link: "lan".to_string(),
                fallback_link: "wg-home".to_string(),
                destination: None,
                tcp_ports: vec![443],
                udp_ports: vec![],
            },
        );
        let report = validate(&topology);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "local_access.overlapping_policy"),
            "missing overlapping policy issue: {:?}",
            report.issues
        );

        // Unknown client, same links, and empty ports must fail.
        topology.deployment.local_access.shift_remove("hub-lan-dup");
        topology.deployment.local_access.insert(
            "broken".to_string(),
            LocalAccessPolicy {
                clients: vec!["ghost".to_string()],
                target_host: "hub".to_string(),
                preferred_link: "wg-home".to_string(),
                fallback_link: "wg-home".to_string(),
                destination: Some("not-an-ip".to_string()),
                tcp_ports: vec![],
                udp_ports: vec![],
            },
        );
        let report = validate(&topology);
        for code in [
            "local_access.unknown_client",
            "local_access.same_links",
            "local_access.invalid_destination",
            "local_access.empty_ports",
        ] {
            assert!(
                report.issues.iter().any(|issue| issue.code == code),
                "missing validation issue {code}: {:?}",
                report.issues
            );
        }
    }

    #[test]
    fn validates_supply_services_and_runner_labels() {
        let mut topology: Topology = serde_json::from_value(json!({
            "schemaVersion": 2, "links": {}, "hosts": {}, "domains": {},
            "services": {"catalog": {"runner": {
                "displayName": "Runner", "category": "CI", "exclusionReason": "fixture"
            }}},
            "supply": {
                "runnerPools": {
                    "nix": {"forgeHost": "git.example.test", "labels": ["nix"], "service": "runner"},
                    "hosted": {"forgeHost": "github.com", "labels": ["ubuntu-24.04", "nix"]}
                },
                "caches": {"fleet": {"url": "https://cache.example.test", "service": "runner"}},
                "budgets": {"ci": {"pools": ["nix", "hosted"], "minutesPerMonth": 2500}}
            }
        }))
        .unwrap();
        assert!(
            validate(&topology).is_ok(),
            "{:?}",
            validate(&topology).issues
        );

        topology.supply.runner_pools["hosted"].forge_host = "git.example.test".into();
        topology.supply.caches["fleet"].service = Some("attic".into());
        topology.supply.budgets["ci"].pools.push("gone".into());
        let issues: Vec<_> = validate(&topology)
            .issues
            .into_iter()
            .map(|issue| (issue.code, issue.path.unwrap_or_default()))
            .collect();
        assert_eq!(
            issues,
            [
                (
                    "supply.unknown_service".to_string(),
                    "supply.caches.fleet.service".to_string()
                ),
                (
                    "supply.duplicate_runner_label".to_string(),
                    "supply.runnerPools.nix.labels".to_string()
                ),
                (
                    "supply.unknown_budget_pool".to_string(),
                    "supply.budgets.ci.pools".to_string()
                ),
            ]
        );
    }

    #[test]
    fn rejects_budgets_without_pools() {
        let topology: Topology = serde_json::from_value(json!({
            "schemaVersion": 2, "links": {}, "hosts": {}, "domains": {}, "services": {},
            "supply": {"budgets": {"ci": {"pools": [], "minutesPerMonth": 100}}}
        }))
        .unwrap();
        assert!(
            validate(&topology)
                .issues
                .iter()
                .any(|issue| issue.code == "supply.empty_budget_pools")
        );
    }

    #[test]
    fn rejects_absent_and_old_schema_versions() {
        let absent = Topology::default();
        assert_eq!(absent.schema_version, 0);
        assert!(
            validate(&absent)
                .issues
                .iter()
                .any(|issue| issue.code == "topology.unsupported_schema_version")
        );

        let mut old = v2_topology();
        old.schema_version = 1;
        assert!(!validate(&old).is_ok());
        assert!(validate(&v2_topology()).is_ok());
    }

    fn v2_topology() -> Topology {
        Topology {
            schema_version: 2,
            ..Default::default()
        }
    }

    fn endpoint(target_host: &str, bind: EndpointBind) -> Endpoint {
        Endpoint {
            target_host: target_host.to_string(),
            port: 8080,
            transport: EndpointTransport::Http,
            bind,
            remote_via: None,
            tls_server_name: None,
            tcp_probe: true,
        }
    }

    fn route(matcher: HttpMatch, action: HttpAction) -> HttpRoute {
        HttpRoute {
            matcher,
            action,
            auth_policy: None,
            response_headers: IndexMap::new(),
        }
    }
}
