//! Nix CLI implementation of the typed configuration-layer evaluation port.
//!
//! All Nix expressions, flags, process invocation, output parsing, bounds and
//! redaction live in this infrastructure module (spec §17.2/§17.3).

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::Semaphore;

use nod_domain::config_intent::{
    AdmissibilityObservation, Collection, IntentDocument, IntentOp, IntentSet, IntentValue,
    ModuleKind, ModuleRef,
};
use nod_domain::config_layer::{
    declaration_origin, reason, Definition, DefinitionIndexEntry, DefinitionIndexObservation,
    DefinitionOwner, EvalEnvironment, EvalLimits, EvalRequest, IndexFailure, LoaderInfoObservation,
    MarkerObservation, ModuleGraphEntry, ModuleGraphObservation, Observation, ObservationSummary,
    OptionDescriptor, OptionPath, OptionValueBounds, OptionValueEntry, OptionValuesObservation,
    OriginStatus, PackageValueObservation, RawDetail, RedactionRules, RepoOptionIndexEntry,
    RepoOptionIndexObservation, SnapshotFile, SurfaceCapabilities, SurfaceQuery,
    SystemClosureObservation, SystemRef, ValuePath, ValueRepr, CONFIG_LAYER_QUERY_PROTOCOL_VERSION,
    CONFIG_LAYER_SCHEMA_VERSION, MAX_DEFINITION_INDEX_OPTIONS, MAX_DEFINITION_INDEX_OUTPUT_BYTES,
    MAX_OPTION_VALUES_EVALUATIONS, MAX_OPTION_VALUES_PATHS,
};
use nod_domain::errors::NodError;

/// Nix command evaluator implementing the typed query protocol version 1.
pub struct NixCliEvaluation {
    binary: String,
    limits: EvalLimits,
    redaction: Option<RedactionRules>,
    intents_dir: String,
    semaphore: Arc<Semaphore>,
}

impl NixCliEvaluation {
    /// Builds an evaluator with the given limits, redaction rules and
    /// configured intents-directory prefix.
    ///
    /// `redaction: None` models an unavailable redactor; every value/raw
    /// result then fails closed rather than emitting bytes.
    pub fn new(
        limits: EvalLimits,
        redaction: Option<RedactionRules>,
        intents_dir: impl Into<String>,
    ) -> Self {
        let semaphore = Arc::new(Semaphore::new(limits.concurrency.max(1) as usize));
        Self {
            binary: "nix".to_string(),
            limits,
            redaction,
            intents_dir: intents_dir.into(),
            semaphore,
        }
    }

    /// Overrides the executable name/path (tests use a fake script).
    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    /// The configured limits.
    pub fn limits(&self) -> &EvalLimits {
        &self.limits
    }

    /// The evaluator binary name.
    pub fn binary(&self) -> &str {
        &self.binary
    }

    fn query_timeout(&self) -> Duration {
        Duration::from_secs(self.limits.query_timeout_secs.max(1))
    }

    fn closure_timeout(&self) -> Duration {
        Duration::from_secs(self.limits.closure_timeout_secs.max(1))
    }

    fn raw_cap(&self) -> usize {
        self.limits.raw_max_bytes.max(1) as usize
    }

    async fn run_nix(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<std::process::Output, NodError> {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().map_err(|error| {
            NodError::config_layer(
                "config.evaluator_incompatible",
                format!("cannot launch evaluator `{}`: {error}", self.binary),
            )
        })?;
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(error)) => Err(NodError::config_layer(
                "config.evaluation_failed",
                format!("evaluator process failed: {error}"),
            )),
            Err(_) => Err(NodError::config_layer(
                "config.evaluation_timeout",
                format!(
                    "evaluation exceeded the {} second timeout",
                    timeout.as_secs()
                ),
            )),
        }
    }

    fn redact_detail(&self, raw: &str, cap: usize) -> String {
        let Some(rules) = &self.redaction else {
            return "redacted detail omitted (redactor unavailable)".to_string();
        };
        let (text, _) = rules.redact_text(raw.trim());
        truncate_tail(&text, cap)
    }

    fn raw_detail(&self, raw: &str) -> Option<RawDetail> {
        let Some(rules) = &self.redaction else {
            return Some(RawDetail::omitted(reason::REDACTION_UNAVAILABLE));
        };
        let (text, changed) = rules.redact_text(raw.trim_end());
        let (text, truncated) = truncate_tail_flag(&text, self.raw_cap());
        Some(RawDetail {
            text,
            redacted: changed,
            truncated,
            omitted_reason: None,
        })
    }

    async fn lock_preflight(&self, source_path: &Path) -> Result<(), NodError> {
        let lock_path = source_path.join("flake.lock");
        match std::fs::read(&lock_path) {
            Ok(bytes) => {
                let parsed = serde_json::from_slice::<Value>(&bytes).map_err(|_| {
                    NodError::config_layer(
                        "config.lock_unusable",
                        "read-only lock preflight failed: flake.lock is not valid JSON",
                    )
                })?;
                let object = parsed.as_object().ok_or_else(|| {
                    NodError::config_layer(
                        "config.lock_unusable",
                        "read-only lock preflight failed: flake.lock is not an object",
                    )
                })?;
                if object.get("nodes").is_some_and(|nodes| !nodes.is_object()) {
                    return Err(NodError::config_layer(
                        "config.lock_unusable",
                        "read-only lock preflight failed: flake.lock nodes is not an object",
                    ));
                }
                if object.get("root").is_some_and(|root| !root.is_string()) {
                    return Err(NodError::config_layer(
                        "config.lock_unusable",
                        "read-only lock preflight failed: flake.lock root is not a string",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(NodError::config_layer(
                    "config.lock_unusable",
                    format!("read-only lock preflight failed: cannot read flake.lock: {error}"),
                ))
            }
        }
        // Read-only metadata preflight catches missing/stale locks without
        // writing them (`--no-update-lock-file` and `--no-write-lock-file`).
        let args = vec![
            "flake".to_string(),
            "metadata".to_string(),
            "--json".to_string(),
            "--no-update-lock-file".to_string(),
            "--no-write-lock-file".to_string(),
            "--option".to_string(),
            "allow-import-from-derivation".to_string(),
            "false".to_string(),
            source_path.display().to_string(),
        ];
        let output = self.run_nix(&args, self.query_timeout()).await?;
        if !output.status.success() {
            let detail = self.redact_detail(&String::from_utf8_lossy(&output.stderr), 1024);
            return Err(NodError::config_layer(
                "config.lock_unusable",
                format!("read-only lock preflight failed: {detail}"),
            ));
        }
        Ok(())
    }

    async fn version_probe(&self) -> Result<(String, String), NodError> {
        let args = vec!["--version".to_string()];
        let output = self.run_nix(&args, Duration::from_secs(10)).await?;
        if !output.status.success() {
            return Err(NodError::config_layer(
                "config.evaluator_incompatible",
                "evaluator version probe failed",
            ));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(parse_nix_version(&text))
    }

    fn flake_installable(source_path: &Path, system: &SystemRef) -> Result<String, NodError> {
        if !system.name.is_empty() && system.name.chars().any(|c| c == '\n' || c == '\r') {
            return Err(NodError::config_layer(
                "config.invalid_result",
                "system name contains control characters",
            ));
        }
        Ok(format!(
            "{}#nixosConfigurations.{}",
            source_path.display(),
            quote_nix_string(&system.name)
        ))
    }

    fn eval_args(installable: &str, apply: &str) -> Vec<String> {
        vec![
            "eval".to_string(),
            "--json".to_string(),
            "--no-update-lock-file".to_string(),
            "--no-write-lock-file".to_string(),
            "--option".to_string(),
            "allow-import-from-derivation".to_string(),
            "false".to_string(),
            installable.to_string(),
            "--apply".to_string(),
            apply.to_string(),
        ]
    }

    async fn eval_json(
        &self,
        source_path: &Path,
        system: &SystemRef,
        apply: &str,
    ) -> Result<(Value, String), NodError> {
        self.eval_json_with_timeout(source_path, system, apply, self.query_timeout())
            .await
    }

    async fn eval_json_with_timeout(
        &self,
        source_path: &Path,
        system: &SystemRef,
        apply: &str,
        timeout: Duration,
    ) -> Result<(Value, String), NodError> {
        let installable = Self::flake_installable(source_path, system)?;
        let args = Self::eval_args(&installable, apply);
        let output = self.run_nix(&args, timeout).await?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.status.success() {
            let detail = self.redact_detail(&String::from_utf8_lossy(&output.stderr), 1024);
            return Err(NodError::config_layer(
                "config.evaluation_failed",
                format!("evaluation failed: {detail}"),
            ));
        }
        let value = serde_json::from_str::<Value>(&stdout).map_err(|_| {
            NodError::config_layer(
                "config.invalid_result",
                "evaluator returned malformed JSON for a typed query",
            )
        })?;
        Ok((value, stdout))
    }

    /// Discovers `nixosConfigurations` systems and records unsupported output
    /// surfaces without evaluating their values.
    pub async fn discover_systems(
        &self,
        source_path: &Path,
    ) -> Result<(Vec<SystemRef>, Vec<String>), NodError> {
        let args = vec![
            "flake".to_string(),
            "show".to_string(),
            "--json".to_string(),
            "--no-update-lock-file".to_string(),
            "--no-write-lock-file".to_string(),
            "--option".to_string(),
            "allow-import-from-derivation".to_string(),
            "false".to_string(),
            source_path.display().to_string(),
        ];
        let output = self.run_nix(&args, self.query_timeout()).await?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.status.success() {
            let detail = self.redact_detail(&String::from_utf8_lossy(&output.stderr), 1024);
            return Err(NodError::config_layer(
                "config.evaluation_failed",
                format!("flake discovery failed: {detail}"),
            ));
        }
        let value = serde_json::from_str::<Value>(&stdout).map_err(|_| {
            NodError::config_layer(
                "config.invalid_result",
                "evaluator returned malformed JSON for flake discovery",
            )
        })?;
        parse_flake_show(value)
    }
}

/// Parses `nix flake show --json` into discovered NixOS systems and
/// unsupported output surface labels.
pub fn parse_flake_show(value: Value) -> Result<(Vec<SystemRef>, Vec<String>), NodError> {
    let root = value.as_object().ok_or_else(|| {
        NodError::config_layer(
            "config.invalid_result",
            "flake discovery output is not an object",
        )
    })?;
    let mut systems = Vec::new();
    if let Some(configs) = root.get("nixosConfigurations") {
        let entries = configs.as_object().ok_or_else(|| {
            NodError::config_layer(
                "config.invalid_result",
                "flake discovery nixosConfigurations is not an object",
            )
        })?;
        for name in entries.keys() {
            systems.push(SystemRef {
                surface_id: "nixos".to_string(),
                name: name.clone(),
                closure_attr: format!("nixosConfigurations.{name}.config.system.build.toplevel"),
            });
        }
    }
    systems.sort_by(|left, right| left.name.cmp(&right.name));
    let surface_families = [
        "homeConfigurations",
        "darwinConfigurations",
        "devShells",
        "packages",
        "apps",
        "checks",
        "formats",
        "templates",
        "images",
        "containers",
        "overlays",
        "nixosModules",
        "homeModules",
        "darwinModules",
        "legacyPackages",
    ];
    let unsupported = surface_families
        .iter()
        .filter(|key| root.contains_key(**key))
        .map(|key| key.to_string())
        .collect::<Vec<_>>();
    Ok((systems, unsupported))
}

fn with_base_view(lambda: String, base_view: bool) -> String {
    if base_view {
        format!(
            r#"cfg: let
  hasLoaderOption =
    cfg ? options && builtins.isAttrs cfg.options
    && cfg.options ? nod && builtins.isAttrs cfg.options.nod
    && cfg.options.nod ? intents && builtins.isAttrs cfg.options.nod.intents
    && cfg.options.nod.intents ? enable;
  base = if hasLoaderOption && cfg ? extendModules
    then cfg.extendModules {{
      specialArgs = {{ nodIntentsBaseView = true; }};
      modules = [ ({{ lib, ... }}: {{ nod.intents.enable = lib.mkForce false; }}) ];
    }}
    else cfg;
in ({lambda}) base"#
        )
    } else {
        lambda
    }
}

fn loader_info_lambda() -> String {
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  appliedOpt = lookup (cfg.options or {{}}) [ "nod" "intents" "applied" ];
  present = appliedOpt.found && isOption appliedOpt.value;
  enabledR = lookup (cfg.config or {{}}) [ "nod" "intents" "enable" ];
  appliedR = lookup (cfg.config or {{}}) [ "nod" "intents" "applied" ];
  versionR = lookup (cfg.config or {{}}) [ "nod" "intents" "loaderVersion" ];
  systemR = lookup (cfg.config or {{}}) [ "nod" "intents" "system" ];
  enabled = if enabledR.found && builtins.isBool enabledR.value then enabledR.value else null;
  appliedValid = appliedR.found && builtins.isList appliedR.value && builtins.all builtins.isString appliedR.value;
  applied = if appliedValid then appliedR.value else [ ];
  version = if versionR.found && builtins.isString versionR.value then versionR.value else null;
  system = if systemR.found && builtins.isString systemR.value then systemR.value else null;
in {{
  present = present;
  valid = present && enabled != null && version != null && system != null && appliedValid;
  enabled = enabled;
  applied = applied;
  version = version;
  system = system;
}}"#
    )
}

fn admissibility_lambda(path: &OptionPath, op: IntentOp, value: &IntentValue) -> String {
    let path_segments = nix_path_list(path.segments());
    let op_literal = quote_nix_string(op.as_str());
    let value_json = quote_nix_string(
        &serde_json::to_string(value.data()).unwrap_or_else(|_| "null".to_string()),
    );
    let kind = match value {
        IntentValue::Literal(_) => "literal",
        IntentValue::Package(_) => "package",
    };
    let package_data_expr = if kind == "package" {
        format!("builtins.fromJSON {value_json}")
    } else {
        "null".to_string()
    };
    let literal_data_expr = if kind == "literal" {
        format!("builtins.fromJSON {value_json}")
    } else {
        "null".to_string()
    };
    let is_package = if kind == "package" { "true" } else { "false" };
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  path = {path_segments};
  op = {op_literal};
  isPackageValue = {is_package};
  literalData = {literal_data_expr};
  packageData = {package_data_expr};
  optionsSet = cfg.options or {{}};
  typeNameOf = t: if builtins.isAttrs t && t ? name && builtins.isString t.name then t.name else "unknown";
  valuePathsAllowedOption = v: valuePathsAllowedFor (typeNameOf (v.type or null));
  resolveOption = opts: p:
    if !builtins.isAttrs opts || p == [ ] then {{ found = false; kind = "none"; type = null; option = null; }}
    else
      let head = builtins.head p; tail = builtins.tail p; in
      if !(builtins.hasAttr head opts) then {{ found = false; kind = "none"; type = null; option = null; }}
      else let v = builtins.getAttr head opts; in
        if isOption v then
          if tail == [ ] then {{ found = true; kind = "option"; type = v.type or null; option = v; }}
          else if valuePathsAllowedOption v || (builtins.isAttrs (v.type or null) && (v.type or null) ? getSubOptions) then
            let r = resolveType (v.type or null) tail; in
              if r.found && r.type != null then r
              else {{ found = true; kind = "value"; type = null; option = v; }}
          else {{ found = false; kind = "none"; type = null; option = null; }}
        else if builtins.isAttrs v then resolveOption v tail
        else {{ found = false; kind = "none"; type = null; option = null; }};
  resolveType = t: p:
    if p == [ ] then {{ found = true; kind = "type"; type = t; option = null; }}
    else if t != null && builtins.isAttrs t && t ? nestedTypes && builtins.isAttrs t.nestedTypes && t.nestedTypes ? elemType then
      resolveType t.nestedTypes.elemType (builtins.tail p)
    else if t != null && builtins.isAttrs t && t ? getSubOptions then
      resolveOption (t.getSubOptions [ ]) p
    else {{ found = false; kind = "none"; type = null; option = null; }};
  resolved = resolveOption optionsSet path;
  collectionOf = t:
    if t == null then "record"
    else let n = typeNameOf t; in
      if builtins.match ".*listOf.*" n != null then "list"
      else if builtins.match ".*(attrsOf|freeform).*" n != null then "attrs"
      else if builtins.match ".*submodule.*" n != null then "record"
      else "none";
  collection =
    if !resolved.found then "none"
    else if resolved.kind == "value" then "none"
    else collectionOf resolved.type;
  packageResolved = if !isPackageValue || !resolved.found then {{ error = null; missing = null; value = null; ok = false; }}
    else let
      pkgsR = lookup (cfg._module or {{}}) [ "args" "pkgs" ];
      pkgsFound = pkgsR.found && builtins.isAttrs pkgsR.value;
      walk = set: segs:
        if segs == [ ] then {{ found = true; value = set; missing = null; }}
        else let seg = builtins.head segs; tail = builtins.tail segs; in
          if builtins.isAttrs set && builtins.hasAttr seg set
          then walk (builtins.getAttr seg set) tail
          else {{ found = false; value = null; missing = seg; }};
      resolveOne = entry:
        let attr = entry.attr; r = walk pkgsR.value attr; in
        if !r.found then {{ ok = false; error = "not_found"; missing = r.missing; value = null; }}
        else let
          drv = builtins.tryEval (
            if builtins.isAttrs r.value && (r.value ? type) && r.value.type == "derivation"
            then r.value.drvPath else null
          );
        in
          if drv.success && drv.value != null && builtins.isString drv.value
          then {{ ok = true; value = r.value; error = null; missing = null; }}
          else {{ ok = false; error = "unavailable"; missing = null; value = null; }};
      entries = if builtins.isList packageData then packageData else [ packageData ];
      resolvedEntries = if !pkgsFound then [ {{ ok = false; error = "unavailable"; missing = null; value = null; }} ] else map resolveOne entries;
      failed = builtins.filter (entry: !entry.ok) resolvedEntries;
      values = map (entry: entry.value) resolvedEntries;
      firstFailure = if failed == [] then null else builtins.head failed;
    in {{
      error = if firstFailure == null then null else firstFailure.error;
      missing = if firstFailure == null then null else firstFailure.missing;
      ok = firstFailure == null;
      value = if firstFailure != null then null
        else if builtins.isList packageData then values
        else builtins.head values;
    }};
  typeCheckData = if isPackageValue then packageResolved.value else literalData;
  typeCheck =
    if !resolved.found then false
    else if isPackageValue && !packageResolved.ok then false
    else if resolved.type == null then true
    else if builtins.isAttrs resolved.type && resolved.type ? check then
      let r = builtins.tryEval (resolved.type.check typeCheckData); in r.success && r.value == true
    else true;
  highest =
    if resolved.option != null && resolved.option ? highestPrio && builtins.isInt resolved.option.highestPrio
    then resolved.option.highestPrio
    else null;
  defs =
    if resolved.option != null && resolved.option ? definitionsWithLocations
    then resolved.option.definitionsWithLocations
    else [ ];
  rawFiles = builtins.concatMap (d: if builtins.isAttrs d && d ? file && builtins.isString d.file then [ d.file ] else [ ]) defs;
  files = builtins.attrNames (builtins.listToAttrs (map (file: {{ name = file; value = true; }}) rawFiles));
in {{
  declared = resolved.found;
  collection = collection;
  typeAccepts = if !resolved.found then false else typeCheck;
  highestPrio = highest;
  files = files;
  declarations = if resolved.option != null then declarationFiles resolved.option else [ ];
  packageError = packageResolved.error;
  packageMissing = packageResolved.missing;
}}"#
    )
}

fn closure_lambda(include_assertions: bool) -> String {
    let include = if include_assertions { "true" } else { "false" };
    format!(
        r#"cfg: let
  cfgConfig = cfg.config or {{}};
  sys = cfgConfig.system or {{}};
  build = sys.build or {{}};
  present = builtins.isAttrs build && build ? toplevel;
  drvEval = if present then builtins.tryEval (build.toplevel.drvPath) else {{ success = false; value = null; }};
  assertionsList = if cfgConfig ? assertions && builtins.isList cfgConfig.assertions then cfgConfig.assertions else [ ];
  assertionEval = builtins.tryEval (builtins.deepSeq assertionsList (builtins.concatMap (a:
    if builtins.isAttrs a && a ? assertion && a.assertion == false
    then [ (if a ? message && builtins.isString a.message then a.message else "assertion failed") ]
    else [ ]) assertionsList));
  failed = if assertionEval.success then assertionEval.value else [ ];
  warningsList = if cfgConfig ? warnings && builtins.isList cfgConfig.warnings then cfgConfig.warnings else [ ];
  warningsEval = builtins.tryEval (builtins.deepSeq warningsList (map (w: if builtins.isString w then w else builtins.toJSON w) warningsList));
  warnings = if warningsEval.success then warningsEval.value else [ ];
  includeAssertions = {include};
in {{
  present = present;
  drvPath = if drvEval.success then drvEval.value else null;
  failedAssertions = if includeAssertions then failed else [ ];
  warnings = if includeAssertions then warnings else [ ];
  evaluationFailed = present && !drvEval.success;
}}"#
    )
}

const SER_HELPER: &str = r#"
  snapshotSerString = maxString: s:
    if builtins.stringLength s > maxString then
      let h = builtins.tryEval (builtins.hashString "sha256" s); in
      { value = { "$nod" = "truncated_string"; sha256 = (if h.success then h.value else "unavailable"); bytes = builtins.stringLength s; }; truncated = true; }
    else { value = s; truncated = false; };
  ser = depth: v:
    let t = builtins.typeOf v; in
    if t == "string" then snapshotSerString maxString v
    else if t == "int" || t == "float" || t == "bool" || t == "null" then
      { value = v; truncated = false; }
    else if t == "path" then snapshotSerString maxString (toString v)
    else if t == "lambda" then
      { value = { "$nod" = "function"; }; truncated = false; }
    else if builtins.isAttrs v && (v ? type) && (let d = builtins.tryEval (v.type == "derivation"); in d.success && d.value) then
      { value = { "$nod" = "derivation"; name = if v ? name && builtins.isString v.name then v.name else "unknown"; }; truncated = false; }
    else if depth >= maxDepth then
      { value = { "$nod" = "depth_truncated"; }; truncated = true; }
    else if builtins.isList v then
      let n = builtins.length v; in
      if n > maxItems then
        let keep = maxItems - 1;
            results = builtins.genList (i: let r = ser (depth + 1) (builtins.elemAt v i); in { inherit (r) value; truncated = r.truncated; }) keep;
        in { value = map (r: r.value) results ++ [ { "$nod" = "items_truncated"; omitted = n - keep; } ]; truncated = true; }
      else
        let results = map (item: let r = ser (depth + 1) item; in { inherit (r) value; truncated = r.truncated; }) v; in
        { value = map (r: r.value) results; truncated = builtins.any (r: r.truncated) results; }
    else if builtins.isAttrs v then
      let names = builtins.attrNames v; n = builtins.length names; in
      if n > maxItems then
        let keep = maxItems - 1;
            kept = builtins.genList (i: builtins.elemAt names i) keep;
            results = map (name: let r = ser (depth + 1) (builtins.getAttr name v); in { inherit name; value = r.value; truncated = r.truncated; }) kept;
        in { value = builtins.listToAttrs (map (r: { inherit (r) name value; }) results) // { "$nod_truncated" = { omitted = n - keep; }; }; truncated = true; }
      else
        let results = map (name: let r = ser (depth + 1) (builtins.getAttr name v); in { inherit name; value = r.value; truncated = r.truncated; }) names; in
        { value = builtins.listToAttrs (map (r: { inherit (r) name value; }) results); truncated = builtins.any (r: r.truncated) results; }
    else
      { value = { "$nod" = "unserializable"; type = t; }; truncated = false; };
"#;

const INDEX_LOOKUP_HELPER: &str = r#"
  isOption = v: builtins.isAttrs v && ((v ? _type && v._type == "option") || (v ? type && (v ? declarations || v ? definitions)));
  declarationFilesRaw = v:
    if !(builtins.isAttrs v) || !(v ? declarations) || !(builtins.isList v.declarations) then [ ]
    else builtins.concatMap (d:
      if builtins.isAttrs d && d ? file && builtins.isString d.file then [ (builtins.unsafeDiscardStringContext d.file) ]
      else if builtins.isString d then [ (builtins.unsafeDiscardStringContext d) ]
      else [ ]) v.declarations;
  declarationFiles = v:
    builtins.attrNames (builtins.listToAttrs (map (file: { name = file; value = true; }) (declarationFilesRaw v)));
  isInternalOption = v: builtins.isAttrs v && ((v ? internal && v.internal == true) || (v ? visible && v.visible == false));
"#;

/// Generates the metadata-only definition index Nix lambda (CFG-4d F20).
/// It never touches option values, apply functions or defaults.
pub(crate) fn definition_index_lambda(only_namespace: Option<&str>) -> String {
    let only_expr = match only_namespace {
        Some(namespace) => quote_nix_string(namespace),
        None => "null".to_string(),
    };
    let template = r#"cfg: let
{INDEX_LOOKUP_HELPER}
  optRoot = cfg.options or {};
  maxOptions = 25000;
  entryFor = path: opt:
    let
      attempt = builtins.tryEval (
        let
          p = if opt ? highestPrio && builtins.isInt opt.highestPrio then opt.highestPrio else 9999;
          defs = if opt ? definitionsWithLocations && builtins.isList opt.definitionsWithLocations then opt.definitionsWithLocations else [ ];
          rawFiles = builtins.concatMap (d: if builtins.isAttrs d && d ? file && builtins.isString d.file then [ (builtins.unsafeDiscardStringContext d.file) ] else [ ]) defs;
          uniqueFiles = builtins.attrNames (builtins.listToAttrs (map (f: { name = f; value = true; }) rawFiles));
          filesTotal = builtins.length uniqueFiles;
          fileCap = if filesTotal > 64 then 64 else filesTotal;
          files = builtins.genList (i: builtins.elemAt uniqueFiles i) fileCap;
          count = builtins.length defs;
          declarations = declarationFiles opt;
          result = { path = path; failed = false; highestPrio = p; count = count; files = files; filesTotal = filesTotal; declarations = declarations; };
        in builtins.deepSeq [ p count filesTotal files declarations ] result
      );
    in if builtins.getAttr "success" attempt then builtins.getAttr "value" attempt else { path = path; failed = true; };
  handleOption = path: opt:
    let p = if opt ? highestPrio && builtins.isInt opt.highestPrio then opt.highestPrio else null; in
    if isInternalOption opt then { skip = 1; items = [ ]; }
    else if p == null || !(p < 1500) then { skip = 0; items = [ ]; }
    else { skip = 0; items = [ (entryFor path opt) ]; };
  walk = set: prefix:
    if !builtins.isAttrs set then { skip = 0; items = [ ]; }
    else let
      parts = map (name:
        if builtins.substring 0 1 name == "_" then { skip = 1; items = [ ]; }
        else let v = builtins.getAttr name set; in
          if isOption v then handleOption (prefix ++ [ name ]) v
          else if builtins.isAttrs v then walk v (prefix ++ [ name ])
          else { skip = 0; items = [ ]; }) (builtins.attrNames set);
    in {
      skip = builtins.foldl' (acc: part: acc + part.skip) 0 parts;
      items = builtins.concatMap (part: part.items) parts;
    };
  only = __ONLY__;
  walked =
    if only != null then
      if builtins.isAttrs optRoot && builtins.hasAttr only optRoot then
        let v = builtins.getAttr only optRoot; in
        if isOption v then handleOption [ only ] v
        else if builtins.isAttrs v then walk v [ only ]
        else { skip = 0; items = [ ]; }
      else { skip = 0; items = [ ]; }
    else if builtins.isAttrs optRoot then walk optRoot [ ]
    else { skip = 0; items = [ ]; };
  all = walked.items;
  scanned = builtins.length all;
  kept = if scanned > maxOptions then builtins.genList (i: builtins.elemAt all i) maxOptions else all;
in {
  entries = kept;
  scanned = scanned;
  skippedInternal = walked.skip;
  truncated = scanned > maxOptions;
}"#;
    template
        .replace("{INDEX_LOOKUP_HELPER}", INDEX_LOOKUP_HELPER)
        .replace("__ONLY__", &only_expr)
}

/// Wraps a lambda with base-view and/or counterfactual `extendModules`
/// composition (CFG-4d F20/F22/F25).
pub(crate) fn view_eval_lambda(
    inner: String,
    base_view: bool,
    counterfactual_frozen: Option<&str>,
    system_name: &str,
) -> String {
    let base_expr = if base_view {
        r#"let
  hasLoaderOption =
    cfg ? options && builtins.isAttrs cfg.options
    && cfg.options ? nod && builtins.isAttrs cfg.options.nod
    && cfg.options.nod ? intents && builtins.isAttrs cfg.options.nod.intents
    && cfg.options.nod.intents ? enable;
  base = if hasLoaderOption && cfg ? extendModules
    then cfg.extendModules {
      specialArgs = { nodIntentsBaseView = true; };
      modules = [ ({ lib, ... }: { nod.intents.enable = lib.mkForce false; }) ];
    }
    else cfg;
in base"#
    } else {
        "cfg"
    };
    match counterfactual_frozen {
        Some(frozen) => {
            let system = quote_nix_string(system_name);
            format!(
                "cfg: let base = {base_expr}; target = if base ? extendModules then base.extendModules {{ modules = [ (((\n{frozen}\n)) {{ system = {system}; }}) ]; }} else base; in ({inner}) target"
            )
        }
        None if base_view => with_base_view(inner, true),
        None => inner,
    }
}

fn definition_index_namespaces_lambda() -> String {
    r#"cfg: let
  optRoot = cfg.options or {};
in if builtins.isAttrs optRoot then builtins.filter (name: builtins.substring 0 1 name != "_") (builtins.attrNames optRoot) else [ ]"#
        .to_string()
}

/// Generates the batched option-values Nix lambda (CFG-4d F22).
pub(crate) fn option_values_lambda(paths: &[OptionPath], bounds: &OptionValueBounds) -> String {
    let paths_json = serde_json::to_string(
        &paths
            .iter()
            .map(|path| path.segments().to_vec())
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let paths_literal = quote_nix_string(&paths_json);
    let template = r#"cfg: let
{LOOKUP_HELPER}
  paths = builtins.fromJSON __PATHS__;
  maxDepth = __MAX_DEPTH__;
  maxItems = __MAX_ITEMS__;
  maxString = __MAX_STRING__;
{SER_HELPER}
  evalPath = path:
    let valR = lookup (cfg.config or { }) path; in
    if !valR.found then
      { path = path; present = false; value = { kind = "unavailable"; json = ""; reason = "option_not_declared"; truncated = false; }; }
    else let
      ev = builtins.tryEval (
        let r = ser 0 valR.value;
            json = builtins.toJSON r.value;
        in builtins.seq json { kind = "json"; json = json; reason = null; truncated = r.truncated; }
      );
    in
    if ev.success then { path = path; present = true; value = ev.value; }
    else { path = path; present = true; value = { kind = "unavailable"; json = ""; reason = "evaluation_failed"; truncated = false; }; };
in { entries = map evalPath paths; }"#;
    template
        .replace("{LOOKUP_HELPER}", LOOKUP_HELPER)
        .replace("{SER_HELPER}", SER_HELPER)
        .replace("__PATHS__", &paths_literal)
        .replace("__MAX_DEPTH__", &bounds.max_depth.to_string())
        .replace("__MAX_ITEMS__", &bounds.max_items_per_level.to_string())
        .replace("__MAX_STRING__", &bounds.max_string_bytes.to_string())
}

/// Generates the repository-declared option index Nix lambda (CFG-4d F10).
pub(crate) fn repo_option_index_lambda(source_root: &str) -> String {
    let root = quote_nix_string(source_root);
    let template = r#"cfg: let
{LOOKUP_HELPER}
  root = __ROOT__;
  rootPrefix = root + "/";
  isRepoDecl = f:
    builtins.isString f
    && (let n = builtins.stringLength rootPrefix; len = builtins.stringLength f; in
      (len >= n && builtins.substring 0 n f == rootPrefix)
      || (builtins.substring 0 1 f != "/" && builtins.substring 0 10 f != "<external>"));
  optRoot = cfg.options or {};
  isInternalOption = v: builtins.isAttrs v && ((v ? internal && v.internal == true) || (v ? visible && v.visible == false));
  walk = set: prefix:
    if !builtins.isAttrs set then [ ]
    else builtins.concatMap (name:
      if builtins.substring 0 1 name == "_" then [ ]
      else let v = builtins.getAttr name set; in
        if isOption v then
          if isInternalOption v then [ ]
          else let decls = declarationFilesRaw v; repo = builtins.filter isRepoDecl decls; in
            if repo == [ ] then [ ]
            else [ { path = prefix ++ [ name ]; declarations = declarationFiles v; typeName = typeNameFor v; } ]
        else if builtins.isAttrs v then walk v (prefix ++ [ name ])
        else [ ]) (builtins.attrNames set);
  all = if builtins.isAttrs optRoot then walk optRoot [ ] else [ ];
  maxOptions = 25000;
  scanned = builtins.length all;
  entries = if scanned > maxOptions then builtins.genList (i: builtins.elemAt all i) maxOptions else all;
in { entries = entries; truncated = scanned > maxOptions; }"#;
    template
        .replace("{LOOKUP_HELPER}", LOOKUP_HELPER)
        .replace("__ROOT__", &root)
}

enum ValuesAttemptOutcome {
    Entries(Vec<OptionValueEntry>),
    OutputBound,
    Failed,
}

fn aborted_value_entry(path: &OptionPath) -> OptionValueEntry {
    OptionValueEntry {
        path: path.clone(),
        present: false,
        value: ValueRepr::unavailable("value_query_aborted"),
        value_truncated: false,
    }
}

fn failure_is_timeout(error: &NodError) -> bool {
    matches!(error, NodError::ConfigLayer { code, .. } if code == "config.evaluation_timeout")
}

fn failure_is_ifd(error: &NodError) -> bool {
    if let NodError::ConfigLayer { detail, .. } = error {
        let lower = detail.to_ascii_lowercase();
        lower.contains("import-from-derivation") || lower.contains("allow-import-from-derivation")
    } else {
        false
    }
}

fn files_digest_hex(files: &[String]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut hasher = Sha256::new();
    for file in files {
        hasher.update(file.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[async_trait]
impl nod_domain::ports::config_layer::EvaluationPort for NixCliEvaluation {
    async fn probe_environment(&self, request: &EvalRequest) -> Result<EvalEnvironment, NodError> {
        self.lock_preflight(&request.source.snapshot.source_path)
            .await?;
        let (flavour, version) = self.version_probe().await?;
        let mut features = Vec::new();
        features.sort();
        features.dedup();
        let settings = serde_json::json!({
            "pure": true,
            "impure": false,
            "ifd_allowed": false,
            "flake_config_accepted": false,
            "allowed_uris": [],
            "query_protocol_version": CONFIG_LAYER_QUERY_PROTOCOL_VERSION,
        });
        let canonical = nod_domain::canonical::canonical_json(&settings).unwrap_or_default();
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&canonical);
        let digest = hasher.finalize();
        let mut settings_digest = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(settings_digest, "{byte:02x}");
        }
        Ok(EvalEnvironment {
            schema_version: CONFIG_LAYER_SCHEMA_VERSION,
            flavour,
            version,
            system: request
                .env
                .system
                .clone()
                .if_empty_then(|| format!("{}-linux", std::env::consts::ARCH)),
            features,
            pure: true,
            impure: false,
            ifd_allowed: false,
            allowed_uris_digest: None,
            settings_digest,
            loader_version: None,
            query_protocol_version: CONFIG_LAYER_QUERY_PROTOCOL_VERSION,
            flake_config_accepted: false,
        })
    }

    async fn execute(&self, request: EvalRequest) -> Result<Observation, NodError> {
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| NodError::internal("evaluation semaphore is closed"))?;
        if request.env.query_protocol_version != CONFIG_LAYER_QUERY_PROTOCOL_VERSION {
            return Err(NodError::config_layer(
                "config.query_unsupported",
                format!(
                    "query protocol version {} is not supported",
                    request.env.query_protocol_version
                ),
            ));
        }
        if request.surface_id != "nixos" {
            return Err(NodError::config_layer(
                "config.unsupported_surface",
                format!(
                    "surface `{}` is not implemented in CFG-2",
                    request.surface_id
                ),
            ));
        }
        let system = request.system.as_ref().ok_or_else(|| {
            NodError::config_layer(
                "config.invalid_result",
                "system-scoped query requires a system reference",
            )
        })?;
        let source_path = &request.source.snapshot.source_path;
        match &request.query {
            SurfaceQuery::Marker => {
                let lambda = with_base_view(marker_lambda(), request.base_view);
                let (value, _stdout) = self.eval_json(source_path, system, &lambda).await?;
                let present = value
                    .get("present")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| malformed("marker observation"))?;
                let valid = value
                    .get("valid")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| malformed("marker observation validity"))?;
                if present && !valid {
                    return Err(NodError::config_layer(
                        "config.invalid_result",
                        "anchor marker option is not a list of strings",
                    ));
                }
                let ids = value
                    .get("ids")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok(Observation::Marker(MarkerObservation { present, ids }))
            }
            SurfaceQuery::Option {
                path,
                include_descriptor,
                include_definitions,
            } => {
                let lambda = with_base_view(option_lambda(path, None, false), request.base_view);
                let (value, stdout) = self.eval_json(source_path, system, &lambda).await?;
                let observation = self.parse_observation(
                    &value,
                    source_path,
                    &request.source,
                    *include_definitions,
                    false,
                )?;
                let mut descriptor = if *include_descriptor {
                    value
                        .get("descriptor")
                        .filter(|descriptor| !descriptor.is_null())
                        .map(|descriptor| {
                            parse_descriptor(
                                descriptor,
                                source_path,
                                &request.source.snapshot.source_path,
                            )
                        })
                        .transpose()?
                } else {
                    None
                };
                if let Some(descriptor) = descriptor.as_mut() {
                    if let Some(declarations) = value.get("declarations") {
                        descriptor.declaration_files = parse_declaration_files(
                            Some(declarations),
                            source_path,
                            &request.source.snapshot.source_path,
                        );
                        descriptor.declared_in =
                            Some(declaration_origin(&descriptor.declaration_files));
                    }
                }
                let raw = if request.raw {
                    self.raw_detail(&stdout)
                } else {
                    None
                };
                Ok(Observation::Option {
                    descriptor,
                    observation,
                    raw,
                })
            }
            SurfaceQuery::Value {
                path,
                include_definitions,
            } => {
                let lambda = with_base_view(
                    option_lambda(&path.option, Some(path), true),
                    request.base_view,
                );
                let (value, stdout) = self.eval_json(source_path, system, &lambda).await?;
                let observation = self.parse_observation(
                    &value,
                    source_path,
                    &request.source,
                    *include_definitions,
                    true,
                )?;
                let raw = if request.raw {
                    self.raw_detail(&stdout)
                } else {
                    None
                };
                Ok(Observation::Value { observation, raw })
            }
            SurfaceQuery::OptionInventory { under, .. } => {
                let lambda = with_base_view(inventory_lambda(under.as_ref()), request.base_view);
                let (value, stdout) = self.eval_json(source_path, system, &lambda).await?;
                let entries = value
                    .as_array()
                    .ok_or_else(|| malformed("inventory observation"))?;
                let mut pairs: Vec<(OptionPath, OptionDescriptor)> = Vec::new();
                for entry in entries {
                    let path_value = entry
                        .get("path")
                        .and_then(Value::as_array)
                        .ok_or_else(|| malformed("inventory path"))?;
                    let segments = path_value
                        .iter()
                        .map(|segment| {
                            segment
                                .as_str()
                                .map(str::to_string)
                                .ok_or_else(|| malformed("inventory path segment"))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let path = OptionPath::new(segments)?;
                    let descriptor = parse_descriptor(
                        entry
                            .get("descriptor")
                            .ok_or_else(|| malformed("inventory descriptor"))?,
                        source_path,
                        &request.source.snapshot.source_path,
                    )?;
                    pairs.push((path, descriptor));
                }
                pairs.sort_by(|left, right| left.0.cmp(&right.0));
                let (paths, descriptors): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
                let raw = if request.raw {
                    self.raw_detail(&stdout)
                } else {
                    None
                };
                Ok(Observation::Inventory {
                    paths,
                    descriptors,
                    raw,
                })
            }
            SurfaceQuery::LoaderInfo => {
                let lambda = with_base_view(loader_info_lambda(), request.base_view);
                let (value, _stdout) = self.eval_json(source_path, system, &lambda).await?;
                let present = value
                    .get("present")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| malformed("loader info observation"))?;
                let valid = value
                    .get("valid")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| malformed("loader info validity"))?;
                if present && !valid {
                    return Err(NodError::config_layer(
                        "config.invalid_result",
                        "anchor loader marker options are malformed",
                    ));
                }
                let version = value
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let system_name = value
                    .get("system")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let enabled = value.get("enabled").and_then(Value::as_bool);
                let applied = value
                    .get("applied")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let (digest, digest_matches) = match super::loader::detect_loader_file(source_path)
                {
                    super::loader::LoaderFileState::Canonical { digest, .. } => {
                        (Some(digest), true)
                    }
                    super::loader::LoaderFileState::Modified { digest } => (Some(digest), false),
                    super::loader::LoaderFileState::Frozen { digest } => (Some(digest), false),
                    super::loader::LoaderFileState::Missing => (None, false),
                };
                Ok(Observation::LoaderInfo(LoaderInfoObservation {
                    present,
                    version,
                    system: system_name,
                    enabled,
                    applied,
                    digest,
                    digest_matches,
                }))
            }
            SurfaceQuery::Admissibility { path, op, value } => {
                let lambda =
                    with_base_view(admissibility_lambda(path, *op, value), request.base_view);
                let (value, _stdout) = self.eval_json(source_path, system, &lambda).await?;
                if let Some(error) = value.get("packageError").and_then(Value::as_str) {
                    let missing = value
                        .get("packageMissing")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    return Err(match error {
                        "not_found" => NodError::config_layer(
                            "config.package_not_found",
                            format!("package attribute segment `{missing}` was not found"),
                        ),
                        _ => NodError::config_layer(
                            "config.package_unavailable",
                            "package attribute did not resolve to an available derivation",
                        ),
                    });
                }
                let declared = value
                    .get("declared")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| malformed("admissibility observation"))?;
                let collection = match value.get("collection").and_then(Value::as_str) {
                    Some("list") => Collection::List,
                    Some("attrs") => Collection::Attrs,
                    Some("record") => Collection::Record,
                    Some("none") | None => Collection::None,
                    Some(other) => {
                        return Err(malformed(&format!(
                            "admissibility collection token `{other}`"
                        )))
                    }
                };
                let type_accepts = value
                    .get("typeAccepts")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let base_priority = value.get("highestPrio").and_then(Value::as_i64);
                let blocking_files = value
                    .get("files")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let declarations_present = value.get("declarations").is_some();
                let declaration_files = parse_declaration_files(
                    value.get("declarations"),
                    source_path,
                    &request.source.snapshot.source_path,
                );
                let declared_in =
                    declarations_present.then(|| declaration_origin(&declaration_files));
                Ok(Observation::Admissibility(AdmissibilityObservation {
                    declared,
                    collection,
                    type_accepts,
                    base_priority,
                    blocking_files,
                    declared_in,
                    declaration_files,
                }))
            }
            SurfaceQuery::ModuleGraph { modules } => {
                let lambda = with_base_view(
                    module_graph_lambda(modules, &source_path.display().to_string()),
                    request.base_view,
                );
                let (value, _stdout) = self.eval_json(source_path, system, &lambda).await?;
                let items = value
                    .as_array()
                    .ok_or_else(|| malformed("module graph observation"))?;
                let mut entries = Vec::with_capacity(items.len());
                for item in items {
                    let module_value = item
                        .get("module")
                        .ok_or_else(|| malformed("module graph entry module"))?;
                    let kind = match module_value.get("kind").and_then(Value::as_str) {
                        Some("repo_path") => ModuleKind::RepoPath,
                        Some("modules_path") => ModuleKind::ModulesPath,
                        _ => return Err(malformed("module graph entry kind")),
                    };
                    let path = module_value
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| malformed("module graph entry path"))?
                        .to_string();
                    let key = item
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let present = item
                        .get("present")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let disabled = item
                        .get("disabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mut files: Vec<String> = item
                        .get("files")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let files_truncated = files.len() > 256;
                    files.truncate(256);
                    entries.push(ModuleGraphEntry {
                        module: ModuleRef { kind, path },
                        key,
                        present,
                        disabled,
                        files,
                        files_truncated,
                    });
                }
                Ok(Observation::ModuleGraph(ModuleGraphObservation { entries }))
            }
            SurfaceQuery::OptionPaths => {
                let lambda = with_base_view(option_paths_lambda(), request.base_view);
                let (value, stdout) = self.eval_json(source_path, system, &lambda).await?;
                let items = value
                    .as_array()
                    .ok_or_else(|| malformed("option paths observation"))?;
                let mut paths = Vec::with_capacity(items.len());
                for item in items {
                    let segments = item
                        .as_array()
                        .ok_or_else(|| malformed("option paths entry"))?
                        .iter()
                        .map(|segment| {
                            segment
                                .as_str()
                                .map(str::to_string)
                                .ok_or_else(|| malformed("option paths segment"))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    paths.push(OptionPath::new(segments)?);
                }
                paths.sort();
                paths.dedup();
                let raw = if request.raw {
                    self.raw_detail(&stdout)
                } else {
                    None
                };
                Ok(Observation::OptionPaths { paths, raw })
            }
            SurfaceQuery::PackageValue { path } => {
                let (expected_is_list, expected_attrs) =
                    expected_package_attrs(source_path, &self.intents_dir, &system.name, path);
                let lambda = with_base_view(
                    package_value_lambda(path, &expected_attrs, expected_is_list),
                    request.base_view,
                );
                let (value, _stdout) = self.eval_json(source_path, system, &lambda).await?;
                let strings = |key: &str| -> Vec<String> {
                    value
                        .get(key)
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                Ok(Observation::PackageValue(PackageValueObservation {
                    present: value
                        .get("present")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    is_list: value
                        .get("isList")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    drv_paths: strings("drvPaths"),
                    expected_drv_paths: strings("expectedDrvPaths"),
                    expected_is_list: value
                        .get("expectedIsList")
                        .and_then(Value::as_bool)
                        .unwrap_or(expected_is_list),
                    expected_error: value
                        .get("expectedError")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                }))
            }
            SurfaceQuery::DefinitionIndex { counterfactual } => {
                let observation = self
                    .query_definition_index(
                        &request.source,
                        system,
                        counterfactual,
                        request.base_view,
                    )
                    .await?;
                Ok(Observation::DefinitionIndex(observation))
            }
            SurfaceQuery::OptionValues {
                paths,
                bounds,
                counterfactual,
            } => {
                let observation = self
                    .query_option_values(
                        &request.source,
                        system,
                        paths,
                        bounds,
                        counterfactual,
                        request.base_view,
                    )
                    .await?;
                Ok(Observation::OptionValues(observation))
            }
            SurfaceQuery::RepoOptionIndex => {
                let observation = self
                    .query_repo_option_index(&request.source, system, request.base_view)
                    .await?;
                Ok(Observation::RepoOptionIndex(observation))
            }
            SurfaceQuery::SystemClosure { include_assertions } => {
                let lambda = with_base_view(closure_lambda(*include_assertions), request.base_view);
                let (value, _stdout) = self
                    .eval_json_with_timeout(source_path, system, &lambda, self.closure_timeout())
                    .await?;
                let present = value
                    .get("present")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| malformed("closure observation"))?;
                let drv_path = value
                    .get("drvPath")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let failed_assertions = value
                    .get("failedAssertions")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let warnings = value
                    .get("warnings")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let evaluation_failed = value
                    .get("evaluationFailed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok(Observation::Closure(SystemClosureObservation {
                    present,
                    drv_path,
                    failed_assertions,
                    warnings,
                    evaluation_failed,
                }))
            }
        }
    }
}

trait IfEmptyThen<T> {
    fn if_empty_then(self, f: impl FnOnce() -> T) -> T;
}

impl IfEmptyThen<String> for String {
    fn if_empty_then(self, f: impl FnOnce() -> String) -> String {
        if self.trim().is_empty() {
            f()
        } else {
            self
        }
    }
}

fn malformed(label: &str) -> NodError {
    NodError::config_layer(
        "config.invalid_result",
        format!("adapter returned malformed observation ({label})"),
    )
}

impl NixCliEvaluation {
    fn parse_observation(
        &self,
        value: &Value,
        source_path: &Path,
        source: &nod_domain::config_layer::SourceState,
        include_definitions: bool,
        value_path: bool,
    ) -> Result<ObservationSummary, NodError> {
        let present = value
            .get("present")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !present {
            return Ok(ObservationSummary::not_declared(
                reason::OPTION_NOT_DECLARED,
            ));
        }
        let value_exists = value
            .get("valueExists")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let defined = if value_path {
            value_exists
        } else {
            value
                .get("defined")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let value_repr = self.parse_value_repr(value.get("value"))?;
        let mut definitions = Vec::new();
        if include_definitions {
            if let Some(items) = value.get("definitions").and_then(Value::as_array) {
                for item in items {
                    let file = item.get("file").and_then(Value::as_str).map(|file| {
                        normalize_origin_file(file, source_path, &source.snapshot.source_path)
                    });
                    let priority = item.get("priority").and_then(Value::as_i64);
                    let owner = match &file {
                        Some(file) => classify_owner(file, &self.intents_dir()),
                        None => DefinitionOwner::Unknown,
                    };
                    let def_value = match item.get("value") {
                        Some(value) => Some(self.parse_value_repr(Some(value))?),
                        None => None,
                    };
                    definitions.push(Definition::new(
                        file, None, priority, owner, true, def_value,
                    ));
                }
            }
        }
        let origin_available = value
            .get("originAvailable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let origin_status = if origin_available {
            OriginStatus::available(false)
        } else {
            OriginStatus::unavailable(reason::ORIGIN_UNAVAILABLE, false)
        };
        let effective_priority = value.get("effectivePriority").and_then(Value::as_i64);
        Ok(ObservationSummary {
            defined,
            value: value_repr,
            definitions,
            effective_priority,
            origin_status,
        })
    }

    fn intents_dir(&self) -> String {
        self.intents_dir.clone()
    }

    fn render_counterfactual(
        counterfactual: &[IntentDocument],
        system: &SystemRef,
    ) -> Result<Option<String>, NodError> {
        if counterfactual.is_empty() {
            return Ok(None);
        }
        let set = IntentSet::from_documents(counterfactual.to_vec()).map_err(|error| {
            NodError::config_layer(
                "config.invalid_result",
                format!("counterfactual intent set is invalid: {error}"),
            )
        })?;
        Ok(Some(super::render::render_frozen_module(
            &set,
            std::slice::from_ref(&system.name),
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn eval_definition_index_once(
        &self,
        source: &nod_domain::config_layer::SourceState,
        system: &SystemRef,
        base_view: bool,
        frozen: Option<&str>,
        only_namespace: Option<&str>,
    ) -> Result<DefinitionIndexObservation, NodError> {
        let source_path = &source.snapshot.source_path;
        let inner = definition_index_lambda(only_namespace);
        let lambda = view_eval_lambda(inner, base_view, frozen, &system.name);
        let installable = Self::flake_installable(source_path, system)?;
        let args = Self::eval_args(&installable, &lambda);
        let output = self.run_nix(&args, self.closure_timeout()).await?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.status.success() {
            let detail = self.redact_detail(&String::from_utf8_lossy(&output.stderr), 1024);
            return Err(NodError::config_layer(
                "config.evaluation_failed",
                format!("definition index evaluation failed: {detail}"),
            ));
        }
        if stdout.len() as u64 > MAX_DEFINITION_INDEX_OUTPUT_BYTES {
            return Err(NodError::config_layer(
                "config.invalid_result",
                "definition index output exceeded 32 MiB",
            ));
        }
        let value = serde_json::from_str::<Value>(&stdout).map_err(|_| {
            NodError::config_layer(
                "config.invalid_result",
                "evaluator returned malformed JSON for a definition index",
            )
        })?;
        self.parse_definition_index(&value, source_path, &source.snapshot.source_path)
    }

    fn parse_definition_index(
        &self,
        value: &Value,
        source_path: &Path,
        snapshot_path: &Path,
    ) -> Result<DefinitionIndexObservation, NodError> {
        let object = value
            .as_object()
            .ok_or_else(|| malformed("definition index"))?;
        let items = object
            .get("entries")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("definition index entries"))?;
        let mut entries = Vec::with_capacity(items.len());
        let mut failed_namespaces: Vec<String> = Vec::new();
        for item in items {
            let path = item
                .get("path")
                .ok_or_else(|| malformed("definition index path"))
                .and_then(parse_option_path_value)?;
            if item.get("failed").and_then(Value::as_bool).unwrap_or(false) {
                if let Some(namespace) = path.segments().first() {
                    failed_namespaces.push(namespace.clone());
                }
                continue;
            }
            let highest_prio = item
                .get("highestPrio")
                .and_then(Value::as_i64)
                .ok_or_else(|| malformed("definition index highestPrio"))?;
            let definition_count = item.get("count").and_then(Value::as_u64).unwrap_or(0) as u32;
            let raw_files: Vec<String> = item
                .get("files")
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut normalized_files: Vec<String> = raw_files
                .iter()
                .filter_map(|file| normalize_snapshot_file(file, source_path, snapshot_path))
                .collect();
            normalized_files.sort();
            normalized_files.dedup();
            let files_total = item
                .get("filesTotal")
                .and_then(Value::as_u64)
                .map(|value| value as u32)
                .unwrap_or(raw_files.len() as u32);
            let files_digest = files_digest_hex(&normalized_files);
            let mut files: Vec<SnapshotFile> = normalized_files
                .iter()
                .take(8)
                .map(|file| SnapshotFile {
                    file: Some(file.clone()),
                    owner: classify_owner(file, &self.intents_dir),
                })
                .collect();
            files.sort_by(|left, right| {
                left.file
                    .cmp(&right.file)
                    .then(left.owner.cmp(&right.owner))
            });
            files.dedup();
            let declarations =
                parse_declaration_files(item.get("declarations"), source_path, snapshot_path);
            let declared_in = Some(declaration_origin(&declarations));
            entries.push(DefinitionIndexEntry {
                path,
                highest_prio,
                definition_count,
                files,
                files_total,
                files_digest,
                declared_in,
                declaration_files: declarations,
            });
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        entries.dedup_by(|left, right| left.path == right.path);
        let scanned = object
            .get("scanned")
            .and_then(Value::as_u64)
            .unwrap_or(entries.len() as u64);
        let mut truncated = object
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if entries.len() > MAX_DEFINITION_INDEX_OPTIONS {
            entries.truncate(MAX_DEFINITION_INDEX_OPTIONS);
            truncated = true;
        }
        let skipped_internal = object
            .get("skippedInternal")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        failed_namespaces.sort();
        failed_namespaces.dedup();
        Ok(DefinitionIndexObservation {
            entries,
            scanned,
            skipped_internal,
            truncated,
            failed: failed_namespaces
                .into_iter()
                .map(|namespace| IndexFailure { namespace })
                .collect(),
        })
    }

    async fn eval_definition_index_namespaces(
        &self,
        source: &nod_domain::config_layer::SourceState,
        system: &SystemRef,
    ) -> Result<Vec<String>, NodError> {
        let lambda = definition_index_namespaces_lambda();
        let installable = Self::flake_installable(&source.snapshot.source_path, system)?;
        let args = Self::eval_args(&installable, &lambda);
        let output = self.run_nix(&args, self.closure_timeout()).await?;
        if !output.status.success() {
            let detail = self.redact_detail(&String::from_utf8_lossy(&output.stderr), 1024);
            return Err(NodError::config_layer(
                "config.evaluation_failed",
                format!("definition index namespace listing failed: {detail}"),
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value = serde_json::from_str::<Value>(&stdout).map_err(|_| {
            NodError::config_layer(
                "config.evaluation_failed",
                "definition index namespace listing returned malformed JSON",
            )
        })?;
        let mut names: Vec<String> = value
            .as_array()
            .ok_or_else(|| {
                NodError::config_layer(
                    "config.evaluation_failed",
                    "definition index namespace listing is not a list",
                )
            })?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    async fn query_definition_index(
        &self,
        source: &nod_domain::config_layer::SourceState,
        system: &SystemRef,
        counterfactual: &[IntentDocument],
        base_view: bool,
    ) -> Result<DefinitionIndexObservation, NodError> {
        let frozen = Self::render_counterfactual(counterfactual, system)?;
        match self
            .eval_definition_index_once(source, system, base_view, frozen.as_deref(), None)
            .await
        {
            Ok(observation) => Ok(observation),
            Err(error) => {
                let retryable = matches!(
                    &error,
                    NodError::ConfigLayer { code, .. } if code == "config.evaluation_failed"
                );
                if !retryable {
                    return Err(error);
                }
                let namespaces = self
                    .eval_definition_index_namespaces(source, system)
                    .await?;
                if namespaces.is_empty() {
                    return Err(error);
                }
                let mut entries = Vec::new();
                let mut scanned = 0u64;
                let mut skipped_internal = 0u64;
                let mut truncated = false;
                let mut failed: Vec<String> = Vec::new();
                let mut ifd_error: Option<NodError> = None;
                for namespace in namespaces {
                    match self
                        .eval_definition_index_once(
                            source,
                            system,
                            base_view,
                            frozen.as_deref(),
                            Some(&namespace),
                        )
                        .await
                    {
                        Ok(observation) => {
                            entries.extend(observation.entries);
                            scanned = scanned.saturating_add(observation.scanned);
                            skipped_internal =
                                skipped_internal.saturating_add(observation.skipped_internal);
                            truncated |= observation.truncated;
                            failed.extend(
                                observation
                                    .failed
                                    .into_iter()
                                    .map(|failure| failure.namespace),
                            );
                        }
                        Err(namespace_error) => {
                            if failure_is_timeout(&namespace_error) {
                                return Err(namespace_error);
                            }
                            if failure_is_ifd(&namespace_error) {
                                ifd_error = Some(namespace_error);
                            } else {
                                failed.push(namespace);
                            }
                        }
                    }
                }
                if let Some(error) = ifd_error {
                    return Err(error);
                }
                entries.sort_by(|left, right| left.path.cmp(&right.path));
                entries.dedup_by(|left, right| left.path == right.path);
                if entries.len() > MAX_DEFINITION_INDEX_OPTIONS {
                    entries.truncate(MAX_DEFINITION_INDEX_OPTIONS);
                    truncated = true;
                }
                failed.sort();
                failed.dedup();
                Ok(DefinitionIndexObservation {
                    entries,
                    scanned,
                    skipped_internal,
                    truncated,
                    failed: failed
                        .into_iter()
                        .map(|namespace| IndexFailure { namespace })
                        .collect(),
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn eval_option_values_once(
        &self,
        source: &nod_domain::config_layer::SourceState,
        system: &SystemRef,
        paths: &[OptionPath],
        bounds: &OptionValueBounds,
        base_view: bool,
        frozen: Option<&str>,
    ) -> Result<ValuesAttemptOutcome, NodError> {
        let source_path = &source.snapshot.source_path;
        let inner = option_values_lambda(paths, bounds);
        let lambda = view_eval_lambda(inner, base_view, frozen, &system.name);
        let installable = Self::flake_installable(source_path, system)?;
        let args = Self::eval_args(&installable, &lambda);
        let output = match self.run_nix(&args, self.closure_timeout()).await {
            Ok(output) => output,
            Err(error) => {
                if failure_is_timeout(&error) {
                    return Err(error);
                }
                return Ok(ValuesAttemptOutcome::Failed);
            }
        };
        if !output.status.success() {
            let detail = self.redact_detail(&String::from_utf8_lossy(&output.stderr), 1024);
            let _ = detail;
            return Ok(ValuesAttemptOutcome::Failed);
        }
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if stdout.len() as u64 > bounds.max_output_bytes {
            return Ok(ValuesAttemptOutcome::OutputBound);
        }
        let value = match serde_json::from_str::<Value>(&stdout) {
            Ok(value) => value,
            Err(_) => return Ok(ValuesAttemptOutcome::Failed),
        };
        let object = match value.as_object() {
            Some(object) => object,
            None => return Ok(ValuesAttemptOutcome::Failed),
        };
        let items = match object.get("entries").and_then(Value::as_array) {
            Some(items) => items,
            None => return Ok(ValuesAttemptOutcome::Failed),
        };
        let mut by_path: std::collections::BTreeMap<OptionPath, &Value> =
            std::collections::BTreeMap::new();
        for item in items {
            let Some(path_value) = item.get("path") else {
                continue;
            };
            let Ok(path) = parse_option_path_value(path_value) else {
                continue;
            };
            by_path.insert(path, item);
        }
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            let Some(item) = by_path.get(path) else {
                return Ok(ValuesAttemptOutcome::Failed);
            };
            let Some(value_obj) = item.get("value") else {
                return Ok(ValuesAttemptOutcome::Failed);
            };
            let value_repr = match self.parse_value_repr(Some(value_obj)) {
                Ok(value_repr) => value_repr,
                Err(_) => return Ok(ValuesAttemptOutcome::Failed),
            };
            let value_truncated = value_obj
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let present = item
                .get("present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            entries.push(OptionValueEntry {
                path: path.clone(),
                present,
                value: value_repr,
                value_truncated,
            });
        }
        Ok(ValuesAttemptOutcome::Entries(entries))
    }

    #[allow(clippy::too_many_arguments)]
    async fn query_option_values(
        &self,
        source: &nod_domain::config_layer::SourceState,
        system: &SystemRef,
        paths: &[OptionPath],
        bounds: &OptionValueBounds,
        counterfactual: &[IntentDocument],
        base_view: bool,
    ) -> Result<OptionValuesObservation, NodError> {
        if paths.is_empty()
            || paths.len() > MAX_OPTION_VALUES_PATHS
            || paths.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(NodError::config_layer(
                "config.invalid_result",
                "OptionValues requires 1..=256 sorted unique paths",
            ));
        }
        let frozen = Self::render_counterfactual(counterfactual, system)?;
        let mut results: Vec<Option<OptionValueEntry>> = vec![None; paths.len()];
        let mut evaluations: u32 = 0;
        let mut queue: std::collections::VecDeque<Vec<usize>> = std::collections::VecDeque::new();
        queue.push_back((0..paths.len()).collect());
        while let Some(batch) = queue.pop_front() {
            if batch.is_empty() {
                continue;
            }
            if evaluations >= MAX_OPTION_VALUES_EVALUATIONS {
                for index in batch {
                    results[index] = Some(aborted_value_entry(&paths[index]));
                }
                continue;
            }
            evaluations += 1;
            let batch_paths: Vec<OptionPath> =
                batch.iter().map(|index| paths[*index].clone()).collect();
            match self
                .eval_option_values_once(
                    source,
                    system,
                    &batch_paths,
                    bounds,
                    base_view,
                    frozen.as_deref(),
                )
                .await?
            {
                ValuesAttemptOutcome::Entries(entries) => {
                    for (position, index) in batch.iter().enumerate() {
                        results[*index] = Some(
                            entries
                                .get(position)
                                .cloned()
                                .unwrap_or_else(|| aborted_value_entry(&paths[*index])),
                        );
                    }
                }
                ValuesAttemptOutcome::OutputBound => {
                    return Ok(OptionValuesObservation {
                        entries: paths
                            .iter()
                            .map(|path| OptionValueEntry {
                                path: path.clone(),
                                present: false,
                                value: ValueRepr::unavailable("value_output_bound"),
                                value_truncated: false,
                            })
                            .collect(),
                        evaluations,
                    });
                }
                ValuesAttemptOutcome::Failed => {
                    if batch.len() == 1 {
                        results[batch[0]] = Some(aborted_value_entry(&paths[batch[0]]));
                    } else {
                        let mid = batch.len() / 2;
                        queue.push_back(batch[..mid].to_vec());
                        queue.push_back(batch[mid..].to_vec());
                    }
                }
            }
        }
        let entries = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                results[index]
                    .take()
                    .unwrap_or_else(|| aborted_value_entry(path))
            })
            .collect();
        Ok(OptionValuesObservation {
            entries,
            evaluations,
        })
    }

    async fn query_repo_option_index(
        &self,
        source: &nod_domain::config_layer::SourceState,
        system: &SystemRef,
        base_view: bool,
    ) -> Result<RepoOptionIndexObservation, NodError> {
        let root = source.snapshot.source_path.display().to_string();
        let lambda = with_base_view(repo_option_index_lambda(&root), base_view);
        let installable = Self::flake_installable(&source.snapshot.source_path, system)?;
        let args = Self::eval_args(&installable, &lambda);
        let output = self.run_nix(&args, self.closure_timeout()).await?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.status.success() {
            let detail = self.redact_detail(&String::from_utf8_lossy(&output.stderr), 1024);
            return Err(NodError::config_layer(
                "config.evaluation_failed",
                format!("repo option index evaluation failed: {detail}"),
            ));
        }
        if stdout.len() as u64 > 32 * 1024 * 1024 {
            return Ok(RepoOptionIndexObservation {
                entries: Vec::new(),
                truncated: true,
            });
        }
        let value = serde_json::from_str::<Value>(&stdout).map_err(|_| {
            NodError::config_layer(
                "config.invalid_result",
                "evaluator returned malformed JSON for a repo option index",
            )
        })?;
        let object = value
            .as_object()
            .ok_or_else(|| malformed("repo option index"))?;
        let mut entries = Vec::new();
        if let Some(items) = object.get("entries").and_then(Value::as_array) {
            for item in items {
                let path = item
                    .get("path")
                    .ok_or_else(|| malformed("repo option index path"))
                    .and_then(parse_option_path_value)?;
                let declarations = parse_declaration_files(
                    item.get("declarations"),
                    &source.snapshot.source_path,
                    &source.snapshot.source_path,
                );
                let type_name = item
                    .get("typeName")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                entries.push(RepoOptionIndexEntry {
                    path,
                    files: declarations,
                    type_name,
                });
            }
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        entries.dedup_by(|left, right| left.path == right.path);
        let mut truncated = object
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if entries.len() > 25_000 {
            entries.truncate(25_000);
            truncated = true;
        }
        Ok(RepoOptionIndexObservation { entries, truncated })
    }

    fn parse_value_repr(&self, value: Option<&Value>) -> Result<ValueRepr, NodError> {
        let Some(value) = value else {
            return Ok(ValueRepr::unavailable("unavailable"));
        };
        let kind = value
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("value representation"))?;
        let reason_field = value.get("reason").and_then(Value::as_str);
        if kind == "json" {
            let Some(rules) = &self.redaction else {
                return Ok(ValueRepr::unavailable(reason::REDACTION_UNAVAILABLE));
            };
            let inner = value
                .get("json")
                .and_then(Value::as_str)
                .ok_or_else(|| malformed("json value payload"))?;
            let parsed = serde_json::from_str::<Value>(inner).map_err(|_| {
                NodError::config_layer(
                    "config.invalid_result",
                    "adapter returned malformed JSON in a value representation",
                )
            })?;
            if rules.value_contains_secret(&parsed) {
                return Ok(ValueRepr::redacted("secret_pattern"));
            }
            return Ok(ValueRepr::json(parsed));
        }
        let reason_opt = reason_field.map(str::to_string);
        match kind {
            "function" => Ok(ValueRepr::Function { reason: reason_opt }),
            "derivation_without_name" => {
                Ok(ValueRepr::DerivationWithoutName { reason: reason_opt })
            }
            "unserializable" => Ok(ValueRepr::Unserializable { reason: reason_opt }),
            "unavailable" => Ok(ValueRepr::Unavailable { reason: reason_opt }),
            "redacted" => Ok(ValueRepr::Redacted {
                reason: reason_opt.or_else(|| Some("redacted".to_string())),
            }),
            _ => Err(malformed("value representation kind")),
        }
    }
}

fn classify_owner(file: &str, intents_dir: &str) -> DefinitionOwner {
    let prefix = intents_dir.trim_matches('/');
    if !prefix.is_empty() && (file == prefix || file.starts_with(&format!("{prefix}/"))) {
        DefinitionOwner::Nod
    } else {
        DefinitionOwner::Hand
    }
}

fn normalize_origin_file(file: &str, source_path: &Path, snapshot_path: &Path) -> String {
    let mut normalized = file.to_string();
    for root in [snapshot_path, source_path] {
        if let Ok(stripped) = std::path::Path::new(&normalized).strip_prefix(root) {
            normalized = stripped.to_string_lossy().replace('\\', "/");
            break;
        }
    }
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    normalized
}

fn parse_descriptor(
    value: &Value,
    source_path: &Path,
    snapshot_path: &Path,
) -> Result<OptionDescriptor, NodError> {
    let object = value
        .as_object()
        .ok_or_else(|| malformed("option descriptor"))?;
    let string_field = |key: &str| -> String {
        object
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string()
    };
    let bool_field =
        |key: &str| -> bool { object.get(key).and_then(Value::as_bool).unwrap_or(false) };
    let declarations_present = object.contains_key("declarations");
    let declaration_files =
        parse_declaration_files(object.get("declarations"), source_path, snapshot_path);
    let declared_in = declarations_present.then(|| declaration_origin(&declaration_files));
    Ok(OptionDescriptor {
        type_name: string_field("typeName"),
        structured: bool_field("structured"),
        read_only: bool_field("readOnly"),
        merge_strategy: "nixos".to_string(),
        destructive: bool_field("destructive"),
        privileged: bool_field("privileged"),
        value_paths_allowed: bool_field("valuePathsAllowed"),
        description: object
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        declared_in,
        declaration_files,
    })
}

fn parse_declaration_files(
    value: Option<&Value>,
    source_path: &Path,
    snapshot_path: &Path,
) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut files: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|file| normalize_snapshot_file(file, source_path, snapshot_path))
        .collect();
    files.sort();
    files.dedup();
    files.truncate(8);
    files
}

fn normalize_snapshot_file(file: &str, source_path: &Path, snapshot_path: &Path) -> Option<String> {
    let trimmed = file.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("<external>") {
        return Some(trimmed.to_string());
    }
    let normalized = normalize_origin_file(trimmed, source_path, snapshot_path);
    if normalized.is_empty() {
        return None;
    }
    if normalized.starts_with('/') {
        return Some(external_origin_marker(&normalized));
    }
    Some(normalized)
}

fn parse_option_path_value(value: &Value) -> Result<OptionPath, NodError> {
    let segments = value
        .as_array()
        .ok_or_else(|| malformed("option path segments"))?
        .iter()
        .map(|segment| {
            segment
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| malformed("option path segment"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    OptionPath::new(segments)
}

fn external_origin_marker(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/nix/store/") {
        if let Some((_store_name, tail)) = rest.split_once('/') {
            let tail = tail.trim_start_matches('/');
            if tail.is_empty() {
                return "<external>".to_string();
            }
            return format!("<external>/{tail}");
        }
        return "<external>".to_string();
    }
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        "<external>".to_string()
    } else {
        format!("<external>/{trimmed}")
    }
}

fn truncate_tail(text: &str, cap: usize) -> String {
    truncate_tail_flag(text, cap).0
}

fn truncate_tail_flag(text: &str, cap: usize) -> (String, bool) {
    if text.len() <= cap {
        return (text.to_string(), false);
    }
    let mut start = text.len() - cap;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), true)
}

/// Escapes a string for a Nix double-quoted string literal.
pub fn quote_nix_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' if chars.peek() == Some(&'{') => {
                out.push_str("\\${");
                chars.next();
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn nix_path_list(segments: &[String]) -> String {
    if segments.is_empty() {
        return "[ ]".to_string();
    }
    let parts: Vec<String> = segments
        .iter()
        .map(|segment| quote_nix_string(segment))
        .collect();
    format!("[ {} ]", parts.join(" "))
}

const LOOKUP_HELPER: &str = r#"
  lookup = set: path: let
    go = s: p:
      if p == [] then { found = true; value = s; }
      else if builtins.isAttrs s && builtins.hasAttr (builtins.head p) s
        then go (builtins.getAttr (builtins.head p) s) (builtins.tail p)
      else { found = false; value = null; };
  in go set path;
  isOption = v: builtins.isAttrs v && ((v ? _type && v._type == "option") || (v ? type && (v ? declarations || v ? definitions)));
  valuePathsAllowedFor = n: builtins.elem n [ "attrsOf" "lazyAttrsOf" "freeform" ] || (builtins.match ".*attrsOf.*" n != null) || (builtins.match ".*freeform.*" n != null);
  declarationFilesRaw = v:
    if !(builtins.isAttrs v) || !(v ? declarations) || !(builtins.isList v.declarations) then [ ]
    else builtins.concatMap (d:
      if builtins.isAttrs d && d ? file && builtins.isString d.file then [ (builtins.unsafeDiscardStringContext d.file) ]
      else if builtins.isString d then [ (builtins.unsafeDiscardStringContext d) ]
      else [ ]) v.declarations;
  declarationFiles = v:
    builtins.attrNames (builtins.listToAttrs (map (file: { name = file; value = true; }) (declarationFilesRaw v)));
  typeNameFor = v: let
    t = if v ? type then v.type else null;
    baseName = if builtins.isAttrs t && t ? name && builtins.isString t.name then t.name else "unknown";
    elemName = if builtins.isAttrs t && t ? nestedTypes && builtins.isAttrs t.nestedTypes
      && t.nestedTypes ? elemType && builtins.isAttrs t.nestedTypes.elemType
      && t.nestedTypes.elemType ? name && builtins.isString t.nestedTypes.elemType.name
      then t.nestedTypes.elemType.name else "";
  in if elemName != "" && builtins.match ".*package.*" elemName != null
    then baseName + " " + elemName else baseName;
  descriptorFor = v: let
    n = typeNameFor v;
    in {
      typeName = n;
      structured = v ? type && builtins.isAttrs v.type;
      readOnly = v ? readOnly && builtins.isBool v.readOnly && v.readOnly;
      description = if v ? description && builtins.isString v.description then v.description else null;
      valuePathsAllowed = valuePathsAllowedFor n;
      declarations = declarationFiles v;
    };
  valRepr = v:
    let
      isDerivationValue = builtins.isAttrs v && (v ? type) && v.type == "derivation";
      isDerivationList = builtins.isList v
        && builtins.all (item: builtins.isAttrs item && (item ? type) && item.type == "derivation") v;
    in
    if isDerivationValue || isDerivationList then { kind = "unserializable"; json = ""; reason = "package_value"; }
    else let j = builtins.tryEval (builtins.toJSON v); in
      if j.success then { kind = "json"; json = j.value; reason = null; }
      else if builtins.typeOf v == "lambda" then { kind = "function"; json = ""; reason = null; }
      else if builtins.isAttrs v && v ? type && v.type == "derivation" then { kind = "derivation_without_name"; json = ""; reason = null; }
      else { kind = "unserializable"; json = ""; reason = null; };
"#;

fn marker_lambda() -> String {
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  optionPath = [ "nod" "intents" "applied" ];
  valPath = optionPath;
  optR = lookup (cfg.options or {{}}) optionPath;
  valR = lookup (cfg.config or {{}}) valPath;
  present = optR.found && isOption optR.value;
  rawValue = if valR.found then valR.value else [ ];
  valid = builtins.isList rawValue && builtins.all builtins.isString rawValue;
in {{
  present = present;
  valid = valid;
  ids = if present && valid then rawValue else [ ];
}}"#
    )
}

fn option_lambda(option: &OptionPath, value_path: Option<&ValuePath>, is_value: bool) -> String {
    let option_segments = nix_path_list(option.segments());
    let value_segments = match value_path {
        Some(path) => {
            let mut segments = path.option.segments().to_vec();
            segments.extend(path.below.iter().cloned());
            nix_path_list(&segments)
        }
        None => option_segments.clone(),
    };
    let is_value_literal = if is_value { "true" } else { "false" };
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  optionPath = {option_segments};
  valuePath = {value_segments};
  isValueQuery = {is_value_literal};
  optR = lookup (cfg.options or {{}}) optionPath;
  valR = lookup (cfg.config or {{}}) valuePath;
  optPresent = optR.found && isOption optR.value;
  defs = if optPresent && optR.value ? definitionsWithLocations
         then optR.value.definitionsWithLocations
         else if optPresent && optR.value ? definitions
         then map (v: {{ file = null; value = v; }}) optR.value.definitions
         else [ ];
  defJson = d: let
    v = if builtins.isAttrs d && d ? value then d.value else null;
    in {{
      file = if builtins.isAttrs d && d ? file && builtins.isString d.file then d.file else null;
      priority = if builtins.isAttrs d && d ? priority && builtins.isInt d.priority then d.priority else null;
      value = valRepr v;
    }};
  rawValue = if valR.found then valR.value else null;
  shallowEval = if valR.found then builtins.tryEval valR.value else {{ success = false; value = null; }};
  shallowValue = if shallowEval.success then shallowEval.value else null;
  isDerivationValue = shallowValue != null && builtins.isAttrs shallowValue && (shallowValue ? type)
    && shallowValue.type == "derivation";
  isDerivationList = shallowValue != null && builtins.isList shallowValue
    && builtins.all (item: builtins.isAttrs item && (item ? type) && item.type == "derivation") shallowValue;
  forced =
    if !shallowEval.success then {{ success = false; value = null; }}
    else if isDerivationValue || isDerivationList then {{ success = true; value = shallowValue; }}
    else builtins.tryEval (builtins.deepSeq shallowValue shallowValue);
  valueRepr =
    if !valR.found then {{ kind = "unavailable"; json = ""; reason = "option_not_declared"; }}
    else if !forced.success then
        (if builtins.length defs >= 2
         then {{ kind = "unavailable"; json = ""; reason = "conflicting_definitions"; }}
         else {{ kind = "unavailable"; json = ""; reason = "evaluation_failed"; }})
      else valRepr forced.value;
  originAvailable = optPresent && ((optR.value ? definitionsWithLocations) || (optR.value ? definitions));
  declarations = if optPresent then declarationFiles optR.value else [ ];
in {{
  present = optPresent;
  descriptor = if optPresent then descriptorFor optR.value else null;
  declarations = declarations;
  value = valueRepr;
  defined = if isValueQuery then valR.found else builtins.length defs > 0;
  valueExists = valR.found;
  definitions = map defJson defs;
  originAvailable = originAvailable;
  effectivePriority =
    if optPresent && optR.value ? highestPrio && builtins.isInt optR.value.highestPrio
    then optR.value.highestPrio
    else null;
}}"#
    )
}

fn inventory_lambda(under: Option<&OptionPath>) -> String {
    let prefix_segments = match under {
        Some(path) => nix_path_list(path.segments()),
        None => "[ ]".to_string(),
    };
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  prefix = {prefix_segments};
  optR = lookup (cfg.options or {{}}) prefix;
  underValue = if optR.found then optR.value else null;
  walk = set: p:
    if !builtins.isAttrs set then [ ]
    else builtins.concatMap (name:
      if builtins.substring 0 1 name == "_" then [ ]
      else let v = builtins.getAttr name set; in
        if isOption v then [ {{ path = p ++ [ name ]; descriptor = descriptorFor v; }} ]
        else if builtins.isAttrs v then walk v (p ++ [ name ])
        else [ ]) (builtins.attrNames set);
in
  if !optR.found then [ ]
  else if isOption underValue then [ {{ path = prefix; descriptor = descriptorFor underValue; }} ]
  else walk underValue prefix"#
    )
}

fn module_graph_lambda(modules: &[ModuleRef], source_path: &str) -> String {
    let requested = serde_json::to_string(
        &modules
            .iter()
            .map(|module| {
                serde_json::json!({
                    "kind": module.kind.as_str(),
                    "path": module.path,
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let requested_json = quote_nix_string(&requested);
    let source_json = quote_nix_string(source_path);
    format!(
        r#"cfg: let
  requested = builtins.fromJSON {requested_json};
  graph = cfg.graph or [ ];
  flatten = nodes: builtins.concatMap (node: [ node ] ++ flatten (node.imports or [ ])) nodes;
  allNodes = flatten graph;
  hasSuffix = suffix: text:
    let sl = builtins.stringLength suffix; tl = builtins.stringLength text; in
    tl >= sl && builtins.substring (tl - sl) sl text == suffix;
  loaderNodes = builtins.filter (node: hasSuffix "/nod/loader.nix" (node.key or "")) allNodes;
  loaderRoot = if loaderNodes == [ ] then null else
    let key = (builtins.head loaderNodes).key or ""; in
    builtins.substring 0 (builtins.stringLength key - 15) key;
  roots = [ {source_json} ] ++ (if loaderRoot == null then [ ] else [ loaderRoot ]);
  stripRoot = file:
    let candidates = builtins.filter (root:
      root != null && root != ""
      && builtins.stringLength file >= builtins.stringLength root
      && builtins.substring 0 (builtins.stringLength root) file == root) roots;
    in if candidates == [ ] then file else
      let root = builtins.head candidates; in
      builtins.substring (builtins.stringLength root + 1) (builtins.stringLength file) file;
  nodeFiles = node:
    [ (stripRoot (node.file or "")) ]
    ++ builtins.concatMap nodeFiles (node.imports or [ ]);
  matchesFor = ref:
    let path = ref.path; in
    if ref.kind == "repo_path" then
      let exactKeys = map (root: root + "/" + path) roots;
          exact = builtins.filter (node: builtins.elem (node.key or "") exactKeys) allNodes;
          suffixMatches = builtins.filter (node: hasSuffix ("/" + path) (node.key or "")) allNodes;
      in if exact != [ ] then exact else suffixMatches
    else
      let exact = builtins.filter (node: (node.key or "") == path) allNodes;
          suffixMatches = builtins.filter (node: hasSuffix ("/" + path) (node.key or "")) allNodes;
      in if exact != [ ] then exact else suffixMatches;
  entryFor = ref:
    let found = matchesFor ref;
        disabled = builtins.any (node: node.disabled or false) found;
        rawFiles = builtins.concatMap (node:
          if node.disabled or false then nodeFiles node else [ ]) found;
        uniqueFiles = builtins.attrNames (builtins.listToAttrs (map (file: {{ name = file; value = true; }}) rawFiles));
        fallbackKey = if ref.kind == "repo_path" then (builtins.head roots) + "/" + ref.path else ref.path;
    in {{
      module = ref;
      key = if found == [ ] then fallbackKey else (builtins.head found).key or fallbackKey;
      present = found != [ ];
      disabled = disabled;
      files = uniqueFiles;
    }};
in map entryFor requested"#
    )
}

fn option_paths_lambda() -> String {
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  optR = lookup (cfg.options or {{}}) [ ];
  underValue = if optR.found then optR.value else null;
  walk = set: p:
    if !builtins.isAttrs set then [ ]
    else builtins.concatMap (name:
      if builtins.substring 0 1 name == "_" then [ ]
      else let v = builtins.getAttr name set; in
        if isOption v then [ (p ++ [ name ]) ]
        else if builtins.isAttrs v then walk v (p ++ [ name ])
        else [ ]) (builtins.attrNames set);
in if !optR.found then [ ] else if isOption underValue then [ [ ] ] else walk underValue [ ]"#
    )
}

fn package_value_lambda(
    path: &OptionPath,
    expected_attrs: &[Vec<String>],
    expected_is_list: bool,
) -> String {
    let path_segments = nix_path_list(path.segments());
    let expected_json = quote_nix_string(
        &serde_json::to_string(expected_attrs).unwrap_or_else(|_| "[]".to_string()),
    );
    let list_literal = if expected_is_list { "true" } else { "false" };
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  path = {path_segments};
  expectedAttrs = builtins.fromJSON {expected_json};
  expectedIsList = {list_literal};
  valR = lookup (cfg.config or {{}}) path;
  present = valR.found;
  value = if valR.found then valR.value else null;
  valueEval = if valR.found then builtins.tryEval valR.value else {{ success = false; value = null; }};
  safeValue = if valueEval.success then valueEval.value else null;
  drvPathOf = v:
    let r = builtins.tryEval (
      if builtins.isAttrs v && (v ? type) && v.type == "derivation" then v.drvPath else null
    ); in
    if r.success then r.value else null;
  isList = present && safeValue != null && builtins.isList safeValue;
  effectivePaths =
    if !present || safeValue == null then [ ]
    else if builtins.isList safeValue then
      builtins.concatMap (item: let p = drvPathOf item; in if p == null then [ ] else [ p ]) safeValue
    else let p = drvPathOf safeValue; in if p == null then [ ] else [ p ];
  pkgsR = lookup (cfg._module or {{}}) [ "args" "pkgs" ];
  pkgsFound = pkgsR.found && builtins.isAttrs pkgsR.value;
  walk = set: segs:
    if segs == [ ] then {{ found = true; value = set; missing = null; }}
    else let seg = builtins.head segs; tail = builtins.tail segs; in
      if builtins.isAttrs set && builtins.hasAttr seg set
      then walk (builtins.getAttr seg set) tail
      else {{ found = false; value = null; missing = seg; }};
  resolveOne = attr:
    let r = if pkgsFound then walk pkgsR.value attr else {{ found = false; value = null; missing = null; }}; in
    if !pkgsFound then {{ ok = false; error = "unavailable"; path = null; }}
    else if !r.found then {{ ok = false; error = "missing_attr"; path = null; }}
    else let drv = builtins.tryEval (
      if builtins.isAttrs r.value && (r.value ? type) && r.value.type == "derivation"
      then r.value.drvPath else null
    ); in
      if drv.success && drv.value != null
      then {{ ok = true; error = null; path = drv.value; }}
      else {{ ok = false; error = "not_derivation"; path = null; }};
  expectedResolved = map resolveOne expectedAttrs;
  expectedFailed = builtins.filter (entry: !entry.ok) expectedResolved;
  expectedError = if expectedFailed == [] then null else (builtins.head expectedFailed).error;
  expectedPaths = map (entry: entry.path) expectedResolved;
in {{
  present = present;
  isList = isList;
  expectedIsList = expectedIsList;
  drvPaths = effectivePaths;
  expectedDrvPaths = if expectedError == null then expectedPaths else [ ];
  expectedError = expectedError;
}}"#
    )
}

fn expected_package_attrs(
    source_path: &Path,
    intents_dir: &str,
    system: &str,
    path: &OptionPath,
) -> (bool, Vec<Vec<String>>) {
    let dir = source_path.join(intents_dir.trim_matches('/'));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (false, Vec::new());
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".json") && !name.starts_with('.'))
        .collect();
    names.sort();
    let mut scalar: Option<Vec<String>> = None;
    let mut list: Vec<Vec<String>> = Vec::new();
    for name in names {
        let Ok(raw) = std::fs::read_to_string(dir.join(&name)) else {
            continue;
        };
        let Ok(document) = IntentDocument::from_json_str(&raw) else {
            continue;
        };
        if !document.scope.systems.iter().any(|name| name == system) {
            continue;
        }
        if document.path.as_ref() != Some(path) {
            continue;
        }
        let Some(value) = document.value.as_ref() else {
            continue;
        };
        let Some(package) = value.package_data() else {
            continue;
        };
        match document.op {
            IntentOp::Set | IntentOp::Override => {
                if let Some(attr) = package.attrs().first() {
                    scalar = Some(attr.clone());
                }
            }
            IntentOp::Add => {
                list.extend(package.attrs().iter().cloned());
            }
            IntentOp::ExcludeModule => {}
        }
    }
    if let Some(attr) = scalar {
        (false, vec![attr])
    } else {
        (true, list)
    }
}

/// Internal helper used by tests to obtain capability metadata.
pub fn nixos_capabilities() -> SurfaceCapabilities {
    SurfaceCapabilities {
        base_view: true,
        structural_marker: true,
        per_instance_origin: false,
        structured_types: true,
        hidden_systems: false,
    }
}

/// Parses a `nix --version` string into `(flavour, version)`.
pub fn parse_nix_version(text: &str) -> (String, String) {
    let text = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let version = text
        .split_whitespace()
        .last()
        .unwrap_or("unknown")
        .to_string();
    let flavour = if text.contains("Lix") {
        "lix".to_string()
    } else if text.contains("Nix") {
        "cppnix".to_string()
    } else {
        "unknown".to_string()
    };
    (flavour, version)
}

/// Collects unsupported surface labels from a flake show document.
pub fn unsupported_surface_labels(root: &serde_json::Map<String, Value>) -> BTreeSet<String> {
    const FAMILIES: [&str; 15] = [
        "homeConfigurations",
        "darwinConfigurations",
        "devShells",
        "packages",
        "apps",
        "checks",
        "formats",
        "templates",
        "images",
        "containers",
        "overlays",
        "nixosModules",
        "homeModules",
        "darwinModules",
        "legacyPackages",
    ];
    FAMILIES
        .iter()
        .filter(|key| root.contains_key(**key))
        .map(|key| key.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_string_quoting_escapes_specials() {
        assert_eq!(quote_nix_string("alpha"), "\"alpha\"");
        assert_eq!(quote_nix_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_nix_string("a${b}"), "\"a\\${b}\"");
        assert_eq!(quote_nix_string("a\\b"), "\"a\\\\b\"");
    }

    #[test]
    fn marker_and_option_lambdas_embed_escaped_segments() {
        let marker = marker_lambda();
        assert!(marker.contains("nod"));
        let path = OptionPath::new(vec!["a\"b".to_string(), "c".to_string()]).unwrap();
        let lambda = option_lambda(&path, None, false);
        assert!(lambda.contains("\"a\\\"b\" \"c\""));
        assert!(lambda.contains("--") || true);
        assert!(lambda.contains("definitionsWithLocations"));
        assert!(lambda.contains("highestPrio"));
        let value = ValuePath::new(path.clone(), vec!["k".to_string()]).unwrap();
        let lambda = option_lambda(&value.option, Some(&value), true);
        assert!(lambda.contains("\"a\\\"b\" \"c\" \"k\""));
        let inventory = inventory_lambda(Some(&value.option));
        assert!(inventory.contains("builtins.concatMap"));
        assert!(loader_info_lambda().contains("nod"));
        assert!(admissibility_lambda(
            &path,
            IntentOp::Set,
            &IntentValue::literal(serde_json::json!(true))
        )
        .contains("highestPrio"));
        assert!(closure_lambda(true).contains("failedAssertions"));
        assert!(with_base_view("cfg: { }".into(), true).contains("extendModules"));
        assert_eq!(with_base_view("cfg: { }".into(), false), "cfg: { }");
        assert!(nixos_capabilities().base_view);
    }

    #[test]
    fn flake_show_parser_discovers_sorted_systems_and_surfaces() {
        let value = serde_json::json!({
            "nixosConfigurations": {
                "beta": {"type": "nixos-configuration"},
                "alpha": {"type": "nixos-configuration"}
            },
            "homeConfigurations": {"u": {"type": "home-manager-configuration"}},
            "devShells": {"x86_64-linux": {"default": {"type": "derivation"}}}
        });
        let (systems, unsupported) = parse_flake_show(value).unwrap();
        assert_eq!(systems.len(), 2);
        assert_eq!(systems[0].name, "alpha");
        assert_eq!(systems[0].surface_id, "nixos");
        assert!(unsupported.contains(&"homeConfigurations".to_string()));
        assert!(unsupported.contains(&"devShells".to_string()));
    }

    #[test]
    fn tail_truncation_marks_flag_and_keeps_boundary() {
        let (text, truncated) = truncate_tail_flag("abcdef", 3);
        assert!(truncated);
        assert_eq!(text, "def");
        let (text, truncated) = truncate_tail_flag("abc", 10);
        assert!(!truncated);
        assert_eq!(text, "abc");
    }

    #[test]
    fn nix_version_parser_detects_flavour_and_version() {
        let (flavour, version) = parse_nix_version("nix (Lix, like Nix) 2.95.4");
        assert_eq!(flavour, "lix");
        assert_eq!(version, "2.95.4");
        let (flavour, version) = parse_nix_version("nix (Nix) 2.24.0");
        assert_eq!(flavour, "cppnix");
        assert_eq!(version, "2.24.0");
    }
    #[test]
    fn definition_index_lambda_golden_is_metadata_only() {
        let lambda = definition_index_lambda(None);
        assert!(lambda.contains("maxOptions = 25000;"));
        assert!(lambda.contains("only = null;"));
        assert!(lambda.contains("builtins.deepSeq [ p count filesTotal files declarations ]"));
        assert!(lambda.contains("definitionsWithLocations"));
        assert!(lambda.contains("declarationFiles opt"));
        assert!(lambda.contains("skippedInternal = walked.skip"));
        assert!(lambda.contains("truncated = scanned > maxOptions"));
        assert!(lambda.contains("filesTotal"));
        assert!(lambda.contains("handleOption"));
        assert!(!lambda.contains(".value"));
        assert!(!lambda.contains("apply"));
        assert!(!lambda.contains("default"));
        let scoped = definition_index_lambda(Some("services \"quoted\" ${x}"));
        assert!(scoped.contains("only = \"services \\\"quoted\\\" \\${x}\";"));
    }

    #[test]
    fn option_values_lambda_golden_bounds_and_paths() {
        let paths = vec![
            OptionPath::new(vec!["a".into(), "b".into()]).unwrap(),
            OptionPath::new(vec!["c".into()]).unwrap(),
        ];
        let bounds = OptionValueBounds::default();
        let lambda = option_values_lambda(&paths, &bounds);
        assert!(lambda.contains("maxDepth = 4;"));
        assert!(lambda.contains("maxItems = 64;"));
        assert!(lambda.contains("maxString = 1024;"));
        assert!(
            lambda.contains("paths = builtins.fromJSON \"[[\\\"a\\\",\\\"b\\\"],[\\\"c\\\"]]\";")
        );
        assert!(lambda.contains("\"$nod\" = \"truncated_string\""));
        assert!(lambda.contains("\"$nod\" = \"derivation\""));
        assert!(lambda.contains("\"$nod\" = \"function\""));
        assert!(lambda.contains("\"$nod\" = \"depth_truncated\""));
        assert!(lambda.contains("\"$nod\" = \"items_truncated\""));
        assert!(lambda.contains("builtins.tryEval"));
        assert!(lambda.contains("builtins.seq json"));
        assert!(lambda.contains("lookup (cfg.config or { }) path"));
        assert!(lambda.contains("\"option_not_declared\""));
        assert!(lambda.contains("\"evaluation_failed\""));
    }

    #[test]
    fn view_eval_lambda_composes_base_view_and_rendered_extension() {
        let frozen = "# nod frozen module\n{ system, ... }:\n{ lib, ... }:\n{ imports = [ ]; }\n";
        let lambda = view_eval_lambda("cfg: { }".to_string(), false, Some(frozen), "a\"b${c}");
        assert!(lambda.contains(frozen));
        assert!(lambda.contains("system = \"a\\\"b\\${c}\""));
        assert!(lambda.contains("base.extendModules"));
        assert!(lambda.contains("((\n# nod frozen module"));
        let base = view_eval_lambda("cfg: { }".to_string(), true, None, "alpha");
        assert!(base.contains("nodIntentsBaseView"));
        assert!(base.contains("extendModules"));
        let combined = view_eval_lambda("cfg: { }".to_string(), true, Some(frozen), "alpha");
        assert!(combined.contains("nodIntentsBaseView"));
        assert!(combined.contains("base.extendModules"));
        assert!(combined.contains(frozen));
    }

    #[test]
    fn snapshot_file_normalization_marks_external_and_repo_files() {
        let root = Path::new("/tmp/repo");
        let snapshot = Path::new("/nix/store/abc-source");
        assert_eq!(
            normalize_snapshot_file("/tmp/repo/modules/a.nix", root, snapshot).as_deref(),
            Some("modules/a.nix")
        );
        assert_eq!(
            normalize_snapshot_file("/nix/store/abc-source/modules/a.nix", root, snapshot)
                .as_deref(),
            Some("modules/a.nix")
        );
        assert_eq!(
            normalize_snapshot_file(
                "/nix/store/xyz123-nixpkgs/nixos/modules/system.nix",
                root,
                snapshot
            )
            .as_deref(),
            Some("<external>/nixos/modules/system.nix")
        );
        assert_eq!(
            normalize_snapshot_file("/nix/store/xyz123-nixpkgs.nix", root, snapshot).as_deref(),
            Some("<external>")
        );
        assert_eq!(normalize_snapshot_file("", root, snapshot), None);
    }

    #[test]
    fn files_digest_normalization_is_equal_across_source_roots() {
        let a_files = vec!["/tmp/repo/modules/a.nix", "/tmp/repo/flake.nix"];
        let b_files = vec![
            "/nix/store/hash-source/flake.nix",
            "/nix/store/hash-source/modules/a.nix",
        ];
        let normalize = |files: &[&str], root: &Path, snapshot: &Path| -> Vec<String> {
            let mut normalized: Vec<String> = files
                .iter()
                .filter_map(|file| normalize_snapshot_file(file, root, snapshot))
                .collect();
            normalized.sort();
            normalized.dedup();
            normalized
        };
        let a = normalize(
            &a_files,
            Path::new("/tmp/repo"),
            Path::new("/nix/store/hash-source"),
        );
        let b = normalize(
            &b_files,
            Path::new("/tmp/other"),
            Path::new("/nix/store/hash-source"),
        );
        assert_eq!(a, vec!["flake.nix", "modules/a.nix"]);
        assert_eq!(a, b);
        assert_eq!(files_digest_hex(&a), files_digest_hex(&b));
        assert_ne!(
            files_digest_hex(&a),
            files_digest_hex(&["flake.nix".to_string()])
        );
    }

    #[test]
    fn repo_option_index_lambda_filters_by_source_root() {
        let index = repo_option_index_lambda("/tmp/repo");
        assert!(index.contains("(len >= n && builtins.substring 0 n f == rootPrefix)"));
        assert!(index.contains("builtins.substring 0 1 f != \"/\""));
        assert!(index.contains("builtins.substring 0 10 f != \"<external>\""));
    }
}
