# Import with the Fleetix and HitKeep flake inputs and a runtime secret path.
# Configure the local TLS proxy separately, forwarding to the IPv4 loopback address.
{
  fleetix,
  hitkeep,
  jwtSecretFile,
}: {config, ...}: {
  imports = [fleetix.nixosModules.topology hitkeep.nixosModules.default];
  networking.hostName = "edge";
  fleetix = {
    enable = true;
    value = import ./hitkeep-topology.nix;
  };
  services.hitkeep =
    fleetix.lib.hitkeep.serviceConfig {
      topology = config.fleetix.topology;
      hostName = config.networking.hostName;
      endpointName = "analytics-api";
      siteName = "reports";
    }
    // {
      enable = true;
      inherit jwtSecretFile;
    };
}
