{
  description = "Universal Nix Orchestration & Deployment Engine (nod)";

  inputs = {
    nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs =
    { self, nixpkgs-unstable, ... }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs-unstable {
        inherit system;
        config.allowUnfree = true;
      };
      lib = nixpkgs-unstable.lib;
      nod = self.packages.${system}.default;

      mkModuleConfig = extra: lib.nixosSystem {
        inherit system;
        modules = [
          self.nixosModules.default
          ({ ... }: {
            system.stateVersion = "24.11";
            fileSystems."/" = {
              device = "/dev/null";
              fsType = "ext4";
            };
            boot.loader.grub.enable = false;
          })
          extra
        ];
      };
      mkDeviceImageConfig = extra: lib.nixosSystem {
        inherit system;
        modules = [
          self.nixosModules.default
          ({ ... }: {
            system.stateVersion = "24.11";
            networking.hostName = "device";
          })
          extra
        ];
      };
      moduleDeviceImageDisabledBaseline = lib.nixosSystem {
        inherit system;
        modules = [
          self.nixosModules.default
          ({ ... }: {
            system.stateVersion = "24.11";
            fileSystems."/" = {
              device = "/dev/null";
              fsType = "ext4";
            };
            boot.loader.grub.enable = false;
            disabledModules = [ ./modules/nixos/device-image.nix ];
          })
        ];
      };
      moduleDeviceImageEnabled = mkDeviceImageConfig ({ ... }: {
        nod.deviceImage.enable = true;
      });
      moduleDeviceImageEspLabel = mkDeviceImageConfig ({ ... }: {
        nod.deviceImage.enable = true;
        nod.deviceImage.layout.espLabel = "ESP";
      });
      moduleDeviceImageRootLabel = mkDeviceImageConfig ({ ... }: {
        nod.deviceImage.enable = true;
        nod.deviceImage.layout.rootLabel = "nixos";
      });
      moduleDeviceImageNodeId = mkDeviceImageConfig ({ ... }: {
        nod.deviceImage.enable = true;
        nod.node.identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
      });
      moduleDeviceImageSecretStore = mkDeviceImageConfig ({ ... }: {
        nod.deviceImage.enable = true;
        nod.node.identity.keyPath = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-secret-node.key";
      });
      moduleDeviceImageOverwriteAllow = mkDeviceImageConfig ({ ... }: {
        nod.deviceImage.enable = true;
        nod.deviceImage.install.overwrite = "allow";
      });
      moduleDeviceImageBadRoot = mkModuleConfig ({ ... }: {
        nod.deviceImage.enable = true;
      });
      moduleBootAssessmentDisabledBaseline = lib.nixosSystem {
        inherit system;
        modules = [
          self.nixosModules.default
          ({ ... }: {
            system.stateVersion = "24.11";
            fileSystems."/" = {
              device = "/dev/null";
              fsType = "ext4";
            };
            boot.loader.grub.enable = false;
            boot.loader.systemd-boot.enable = true;
            disabledModules = [ ./modules/nixos/boot-assessment.nix ];
          })
        ];
      };
      moduleBootAssessmentDisabled = mkModuleConfig ({ ... }: {
        boot.loader.systemd-boot.enable = true;
        nod.bootAssessment.enable = false;
      });
      moduleBootAssessmentEnabled = mkModuleConfig ({ ... }: {
        boot.loader.systemd-boot.enable = true;
        nod.bootAssessment = {
          enable = true;
          tries = 4;
          requiredUnits = [ "nod-daemon.service" "podman-web.service" ];
          settleSecs = 12;
          timeoutSecs = 120;
          panicRebootSecs = 7;
          rebootOnFailure = false;
          watchdog.runtimeSecs = 45;
          rebootAfterBootChange = true;
        };
      });
      moduleBootAssessmentDaemon = mkModuleConfig ({ ... }: {
        boot.loader.systemd-boot.enable = true;
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.bootAssessment.enable = true;
      });
      moduleBootAssessmentNoSystemdBoot = mkModuleConfig ({ ... }: {
        nod.bootAssessment.enable = true;
      });
      moduleBootAssessmentGrub = mkModuleConfig ({ lib, ... }: {
        boot.loader.systemd-boot.enable = true;
        boot.loader.grub.enable = lib.mkForce true;
        nod.bootAssessment.enable = true;
      });
      # Synthetic nixpkgs without systemd-boot.bootCounting: the module must
      # fail its assertion with the readable nixpkgs message instead of
      # failing evaluation on an unknown option.
      moduleBootAssessmentOlderNixpkgs = (lib.evalModules {
        specialArgs = {
          pkgs = pkgs // {
            path = ./tests/fixtures/no-boot-counting;
          };
        };
        modules = [
          ./modules/nixos/boot-assessment.nix
          ({ lib, ... }: {
            options.nod.deviceImage.enable = lib.mkOption {
              type = lib.types.bool;
              default = false;
            };
            options.nod.daemon.enable = lib.mkOption {
              type = lib.types.bool;
              default = false;
            };
            options.boot.loader.systemd-boot = lib.mkOption {
              type = lib.types.submodule {
                options.enable = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                };
              };
              default = { };
            };
            options.boot.loader.grub.enable = lib.mkOption {
              type = lib.types.bool;
              default = false;
            };
            options.boot.kernelParams = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
            };
            options.systemd.settings.Manager = lib.mkOption {
              type = lib.types.attrsOf lib.types.str;
              default = { };
            };
            options.systemd.services = lib.mkOption {
              type = lib.types.attrsOf lib.types.anything;
              default = { };
            };
            options.systemd.package = lib.mkOption {
              type = lib.types.anything;
              default = "";
            };
            options.environment.etc = lib.mkOption {
              type = lib.types.attrsOf lib.types.anything;
              default = { };
            };
            options.assertions = lib.mkOption {
              type = lib.types.listOf lib.types.anything;
              default = [ ];
            };
            config.nod.bootAssessment.enable = true;
          })
        ];
      }).config;
      moduleDeviceProfileDisabledBaseline = lib.nixosSystem {
        inherit system;
        modules = [
          self.nixosModules.default
          ({ ... }: {
            system.stateVersion = "24.11";
            fileSystems."/" = {
              device = "/dev/null";
              fsType = "ext4";
            };
            boot.loader.grub.enable = false;
            disabledModules = [ ./modules/nixos/device-profile.nix ];
          })
        ];
      };
      deviceProfileDigest = "sha256:" + lib.concatStrings (lib.replicate 64 "a");
      deviceProfileArchivePath = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-archive.tar";
      deviceProfileBase = {
        enable = true;
        image = {
          name = "registry:5000/fixture/app";
          digest = deviceProfileDigest;
        };
        containers.app = { };
      };
      mkDeviceProfile = profileExtra: mkModuleConfig ({ ... }: {
        nod.deviceProfile = lib.recursiveUpdate deviceProfileBase profileExtra;
      });
      moduleDeviceProfileDisabled = mkModuleConfig ({ ... }: {
        nod.deviceProfile.enable = false;
      });
      moduleDeviceProfileFixture = mkDeviceProfile {
        image.tag = "v1";
        registryAuth = {
          username = "fixture";
          passwordFile = "/run/secrets/registry-password";
        };
        environment = {
          APP_MODE = "production";
          HTTP_PORT = "8080";
        };
        environmentFiles = [ "/run/secrets/app.env" ];
        containers.app = {
          command = [
            "--listen"
            "8080"
          ];
          entrypoint = "/app/run.sh";
          ports = [
            { container = 8080; }
            {
              container = 9090;
              host = 9091;
              protocol = "udp";
              address = "0.0.0.0";
            }
          ];
          volumes = {
            cache = {
              path = "/cache";
              readOnly = true;
            };
            data = {
              path = "/data";
            };
          };
          user = {
            uid = 1000;
            gid = 1000;
          };
          network = "bridge";
          restart = "on-failure";
          resources.memoryMiB = 64;
          health = {
            http = {
              path = "/health";
            };
            tcpPort = 8080;
            startupSecs = 20;
            startTimeoutSecs = 240;
          };
        };
      };
      moduleDeviceProfilePull = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          capabilities.enabled = [ "store.pull" "exec.activate" "exec.health" "exec.status" ];
          authority.kind = "local_gitops";
          gitops.pull = {
            enabled = true;
            actions = [ "switch" ];
          };
        };
        nod.deviceProfile = lib.recursiveUpdate deviceProfileBase {
          containers.app = {
            ports = [ { container = 8080; } ];
            health = {
              http.path = "/health";
              tcpPort = 8080;
              startupSecs = 20;
              startTimeoutSecs = 240;
            };
          };
        };
      });
      moduleDeviceProfileHealthDisabled = mkDeviceProfile {
        containers.app = {
          ports = [ { container = 8080; } ];
          health = {
            enable = false;
            http = {
              path = "/health";
              port = 8080;
            };
            tcpPort = 9999;
            startupSecs = 45;
          };
        };
      };
      moduleDeviceProfileArchive = mkDeviceProfile {
        image = {
          digest = null;
          archive = deviceProfileArchivePath;
          tag = "archive";
        };
      };
      moduleDeviceProfileRestartNever = mkDeviceProfile {
        containers.app.restart = "never";
      };
      moduleDeviceProfilePathLiteral = mkDeviceProfile {
        registryAuth = {
          username = "fixture";
          passwordFile = ./pw;
        };
      };
      moduleDeviceProfileNoContainers = mkModuleConfig ({ ... }: {
        nod.deviceProfile = deviceProfileBase // {
          containers = { };
        };
      });
      moduleDeviceProfileBackendDocker = mkModuleConfig ({ ... }: {
        nod.deviceProfile = deviceProfileBase;
        virtualisation.oci-containers.backend = "docker";
      });
      deviceProfileNegativeFixtures = [
        {
          message = "nod.deviceProfile.containers is set while nod.deviceProfile.enable = false; set nod.deviceProfile.enable = true to activate the profile";
          system = mkDeviceProfile {
            enable = false;
          };
        }
        {
          message = "nod.deviceProfile.enable = true requires at least one container in nod.deviceProfile.containers";
          system = moduleDeviceProfileNoContainers;
        }
        {
          message = "nod.deviceProfile requires virtualisation.oci-containers.backend = \"podman\" (Docker is not supported in this slice)";
          system = moduleDeviceProfileBackendDocker;
        }
        {
          message = "nod.deviceProfile.image.name must be a fully qualified lowercase image name without tag or digest (registry/repository, max 255 characters)";
          system = mkDeviceProfile {
            image.name = "Registry:5000/Fixture/App";
          };
        }
        {
          message = "nod.deviceProfile.image.digest is required unless nod.deviceProfile.image.archive is set (pin a sha256 digest, for example from: skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>)";
          system = mkDeviceProfile {
            image = {
              digest = null;
              archive = null;
            };
          };
        }
        {
          message = "nod.deviceProfile.image must not set both digest and archive";
          system = mkDeviceProfile {
            image = {
              archive = deviceProfileArchivePath;
              tag = "archive";
            };
          };
        }
        {
          message = "nod.deviceProfile.image.digest must be sha256:<64 lowercase hex> (for example from: skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>)";
          system = mkDeviceProfile {
            image.digest = "sha256:not-a-digest";
          };
        }
        {
          message = "nod.deviceProfile.image.tag must match Docker tag grammar ^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$";
          system = mkDeviceProfile {
            image.tag = "bad tag";
          };
        }
        {
          message = "nod.deviceProfile.image.tag is required when nod.deviceProfile.image.archive is set (the archive is loaded as <name>:<tag>)";
          system = mkDeviceProfile {
            image = {
              digest = null;
              archive = deviceProfileArchivePath;
              tag = null;
            };
          };
        }
        {
          message = "nod.deviceProfile.registryAuth is not allowed when nod.deviceProfile.image.archive is set (archive images are loaded from the store, not pulled from a registry)";
          system = mkDeviceProfile {
            image = {
              digest = null;
              archive = deviceProfileArchivePath;
              tag = "archive";
            };
            registryAuth = {
              username = "fixture";
              passwordFile = "/run/secrets/registry-password";
            };
          };
        }
        {
          message = "nod.deviceProfile.registryAuth.passwordFile must not point into /nix/store (use a runtime secret path such as /run/secrets/registry-password)";
          system = mkDeviceProfile {
            registryAuth = {
              username = "fixture";
              passwordFile = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-registry-password";
            };
          };
        }
        {
          message = "nod.deviceProfile.environmentFiles must not point into /nix/store (use runtime secret paths such as /run/secrets/app.env)";
          system = mkDeviceProfile {
            environmentFiles = [ "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-app.env" ];
          };
        }
        {
          message = "nod.deviceProfile.stateDir must match ^/[A-Za-z0-9._/-]+$ and must not be \"/\" (choose a dedicated directory such as /var/lib/nod-profile)";
          system = mkDeviceProfile {
            stateDir = "/";
          };
        }
        {
          message = "nod.deviceProfile.stateDir must not be under /nix/store (profile state is runtime data, not store content)";
          system = mkDeviceProfile {
            stateDir = "/nix/store/profile-state";
          };
        }
        {
          message = "nod.deviceProfile.stateDir must not be under /var/lib/nod (the nod daemon owns that directory; use a separate path such as /var/lib/nod-profile)";
          system = mkDeviceProfile {
            stateDir = "/var/lib/nod/profile";
          };
        }
        {
          message = "nod.deviceProfile.environment.\"bad-key\" must match ^[A-Za-z_][A-Za-z0-9_]*$";
          system = mkDeviceProfile {
            environment."bad-key" = "x";
          };
        }
        {
          message = "nod.deviceProfile.containers.\"Bad_Name\" is not a valid container name (must match ^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$)";
          system = mkDeviceProfile {
            containers."Bad_Name" = { };
          };
        }
        {
          message = "nod.deviceProfile.containers.app.ports requires nod.deviceProfile.containers.app.network = \"bridge\"";
          system = mkDeviceProfile {
            containers.app = {
              network = "host";
              ports = [ { container = 8080; } ];
            };
          };
        }
        {
          message = "nod.deviceProfile.containers.app.ports address must be an IPv4 literal such as 127.0.0.1";
          system = mkDeviceProfile {
            containers.app.ports = [
              {
                container = 8080;
                address = "localhost";
              }
            ];
          };
        }
        {
          message = "nod.deviceProfile.containers.app.ports must not duplicate address, host port and protocol";
          system = mkDeviceProfile {
            containers.app.ports = [
              { container = 8080; }
              { container = 8080; }
            ];
          };
        }
        {
          message = "nod.deviceProfile.containers.app.volumes.\"Bad_Vol\" is not a valid volume name (must match ^[a-z][a-z0-9_-]{0,62}$)";
          system = mkDeviceProfile {
            containers.app.volumes."Bad_Vol" = {
              path = "/data";
            };
          };
        }
        {
          message = "nod.deviceProfile.containers.app.volumes must use unique container paths";
          system = mkDeviceProfile {
            containers.app.volumes = {
              first = {
                path = "/data";
              };
              second = {
                path = "/data";
              };
            };
          };
        }
        {
          message = "nod.deviceProfile.containers.app.health.http requires a published TCP port or network = \"host\" (set nod.deviceProfile.containers.app.health.http.port or publish a TCP host port)";
          system = mkDeviceProfile {
            containers.app.health.http = {
              path = "/";
              port = 8080;
            };
          };
        }
        {
          message = "nod.deviceProfile.containers.app.health.http is not allowed when nod.deviceProfile.containers.app.network = \"none\"";
          system = mkDeviceProfile {
            containers.app = {
              network = "none";
              health.http = {
                path = "/";
                port = 8080;
              };
            };
          };
        }
        {
          message = "nod.deviceProfile.containers.app.health.tcpPort requires a published TCP port or network = \"host\"";
          system = mkDeviceProfile {
            containers.app.health.tcpPort = 8080;
          };
        }
        {
          message = "nod.deviceProfile.containers.app.health.tcpPort is not allowed when nod.deviceProfile.containers.app.network = \"none\"";
          system = mkDeviceProfile {
            containers.app = {
              network = "none";
              health.tcpPort = 8080;
            };
          };
        }
        {
          message = "nod.deviceProfile.containers.app.health.http.port is required when nod.deviceProfile.containers.app.network = \"host\"";
          system = mkDeviceProfile {
            containers.app = {
              network = "host";
              health.http.path = "/";
            };
          };
        }
      ];
      moduleEnabled = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
          configFile = "/etc/nod/config.toml";
          policyFile = "/etc/nod/policy.toml";
          eventNotify = "/run/current-system/sw/bin/true";
          stateDir = "/var/lib/nod";
          socket = "/run/nod/test.sock";
          user = "nodsvc";
          group = "nodsvc";
          timeoutStopSec = 45;
          extraArgs = [ "--verbose" ];
        };
        nod.node = {
          integrations.reconcile = true;
          gitops = {
            remote = "upstream";
            branch = "prod";
            flakePath = "/srv/nod";
            intervalSecs = 30;
            gateIntervalSecs = 10;
            offlineBackoffSecs = 20;
            offlineBackoffMaxSecs = 600;
            goneAfterSecs = 3600;
            jitterPercent = 5;
            targets = [ "target" ];
            all = false;
            tag = "prod";
            role = "server";
            strategy = "canary";
            batchSize = 2;
            concurrency = 3;
            failFast = true;
            autoRollback = false;
            canaryHoldSecs = 45;
            requireCanaryHealthy = true;
            allowDowngrade = true;
            requireSignature = true;
            lastHosts = [ "target" ];
            build = {
              pool = [ "tag:builder" "role:gpu-builder" "local" "target" ];
              allowSelfBuild = false;
              allowLocalFallback = false;
              maxParallel = 2;
            };
          };
        };
      });
      moduleDefault = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
        };
      });
      moduleDisabled = mkModuleConfig ({ ... }: { });
      moduleMissing = mkModuleConfig ({ ... }: {
        nod.daemon.enable = true;
      });
      modulePolicy = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
          policyFile = "/srv/nod/policy.toml";
        };
      });
      moduleRuntimeOnly = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
      });
      modulePull = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          capabilities.enabled = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.status" ];
          authority.kind = "local_gitops";
          gitops.pull = {
            enabled = true;
            actions = [ "switch" "rollback" ];
          };
        };
      });
      moduleProviderLoop = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          configFile = "/etc/nod/providers.toml";
        };
        nod.node.integrations.reconcile = true;
      });
      moduleGitopsNoFlake = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node.gitops.targets = [ "target" ];
      });
      modulePullNoAuthority = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node.gitops.pull.enabled = true;
      });
      moduleProviderNoPath = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node.integrations.reconcile = true;
      });
      integrationProviderFixture = pkgs.runCommand "nod-provider-fixture" { } (
        ''
          mkdir -p $out/bin
          cat > $out/bin/nod-provider-fixture <<'EOF'
          #!${pkgs.runtimeShell}
          exit 0
          EOF
          chmod +x $out/bin/nod-provider-fixture
        ''
      ) // { meta.mainProgram = "nod-provider-fixture"; };
      integrationDesiredFixture = pkgs.writeText "integration-desired.json" "{}";
      integrationEnvFixture = pkgs.writeText "integration.env" "TOKEN=fixture\n";
      moduleIntegrations = lib.nixosSystem {
        inherit system;
        modules = [
          self.nixosModules.default
          self.nixosModules.fleet
          ({ ... }: {
            system.stateVersion = "24.11";
            fileSystems."/" = {
              device = "/dev/null";
              fsType = "ext4";
            };
            boot.loader.grub.enable = false;
            nod.daemon = {
              enable = true;
              package = nod;
              flakePath = "/srv/nod";
            };
            services.nod.integrations.example = {
              provider = integrationProviderFixture;
              desired = "${integrationDesiredFixture}";
              environmentFiles = [ "${integrationEnvFixture}" ];
              apply = true;
              interval = 60;
              timeout = 30;
              order = "before-hosts";
              failurePolicy = "continue";
              runsOn = "node-a";
              env = [ "TOKEN" ];
              policy = {
                protect = [ "keep" ];
                maxDeletions = 1;
              };
            };
          })
        ];
      };
      moduleBuilder = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          store.serve.enabled = true;
          build = {
            adapters = [ "nix" ];
            slots = 2;
            leaseTtlSecs = 90;
            leaseRenewIntervalSecs = 30;
            maxParallel = 6;
            maxRetries = 3;
            stepTimeoutSecs = 900;
            minFreeBytes = 0;
            campaignRetentionSecs = 3600;
            pullMode = false;
            defaultVerification = "content-addressed";
            batching = {
              enabled = true;
              maxStepsPerBatch = 4;
              maxTotalSlots = 8;
            };
            coordinatorQuotas = { "node:coordinator" = 2; };
            platforms = [ "x86_64-linux" ];
            features = [ "kvm" ];
            adapterSettings = { rebuild_verify_names = "leaf"; };
          };
        };
      });
      moduleDistributedGitops = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          store.serve.enabled = true;
          build = {
            adapters = [ "nix" ];
            slots = 1;
            leaseTtlSecs = 60;
            leaseRenewIntervalSecs = 20;
            maxParallel = 4;
            maxRetries = 2;
            stepTimeoutSecs = 1800;
            minFreeBytes = 0;
            campaignRetentionSecs = 604800;
            pullMode = false;
            defaultVerification = "trusted-builder";
            platforms = [ "x86_64-linux" ];
          };
          gitops = {
            targets = [ "target" ];
            build = {
              pool = [ "tag:builder" ];
              allowSelfBuild = false;
              allowLocalFallback = false;
              maxParallel = 2;
              distributed = "required";
              verification = "content-addressed";
            };
          };
        };
      });
      moduleNonParticipating = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node.capabilities.enabled = [ "exec.status" ];
      });
      moduleInvalidPortRange = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node.transport.iroh = {
          enabled = true;
          port = 4105;
          standalonePortRange = {
            start = 4101;
            end = 4109;
          };
        };
      });
      moduleInvalidPortRangeSpan = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node.transport.iroh = {
          enabled = true;
          standalonePortRange = {
            start = 4101;
            end = 4117;
          };
        };
      });
      moduleBuildNoAdapters = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          store.serve.enabled = true;
          build.adapters = [ ];
        };
      });
      moduleBuildNoArtifacts = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          store.serve.enabled = true;
          build.adapters = [ "nix" ];
        };
      });
      moduleBuildNoStoreServe = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          build.adapters = [ "nix" ];
        };
      });
      moduleStorePullNoIdentity = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          capabilities.enabled = [ "store.pull" ];
          transport.iroh.enabled = true;
        };
      });
      moduleStorePullNoIroh = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          capabilities.enabled = [ "store.pull" ];
        };
      });
      moduleGitopsPullNoIdentity = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          capabilities.enabled = [ "store.pull" ];
          transport.iroh.enabled = true;
          authority.kind = "local_gitops";
          gitops.pull = {
            enabled = true;
            actions = [ "switch" ];
          };
        };
      });
      customerHeldBase = {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          capabilities.enabled = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.status" ];
          authority = {
            kind = "customer_held";
            coordinatorNodeId = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
            authorizationKeys = [
              "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"
              "8a875fff1eb38451577acd5afee405456568dd7c89e090863a0557bc7af49f17"
            ];
          };
          gitops.pull = {
            enabled = true;
            actions = [ "switch" ];
          };
        };
      };
      moduleCustomerHeld = mkModuleConfig ({ ... }: customerHeldBase);
      moduleCustomerHeldBadKeys = mkModuleConfig ({ ... }: lib.recursiveUpdate customerHeldBase {
        nod.node.authority.authorizationKeys = [
          "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"
        ];
      });
      moduleCustomerHeldOverlap = mkModuleConfig ({ ... }: lib.recursiveUpdate customerHeldBase {
        nod.node.authority.authorizationKeys = [
          "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
          "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"
        ];
      });
      moduleCustomerHeldScope = mkModuleConfig ({ ... }: lib.recursiveUpdate customerHeldBase {
        nod.node.gitops.targets = [ "target" ];
      });
      moduleCustomerHeldPolicy = mkModuleConfig ({ ... }: lib.recursiveUpdate customerHeldBase {
        nod.node.policy.trustAnchors = [ "8a875fff1eb38451577acd5afee405456568dd7c89e090863a0557bc7af49f17" ];
      });
      moduleCustomerHeldWrongKindFields = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          transport.iroh.enabled = true;
          capabilities.enabled = [ "store.pull" "exec.activate" "exec.rollback" "exec.health" "exec.status" ];
          authority = {
            kind = "local_gitops";
            authorizationKeys = [
              "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"
              "8a875fff1eb38451577acd5afee405456568dd7c89e090863a0557bc7af49f17"
            ];
          };
          gitops.pull = {
            enabled = true;
            actions = [ "switch" ];
          };
        };
      });
      moduleBuilderNoIdentity = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          transport.iroh.enabled = true;
          store.serve.enabled = true;
          build.adapters = [ "nix" ];
        };
      });
      moduleBuilderNoIroh = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          store.serve.enabled = true;
          build.adapters = [ "nix" ];
        };
      });
      moduleDistributedGitopsNoPreconditions = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
        };
        nod.node = {
          store.serve.enabled = true;
          build.adapters = [ "nix" ];
          gitops = {
            targets = [ "target" ];
            build.distributed = "required";
          };
        };
      });
      moduleGitopsDistributedNoBuild = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
        };
        nod.node.gitops = {
          targets = [ "target" ];
          build.distributed = "auto";
        };
      });
      moduleGitopsVerifyWithoutDistributed = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
        };
        nod.node.gitops = {
          targets = [ "target" ];
          build.verification = "content-addressed";
        };
      });
      moduleCoordinatorEnrollment = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity = {
            keyPath = "/var/lib/nod/private/node.key";
            nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          };
          trust = {
            tenant = "acme";
            trustDomain = "default";
          };
          coordinator = {
            enabled = true;
            nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
            addresses = [ "https://coord.example.org" ];
            enrollment = {
              enabled = true;
              pendingTtlSecs = 7200;
              maxPendingDevices = 8;
              maxTokens = 16;
              rateLimitPerMinute = 5;
            };
          };
        };
      });
      moduleEnrollmentRemoteInvalid = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node.enrollment = {
          remote = true;
          displayLabel = "bad\tlabel";
          retryIntervalSecs = 0;
          maxBackoffSecs = 4000;
        };
      });
      moduleCoordinatorEnrollmentInvalid = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
        };
        nod.node = {
          identity.nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          trust.tenant = "acme";
          coordinator = {
            enabled = false;
            nodeId = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
            enrollment = {
              enabled = true;
              pendingTtlSecs = 10;
              maxPendingDevices = 0;
              maxTokens = 70000;
              rateLimitPerMinute = 0;
            };
          };
        };
      });
      moduleNode = mkModuleConfig ({ ... }: {
        nod.daemon = {
          enable = true;
          package = nod;
          flakePath = "/srv/nod";
        };
        nod.roles = [ "gpu-builder" "cache" ];
        nod.availability = "intermittent";
        nod.expectedCapabilities = [ "exec.build" "exec.activate" ];
        nod.node = {
          labels = { region = "eu"; };
          tags = [ "prod" ];
          roles = [ "executor" ];
          peers = {
            builder = {
              nodeId = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
              endpoint = "nod-iroh:v1:ticket";
              expectedCapabilities = [ "exec.build" ];
              namespaces = [ "acme" ];
              storeServe = true;
              maxConcurrentRequests = 4;
              maxBytesPerSec = 1048576;
            };
          };
          identity = {
            keyPath = "/var/lib/nod/private/node.key";
            nodeId = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
          };
          enrollment = {
            tokenFile = "/run/secrets/enroll-token";
            coordinatorNodeId = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
            coordinatorAddresses = [ "https://coord.example.org" ];
            trustAnchor = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
            remote = true;
            displayLabel = "Fixture Device";
            retryIntervalSecs = 2;
            maxBackoffSecs = 10;
          };
          trust = {
            tenant = "acme";
            trustDomain = "default";
            trustAnchors = [ "8a875fff1eb38451577acd5afee405456568dd7c89e090863a0557bc7af49f17" ];
          };
          capabilities.enabled = [ "exec.status" "transport.iroh" "store.pull" "store.serve" "exec.activate" "exec.rollback" "exec.health" ];
          transport.iroh = {
            enabled = true;
            relayMode = "configured";
            relayUrls = [ "https://relay.example.org" ];
            relayTlsRoots = [ "/etc/nod/relay-ca.pem" ];
            standalonePortRange = {
              start = 4101;
              end = 4109;
            };
            maxConnections = 16;
            maxStreams = 32;
          };
          transport.tlsFallback = {
            enabled = false;
            endpoint = "https://gateway.example.org";
          };
          policy = {
            trustAnchors = [ "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1" ];
          };
          integrations = {
            reconcile = true;
          };
          providers = {
            configDir = "/etc/nod/providers";
            enabled = [
              {
                name = "cloudflare";
                command = "/run/current-system/sw/bin/nod-provider-cloudflare";
                capabilities = [ "provider.run" ];
              }
            ];
          };
          gitops = {
            remote = "origin";
            branch = "main";
            flakePath = "/srv/nod";
            intervalSecs = 30;
            targets = [ "target" ];
            build = {
              pool = [ "tag:builder" "role:gpu-builder" "local" "target" ];
              allowSelfBuild = false;
              allowLocalFallback = false;
              maxParallel = 2;
            };
            pull = {
              enabled = true;
              actions = [ "switch" "rollback" ];
            };
          };
          coordinator = {
            enabled = true;
            nodeId = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
          };
          authority = {
            kind = "coordinator";
            coordinatorNodeId = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
          };
          lease = {
            ttlSecs = 60;
            renewIntervalSecs = 20;
          };
          exec.command = {
            enabled = false;
            timeoutSecs = 30;
          };
          artifacts = {
            enabled = true;
            cacheDir = "/var/lib/nod/artifacts";
            maxBlobBytes = 1048576;
            maxChunkBytes = 65536;
            maxChunks = 4096;
            maxParallelPulls = 3;
            maxManifestBytes = 1048576;
            requireManifestSignature = true;
            trustedNodes = [ "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c" ];
            httpCache = {
              baseUrl = "http://127.0.0.1:8080";
              timeoutSecs = 5;
            };
          };
          cache = {
            enabled = true;
            namespace = "acme";
            cacheDir = "/var/lib/nod/cache";
            chunkPool = "shared";
            compression = "zstd";
            compressionLevel = 5;
            defaultCompression = "none";
            uploadTxnTtlSecs = 1200;
            gcGraceSecs = 3600;
            stage = {
              maxBytes = 1048576;
              maxDiskPercent = 50;
              ttlSecs = 120;
              maxConcurrentTransfers = 2;
              cleanupIntervalSecs = 15;
            };
            fetch = {
              maxParallelChunks = 4;
              maxParallelSources = 3;
              availabilityTtlSecs = 60;
              availabilityMaxEntries = 64;
              requestTimeoutSecs = 10;
              quarantineSecs = 30;
            };
            signingKeyPaths = [ "/var/lib/nod/private/cache.key" ];
            upstreamHttpCaches = [
              {
                baseUrl = "http://127.0.0.1:8081";
                timeoutSecs = 5;
              }
            ];
            chunking = {
              min = 4096;
              avg = 8192;
              max = 16384;
            };
            quota = {
              maxBytes = 10485760;
              maxManifests = 100;
              maxChunks = 1000;
              maxPins = 50;
            };
            limits = {
              maxNarBytes = 1048576;
              maxChunkBytes = 65536;
              maxChunks = 128;
              maxManifestBytes = 1048576;
              maxNarinfoBytes = 65536;
              maxClosurePaths = 64;
            };
            trust = {
              trustedNixKeys = [ "nod-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" ];
              trustedBuilders = [ "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c" ];
              requireManifestSignature = true;
              requireNixSignatures = false;
              allowUnsigned = false;
              conflictPolicy = "quarantine";
              proofOfPossession = "disabled";
              requireClosureComplete = true;
            };
            http = {
              enabled = true;
              listen = "127.0.0.1:8082";
              readPolicy = "public";
              authFile = "/var/lib/nod/private/cache-auth.json";
              allowAgentTokens = false;
              maxBodyBytes = 2097152;
              rateLimitPerSec = 50;
              maxConcurrentRequests = 8;
              stagingTtlSecs = 60;
              priority = 40;
            };
            peer = {
              enabled = true;
              maxBytes = 16777216;
              maxDiskPercent = 40;
              namespaces = [ "acme" ];
              allowStorePaths = [ "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-artifact" ];
              ttlSecs = 7200;
              maxConcurrentRequests = 4;
              maxRequestsPerSec = 25;
              maxBytesPerSec = 524288;
              maxManifests = 128;
              evictionPolicy = "fifo";
            };
            seeding = {
              wavePreference = true;
              rolloutWave = 2;
              rollback = true;
              maxChunksPerPeer = 16;
              maxParallelChunksPerPeer = 2;
              publishAvailability = false;
            };
            prefetch = {
              enabled = true;
              namespaces = [ "acme" ];
              allowStore = false;
              allowTier1b = true;
              maxPaths = 32;
            };
            signing = {
              primaryKey = "cache-old-1";
              overlapKeys = [ "cache-new-2" ];
            };
            storage = {
              backend = "s3";
              s3 = {
                endpoint = "http://127.0.0.1:9000";
                bucket = "nod-cache";
                prefix = "fleet/cache";
                region = "us-east-1";
                pathStyle = true;
                accessKeyIdEnv = "NOD_S3_ACCESS_KEY_ID";
                secretAccessKeyEnv = "NOD_S3_SECRET_ACCESS_KEY";
                timeoutSecs = 15;
                connectTimeoutSecs = 3;
                maxRetries = 4;
                retryBackoffMs = 250;
                multipartThresholdBytes = 8388608;
                multipartPartSizeBytes = 8388608;
                readYourWrites = true;
              };
            };
            scrub = {
              enabled = true;
              intervalSecs = 600;
              verifyVariants = false;
              autoRepair = true;
            };
            buildThrough = {
              enabled = true;
              namespaces = [ "acme" ];
              builders = [
                {
                  nodeId = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
                  endpoint = "nod-iroh:v1:ticket";
                  capabilities = [ "exec.build" "store.serve" ];
                  namespaces = [ "acme" ];
                  maxConcurrentBuilds = 1;
                  maxRequestsPerSec = 5;
                  timeoutSecs = 120;
                }
              ];
              maxConcurrentBuilds = 1;
              maxRequestsPerSec = 2;
              timeoutSecs = 300;
              negativeCacheTtlSecs = 30;
              negativeCacheMaxEntries = 32;
              recursionBudget = 16;
              allowedDerivers = [ "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-build.drv" ];
              allowedStorePaths = [ "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-artifact" ];
              minFreeBytes = 1048576;
              signOutputs = true;
            };
          };
          store = {
            nixStoreRoot = "/var/lib/nod/custom-store";
            stateDir = "/var/lib/nod/store-state";
            serve = {
              enabled = true;
              servePaths = [ "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-artifact" ];
              maxConcurrentExports = 4;
              maxRequestsPerSec = 20;
              maxBandwidthBytesPerSec = 1048576;
              manifestCacheEntries = 32;
              tempDir = "/var/tmp/nod-store";
            };
            trust = {
              trustedNodes = [ "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c" ];
              trustedNixKeys = [ "nod-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" ];
              revokedNixKeys = [ "old-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" ];
              requireManifestSignature = true;
              requireNixSignatures = false;
              contentAddressedExempt = true;
            };
            limits = {
              maxChunkBytes = 65536;
              maxChunks = 128;
              maxManifestBytes = 1048576;
              maxNarBytes = 1048576;
              maxClosurePaths = 64;
              maxReferencesPerPath = 32;
              maxClosurePageEntries = 16;
              maxChunkRequestEntries = 8;
            };
            transfer = {
              maxParallelPaths = 2;
              maxParallelChunks = 4;
              maxSources = 2;
              requestTimeoutSecs = 10;
              pathTimeoutSecs = 120;
              quarantineSecs = 30;
              retryAttempts = 1;
            };
            staging = {
              maxBytes = 1048576;
              maxDiskPercent = 40;
              minFreeBytes = 1048576;
              ttlSecs = 120;
              maxConcurrentTransfers = 2;
              cleanupIntervalSecs = 15;
            };
            cleanup = {
              tempTtlSecs = 120;
              staleLeaseTtlSecs = 3600;
              publishedRootTtlSecs = 7200;
            };
          };
          audit.forward = {
            peer = "builder";
            intervalSecs = 7;
            maxRecords = 32;
            retryBackoffSecs = 3;
            maxBackoffSecs = 60;
          };
        };
      });
      enabledService = moduleEnabled.config.systemd.services.nod-daemon;
      defaultService = moduleDefault.config.systemd.services.nod-daemon;
      moduleExecStart = pkgs.writeText "nod-module-execstart"
        enabledService.serviceConfig.ExecStart;
      moduleCheck =
        assert moduleEnabled.config.nod.daemon.enable;
        assert moduleEnabled.config.nod.daemon.socket == "/run/nod/test.sock";
        assert enabledService.serviceConfig.WorkingDirectory == "/srv/nod";
        assert enabledService.serviceConfig.RuntimeDirectory == "nod";
        assert enabledService.serviceConfig.RuntimeDirectoryMode == "0750";
        assert enabledService.serviceConfig.RuntimeDirectoryPreserve == "yes";
        assert enabledService.serviceConfig.StateDirectory == "nod";
        assert enabledService.serviceConfig.StateDirectoryMode == "0750";
        assert enabledService.serviceConfig.UMask == "0007";
        assert enabledService.serviceConfig.User == "nodsvc";
        assert enabledService.serviceConfig.Group == "nodsvc";
        assert enabledService.serviceConfig.SupplementaryGroups == [ "nodsvc" ];
        assert enabledService.serviceConfig.Environment == [
          "HOME=/var/lib/nod"
        ];
        assert enabledService.serviceConfig.Restart == "on-failure";
        assert enabledService.serviceConfig.KillSignal == "SIGTERM";
        assert enabledService.serviceConfig.TimeoutStopSec == 45;
        assert builtins.length enabledService.path >= 6;
        assert moduleDefault.config.nod.daemon.user == "nod";
        assert moduleDefault.config.nod.daemon.group == "nod";
        assert moduleDefault.config.users.users ? nod;
        assert moduleDefault.config.users.groups ? nod;
        assert moduleDefault.config.users.users.nod.isSystemUser;
        assert !moduleDefault.config.users.users.nod.createHome;
        assert moduleDefault.config.users.users.nod.home == "/var/lib/nod";
        assert defaultService.serviceConfig.User == "nod";
        assert defaultService.serviceConfig.Group == "nod";
        assert defaultService.serviceConfig.SupplementaryGroups == [ "nod" ];
        assert defaultService.serviceConfig.RuntimeDirectoryPreserve == "yes";
        assert defaultService.serviceConfig.StateDirectoryMode == "0750";
        assert defaultService.serviceConfig.UMask == "0007";
        assert defaultService.serviceConfig.Environment == [
          "HOME=/var/lib/nod"
        ];
        assert builtins.elem "d /var/lib/nod 0750 nod nod -" moduleDefault.config.systemd.tmpfiles.rules;
        assert builtins.elem "d /var/lib/nod/private 0700 nod nod -" moduleDefault.config.systemd.tmpfiles.rules;
        assert builtins.elem "d /var/lib/nod/shared 2770 nod nod -" moduleDefault.config.systemd.tmpfiles.rules;
        assert !(moduleEnabled.config.users.users ? nod);
        assert !(moduleEnabled.config.users.groups ? nod);
        assert
          modulePolicy.config.environment.etc."nod/policy.toml".source == "/srv/nod/policy.toml";
        assert modulePolicy.config.environment.etc."nod/policy.toml".mode == "0644";
        assert moduleNode.config.nod.node.capabilities.enabled == [
          "exec.status"
          "transport.iroh"
          "store.pull"
          "store.serve"
          "exec.activate"
          "exec.rollback"
          "exec.health"
        ];
        assert moduleNode.config.nod.node.enrollment.remote;
        assert moduleNode.config.nod.node.enrollment.displayLabel == "Fixture Device";
        assert moduleNode.config.nod.node.enrollment.retryIntervalSecs == 2;
        assert moduleNode.config.nod.node.enrollment.maxBackoffSecs == 10;
        assert moduleDefault.config.nod.node.enrollment.remote == false;
        assert moduleDefault.config.nod.node.enrollment.displayLabel == null;
        assert moduleDefault.config.nod.node.enrollment.retryIntervalSecs == 5;
        assert moduleDefault.config.nod.node.enrollment.maxBackoffSecs == 300;
        assert moduleCoordinatorEnrollment.config.nod.node.coordinator.enrollment.enabled;
        assert moduleCoordinatorEnrollment.config.nod.node.coordinator.enrollment.pendingTtlSecs == 7200;
        assert moduleCoordinatorEnrollment.config.nod.node.coordinator.enrollment.maxPendingDevices == 8;
        assert moduleCoordinatorEnrollment.config.nod.node.coordinator.enrollment.maxTokens == 16;
        assert moduleCoordinatorEnrollment.config.nod.node.coordinator.enrollment.rateLimitPerMinute == 5;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleCoordinatorEnrollment.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleNode.config.assertions) == 0;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.enrollment.retryIntervalSecs must be 1..=300") moduleEnrollmentRemoteInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.enrollment.maxBackoffSecs must be >= retryIntervalSecs and <= 3600") moduleEnrollmentRemoteInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.enrollment.displayLabel must be 1..=64 printable characters without control characters") moduleEnrollmentRemoteInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.enrollment.remote = true requires tokenFile, coordinator pin, coordinatorAddresses, node identity, transport.iroh.enabled and trust tenant/trustDomain") moduleEnrollmentRemoteInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.coordinator.enrollment.enabled requires options.nod.node.coordinator.enabled = true") moduleCoordinatorEnrollmentInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.coordinator.nodeId must equal options.nod.node.identity.nodeId when coordinator.enrollment.enabled = true") moduleCoordinatorEnrollmentInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.coordinator.enrollment.pendingTtlSecs must be 3600..=2592000") moduleCoordinatorEnrollmentInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.coordinator.enrollment.maxPendingDevices must be 1..=10000") moduleCoordinatorEnrollmentInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.coordinator.enrollment.maxTokens must be 1..=65536") moduleCoordinatorEnrollmentInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.coordinator.enrollment.rateLimitPerMinute must be 1..=600") moduleCoordinatorEnrollmentInvalid.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.coordinator.enrollment.enabled requires trust.tenant and trust.trustDomain") moduleCoordinatorEnrollmentInvalid.config.assertions;
        assert moduleNode.config.nod.roles == [ "gpu-builder" "cache" ];
        assert moduleNode.config.nod.availability == "intermittent";
        assert moduleDefault.config.nod.availability == "always-on";
        assert moduleNode.config.nod.expectedCapabilities == [ "exec.build" "exec.activate" ];
        assert moduleNode.config.nod.node.peers.builder.nodeId == "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394";
        assert moduleNode.config.nod.node.transport.iroh.relayMode == "configured";
        assert moduleNode.config.nod.node.transport.iroh.relayTlsRoots == [ "/etc/nod/relay-ca.pem" ];
        assert moduleNode.config.nod.node.transport.iroh.standalonePortRange == {
          start = 4101;
          end = 4109;
        };
        assert moduleDefault.config.nod.node.transport.iroh.standalonePortRange == null;
        assert moduleNode.config.nod.node.audit.forward.peer == "builder";
        assert moduleNode.config.nod.node.audit.forward.maxRecords == 32;
        assert moduleNode.config.nod.node.cache.enabled == true;
        assert moduleNode.config.nod.node.cache.namespace == "acme";
        assert moduleNode.config.nod.node.cache.http.enabled == true;
        assert moduleNode.config.nod.node.cache.http.listen == "127.0.0.1:8082";
        assert moduleNode.config.nod.node.store.serve.enabled == true;
        assert moduleNode.config.nod.node.store.serve.servePaths == [ "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-artifact" ];
        assert moduleNode.config.nod.node.store.trust.trustedNodes != [ ];
        assert moduleNode.config.nod.node.store.nixStoreRoot == "/var/lib/nod/custom-store";
        assert moduleNode.config.nod.node.cache.stage.maxBytes == 1048576;
        assert moduleNode.config.nod.node.cache.fetch.maxParallelSources == 3;
        assert moduleNode.config.nod.node.cache.signing.primaryKey == "cache-old-1";
        assert moduleNode.config.nod.node.cache.signing.overlapKeys == [ "cache-new-2" ];
        assert moduleNode.config.nod.node.cache.buildThrough.enabled == true;
        assert moduleNode.config.nod.node.cache.buildThrough.maxConcurrentBuilds == 1;
        assert moduleNode.config.nod.node.cache.buildThrough.builders != [ ];
        assert moduleNode.config.nod.node.cache.storage.backend == "s3";
        assert moduleNode.config.nod.node.cache.storage.s3.bucket == "nod-cache";
        assert moduleNode.config.nod.node.cache.scrub.enabled == true;
        assert moduleNode.config.nod.node.cache.scrub.autoRepair == true;
        assert moduleDefault.config.nod.node.cache.signing.primaryKey == null;
        assert moduleDefault.config.nod.node.cache.buildThrough.enabled == false;
        assert moduleDefault.config.nod.node.cache.storage.backend == "local";
        assert moduleDefault.config.nod.node.cache.scrub.enabled == false;
        assert moduleNode.config.nod.node.peers.builder.namespaces == [ "acme" ];
        assert moduleDefault.config.nod.node.store.serve.enabled == false;
        assert moduleDefault.config.nod.node.cache.enabled == false;
        assert moduleDefault.config.nod.node.cache.http.enabled == false;
        assert moduleDefault.config.nod.node.cache.http.listen == null;
        assert moduleNode.config.nod.node.policy.trustAnchors == [ "6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1" ];
        assert !(moduleNode.config.nod.node.policy ? systemPath);
        assert !(moduleNode.config.nod.node.policy ? localPath);
        assert moduleDefault.config.nod.node.policy.trustAnchors == [ ];
        assert moduleNode.config.environment.etc."nod/node.toml".mode == "0644";
        assert moduleDefault.config.environment.etc."nod/node.toml".mode == "0644";
        assert !(moduleDisabled.config.systemd.services ? nod-daemon);
        assert builtins.length (builtins.filter (a: !a.assertion) moduleRuntimeOnly.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) modulePull.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleProviderLoop.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleGitopsNoFlake.config.assertions) > 0;
        assert builtins.length (builtins.filter (a: !a.assertion) modulePullNoAuthority.config.assertions) > 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleProviderNoPath.config.assertions) > 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBuilder.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleDistributedGitops.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleNonParticipating.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleInvalidPortRange.config.assertions) == 1;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.transport.iroh.standalonePortRange must not include transport.iroh.port") moduleInvalidPortRange.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleInvalidPortRangeSpan.config.assertions) == 1;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.transport.iroh.standalonePortRange must span at most 16 ports") moduleInvalidPortRangeSpan.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBuildNoArtifacts.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleStorePullNoIdentity.config.assertions) == 1;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.capabilities.enabled store.pull requires node identity configuration") moduleStorePullNoIdentity.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleStorePullNoIroh.config.assertions) == 1;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.capabilities.enabled store.pull requires transport.iroh.enabled = true") moduleStorePullNoIroh.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleCustomerHeld.config.assertions) == 0;
        assert moduleCustomerHeld.config.nod.node.gitops.pull.localRollback == null;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.authority.authorizationKeys requires 2..=16 keys in customer-held mode") moduleCustomerHeldBadKeys.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.authority.coordinatorNodeId must not overlap authorization keys, identity, trust anchors, peers or coordinator anchors in customer-held mode") moduleCustomerHeldOverlap.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.authority.kind = customer_held requires gitops.pull.enabled = true and no gitops coordinator scope") moduleCustomerHeldScope.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.authority.kind = customer_held rejects policy.trustAnchors") moduleCustomerHeldPolicy.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.authority.authorizationKeys and maxValidityDays are only valid with authority.kind = customer_held") moduleCustomerHeldWrongKindFields.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleGitopsPullNoIdentity.config.assertions) == 2;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.capabilities.enabled store.pull requires node identity configuration") moduleGitopsPullNoIdentity.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.gitops.pull.enabled requires node identity configuration") moduleGitopsPullNoIdentity.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBuilderNoIdentity.config.assertions) == 2;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.capabilities.enabled store.pull requires node identity configuration") moduleBuilderNoIdentity.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.build or options.nod.node.capabilities.enabled build.execute requires node identity configuration") moduleBuilderNoIdentity.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBuilderNoIroh.config.assertions) == 2;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.capabilities.enabled store.pull requires transport.iroh.enabled = true") moduleBuilderNoIroh.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.build or options.nod.node.capabilities.enabled build.execute requires transport.iroh.enabled = true") moduleBuilderNoIroh.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleDistributedGitopsNoPreconditions.config.assertions) == 4;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.capabilities.enabled store.pull requires node identity configuration") moduleDistributedGitopsNoPreconditions.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.capabilities.enabled store.pull requires transport.iroh.enabled = true") moduleDistributedGitopsNoPreconditions.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.build or options.nod.node.capabilities.enabled build.execute requires node identity configuration") moduleDistributedGitopsNoPreconditions.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "options.nod.node.build or options.nod.node.capabilities.enabled build.execute requires transport.iroh.enabled = true") moduleDistributedGitopsNoPreconditions.config.assertions;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBuildNoAdapters.config.assertions) == 1;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBuildNoStoreServe.config.assertions) == 1;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleGitopsDistributedNoBuild.config.assertions) > 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleGitopsVerifyWithoutDistributed.config.assertions) > 0;
        assert moduleBuilder.config.nod.node.capabilities.enabled == [ ];
        assert moduleDistributedGitops.config.nod.node.capabilities.enabled == [ ];
        assert moduleNonParticipating.config.nod.node.capabilities.enabled == [ "exec.status" ];
        assert moduleNonParticipating.config.nod.node.build == null;
        assert moduleBuilder.config.nod.node.build.adapters == [ "nix" ];
        assert moduleDistributedGitops.config.nod.node.gitops.build.distributed == "required";
        assert moduleDistributedGitops.config.nod.node.gitops.build.verification == "content-addressed";
        assert !(moduleNonParticipating.config.systemd.services ? nod-other);
        assert
          builtins.length
            (builtins.filter (a: !a.assertion) moduleMissing.config.assertions)
          >= builtins.length
            (builtins.filter (a: !a.assertion) moduleDisabled.config.assertions)
            + 1;
        assert !(moduleRuntimeOnly.config.systemd.services.nod-daemon.serviceConfig ? WorkingDirectory);
        assert moduleIntegrations.config.services.nod.fleet.integrations.example.command == "${integrationProviderFixture}/bin/nod-provider-fixture";
        assert moduleIntegrations.config.services.nod.fleet.integrations.example.failure_policy == "continue";
        assert moduleIntegrations.config.services.nod.fleet.integrations.example.runs_on == "node-a";
        assert moduleIntegrations.config.services.nod.fleet.integrations.example.env_files == [ "${integrationEnvFixture}" ];
        assert moduleIntegrations.config.services.nod.fleet.integrations.example.policy == { protect = [ "keep" ]; max_deletions = 1; };
        assert builtins.elem integrationProviderFixture moduleIntegrations.config.systemd.services.nod-daemon.path;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleDeviceImageEnabled.config.assertions) == 0;
        assert moduleDeviceImageEnabled.config.nod.deviceImage.baseName == "nod-device";
        assert moduleDeviceImageEnabled.config.nod.deviceImage.install.overwrite == "empty-only";
        assert moduleDeviceImageEnabled.config.nod.deviceImage.install.unattended == false;
        assert moduleDeviceImageEnabled.config.nod.deviceImage.install.afterInstall == "reboot";
        assert moduleDeviceImageEnabled.config.nod.deviceImage.install.minDiskSizeMiB == null;
        assert moduleDeviceImageEnabled.config.nod.deviceImage.layout.espSizeMiB == 512;
        assert moduleDeviceImageEnabled.config.nod.deviceImage.layout.espLabel == "NOD-ESP";
        assert moduleDeviceImageEnabled.config.nod.deviceImage.layout.rootLabel == "nod-root";
        assert moduleDeviceImageEnabled.config.fileSystems."/".device == "/dev/disk/by-label/nod-root";
        assert moduleDeviceImageEnabled.config.fileSystems."/".fsType == "ext4";
        assert moduleDeviceImageEnabled.config.fileSystems."/boot".device == "/dev/disk/by-label/NOD-ESP";
        assert moduleDeviceImageEnabled.config.fileSystems."/boot".fsType == "vfat";
        assert moduleDeviceImageEnabled.config.fileSystems."/boot".options == [ "umask=0077" ];
        assert moduleDeviceImageEnabled.config.boot.loader.systemd-boot.enable;
        assert !moduleDeviceImageEnabled.config.boot.loader.grub.enable;
        assert !moduleDeviceImageEnabled.config.boot.loader.efi.canTouchEfiVariables;
        assert moduleDeviceImageEnabled.config.system.build ? raw;
        assert moduleDeviceImageEnabled.config.system.build ? qcow;
        assert moduleDeviceImageEnabled.config.system.build.raw.name == "nod-image-nod-device-raw";
        assert moduleDeviceImageEnabled.config.system.build.qcow.name == "nod-image-nod-device-qcow2";
        assert !(moduleDisabled.config.system.build ? raw);
        assert !(moduleDisabled.config.system.build ? qcow);
        assert moduleDisabled.config.fileSystems."/".device == "/dev/null";
        assert moduleDisabled.config.system.build.toplevel.drvPath == moduleDeviceImageDisabledBaseline.config.system.build.toplevel.drvPath;
        assert builtins.any (a: !a.assertion && a.message == "nod.deviceImage.layout.espLabel must not be \"ESP\" (reserved by make-disk-image.nix for the installer ESP)") moduleDeviceImageEspLabel.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "nod.deviceImage.layout.rootLabel must not be \"nod-installer\" or \"nixos\"") moduleDeviceImageRootLabel.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "nod.deviceImage requires nod.node.identity.nodeId = null (the node key is generated on first boot)") moduleDeviceImageNodeId.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "nod.deviceImage: nod.node.identity.keyPath must not point into /nix/store (the image contains no private keys)") moduleDeviceImageSecretStore.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "nod.deviceImage.install.overwrite = \"allow\" requires nod.deviceImage.install.unattended = true") moduleDeviceImageOverwriteAllow.config.assertions;
        assert builtins.any (a: !a.assertion && lib.hasInfix "deviceImage owns the disk layout" a.message) moduleDeviceImageBadRoot.config.assertions;
        assert moduleDeviceImageEnabled.config.nod.bootAssessment.enable;
        assert moduleDeviceImageEnabled.config.boot.loader.systemd-boot.bootCounting.enable;
        assert moduleDeviceImageEnabled.config.boot.loader.systemd-boot.bootCounting.tries == 3;
        assert moduleDeviceImageEnabled.config.environment.etc ? "nod/device-layout.json";
        assert moduleDeviceImageEnabled.config.environment.etc."nod/device-layout.json".mode == "0644";
        assert moduleBootAssessmentDisabled.config.system.build.toplevel.drvPath == moduleBootAssessmentDisabledBaseline.config.system.build.toplevel.drvPath;
        assert !(moduleBootAssessmentDisabled.config.environment.etc ? "nod/boot-assessment.json");
        assert !(moduleBootAssessmentDisabled.config.systemd.services ? "nod-boot-check");
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBootAssessmentEnabled.config.assertions) == 0;
        assert moduleBootAssessmentEnabled.config.boot.loader.systemd-boot.bootCounting.enable;
        assert moduleBootAssessmentEnabled.config.boot.loader.systemd-boot.bootCounting.tries == 4;
        assert builtins.elem "panic=7" moduleBootAssessmentEnabled.config.boot.kernelParams;
        assert builtins.elem "boot.panic_on_fail" moduleBootAssessmentEnabled.config.boot.kernelParams;
        assert moduleBootAssessmentEnabled.config.systemd.settings.Manager.RuntimeWatchdogSec == "45s";
        assert moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".requiredBy == [ "boot-complete.target" ];
        assert moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".before == [ "boot-complete.target" ];
        assert builtins.elem "multi-user.target" moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".after;
        assert builtins.elem "nod-daemon.service" moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".after;
        assert builtins.elem "podman-web.service" moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".after;
        assert moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".serviceConfig.Type == "oneshot";
        assert moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".serviceConfig.RemainAfterExit;
        assert moduleBootAssessmentEnabled.config.systemd.services ? "nod-boot-recover";
        assert moduleBootAssessmentEnabled.config.environment.etc."nod/boot-assessment.json".mode == "0644";
        assert moduleBootAssessmentDaemon.config.nod.bootAssessment.requiredUnits == [ "nod-daemon.service" ];
        assert moduleBootAssessmentDaemon.config.systemd.services."nod-daemon".unitConfig.OnFailure == [ "nod-boot-recover.service" ];
        assert builtins.length (builtins.filter (a: !a.assertion) moduleBootAssessmentDaemon.config.assertions) == 0;
        assert builtins.any (a: !a.assertion && a.message == "nod.bootAssessment requires boot.loader.systemd-boot.enable = true") moduleBootAssessmentNoSystemdBoot.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "nod.bootAssessment requires boot.loader.grub.enable = false") moduleBootAssessmentGrub.config.assertions;
        assert builtins.any (a: !a.assertion && a.message == "nod.bootAssessment requires nixpkgs with systemd-boot bootCounting") moduleBootAssessmentOlderNixpkgs.assertions;
        assert moduleBootAssessmentEnabled.config.nod.bootAssessment.rebootAfterBootChange;
        assert moduleDeviceProfileDisabled.config.system.build.toplevel.drvPath == moduleDeviceProfileDisabledBaseline.config.system.build.toplevel.drvPath;
        assert !(moduleDeviceProfileDisabled.config.virtualisation.oci-containers.containers ? app);
        assert !(moduleDeviceProfileDisabled.config.systemd.services ? podman-app);
        assert builtins.length (builtins.filter (a: !a.assertion) moduleDeviceProfileFixture.config.assertions) == 0;
        assert builtins.length (builtins.filter (a: !a.assertion) moduleDeviceProfileArchive.config.assertions) == 0;
        assert moduleDeviceProfileFixture.config.nod.deviceProfile == builtins.fromJSON (builtins.readFile ./tests/fixtures/device-profile.nod.json);
        assert builtins.toJSON moduleDeviceProfileFixture.config.nod.deviceProfile == builtins.toJSON (builtins.fromJSON (builtins.readFile ./tests/fixtures/device-profile.nod.json));
        assert moduleDeviceProfileFixture.config.nod.deviceProfile.registryAuth.registry == "registry:5000";
        assert moduleDeviceProfileFixture.config.nod.deviceProfile.stateDir == "/var/lib/nod-profile";
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.backend == "podman";
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.image == "registry:5000/fixture/app@${deviceProfileDigest}";
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.imageFile == null;
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.pull == "missing";
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.cmd == [ "--listen" "8080" ];
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.entrypoint == "/app/run.sh";
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.environment == { APP_MODE = "production"; HTTP_PORT = "8080"; };
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.environmentFiles == [ "/run/secrets/app.env" ];
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.ports == [ "127.0.0.1:8080:8080" "0.0.0.0:9091:9090/udp" ];
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.volumes == [ "/var/lib/nod-profile/app/cache:/cache:ro" "/var/lib/nod-profile/app/data:/data" ];
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.user == "1000:1000";
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.networks == [ ];
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.extraOptions == [ "--memory=64m" ];
        assert moduleDeviceProfileFixture.config.virtualisation.oci-containers.containers.app.login == { registry = "registry:5000"; username = "fixture"; passwordFile = "/run/secrets/registry-password"; };
        assert moduleDeviceProfileFixture.config.systemd.services."podman-app".serviceConfig.Restart == "on-failure";
        assert moduleDeviceProfileFixture.config.systemd.services."podman-app".serviceConfig.RestartSec == "2s";
        assert moduleDeviceProfileFixture.config.systemd.services."podman-app".serviceConfig.RestartSteps == 6;
        assert moduleDeviceProfileFixture.config.systemd.services."podman-app".serviceConfig.RestartMaxDelaySec == "60s";
        assert moduleDeviceProfileFixture.config.systemd.services."podman-app".startLimitIntervalSec == 0;
        assert builtins.elem "d /var/lib/nod-profile 0755 root root -" moduleDeviceProfileFixture.config.systemd.tmpfiles.rules;
        assert builtins.elem "d /var/lib/nod-profile/app 0755 root root -" moduleDeviceProfileFixture.config.systemd.tmpfiles.rules;
        assert builtins.elem "d /var/lib/nod-profile/app/cache 0750 1000 1000 -" moduleDeviceProfileFixture.config.systemd.tmpfiles.rules;
        assert builtins.elem "d /var/lib/nod-profile/app/data 0750 1000 1000 -" moduleDeviceProfileFixture.config.systemd.tmpfiles.rules;
        assert moduleDeviceProfileFixture.config.networking.firewall.allowedTCPPorts == [ ];
        assert moduleDeviceProfileFixture.config.networking.firewall.allowedUDPPorts == [ ];
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.image == "registry:5000/fixture/app:archive";
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.imageFile == deviceProfileArchivePath;
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.pull == "never";
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.cmd == [ ];
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.entrypoint == null;
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.environment == { };
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.environmentFiles == [ ];
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.ports == [ ];
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.volumes == [ ];
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.user == null;
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.networks == [ ];
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.extraOptions == [ ];
        assert moduleDeviceProfileArchive.config.virtualisation.oci-containers.containers.app.login.username == null;
        assert moduleDeviceProfileArchive.config.systemd.services."podman-app".serviceConfig.Restart == "always";
        assert moduleDeviceProfileArchive.config.systemd.services."podman-app".startLimitIntervalSec == 0;
        assert moduleDeviceProfileRestartNever.config.systemd.services."podman-app".serviceConfig.Restart == "no";
        assert !(moduleDeviceProfileRestartNever.config.systemd.services."podman-app".serviceConfig ? RestartSec);
        assert !(moduleDeviceProfileRestartNever.config.systemd.services."podman-app".serviceConfig ? RestartSteps);
        assert !(moduleDeviceProfileRestartNever.config.systemd.services."podman-app".serviceConfig ? RestartMaxDelaySec);
        assert builtins.length (builtins.filter (a: !a.assertion) moduleDeviceProfilePull.config.assertions) == 0;
        assert moduleDeviceProfileFixture.config.nod.healthChecks.settleSecs == 20;
        assert moduleDeviceProfileFixture.config.nod.healthChecks.systemd.requiredUnits == [ "podman-app.service" ];
        assert moduleDeviceProfileFixture.config.nod.healthChecks.httpProbes == [
          {
            url = "http://127.0.0.1:8080/health";
            expectedStatus = 200;
            timeoutSecs = 10;
          }
        ];
        assert moduleDeviceProfileFixture.config.nod.healthChecks.tcpPorts == [ 8080 ];
        assert moduleDeviceProfileFixture.config.nod.healthChecks.origins == {
          "podman-app.service" = "nod.deviceProfile.containers.app";
          "http http://127.0.0.1:8080/health" = "nod.deviceProfile.containers.app.health.http";
          "tcp port 8080" = "nod.deviceProfile.containers.app.health.tcpPort";
        };
        assert moduleDeviceProfileFixture.config.systemd.services."podman-app".serviceConfig.TimeoutStartSec == "240";
        assert moduleDeviceProfileHealthDisabled.config.nod.healthChecks.settleSecs == 0;
        assert moduleDeviceProfileHealthDisabled.config.nod.healthChecks.httpProbes == [ ];
        assert moduleDeviceProfileHealthDisabled.config.nod.healthChecks.tcpPorts == [ ];
        assert moduleDeviceProfileHealthDisabled.config.nod.healthChecks.systemd.requiredUnits == [ "podman-app.service" ];
        assert !(moduleDeviceProfileDisabled.config.environment.etc ? "nod/health.json");
        assert moduleDeviceProfilePull.config.environment.etc ? "nod/health.json";
        assert moduleDeviceProfilePull.config.environment.etc."nod/health.json".mode == "0644";
        assert moduleDeviceProfilePull.config.nod.node.gitops.pull.localRollback == null;
        assert builtins.all (
          case: builtins.any (a: !a.assertion && a.message == case.message) case.system.config.assertions
        ) deviceProfileNegativeFixtures;
        assert !(builtins.tryEval moduleDeviceProfilePathLiteral.config.nod.deviceProfile.registryAuth.passwordFile).success;
        assert builtins.elem integrationProviderFixture moduleIntegrations.config.systemd.services.nod-daemon.path;
        assert lib.hasInfix "test -e" moduleIntegrations.config.systemd.services.nod-daemon.preStart;
        assert builtins.any (key: lib.hasSuffix "integration-desired.json.drv" key) (builtins.attrNames (builtins.getContext moduleIntegrations.config.systemd.services.nod-daemon.preStart));
        assert builtins.any (key: lib.hasSuffix "integration.env.drv" key) (builtins.attrNames (builtins.getContext moduleIntegrations.config.systemd.services.nod-daemon.preStart));
        pkgs.runCommand "nod-module-eval" { } ''
          grep -qF '${nod}/bin/nod daemon' ${moduleExecStart}
          grep -qF 'test -e ${integrationDesiredFixture}' ${pkgs.writeText "nod-module-integration-prestart" moduleIntegrations.config.systemd.services.nod-daemon.preStart}
          grep -qF 'test -e ${integrationEnvFixture}' ${pkgs.writeText "nod-module-integration-prestart" moduleIntegrations.config.systemd.services.nod-daemon.preStart}
          grep -qF -- '--socket /run/nod/test.sock' ${moduleExecStart}
          grep -qF -- '--flake /srv/nod' ${moduleExecStart}
          grep -qF -- '--config /etc/nod/config.toml' ${moduleExecStart}
          grep -qF -- '--policy /etc/nod/policy.toml' ${moduleExecStart}
          grep -qF -- '--event-notify /run/current-system/sw/bin/true' ${moduleExecStart}
          grep -qF -- '--state-dir /var/lib/nod' ${moduleExecStart}
          grep -qF -- '--verbose' ${moduleExecStart}
          grep -qF -- '--node-config /etc/nod/node.toml' ${moduleExecStart}
          ! grep -qF -- '--remote' ${moduleExecStart}
          ! grep -qF -- '--branch' ${moduleExecStart}
          ! grep -qF -- '--interval' ${moduleExecStart}
          ! grep -qF -- '--gate-interval' ${moduleExecStart}
          ! grep -qF -- '--target' ${moduleExecStart}
          ! grep -qF -- '--tag' ${moduleExecStart}
          ! grep -qF -- '--role' ${moduleExecStart}
          ! grep -qF -- '--strategy' ${moduleExecStart}
          ! grep -qF -- '--batch-size' ${moduleExecStart}
          ! grep -qF -- '--concurrency' ${moduleExecStart}
          ! grep -qF -- '--fail-fast' ${moduleExecStart}
          ! grep -qF -- '--canary-hold-secs' ${moduleExecStart}
          ! grep -qF -- '--reconcile-integrations' ${moduleExecStart}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); g=d["gitops"]; assert g["remote"] == "upstream"; assert g["branch"] == "prod"; assert g["flake_path"] == "/srv/nod"; assert g["interval_secs"] == 30; assert g["gate_interval_secs"] == 10; assert g["offline_backoff_secs"] == 20; assert g["offline_backoff_max_secs"] == 600; assert g["gone_after_secs"] == 3600; assert g["jitter_percent"] == 5; assert g["targets"] == ["target"]; assert g["all"] is False; assert g["tag"] == "prod"; assert g["role"] == "server"; assert g["strategy"] == "canary"; assert g["batch_size"] == 2; assert g["concurrency"] == 3; assert g["fail_fast"] is True; assert g["auto_rollback"] is False; assert g["canary_hold_secs"] == 45; assert g["require_canary_healthy"] is True; assert g["allow_downgrade"] is True; assert g["require_signature"] is True; assert g["last_hosts"] == ["target"]; assert g["build"] == {"pool":["tag:builder","role:gpu-builder","local","target"],"allow_self_build":False,"allow_local_fallback":False,"max_parallel":2,"distributed":"off","verification":"trusted-builder"}; assert g["pull"] == {"enabled":False,"actions":["switch"]}; assert d["integrations"]["reconcile"] is True and d["integrations"]["max_parallel"] == 2; assert "desired.gitops" in d["capabilities"]["enabled"]' ${moduleEnabled.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert "gitops" not in d; assert "desired.gitops" not in d["capabilities"]["enabled"]; assert "reconcile" not in d["providers"]; assert d["integrations"]["reconcile"] is False and d["integrations"]["max_parallel"] == 2' ${moduleRuntimeOnly.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert d["gitops"]["pull"] == {"enabled":True,"actions":["switch","rollback"]}; assert d["authority"]["kind"] == "local_gitops"; assert "desired.gitops" in d["capabilities"]["enabled"]' ${modulePull.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert d["gitops"]["pull"] == {"enabled":True,"actions":["switch"],"local_rollback":True}' ${moduleDeviceProfilePull.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); a=d["authority"]; assert a["kind"]=="customer_held"; assert a["coordinator_node_id"]=="8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"; assert len(a["authorization_keys"])==2; assert "max_validity_days" not in a; assert d["gitops"]["pull"]=={"enabled":True,"actions":["switch"]}; assert "release_authorizations_dir" not in d["gitops"]; assert "desired.gitops" in d["capabilities"]["enabled"]' ${moduleCustomerHeld.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["schema"]=="nod-health/v1"; hc=d["healthChecks"]; assert hc["settleSecs"]==20; assert hc["systemd"]["requiredUnits"]==["podman-app.service"]; assert hc["tcpPorts"]==[8080]; assert hc["httpProbes"]==[{"url":"http://127.0.0.1:8080/health","expectedStatus":200,"timeoutSecs":10}]; assert "origins" not in hc; assert d["origins"]=={"podman-app.service":"nod.deviceProfile.containers.app","http http://127.0.0.1:8080/health":"nod.deviceProfile.containers.app.health.http","tcp port 8080":"nod.deviceProfile.containers.app.health.tcpPort"}' ${moduleDeviceProfilePull.config.environment.etc."nod/health.json".source}
          ${pkgs.python3}/bin/python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d=={"schema":"nod-boot-assessment/v1","enabled":True,"tries":4,"requiredUnits":["nod-daemon.service","podman-web.service"],"settleSecs":12,"rebootAfterBootChange":True}, d' ${moduleBootAssessmentEnabled.config.environment.etc."nod/boot-assessment.json".source}
          ${pkgs.python3}/bin/python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d=={"schema":"nod-boot-assessment/v1","enabled":True,"tries":3,"requiredUnits":["nod-daemon.service"],"settleSecs":30,"rebootAfterBootChange":False}, d' ${moduleBootAssessmentDaemon.config.environment.etc."nod/boot-assessment.json".source}
          ${pkgs.python3}/bin/python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d=={"layoutVersion":1,"espLabel":"NOD-ESP","rootLabel":"nod-root"}, d' ${moduleDeviceImageEnabled.config.environment.etc."nod/device-layout.json".source}
          ! grep -qF -- '--reboot-on-failure 1' ${pkgs.writeText "nod-boot-check-exec" moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".serviceConfig.ExecStart}
          grep -qF -- '--settle-secs 12' ${pkgs.writeText "nod-boot-check-exec" moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".serviceConfig.ExecStart}
          grep -qF -- '--timeout-secs 120' ${pkgs.writeText "nod-boot-check-exec" moduleBootAssessmentEnabled.config.systemd.services."nod-boot-check".serviceConfig.ExecStart}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert d["integrations"]["reconcile"] is True' ${moduleProviderLoop.config.environment.etc."nod/node.toml".source}
          ! grep -qF -- '--flake' ${pkgs.writeText "nod-runtime-only-execstart" moduleRuntimeOnly.config.systemd.services.nod-daemon.serviceConfig.ExecStart}
          grep -qF -- '--node-config /etc/nod/node.toml' ${pkgs.writeText "nod-module-node-execstart" moduleNode.config.systemd.services.nod-daemon.serviceConfig.ExecStart}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert d["capabilities"]["enabled"] == ["exec.status","transport.iroh","store.pull","store.serve","exec.activate","exec.rollback","exec.health","desired.gitops"]; assert d["transport"]["iroh"]["relay_mode"] == "configured"; assert d["transport"]["iroh"]["relay_tls_roots"] == ["/etc/nod/relay-ca.pem"]; assert d["transport"]["iroh"]["standalone_port_range"] == {"start":4101,"end":4109}; assert d["transport"]["iroh"]["max_connections"] == 16; assert d["labels"]["region"] == "eu"; assert d["peers"]["builder"]["node_id"] == "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"; assert d["peers"]["builder"]["expected_capabilities"] == ["exec.build"]; assert d["peers"]["builder"]["namespaces"] == ["acme"]; assert d["peers"]["builder"]["store_serve"] is True; assert d["peers"]["builder"]["max_concurrent_requests"] == 4; assert d["peers"]["builder"]["max_bytes_per_sec"] == 1048576; st=d["store"]; assert st["nix_store_root"] == "/var/lib/nod/custom-store"; assert st["state_dir"] == "/var/lib/nod/store-state"; assert st["serve"]["enabled"] is True; assert st["serve"]["serve_paths"] == ["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-artifact"]; assert st["serve"]["max_concurrent_exports"] == 4; assert st["serve"]["max_requests_per_sec"] == 20; assert st["serve"]["max_bandwidth_bytes_per_sec"] == 1048576; assert st["serve"]["manifest_cache_entries"] == 32; assert "temp_dir" in st["serve"]; assert "namespaces" not in st["serve"]; assert "allow_store_paths" not in st["serve"]; assert st["trust"] == {"trusted_nodes":["8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"],"trusted_nix_keys":["nod-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="],"revoked_nix_keys":["old-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="],"require_manifest_signature":True,"require_nix_signatures":False,"content_addressed_exempt":True}; assert st["limits"] == {"max_chunk_bytes":65536,"max_chunks":128,"max_manifest_bytes":1048576,"max_nar_bytes":1048576,"max_closure_paths":64,"max_references_per_path":32,"max_closure_page_entries":16,"max_chunk_request_entries":8,"max_closure_spool_bytes":268435456,"max_plan_metadata_bytes":536870912}; assert st["transfer"] == {"max_parallel_paths":2,"max_parallel_chunks":4,"max_sources":2,"request_timeout_secs":10,"path_timeout_secs":120,"quarantine_secs":30,"retry_attempts":1}; assert st["staging"] == {"max_bytes":1048576,"max_disk_percent":40,"min_free_bytes":1048576,"ttl_secs":120,"max_concurrent_transfers":2,"cleanup_interval_secs":15}; assert st["cleanup"] == {"temp_ttl_secs":120,"stale_lease_ttl_secs":3600,"published_root_ttl_secs":7200}; assert d["exec"]["command"]["enabled"] is False; assert "tls_fallback" in d["transport"]; assert d["state"]["root"] == "/var/lib/nod"; a=d["artifacts"]; assert a["enabled"] is True; assert a["cache_dir"] == "/var/lib/nod/artifacts"; assert a["max_blob_bytes"] == 1048576; assert a["max_chunk_bytes"] == 65536; assert a["max_chunks"] == 4096; assert a["max_parallel_pulls"] == 3; assert a["max_manifest_bytes"] == 1048576; assert a["require_manifest_signature"] is True; assert a["trusted_nodes"] == ["8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"]; assert "nix_store_root" not in a; assert "max_closure_paths" not in a; assert "require_nix_signatures" not in a; assert "trusted_nix_public_keys" not in a; assert "serve_store_paths" not in a; assert a["http_cache"]["base_url"] == "http://127.0.0.1:8080"; assert a["http_cache"]["timeout_secs"] == 5; c=d["cache"]; assert c["enabled"] is True; assert c["namespace"] == "acme"; assert c["cache_dir"] == "/var/lib/nod/cache"; assert c["chunk_pool"] == "shared"; assert c["compression"] == "zstd"; assert c["compression_level"] == 5; assert c["default_compression"] == "none"; assert c["upload_txn_ttl_secs"] == 1200; assert c["gc_grace_secs"] == 3600; assert c["signing_key_paths"] == ["/var/lib/nod/private/cache.key"]; assert c["stage"] == {"max_bytes":1048576,"max_disk_percent":50,"ttl_secs":120,"max_concurrent_transfers":2,"cleanup_interval_secs":15}; assert c["fetch"] == {"max_parallel_chunks":4,"max_parallel_sources":3,"availability_ttl_secs":60,"availability_max_entries":64,"request_timeout_secs":10,"quarantine_secs":30}; assert c["upstream_http_caches"][0]["base_url"] == "http://127.0.0.1:8081"; assert c["chunking"] == {"min":4096,"avg":8192,"max":16384}; assert c["quota"] == {"max_bytes":10485760,"max_manifests":100,"max_chunks":1000,"max_pins":50}; assert c["limits"]["max_nar_bytes"] == 1048576; assert c["limits"]["max_chunk_bytes"] == 65536; assert c["trust"]["trusted_nix_keys"] == ["nod-test-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="]; assert c["trust"]["trusted_builders"] == ["8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"]; assert c["trust"]["require_nix_signatures"] is False; assert c["trust"]["conflict_policy"] == "quarantine"; assert c["trust"]["proof_of_possession"] == "disabled"; h=c["http"]; assert h["enabled"] is True; assert h["listen"] == "127.0.0.1:8082"; assert h["read_policy"] == "public"; assert h["auth_file"] == "/var/lib/nod/private/cache-auth.json"; assert h["allow_agent_tokens"] is False; assert h["max_body_bytes"] == 2097152; assert h["rate_limit_per_sec"] == 50; assert h["max_concurrent_requests"] == 8; assert h["staging_ttl_secs"] == 60; assert h["priority"] == 40; pc=c["peer"]; assert pc["enabled"] is True; assert pc["max_bytes"] == 16777216; assert pc["max_disk_percent"] == 40; assert pc["namespaces"] == ["acme"]; assert pc["allow_store_paths"] == ["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-artifact"]; assert pc["ttl_secs"] == 7200; assert pc["max_concurrent_requests"] == 4; assert pc["max_requests_per_sec"] == 25; assert pc["max_bytes_per_sec"] == 524288; assert pc["max_manifests"] == 128; assert pc["eviction_policy"] == "fifo"; sd=c["seeding"]; assert sd["wave_preference"] is True; assert sd["rollout_wave"] == 2; assert sd["rollback"] is True; assert sd["max_chunks_per_peer"] == 16; assert sd["max_parallel_chunks_per_peer"] == 2; assert sd["publish_availability"] is False; pf=c["prefetch"]; assert pf["enabled"] is True; assert pf["namespaces"] == ["acme"]; assert pf["allow_store"] is False; assert pf["allow_tier1b"] is True; assert pf["max_paths"] == 32; sg=c["signing"]; assert sg["primary_key"] == "cache-old-1"; assert sg["overlap_keys"] == ["cache-new-2"]; st=c["storage"]; assert st["backend"] == "s3"; s3=st["s3"]; assert s3["endpoint"] == "http://127.0.0.1:9000"; assert s3["bucket"] == "nod-cache"; assert s3["prefix"] == "fleet/cache"; assert s3["region"] == "us-east-1"; assert s3["path_style"] is True; assert s3["access_key_id_env"] == "NOD_S3_ACCESS_KEY_ID"; assert s3["secret_access_key_env"] == "NOD_S3_SECRET_ACCESS_KEY"; assert "access_key_id_file" not in s3; assert "secret_access_key_file" not in s3; assert s3["timeout_secs"] == 15; assert s3["connect_timeout_secs"] == 3; assert s3["max_retries"] == 4; assert s3["retry_backoff_ms"] == 250; assert s3["multipart_threshold_bytes"] == 8388608; assert s3["multipart_part_size_bytes"] == 8388608; assert s3["read_your_writes"] is True; sc=c["scrub"]; assert sc["enabled"] is True; assert sc["interval_secs"] == 600; assert sc["verify_variants"] is False; assert sc["auto_repair"] is True; bt=c["build_through"]; assert bt["enabled"] is True; assert bt["namespaces"] == ["acme"]; assert bt["builders"][0]["node_id"] == "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"; assert bt["builders"][0]["endpoint"] == "nod-iroh:v1:ticket"; assert bt["builders"][0]["capabilities"] == ["exec.build","store.serve"]; assert bt["builders"][0]["namespaces"] == ["acme"]; assert bt["builders"][0]["max_concurrent_builds"] == 1; assert bt["builders"][0]["max_requests_per_sec"] == 5; assert bt["builders"][0]["timeout_secs"] == 120; assert bt["max_concurrent_builds"] == 1; assert bt["max_requests_per_sec"] == 2; assert bt["timeout_secs"] == 300; assert bt["negative_cache_ttl_secs"] == 30; assert bt["negative_cache_max_entries"] == 32; assert bt["recursion_budget"] == 16; assert bt["allowed_derivers"] == ["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-build.drv"]; assert bt["allowed_store_paths"] == ["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-artifact"]; assert bt["min_free_bytes"] == 1048576; assert bt["sign_outputs"] is True; assert d["integrations"]["reconcile"] is True; g=d["gitops"]; assert g["remote"] == "origin"; assert g["branch"] == "main"; assert g["flake_path"] == "/srv/nod"; assert g["interval_secs"] == 30; assert g["targets"] == ["target"]; assert g["all"] is False; assert g["strategy"] == "batch"; assert g["build"] == {"pool":["tag:builder","role:gpu-builder","local","target"],"allow_self_build":False,"allow_local_fallback":False,"max_parallel":2,"distributed":"off","verification":"trusted-builder"}; assert g["pull"] == {"enabled":True,"actions":["switch","rollback"]}; f=d["audit"]["forward"]; assert f["peer"] == "builder"; assert f["interval_secs"] == 7; assert f["max_records"] == 32; assert f["retry_backoff_secs"] == 3; assert f["max_backoff_secs"] == 60; p=d["policy"]; assert p["trust_anchors"] == ["6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"]; assert "system_path" not in p; assert "local_path" not in p' ${moduleNode.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert d["store"]["serve"]["enabled"] is True; assert d["capabilities"]["enabled"] == ["build.execute","store.serve","store.pull"]; assert d["identity"]["node_id"] == "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"; assert d["transport"]["iroh"]["enabled"] is True; assert d["artifacts"]["enabled"] is False' ${moduleBuildNoArtifacts.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); b=d["build"]; assert b["adapters"] == ["nix"]; assert b["slots"] == 2; assert b["lease_ttl_secs"] == 90; assert b["lease_renew_interval_secs"] == 30; assert b["max_parallel"] == 6; assert b["max_retries"] == 3; assert b["step_timeout_secs"] == 900; assert b["min_free_bytes"] == 0; assert b["campaign_retention_secs"] == 3600; assert b["pull_mode"] is False; assert b["default_verification"] == "content-addressed"; assert b["batching"] == {"enabled":True,"max_steps_per_batch":4,"max_total_slots":8}; assert b["coordinator_quotas"] == {"node:coordinator":2}; assert b["platforms"] == ["x86_64-linux"]; assert b["features"] == ["kvm"]; assert b["adapter_settings"] == {"rebuild_verify_names":"leaf"}; assert d["capabilities"]["enabled"] == ["build.execute","store.serve","store.pull"]; assert d["identity"]["node_id"] == "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"; assert d["transport"]["iroh"]["enabled"] is True; assert "gitops" not in d' ${moduleBuilder.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert d["capabilities"]["enabled"] == ["desired.gitops","build.execute","store.serve","store.pull"]; assert d["identity"]["node_id"] == "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"; assert d["transport"]["iroh"]["enabled"] is True; assert d["build"]["adapters"] == ["nix"]; g=d["gitops"]["build"]; assert g["pool"] == ["tag:builder"]; assert g["distributed"] == "required"; assert g["verification"] == "content-addressed"; assert g["allow_self_build"] is False; assert g["allow_local_fallback"] is False; assert g["max_parallel"] == 2' ${moduleDistributedGitops.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert "build" not in d; assert d["capabilities"]["enabled"] == ["exec.status"]' ${moduleNonParticipating.config.environment.etc."nod/node.toml".source}
          ${pkgs.python3}/bin/python3 -c 'import sys,tomllib; d=tomllib.load(open(sys.argv[1],"rb")); assert d["capabilities"]["enabled"] == []; assert d["transport"]["iroh"]["enabled"] is False; assert "standalone_port_range" not in d["transport"]["iroh"]; assert "tls_fallback" not in d["transport"]; a=d["artifacts"]; assert a["enabled"] is False; assert "cache_dir" not in a; assert "nix_store_root" not in a; assert "max_closure_paths" not in a; assert "require_nix_signatures" not in a; assert "trusted_nix_public_keys" not in a; assert "serve_store_paths" not in a; assert "http_cache" not in a; c=d["cache"]; assert c["enabled"] is False; assert c["namespace"] == "default"; assert c["chunk_pool"] == "isolated"; assert c["compression"] == "zstd"; assert c["compression_level"] == 3; assert c["default_compression"] == "zstd"; assert c["quota"]["max_bytes"] == 10737418240; assert c["trust"]["require_manifest_signature"] is True; assert c["trust"]["require_nix_signatures"] is True; assert c["trust"]["allow_unsigned"] is False; assert c["trust"]["conflict_policy"] == "reject"; assert c["trust"]["proof_of_possession"] == "require_on_duplicate"; assert c["stage"]["max_bytes"] == 268435456; assert c["fetch"]["max_parallel_sources"] == 2; st=d["store"]; assert "nix_store_root" not in st; assert "state_dir" not in st; assert st["serve"]["enabled"] is False; assert st["serve"]["serve_paths"] == []; assert "namespaces" not in st["serve"]; assert "allow_store_paths" not in st["serve"]; assert st["serve"]["max_concurrent_exports"] == 4; assert st["serve"]["manifest_cache_entries"] == 256; assert st["trust"] == {"trusted_nodes":[],"trusted_nix_keys":[],"revoked_nix_keys":[],"require_manifest_signature":True,"require_nix_signatures":True,"content_addressed_exempt":True}; assert st["limits"] == {"max_chunk_bytes":1048576,"max_chunks":2532409,"max_manifest_bytes":268435456,"max_nar_bytes":0,"max_closure_paths":1000000,"max_references_per_path":100000,"max_closure_page_entries":1024,"max_chunk_request_entries":64,"max_closure_spool_bytes":268435456,"max_plan_metadata_bytes":536870912}; assert st["transfer"] == {"max_parallel_paths":2,"max_parallel_chunks":8,"max_sources":8,"request_timeout_secs":30,"path_timeout_secs":3600,"quarantine_secs":60,"retry_attempts":2}; assert st["staging"] == {"max_bytes":0,"max_disk_percent":50,"min_free_bytes":1073741824,"ttl_secs":3600,"max_concurrent_transfers":4,"cleanup_interval_secs":30}; assert st["cleanup"] == {"temp_ttl_secs":3600,"stale_lease_ttl_secs":86400,"published_root_ttl_secs":86400}; assert d.get("peers", {}) == {}; h=c["http"]; assert h["enabled"] is False; assert "listen" not in h; assert h["read_policy"] == "authenticated"; assert h["allow_agent_tokens"] is True; assert h["max_concurrent_requests"] == 64; assert h["priority"] == 30; pc=c["peer"]; assert pc["enabled"] is False; assert pc["max_bytes"] == 1073741824; assert "max_disk_percent" not in pc; assert pc["namespaces"] == []; assert pc["allow_store_paths"] == []; assert pc["ttl_secs"] == 86400; assert pc["max_concurrent_requests"] == 8; assert pc["max_requests_per_sec"] == 0; assert pc["max_bytes_per_sec"] == 0; assert pc["max_manifests"] == 4096; assert pc["eviction_policy"] == "lru"; sd=c["seeding"]; assert sd["wave_preference"] is True; assert "rollout_wave" not in sd; assert sd["rollback"] is False; assert sd["max_chunks_per_peer"] == 64; assert sd["max_parallel_chunks_per_peer"] == 4; assert sd["publish_availability"] is True; pf=c["prefetch"]; assert pf["enabled"] is False; assert pf["namespaces"] == []; assert pf["allow_store"] is False; assert pf["allow_tier1b"] is False; assert pf["max_paths"] == 256; sg=c["signing"]; assert "primary_key" not in sg; assert sg["overlap_keys"] == []; st=c["storage"]; assert st["backend"] == "local"; s3=st["s3"]; assert "endpoint" not in s3; assert "bucket" not in s3; assert s3["prefix"] == ""; assert s3["region"] == "us-east-1"; assert s3["path_style"] is False; assert "access_key_id_file" not in s3; assert "secret_access_key_file" not in s3; assert "access_key_id_env" not in s3; assert "secret_access_key_env" not in s3; assert s3["timeout_secs"] == 30; assert s3["connect_timeout_secs"] == 5; assert s3["max_retries"] == 3; assert s3["retry_backoff_ms"] == 200; assert s3["multipart_threshold_bytes"] == 8388608; assert s3["multipart_part_size_bytes"] == 8388608; assert s3["read_your_writes"] is True; sc=c["scrub"]; assert sc["enabled"] is False; assert sc["interval_secs"] == 86400; assert sc["verify_variants"] is True; assert sc["auto_repair"] is False; bt=c["build_through"]; assert bt["enabled"] is False; assert bt["namespaces"] == []; assert bt["builders"] == []; assert bt["max_concurrent_builds"] == 2; assert bt["max_requests_per_sec"] == 0; assert bt["timeout_secs"] == 600; assert bt["negative_cache_ttl_secs"] == 60; assert bt["negative_cache_max_entries"] == 256; assert bt["recursion_budget"] == 32; assert bt["allowed_derivers"] == []; assert bt["allowed_store_paths"] == []; assert bt["min_free_bytes"] == 0; assert bt["sign_outputs"] is True; f=d["audit"]["forward"]; assert "peer" not in f; assert f["interval_secs"] == 5; assert f["max_records"] == 64; assert f["retry_backoff_secs"] == 5; assert f["max_backoff_secs"] == 300; p=d["policy"]; assert p["trust_anchors"] == []; assert "system_path" not in p; assert "local_path" not in p' ${moduleDefault.config.environment.etc."nod/node.toml".source}
          touch $out
        '';
      deviceImagePlanTool = pkgs.writeShellApplication {
        name = "nod-image-install-plan";
        runtimeInputs = [
          pkgs.coreutils
          pkgs.findutils
          pkgs.jq
          pkgs.gptfdisk
          pkgs.dosfstools
          pkgs.e2fsprogs
          pkgs.util-linux
          pkgs.gnugrep
          pkgs.gawk
        ];
        text = builtins.readFile ./modules/nixos/device-image/nod-image-install.sh;
      };
    in
    {
      nixosModules.default = import ./modules/nixos/default.nix;
      nixosModules.nod = self.nixosModules.default;
      nixosModules.fleet = import ./modules/nixos/fleet.nix;

      lib.nod = import ./lib/nod.nix { lib = nixpkgs-unstable.lib; };

      templates.device-container = {
        path = ./templates/device-container;
        description = "NixOS container device with nod intent loader v1";
      };

      packages.${system} = {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "nod";
          version = "7.2.1";
          # The full test suite runs via `cargo test --no-fail-fast --offline`
          # in the milestone gate. Skipping checkPhase on this package avoids
          # recompiling every test binary in the release profile inside the
          # clean Nix sandbox (~25 min); this package only proves the release
          # binary builds.
          doCheck = false;
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [
            pkgs.pkg-config
            # The adapter tests spawn git, flock and python3; the build sandbox
            # has no host tools on PATH.
            pkgs.git
            pkgs.util-linux
            pkgs.python3
          ];
          buildInputs = [
            pkgs.openssl
            # Newer nixpkgs cargo setup hooks export ZSTD_SYS_USE_PKG_CONFIG=1,
            # so zstd-sys requires libzstd via pkg-config.
            pkgs.zstd
          ];
          postInstall = ''
            helper="$(find target -maxdepth 4 -type f -name nod-test-harness -perm -u+x | head -n1)"
            if [ -z "$helper" ]; then
              cargo build --release --offline --bin nod-test-harness
              helper="$(find target -maxdepth 4 -type f -name nod-test-harness -perm -u+x | head -n1)"
            fi
            if [ -n "$helper" ]; then
              install -Dm755 "$helper" "$out/libexec/nod/nod-test-harness"
            fi
            rm -f "$out/bin/nod-test-harness"
          '';
        };

        # Providers are separate packages on purpose: they carry their own
        # dependencies and must not pull an HTTP client into the core.
        nod-provider-cloudflare = pkgs.rustPlatform.buildRustPackage {
          pname = "nod-provider-cloudflare";
          version = "0.1.0";
          src = pkgs.lib.fileset.toSource {
            root = ./providers/cloudflare;
            fileset = pkgs.lib.fileset.unions [
              ./providers/cloudflare/Cargo.toml
              ./providers/cloudflare/Cargo.lock
              ./providers/cloudflare/provider.json
              ./providers/cloudflare/src
            ];
          };
          cargoLock.lockFile = ./providers/cloudflare/Cargo.lock;
          meta.mainProgram = "nod-provider-cloudflare";
          postInstall = ''
            install -Dm644 ${./providers/cloudflare/provider.json} $out/bin/provider.json
          '';
        };

        nod-provider-authentik = pkgs.rustPlatform.buildRustPackage {
          pname = "nod-provider-authentik";
          version = "0.1.0";
          src = pkgs.lib.fileset.toSource {
            root = ./providers/authentik;
            fileset = pkgs.lib.fileset.unions [
              ./providers/authentik/Cargo.toml
              ./providers/authentik/Cargo.lock
              ./providers/authentik/provider.json
              ./providers/authentik/src
            ];
          };
          cargoLock.lockFile = ./providers/authentik/Cargo.lock;
          meta.mainProgram = "nod-provider-authentik";
          postInstall = ''
            install -Dm644 ${./providers/authentik/provider.json} $out/bin/provider.json
          '';
        };

        nod-provider-example = pkgs.writeShellApplication {
          name = "nod-provider-example";
          runtimeInputs = [ pkgs.python3 ];
          text = ''
            exec python3 ${./providers/example/nod-provider-example.py} "$@"
          '';
          meta.mainProgram = "nod-provider-example";
        };

        nod-provider-http = pkgs.runCommand "nod-provider-http-0.1.0" { } (
          ''
            mkdir -p $out/bin
            cat > $out/bin/nod-provider-http <<'EOF'
            #!${pkgs.runtimeShell}
            exec ${pkgs.python3}/bin/python3 ${./providers/http/nod-provider-http.py} "$@"
            EOF
            chmod +x $out/bin/nod-provider-http
            install -Dm644 ${./providers/http/provider.json} $out/bin/provider.json
          ''
        ) // { meta.mainProgram = "nod-provider-http"; };
      };

      # Building the providers is part of the gate: a provider that does not
      # build is not a provider.
      checks.${system} = {
        providers = pkgs.runCommand "nod-providers-check" { } ''
          test -x ${self.packages.${system}.nod-provider-cloudflare}/bin/nod-provider-cloudflare
          test -f ${self.packages.${system}.nod-provider-cloudflare}/bin/provider.json
          test -x ${self.packages.${system}.nod-provider-authentik}/bin/nod-provider-authentik
          test -f ${self.packages.${system}.nod-provider-authentik}/bin/provider.json
          test -x ${self.packages.${system}.nod-provider-example}/bin/nod-provider-example
          test -x ${self.packages.${system}.nod-provider-http}/bin/nod-provider-http
          test -f ${self.packages.${system}.nod-provider-http}/bin/provider.json
          touch $out
        '';

        module-eval = moduleCheck;

        intent-loader = import ./tests/intent-loader-check.nix {
          inherit pkgs lib;
          nodModule = self.nixosModules.default;
        };

        intent-loader-v2 = import ./tests/intent-loader-v2-check.nix {
          inherit pkgs lib;
          nodModule = self.nixosModules.default;
        };

        intent-existing-repo = import ./tests/intent-existing-repo-check.nix {
          inherit pkgs lib;
        };

        intent-existing-repo-v2 = import ./tests/intent-existing-repo-v2-check.nix {
          inherit pkgs lib;
          nodModule = self.nixosModules.default;
        };

        device-image-plan = pkgs.runCommand "nod-device-image-plan" {
          nativeBuildInputs = [
            pkgs.bash
            pkgs.jq
          ];
        } ''
          bash ${./tests/device-image-plan.sh} ${lib.getExe deviceImagePlanTool}
          touch $out
        '';

        boot-check-script = pkgs.runCommand "nod-boot-check-script" {
          nativeBuildInputs = [
            pkgs.bash
            pkgs.coreutils
            pkgs.gnugrep
            pkgs.python3
          ];
        } ''
          bash ${./tests/boot-check-script.sh} \
            ${./modules/nixos/boot-check.sh} \
            ${./modules/nixos/boot-recover.sh}
          touch $out
        '';

        vm-image-install = pkgs.testers.nixosTest (import ./tests/nixos/vm-image-install.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
        });

        vm-device-profile = pkgs.testers.nixosTest (import ./tests/nixos/vm-device-profile.nix {
          inherit pkgs;
          nodModule = self.nixosModules.default;
        });

        vm-config-intents = pkgs.testers.nixosTest (import ./tests/nixos/vm-config-intents.nix {
          inherit pkgs lib nod;
          nodModule = self.nixosModules.default;
        });

        vm-device-health-rollback = pkgs.testers.nixosTest (import ./tests/nixos/vm-device-health-rollback.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
        });

        vm-base-update = pkgs.testers.nixosTest (import ./tests/nixos/vm-base-update.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
        });

        vm-daemon = pkgs.testers.nixosTest (import ./tests/nixos/vm-daemon.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
          providerExample = self.packages.${system}.nod-provider-example;
        });

        vm-fleet = pkgs.testers.nixosTest (import ./tests/nixos/vm-fleet.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
        });

        vm-enrollment = pkgs.testers.nixosTest (import ./tests/nixos/vm-enrollment.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
        });

        vm-gitops-build = pkgs.testers.nixosTest (import ./tests/nixos/vm-gitops-build.nix {
          inherit pkgs nod;
        });

        vm-gitops-pull = pkgs.testers.nixosTest (import ./tests/nixos/vm-gitops-pull.nix {
          inherit pkgs nod;
        });

        vm-authority = pkgs.testers.nixosTest (import ./tests/nixos/vm-authority.nix {
          inherit pkgs nod;
        });

        vm-gitops-distributed = pkgs.testers.nixosTest (import ./tests/nixos/vm-gitops-distributed.nix {
          inherit pkgs nod;
        });

        vm-gitops-federation = pkgs.testers.nixosTest (import ./tests/nixos/vm-gitops-federation.nix {
          inherit pkgs nod;
        });

        vm-store-path = pkgs.testers.nixosTest (import ./tests/nixos/vm-store-path.nix {
          inherit pkgs nod;
        });

        vm-artifacts = pkgs.testers.nixosTest (import ./tests/nixos/vm-artifacts.nix {
          inherit pkgs nod;
        });

        vm-cache = pkgs.testers.nixosTest (import ./tests/nixos/vm-cache.nix {
          inherit pkgs nod;
        });

        vm-cache-peer = pkgs.testers.nixosTest (import ./tests/nixos/vm-cache-peer.nix {
          inherit pkgs nod;
        });

        vm-cache-rollout = pkgs.testers.nixosTest (import ./tests/nixos/vm-cache-rollout.nix {
          inherit pkgs nod;
        });

        vm-cache-build = pkgs.testers.nixosTest (import ./tests/nixos/vm-cache-build.nix {
          inherit pkgs nod;
        });

        vm-cache-fleet = pkgs.testers.nixosTest (import ./tests/nixos/vm-cache-fleet.nix {
          inherit pkgs nod;
        });
      };

      # Optional heavy (>8 GiB) VM check; intentionally not under checks so
      # `nix flake check` stays practical. See tests/nixos/vm-store-path-heavy.nix.
      legacyPackages.${system}.vm-store-path-heavy = pkgs.testers.nixosTest (
        import ./tests/nixos/vm-store-path-heavy.nix { inherit pkgs nod; }
      );

      apps.${system}.default = {
        type = "app";
        program = "${self.packages.${system}.default}/bin/nod";
      };

      devShells.${system}.default = pkgs.mkShell {
        nativeBuildInputs = with pkgs; [
          cargo
          rustc
          rust-analyzer
          clippy
          rustfmt
          pkg-config
          openssl
          lix
          python3
        ];
        RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
      };
    };
}
