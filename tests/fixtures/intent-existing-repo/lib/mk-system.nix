# Shared existing-repository builder: the anchor is a builder argument and the
# loader's `system` name comes from this builder's `name` argument (B3
# builder-argument anchor form).
{ lib, optionsModule, anchor, name, host, scannedModules }:
lib.evalModules {
  specialArgs = { inherit name host; };
  modules = [ optionsModule anchor ] ++ scannedModules;
}
