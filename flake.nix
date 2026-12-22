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
          remote = "upstream";
          branch = "prod";
          interval = 30;
          gateInterval = 10;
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
          reconcileProviders = true;
          user = "nodsvc";
          group = "nodsvc";
          timeoutStopSec = 45;
          extraArgs = [ "--verbose" ];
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
        assert enabledService.serviceConfig.StateDirectory == "nod";
        assert enabledService.serviceConfig.StateDirectoryMode == "0750";
        assert enabledService.serviceConfig.UMask == "0007";
        assert enabledService.serviceConfig.User == "nodsvc";
        assert enabledService.serviceConfig.Group == "nodsvc";
        assert enabledService.serviceConfig.SupplementaryGroups == [ "nodsvc" ];
        assert enabledService.serviceConfig.Environment == [
          "HOME=/var/lib/nod"
          "NOD_AUDIT_PATH=/var/lib/nod/shared/history.json"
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
        assert defaultService.serviceConfig.StateDirectoryMode == "0750";
        assert defaultService.serviceConfig.UMask == "0007";
        assert defaultService.serviceConfig.Environment == [
          "HOME=/var/lib/nod"
          "NOD_AUDIT_PATH=/var/lib/nod/shared/history.json"
        ];
        assert builtins.elem "d /var/lib/nod 0750 nod nod -" moduleDefault.config.systemd.tmpfiles.rules;
        assert builtins.elem "d /var/lib/nod/private 0700 nod nod -" moduleDefault.config.systemd.tmpfiles.rules;
        assert builtins.elem "d /var/lib/nod/shared 2770 nod nod -" moduleDefault.config.systemd.tmpfiles.rules;
        assert !(moduleEnabled.config.users.users ? nod);
        assert !(moduleEnabled.config.users.groups ? nod);
        assert
          modulePolicy.config.environment.etc."nod/policy.toml".source == "/srv/nod/policy.toml";
        assert modulePolicy.config.environment.etc."nod/policy.toml".mode == "0644";
        assert !(moduleDisabled.config.systemd.services ? nod-daemon);
        assert
          builtins.length
            (builtins.filter (a: !a.assertion) moduleMissing.config.assertions)
          >= builtins.length
            (builtins.filter (a: !a.assertion) moduleDisabled.config.assertions)
            + 2;
        pkgs.runCommand "nod-module-eval" { } ''
          grep -qF '${nod}/bin/nod daemon' ${moduleExecStart}
          grep -qF -- '--socket /run/nod/test.sock' ${moduleExecStart}
          grep -qF -- '--flake /srv/nod' ${moduleExecStart}
          grep -qF -- '--config /etc/nod/config.toml' ${moduleExecStart}
          grep -qF -- '--policy /etc/nod/policy.toml' ${moduleExecStart}
          grep -qF -- '--event-notify /run/current-system/sw/bin/true' ${moduleExecStart}
          grep -qF -- '--state-dir /var/lib/nod' ${moduleExecStart}
          grep -qF -- '--remote upstream' ${moduleExecStart}
          grep -qF -- '--branch prod' ${moduleExecStart}
          grep -qF -- '--interval 30' ${moduleExecStart}
          grep -qF -- '--gate-interval 10' ${moduleExecStart}
          grep -qF -- '--target target' ${moduleExecStart}
          grep -qF -- '--tag prod' ${moduleExecStart}
          grep -qF -- '--role server' ${moduleExecStart}
          grep -qF -- '--strategy canary' ${moduleExecStart}
          grep -qF -- '--batch-size 2' ${moduleExecStart}
          grep -qF -- '--concurrency 3' ${moduleExecStart}
          grep -qF -- '--fail-fast' ${moduleExecStart}
          grep -qF -- '--no-auto-rollback' ${moduleExecStart}
          grep -qF -- '--canary-hold-secs 45' ${moduleExecStart}
          grep -qF -- '--require-canary-healthy' ${moduleExecStart}
          grep -qF -- '--allow-downgrade' ${moduleExecStart}
          grep -qF -- '--require-signature' ${moduleExecStart}
          grep -qF -- '--last-host target' ${moduleExecStart}
          grep -qF -- '--reconcile-providers' ${moduleExecStart}
          grep -qF -- '--verbose' ${moduleExecStart}
          touch $out
        '';
    in
    {
      nixosModules.default = import ./modules/nixos/default.nix;
      nixosModules.nod = self.nixosModules.default;
      nixosModules.fleet = import ./modules/nixos/fleet.nix;

      lib.nod = import ./lib/nod.nix { lib = nixpkgs-unstable.lib; };

      packages.${system} = {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "nod";
          version = "3.0.0";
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
          ];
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
              ./providers/cloudflare/src
            ];
          };
          cargoLock.lockFile = ./providers/cloudflare/Cargo.lock;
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
              ./providers/authentik/src
            ];
          };
          cargoLock.lockFile = ./providers/authentik/Cargo.lock;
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
        };

        nod-provider-http = pkgs.runCommand "nod-provider-http-0.1.0" { } ''
          mkdir -p $out/bin
          cat > $out/bin/nod-provider-http <<'EOF'
          #!${pkgs.runtimeShell}
          exec ${pkgs.python3}/bin/python3 ${./providers/http/nod-provider-http.py} "$@"
          EOF
          chmod +x $out/bin/nod-provider-http
          install -Dm644 ${./providers/http/provider.json} $out/bin/provider.json
        '';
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

        vm-daemon = pkgs.testers.nixosTest (import ./tests/nixos/vm-daemon.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
          providerExample = self.packages.${system}.nod-provider-example;
        });

        vm-fleet = pkgs.testers.nixosTest (import ./tests/nixos/vm-fleet.nix {
          inherit pkgs nod;
          nodModule = self.nixosModules.default;
        });
      };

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
