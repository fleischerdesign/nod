{ lib, ... }: {
  options.optFlag = lib.mkOption { type = lib.types.bool; default = false; };
}
