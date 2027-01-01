# nod intent loader v2 (CFG-4b, spec §20 C2/C3).
#
# Pure Nix using only builtins and the module-provided lib; no flake input on
# nod. Accepts schema v1 with the exact v1 rules and schema v2 (exclude-module,
# snapshot override freeze, selectors validated but never used for dispatch,
# package values resolved against the system's own pkgs). The template copy at
# templates/device-container/nod/loader.nix must stay byte-identical.
{ system, intentsDir ? ./intents, repoRoot ? ../. }:
args@{ lib, config, ... }:
let
  inherit (builtins)
    attrNames
    elem
    elemAt
    filter
    fromJSON
    getAttr
    hasAttr
    head
    isAttrs
    isBool
    isInt
    isList
    isString
    length
    lessThan
    match
    readDir
    readFile
    sort
    stringLength
    substring
    ;

  fileRe = "^([a-z0-9][a-z0-9-]{0,62})\\.json$";
  requiredKeysV1 = [
    "schema_version"
    "id"
    "surface"
    "scope"
    "path"
    "op"
    "value"
    "reason"
    "actor"
  ];
  allowedKeysV1 = requiredKeysV1 ++ [
    "order"
    "provenance"
  ];
  requiredKeysV2 = [
    "schema_version"
    "id"
    "surface"
    "scope"
    "op"
    "reason"
    "actor"
  ];
  allowedKeysV2 = requiredKeysV2 ++ [
    "path"
    "value"
    "order"
    "provenance"
    "module"
    "freeze"
  ];
  reservedPrefix = [
    "nod"
    "intents"
  ];
  systemNameRe = "^[^[:space:][:cntrl:]]+$";
  attrSegmentRe = "[A-Za-z_][A-Za-z0-9_'+-]*";
  tagRe = "^[^[:space:][:cntrl:]]+$";
  hex64Re = "^[0-9a-f]{64}$";

  check =
    file: cond: message: result:
    if cond then result else throw "nod intent loader: ${file}: ${message}";

  isNonEmptyString = value: isString value && value != "";

  hasReservedPrefix = path:
    length path >= length reservedPrefix
    && (let
      prefix = lib.take (length reservedPrefix) path;
    in
    prefix == reservedPrefix);

  isSortedUnique = values: values == sort lessThan values && values == lib.unique values;

  validSelector = selector:
    isAttrs selector
    && (let
      keys = attrNames selector;
      allowed = [ "all" "tag" "role" ];
      unknown = filter (key: !(elem key allowed)) keys;
      hasAll = hasAttr "all" selector && selector.all == true;
      allOk = !(hasAttr "all" selector) || (isBool selector.all && selector.all == true);
      tag = selector.tag or null;
      role = selector.role or null;
      tagOk = tag == null || (isString tag && match tagRe tag != null);
      roleOk =
        role == null
        || (isString role && role != "" && lib.trim role == role
          && stringLength role <= 128 && match "^[^[:cntrl:]]+$" role != null);
      hasTag = tag != null;
      hasRole = role != null;
    in
    unknown == [ ]
    && allOk
    && tagOk
    && roleOk
    && ((hasAll && !hasTag && !hasRole) || (!hasAll && (hasTag || hasRole))));

  isLegalModulePath = path:
    isString path
    && path != ""
    && stringLength path <= 255
    && substring 0 1 path != "/"
    && !(lib.hasSuffix "/" path)
    && (let
      segments = lib.splitString "/" path;
    in
    length segments > 0
    && lib.all
      (segment:
        segment != ""
        && segment != "."
        && segment != ".."
        && match "[A-Za-z0-9._+-]+" segment != null)
      segments);

  validAttr = attr:
    isList attr
    && length attr >= 1
    && length attr <= 16
    && lib.all
      (segment:
        isString segment
        && match attrSegmentRe segment != null
        && substring 0 2 segment != "__")
      attr;

  isPackageObject = value:
    isAttrs value && attrNames value == [ "attr" ] && validAttr value.attr;

  validFreeze = freezeValue:
    isAttrs freezeValue
    && (let
      keys = attrNames freezeValue;
      baseDigest = freezeValue.base_digest or null;
      removed = freezeValue.removed or null;
    in
    (keys == [ "base_digest" ] || keys == [ "base_digest" "removed" ])
    && isString baseDigest
    && match hex64Re baseDigest != null
    && (!(hasAttr "removed" freezeValue) || isList removed));

  validateV1 = entry: doc:
    let
      file = entry.file;
      keys = attrNames doc;
      missing = filter (key: !(hasAttr key doc)) requiredKeysV1;
      unknown = filter (key: !(elem key allowedKeysV1)) keys;
      scope = doc.scope;
      scopeKeys = if isAttrs scope then attrNames scope else [ ];
      systems = if isAttrs scope && hasAttr "systems" scope then scope.systems else null;
      path = doc.path;
      value = doc.value;
      valueKeys = if isAttrs value then attrNames value else [ ];
      provenance = doc.provenance or null;
      order = doc.order or null;
    in
    check file (isAttrs doc) "document must be a JSON object" (
      check file (missing == [ ]) "missing required fields: ${lib.concatStringsSep ", " missing}" (
        check file (unknown == [ ]) "unknown fields: ${lib.concatStringsSep ", " unknown}" (
          check file (isInt doc.schema_version && doc.schema_version == 1)
            "schema_version must be 1" (
            check file (isString doc.id && match "[a-z0-9][a-z0-9-]{0,62}" doc.id != null)
              "id must match ^[a-z0-9][a-z0-9-]{0,62}$" (
              check file (doc.id == entry.id) "id must equal the file stem '${entry.id}'" (
                check file (isString doc.surface && doc.surface == "nixos")
                  "surface must be \"nixos\"" (
                  check file (isAttrs scope && scopeKeys == [ "systems" ])
                    "scope must contain exactly the systems key" (
                    check file (isList systems && length systems > 0)
                      "scope.systems must be a non-empty list" (
                      check file
                        (lib.all (name:
                          isString name && name != "" && match systemNameRe name != null)
                          systems)
                        "scope.systems entries must be non-empty system names" (
                        check file (isSortedUnique systems)
                          "scope.systems must be sorted and unique" (
                          check file (isList path && length path > 0)
                            "path must be a non-empty list of segments" (
                            check file (lib.all (segment: isNonEmptyString segment && lib.trim segment != "") path)
                              "path segments must be non-empty strings" (
                              check file (!(hasReservedPrefix path))
                                "path resolves to reserved nod.intents.* option" (
                                check file (isString doc.op && elem doc.op [ "set" "add" "override" ])
                                  "op must be set, add or override" (
                                  check file (isAttrs value && valueKeys == [ "data" "kind" ] && value.kind == "literal")
                                    "value must be { kind = \"literal\", data = ... }" (
                                    check file (isString doc.reason && lib.trim doc.reason != "" && stringLength doc.reason <= 500)
                                      "reason must be 1..500 bytes" (
                                      check file (isString doc.actor && lib.trim doc.actor != "")
                                        "actor must be a non-empty string" (
                                        check file
                                          (order == null || (isInt order && order >= 0 && order <= 10000 && doc.op == "add"))
                                          "order is only allowed for add in 0..10000" (
                                          check file
                                            (provenance == null
                                              || (isAttrs provenance
                                                && attrNames provenance == [ "template" ]
                                                && isString provenance.template
                                                && lib.trim provenance.template != ""))
                                            "provenance must contain only a non-empty template" (
                                            doc
                                          )
                                        )
                                      )
                                    )
                                  )
                                )
                              )
                            )
                          )
                        )
                      )
                    )
                  )
                )
              )
            )
          )
        )
      )
    );

  validateV2 = entry: doc:
    let
      file = entry.file;
      keys = attrNames doc;
      missing = filter (key: !(hasAttr key doc)) requiredKeysV2;
      unknown = filter (key: !(elem key allowedKeysV2)) keys;
      scope = doc.scope;
      scopeKeys = if isAttrs scope then attrNames scope else [ ];
      systems = if isAttrs scope && hasAttr "systems" scope then scope.systems else null;
      hasSelector = isAttrs scope && hasAttr "selector" scope;
      selector = if hasSelector then scope.selector else null;
      op = doc.op or null;
      isExclude = op == "exclude-module";
      hasModule = hasAttr "module" doc;
      moduleRef = doc.module or null;
      path = doc.path or null;
      value = doc.value or null;
      valueKeys = if isAttrs value then attrNames value else [ ];
      provenance = doc.provenance or null;
      order = doc.order or null;
      freezeValue = doc.freeze or null;
      freezePresent = hasAttr "freeze" doc;
      moduleOk =
        isAttrs moduleRef
        && attrNames moduleRef == [ "kind" "path" ]
        && isString moduleRef.kind
        && elem moduleRef.kind [ "repo_path" "modules_path" ]
        && isLegalModulePath moduleRef.path
        && (moduleRef.kind != "repo_path" || !(lib.hasPrefix "nod/" moduleRef.path))
        && (moduleRef.kind != "repo_path"
          || builtins.pathExists (repoRoot + "/${moduleRef.path}"));
      excludeOk =
        hasModule
        && moduleOk
        && !(hasAttr "path" doc)
        && !(hasAttr "value" doc)
        && !(hasAttr "order" doc)
        && !freezePresent;
      pathOk =
        hasAttr "path" doc
        && hasAttr "value" doc
        && isList path
        && length path > 0
        && lib.all (segment: isNonEmptyString segment && lib.trim segment != "") path
        && !(hasReservedPrefix path);
      valueOk =
        hasAttr "value" doc
        && isAttrs value
        && valueKeys == [ "data" "kind" ]
        && (let kind = value.kind or null; in
          if kind == "literal" then true
          else if kind == "package" then
            if op == "add"
            then isList value.data && lib.all isPackageObject value.data
            else isPackageObject value.data
          else false);
      freezeOk = !freezePresent || (op == "override" && validFreeze freezeValue);
      opFieldsOk =
        if isExclude then excludeOk
        else !hasModule && pathOk && valueOk && freezeOk;
      selectorOk = !hasSelector || validSelector selector;
    in
    check file (isAttrs doc) "document must be a JSON object" (
      check file (missing == [ ]) "missing required fields: ${lib.concatStringsSep ", " missing}" (
        check file (unknown == [ ]) "unknown fields: ${lib.concatStringsSep ", " unknown}" (
          check file (isInt doc.schema_version && doc.schema_version == 2)
            "schema_version must be 1 or 2" (
            check file (isString doc.id && match "[a-z0-9][a-z0-9-]{0,62}" doc.id != null)
              "id must match ^[a-z0-9][a-z0-9-]{0,62}$" (
              check file (doc.id == entry.id) "id must equal the file stem '${entry.id}'" (
                check file (isString doc.surface && doc.surface == "nixos")
                  "surface must be \"nixos\"" (
                  check file
                    (isAttrs scope
                      && (scopeKeys == [ "systems" ] || scopeKeys == [ "selector" "systems" ]))
                    "scope must contain systems and optionally selector" (
                    check file (isList systems && length systems > 0)
                      "scope.systems must be a non-empty list" (
                      check file
                        (lib.all (name:
                          isString name && name != "" && match systemNameRe name != null)
                          systems)
                        "scope.systems entries must be non-empty system names" (
                        check file (isSortedUnique systems)
                          "scope.systems must be sorted and unique" (
                          check file selectorOk
                            "scope.selector must be {all:true}, {tag}, {role} or {tag,role}" (
                            check file (isString op && elem op [ "set" "add" "override" "exclude-module" ])
                              "op must be set, add, override or exclude-module" (
                              check file (isString doc.reason && lib.trim doc.reason != "" && stringLength doc.reason <= 500)
                                "reason must be 1..500 bytes" (
                                check file (isString doc.actor && lib.trim doc.actor != "")
                                  "actor must be a non-empty string" (
                                  check file
                                    (order == null || (isInt order && order >= 0 && order <= 10000 && doc.op == "add"))
                                    "order is only allowed for add in 0..10000" (
                                    check file
                                      (provenance == null
                                        || (isAttrs provenance
                                          && attrNames provenance == [ "template" ]
                                          && isString provenance.template
                                          && lib.trim provenance.template != ""))
                                      "provenance must contain only a non-empty template" (
                                      check file opFieldsOk
                                        (if isExclude
                                          then "exclude-module requires a valid module and forbids path, value, order and freeze"
                                          else "set/add/override require a valid path, value (literal or package) and freeze only on override") (
                                        doc
                                      )
                                    )
                                  )
                                )
                              )
                            )
                          )
                        )
                      )
                    )
                  )
                )
              )
            )
          )
        )
      )
    );

  validate = entry: doc:
    check entry.file (isAttrs doc) "document must be a JSON object" (
      let version = doc.schema_version or null; in
      if version == 1 then validateV1 entry doc
      else if version == 2 then validateV2 entry doc
      else throw "nod intent loader: ${entry.file}: schema_version must be 1 or 2"
    );

  entries = readDir intentsDir;
  checkedEntries = lib.concatMap (name:
    let type = entries.${name}; in
    if substring 0 1 name == "." then [ ]
    else if type != "regular" then
      throw "nod intent loader: unsupported entry '${name}' in ${toString intentsDir} (only intent files are allowed)"
    else if match fileRe name == null then
      throw "nod intent loader: invalid intent file name '${name}' in ${toString intentsDir}"
    else [
      {
        file = name;
        id = head (match fileRe name);
        path = intentsDir + "/${name}";
      }
    ]) (attrNames entries);

  parsed = map (entry:
    let
      doc = builtins.addErrorContext "nod intent loader: ${entry.file}"
        (fromJSON (readFile entry.path));
    in {
      inherit entry doc;
      validated = validate entry doc;
      inherit (entry) id file;
    }) checkedEntries;

  applicable = filter (intent: elem system intent.validated.scope.systems) parsed;
  definitionApplicable = filter (intent: intent.validated.op != "exclude-module") applicable;
  exclusionApplicable = filter (intent: intent.validated.op == "exclude-module") applicable;
  byId = left: right: left.id < right.id;
  ordered = sort byId definitionApplicable;
  orderedExclusions = sort byId exclusionApplicable;
  definitionIds = map (intent: intent.id) ordered;
  exclusionIds = map (intent: intent.id) orderedExclusions;

  resolvePackageObject = intent: pkgs: packageObject:
    let
      attr = packageObject.attr;
      attrName = lib.concatStringsSep "." attr;
      walk = set: segments:
        if segments == [ ] then set
        else
          let
            segment = head segments;
            rest = builtins.tail segments;
          in
          if builtins.isAttrs set && hasAttr segment set
          then walk (getAttr segment set) rest
          else throw "nod intent loader: ${intent.file}: package attribute `${attrName}` is missing `${segment}`";
      resolved = walk pkgs attr;
    in
    check intent.file (lib.isDerivation resolved)
      "package attribute `${attrName}` is not a derivation" resolved;

  resolvePackageValue = intent: pkgs:
    let
      doc = intent.validated;
      data = doc.value.data;
    in
    if doc.op == "add"
    then map (entry: resolvePackageObject intent pkgs entry) data
    else resolvePackageObject intent pkgs data;

  definitionFor = intent: data:
    let
      doc = intent.validated;
      definition =
        if doc.op == "set" then data
        else if doc.op == "override" then lib.mkForce data
        else if isList data then lib.mkOrder (doc.order or 1500) data
        else data;
    in
    lib.setAttrByPath doc.path definition;

  isPackageIntent = intent:
    let value = intent.validated.value or null; in
    isAttrs value && (value.kind or null) == "package";

  moduleFor = intent:
    if isPackageIntent intent then
      { lib, pkgs, config, ... }: {
        _file = "nod/intents/${intent.file}";
        config =
          lib.mkIf config.nod.intents.enable
            (definitionFor intent (resolvePackageValue intent pkgs));
      }
    else
      { lib, config, ... }: {
        _file = "nod/intents/${intent.file}";
        config =
          lib.mkIf config.nod.intents.enable
            (definitionFor intent intent.validated.value.data);
      };

  # One module per applicable definition intent preserves per-file `_file`
  # ownership. Modules are imported in reverse id order because the module
  # system merges same-priority list definitions in reverse module order; this
  # makes equal order/add ties deterministic (sorted by id, A8).
  modules = map moduleFor (lib.reverseList ordered);

  exclusionKey = doc:
    if doc.module.kind == "repo_path"
    then repoRoot + "/${doc.module.path}"
    else doc.module.path;

  exclusionModules = map (intent: {
    _file = "nod/intents/${intent.file}";
    disabledModules = [ (exclusionKey intent.validated) ];
  }) orderedExclusions;

  baseView = args.nodIntentsBaseView or false;

  cfg = config.nod.intents;
  enabled = cfg.enable;
  appliedIds = lib.sort lessThan (
    (if enabled then definitionIds else [ ])
    ++ (if baseView then [ ] else exclusionIds)
  );
in
{
  options.nod.intents = {
    enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether this loader applies nod intent data (base view disables it).";
    };
    applied = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      readOnly = true;
      default = appliedIds;
      description = "Sorted intent ids applied to this system by loader v2.";
    };
    loaderVersion = lib.mkOption {
      type = lib.types.str;
      readOnly = true;
      default = "2";
      description = "Vendored nod intent loader schema/behaviour version.";
    };
    system = lib.mkOption {
      type = lib.types.str;
      readOnly = true;
      default = system;
      description = "Static system name this loader instance is anchored for.";
    };
  };
  imports = modules ++ (if baseView then [ ] else exclusionModules);
}
