{
  description = "existing-repo v2 fixture (no nod flake input)";
  inputs.nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs-unstable }:
    let
      lib = nixpkgs-unstable.lib;
    in {
      nixosConfigurations.machine = lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          ./modules/base.nix
          ./modules/feature.nix
          (import ./nod/loader.nix { system = "machine"; })
        ];
      };
    };
}
