{ lib, ... }: {
  options.fixtureModulesPath = lib.mkOption { type = lib.types.bool; default = true; };
  config.fixtureModulesPath = true;
}
