# Pure-Nix checks.intent-existing-repo-v2 (CFG-4b §20 C3/C9/C23):
# real nixosSystem fixture path identity, stored selector systems, frozen v2
# fixture equality and no nod flake input.
{ pkgs, lib, nodModule }:
let
  canonicalV2 = ../nix/intent-loader/v2.nix;
  fixtureRoot = ./fixtures/intent-existing-repo-v2;
  templateHost = ../templates/device-container/hosts/device.nix;
  flakeText = builtins.readFile (fixtureRoot + "/flake.nix");
  intentSystem = lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      nodModule
      templateHost
      (fixtureRoot + "/modules/base.nix")
      (fixtureRoot + "/modules/feature.nix")
      (import canonicalV2 {
        system = "machine";
        intentsDir = fixtureRoot + "/intents";
        repoRoot = fixtureRoot;
      })
    ];
  };
  frozenSystem = lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      nodModule
      templateHost
      (fixtureRoot + "/modules/base.nix")
      (fixtureRoot + "/modules/feature.nix")
      (import (fixtureRoot + "/nod/frozen.nix") { system = "machine"; })
    ];
  };
  flatten = nodes: builtins.concatMap (node: [ node ] ++ flatten (node.imports or [ ])) nodes;
  graphNode = path:
    lib.findFirst
      (node: lib.hasSuffix path (node.key or ""))
      null
      (flatten intentSystem.graph);
  setFlagDoc = builtins.fromJSON (builtins.readFile (fixtureRoot + "/intents/set-flag.json"));
  checks = {
    noNodFlakeInput = !(lib.hasInfix "inputs.nod" flakeText)
      && !(lib.hasInfix "nod.url" flakeText)
      && lib.hasInfix "./nod/loader.nix" flakeText;
    markers = intentSystem.config.nod.intents.applied == [
      "exclude-feature"
      "set-flag"
    ] && intentSystem.config.nod.intents.loaderVersion == "2";
    storedSelectorSystems = setFlagDoc.schema_version == 2
      && setFlagDoc.scope.systems == [ "machine" ]
      && setFlagDoc.scope.selector.tag == "edge";
    exclusionApplied = !(intentSystem.options ? optFeature)
      && intentSystem.config.optFlag == true
      && (graphNode "/modules/feature.nix").disabled == true;
    frozenMatchesIntent = frozenSystem.config.system.build.toplevel.drvPath
      == intentSystem.config.system.build.toplevel.drvPath
      && !(frozenSystem.options ? optFeature)
      && frozenSystem.config.optFlag == true;
  };
in
assert builtins.all (name: if checks.${name} then true else throw "intent-existing-repo-v2 check failed: ${name}") (builtins.attrNames checks);
pkgs.runCommand "nod-intent-existing-repo-v2-check" { } ''
  touch $out
''
