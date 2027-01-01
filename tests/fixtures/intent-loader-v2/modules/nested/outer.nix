{ lib, ... }: {
  imports = [ ./inner.nix ];
  options.fixtureOuter = lib.mkOption { type = lib.types.bool; default = true; };
  config.fixtureOuter = true;
}
