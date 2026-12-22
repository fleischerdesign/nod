# Nod NixOS module: the complete `nod` configuration surface.
#
# This module declares every option that the nod orchestration engine reads
# from a machine's `config.nod` (ADR-004 tier 3). The Rust domain structs under
# `src/domain/config.rs` mirror this surface 1:1 in camelCase / snake_case so a
# value set here round-trips through Nix-evaluated JSON (camelCase) and
# `.nod.toml` (snake_case) unchanged.
#
# The whole `options.nod` tree is what the `NixCliEvaluator` emits as the
# `nod = x.nod` field during host discovery, so the granular ssh / build /
# rollout / healthChecks / hooks values deserialize directly onto the
# `HostEntity.nod_config`.

{ lib, config, pkgs, ... }:
let
  cfg = config.nod.daemon;

  # Keeps harmless words readable in ExecStart and quotes anything with
  # spaces or shell metacharacters. `%` and `$` are doubled for systemd's
  # specifier and environment substitution rules.
  escapeArg =
    value:
    let
      text = builtins.replaceStrings [ "%" "$" ] [ "%%" "$$" ] (toString value);
    in
    if text != "" && builtins.match "[A-Za-z0-9_./:@+=,-]+" text != null then
      text
    else
      lib.escapeShellArg text;

  packageBin = if cfg.package == null then "" else "${cfg.package}/bin/nod";
  flakePathArg = if cfg.flakePath == null then "" else escapeArg cfg.flakePath;
  configFileArg = if cfg.configFile == null then null else escapeArg cfg.configFile;
  policyFileArg = if cfg.policyFile == null then null else escapeArg cfg.policyFile;
  eventNotifyArg = if cfg.eventNotify == null then null else escapeArg cfg.eventNotify;
  tagArg = if cfg.tag == null then null else escapeArg cfg.tag;
  roleArg = if cfg.role == null then null else escapeArg cfg.role;

  flags = [
    "--socket"
    (escapeArg cfg.socket)
    "--flake"
    flakePathArg
    "--state-dir"
    (escapeArg cfg.stateDir)
    "--remote"
    (escapeArg cfg.remote)
    "--branch"
    (escapeArg cfg.branch)
    "--interval"
    (toString cfg.interval)
    "--gate-interval"
    (toString cfg.gateInterval)
    "--strategy"
    (escapeArg cfg.strategy)
    "--batch-size"
    (toString cfg.batchSize)
    "--concurrency"
    (toString cfg.concurrency)
  ]
  ++ lib.optionals (configFileArg != null) [ "--config" configFileArg ]
  ++ lib.optionals (policyFileArg != null) [ "--policy" policyFileArg ]
  ++ lib.optionals (eventNotifyArg != null) [ "--event-notify" eventNotifyArg ]
  ++ lib.concatMap (target: [ "--target" (escapeArg target) ]) cfg.targets
  ++ lib.optional cfg.all "--all"
  ++ lib.optionals (tagArg != null) [ "--tag" tagArg ]
  ++ lib.optionals (roleArg != null) [ "--role" roleArg ]
  ++ lib.optional cfg.failFast "--fail-fast"
  ++ lib.optional (!cfg.autoRollback) "--no-auto-rollback"
  ++ [ "--canary-hold-secs" (toString cfg.canaryHoldSecs) ]
  ++ lib.optional cfg.requireCanaryHealthy "--require-canary-healthy"
  ++ lib.optional cfg.allowDowngrade "--allow-downgrade"
  ++ lib.optional cfg.requireSignature "--require-signature"
  ++ lib.concatMap (host: [ "--last-host" (escapeArg host) ]) cfg.lastHosts
  ++ lib.optional cfg.reconcileProviders "--reconcile-providers"
  ++ map escapeArg cfg.extraArgs;

  # systemd's StateDirectory entries are relative to /var/lib.
  stateDirectory =
    if lib.hasPrefix "/var/lib/" cfg.stateDir then
      lib.removePrefix "/var/lib/" cfg.stateDir
    else
      null;
in
{

  options.nod = {

    enable = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Whether the Nod agent is enabled for this machine. When disabled, the
        host is treated as a plain flake target with no orchestration profile.
      '';
    };

    targetHost = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = config.networking.hostName;
      description = ''
        The hostname or address nod uses to reach this machine. Falls back to
        `networking.hostName` when unset.
      '';
    };

    role = lib.mkOption {
      type = lib.types.enum [
        "server"
        "desktop"
        "notebook"
        "router"
        "embedded"
        "custom"
      ];
      default = "server";
      description = ''
        The functional role of the host within a fleet.
      '';
    };

    tags = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [];
      description = ''
        Operator-assignable tags used for fleet filtering (`--tag`).
      '';
    };

    dependsOn = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [];
      description = ''
        List of host names that must be successfully deployed before this host.
      '';
    };

    description = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        Optional human-readable description of the host.
      '';
    };

    ssh = lib.mkOption {
      type = lib.types.submodule {
        options = {
          user = lib.mkOption {
            type = lib.types.str;
            default = "root";
            description = ''
              SSH user used to reach this host.
            '';
          };
          port = lib.mkOption {
            type = lib.types.port;
            default = 22;
            description = ''
              SSH port used to reach this host.
            '';
          };
          identityFile = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Path to the SSH private key used for authentication. Accepts a
              string (e.g. "~/.ssh/id_ed25519") or an absolute path; the value
              is forwarded verbatim to `ssh -i` / `NIX_SSHOPTS`.
            '';
          };
          proxyJump = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Intermediate host (or `user@host:port`) to proxy through.
            '';
          };
          proxyCommand = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Explicit SSH command used to reach the target (e.g.
              `ssh -W %d:%p bastion`).
            '';
          };
          sudo = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Whether the switch command should be escalated with sudo.
            '';
          };
          timeoutSecs = lib.mkOption {
            type = lib.types.ints.positive;
            default = 30;
            description = ''
              Overall SSH session timeout in seconds.
            '';
          };
          connectTimeoutSecs = lib.mkOption {
            type = lib.types.ints.positive;
            default = 10;
            description = ''
              SSH connection-establishment timeout in seconds.
            '';
          };
          extraSshArgs = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              Additional raw arguments appended to the SSH command line.
            '';
          };
          allowInsecure = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Allow insecure-but-needed SSH session options.
            '';
          };
        };
      };
      default = {
        user = "root";
        port = 22;
        sudo = false;
        timeoutSecs = 30;
        connectTimeoutSecs = 10;
        extraSshArgs = [];
        allowInsecure = false;
      };
      description = ''
        SSH connection profile for this host (1:1 with `SshProfileConfig` /
        the `[hosts.<name>]` TOML SSH keys).
      '';
    };

    build = lib.mkOption {
      type = lib.types.submodule {
        options = {
          buildHost = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Machine that builds the toplevel closure for this host.
            '';
          };
          substituters = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              Extra substituter URIs used during evaluation.
            '';
          };
          trustedPublicKeys = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              Public keys trusted for closure signing.
            '';
          };
          evalFlags = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              Extra `nix eval` flags applied when evaluating this host.
            '';
          };
          showTrace = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Emit evaluation trace output for this host.
            '';
          };
          impure = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Allow the use of non-pure values during evaluation.
            '';
          };
        };
      };
      default = {
        substituters = [];
        trustedPublicKeys = [];
        evalFlags = [];
        showTrace = false;
        impure = false;
      };
      description = ''
        Build customisation options (1:1 with `options.nod.build`).
      '';
    };

    rollout = lib.mkOption {
      type = lib.types.submodule {
        options = {
          priority = lib.mkOption {
            type = lib.types.ints.unsigned;
            default = 100;
            description = ''
              Lower numbers take precedence during a fleet rollout.
            '';
          };
          action = lib.mkOption {
            type = lib.types.enum [
              "switch"
              "boot"
              "test"
              "dry-run"
            ];
            default = "switch";
            description = ''
              The activation action performed by the switch command.
            '';
          };
          autoRollback = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Automatically roll back on a failed activation.
            '';
          };
          reboot = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Reboot the host after activation.
            '';
          };
          magicRollback = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Use the magic quiescence-based rollback scheme.
            '';
          };
          magicRollbackTimeoutSecs = lib.mkOption {
            type = lib.types.ints.positive;
            default = 60;
            description = ''
              How long the magic rollback waits for quiescence.
            '';
          };
          dependsOn = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [];
            description = ''
              List of host names that must be successfully deployed before this host.
            '';
          };
        };
      };
      default = {
        priority = 100;
        action = "switch";
        autoRollback = true;
        reboot = false;
        magicRollback = true;
        magicRollbackTimeoutSecs = 60;
        dependsOn = [];
      };
      description = ''
        Rollout / activation options (1:1 with `options.nod.rollout`).
      '';
    };

    healthChecks = lib.mkOption {
      type = lib.types.submodule {
        options = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Whether health checks run after activation.
            '';
          };
          timeoutSecs = lib.mkOption {
            type = lib.types.ints.positive;
            default = 30;
            description = ''
              Global health-check timeout in seconds.
            '';
          };
          systemd = lib.mkOption {
            type = lib.types.submodule {
              options = {
                checkRunning = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Verify that required systemd units are running.
                  '';
                };
                checkFailedUnits = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Report any systemd units in a failed state.
                  '';
                };
                checkRestartLoops = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Report units that systemd is restarting on its own
                    (`activating`/`auto-restart`).
                  '';
                };
                checkChangedUnits = lib.mkOption {
                  type = lib.types.bool;
                  default = true;
                  description = ''
                    Verify the units this activation restarted, started,
                    reloaded or added.
                  '';
                };
                maxRestarts = lib.mkOption {
                  type = lib.types.ints.unsigned;
                  default = 0;
                  description = ''
                    Allowed increase of `NRestarts` per declared unit relative
                    to the pre-activation baseline.
                  '';
                };
                requiredUnits = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [];
                  description = ''
                    systemd units that must be active after activation.
                  '';
                };
              };
            };
            default = {
              checkRunning = true;
              checkFailedUnits = true;
              checkRestartLoops = true;
              checkChangedUnits = true;
              requiredUnits = [];
              maxRestarts = 0;
            };
            description = ''
              systemd unit verification sub-settings.
            '';
          };
          tcpPorts = lib.mkOption {
            type = lib.types.listOf lib.types.port;
            default = [];
            description = ''
              TCP ports that must be listening after activation.
            '';
          };
          httpProbes = lib.mkOption {
            type = lib.types.listOf (
              lib.types.submodule {
                options = {
                  url = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      URL to probe over HTTP(S).
                    '';
                  };
                  expectedStatus = lib.mkOption {
                    type = lib.types.int;
                    default = 200;
                    description = ''
                      The HTTP status code expected from the probe.
                    '';
                  };
                  timeoutSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 10;
                    description = ''
                      Per-probe timeout in seconds.
                    '';
                  };
                };
              }
            );
            default = [];
            description = ''
              HTTP probes that must succeed after activation.
            '';
          };
          customProbes = lib.mkOption {
            type = lib.types.listOf (
              lib.types.submodule {
                options = {
                  name = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      Stable name for this custom probe.
                    '';
                  };
                  command = lib.mkOption {
                    type = lib.types.str;
                    description = ''
                      Shell command that checks the host; a zero exit status
                      indicates a passing probe.
                    '';
                  };
                  timeoutSecs = lib.mkOption {
                    type = lib.types.ints.positive;
                    default = 10;
                    description = ''
                      Per-probe timeout in seconds.
                    '';
                  };
                };
              }
            );
            default = [];
            description = ''
              Custom command-based probes that must succeed after activation.
            '';
          };
        };
      };
      default = {
        enable = true;
        timeoutSecs = 30;
        tcpPorts = [];
        httpProbes = [];
        customProbes = [];
      };
      description = ''
        Health-verification options (1:1 with `options.nod.healthChecks`).
      '';
    };

    hooks = lib.mkOption {
      type = lib.types.submodule {
        options = {
          preSwitchHook = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Command run immediately before activation.
            '';
          };
          postSwitchHook = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Command run immediately after activation.
            '';
          };
        };
      };
      default = {
        preSwitchHook = null;
        postSwitchHook = null;
      };
      description = ''
        Switch lifecycle hooks (1:1 with `options.nod.hooks`).
      '';
    };

    daemon = lib.mkOption {
      type = lib.types.submodule {
        options = {
          enable = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Enable the nod daemon on this host and include it in daemon
              inventory queries.
            '';
          };
          socket = lib.mkOption {
            type = lib.types.str;
            default = "/run/nod/daemon.sock";
            description = ''
              Socket the daemon binds; also the endpoint clients use.
            '';
          };
          package = lib.mkOption {
            type = lib.types.nullOr lib.types.package;
            default = null;
            description = ''
              The `nod` package providing the binary. Required when `enable`
              is true.
            '';
          };
          flakePath = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Flake root; also the unit's WorkingDirectory. Required when
              `enable` is true.
            '';
          };
          configFile = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Configuration file passed as `--config`.
            '';
          };
          policyFile = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Governance policy file passed as `--policy`.
            '';
          };
          eventNotify = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Command invoked asynchronously with each event record JSON line
              on stdin; passed as `--event-notify`.
            '';
          };
          stateDir = lib.mkOption {
            type = lib.types.str;
            default = "/var/lib/nod";
            description = ''
              Directory holding the reconciler state document and lock;
              passed as `--state-dir`.
            '';
          };
          remote = lib.mkOption {
            type = lib.types.str;
            default = "origin";
            description = ''
              Upstream Git remote name.
            '';
          };
          branch = lib.mkOption {
            type = lib.types.str;
            default = "main";
            description = ''
              Target Git branch.
            '';
          };
          interval = lib.mkOption {
            type = lib.types.ints.positive;
            default = 60;
            description = ''
              Reconciliation interval in seconds.
            '';
          };
          gateInterval = lib.mkOption {
            type = lib.types.ints.unsigned;
            default = 15;
            description = ''
              Remote-head check interval in seconds; 0 disables the gate.
            '';
          };
          targets = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = ''
              Target host specifiers; rendered as repeated `--target` flags.
            '';
          };
          all = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Target every discovered host.
            '';
          };
          tag = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Target hosts carrying this tag.
            '';
          };
          role = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = ''
              Target hosts with this role.
            '';
          };
          strategy = lib.mkOption {
            type = lib.types.str;
            default = "batch";
            description = ''
              Rollout strategy: `all`, `canary` or `batch`.
            '';
          };
          batchSize = lib.mkOption {
            type = lib.types.ints.positive;
            default = 1;
            description = ''
              Wave size for the batch strategy.
            '';
          };
          concurrency = lib.mkOption {
            type = lib.types.ints.positive;
            default = 4;
            description = ''
              Maximum in-flight hosts.
            '';
          };
          failFast = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Abort the rollout on the first failed host.
            '';
          };
          autoRollback = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Roll an unhealthy host back to its previous generation.
            '';
          };
          canaryHoldSecs = lib.mkOption {
            type = lib.types.ints.unsigned;
            default = 0;
            description = ''
              Seconds to hold the canary before promoting remaining waves;
              passed as `--canary-hold-secs`.
            '';
          };
          requireCanaryHealthy = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Require the canary host to be healthy before promoting
              remaining waves; passed as `--require-canary-healthy`.
            '';
          };
          allowDowngrade = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Allow integrating a revision that is not a descendant of the
              applied one.
            '';
          };
          requireSignature = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Require a verified signature on the integrated revision.
            '';
          };
          lastHosts = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = ''
              Hosts deployed after every other target; rendered as repeated
              `--last-host` flags.
            '';
          };
          reconcileProviders = lib.mkOption {
            type = lib.types.bool;
            default = false;
            description = ''
              Also reconcile the providers declared in the fleet
              configuration.
            '';
          };
          environmentFiles = lib.mkOption {
            type = lib.types.listOf (lib.types.either lib.types.path lib.types.str);
            default = [ ];
            description = ''
              Environment files passed to systemd as `EnvironmentFile=`.
            '';
          };
          user = lib.mkOption {
            type = lib.types.str;
            default = "nod";
            description = ''
              Systemd service user. When set to the default `nod`, the module
              creates a system user `nod` (no login shell, home = stateDir,
              createHome = false); overriding it to another name makes that
              account operator-managed.
            '';
          };
          group = lib.mkOption {
            type = lib.types.str;
            default = "nod";
            description = ''
              Systemd service group. When set to the default `nod`, the module
              creates a system group `nod`; overriding it to another name makes
              that group operator-managed.
            '';
          };
          timeoutStopSec = lib.mkOption {
            type = lib.types.ints.positive;
            default = 900;
            description = ''
              Time systemd waits for the daemon to stop.
            '';
          };
          extraArgs = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            description = ''
              Additional arguments appended to `ExecStart`.
            '';
          };
        };
      };
      default = { };
      description = ''
        Background reconciler daemon options and systemd unit rendering
        (ADR-050). Endpoint metadata (`enable`, `socket`) is also emitted in
        `config.nod.daemon` for fleet inventory queries.
      '';
    };

  };

  config = {
    # When policyFile is set, install it as the mandatory system policy path
    # unless it already points there. The daemon's --policy flag remains the
    # local layer; the loader deduplicates identical canonical paths.
    environment.etc."nod/policy.toml" = lib.mkIf (
      cfg.enable && cfg.policyFile != null && cfg.policyFile != "/etc/nod/policy.toml"
    ) {
      source = cfg.policyFile;
      mode = "0644";
    };

    # One service user + one service group by default. Operators that override
    # `daemon.user` / `daemon.group` manage those accounts themselves.
    users.groups = lib.mkIf (cfg.enable && cfg.group == "nod") {
      nod = { };
    };
    users.users = lib.mkIf (cfg.enable && cfg.user == "nod") {
      nod = {
        isSystemUser = true;
        group = cfg.group;
        home = cfg.stateDir;
        createHome = false;
        shell = pkgs.shadow;
        description = "nod GitOps reconciler service user";
      };
    };

    assertions = [
      {
        assertion = !cfg.enable || cfg.package != null;
        message = "options.nod.daemon.package must be set when options.nod.daemon.enable is true";
      }
      {
        assertion = !cfg.enable || cfg.flakePath != null;
        message = "options.nod.daemon.flakePath must be set when options.nod.daemon.enable is true";
      }
    ];

    # State layout (H3): root 0750 (not group-writable), private 0700 and
    # shared 2770 (setgid) owned by the service account. The daemon also
    # repairs/migrates the layout on start; tmpfiles covers boot ordering.
    systemd.tmpfiles.rules = lib.optionals (stateDirectory != null) [
      "d ${cfg.stateDir} 0750 ${cfg.user} ${cfg.group} -"
      "d ${cfg.stateDir}/private 0700 ${cfg.user} ${cfg.group} -"
      "d ${cfg.stateDir}/shared 2770 ${cfg.user} ${cfg.group} -"
    ];

    systemd.services."nod-daemon" = lib.mkIf cfg.enable {
      description = "Nod GitOps reconciler daemon";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        ExecStart = "${packageBin} daemon ${lib.concatStringsSep " " flags}";
        RuntimeDirectory = "nod";
        RuntimeDirectoryMode = "0750";
        StateDirectoryMode = "0750";
        UMask = "0007";
        Restart = "on-failure";
        KillSignal = "SIGTERM";
        TimeoutStopSec = cfg.timeoutStopSec;
        User = cfg.user;
        Group = cfg.group;
        SupplementaryGroups = [ cfg.group ];
        Environment = [
          "HOME=${cfg.stateDir}"
          "NOD_AUDIT_PATH=${cfg.stateDir}/shared/history.json"
        ];
      }
      // lib.optionalAttrs (cfg.flakePath != null) {
        WorkingDirectory = cfg.flakePath;
      }
      // lib.optionalAttrs (stateDirectory != null) {
        StateDirectory = stateDirectory;
      }
      // lib.optionalAttrs (cfg.environmentFiles != [ ]) {
        EnvironmentFile = map escapeArg cfg.environmentFiles;
      };
      path = [
        pkgs.bash
        pkgs.coreutils
        pkgs.gawk
        pkgs.git
        pkgs.nix
        pkgs.openssh
      ];
    };
  };
}