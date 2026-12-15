# HitKeep serves one origin behind a TLS proxy on the same host.
{
  lib,
  fleetixLib,
}: let
  validLabel = label: builtins.match "[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?" label != null;
  unconditional = route: (route.match.paths or []) == [] && (route.match.absentQueryParams or []) == [];
in {
  serviceConfig = {
    topology,
    hostName,
    endpointName,
    siteName,
  }: let
    endpoint = fleetixLib.services.resolveEndpoint {
      inherit topology endpointName;
      require = false;
    };
    site = (fleetixLib.services.siteByName {inherit topology;}).${siteName} or null;
    hostname = site.hostname or null;
    ingressHosts = topology.deployment.ingressGroups.${site.ingress or ""}.hosts or [];
    routes = site.routes or [];
    final = lib.last routes;
    check = condition: message: lib.assertMsg condition "fleetix.hitkeep: ${message}";
  in
    assert check (topology.hosts ? ${hostName}) "unknown host `${hostName}`";
    assert check (endpoint != null) "unknown endpoint `${endpointName}`";
    assert check ((endpoint.targetHost or null) == hostName && (endpoint.bind or null) == "loopback" && (endpoint.transport or null) == "http")
    "`${endpointName}` must be a loopback HTTP endpoint on `${hostName}`";
    assert check (builtins.isInt (endpoint.port or null) && endpoint.port >= 1 && endpoint.port <= 65535) "invalid port for `${endpointName}`";
    assert check (site != null) "unknown site `${siteName}`";
    assert check (builtins.isString hostname && builtins.stringLength hostname <= 253 && builtins.all validLabel (lib.splitString "." hostname))
    "`${siteName}` needs a concrete DNS hostname";
    assert check (builtins.elem hostName ingressHosts) "`${hostName}` is not an ingress host for `${siteName}`";
    assert check (routes != [] && unconditional final && !builtins.any unconditional (lib.init routes))
    "`${siteName}` must have one catch-all route, last";
    assert check ((final.action.type or null) == "proxy" && (final.action.endpoint or null) == endpointName && (final.action.stripPrefix or null) == null)
    "`${siteName}` must proxy the root to `${endpointName}` without stripping a prefix"; {
      inherit (endpoint) port;
      publicUrl = "https://${hostname}";
      trustedProxies = ["127.0.0.1/32"];
    };
}
