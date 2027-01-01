# Pure-Nix checks.intent-existing-repo (CFG-4a): existing-repository fixture
# with a host table, shared builder whose anchor is a builder argument, scanned
# modules directory, cross-system reference, frozen-module fixture and trap
# cases. Pure evalModules; builds a trivial derivation to run every assertion.
{ pkgs, lib }:
let
  canonicalLoader = ../nix/intent-loader/v1.nix;
  fixtureRoot = ./fixtures/intent-existing-repo;

  optionsModule = { lib, config, name, ... }: {
    options.optBool = lib.mkOption { type = lib.types.bool; default = false; };
    options.optScalar = lib.mkOption { type = lib.types.str; default = "hand"; };
    options.optList = lib.mkOption { type = lib.types.listOf lib.types.str; default = [ ]; };
    options.optExtra = lib.mkOption { type = lib.types.str; default = "none"; };
    options.optFlag = lib.mkOption { type = lib.types.bool; default = false; };
    options.crossSummary = lib.mkOption { type = lib.types.str; default = ""; };
    options.system.build.toplevel = lib.mkOption { type = lib.types.unspecified; };
    config.optList = [ "base" ];
    config.system.build.toplevel = builtins.derivation {
      name = "existing-repo-${name}";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" "touch $out" ];
      summary = builtins.toJSON {
        inherit (config) optBool optScalar optList optExtra optFlag crossSummary;
      };
    };
  };

  hosts = import (fixtureRoot + "/hosts.nix");
  builder = import (fixtureRoot + "/lib/mk-system.nix");
  scannedModules = lib.mapAttrsToList
    (name: _: import (fixtureRoot + "/scanned" + "/${name}"))
    (builtins.readDir (fixtureRoot + "/scanned"));

  mkSystem = { anchorFor, name, host }: builder {
    inherit lib optionsModule name host scannedModules;
    anchor = anchorFor name;
  };
  intentAnchor = name: (import canonicalLoader { system = name; intentsDir = fixtureRoot + "/intents"; });
  frozenAnchor = name: (import (fixtureRoot + "/frozen.nix") { system = name; });
  handAnchor = name:
    let module = {
      config = {
        optScalar = "intent";
      } // lib.optionalAttrs (name == "alpha") {
        optBool = true;
        optList = lib.mkOrder 1500 [ "intent" ];
      };
    };
    in if name == "alpha" || name == "beta" then module else { };

  baseSystems = anchorFor:
    lib.mapAttrs (name: host: mkSystem { inherit anchorFor name host; }) hosts;

  withCross = configs:
    lib.mapAttrs (name: cfg:
      cfg.extendModules {
        modules = [
          ({ ... }: {
            config.crossSummary = lib.concatStringsSep "," (
              lib.mapAttrsToList
                (other: otherCfg: "${other}:${builtins.toJSON otherCfg.config.optBool}")
                configs
            );
          })
        ];
      })
      configs;

  intentSystems = withCross (baseSystems intentAnchor);
  frozenSystems = withCross (baseSystems frozenAnchor);
  handSystems = withCross (baseSystems handAnchor);

  # Half-anchored: alpha has the loader, beta has no anchor.
  halfAlpha = mkSystem { anchorFor = intentAnchor; name = "alpha"; host = hosts.alpha; };
  halfBeta = builder {
    inherit lib optionsModule scannedModules;
    anchor = { };
    name = "beta";
    host = hosts.beta;
  };

  # Trap cases use a separate intents dir and hand definitions.
  conflict = lib.evalModules {
    modules = [
      optionsModule
      ({ lib, ... }: { config.optBool = false; })
      (import canonicalLoader {
        system = "alpha";
        intentsDir = fixtureRoot + "/cases/conflict/intents";
      })
    ];
    specialArgs = { name = "alpha"; host = hosts.alpha; };
  };
  overrideLocked = lib.evalModules {
    modules = [
      optionsModule
      ({ lib, ... }: { config.optScalar = lib.mkForce "locked"; })
      (import canonicalLoader {
        system = "alpha";
        intentsDir = fixtureRoot + "/cases/override-locked/intents";
      })
    ];
    specialArgs = { name = "alpha"; host = hosts.alpha; };
  };

  flakeText = builtins.readFile (fixtureRoot + "/flake.nix");
  frozenText = builtins.readFile (fixtureRoot + "/frozen.nix");

  checks = {
    noNodFlakeInput = !(lib.hasInfix "inputs.nod" flakeText)
      && !(lib.hasInfix "nod.url" flakeText)
      && lib.hasInfix "mk-system" flakeText;
    frozenHeader = lib.hasPrefix "# nod frozen module v1" frozenText
      && !(lib.hasInfix "mkIf" frozenText)
      && !(lib.hasInfix "nod.intents" frozenText);
    markers = intentSystems.alpha.config.nod.intents.applied == [
      "add-optlist"
      "set-optbool"
      "set-optscalar"
    ] && intentSystems.beta.config.nod.intents.applied == [ "set-optscalar" ];
    values = intentSystems.alpha.config.optBool == true
      && intentSystems.alpha.config.optScalar == "intent"
      && intentSystems.alpha.config.optList == [ "base" "intent" ]
      && intentSystems.beta.config.optBool == false
      && intentSystems.beta.config.optScalar == "intent"
      && intentSystems.beta.config.optList == [ "base" ];
    scannedModulesApplied = intentSystems.alpha.config.optExtra == "a"
      && intentSystems.alpha.config.optFlag == true
      && intentSystems.beta.config.optExtra == "b"
      && intentSystems.beta.config.optFlag == false;
    crossSystemReference = intentSystems.beta.config.crossSummary
      == "alpha:true,beta:false";
    intentDrvMatchesHand = intentSystems.alpha.config.system.build.toplevel.drvPath
      == handSystems.alpha.config.system.build.toplevel.drvPath
      && intentSystems.beta.config.system.build.toplevel.drvPath
      == handSystems.beta.config.system.build.toplevel.drvPath;
    frozenDrvMatchesIntent = frozenSystems.alpha.config.system.build.toplevel.drvPath
      == intentSystems.alpha.config.system.build.toplevel.drvPath
      && frozenSystems.beta.config.system.build.toplevel.drvPath
      == intentSystems.beta.config.system.build.toplevel.drvPath;
    halfAnchoredDetectable = halfAlpha.config.nod.intents.applied != [ ]
      && !(halfBeta.options ? nod);
    conflictFails = !(builtins.tryEval conflict.config.optBool).success;
    overrideVsHandForceFails = !(builtins.tryEval overrideLocked.config.optScalar).success;
  };
in
assert builtins.all (name: if checks.${name} then true else throw "intent-existing-repo check failed: ${name}") (builtins.attrNames checks);
pkgs.runCommand "nod-intent-existing-repo-check" { } ''
  touch $out
''
