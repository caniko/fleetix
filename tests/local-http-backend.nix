{
  lib,
  topology,
  resolveLocalHttpBackend,
}: let
  args = {
    inherit topology;
    hostName = "hub";
    endpointName = "photos";
    siteName = "photos";
  };
  expected = {
    loopbackAddress = "127.0.0.1";
    port = 2283;
    hostname = "photos.example.test";
    origin = "https://photos.example.test";
  };
  resolve = overrides: resolveLocalHttpBackend (args // overrides);
  rejected = overrides: !(builtins.tryEval (builtins.deepSeq (resolve overrides) true)).success;
  change = attrs: {topology = lib.recursiveUpdate topology attrs;};
  endpoint = attrs: change {services.endpoints.photos = attrs;};
  site = attrs: change {services.httpSites.photos = attrs;};
  route = builtins.head topology.services.httpSites.photos.routes;
  conditional =
    route
    // {
      match.paths = [
        {
          type = "exact";
          value = "/readyz";
        }
      ];
    };
  withRoutes = routes: site {inherit routes;};
  withProxy = attrs: withRoutes [(route // {action = route.action // attrs;})];
in
  # The spoke can proxy via photos-lan but cannot run the hub's listener.
  assert resolve {} == expected;
  assert rejected {hostName = "spoke";};
  assert rejected {topology = topology // {hosts = {};};};
  assert rejected {hostName = "missing";};
  assert rejected {endpointName = "missing";};
  assert rejected {siteName = "missing";};
  assert rejected (change {deployment.ingressGroups.public.hosts = ["spoke"];});
  assert rejected (site {ingress = "elsewhere";});
  assert rejected (endpoint {targetHost = "spoke";});
  assert rejected (endpoint {bind = "lan";});
  assert rejected (endpoint {transport = "https";});
  assert rejected (endpoint {port = 0;});
  assert rejected (endpoint {port = 65536;});
  assert rejected (site {hostname = "*.example.test";});
  assert rejected (site {hostname = "bad-.example.test";});
  assert resolve (withRoutes [conditional route]) == expected;
  assert rejected (withRoutes []);
  assert rejected (withRoutes [conditional]);
  assert rejected (withRoutes [route route]);
  assert rejected (withRoutes [route conditional]);
  assert rejected (withRoutes [(route // {match.absentQueryParams = ["preview"];})]);
  assert rejected (withProxy {type = "redirect";});
  assert rejected (withProxy {
    endpoint = "models";
    fallbackEndpoints = ["photos"];
  });
  assert rejected (withProxy {stripPrefix = "/photos";}); true
