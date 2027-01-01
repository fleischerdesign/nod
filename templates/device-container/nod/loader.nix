# nod intent loader v1 (CFG-3, spec §18 A6).
#
# Pure Nix using only builtins and the module-provided lib; no flake input on
# nod. Reads schema-versioned intent JSON under ./intents (or the optional
# `intentsDir` test argument), validates it fail-closed, and emits ordinary
# module definitions at the fixed 100/50 priority ladder. The template copy at
# templates/device-container/nod/loader.nix must stay byte-identical.
{ system, intentsDir ? ./intents }:
{ lib, config, ... }:
let
  inherit (builtins)
    attrNames
    elem
    elemAt
    filter
    fromJSON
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
  requiredKeys = [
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
  allowedKeys = requiredKeys ++ [
    "order"
    "provenance"
  ];
  reservedPrefix = [
    "nod"
    "intents"
  ];
  systemNameRe = "^[^[:space:][:cntrl:]]+$";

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

  validate = entry: doc:
    let
      file = entry.file;
      keys = attrNames doc;
      missing = filter (key: !(hasAttr key doc)) requiredKeys;
      unknown = filter (key: !(elem key allowedKeys)) keys;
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
  ordered = sort (left: right: left.id < right.id) applicable;
  appliedIds = map (intent: intent.id) ordered;

  definitionFor = intent:
    let
      doc = intent.validated;
      data = doc.value.data;
      definition =
        if doc.op == "set" then data
        else if doc.op == "override" then lib.mkForce data
        else if isList data then lib.mkOrder (doc.order or 1500) data
        else data;
    in
    lib.setAttrByPath doc.path definition;

  # One module per applicable intent preserves per-file `_file` ownership.
  # Modules are imported in reverse id order because the module system merges
  # same-priority list definitions in reverse module order; this makes equal
  # order/add ties deterministic (sorted by id, A8).
  modules = map (intent: { lib, config, ... }: {
    _file = "nod/intents/${intent.file}";
    config = lib.mkIf config.nod.intents.enable (definitionFor intent);
  }) (lib.reverseList ordered);

  cfg = config.nod.intents;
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
      default = if cfg.enable then appliedIds else [ ];
      description = "Sorted intent ids applied to this system by loader v1.";
    };
    loaderVersion = lib.mkOption {
      type = lib.types.str;
      readOnly = true;
      default = "1";
      description = "Vendored nod intent loader schema/behaviour version.";
    };
    system = lib.mkOption {
      type = lib.types.str;
      readOnly = true;
      default = system;
      description = "Static system name this loader instance is anchored for.";
    };
  };
  imports = modules;
}
