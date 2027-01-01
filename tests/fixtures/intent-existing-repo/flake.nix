# Illustrative existing repository with no nod flake input.
# hosts are built by the shared builder with the anchor passed as a builder
# argument and `system = name` bound outside the module fixpoint.
{
  description = "existing repository fixture (no nod flake input)";
  outputs = { self, nixpkgs }:
    let
      hosts = import ./hosts.nix;
      mkSystem = import ./lib/mk-system.nix;
      loader = import ./nod/loader.nix;
    in {
      systems = builtins.mapAttrs
        (name: host: mkSystem {
          inherit name host loader;
          lib = nixpkgs.lib;
        })
        hosts;
    };
}
