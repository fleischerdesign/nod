# Pure-Nix conformance check for the vendored intent loader v1 (CFG-3 A6/A8).
# Evaluates lib.evalModules fixtures at build-graph evaluation time; builds a
# trivial derivation so `nix build .#checks.x86_64-linux.intent-loader` runs
# every assertion.
{ pkgs, lib, nodModule }:
let
  canonicalLoader = ../nix/intent-loader/v1.nix;
  canonicalLoaderV2 = ../nix/intent-loader/v2.nix;
  templateLoader = ../templates/device-container/nod/loader.nix;
  fixtureRoot = ./fixtures/intent-loader;
  templateDir = ../templates/device-container;

  optionsModule = { lib, ... }: {
    options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
    options.optInt = lib.mkOption { type = lib.types.int; default = 0; };
    options.optList = lib.mkOption { type = lib.types.listOf lib.types.str; default = [ ]; };
    options.optAttrs = lib.mkOption { type = lib.types.attrsOf lib.types.str; default = { }; };
    options.optScalar = lib.mkOption { type = lib.types.str; default = "default"; };
    options.optWeakList = lib.mkOption { type = lib.types.listOf lib.types.str; default = [ ]; };
    options.optWeakScalar = lib.mkOption { type = lib.types.str; default = "default"; };
    options.optApply = lib.mkOption { type = lib.types.int; default = 0; apply = x: x * 2; };
    options.optRecord = lib.mkOption {
      type = lib.types.submodule {
        options.name = lib.mkOption { type = lib.types.str; default = "none"; };
        options.enabled = lib.mkOption { type = lib.types.bool; default = false; };
      };
      default = { };
    };
    options.optOther = lib.mkOption { type = lib.types.str; default = "none"; };
    config.optList = [ "base" ];
    config.optAttrs = { base = "0"; };
    config.optScalar = "hand";
    config.optWeakList = lib.mkDefault [ "a" ];
    config.optWeakScalar = lib.mkDefault "weak";
  };

  evalOptions = system: intentsDir: extra: lib.evalModules {
    modules = [
      optionsModule
      extra
      (import canonicalLoader { inherit system intentsDir; })
    ];
  };

  optionsDir = fixtureRoot + "/options/intents";
  device = evalOptions "device" optionsDir { };
  other = evalOptions "other" optionsDir { };
  baseView = device.extendModules {
    modules = [ ({ lib, ... }: { nod.intents.enable = lib.mkForce false; }) ];
  };
  conflict = evalOptions "device" optionsDir ({ lib, ... }: { optBool = false; });
  overrideLocked = evalOptions "device" optionsDir ({ lib, ... }: {
    optScalar = lib.mkForce "hand-lock";
  });

  failSuccess = name:
    (builtins.tryEval (evalOptions "device" (fixtureRoot + "/${name}/intents") { })
      .config.nod.intents.applied).success;

  templateHost = templateDir + "/hosts/device.nix";
  deviceIntentDir = fixtureRoot + "/device-profile/intents";
  intentDevice = lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      nodModule
      (import canonicalLoader { system = "device"; intentsDir = deviceIntentDir; })
      templateHost
    ];
  };
  handDevice = lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      nodModule
      templateHost
      ({ lib, ... }: {
        nod.deviceProfile = {
          enable = true;
          image = {
            name = "registry:5000/fixture/app";
            digest = "sha256:${lib.concatStrings (lib.replicate 64 "a")}";
          };
          environment = { MODE = "test"; };
          containers.app = {
            restart = "always";
            ports = [ { container = 8080; } ];
          };
        };
      })
    ];
  };

  checks = {
    loaderCopyByteEqual = builtins.readFile canonicalLoaderV2 == builtins.readFile templateLoader;
    boolSet = device.config.optBool == true;
    intSet = device.config.optInt == 7;
    listOrder = device.config.optList == [ "first" "base" "alpha" "beta" ];
    attrsMerge = device.config.optAttrs == { base = "0"; one = "1"; two = "2"; };
    scalarOverride = device.config.optScalar == "intent";
    applyTransformed = device.config.optApply == 10;
    recordSet = device.config.optRecord.name == "record";
    markerIds = device.config.nod.intents.applied == [
      "add-attrs-one"
      "add-attrs-two"
      "add-list-a"
      "add-list-b"
      "add-list-order"
      "add-weak"
      "override-scalar"
      "set-apply"
      "set-bool"
      "set-int"
      "set-record"
    ];
    markerSystem = device.config.nod.intents.system == "device";
    loaderVersion = device.config.nod.intents.loaderVersion == "1";
    enabled = device.config.nod.intents.enable == true;
    _fileOrigin = map (definition: definition.file or null)
      device.options.optScalar.definitionsWithLocations
      == [ "nod/intents/override-scalar.json" ];
    perSystemDispatch = other.config.optOther == "other-only"
      && other.config.nod.intents.applied == [ "scope-other" ]
      && device.config.optOther == "none";
    baseViewDisabled = baseView.config.nod.intents.enable == false
      && baseView.config.nod.intents.applied == [ ]
      && baseView.config.optBool == false
      && baseView.config.optScalar == "hand"
      && baseView.config.nod.intents.system == "device";
    weakListReplacementTrap = device.config.optWeakList == [ "b" ];
    equalPriorityConflictFails = !(builtins.tryEval conflict.config.optBool).success;
    overrideVsBaseForceFails = !(builtins.tryEval overrideLocked.config.optScalar).success;
    failUnknownKey = !(failSuccess "fail-unknown-key");
    failMissingReason = !(failSuccess "fail-missing-reason");
    failValueKind = !(failSuccess "fail-kind");
    failScopeEmpty = !(failSuccess "fail-scope-empty");
    failScopeUnsorted = !(failSuccess "fail-scope-unsorted");
    failReservedPath = !(failSuccess "fail-reserved");
    failBadFileName = !(failSuccess "fail-bad-name");
    failSubdirectory = !(failSuccess "fail-subdir");
    templateDeviceDrvPathMatchesHand = intentDevice.config.system.build.toplevel.drvPath
      == handDevice.config.system.build.toplevel.drvPath;
    templateDeviceMarker = intentDevice.config.nod.intents.applied == [
      "add-environment"
      "set-device-container"
      "set-device-enable"
      "set-device-image-digest"
      "set-device-image-name"
    ];
  };
in
assert builtins.all (name: if checks.${name} then true else throw "intent-loader check failed: ${name}") (builtins.attrNames checks);
pkgs.runCommand "nod-intent-loader-check" { } ''
  touch $out
''
