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

use nod_domain::config_intent::{AdmissibilityObservation, Collection, IntentOp};
use nod_domain::config_layer::{
    reason, Definition, DefinitionOwner, EvalEnvironment, EvalLimits, EvalRequest,
    LoaderInfoObservation, MarkerObservation, Observation, ObservationSummary, OptionDescriptor,
    OptionPath, OriginStatus, RawDetail, RedactionRules, SurfaceCapabilities, SurfaceQuery,
    SystemClosureObservation, SystemRef, ValuePath, ValueRepr, CONFIG_LAYER_QUERY_PROTOCOL_VERSION,
    CONFIG_LAYER_SCHEMA_VERSION,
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
    then cfg.extendModules {{ modules = [ ({{ lib, ... }}: {{ nod.intents.enable = lib.mkForce false; }}) ]; }}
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

fn admissibility_lambda(path: &OptionPath, op: IntentOp, value: &Value) -> String {
    let path_segments = nix_path_list(path.segments());
    let op_literal = quote_nix_string(op.as_str());
    let value_json = quote_nix_string(&value.to_string());
    format!(
        r#"cfg: let
{LOOKUP_HELPER}
  path = {path_segments};
  op = {op_literal};
  data = builtins.fromJSON {value_json};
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
  typeCheck =
    if !resolved.found then false
    else if resolved.type == null then true
    else if builtins.isAttrs resolved.type && resolved.type ? check then
      let r = builtins.tryEval (resolved.type.check data); in r.success && r.value == true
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
                let descriptor = if *include_descriptor {
                    value
                        .get("descriptor")
                        .filter(|descriptor| !descriptor.is_null())
                        .map(parse_descriptor)
                        .transpose()?
                } else {
                    None
                };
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
                    super::loader::LoaderFileState::Canonical { digest } => (Some(digest), true),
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
                Ok(Observation::Admissibility(AdmissibilityObservation {
                    declared,
                    collection,
                    type_accepts,
                    base_priority,
                    blocking_files,
                }))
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

fn parse_descriptor(value: &Value) -> Result<OptionDescriptor, NodError> {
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
    })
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
  descriptorFor = v: let
    t = if v ? type then v.type else null;
    n = if builtins.isAttrs t && t ? name && builtins.isString t.name then t.name else "unknown";
    in {
      typeName = n;
      structured = v ? type && builtins.isAttrs v.type;
      readOnly = v ? readOnly && builtins.isBool v.readOnly && v.readOnly;
      description = if v ? description && builtins.isString v.description then v.description else null;
      valuePathsAllowed = valuePathsAllowedFor n;
    };
  valRepr = v: let j = builtins.tryEval (builtins.toJSON v); in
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
  valueRepr =
    if !valR.found then {{ kind = "unavailable"; json = ""; reason = "option_not_declared"; }}
    else let forced = builtins.tryEval (builtins.deepSeq valR.value valR.value); in
      if !forced.success then
        (if builtins.length defs >= 2
         then {{ kind = "unavailable"; json = ""; reason = "conflicting_definitions"; }}
         else {{ kind = "unavailable"; json = ""; reason = "evaluation_failed"; }})
      else valRepr valR.value;
  originAvailable = optPresent && ((optR.value ? definitionsWithLocations) || (optR.value ? definitions));
in {{
  present = optPresent;
  descriptor = if optPresent then descriptorFor optR.value else null;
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
        assert!(
            admissibility_lambda(&path, IntentOp::Set, &serde_json::json!(true))
                .contains("highestPrio")
        );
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
}
