{
  lib,
  hitkeep,
}: let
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
in
  assert hitkeep.serviceConfig args == expected;
  assert hitkeep.serviceConfig (lib.recursiveUpdate args {
    topology.services.endpoints.analytics-api.port = 9000;
    topology.services.httpSites.reports.hostname = "stats-2.example.test";
  })
  == expected
  // {
    port = 9000;
    publicUrl = "https://stats-2.example.test";
  };
  assert !(builtins.tryEval (hitkeep.serviceConfig (args // {siteName = "missing";})).publicUrl).success; true
