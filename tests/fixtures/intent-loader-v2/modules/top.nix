{ lib, ... }: {
  options.fixtureTop = lib.mkOption { type = lib.types.bool; default = true; };
  config.fixtureTop = true;
}
