# Pure-Nix conformance check for the vendored intent loader v2 (CFG-4b §20 C3).
# Evaluates lib.evalModules fixtures at build-graph evaluation time; builds a
# trivial derivation so `nix build .#checks.x86_64-linux.intent-loader-v2`
# runs every assertion.
{ pkgs, lib, nodModule }:
let
  canonicalV1 = ../nix/intent-loader/v1.nix;
  canonicalV2 = ../nix/intent-loader/v2.nix;
  templateLoader = ../templates/device-container/nod/loader.nix;
  fixtureRoot = ./fixtures/intent-loader-v2;
  v1OptionsDir = ./fixtures/intent-loader/options/intents;
  deviceIntentDir = ./fixtures/intent-loader/device-profile/intents;
  templateDir = ../templates/device-container;
  templateHost = templateDir + "/hosts/device.nix";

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

  packageOptions = { lib, ... }: {
    options.optPkg = lib.mkOption { type = lib.types.nullOr lib.types.package; default = null; };
    options.optPkgList = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
    };
    config._module.args.pkgs = {
      hello = builtins.derivation {
        name = "fixture-hello";
        system = "x86_64-linux";
        builder = "/bin/sh";
      };
      byebye = builtins.derivation {
        name = "fixture-byebye";
        system = "x86_64-linux";
        builder = "/bin/sh";
      };
      notdrv = 1;
    };
  };

  evalWith = {
    system ? "device",
    loader,
    intentsDir,
    repoRoot ? fixtureRoot,
    modules ? [ ],
    specialArgs ? { },
  }:
    lib.evalModules {
      modules = [ optionsModule ] ++ modules ++ [
        (if loader == canonicalV1
         then import canonicalV1 { inherit system intentsDir; }
         else import canonicalV2 { inherit system intentsDir repoRoot; })
      ];
      inherit specialArgs;
    };

  baseViewOf = cfg: cfg.extendModules {
    specialArgs = { nodIntentsBaseView = true; };
    modules = [ ({ lib, ... }: { nod.intents.enable = lib.mkForce false; }) ];
  };

  v1Fixture = evalWith { loader = canonicalV1; intentsDir = v1OptionsDir; };
  v2Fixture = evalWith { loader = canonicalV2; intentsDir = v1OptionsDir; };

  exclusionModules = [
    (fixtureRoot + "/modules/top.nix")
    (fixtureRoot + "/modules/nested/outer.nix")
  ];
  excluded = evalWith {
    loader = canonicalV2;
    intentsDir = fixtureRoot + "/exclude-intents";
    modules = exclusionModules;
  };
  excludedBase = baseViewOf excluded;
  excludedDisabled = excluded.extendModules {
    modules = [ ({ lib, ... }: { nod.intents.enable = lib.mkForce false; }) ];
  };
  excludedOther = evalWith {
    system = "other";
    loader = canonicalV2;
    intentsDir = fixtureRoot + "/exclude-intents";
    modules = exclusionModules;
  };
  modulesPathEval = evalWith {
    loader = canonicalV2;
    intentsDir = fixtureRoot + "/modules-path-intents";
    modules = [
      ({ modulesPath, ... }: {
        imports = [ (modulesPath + "/modules-path/feature.nix") ];
      })
    ];
    specialArgs = { modulesPath = fixtureRoot; };
  };
  modulesPathBase = baseViewOf modulesPathEval;

  packages = lib.evalModules {
    modules = [
      packageOptions
      (import canonicalV2 {
        system = "device";
        intentsDir = fixtureRoot + "/package-intents";
        repoRoot = fixtureRoot;
      })
    ];
  };
  handPackages = lib.evalModules {
    modules = [
      packageOptions
      ({ pkgs, ... }: {
        config.optPkg = pkgs.hello;
        config.optPkgList = [ pkgs.hello pkgs.byebye ];
      })
    ];
  };

  flattenGraph = nodes:
    lib.concatMap (node: [ node ] ++ flattenGraph (node.imports or [ ])) nodes;
  graphNode = cfg: path:
    lib.findFirst
      (node: (node.key or "") == toString path)
      null
      (flattenGraph cfg.graph);

  failSuccess = intentsDir:
    (builtins.tryEval (evalWith {
      loader = canonicalV2;
      inherit intentsDir;
    }).config.nod.intents.applied).success;
  packageSuccess = intentsDir:
    (builtins.tryEval (lib.evalModules {
      modules = [
        packageOptions
        (import canonicalV2 { system = "device"; inherit intentsDir; repoRoot = fixtureRoot; })
      ];
    }).config.optPkg.name).success;

  frozenValid = evalWith {
    loader = canonicalV2;
    intentsDir = fixtureRoot + "/fail/freeze-valid/intents";
  };

  templateV1Device = lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      nodModule
      (import canonicalV1 { system = "device"; intentsDir = deviceIntentDir; })
      templateHost
    ];
  };
  templateV2Device = lib.nixosSystem {
    system = "x86_64-linux";
    modules = [
      nodModule
      (import templateLoader {
        system = "device";
        intentsDir = deviceIntentDir;
        repoRoot = templateDir;
      })
      templateHost
    ];
  };

  checks = {
    v2CopyByteEqual = builtins.readFile canonicalV2 == builtins.readFile templateLoader;
    v1IntentsAcceptedUnderV2 = v2Fixture.config.optBool == v1Fixture.config.optBool
      && v2Fixture.config.optInt == v1Fixture.config.optInt
      && v2Fixture.config.optList == v1Fixture.config.optList
      && v2Fixture.config.optAttrs == v1Fixture.config.optAttrs
      && v2Fixture.config.optScalar == v1Fixture.config.optScalar
      && v2Fixture.config.optApply == v1Fixture.config.optApply
      && v2Fixture.config.optRecord == v1Fixture.config.optRecord
      && v2Fixture.config.nod.intents.applied == v1Fixture.config.nod.intents.applied
      && v2Fixture.config.nod.intents.loaderVersion == "2"
      && v1Fixture.config.nod.intents.loaderVersion == "1";
    selectorDoesNotDispatch = excludedOther.config.optBool == false
      && excludedOther.config.nod.intents.applied == [ ];
    repoPathExclusionApplied = excluded.config.nod.intents.applied == [
      "exclude-nested"
      "exclude-top"
      "selector-set"
    ]
      && excluded.config.optBool == true
      && !(excluded.options ? fixtureTop)
      && !(excluded.options ? fixtureOuter)
      && !(excluded.options ? fixtureInner)
      && (graphNode excluded (fixtureRoot + "/modules/top.nix")).disabled == true
      && (graphNode excluded (fixtureRoot + "/modules/nested/outer.nix")).disabled == true;
    baseViewRestoresExclusions = excludedBase.config.nod.intents.applied == [ ]
      && excludedBase.config.nod.intents.enable == false
      && excludedBase.options ? fixtureTop
      && excludedBase.config.fixtureTop == true
      && excludedBase.config.fixtureInner == true
      && excludedBase.config.optBool == false;
    handDisableStillShowsExclusions = excludedDisabled.config.nod.intents.applied == [
      "exclude-nested"
      "exclude-top"
    ]
      && excludedDisabled.config.optBool == false
      && !(excludedDisabled.options ? fixtureTop);
    modulesPathExclusionApplied = modulesPathEval.config.nod.intents.applied == [
      "exclude-module-path"
    ]
      && !(modulesPathEval.options ? fixtureModulesPath)
      && modulesPathBase.options ? fixtureModulesPath
      && modulesPathBase.config.fixtureModulesPath == true;
    exclusionFailures = !(failSuccess (fixtureRoot + "/fail/missing-path/intents"))
      && !(failSuccess (fixtureRoot + "/fail/nod-path/intents"));
    freezeValidation = !(failSuccess (fixtureRoot + "/fail/freeze-set/intents"))
      && !(failSuccess (fixtureRoot + "/fail/freeze-bad-digest/intents"))
      && !(failSuccess (fixtureRoot + "/fail/freeze-add/intents"))
      && frozenValid.config.optList == [ "x" ]
      && frozenValid.config.nod.intents.applied == [ "freeze-valid" ];
    schemaAndSelectorValidation = !(failSuccess (fixtureRoot + "/fail/unknown-kind/intents"))
      && !(failSuccess (fixtureRoot + "/fail/schema3/intents"))
      && !(failSuccess (fixtureRoot + "/fail/selector-bad/intents"));
    packageValue = packages.config.nod.intents.applied == [ "add-pkg" "set-pkg" ]
      && packages.config.optPkg.drvPath == handPackages.config.optPkg.drvPath
      && packages.config.optPkgList == handPackages.config.optPkgList
      && packages.config.optPkg.name == "fixture-hello";
    packageFailures = !(packageSuccess (fixtureRoot + "/fail/package-missing/intents"))
      && !(packageSuccess (fixtureRoot + "/fail/package-non-drv/intents"));
    templateV1IntentsSameDrvPath =
      templateV1Device.config.system.build.toplevel.drvPath
      == templateV2Device.config.system.build.toplevel.drvPath
      && templateV2Device.config.nod.intents.loaderVersion == "2"
      && templateV2Device.config.nod.intents.applied == templateV1Device.config.nod.intents.applied;
  };
in
assert builtins.all (name: if checks.${name} then true else throw "intent-loader-v2 check failed: ${name}") (builtins.attrNames checks);
pkgs.runCommand "nod-intent-loader-v2-check" { } ''
  touch $out
''
