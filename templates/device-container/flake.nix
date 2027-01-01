{
  description = "nod device-container template (NixOS container profile over nod.deviceProfile)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nod.url = "github:fleischerdesign/nod";
  };

  outputs = { self, nixpkgs, nod, ... }: {
    nixosConfigurations.device = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        nod.nixosModules.default
        (import ./nod/loader.nix { system = "device"; })
        ./hosts/device.nix
      ];
    };
  };
}
