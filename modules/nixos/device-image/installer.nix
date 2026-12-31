# Nod device-image installer system (ADR-096, layout v1).
#
# Separate minimal closure: it boots from the installer medium, contains the
# payload toplevel in system.extraDependencies, and runs nod-image-install once
# local filesystems are up. No network, SSH or documentation are included.
{ config, lib, pkgs, modulesPath, nodImage, ... }:
let
  nodImageInstall = pkgs.writeShellApplication {
    name = "nod-image-install";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.findutils
      pkgs.jq
      pkgs.gptfdisk
      pkgs.dosfstools
      pkgs.e2fsprogs
      pkgs.util-linux
      pkgs.nix
      pkgs.gnugrep
      pkgs.gawk
      config.systemd.package
      config.system.build.nixos-install
    ];
    text = ''
      export NOD_NIXOS_INSTALL="${config.system.build.nixos-install}/bin/nixos-install"
    '' + builtins.readFile ./nod-image-install.sh;
  };
in
{
  imports = [
    "${modulesPath}/profiles/all-hardware.nix"
  ];

  system.stateVersion = "24.11";

  # The payload closure must be available offline on the installer medium.
  system.extraDependencies = [ nodImage.payload ];

  networking.hostName = lib.mkDefault "nod-installer";
  networking.useDHCP = lib.mkForce false;
  networking.interfaces = lib.mkForce { };
  services.openssh.enable = lib.mkForce false;

  users.mutableUsers = false;
  users.allowNoPasswordLogin = true;
  users.users.root.hashedPassword = lib.mkForce "!";

  documentation.enable = false;
  documentation.nixos.enable = false;

  nix.settings = {
    substituters = lib.mkForce [ ];
    experimental-features = [ "nix-command" "flakes" ];
  };

  boot.kernelParams = [
    "console=tty0"
    "console=ttyS0"
  ];

  boot.loader.systemd-boot.enable = true;
  boot.loader.systemd-boot.editor = false;
  boot.loader.grub.enable = lib.mkForce false;
  boot.loader.efi.canTouchEfiVariables = lib.mkForce false;
  boot.loader.timeout = 0;

  # The installer root label is written by make-disk-image.nix. The installer
  # ESP is not mounted at runtime.
  fileSystems."/" = {
    device = "/dev/disk/by-label/nod-installer";
    fsType = "ext4";
  };

  environment.etc."nod-image/install.json" = {
    source = nodImage.installJson;
    mode = "0444";
  };

  systemd.services."nod-image-install" = {
    description = "Install the nod device image to the target disk";
    wantedBy = [ "multi-user.target" ];
    after = [
      "local-fs.target"
      "systemd-udev-trigger.service"
    ];
    wants = [ "local-fs.target" ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = "yes";
      Restart = "no";
      StandardOutput = "journal+console";
      StandardError = "journal+console";
      Environment = [
        "NOD_IMAGE_INSTALL_CONFIG=/etc/nod-image/install.json"
      ];
      ExecStart = "${nodImageInstall}/bin/nod-image-install";
    }
    // lib.optionalAttrs (!nodImage.install.unattended) {
      StandardInput = "tty-force";
      TTYPath = "/dev/tty1";
      TTYReset = "yes";
      TTYVHangup = "yes";
    };
  };

  # Interactive install reads the confirmation from tty1; no login prompt.
  # Disable getty units globally (services.getty installs the upstream
  # getty@/serial-getty@ units) and mask the tty1/serial instances explicitly.
  services.getty.enable = lib.mkForce false;
  systemd.services."getty@tty1".enable = lib.mkForce false;
  systemd.services."autovt@tty1".enable = lib.mkForce false;
  systemd.services."serial-getty@ttyS0".enable = lib.mkForce false;
  systemd.services."serial-getty@hvc0".enable = lib.mkForce false;
}
