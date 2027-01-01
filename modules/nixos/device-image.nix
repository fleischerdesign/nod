# Nod self-installing device image (ADR-096, layout v1).
#
# This module turns a host configuration into a bootable installer medium that
# installs the payload system to a target disk and boots it. The image contains
# public trust material only: node keys, SSH host keys and enrollment tokens
# are created on the target's first boot, never baked into the image.
#
# Build outputs (plain definitions owned by this module while enabled):
#   system.build.raw  - raw GPT/EFI installer image directory
#   system.build.qcow - qcow2 conversion of the raw image directory
# Each output directory contains <baseName>.img|.qcow2, nod-image.json and
# SHA256SUMS.
{ lib, config, pkgs, modulesPath, ... }:
let
  inherit (lib) mkOption types;

  cfg = config.nod.deviceImage;
  node = config.nod.node;
  daemon = config.nod.daemon;

  toText = value: if builtins.isPath value then toString value else value;
  inNixStore =
    value:
    let
      text = toString value;
    in
    lib.hasPrefix "/nix/store/" text || text == "/nix/store";

  baseName = cfg.baseName;
  payloadToplevel = config.system.build.toplevel;
  imageId = builtins.substring 0 32 (builtins.baseNameOf (toString payloadToplevel));
  payloadClosureInfo = pkgs.closureInfo { rootPaths = [ payloadToplevel ]; };

  layoutSettings = {
    espSizeMiB = cfg.layout.espSizeMiB;
    espLabel = cfg.layout.espLabel;
    rootLabel = cfg.layout.rootLabel;
  };

  installSettings = {
    targetDevice = cfg.install.targetDevice;
    unattended = cfg.install.unattended;
    overwrite = cfg.install.overwrite;
    afterInstall = cfg.install.afterInstall;
    minDiskSizeMiB = cfg.install.minDiskSizeMiB;
  };

  enrollmentPin =
    if node.enrollment.coordinatorNodeId != null then
      node.enrollment.coordinatorNodeId
    else
      node.enrollment.trustAnchor;

  # Public trust material recorded in the manifest (never private keys or
  # tokens). ADR-091 authorization keys are not part of layout v1.
  trust = {
    node = {
      trustAnchors = node.trust.trustAnchors;
    };
    enrollment = {
      coordinatorNodeId = node.enrollment.coordinatorNodeId;
      trustAnchor = node.enrollment.trustAnchor;
    };
    coordinator = {
      nodeId = if node.coordinator == null then null else node.coordinator.nodeId;
      trustAnchor = if node.coordinator == null then null else node.coordinator.trustAnchor;
    };
    policy = {
      trustAnchors = node.policy.trustAnchors;
    };
    store = {
      trustedNixKeys = node.store.trust.trustedNixKeys;
    };
    cache = {
      trustedNixKeys = node.cache.trust.trustedNixKeys;
    };
    nix = {
      trustedPublicKeys = config.nix.settings."trusted-public-keys" or [ ];
    };
  };

  # Runtime paths that must not exist in the freshly installed filesystem.
  # Store paths are forbidden by assertions and are expected in /nix/store.
  guardPaths = lib.unique (
    lib.filter
      (path: path != null && lib.hasPrefix "/" path && !inNixStore path)
      (
        [
          daemon.stateDir
          node.state.root
          "/var/lib/nod"
          "/var/lib/nod/private/node.key"
          node.identity.keyPath
          node.enrollment.tokenFile
          node.cache.storage.s3.accessKeyIdFile
          node.cache.storage.s3.secretAccessKeyFile
        ]
        ++ node.cache.signingKeyPaths
        ++ map toText daemon.environmentFiles
      )
  );

  # Effective minimum target disk size: explicit setting, otherwise derived
  # from the payload NAR closure size (x1.3 + ESP + 1 GiB, rounded up to MiB).
  minSizeScript = ''
    total_nar=$(cat ${payloadClosureInfo}/total-nar-size)
    ${
      if cfg.install.minDiskSizeMiB != null then
        "min_mib=${toString cfg.install.minDiskSizeMiB}"
      else
        ''
          min_mib=$(( (total_nar * 13 / 10 + ${toString (cfg.layout.espSizeMiB * 1048576)} + 1073741824 + 1048575) / 1048576 ))
        ''
    }
  '';

  installJson = pkgs.runCommand "nod-image-install.json" {
    nativeBuildInputs = [ pkgs.jq ];
  } ''
    ${minSizeScript}
    jq -n \
      --arg schema "nod-image-install/v1" \
      --argjson layoutVersion 1 \
      --arg payload ${lib.escapeShellArg (toString payloadToplevel)} \
      --arg imageId ${lib.escapeShellArg imageId} \
      --arg baseName ${lib.escapeShellArg baseName} \
      --arg hostName ${lib.escapeShellArg config.networking.hostName} \
      --argjson layout ${lib.escapeShellArg (builtins.toJSON layoutSettings)} \
      --argjson install ${lib.escapeShellArg (builtins.toJSON installSettings)} \
      --argjson guardPaths ${lib.escapeShellArg (builtins.toJSON guardPaths)} \
      --argjson enrollmentPin ${lib.escapeShellArg (builtins.toJSON enrollmentPin)} \
      --argjson minDiskSizeMiB "$min_mib" \
      '{
        schema: $schema,
        layoutVersion: $layoutVersion,
        payload: $payload,
        imageId: $imageId,
        baseName: $baseName,
        hostName: $hostName,
        layout: $layout,
        install: ($install + {minDiskSizeMiB: $minDiskSizeMiB}),
        guardPaths: $guardPaths,
        enrollmentPin: $enrollmentPin
      }' > $out
  '';

  installerConfig = (import (modulesPath + "/../lib/eval-config.nix") {
    system = null;
    pkgs = pkgs;
    specialArgs = {
      nodImage = {
        payload = payloadToplevel;
        inherit installJson imageId baseName;
        hostName = config.networking.hostName;
        layout = layoutSettings;
        install = installSettings;
      };
    };
    modules = [ ./device-image/installer.nix ];
  }).config;

  mkManifest =
    format: file:
    pkgs.runCommand "nod-image-${format}-manifest.json" {
      nativeBuildInputs = [ pkgs.jq ];
    } ''
      ${minSizeScript}
      jq -n \
        --arg schema "nod-image/v1" \
        --argjson layoutVersion 1 \
        --arg format ${lib.escapeShellArg format} \
        --arg file ${lib.escapeShellArg file} \
        --arg imageId ${lib.escapeShellArg imageId} \
        --arg baseName ${lib.escapeShellArg baseName} \
        --arg hostName ${lib.escapeShellArg config.networking.hostName} \
        --arg payload ${lib.escapeShellArg (toString payloadToplevel)} \
        --arg installer ${lib.escapeShellArg (toString installerConfig.system.build.toplevel)} \
        --argjson layout ${lib.escapeShellArg (builtins.toJSON layoutSettings)} \
        --argjson install ${lib.escapeShellArg (builtins.toJSON installSettings)} \
        --argjson trust ${lib.escapeShellArg (builtins.toJSON trust)} \
        --argjson minDiskSizeMiB "$min_mib" \
        '{
          schema: $schema,
          layoutVersion: $layoutVersion,
          format: $format,
          file: $file,
          imageId: $imageId,
          baseName: $baseName,
          hostName: $hostName,
          payload: $payload,
          installer: $installer,
          layout: $layout,
          install: ($install + {minDiskSizeMiB: $minDiskSizeMiB}),
          trust: $trust
        }' > $out
    '';

  rawManifest = mkManifest "raw" "${baseName}.img";
  qcowManifest = mkManifest "qcow2" "${baseName}.qcow2";

  rawImage = import (modulesPath + "/../lib/make-disk-image.nix") {
    inherit lib pkgs;
    config = installerConfig;
    format = "raw";
    partitionTableType = "efi";
    label = "nod-installer";
    diskSize = "auto";
    additionalSpace = "512M";
    copyChannel = false;
    baseName = baseName;
    name = "nod-image-${baseName}-raw";
    postVM = ''
      ${pkgs.coreutils}/bin/cp ${rawManifest} $out/nod-image.json
      (cd $out && ${pkgs.coreutils}/bin/sha256sum ${baseName}.img nod-image.json > SHA256SUMS)
    '';
  };

  qcowImage = pkgs.runCommand "nod-image-${baseName}-qcow2" {
    nativeBuildInputs = [
      pkgs.coreutils
      pkgs.qemu-utils
    ];
  } ''
    mkdir -p $out
    ${pkgs.qemu-utils}/bin/qemu-img convert -f raw -O qcow2 \
      ${rawImage}/${baseName}.img $out/${baseName}.qcow2
    ${pkgs.coreutils}/bin/cp ${qcowManifest} $out/nod-image.json
    (cd $out && ${pkgs.coreutils}/bin/sha256sum ${baseName}.qcow2 nod-image.json > SHA256SUMS)
  '';

  hasNixStoreTarget =
    values: lib.any (value: value != null && inNixStore value) values;
in
{
  options.nod.deviceImage = {
    enable = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Build a self-installing device image for this host: the medium boots a
        minimal installer that writes the host system to a target disk and
        reboots into it. Off by default. Only x86_64-linux is supported in
        layout v1.
      '';
    };

    baseName = mkOption {
      type = types.strMatching "^[A-Za-z0-9._-]{1,64}$";
      default = "nod-${config.networking.hostName}";
      defaultText = lib.literalExpression ''"nod-''${config.networking.hostName}"'';
      description = ''
        Base name used for the image directory and image file
        (`<baseName>.img` / `<baseName>.qcow2`).
      '';
    };

    install = mkOption {
      type = types.submodule {
        options = {
          targetDevice = mkOption {
            type = types.nullOr (types.strMatching "^/dev/[^[:space:]]+$");
            default = null;
            description = ''
              Explicit whole target disk (for example `/dev/sda`). Null selects
              the only eligible whole disk automatically and refuses when zero
              or multiple candidates exist.
            '';
          };

          unattended = mkOption {
            type = types.bool;
            default = false;
            description = ''
              Proceed without the interactive `erase <disk>` confirmation. Only
              empty disks and partial installs of the same image proceed
              without `install.overwrite = "allow"`.
            '';
          };

          overwrite = mkOption {
            type = types.enum [
              "empty-only"
              "allow"
            ];
            default = "empty-only";
            description = ''
              Whether a non-empty target disk may be erased. `empty-only`
              (default) refuses non-empty disks; `allow` permits erasing them
              when the installation is confirmed and requires `unattended = true`.
            '';
          };

          afterInstall = mkOption {
            type = types.enum [
              "reboot"
              "poweroff"
            ];
            default = "reboot";
            description = ''
              Action after a successful installation. An already-installed
              target always powers off without writing.
            '';
          };

          minDiskSizeMiB = mkOption {
            type = types.nullOr types.ints.positive;
            default = null;
            description = ''
              Minimum target disk size in MiB. Null derives the minimum from
              the payload NAR size (`payload NAR * 1.3 + ESP + 1 GiB`).
            '';
          };
        };
      };
      default = { };
      description = ''
        Installation behaviour baked into the installer medium.
      '';
    };

    layout = mkOption {
      type = types.submodule {
        options = {
          espSizeMiB = mkOption {
            type = types.ints.between 128 4096;
            default = 512;
            description = ''
              Size of the target EFI System Partition in MiB (partition 1).
            '';
          };

          espLabel = mkOption {
            type = types.strMatching "^[A-Z0-9_-]{1,11}$";
            default = "NOD-ESP";
            description = ''
              Filesystem label of the target ESP. Must not be `ESP` because
              `make-disk-image.nix` hard-codes the installer ESP label.
            '';
          };

          rootLabel = mkOption {
            type = types.strMatching "^[a-z0-9_-]{1,16}$";
            default = "nod-root";
            description = ''
              Filesystem label of the target root filesystem. Must not be
              `nod-installer` (installer medium) or `nixos` (generic image).
            '';
          };
        };
      };
      default = { };
      description = ''
        Target disk layout and filesystem labels (layout v1).
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = pkgs.stdenv.hostPlatform.system == "x86_64-linux";
        message = "nod.deviceImage supports x86_64-linux only in layout v1";
      }
      {
        assertion = config.boot.loader.systemd-boot.enable;
        message = "nod.deviceImage requires boot.loader.systemd-boot.enable = true";
      }
      {
        assertion = !config.boot.loader.grub.enable;
        message = "nod.deviceImage requires boot.loader.grub.enable = false";
      }
      {
        assertion = !config.boot.loader.efi.canTouchEfiVariables;
        message = "nod.deviceImage requires boot.loader.efi.canTouchEfiVariables = false";
      }
      {
        assertion =
          config.fileSystems ? "/"
          && config.fileSystems."/".device == "/dev/disk/by-label/${cfg.layout.rootLabel}"
          && config.fileSystems."/".fsType == "ext4";
        message =
          "nod.deviceImage owns the disk layout: fileSystems.\"/\" must mount "
          + "/dev/disk/by-label/${cfg.layout.rootLabel} (ext4); hardware config by-uuid mounts must go";
      }
      {
        assertion =
          config.fileSystems ? "/boot"
          && config.fileSystems."/boot".device == "/dev/disk/by-label/${cfg.layout.espLabel}"
          && config.fileSystems."/boot".fsType == "vfat";
        message =
          "nod.deviceImage owns the disk layout: fileSystems.\"/boot\" must mount "
          + "/dev/disk/by-label/${cfg.layout.espLabel} (vfat); hardware config by-uuid mounts must go";
      }
      {
        assertion = cfg.layout.espLabel != "ESP";
        message = "nod.deviceImage.layout.espLabel must not be \"ESP\" (reserved by make-disk-image.nix for the installer ESP)";
      }
      {
        assertion = cfg.layout.rootLabel != "nod-installer" && cfg.layout.rootLabel != "nixos";
        message = "nod.deviceImage.layout.rootLabel must not be \"nod-installer\" or \"nixos\"";
      }
      {
        assertion = node.identity.nodeId == null;
        message = "nod.deviceImage requires nod.node.identity.nodeId = null (the node key is generated on first boot)";
      }
      {
        assertion = node.identity.keyPath == null || !inNixStore node.identity.keyPath;
        message = "nod.deviceImage: nod.node.identity.keyPath must not point into /nix/store (the image contains no private keys)";
      }
      {
        assertion = node.enrollment.tokenFile == null || !inNixStore node.enrollment.tokenFile;
        message = "nod.deviceImage: nod.node.enrollment.tokenFile must not point into /nix/store (the image contains no reusable tokens)";
      }
      {
        assertion = !(hasNixStoreTarget node.cache.signingKeyPaths);
        message = "nod.deviceImage: nod.node.cache.signingKeyPaths must not point into /nix/store (the image contains no private keys)";
      }
      {
        assertion = !(hasNixStoreTarget [
          node.cache.storage.s3.accessKeyIdFile
          node.cache.storage.s3.secretAccessKeyFile
        ]);
        message = "nod.deviceImage: cache S3 credential *File paths must not point into /nix/store";
      }
      {
        assertion = !(hasNixStoreTarget (map toText daemon.environmentFiles));
        message = "nod.deviceImage: nod.daemon.environmentFiles must not point into /nix/store";
      }
      {
        assertion = cfg.install.overwrite != "allow" || cfg.install.unattended;
        message = "nod.deviceImage.install.overwrite = \"allow\" requires nod.deviceImage.install.unattended = true";
      }
    ];

    fileSystems = {
      "/" = lib.mkDefault {
        device = "/dev/disk/by-label/${cfg.layout.rootLabel}";
        fsType = "ext4";
      };
      "/boot" = lib.mkDefault {
        device = "/dev/disk/by-label/${cfg.layout.espLabel}";
        fsType = "vfat";
        options = [ "umask=0077" ];
      };
    };

    boot.loader.systemd-boot.enable = lib.mkDefault true;
    boot.loader.grub.enable = lib.mkDefault false;
    boot.loader.efi.canTouchEfiVariables = lib.mkDefault false;

    # Layout contract read by the pre-activation layout check (ADR-099): a
    # release changing the disk layout is refused before activation instead of
    # leaving a device that cannot boot.
    environment.etc."nod/device-layout.json" = {
      source = pkgs.writeText "nod-device-layout.json" (
        builtins.toJSON {
          layoutVersion = 1;
          espLabel = cfg.layout.espLabel;
          rootLabel = cfg.layout.rootLabel;
        }
      );
      mode = "0644";
    };

    system.build = {
      raw = rawImage;
      qcow = qcowImage;
    };
  };
}
