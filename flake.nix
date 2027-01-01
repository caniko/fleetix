{
  description = "fleetix — typed fleet topology with Pkl schema, Rust bindings, and Nix modules";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    harbor-rs = {
      url = "git+https://github.com/caniko/harbor-rs.git?ref=trunk&rev=d43ae828e6c33744f744b1d84df8e632c6cee4a9";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.crane.follows = "crane";
      inputs.rust-overlay.follows = "rust-overlay";
    };
    # harbor-rs no longer re-exports treefmt-nix, so it is a direct input.
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    crane,
    rust-overlay,
    harbor-rs,
    treefmt-nix,
    ...
  }: let
    supportedSystems = [
      "x86_64-linux"
      "aarch64-linux"
    ];
    forSystems = nixpkgs.lib.genAttrs supportedSystems;

    pkgsFor = system:
      import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
      };

    treefmtFor = system: let
      pkgs = pkgsFor system;
      toolchain = harbor-rs.lib.mkToolchain {
        inherit pkgs;
        toolchainProfile = "nightly";
      };
    in
      treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix {
        rustfmtPackage = toolchain.rustToolchain;
      });

    # Nix library: fromPkl + accessors
    fleetixLib = import ./lib {inherit (nixpkgs) lib;};
    rustBuilds = forSystems (system: let
      pkgs = pkgsFor system;
      craneLib = crane.mkLib pkgs;
      commonArgs = {
        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            craneLib.filterCargoSources path type
            || pkgs.lib.hasPrefix (toString ./lib + "/") path
            || pkgs.lib.hasPrefix (toString ./examples + "/") path
            || pkgs.lib.hasPrefix (toString ./tests/fixtures + "/") path;
        };
        pname = "fleetix";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        strictDeps = true;
        nativeBuildInputs = [pkgs.pkl];
        cargoExtraArgs = "--workspace --all-features";
        RUST_TEST_THREADS = "2";
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
      };
    in {
      inherit craneLib commonArgs;
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
      libraryArtifacts = craneLib.buildDepsOnly (commonArgs // {cargoExtraArgs = "--workspace --no-default-features";});
    });

    # cargo-binstall archives for the crates.io binary crates. Static musl
    # archives serve both glibc and musl hosts. Windows is dropped because
    # rustls' aws-lc-sys does not build under MinGW; macOS is dropped because
    # this flake only defines Linux systems (the NixOS module checks need them).
    releaseBuilds = forSystems (system: let
      pkgs = pkgsFor system;
      inherit (rustBuilds.${system}) commonArgs;
    in
      harbor-rs.lib.mkBinstallRelease {
        inherit pkgs system;
        pname = "fleetix";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        commonArgs = commonArgs // {cargoExtraArgs = "--workspace";};
        toolchainArgs = {toolchainProfile = "nightly";};
        crates = {
          fleetix.cargoToml = ./Cargo.toml;
          fleetix-sidecar.cargoToml = ./crates/fleetix-sidecar/Cargo.toml;
        };
        targets.x86_64-linux = ["x86_64-linux-musl" "aarch64-linux-musl"];
      });
  in {
    lib = fleetixLib;

    formatter = forSystems (system: (treefmtFor system).config.build.wrapper);

    # NixOS and Home Manager modules for consuming fleetix topology from the
    # sidecar (Home Manager mirrors the active NixOS module when both are loaded)
    nixosModules.topology = import ./modules/topology.nix {fleetixLib = self.lib;};
    nixosModules.local-access = import ./modules/local-access.nix;
    nixosModules.boot-operations = import ./modules/boot-operations.nix;
    nixosModules.service-surface-guest = import ./modules/service-surface-guest.nix;
    nixosModules.service-surfaces = {
      lib,
      pkgs,
      ...
    }: {
      key = "fleetix.nixosModules.service-surfaces";
      imports = [./modules/service-surfaces.nix];
      fleetix.serviceSurfaces.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.fleetixCrate;
    };
    nixosModules.build-train = {
      lib,
      pkgs,
      ...
    }: {
      key = "fleetix.nixosModules.build-train";
      imports = [./modules/build-train.nix];
      fleetix.services.buildTrain.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.fleetixCrate;
    };
    nixosModules.network-exec = {
      lib,
      pkgs,
      ...
    }: {
      key = "fleetix.nixosModules.network-exec";
      imports = [./modules/network-exec.nix];
      services.fleetix.networkExec.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.fleetixCrate;
    };
    homeModules.topology = import ./modules/topology.nix {fleetixLib = self.lib;};
    homeModules.trust-observer = import ./modules/trust-observer.nix;
    homeModules.mcp = {
      lib,
      pkgs,
      ...
    }: {
      key = "fleetix.homeModules.mcp";
      imports = [(import ./modules/mcp.nix {fleetixLib = self.lib;})];
      fleetix.mcp.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.fleetixCrate;
    };

    packages = forSystems (
      system: let
        pkgs = pkgsFor system;
        inherit (rustBuilds.${system}) craneLib commonArgs cargoArtifacts;

        # Build the fleetix Rust crate
        fleetixCrate = craneLib.buildPackage (commonArgs
          // {
            inherit cargoArtifacts;
            doCheck = true;
            # Supply observation tests commit throwaway repositories.
            nativeCheckInputs = [pkgs.git];
            cargoExtraArgs = "--package fleetix --features cli,build-train-cli,deployment-cli,mcp-server,service-surfaces-cli";
            meta.mainProgram = "fleetix";
          });

        fleetix-deploy = fleetixCrate;

        fleetix-sidecar = craneLib.buildPackage (commonArgs
          // {
            inherit cargoArtifacts;
            pname = "fleetix-sidecar";
            version = (builtins.fromTOML (builtins.readFile ./crates/fleetix-sidecar/Cargo.toml)).package.version;
            cargoExtraArgs = "--package fleetix-sidecar --features cli";
            meta.mainProgram = "fleetix-sidecar";
          });

        # Export any Pkl file to an importable Nix expression sidecar.
        pklToNix = pkgs.writeShellApplication {
          name = "fleetix-pkl-to-nix";
          runtimeInputs = [fleetixCrate];
          text = ''
            exec fleetix pkl-to-nix "$@"
          '';
        };

        # Export a .pkl topology to a Nix expression sidecar
        exportNix = pkgs.writeShellApplication {
          name = "fleetix-export-nix";
          runtimeInputs = [fleetixCrate];
          text = ''
            if [ "$#" -eq 1 ] && { [ "$1" = "--help" ] || [ "$1" = "-h" ]; }; then
              echo "Usage: fleetix-export-nix <input.pkl> [output.nix]"
              exit 0
            fi

            if [ $# -lt 1 ] || [ $# -gt 2 ]; then
              echo "Usage: fleetix-export-nix <input.pkl> [output.nix]" >&2
              exit 1
            fi
            input="$1"
            output="''${2:-}"
            if [ -z "$output" ]; then
              output="$(dirname "$input")/.fleetix-topology.nix"
            fi
            fleetix export "$input" "$output"
            echo "Wrote $output"
          '';
        };
      in
        {
          default = fleetixCrate;
          inherit fleetixCrate fleetix-sidecar fleetix-deploy exportNix pklToNix;
        }
        // nixpkgs.lib.optionalAttrs (releaseBuilds.${system}.releaseBundle != null) {
          release-bundle = releaseBuilds.${system}.releaseBundle;
        }
    );

    apps = forSystems (system: {
      default = {
        type = "app";
        program = "${self.packages.${system}.fleetixCrate}/bin/fleetix";
        meta.description = "Evaluate and export Fleetix Pkl topology";
      };
      export-nix = {
        type = "app";
        program = "${self.packages.${system}.exportNix}/bin/fleetix-export-nix";
        meta.description = "Export a Pkl topology as a Nix sidecar";
      };
      pkl-to-nix = {
        type = "app";
        program = "${self.packages.${system}.pklToNix}/bin/fleetix-pkl-to-nix";
        meta.description = "Convert Pkl JSON output to an importable Nix expression";
      };
      sidecar = {
        type = "app";
        program = "${self.packages.${system}.fleetix-sidecar}/bin/fleetix-sidecar";
        meta.description = "Generate or check Nix sidecars with the standalone Rust CLI";
      };
      push-flake-inputs =
        harbor-rs.lib.mkAtticPush {
          pkgs = pkgsFor system;
          flake = ".";
          paths = nixpkgs.lib.optionals (system == "x86_64-linux") [self.packages.${system}.fleetixCrate];
          adapter = harbor-rs.lib.mkAdapter {
            attic = {
              endpoint = "https://attic.candee.baby";
              cache = "canix";
              tokenEnvVar = "ATTIC_TOKEN";
            };
          };
        }
        // {meta.description = "Publish flake inputs and the Linux fleetix package to the canix Attic cache";};
    });

    checks = forSystems (
      system: let
        pkgs = pkgsFor system;
        inherit (rustBuilds.${system}) craneLib commonArgs cargoArtifacts libraryArtifacts;
        cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        assertionsModule = {
          options.assertions = nixpkgs.lib.mkOption {
            type = nixpkgs.lib.types.listOf nixpkgs.lib.types.attrs;
            default = [];
          };
        };
      in
        {
          build-train-policy = let
            contract = import ./tests/build-train-policy.nix;
          in
            pkgs.writeText "fleetix-build-train-policy.json" (builtins.toJSON contract);
          build-train-module = import ./tests/build-train-module.nix {inherit pkgs;};
          service-surfaces-module = assert import ./tests/service-surfaces-module.nix {inherit pkgs;}; pkgs.writeText "fleetix-service-surfaces-module" "paired service stacks and isolation verified\n";
          boot-operations-vm = import ./tests/boot-operations-vm.nix {inherit pkgs;};
          service-surfaces-vm = import ./tests/service-surfaces-vm.nix {
            inherit pkgs;
            fleetixPackage = self.packages.${system}.fleetixCrate;
          };
          network-exec-vm = import ./tests/network-exec-vm.nix {
            inherit pkgs;
            fleetixPackage = self.packages.${system}.fleetixCrate;
          };
          gpu-contract = assert import ./tests/gpu.nix;
            pkgs.writeText "fleetix-gpu-contract" "ok";
          gatus-profiles = assert import ./tests/gatus.nix {inherit (nixpkgs) lib;};
            pkgs.writeText "gatus-profiles" "ok";
          publication-projections = assert import ./tests/publication.nix {inherit (nixpkgs) lib;};
            pkgs.writeText "publication-projections" "ok";
          mcp-adapters = assert import ./tests/mcp.nix {inherit (nixpkgs) lib;};
            pkgs.runCommand "fleetix-mcp-adapters" {} ''touch $out'';

          fleetix-tests = craneLib.cargoTest (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoExtraArgs = "--workspace --all-features";
              # cargoTest runs the suite in its build phase; see fleetixCrate.
              nativeBuildInputs = commonArgs.nativeBuildInputs ++ [pkgs.git];
            }
          );

          fleetix-clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoExtraArgs = "--workspace --all-features";
              cargoClippyExtraArgs = "--all-targets -- -D warnings";
            }
          );

          fleetix-no-default-features = craneLib.cargoClippy (
            commonArgs
            // {
              cargoArtifacts = libraryArtifacts;
              cargoExtraArgs = "--workspace --no-default-features";
              cargoClippyExtraArgs = "--all-targets -- -D warnings";
            }
          );

          fleetix-publication-policy =
            assert !(cargoToml.dependencies.pklx ? git);
            assert cargoToml.package.documentation == "https://docs.rs/fleetix";
              pkgs.runCommand "fleetix-publication-policy" {} ''
                touch $out
              '';

          fleetix-fmt = (treefmtFor system).config.build.check self;

          validate-example-export =
            pkgs.runCommand "validate-example-export" {
              nativeBuildInputs = [self.packages.${system}.fleetixCrate];
              SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
            } ''
              fixture="$TMPDIR/example-root"
              mkdir -p "$fixture/examples" "$fixture/lib/topology"
              cp ${./examples/Topology.pkl} "$fixture/examples/Topology.pkl"
              cp ${./lib/topology/Schema.pkl} "$fixture/lib/topology/Schema.pkl"
              fleetix eval "$fixture/examples/Topology.pkl" > topology.nix
              (
                cd "$fixture"
                fleetix pkl-to-nix --no-cache examples/Topology.pkl "$TMPDIR/relative.nix"
              )
              fleetix pkl-to-nix --no-cache "$fixture/examples/Topology.pkl" "$TMPDIR/absolute.nix"
              cmp "$TMPDIR/relative.nix" "$TMPDIR/absolute.nix"
              fleetix validate "$fixture/examples/Topology.pkl" --format json > validation.json
              grep -q "schemaVersion = 2" topology.nix
              grep -q "hosts =" topology.nix
              grep -q "pagesSites =" topology.nix
              grep -q "redirects =" topology.nix
              grep -q "endpoints =" topology.nix
              grep -q "httpSites =" topology.nix
              grep -q "buildCache =" topology.nix
              grep -q "packageAttrNames =" topology.nix
              grep -q "vpnProfiles =" topology.nix
              grep -q 'privateKeyRef = "vpn/example/private-key"' topology.nix
              grep -q 'type = "wireguard"' topology.nix
              grep -q 'type = "nat-pmp"' topology.nix
              grep -q 'dashboard' topology.nix
              grep -q 'requiredAvailability = "always-on"' topology.nix
              grep -q 'serviceIntents' topology.nix
              grep -q 'sshKnownHosts' topology.nix
              grep -q 'git.example.test' topology.nix
              grep -A1 'fallbackEndpoints = \[$' topology.nix | grep -Fq '"dashboard-standby"'
              grep -Fq 'scope = "lan"' topology.nix
              grep -Fq 'access = "lan"' topology.nix
              grep -q 'runnerPools =' topology.nix
              touch $out
            '';

          validate-modular-aggregate-export =
            pkgs.runCommand "validate-modular-aggregate-export" {
              nativeBuildInputs = [self.packages.${system}.pklToNix];
              SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
            } ''
              fixture="$TMPDIR/topology"
              mkdir -p "$fixture/links" "$fixture/hosts"

              cat > "$fixture/Schema.pkl" <<'EOF'
              class Link {
                subnet: String
              }

              class Host {
                system: String
              }

              class SshKnownHost {
                hostNames: Listing<String>
                publicKeys: Listing<String>
              }

              class Trust {
                sshKnownHosts: Listing<SshKnownHost> = new Listing {}
              }
              EOF

              cat > "$fixture/links/WgHome.pkl" <<'EOF'
              import "../Schema.pkl" as S

              links = new {
                ["wg-home"] = new S.Link {
                  subnet = "198.51.100.0/24"
                }
              }
              EOF

              cat > "$fixture/hosts/Hub.pkl" <<'EOF'
              import "../Schema.pkl" as S

              hosts = new {
                ["hub"] = new S.Host {
                  system = "x86_64-linux"
                }
              }
              EOF

              cat > "$fixture/Domains.pkl" <<'EOF'
              domains = new {
                zones = new Listing<String> {
                  "example.test"
                }
                redirects = new Listing {
                  new {
                    from = "old.example.test"
                    to = "new.example.test"
                    status = 301
                    preservePath = true
                  }
                }
              }
              EOF

              cat > "$fixture/Services.pkl" <<'EOF'
              services = new {
                endpoints = new {}
                httpSites = new {}
              }
              EOF

              cat > "$fixture/Trust.pkl" <<'EOF'
              import "Schema.pkl" as S

              trust = new S.Trust {
                sshKnownHosts = new Listing<S.SshKnownHost> {
                  new S.SshKnownHost {
                    hostNames = new Listing { "git.example.test" }
                    publicKeys = new Listing { "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExampleGit" }
                  }
                }
              }
              EOF

              cat > "$fixture/Topology.aggregated.pkl" <<'EOF'
              import "links/WgHome.pkl" as W
              import "hosts/Hub.pkl" as H
              import "Domains.pkl" as D
              import "Services.pkl" as S
              import "Trust.pkl" as T
              links = W.links
              hosts = H.hosts
              schemaVersion: UInt16 = 2
              domains = D.domains
              services = S.services
              trust = T.trust
              access = new { sshPort = 1337 }
              EOF

              chmod -R a-w "$fixture"
              fleetix-pkl-to-nix "$fixture/Topology.aggregated.pkl" topology.nix --no-cache
              grep -Fq 'sshPort = 1337' topology.nix
              grep -Fq 'links = {' topology.nix
              grep -Fq 'hosts = {' topology.nix
              grep -Fq 'domains = {' topology.nix
              grep -Fq 'services = {' topology.nix
              grep -q 'wg-home =' topology.nix
              grep -Fq 'redirects =' topology.nix
              grep -Fq 'sshKnownHosts = [' topology.nix
              grep -Fq 'git.example.test' topology.nix
              touch $out
            '';

          fleetix-lib-helpers = let
            topology = {
              schemaVersion = 2;
              links = {
                mesh = {
                  subnet = "198.51.100.0/24";
                  port = 51820;
                  endpointSubdomain = "mesh";
                };
                direct-link.subnet = "203.0.113.0/24";
              };
              hosts = {
                hub = {
                  network = {
                    lanIp = "192.0.2.10";
                    directLinkIp = "203.0.113.1";
                  };
                  links.mesh = {
                    address = "198.51.100.5";
                    role = "server";
                    publicKey = "server-key";
                  };
                  links.direct-link.address = "203.0.113.1";
                  users.alice.hasAccount = true;
                  vpnProfiles.example = {
                    provider = "Example VPN";
                    owner = "alice";
                    dnsServers = ["192.0.2.53"];
                    connection = {
                      type = "wireguard";
                      addresses = ["198.51.100.2/32"];
                      privateKeyRef = "vpn/example/private-key";
                      peers = [];
                    };
                  };
                };
                spoke = {
                  network = {};
                  links.direct-link.address = "203.0.113.2";
                };
              };
              domains = {
                zones = [
                  "example.test"
                  "internal.example.test"
                ];
                dnsZones = [];
                managedZones = [
                  "example.test"
                  "internal.example.test"
                ];
                dynamicHosts = [
                  {
                    fqdn = "example.test";
                    proxied = true;
                  }
                  {
                    fqdn = "wg.example.test";
                    proxied = false;
                  }
                  {
                    fqdn = "host.internal.example.test";
                    proxied = false;
                  }
                ];
                pagesSites = [
                  {
                    subdomain = "docs";
                    repository = "example/docs";
                    cnameTarget = "example.github.io";
                  }
                ];
              };
              deployment.ingressGroups.public = {
                scope = "public";
                hosts = ["hub" "spoke"];
              };
              services.endpoints = {
                photos = {
                  port = 2283;
                  targetHost = "hub";
                  transport = "http";
                  bind = "loopback";
                  remoteVia = "photos-lan";
                };
                photos-lan = {
                  port = 2283;
                  targetHost = "hub";
                  transport = "http";
                  bind = "lan";
                };
                models = {
                  port = 11434;
                  targetHost = "hub";
                  transport = "http";
                  bind = "loopback";
                };
                photos-standby = {
                  port = 2284;
                  targetHost = "hub";
                  transport = "http";
                  bind = "lan";
                };
              };
              services.httpSites = {
                photos = {
                  hostname = "photos.example.test";
                  ingress = "public";
                  access = "cloudflare";
                  dnsPublication = "managed";
                  routes = [
                    {
                      __pkl_class = "HttpRoute";
                      match = {
                        __pkl_class = "HttpMatch";
                        paths = [];
                        absentQueryParams = [];
                      };
                      action = {
                        __pkl_class = "ProxyAction";
                        type = "proxy";
                        endpoint = "photos";
                        fallbackEndpoints = ["photos-standby"];
                      };
                      responseHeaders = {};
                    }
                  ];
                };
                models = {
                  hostname = "models.internal.example.test";
                  ingress = "vpn";
                  access = "vpn";
                  dnsPublication = "none";
                  routes = [];
                };
                docs = {
                  hostname = "docs.example.test";
                  ingress = "public";
                  access = "direct";
                  dnsPublication = "managed";
                  routes = [];
                };
                # LAN names get explicit records, never managed CNAMEs.
                nas = {
                  hostname = "nas.example.test";
                  ingress = "lan";
                  access = "lan";
                  dnsPublication = "managed";
                  routes = [];
                };
              };
            };
            endpoint = self.lib.services.resolveEndpoint {
              inherit topology;
              endpointName = "photos";
              ingressHost = "spoke";
            };
            proxyEndpoints = self.lib.services.resolveProxyEndpoints {
              inherit topology;
              inherit (builtins.head topology.services.httpSites.photos.routes) action;
              ingressHost = "spoke";
            };
            missingEndpoint = self.lib.services.resolveEndpoint {
              inherit topology;
              endpointName = "missing";
              require = false;
            };
            addressExcludes = self.lib.domains.dynamicHostAddressExcludes {
              inherit topology;
              zone = "example.test";
            };
            internalAddressExcludes = self.lib.domains.dynamicHostAddressExcludes {
              inherit topology;
              zone = "internal.example.test";
            };
            serviceIntents = self.lib.services.managedDnsCnameIntents {inherit topology;};
            pagesIntents = self.lib.services.pagesCnameIntents {inherit topology;};
            normalized = self.lib.projections.normalize {inherit topology;};
          in
            pkgs.runCommand "fleetix-lib-helpers" {} ''
              test "${toString (import ./tests/model-roles.nix {inherit (self.lib) modelRoles;})}" = "1"
              test "${toString (import ./tests/local-http-backend.nix {
                inherit topology;
                inherit (nixpkgs) lib;
                inherit (self.lib.services) resolveLocalHttpBackend;
              })}" = "1"
              test "${toString (import ./tests/hitkeep.nix {
                inherit (nixpkgs) lib;
                inherit (self.lib) hitkeep;
              })}" = "1"
              test "${self.lib.hosts.resolveHostAddress {
                inherit topology;
                hostName = "hub";
                policy = ["lan"];
              }}" = "192.0.2.10"
              test "${self.lib.hosts.resolveHostAddress {
                inherit topology;
                hostName = "spoke";
                policy = ["direct-link"];
              }}" = "203.0.113.2"
              test "${(self.lib.hosts.vpnProfile {
                inherit topology;
                hostName = "hub";
                profileName = "example";
              }).connection.type}" = "wireguard"
              test "${endpoint.name}" = "photos-lan"
              test "${endpoint.targetHost}" = "hub"
              test "${toString (map (e: e.name) proxyEndpoints)}" = "photos-lan photos-standby"
              test "${
                if missingEndpoint == null
                then "null"
                else "unexpected"
              }" = "null"
              test "${self.lib.domains.zoneForHost {
                inherit topology;
                fqdn = "host.internal.example.test";
              }}" = "internal.example.test"
              test "${self.lib.domains.relativeName {
                fqdn = "wg.example.test";
                zone = "example.test";
              }}" = "wg"
              test "${toString (builtins.length addressExcludes)}" = "4"
              test "${(builtins.elemAt addressExcludes 0).name}" = "@"
              test "${(builtins.elemAt addressExcludes 2).name}" = "wg"
              test "${toString (builtins.length internalAddressExcludes)}" = "2"
              test "${(builtins.elemAt internalAddressExcludes 0).name}" = "host"
              test "${(self.lib.services.serviceHosts {inherit topology;}).photos}" = "photos.example.test"
              test "${toString (builtins.length serviceIntents)}" = "2"
              test "${(builtins.elemAt serviceIntents 1).relativeName}" = "photos"
              test "${(builtins.elemAt serviceIntents 1).target}" = "example.test"
              test "${toString (builtins.elemAt serviceIntents 1).proxied}" = "1"
              test "${(builtins.elemAt pagesIntents 0).relativeName}" = "docs"
              test "${(builtins.elemAt pagesIntents 0).target}" = "example.github.io"
              test "${normalized.hosts.hub.linkAddresses.mesh}" = "198.51.100.5"
              test "${toString (self.lib.links.hostsShareLink {
                inherit topology;
                linkName = "direct-link";
                hostNames = ["hub" "spoke"];
              })}" = "1"
              test "${toString (self.lib.links.hostsShareLink {
                inherit topology;
                linkName = "mesh";
                hostNames = ["hub" "spoke"];
              })}" = ""
              test "${normalized.domains.serviceHosts.photos}" = "photos.example.test"
              test "${normalized.links.mesh.serverAddress}" = "198.51.100.5"
              test "${normalized.services.endpointByName.photos.targetHost}" = "hub"
              test "${(builtins.head normalized.services.siteByName.photos.routes).action.type}" = "proxy"
              test "${toString (builtins.hasAttr "__pkl_class" (builtins.head normalized.services.siteByName.photos.routes).action)}" = ""
              test "${(self.lib.services.endpointsForHost {
                inherit topology;
                hostName = "hub";
              }).photos-lan.bind}" = "lan"
              touch $out
            '';

          module-integration-fixtures = let
            topology = {
              hosts.demo.system = "x86_64-linux";
              links.mesh = {subnet = "10.0.0.0/24";};
              links.lan = {subnet = "192.0.2.0/24";};
              domains.zones = ["example.test"];
              services = {};
              deployment.localAccess.edge-lan = {
                clients = ["demo"];
                targetHost = "edge";
                preferredLink = "lan";
                fallbackLink = "mesh";
                tcpPorts = [443];
              };
            };
            nixos = nixpkgs.lib.evalModules {
              modules = [
                assertionsModule
                self.nixosModules.topology
                {
                  fleetix.enable = true;
                  fleetix.value = topology;
                }
              ];
            };
            integratedHome = nixpkgs.lib.evalModules {
              modules = [
                assertionsModule
                self.homeModules.topology
                {_module.args.osConfig = nixos.config;}
              ];
            };
            standaloneHome = nixpkgs.lib.evalModules {
              modules = [
                assertionsModule
                self.homeModules.topology
                {_module.args.osConfig = null;}
                {
                  fleetix.enable = true;
                  fleetix.value = topology;
                }
              ];
            };
            localAccessFixture = {
              hosts = {
                edge = {
                  system = "x86_64-linux";
                  network.lanIp = "192.0.2.1";
                  links.mesh.address = "10.0.0.1";
                };
                demo = {
                  system = "x86_64-linux";
                  network.lanIp = "192.0.2.2";
                  links.mesh.address = "10.0.0.2";
                };
              };
              links = {
                mesh.subnet = "10.0.0.0/24";
                lan.subnet = "192.0.2.0/24";
              };
              domains.zones = ["example.test"];
              services = {};
              deployment.localAccess.edge-lan = {
                clients = ["demo"];
                targetHost = "edge";
                preferredLink = "lan";
                fallbackLink = "mesh";
                tcpPorts = [443];
              };
            };
            localAccessStubs = {
              options.networking.hostName = nixpkgs.lib.mkOption {
                type = nixpkgs.lib.types.str;
                default = "";
              };
              options.networking.firewall.checkReversePath = nixpkgs.lib.mkOption {
                type = nixpkgs.lib.types.str;
                default = "strict";
              };
              options.networking.networkmanager.dispatcherScripts = nixpkgs.lib.mkOption {
                type = nixpkgs.lib.types.listOf nixpkgs.lib.types.attrs;
                default = [];
              };
              options.systemd.services = nixpkgs.lib.mkOption {
                type = nixpkgs.lib.types.attrsOf nixpkgs.lib.types.attrs;
                default = {};
              };
              options.systemd.timers = nixpkgs.lib.mkOption {
                type = nixpkgs.lib.types.attrsOf nixpkgs.lib.types.attrs;
                default = {};
              };
            };
            localAccess = nixpkgs.lib.evalModules {
              modules = [
                assertionsModule
                localAccessStubs
                {_module.args.pkgs = pkgs;}
                self.nixosModules.topology
                self.nixosModules.local-access
                {
                  networking.hostName = "demo";
                  fleetix.enable = true;
                  fleetix.value = localAccessFixture;
                  fleetix.localAccess.enable = true;
                }
              ];
            };
          in
            pkgs.runCommand "fleetix-module-integration-fixtures" {} ''
              test "${toString (builtins.hasAttr "fleetix" nixos.config)}" = 1
              test "${nixos.config.fleetix.topology.hosts.demo.system}" = x86_64-linux
              test "${integratedHome.config.fleetix.topology.hosts.demo.system}" = x86_64-linux
              test "${standaloneHome.config.fleetix.topology.hosts.demo.system}" = x86_64-linux
              test "${toString localAccess.config.networking.firewall.checkReversePath}" = loose
              grep -q "fleetix-local-access" "${localAccess.config.systemd.services.fleetix-local-access.serviceConfig.ExecStart}"
              touch $out
            '';
        }
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          deployment-runtime = import ./tests/deployment-vm.nix {
            inherit pkgs;
            worker = self.packages.${system}.fleetix-deploy;
          };
        }
        // releaseBuilds.${system}.checks
    );

    devShells = forSystems (
      system: let
        pkgs = pkgsFor system;
        toolchain = harbor-rs.lib.mkToolchain {
          inherit pkgs;
          toolchainProfile = "nightly";
        };
        cargoConfig = harbor-rs.lib.mkCargoConfig {inherit pkgs;};
        cross = harbor-rs.lib.mkCross {inherit pkgs system;};
        compatShell = channel: let
          toolchain = pkgs.rust-bin.stable.${channel}.default;
          cargoConfig = harbor-rs.lib.mkCargoConfig {
            inherit pkgs;
            channel = "stable";
          };
          cross = harbor-rs.lib.mkCross {
            inherit pkgs system;
            enableOsxcross = false;
          };
        in
          harbor-rs.lib.mkDevShell {
            inherit pkgs;
            craneLib = (crane.mkLib pkgs).overrideToolchain (_: toolchain);
            inherit cargoConfig cross;
            packages = [toolchain pkgs.pkl];
            extraEnv = {
              RUSTFLAGS = "";
              CARGO_ENCODED_RUSTFLAGS = "";
            };
            enableWindowsEnv = false;
            enableOsxcrossEnv = false;
          };
      in
        (harbor-rs.lib.mkDevShells {
          inherit pkgs cross cargoConfig;
          inherit (toolchain) craneLib;
          packages = [(treefmtFor system).config.build.wrapper pkgs.pkl];
        })
        // {
          docs = compatShell "1.96.1";
          stable = compatShell "1.96.1";
          msrv = compatShell "1.88.0";
        }
    );
  };
}
