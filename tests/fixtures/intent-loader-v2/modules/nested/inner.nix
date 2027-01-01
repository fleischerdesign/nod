{ lib, ... }: {
  options.fixtureInner = lib.mkOption { type = lib.types.bool; default = true; };
  config.fixtureInner = true;
}
