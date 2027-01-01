{ config, lib, pkgs, ... }:
{
  system.stateVersion = "24.11";
  networking.hostName = "device";

  # Minimal bootable placeholders matching the nod.deviceImage default disk
  # labels for x86_64 UEFI. Replace with your hardware configuration if you
  # manage disks by UUID or without nod.deviceImage.
  fileSystems."/" = {
    device = lib.mkDefault "/dev/disk/by-label/nod-root";
    fsType = lib.mkDefault "ext4";
  };
  fileSystems."/boot" = {
    device = lib.mkDefault "/dev/disk/by-label/NOD-ESP";
    fsType = lib.mkDefault "vfat";
    options = lib.mkDefault [ "umask=0077" ];
  };
  boot.loader.systemd-boot.enable = lib.mkDefault true;
  boot.loader.grub.enable = lib.mkDefault false;
  boot.loader.efi.canTouchEfiVariables = lib.mkDefault false;

  # nod.deviceProfile and nod.deviceImage stay disabled in the hand-written
  # base. Declare the container image and settings as typed intents under
  # nod/intents/ (for example with `nod config set`/`nod config propose`);
  # plain `nix build` applies them through nod/loader.nix without nod installed.
  #
  # Store paths (for example an offline image archive) cannot be intent
  # literals; keep those in a hand-written module such as this one.
}
