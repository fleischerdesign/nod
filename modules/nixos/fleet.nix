# Nod fleet declaration as a typed NixOS module.
#
# The host profile (`options.nod`, `nixosModules.default`) describes one
# machine; this module describes the fleet a reconciler manages. It is data:
# the flake output `nod = config.services.nod.fleet` is what the daemon reads,
# either as a value (this module) or from a `.nod.toml` file (other users).
#
# An integration is the user-facing declared instance (provider adapter +
# settings + desired state + policy + schedule/credentials). The option names
# are the Nix names (`interval`, `maxDeletions`); `fleet` projects them onto the
# protocol names (`interval_secs`, `max_deletions`) in exactly one place.
{ config, lib, options, ... }:
let
  cfg = config.services.nod;

  # One resource in an inline declaration. The provider's constructors type the
  # attributes; the core's contract is kind, id and an attributes object.
  resource = lib.types.submodule {
    options = {
      kind = lib.mkOption {
        type = lib.types.str;
        description = "Resource kind, e.g. `authentik.group`.";
      };
      id = lib.mkOption {
        type = lib.types.str;
        description = "Provider-scoped identifier.";
      };
      attributes = lib.mkOption {
        type = lib.types.attrs;
        default = { };
        description = "Provider-specific attributes; the declaration names a subset.";
      };
    };
  };

  derivation = lib.types.submodule {
    options = {
      id = lib.mkOption {
        type = lib.types.str;
        description = "Stable rule id; used for provenance and the deletion budget.";
      };
      from = lib.mkOption {
        type = lib.types.submodule {
          options = {
            kind = lib.mkOption { type = lib.types.str; };
            id = lib.mkOption { type = lib.types.str; };
            attribute = lib.mkOption { type = lib.types.str; };
          };
        };
      };
      template = lib.mkOption {
        type = lib.types.submodule {
          options = {
            kind = lib.mkOption { type = lib.types.str; };
            id = lib.mkOption { type = lib.types.str; };
            attributes = lib.mkOption {
              type = lib.types.attrs;
              default = { };
            };
          };
        };
      };
      maxDeletions = lib.mkOption {
        type = lib.types.ints.unsigned;
        default = 0;
        description = "How many derived removals this rule may cause in one run.";
      };
    };
  };

  document = lib.types.submodule {
    options = {
      schema = lib.mkOption {
        type = lib.types.ints.between 1 2;
        default = 2;
        description = "Desired-state schema; `derive` requires 2.";
      };
      resources = lib.mkOption {
        type = lib.types.listOf resource;
        default = [ ];
      };
      absent = lib.mkOption {
        type = lib.types.listOf resource;
        default = [ ];
      };
      derive = lib.mkOption {
        type = lib.types.listOf derivation;
        default = [ ];
      };
    };
  };

  integration = lib.types.submodule {
    options = {
      provider = lib.mkOption {
        type = lib.types.either lib.types.package (lib.types.either lib.types.str lib.types.path);
        description = ''
          Provider adapter package derivation or executable path. A package is
          resolved with `lib.getExe` and added to `nod-daemon`'s PATH.
        '';
      };
      settings = lib.mkOption {
        type = lib.types.attrs;
        default = { };
        description = "Provider settings; validated by the provider's handshake.";
      };
      desired = lib.mkOption {
        type = lib.types.oneOf [
          lib.types.str
          lib.types.path
          document
        ];
        description = ''
          The declaration: an inline document, or a path to a JSON file. A flake
          carries the document; a configuration file names a file.
        '';
      };
      apply = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Whether the daemon may apply changes (default: dry-run only).";
      };
      interval = lib.mkOption {
        type = lib.types.ints.positive;
        default = 300;
        description = "Cadence in seconds for the daemon.";
      };
      timeout = lib.mkOption {
        type = lib.types.ints.positive;
        default = 60;
        description = "Timeout for one provider operation in seconds.";
      };
      order = lib.mkOption {
        type = lib.types.enum [
          "before-hosts"
          "after-hosts"
          "independent"
        ];
        default = "independent";
        description = "Where the integration runs relative to the host sweep.";
      };
      failurePolicy = lib.mkOption {
        type = lib.types.enum [
          "abort"
          "continue"
        ];
        default = "abort";
        description = ''
          Rollout-coupled failure policy: `abort` fails the rollout, `continue`
          records the node failure and lets the host rollout proceed.
        '';
      };
      runsOn = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Explicit host placement; null schedules on every host.";
      };
      env = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Environment variable names the provider adapter receives.";
      };
      environmentFiles = lib.mkOption {
        type = lib.types.listOf (lib.types.either lib.types.path lib.types.str);
        default = [ ];
        description = ''
          Environment files holding KEY=VALUE secrets for the names in `env`.
          The daemon reads them for the provider child and validates they exist.
        '';
      };
      policy = lib.mkOption {
        type = lib.types.submodule {
          options = {
            protect = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              description = "Resource id patterns that may never be deleted.";
            };
            maxDeletions = lib.mkOption {
              type = lib.types.ints.unsigned;
              default = 0;
              description = "Maximum implicit deletions in one run.";
            };
          };
        };
        default = { };
        description = "What the core allows this integration's runs to delete.";
      };
      dependsOn = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Other integration names that must reconcile before this one.";
      };
    };
  };

  # A document is an attrset with `resources` (the submodule coerces it); a path
  # or string is passed through untouched.
  projectDesired =
    desired:
    if builtins.isAttrs desired && (desired ? resources) then desired else toString desired;

  providerCommand =
    provider:
    if lib.isDerivation provider then lib.getExe provider else toString provider;

  phaseRank =
    order:
    if order == "before-hosts" then
      0
    else if order == "after-hosts" then
      1
    else
      null;

  dependencyErrors =
    integrations:
    let
      names = builtins.attrNames integrations;
      unknown = lib.concatMap (
        name:
        map (dep: "integration `${name}` depends on unknown integration `${dep}`") (
          builtins.filter (dep: !(builtins.elem dep names)) integrations.${name}.dependsOn
        )
      ) names;
      independentSources = lib.concatMap (
        name:
        let
          entry = integrations.${name};
        in
        if entry.order == "independent" && entry.dependsOn != [ ] then
          [ "independent integration `${name}` cannot declare dependsOn" ]
        else
          [ ]
      ) names;
      independentTargets = lib.concatMap (
        name:
        map (dep: "integration `${name}` cannot depend on independent integration `${dep}`") (
          builtins.filter (
            dep: (builtins.elem dep names) && integrations.${dep}.order == "independent"
          ) integrations.${name}.dependsOn
        )
      ) names;
      backward = lib.concatMap (
        name:
        let
          entry = integrations.${name};
        in
        map (dep: "integration `${name}` depends on `${dep}`, which is in a later phase") (
          builtins.filter (
            dep:
            (builtins.elem dep names)
            && phaseRank entry.order != null
            && phaseRank integrations.${dep}.order != null
            && phaseRank integrations.${dep}.order > phaseRank entry.order
          ) entry.dependsOn
        )
      ) names;
      reaches =
        start: current: visited:
        let deps = integrations.${current}.dependsOn;
        in builtins.any (
          dep: dep == start || (!(builtins.elem dep visited) && reaches start dep (visited ++ [ dep ]))
        ) deps;
      cycles =
        if unknown != [ ] then
          [ ]
        else
          map (name: "integration dependency cycle involving `${name}`") (
            builtins.filter (name: reaches name name [ name ]) names
          );
    in
    unknown ++ independentSources ++ independentTargets ++ backward ++ cycles;

  pathChecks = lib.concatStringsSep "\n" (
    lib.mapAttrsToList (
      _name: entry:
      let
        # Interpolate paths and derivations before shell escaping: `toString`
        # drops string context for path literals, which would keep the file out
        # of the unit closure while preStart still referenced it.
        desiredPath =
          if builtins.isAttrs entry.desired && (entry.desired ? resources) then null
          else "${entry.desired}";
        paths = lib.filter (path: path != null) (
          [ desiredPath ] ++ map (path: "${path}") entry.environmentFiles
        );
      in
      lib.concatMapStringsSep "\n" (
        path:
        "test -e ${lib.escapeShellArg path} || { echo ${lib.escapeShellArg "nod-daemon: missing file ${path}"} >&2; exit 1; }"
      ) paths
    ) cfg.integrations
  );

  providerPackages = lib.filter lib.isDerivation (
    lib.mapAttrsToList (_name: entry: entry.provider) cfg.integrations
  );
in
{
  options.services.nod = {
    schema = lib.mkOption {
      type = lib.types.ints.between 1 2;
      default = 2;
      description = "Schema version of the fleet output.";
    };

    integrations = lib.mkOption {
      type = lib.types.attrsOf integration;
      default = { };
      description = "Integrations the reconciler manages, by name.";
    };

    fleet = lib.mkOption {
      type = lib.types.attrs;
      readOnly = true;
      description = ''
        The fleet declaration in the shape the daemon reads. The flake output is
        `nod = config.services.nod.fleet`; the Nix option names are mapped to the
        protocol names here, and nowhere else.
      '';
      default =
        let
          errors = dependencyErrors cfg.integrations;
        in
        if errors != [ ] then
          throw "nod fleet declaration error: ${lib.concatStringsSep "; " errors}"
        else
          {
            inherit (cfg) schema;
            integrations = lib.mapAttrs (_: entry: {
              command = providerCommand entry.provider;
              inherit (entry) settings apply env;
              desired = projectDesired entry.desired;
              env_files = map toString entry.environmentFiles;
              depends_on = entry.dependsOn;
              failure_policy = entry.failurePolicy;
              runs_on = entry.runsOn;
              interval_secs = entry.interval;
              timeout_secs = entry.timeout;
              inherit (entry) order;
              policy = {
                inherit (entry.policy) protect;
                max_deletions = entry.policy.maxDeletions;
              };
            }) cfg.integrations;
          };
    };
  };

  config =
    lib.optionalAttrs (options ? assertions) {
      assertions = map (message: {
        assertion = false;
        message = message;
      }) (dependencyErrors cfg.integrations);
    }
    // lib.optionalAttrs (options ? systemd) {
      systemd.services."nod-daemon" = lib.mkIf (config.nod.daemon.enable or false) {
        path = lib.mkAfter providerPackages;
        preStart = lib.mkAfter pathChecks;
      };
    };
}
