{ lib, ... }: {
  options.optFeature = lib.mkOption { type = lib.types.bool; default = true; };
  config.optFeature = true;
}
