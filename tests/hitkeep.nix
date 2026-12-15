{hitkeep}: let
  topology = import ../examples/hitkeep-topology.nix;
  args = {
    inherit topology;
    hostName = "edge";
    endpointName = "analytics-api";
    siteName = "reports";
  };
  expected = {
    port = 8123;
    publicUrl = "https://analytics.example.test";
    trustedProxies = ["127.0.0.1/32"];
  };
  inherit (topology.services) endpoints httpSites;
  change = endpoint: site: {
    topology =
      topology
      // {
        services = {
          endpoints.analytics-api = endpoints.analytics-api // endpoint;
          httpSites.reports = httpSites.reports // site;
        };
      };
  };
  route = builtins.head httpSites.reports.routes;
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
  withRoutes = routes: change {} {inherit routes;};
  withProxy = attrs: withRoutes [(route // {action = route.action // attrs;})];
  resolve = overrides: hitkeep.serviceConfig (args // overrides);
  rejected = overrides: !(builtins.tryEval (builtins.deepSeq (resolve overrides) true)).success;
in
  assert resolve {} == expected;
  assert resolve (change {port = 9000;} {hostname = "stats-2.example.test";})
  == expected
  // {
    port = 9000;
    publicUrl = "https://stats-2.example.test";
  };
  assert resolve (withRoutes [conditional route]) == expected;
  assert rejected {topology = topology // {hosts = {};};};
  assert rejected {endpointName = "missing";};
  assert rejected {siteName = "missing";};
  assert rejected (change {targetHost = "other";} {});
  assert rejected (change {} {ingress = "elsewhere";});
  assert rejected (change {bind = "lan";} {});
  assert rejected (change {transport = "https";} {});
  assert rejected (change {port = 0;} {});
  assert rejected (change {port = 65536;} {});
  assert rejected (change {} {hostname = "*.example.test";});
  assert rejected (change {} {hostname = "bad-.example.test";});
  assert rejected (withRoutes []);
  assert rejected (withRoutes [conditional]);
  assert rejected (withRoutes [route route]);
  assert rejected (withRoutes [route conditional]);
  assert rejected (withRoutes [(route // {match.absentQueryParams = ["preview"];})]);
  assert rejected (withProxy {type = "redirect";});
  assert rejected (withProxy {
    endpoint = "other";
    fallbackEndpoints = ["analytics-api"];
  });
  assert rejected (withProxy {stripPrefix = "/stats";}); true
