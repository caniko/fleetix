{
  schemaVersion = 2;
  hosts.edge = {};
  deployment.ingressGroups.public-edge = {
    scope = "public";
    hosts = ["edge"];
  };
  services = {
    endpoints.analytics-api = {
      targetHost = "edge";
      bind = "loopback";
      transport = "http";
      port = 8123;
    };
    httpSites.reports = {
      hostname = "analytics.example.test";
      ingress = "public-edge";
      access = "direct";
      dnsPublication = "none";
      routes = [
        {
          match = {
            paths = [];
            absentQueryParams = [];
          };
          action = {
            type = "proxy";
            endpoint = "analytics-api";
          };
        }
      ];
    };
  };
}
