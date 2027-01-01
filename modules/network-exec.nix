{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.fleetix.networkExec;
  inherit (lib) mkOption types;
  account = types.strMatching "[a-z_][a-z0-9_-]*";
  profileType = types.submodule ({name, ...}: {
    options = {
      namespace = mkOption {
        type = types.enum ["vpn-${name}"];
        description = "Existing VPN namespace under /run/netns with a matching /etc/netns resolver file.";
      };
      interface = mkOption {
        type = types.enum ["wg-${name}"];
        description = "WireGuard interface required by the daemon's profile check.";
      };
      dnsServers = mkOption {
        type = types.nonEmptyListOf (types.strMatching "([0-9]{1,3}\\.){3}[0-9]{1,3}|[0-9a-fA-F]*:[0-9a-fA-F:.]*");
        description = "Literal IPv4 or IPv6 resolver addresses reachable through the VPN.";
      };
      netnsUnit = mkOption {
        type = types.strMatching "[a-zA-Z0-9_@.-]+\\.service";
        default = "vpn-${name}.service";
        defaultText = lib.literalExpression "\"vpn-\${name}.service\"";
        description = "System service that creates the namespace and VPN interface.";
      };
    };
  });

  host = config.networking.hostName;
  policyDir = "fleetix-network-exec-policy";
  policyPath = "/run/${policyDir}/policy.json";
  daemonConfig = pkgs.writeText "fleetix-network-exec.json" (builtins.toJSON {
    inherit host;
    socket_path = cfg.socketPath;
    topology_path = policyPath;
  });
  policy = pkgs.writeText "fleetix-network-exec-profiles.json" (builtins.toJSON {
    max_timeout_secs = cfg.maxTimeoutSecs;
    kill_grace_ms = 500;
    allowed_profiles =
      lib.mapAttrs (name: profile: {
        inherit host;
        inherit (profile) namespace interface;
        profile = name;
        dns_servers = profile.dnsServers;
      })
      cfg.profiles;
  });

  isolate = name: profile: let
    unit = [profile.netnsUnit];
    dnsRules =
      lib.concatMapStringsSep "\n" (server: let
        family =
          if lib.hasInfix ":" server
          then "ip6"
          else "ip";
      in ''oifname "${profile.interface}" ${family} daddr ${server} meta l4proto { tcp, udp } th dport 53 accept'')
      profile.dnsServers;
    # Replace just our table in one transaction. Never flush the provider's rules
    # or open an unfiltered interval for workloads already in the namespace.
    rules = pkgs.writeText "fleetix-netexec-${name}.nft" ''
      destroy table inet fleetix_netexec_isolation
      table inet fleetix_netexec_isolation {
        chain workload {
          ct state established,related accept
          ${dnsRules}
          meta l4proto { tcp, udp } th dport 53 drop
          oifname "lo" drop
          ip daddr { 127.0.0.0/8, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16 } drop
          ip6 daddr { ::1, fc00::/7, fe80::/10 } drop
          oifname "${profile.interface}" accept
          drop
        }
        chain output {
          type filter hook output priority 0; policy accept;
          meta skuid $workload_uid jump workload
        }
      }
    '';
  in
    lib.nameValuePair "fleetix-netexec-isolate-${name}" {
      description = "Isolate Fleetix workloads in ${profile.namespace}";
      wantedBy = unit;
      bindsTo = unit;
      after = unit;
      partOf = unit;
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        CapabilityBoundingSet = ["CAP_SYS_ADMIN" "CAP_NET_ADMIN"];
        NoNewPrivileges = true;
      };
      script = ''
        uid=$(id -u ${cfg.workloadUser})
        exec ${pkgs.util-linux}/bin/nsenter --net=/run/netns/${profile.namespace} \
          ${pkgs.nftables}/bin/nft -D workload_uid="$uid" -f ${rules}
      '';
    };
in {
  options.services.fleetix.networkExec = {
    enable = lib.mkEnableOption "Fleetix workload execution in existing VPN namespaces";
    package = mkOption {
      type = types.package;
      description = "Package providing bin/fleetix-network.";
    };
    operatorUser = mkOption {
      type = account;
      description = "Existing account whose UID alone may submit requests over the private socket.";
    };
    workloadUser = mkOption {
      type = account;
      default = "fleetix-netexec";
      description = "Dedicated unprivileged user for executed programs.";
    };
    workloadGroup = mkOption {
      type = account;
      default = "fleetix-netexec";
      description = "Primary group of the workload user.";
    };
    socketPath = mkOption {
      type = types.strMatching "/run/([a-zA-Z0-9_-][a-zA-Z0-9_.-]*/)+[a-zA-Z0-9_-][a-zA-Z0-9_.-]*";
      default = "/run/fleetix-network-exec/daemon.sock";
      description = "Unix socket in a dedicated operator-owned directory under /run.";
    };
    maxTimeoutSecs = mkOption {
      type = types.ints.positive;
      default = 900;
      description = "Maximum runtime in seconds for each workload.";
    };
    profiles = mkOption {
      type = types.attrsOf profileType;
      default = {};
      description = "Allowed profiles, each owning the workload isolation table in one VPN namespace.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = builtins.hasAttr cfg.operatorUser config.users.users && cfg.operatorUser != cfg.workloadUser;
        message = "networkExec.operatorUser must be an existing account distinct from the workload user.";
      }
      {
        assertion = !lib.hasPrefix "/run/${policyDir}/" cfg.socketPath;
        message = "networkExec.socketPath cannot share the root-owned policy directory.";
      }
      {
        # Linux IFNAMSIZ leaves 15 bytes for the interface, including "wg-".
        assertion = lib.all (name: builtins.match "[a-z0-9][a-z0-9-]{0,11}" name != null) (lib.attrNames cfg.profiles);
        message = "networkExec profile names must match [a-z0-9][a-z0-9-]{0,11} to fit the WireGuard interface name.";
      }
    ];

    users.groups.${cfg.workloadGroup} = {};
    users.users.${cfg.workloadUser} = {
      isSystemUser = true;
      group = cfg.workloadGroup;
    };
    # The remote proxy reads the same public endpoint as the daemon, not its policy.
    environment.etc."fleetix/network-exec.json".source = daemonConfig;
    systemd.tmpfiles.rules = ["d ${builtins.dirOf cfg.socketPath} 0700 ${cfg.operatorUser} - -"];
    systemd.services =
      lib.mapAttrs' isolate cfg.profiles
      // {
        fleetix-network-exec = {
          description = "Fleetix VPN workload executor";
          wantedBy = ["multi-user.target"];
          after = ["systemd-tmpfiles-setup.service"];
          path = [pkgs.iproute2 pkgs.nftables pkgs.util-linux];
          # NixOS can allocate all three IDs at activation. Keep the resolved
          # policy in a root-only directory, never in the operator's socket dir.
          preStart = ''
            operator=$(id -u ${cfg.operatorUser})
            uid=$(id -u ${cfg.workloadUser})
            gid=$(id -g ${cfg.workloadUser})
            test "$uid" -ne "$operator"
            test "$uid" -gt 0
            test "$gid" -gt 0
            ${lib.getExe pkgs.jq} --argjson operator "$operator" --argjson uid "$uid" --argjson gid "$gid" \
              '. + {allowed_operator_uids: [$operator], workload_uid: $uid, workload_gid: $gid}' \
              ${policy} > ${policyPath}
          '';
          serviceConfig = {
            ExecStart = "${cfg.package}/bin/fleetix-network daemon --config ${daemonConfig}";
            RuntimeDirectory = policyDir;
            RuntimeDirectoryMode = "0700";
            UMask = "0077";
            KillMode = "control-group";
            Restart = "on-failure";
            NoNewPrivileges = true;
            CapabilityBoundingSet = [
              "CAP_SYS_ADMIN" # Enter the VPN and bind its resolver in a private mount namespace.
              "CAP_SETUID"
              "CAP_SETGID"
              "CAP_NET_ADMIN" # Verify the nftables table before every spawn.
              "CAP_KILL" # Signal a process group running under the workload UID.
            ];
          };
        };
      };
  };
}
