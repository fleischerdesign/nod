# Nod boot assessment and boot-level fallback (ADR-099, DEC-4).
#
# Uses upstream systemd-boot boot counting plus a nod check ordered before
# boot-complete.target. A generation that fails to bring up the required units
# (kernel panic, initrd failure, stage-2 or nod-daemon failure) consumes a try
# and reboots until systemd-boot falls back to the last blessed generation.
{ lib, config, pkgs, options, ... }:
let
  inherit (lib) mkOption types;

  cfg = config.nod.bootAssessment;

  # Systemd service ExecStart quoting: keep simple words readable.
  escapeArg =
    value:
    let
      text = builtins.replaceStrings [ "%" "$" ] [ "%%" "$$" ] (toString value);
    in
    if text != "" && builtins.match "[A-Za-z0-9_./:@+=,-]+" text != null then
      text
    else
      lib.escapeShellArg text;

  bootCheckScript = pkgs.writeText "nod-boot-check.sh" (builtins.readFile ./boot-check.sh);
  bootRecoverScript = pkgs.writeText "nod-boot-recover.sh" (builtins.readFile ./boot-recover.sh);

  systemctl = "${config.systemd.package}/bin/systemctl";

  requiredUnitArgs = lib.concatMapStringsSep " " (
    unit: "--required-unit ${escapeArg unit}"
  ) cfg.requiredUnits;

  checkCommand = lib.concatStringsSep " " [
    "${pkgs.bash}/bin/bash"
    "${bootCheckScript}"
    requiredUnitArgs
    "--settle-secs ${toString cfg.settleSecs}"
    "--timeout-secs ${toString cfg.timeoutSecs}"
    "--reboot-on-failure ${if cfg.rebootOnFailure then "1" else "0"}"
    "--efi-var /sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"
    "--systemctl ${escapeArg systemctl}"
  ];

  recoverCommand = lib.concatStringsSep " " [
    "${pkgs.bash}/bin/bash"
    "${bootRecoverScript}"
    "--entries-dir /boot/loader/entries"
    "--profile /nix/var/nix/profiles/system"
    "--systemctl ${escapeArg systemctl}"
  ];

  bootAssessmentContract = pkgs.writeText "nod-boot-assessment.json" (
    builtins.toJSON {
      schema = "nod-boot-assessment/v1";
      enabled = cfg.enable;
      tries = cfg.tries;
      requiredUnits = cfg.requiredUnits;
      settleSecs = cfg.settleSecs;
      rebootAfterBootChange = cfg.rebootAfterBootChange;
    }
  );

  # Pure nixpkgs capability check used to guard the option definition; the
  # assertion below checks `options.boot.loader.systemd-boot ? bootCounting`
  # directly (kept lazy so evaluating config never recurses through options).
  bootCountingModule =
    pkgs.path + "/nixos/modules/system/boot/loader/systemd-boot/systemd-boot.nix";
  hasBootCounting =
    builtins.pathExists bootCountingModule
    && lib.hasInfix "bootCounting = {" (builtins.readFile bootCountingModule);
  hasBootCountingOption = options.boot.loader.systemd-boot ? bootCounting;
in
{
  options.nod.bootAssessment = {
    enable = mkOption {
      type = types.bool;
      default = config.nod ? deviceImage && config.nod.deviceImage.enable;
      defaultText = lib.literalExpression "config.nod.deviceImage.enable";
      description = ''
        Enable nod boot assessment: systemd-boot boot counting, the
        `nod-boot-check` unit before `boot-complete.target` and the
        `nod-boot-recover` unit on `nod-daemon` failure. Defaults to
        `nod.deviceImage.enable`; Entrance A hosts opt in.
      '';
    };

    tries = mkOption {
      type = types.ints.between 1 10;
      default = 3;
      description = ''
        Boot attempts a freshly written generation gets before systemd-boot
        considers it bad and falls back to an older good generation.
      '';
    };

    requiredUnits = mkOption {
      type = types.listOf types.str;
      default = lib.optional config.nod.daemon.enable "nod-daemon.service";
      defaultText = lib.literalExpression ''lib.optional config.nod.daemon.enable "nod-daemon.service"'';
      description = ''
        systemd units that must stay active without restarting for the boot
        check to pass.
      '';
    };

    settleSecs = mkOption {
      type = types.ints.between 1 600;
      default = 30;
      description = ''
        Seconds each required unit must stay active with an unchanged
        `NRestarts` counter.
      '';
    };

    timeoutSecs = mkOption {
      type = types.ints.between 30 3600;
      default = 300;
      description = ''
        Upper bound in seconds for the whole boot check.
      '';
    };

    panicRebootSecs = mkOption {
      type = types.ints.between 1 300;
      default = 10;
      description = ''
        Adds kernel parameters `panic=<n>` and `boot.panic_on_fail` so kernel
        and initrd failures reboot instead of hanging forever.
      '';
    };

    rebootOnFailure = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Reboot when the boot check fails and the entry still has tries left.
        Without tries left the check exits non-zero without rebooting.
      '';
    };

    watchdog = {
      runtimeSecs = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        description = ''
          Optional hardware watchdog runtime in seconds, written to
          `systemd.settings.Manager.RuntimeWatchdogSec`.
        '';
      };
    };

    rebootAfterBootChange = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Opt-in automatic reboot after a healthy `switch` whose closure changes
        the kernel, initrd or kernel parameters.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.boot.loader.systemd-boot.enable;
        message = "nod.bootAssessment requires boot.loader.systemd-boot.enable = true";
      }
      {
        assertion = !config.boot.loader.grub.enable;
        message = "nod.bootAssessment requires boot.loader.grub.enable = false";
      }
      {
        assertion = hasBootCounting && hasBootCountingOption;
        message = "nod.bootAssessment requires nixpkgs with systemd-boot bootCounting";
      }
    ];

    boot.kernelParams = [
      "panic=${toString cfg.panicRebootSecs}"
      "boot.panic_on_fail"
    ];

    # Guarded so an older nixpkgs fails the readable assertion above instead
    # of an unknown-option evaluation error.
    boot.loader.systemd-boot = lib.mkIf hasBootCounting {
      bootCounting = {
        enable = true;
        tries = cfg.tries;
      };
    };

    systemd.settings.Manager = lib.mkIf (cfg.watchdog.runtimeSecs != null) {
      RuntimeWatchdogSec = "${toString cfg.watchdog.runtimeSecs}s";
    };

    environment.etc."nod/boot-assessment.json" = {
      source = bootAssessmentContract;
      mode = "0644";
    };

    systemd.services."nod-boot-check" = {
      description = "Nod boot assessment check";
      requiredBy = [ "boot-complete.target" ];
      before = [ "boot-complete.target" ];
      after = cfg.requiredUnits ++ [ "multi-user.target" ];
      path = [
        pkgs.bash
        pkgs.coreutils
        pkgs.gnugrep
        config.systemd.package
      ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = checkCommand;
        StandardOutput = "journal+console";
        StandardError = "journal+console";
        TimeoutStartSec = "${toString (cfg.timeoutSecs + 30)}s";
      };
    };

    systemd.services."nod-boot-recover" = {
      description = "Nod boot assessment recovery reboot";
      path = [
        pkgs.bash
        pkgs.coreutils
        pkgs.gnugrep
        config.systemd.package
      ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = recoverCommand;
        StandardOutput = "journal+console";
        StandardError = "journal+console";
      };
    };

    systemd.services."nod-daemon" = lib.mkIf config.nod.daemon.enable {
      unitConfig.OnFailure = [ "nod-boot-recover.service" ];
    };
  };

}
