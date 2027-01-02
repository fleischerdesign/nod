//! Pure configuration-layer types, state derivation, proof aggregation and
//! redaction helpers for the read-only CFG-2 slice (spec §17).
//!
//! This module contains no I/O, no subprocess calls and no Nix syntax or
//! framework/option names. Surface adapters translate typed queries into
//! evaluator-specific operations and return typed observations; the domain
//! derives states, changes and proof results from those observations.

use std::borrow::Cow;
use std::collections::BTreeSet;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canonical::canonical_json;
use crate::config_intent::{
    AdmissibilityObservation, ClosureAttribution, DriftFinding, IntentOp, IntentValue, ModuleRef,
};
use crate::errors::NodError;
use crate::gitops::SourceSnapshot;

/// Schema version of the configuration-layer queries and reports.
pub const CONFIG_LAYER_SCHEMA_VERSION: u32 = 1;
/// Query protocol version supported by the CFG-2 adapters.
pub const CONFIG_LAYER_QUERY_PROTOCOL_VERSION: u32 = 1;
/// Default per-subprocess evaluation timeout in seconds.
pub const DEFAULT_QUERY_TIMEOUT_SECS: u64 = 120;
/// Default total operation timeout in seconds.
pub const DEFAULT_TOTAL_TIMEOUT_SECS: u64 = 600;
/// Default closure query timeout (I3/level 4) in seconds.
pub const DEFAULT_CLOSURE_TIMEOUT_SECS: u64 = 300;
/// Default evaluator concurrency limit.
pub const DEFAULT_CONCURRENCY: u32 = 2;
/// Default bounded raw detail cap in bytes.
pub const DEFAULT_RAW_MAX_BYTES: u64 = 16_384;
/// CFG-4d definition index option cap (F20).
pub const MAX_DEFINITION_INDEX_OPTIONS: usize = 25_000;
/// CFG-4d definition index output cap (F20, 32 MiB).
pub const MAX_DEFINITION_INDEX_OUTPUT_BYTES: u64 = 32 * 1024 * 1024;
/// CFG-4d batched option value path cap (F22).
pub const MAX_OPTION_VALUES_PATHS: usize = 256;
/// CFG-4d batched option value evaluator-call cap (F22).
pub const MAX_OPTION_VALUES_EVALUATIONS: u32 = 24;

/// Stable reason codes used in proof results and derived states.
pub mod reason {
    /// Base revision evaluation failed for a system.
    pub const BASE_EVALUATION_FAILED: &str = "base_evaluation_failed";
    /// Candidate evaluation failed for a system.
    pub const CANDIDATE_EVALUATION_FAILED: &str = "candidate_evaluation_failed";
    /// Reserved for future change-requiring operations.
    pub const BASE_EQUAL: &str = "base_equal";
    /// Structural marker option is not present.
    pub const NO_ANCHOR: &str = "no_anchor";
    /// No explicit `--on` scope was supplied.
    pub const NO_EXPLICIT_SCOPE: &str = "no_explicit_scope";
    /// Full intent/loader schema validation is deferred (CFG-4).
    pub const INTENT_SCHEMA_DEFERRED: &str = "intent_schema_deferred";
    /// Structural marker ids do not match the scanned intent ids.
    pub const MARKER_MISMATCH: &str = "marker_mismatch";
    /// Structural marker option exists with an invalid shape.
    pub const MARKER_INVALID: &str = "marker_invalid";
    /// Minimal intent scan failed to parse intent data.
    pub const INTENT_PARSE_FAILED: &str = "intent_parse_failed";
    /// Evaluation requires impure mode.
    pub const IMPURE: &str = "impure";
    /// Import-from-derivation is required but disabled.
    pub const IFD_UNAVAILABLE: &str = "ifd_unavailable";
    /// Evaluator flavour/features are incompatible.
    pub const EVALUATOR_INCOMPATIBLE: &str = "evaluator_incompatible";
    /// Evaluation or operation deadline elapsed.
    pub const TIMEOUT: &str = "timeout";
    /// Required definition origin metadata is unavailable.
    pub const ORIGIN_UNAVAILABLE: &str = "origin_unavailable";
    /// Effective nod definitions cannot be verified without a base view.
    pub const HAND_UNDER_OVERRIDE_UNVERIFIED: &str = "hand_under_override_unverified";
    /// Requested option is not declared on a system.
    pub const OPTION_NOT_DECLARED: &str = "option_not_declared";
    /// Value cannot be serialized to JSON.
    pub const UNSERIALIZABLE: &str = "unserializable";
    /// Definitions conflict at the same winning priority.
    pub const CONFLICTING_DEFINITIONS: &str = "conflicting_definitions";
    /// Structured type/shape probe reported a mismatch.
    pub const INVALID_TYPE: &str = "invalid_type";
    /// Closure isolation proof is deferred.
    pub const DEFERRED_CLOSURE_PROOF: &str = "deferred_cfg4_closure_proof";
    /// Full-system proof is deferred.
    pub const LEVEL4_DEFERRED: &str = "level4_deferred";
    /// Raw output/value could not be redacted.
    pub const REDACTION_UNAVAILABLE: &str = "redaction_unavailable";
    /// A paired base is required for a state in candidate-only explain.
    pub const BASE_REQUIRED: &str = "base_required";
    /// Vendored loader file differs from the embedded loader v1 digest.
    pub const LOADER_MODIFIED: &str = "loader_modified";
    /// Anchor system name differs from the discovered system name.
    pub const ANCHOR_SYSTEM_MISMATCH: &str = "anchor_system_mismatch";
    /// Loader is present but its version/options are unrecognized.
    pub const LOADER_UNRECOGNIZED: &str = "loader_unrecognized";
    /// An add intent dropped base list elements or attr keys.
    pub const ADD_DROPPED_BASE_ELEMENTS: &str = "add_dropped_base_elements";
    /// An out-of-scope system applied a non-empty marker.
    pub const OUT_OF_SCOPE_INTENT_EFFECT: &str = "out_of_scope_intent_effect";
    /// No discovered systems are out of scope for I2/I3.
    pub const NO_OUT_OF_SCOPE_SYSTEMS: &str = "no_out_of_scope_systems";
    /// A NixOS/system assertion failed at level 4.
    pub const ASSERTION_FAILED: &str = "assertion_failed";
    /// Toplevel/closure evaluation failed.
    pub const CLOSURE_EVALUATION_FAILED: &str = "closure_evaluation_failed";
    /// In-scope option diff/effects listing is deferred (CFG-3 A18).
    pub const OPTION_DIFF_DEFERRED: &str = "option_diff_deferred";
    /// I3 attribution: candidate differs from base but equals the control.
    pub const SOURCE_COUPLING: &str = "source_coupling";
    /// I3 attribution: out-of-scope change without source coupling.
    pub const CROSS_SYSTEM_REFERENCE: &str = "cross_system_reference";
    /// CFG-4a: anchor missing (or not anchored) on a discovered system.
    pub const ANCHOR_MISSING_ON_SYSTEM: &str = "anchor_missing_on_system";
    /// CFG-4a: an anchor edit changed the closure (warning in verify).
    pub const ANCHOR_EDIT_CHANGED_CLOSURE: &str = "anchor_edit_changed_closure";
    /// CFG-4a: freeze drvPath/assertions differ between P and Q.
    pub const FREEZE_DRV_MISMATCH: &str = "freeze_drv_mismatch";
    /// CFG-4a: systems without intents changed during freeze; source coupling suspected.
    pub const SOURCE_COUPLING_SUSPECTED: &str = "source_coupling_suspected";
    /// CFG-4a: P had tracked changes outside touched paths; proposal not committable.
    pub const WORKTREE_DIRTY_OUTSIDE_TOUCHED: &str = "worktree_dirty_outside_touched";
    /// CFG-4b: an exclude-module intent did not disable the target module.
    pub const EXCLUSION_INEFFECTIVE: &str = "exclusion_ineffective";
    /// CFG-4b: module graph unavailable on the evaluated system.
    pub const MODULE_GRAPH_UNAVAILABLE: &str = "module_graph_unavailable";
    /// CFG-4b: exclusion fallout is non-empty and was not confirmed.
    pub const FALLOUT_UNCONFIRMED: &str = "fallout_unconfirmed";
    /// CFG-4b: selector resolution after write differs from the proposal.
    pub const SELECTOR_RESOLUTION_UNSTABLE: &str = "selector_resolution_unstable";
    /// CFG-4b: snapshot base digest drifted since freeze.
    pub const SNAPSHOT_STALE: &str = "snapshot_stale";
    /// CFG-4b: selector resolution drifted since the intent was written.
    pub const SELECTOR_DRIFT: &str = "selector_drift";
    /// CFG-4b: package level-2 value mismatch.
    pub const PACKAGE_MISMATCH: &str = "package_mismatch";
    /// CFG-4b: package attr did not resolve to a derivation.
    pub const PACKAGE_NOT_DERIVATION: &str = "package_not_derivation";
    /// CFG-4b: loader upgrade changed a toplevel drvPath or assertions.
    pub const UPGRADE_DRV_MISMATCH: &str = "upgrade_drv_mismatch";
    /// CFG-4b: canonical loader v1 repository can be upgraded to v2.
    pub const LOADER_UPGRADE_AVAILABLE: &str = "loader_upgrade_available";
    /// CFG-4b: selector inventory contains hosts-only entries.
    pub const SELECTOR_INVENTORY_ONLY_HOSTS: &str = "selector_inventory_only_hosts";
    /// CFG-4c: derivation graph could not be read from the local store.
    pub const DERIVATION_UNAVAILABLE: &str = "derivation_unavailable";
    /// CFG-4c: derivation traversal or reporting exceeded a bound.
    pub const DERIVATION_DIFF_BOUND_EXCEEDED: &str = "derivation_diff_bound_exceeded";
    /// CFG-4c: closure difference attributed to source-path coupling only.
    pub const SOURCE_COUPLING_ATTRIBUTED: &str = "source_coupling_attributed";
    /// CFG-4c: closure difference attributed to hand-written content.
    pub const HAND_CHANGE: &str = "hand_change";
    /// CFG-4c: closure difference attributed to an unintended intent effect.
    pub const UNINTENDED_EFFECT: &str = "unintended_effect";
    /// CFG-4c: cross-system reference was not accepted by the operator.
    pub const CROSS_SYSTEM_UNACCEPTED: &str = "cross_system_unaccepted";
    /// CFG-4c: drift findings were not accepted by the operator.
    pub const DRIFT_UNACCEPTED: &str = "drift_unaccepted";
    /// CFG-4c: adopt equivalence gate failed or was not provable.
    pub const ADOPT_NOT_EQUIVALENT: &str = "adopt_not_equivalent";
    /// CFG-4c: release equivalence gate failed.
    pub const RELEASE_NOT_EQUIVALENT: &str = "release_not_equivalent";
    /// CFG-4c: release ownership did not move to the intent.
    pub const RELEASE_OWNERSHIP_NOT_MOVED: &str = "release_ownership_not_moved";
    /// CFG-4c: release patch changed unclaimed systems.
    pub const RELEASE_AFFECTS_UNCLAIMED_SYSTEMS: &str = "release_affects_unclaimed_systems";
    /// CFG-4c: detach equivalence gate failed.
    pub const DETACH_NOT_EQUIVALENT: &str = "detach_not_equivalent";
    /// CFG-4c: detach ownership did not move to hand Nix.
    pub const DETACH_OWNERSHIP_NOT_MOVED: &str = "detach_ownership_not_moved";
    /// CFG-4c: no rollout baseline existed to verify the gate base against.
    pub const BASE_UNVERIFIED: &str = "base_unverified";
    /// CFG-4d: full-depth option diff/brings was not requested.
    pub const OPTION_DIFF_NOT_REQUESTED: &str = "option_diff_not_requested";
    /// CFG-4d: brings covers definition-bearing options only.
    pub const BRINGS_DEFINITION_BEARING_ONLY: &str = "brings_definition_bearing_only";
    /// CFG-4d: option definition index had failed namespaces.
    pub const DEFINITION_INDEX_INCOMPLETE: &str = "definition_index_incomplete";
    /// CFG-4d: option definition index exceeded its option/output bound.
    pub const DEFINITION_INDEX_BOUND_EXCEEDED: &str = "definition_index_bound_exceeded";
    /// CFG-4d: option definition index query unavailable/failed (for example
    /// IFD on the evaluated host).
    pub const DEFINITION_INDEX_UNAVAILABLE: &str = "definition_index_unavailable";
    /// CFG-4d: brings candidate selection exceeded the 256-listed budget.
    pub const BRINGS_VALUE_BUDGET_EXCEEDED: &str = "brings_value_budget_exceeded";
    /// CFG-4d: batched option value query incomplete (aborted path).
    pub const OPTION_VALUES_INCOMPLETE: &str = "option_values_incomplete";
    /// CFG-4d: batched option value query exceeded its output bound.
    pub const OPTION_VALUES_BOUND_EXCEEDED: &str = "option_values_bound_exceeded";
    /// CFG-4d: alternative candidate value was unavailable/aborted.
    pub const ALTERNATIVE_VALUE_UNAVAILABLE: &str = "alternative_value_unavailable";
    /// CFG-4d: value-only changes without metadata changes are not listed.
    pub const BRINGS_VALUE_ONLY_CHANGES_NOT_LISTED: &str = "brings_value_only_changes_not_listed";
    /// CFG-4d: source-coupling counter covers fetched candidates only.
    pub const BRINGS_SOURCE_COUPLING_FETCHED_ONLY: &str = "brings_source_coupling_fetched_only";
    /// CFG-4d: no intent changed between the compared intent sets.
    pub const NO_INTENT_CHANGE: &str = "no_intent_change";
    /// CFG-4d: alternative counterfactual was refused by admissibility or
    /// secret scan and dropped.
    pub const ALTERNATIVE_NOT_ADMISSIBLE: &str = "alternative_not_admissible";
    /// CFG-4d: alternative value cannot be represented as a JSON literal.
    pub const ALTERNATIVE_VALUE_UNREPRESENTABLE: &str = "alternative_value_unrepresentable";
    /// CFG-4d: out-of-scope effects of an alternative were not computed.
    pub const ALTERNATIVE_OUT_OF_SCOPE_NOT_EVALUATED: &str =
        "alternative_out_of_scope_not_evaluated";
}

/// Validated non-empty option path (segments).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OptionPath(Vec<String>);

impl OptionPath {
    /// Validates and builds an option path.
    ///
    /// Rejects an empty path and empty/whitespace-only segments.
    pub fn new(segments: impl IntoIterator<Item = String>) -> Result<Self, NodError> {
        let segments: Vec<String> = segments.into_iter().collect();
        if segments.is_empty() {
            return Err(NodError::config_layer(
                "config.invalid_path",
                "option path must have at least one segment",
            ));
        }
        for segment in &segments {
            if segment.trim().is_empty() {
                return Err(NodError::config_layer(
                    "config.invalid_path",
                    "option path segments must not be empty or whitespace-only",
                ));
            }
        }
        Ok(Self(segments))
    }

    /// Builds a path from already-validated segments (internal reports/tests).
    pub fn from_validated(segments: Vec<String>) -> Self {
        Self(segments)
    }

    /// The path segments.
    pub fn segments(&self) -> &[String] {
        &self.0
    }

    /// Segment count.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the path has no segments (never true for a valid path).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Appends a segment, returning a new path.
    pub fn with_segment(&self, segment: impl Into<String>) -> Self {
        let mut next = self.0.clone();
        next.push(segment.into());
        Self(next)
    }

    /// Truncates to `len` segments (at least one).
    pub fn prefix(&self, len: usize) -> Option<Self> {
        if len == 0 || len > self.0.len() {
            return None;
        }
        Some(Self(self.0[..len].to_vec()))
    }

    /// Dotted rendering for human output (segments needing quoting are
    /// JSON-quoted).
    pub fn display_dotted(&self) -> String {
        self.0
            .iter()
            .map(|segment| format_segment(segment))
            .collect::<Vec<_>>()
            .join(".")
    }
}

fn format_segment(segment: &str) -> String {
    if !segment.is_empty()
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\'' | '@'))
    {
        return segment.to_string();
    }
    serde_json::to_string(segment).unwrap_or_else(|_| format!("\"{segment}\""))
}

impl Serialize for OptionPath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for OptionPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let segments = Vec::<String>::deserialize(deserializer)?;
        OptionPath::new(segments).map_err(de::Error::custom)
    }
}

impl JsonSchema for OptionPath {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "OptionPath".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::OptionPath").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "array",
            "items": { "type": "string" },
            "minItems": 1,
            "description": "Non-empty option path segments."
        })
    }
}

/// Validated non-empty value path below a freeform/`attrsOf` leaf.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct ValuePath {
    /// Declared option path.
    pub option: OptionPath,
    /// Non-empty subpath below the declared leaf.
    pub below: Vec<String>,
}

impl ValuePath {
    /// Validates and builds a value path.
    pub fn new(option: OptionPath, below: Vec<String>) -> Result<Self, NodError> {
        if below.is_empty() || below.iter().any(|segment| segment.trim().is_empty()) {
            return Err(NodError::config_layer(
                "config.invalid_path",
                "value path below an option must have non-empty segments",
            ));
        }
        Ok(Self { option, below })
    }
}

/// Serialized configuration path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigPath {
    /// `option` or `value`.
    pub kind: ConfigPathKind,
    /// Declared option segments.
    pub option: OptionPath,
    /// Value subpath; empty for an option path.
    #[serde(default)]
    pub below: Vec<String>,
}

/// Kind of configuration path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigPathKind {
    /// Exact declared option path.
    Option,
    /// Value path below a freeform/`attrsOf` leaf.
    Value,
}

impl ConfigPath {
    /// Builds an exact option path.
    pub fn option(path: OptionPath) -> Self {
        Self {
            kind: ConfigPathKind::Option,
            option: path,
            below: Vec::new(),
        }
    }

    /// Builds a value path.
    pub fn value(path: ValuePath) -> Self {
        Self {
            kind: ConfigPathKind::Value,
            option: path.option,
            below: path.below,
        }
    }

    /// Whether this is a value path.
    pub fn is_value_path(&self) -> bool {
        self.kind == ConfigPathKind::Value
    }

    /// Full display path.
    pub fn display_dotted(&self) -> String {
        let mut out = self.option.display_dotted();
        for segment in &self.below {
            out.push('.');
            out.push_str(&format_segment(segment));
        }
        out
    }

    /// Option path when this is an exact option path.
    pub fn exact_option(&self) -> Option<&OptionPath> {
        (self.kind == ConfigPathKind::Option).then_some(&self.option)
    }

    /// Value path when this is a value path.
    pub fn value_path(&self) -> Option<ValuePath> {
        (self.kind == ConfigPathKind::Value).then(|| ValuePath {
            option: self.option.clone(),
            below: self.below.clone(),
        })
    }
}

/// Origin class of the option declarations (CFG-4d F3/F4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeclarationOrigin {
    /// Every declaration file is a repository-relative hand file.
    Repo,
    /// Every declaration file is outside the evaluated repository.
    External,
    /// Declarations mix repository-relative and external files.
    Mixed,
    /// Every repository-side declaration file is on the `NodPath` allowlist.
    Nod,
    /// Declaration files are absent or unknown.
    Unknown,
}

impl DeclarationOrigin {
    /// Stable token.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::External => "external",
            Self::Mixed => "mixed",
            Self::Nod => "nod",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the option is declared in the repository (including the
    /// nod-owned loader/intent allowlist).
    pub fn is_repo_side(self) -> bool {
        matches!(self, Self::Repo | Self::Nod)
    }

    /// Whether the option is declared in a repository hand file only.
    pub fn is_repo(self) -> bool {
        matches!(self, Self::Repo)
    }

    /// Whether the option is external or mixed (a bypass candidate).
    pub fn is_external_or_mixed(self) -> bool {
        matches!(self, Self::External | Self::Mixed)
    }
}

/// Whether a normalized origin path refers to a file outside the repository.
pub fn is_external_origin_file(file: &str) -> bool {
    file == "<external>"
        || file.starts_with("<external>/")
        || file.starts_with('/')
        || file.starts_with("\\")
}

/// Whether a normalized origin path is a repository-relative file.
pub fn is_repo_origin_file(file: &str) -> bool {
    !file.is_empty() && !is_external_origin_file(file)
}

/// Derives the declaration origin from normalized declaration files (CFG-4d
/// F4). `nod` requires every repository-side file to be on the existing
/// `NodPath` allowlist; no option names or conventions are used.
pub fn declaration_origin(files: &[String]) -> DeclarationOrigin {
    let mut has_external = false;
    let mut repo_files: Vec<&String> = Vec::new();
    for file in files {
        let trimmed = file.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_external_origin_file(trimmed) {
            has_external = true;
        } else {
            repo_files.push(file);
        }
    }
    if repo_files.is_empty() {
        return if has_external {
            DeclarationOrigin::External
        } else {
            DeclarationOrigin::Unknown
        };
    }
    if has_external {
        return DeclarationOrigin::Mixed;
    }
    if repo_files
        .iter()
        .all(|file| crate::config_workspace::NodPath::parse(file).is_ok())
    {
        DeclarationOrigin::Nod
    } else {
        DeclarationOrigin::Repo
    }
}

/// Combines per-system declaration origins: an option counts as `repo` only
/// when it is `repo` on every evaluated system.
pub fn declaration_origin_across_systems(origins: &[DeclarationOrigin]) -> DeclarationOrigin {
    if origins.is_empty() {
        return DeclarationOrigin::Unknown;
    }
    if origins
        .iter()
        .all(|origin| *origin == DeclarationOrigin::Repo)
    {
        return DeclarationOrigin::Repo;
    }
    if origins
        .iter()
        .all(|origin| *origin == DeclarationOrigin::Nod)
    {
        return DeclarationOrigin::Nod;
    }
    if origins
        .iter()
        .all(|origin| *origin == DeclarationOrigin::External)
    {
        return DeclarationOrigin::External;
    }
    if origins.iter().all(|origin| origin.is_external_or_mixed()) {
        return DeclarationOrigin::Mixed;
    }
    DeclarationOrigin::Unknown
}

/// Subset of option metadata needed by CFG-2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OptionDescriptor {
    /// Adapter-provided open type token (never interpreted by core).
    pub type_name: String,
    /// Whether structured type metadata is available.
    pub structured: bool,
    /// Whether the option is read-only.
    pub read_only: bool,
    /// Adapter-provided open merge-strategy token.
    pub merge_strategy: String,
    /// Whether changing the option is destructive.
    pub destructive: bool,
    /// Whether the option is privileged.
    pub privileged: bool,
    /// Whether value paths below the option are allowed.
    pub value_paths_allowed: bool,
    /// Untrusted description text (presentation escapes it).
    #[serde(default)]
    pub description: Option<String>,
    /// Declaration origin derived from declaration files (CFG-4d F4).
    #[serde(default)]
    pub declared_in: Option<DeclarationOrigin>,
    /// Sorted unique normalized declaration files, bounded to 8.
    #[serde(default)]
    pub declaration_files: Vec<String>,
}

/// Non-secret or redacted value representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValueRepr {
    /// JSON-serializable value.
    Json {
        /// The JSON value.
        value: Value,
    },
    /// Value cannot be represented as JSON.
    Unserializable {
        /// Optional reason.
        #[serde(default)]
        reason: Option<String>,
    },
    /// Value is a function.
    Function {
        /// Optional reason.
        #[serde(default)]
        reason: Option<String>,
    },
    /// Value is a derivation without a name.
    DerivationWithoutName {
        /// Optional reason.
        #[serde(default)]
        reason: Option<String>,
    },
    /// Value is unavailable or the value probe failed.
    Unavailable {
        /// Optional structured reason token.
        #[serde(default)]
        reason: Option<String>,
    },
    /// Value was redacted before leaving infrastructure.
    Redacted {
        /// Optional redaction reason.
        #[serde(default)]
        reason: Option<String>,
    },
}

impl ValueRepr {
    /// Builds a JSON value representation.
    pub fn json(value: Value) -> Self {
        Self::Json { value }
    }

    /// Builds a redacted representation.
    pub fn redacted(reason: impl Into<String>) -> Self {
        Self::Redacted {
            reason: Some(reason.into()),
        }
    }

    /// Builds an unavailable representation with a structured reason.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: Some(reason.into()),
        }
    }

    /// Returns the JSON value when serializable.
    pub fn json_value(&self) -> Option<&Value> {
        match self {
            Self::Json { value } => Some(value),
            _ => None,
        }
    }

    /// Returns the structured unavailable reason, if any.
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Unavailable { reason } => reason.as_deref(),
            _ => None,
        }
    }

    /// Whether the value representation is non-serializable.
    pub fn is_non_json(&self) -> bool {
        !matches!(self, Self::Json { .. })
    }
}

/// Owner classification of one definition.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DefinitionOwner {
    /// Definition originates inside the configured intents directory.
    Nod,
    /// Definition originates from hand-written Nix.
    Hand,
    /// Origin metadata is unavailable.
    Unknown,
}

/// Definition priority strength.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Strength {
    /// Priority below 100 (force).
    Force,
    /// Priority exactly 100 (normal).
    Normal,
    /// Priority above 100 (default).
    Default,
    /// Priority absent/unknown.
    Unknown,
}

impl Strength {
    /// Classifies a priority value.
    pub fn from_priority(priority: Option<i64>) -> Self {
        match priority {
            Some(value) if value < 100 => Strength::Force,
            Some(100) => Strength::Normal,
            Some(_) => Strength::Default,
            None => Strength::Unknown,
        }
    }
}

/// One definition contributing to an option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Definition {
    /// Repository-relative or normalized origin file.
    #[serde(default)]
    pub file: Option<String>,
    /// Optional module name.
    #[serde(default)]
    pub module: Option<String>,
    /// Nix priority (lower wins).
    #[serde(default)]
    pub priority: Option<i64>,
    /// Priority strength.
    pub strength: Strength,
    /// Owner classification.
    pub owner: DefinitionOwner,
    /// Whether this definition is effective in the winning set.
    pub effective: bool,
    /// Definition value representation, when available.
    #[serde(default)]
    pub value: Option<ValueRepr>,
}

impl Definition {
    /// Creates a definition with strength derived from priority.
    pub fn new(
        file: Option<String>,
        module: Option<String>,
        priority: Option<i64>,
        owner: DefinitionOwner,
        effective: bool,
        value: Option<ValueRepr>,
    ) -> Self {
        Self {
            file,
            module,
            priority,
            strength: Strength::from_priority(priority),
            owner,
            effective,
            value,
        }
    }

    /// Definition-level claim signature used for non-serializable equality.
    pub fn claim_key(
        &self,
    ) -> (
        Option<&str>,
        Option<&str>,
        Option<i64>,
        DefinitionOwner,
        bool,
    ) {
        (
            self.file.as_deref(),
            self.module.as_deref(),
            self.priority,
            self.owner,
            self.effective,
        )
    }
}

/// Origin metadata availability for an observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OriginStatus {
    /// Whether origin metadata is available.
    pub available: bool,
    /// Optional structured reason.
    #[serde(default)]
    pub reason: Option<String>,
    /// Whether origins are per-instance.
    pub per_instance: bool,
}

impl OriginStatus {
    /// Origin metadata available.
    pub fn available(per_instance: bool) -> Self {
        Self {
            available: true,
            reason: None,
            per_instance,
        }
    }

    /// Origin metadata unavailable.
    pub fn unavailable(reason: impl Into<String>, per_instance: bool) -> Self {
        Self {
            available: false,
            reason: Some(reason.into()),
            per_instance,
        }
    }
}

/// Paired observation summary for one option or value path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ObservationSummary {
    /// Whether an effective definition exists (or, for value paths, the path
    /// exists).
    pub defined: bool,
    /// Value representation.
    pub value: ValueRepr,
    /// Definitions for the path.
    #[serde(default)]
    pub definitions: Vec<Definition>,
    /// Effective priority when known.
    #[serde(default)]
    pub effective_priority: Option<i64>,
    /// Origin metadata availability.
    pub origin_status: OriginStatus,
}

/// Domain alias used by state derivation.
pub type ObservedValue = ObservationSummary;

impl ObservationSummary {
    /// An observation with no definitions and an unavailable value.
    pub fn not_declared(reason: impl Into<String>) -> Self {
        Self {
            defined: false,
            value: ValueRepr::unavailable(reason),
            definitions: Vec::new(),
            effective_priority: None,
            origin_status: OriginStatus {
                available: true,
                reason: None,
                per_instance: false,
            },
        }
    }
}

/// Stable proof reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProofReason {
    /// Stable reason code slug.
    pub code: String,
    /// Optional bounded detail (never raw Nix error text as the primary
    /// code).
    #[serde(default)]
    pub detail: Option<String>,
}

impl ProofReason {
    /// Builds a reason without detail.
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            detail: None,
        }
    }

    /// Builds a reason with detail.
    pub fn with_detail(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            detail: Some(detail.into()),
        }
    }
}

/// One proof failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProofFailure {
    /// Stable failure code slug.
    pub code: String,
    /// Bounded detail.
    pub detail: String,
    /// Affected system name when applicable.
    #[serde(default)]
    pub system: Option<String>,
    /// Affected path when applicable.
    #[serde(default)]
    pub path: Option<ConfigPath>,
}

/// Result of one proof level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProofResult {
    /// The level proved its claim.
    Proven,
    /// The level found a failure.
    Failed {
        /// Failures found.
        failures: Vec<ProofFailure>,
    },
    /// The level could not be proven from available evidence.
    Unprovable {
        /// Reason.
        reason: ProofReason,
    },
    /// The level was not evaluated.
    NotEvaluated {
        /// Reason.
        reason: ProofReason,
    },
}

impl ProofResult {
    /// Builds a `not_evaluated` result.
    pub fn not_evaluated(code: impl Into<String>) -> Self {
        Self::NotEvaluated {
            reason: ProofReason::new(code),
        }
    }

    /// Builds an `unprovable` result.
    pub fn unprovable(code: impl Into<String>) -> Self {
        Self::Unprovable {
            reason: ProofReason::new(code),
        }
    }

    /// Whether this result is a `not_evaluated` with the given code.
    pub fn is_not_evaluated_with(&self, code: &str) -> bool {
        matches!(self, Self::NotEvaluated { reason } if reason.code == code)
    }
}

/// Per-level proof results for a check report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProofLevels {
    /// Level 0: schema/syntax, source and read-only lock preflight.
    pub schema_syntax: ProofResult,
    /// Level 1: structural anchor marker, conditional.
    pub structural: ProofResult,
    /// Level 2: paired value proof.
    pub value_paired: ProofResult,
    /// Level 3 I2: target path isolation for an explicit `--on` scope.
    pub isolation_target_path: ProofResult,
    /// Level 3 I3: closure isolation (deferred in CFG-2).
    pub isolation_closure: ProofResult,
    /// Level 4: full systems (deferred in CFG-2).
    pub full_systems: ProofResult,
}

impl ProofLevels {
    /// Applies the deferred levels to a fresh set of level results.
    pub fn new(
        schema_syntax: ProofResult,
        structural: ProofResult,
        value_paired: ProofResult,
        isolation_target_path: ProofResult,
    ) -> Self {
        Self {
            schema_syntax,
            structural,
            value_paired,
            isolation_target_path,
            isolation_closure: ProofResult::not_evaluated(reason::DEFERRED_CLOSURE_PROOF),
            full_systems: ProofResult::not_evaluated(reason::LEVEL4_DEFERRED),
        }
    }
}

/// Overall check report status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Base equals the clean candidate; nothing was evaluated.
    NoChanges,
    /// All applicable checks proved.
    Proven,
    /// At least one applicable check failed.
    Failed,
    /// At least one applicable check was unprovable or not evaluated for
    /// evaluation reasons.
    Unprovable,
    /// No applicable check ran.
    NotEvaluated,
}

/// Derived state of one path per system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DerivedState {
    /// `Candidate has exactly one effective definition.
    EffectiveSole,
    /// Candidate has multiple effective definitions merged by a mergeable
    /// strategy with an observable value.
    EffectiveMerged,
    /// Candidate has no effective definition at the declared option.
    EffectiveDefault,
    /// Candidate's effective value equals the paired base value while the
    /// candidate has a definition.
    AlreadySet,
    /// Candidate's winning definition is nod-owned and a paired base hand
    /// definition is no longer effective.
    OverrulesHand {
        /// Hand origin files from the paired base/view.
        files: Vec<String>,
        /// Whether the hidden hand definition is visible in the candidate base
        /// view.
        shadowed_hand: bool,
    },
    /// Candidate contains a nod definition but a hand definition wins.
    Shadowed {
        /// Winning hand origin files.
        files: Vec<String>,
        /// Winning effective priority, when known.
        #[serde(default)]
        priority: Option<i64>,
    },
    /// Two or more competing definitions at the same winning priority on a
    /// non-mergeable path (or the value probe failed with competing
    /// definitions).
    Conflicting {
        /// Known origin files.
        files: Vec<String>,
    },
    /// A structured type/shape probe reported a mismatch.
    Invalid {
        /// Descriptor type token.
        type_name: String,
    },
    /// Required evidence is absent.
    Unprovable {
        /// Reason.
        reason: ProofReason,
    },
}

impl DerivedState {
    /// Builds an unprovable state with a reason code.
    pub fn unprovable(code: impl Into<String>) -> Self {
        Self::Unprovable {
            reason: ProofReason::new(code),
        }
    }

    /// Builds an unprovable state with a reason code and detail.
    pub fn unprovable_with_detail(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Unprovable {
            reason: ProofReason::with_detail(code, detail),
        }
    }

    /// Whether the state is `Unprovable`.
    pub fn is_unprovable(&self) -> bool {
        matches!(self, Self::Unprovable { .. })
    }

    /// Whether this state is a failure for proof level 2.
    pub fn is_failure(&self) -> bool {
        matches!(
            self,
            Self::Conflicting { .. } | Self::Invalid { .. } | Self::Shadowed { .. }
        )
    }

    /// Stable state kind token.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::EffectiveSole => "effective_sole",
            Self::EffectiveMerged => "effective_merged",
            Self::EffectiveDefault => "effective_default",
            Self::AlreadySet => "already_set",
            Self::OverrulesHand { .. } => "overrules_hand",
            Self::Shadowed { .. } => "shadowed",
            Self::Conflicting { .. } => "conflicting",
            Self::Invalid { .. } => "invalid",
            Self::Unprovable { .. } => "unprovable",
        }
    }
}

/// How a path changed between base and candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// Path gained an effective definition/value.
    Added,
    /// Path value or definitions changed.
    Modified,
    /// Path lost its effective definition.
    Removed,
    /// Nothing changed.
    Unchanged,
    /// Change could not be determined.
    Unknown,
}

impl ChangeKind {
    /// Whether the kind reports a change.
    pub fn is_change(self) -> bool {
        matches!(self, Self::Added | Self::Modified | Self::Removed)
    }
}

/// One changed (or requested) path in a system check report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PathChange {
    /// Path.
    pub path: ConfigPath,
    /// Option descriptor when available.
    #[serde(default)]
    pub descriptor: Option<OptionDescriptor>,
    /// Derived state.
    pub state: DerivedState,
    /// Change kind.
    pub change: ChangeKind,
    /// Base observation summary.
    #[serde(default)]
    pub base: Option<ObservationSummary>,
    /// Candidate observation summary.
    #[serde(default)]
    pub candidate: Option<ObservationSummary>,
}

/// `SourceState` wraps the existing source snapshot with working-tree state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceState {
    /// Reused source snapshot.
    pub snapshot: SourceSnapshot,
    /// Whether tracked/staged files differ from HEAD.
    pub dirty: bool,
    /// Count of untracked files (never content).
    pub untracked_count: u32,
    /// Always false in CFG-2: untracked files are not part of a flake source.
    pub untracked_included: bool,
    /// Git tree hash for a clean source.
    #[serde(default)]
    pub tree: Option<String>,
}

impl SourceState {
    /// Builds the wire summary.
    pub fn summary(&self) -> SourceSummary {
        SourceSummary {
            revision: self.snapshot.revision.clone(),
            source_path: self.snapshot.source_path.display().to_string(),
            digest: self.snapshot.digest.clone(),
            pinned: self.snapshot.pinned,
            dirty: self.dirty,
            tree: self.tree.clone(),
            untracked: UntrackedSummary {
                count: self.untracked_count,
                included: self.untracked_included,
            },
        }
    }
}

/// Wire summary of one source side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SourceSummary {
    /// Resolved revision.
    pub revision: String,
    /// Source path used for evaluation.
    pub source_path: String,
    /// Optional digest (narHash or tree/dirty digest).
    #[serde(default)]
    pub digest: Option<String>,
    /// Whether the source path is pinned/immutable.
    pub pinned: bool,
    /// Whether tracked changes are present.
    pub dirty: bool,
    /// Git tree hash for a clean source.
    #[serde(default)]
    pub tree: Option<String>,
    /// Untracked file summary.
    pub untracked: UntrackedSummary,
}

/// Untracked file summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UntrackedSummary {
    /// Untracked file count.
    pub count: u32,
    /// Untracked files included in evaluation (always false).
    pub included: bool,
}

/// Evaluator environment recorded in every report and cache key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EvalEnvironment {
    /// Environment schema version.
    pub schema_version: u32,
    /// Evaluator flavour token (open, e.g. `lix`/`cppnix`).
    pub flavour: String,
    /// Evaluator version string.
    pub version: String,
    /// System type.
    pub system: String,
    /// Sorted unique feature tokens.
    #[serde(default)]
    pub features: Vec<String>,
    /// Pure evaluation enabled.
    pub pure: bool,
    /// Impure evaluation enabled (false in CFG-2).
    pub impure: bool,
    /// IFD allowed (false in CFG-2).
    pub ifd_allowed: bool,
    /// Digest of allowed URIs, when configured.
    #[serde(default)]
    pub allowed_uris_digest: Option<String>,
    /// Digest of relevant evaluator settings.
    pub settings_digest: String,
    /// Loader version, when an anchor/loader is present.
    #[serde(default)]
    pub loader_version: Option<String>,
    /// Query protocol version.
    pub query_protocol_version: u32,
    /// Whether flake config was accepted (always false in CFG-2).
    pub flake_config_accepted: bool,
}

impl Default for EvalEnvironment {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_LAYER_SCHEMA_VERSION,
            flavour: "unknown".to_string(),
            version: "unknown".to_string(),
            system: format!("{}-linux", std::env::consts::ARCH),
            features: Vec::new(),
            pure: true,
            impure: false,
            ifd_allowed: false,
            allowed_uris_digest: None,
            settings_digest: String::new(),
            loader_version: None,
            query_protocol_version: CONFIG_LAYER_QUERY_PROTOCOL_VERSION,
            flake_config_accepted: false,
        }
    }
}

/// Surface capabilities reported by an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SurfaceCapabilities {
    /// Surface can expose a loader-disabled base view of the candidate tree.
    pub base_view: bool,
    /// Surface exposes the structural anchor marker option.
    pub structural_marker: bool,
    /// Surface exposes per-instance origins.
    pub per_instance_origin: bool,
    /// Surface exposes structured type metadata.
    pub structured_types: bool,
    /// Surface discovers hidden systems (false in CFG-2).
    pub hidden_systems: bool,
}

/// Typed query sent to a surface adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SurfaceQuery {
    /// Structural anchor marker presence/ids.
    Marker,
    /// Exact option lookup.
    Option {
        /// Option path.
        path: OptionPath,
        /// Include descriptor metadata.
        include_descriptor: bool,
        /// Include definition metadata.
        include_definitions: bool,
    },
    /// Inventory of declared options under an optional prefix.
    OptionInventory {
        /// Optional prefix path.
        #[serde(default)]
        under: Option<OptionPath>,
        /// Whether values are requested (adapter hint).
        include_values: bool,
    },
    /// Value path lookup below a freeform/`attrsOf` leaf.
    Value {
        /// Value path.
        path: ValuePath,
        /// Include definition metadata.
        include_definitions: bool,
    },
    /// Loader/marker detection query for one system.
    LoaderInfo,
    /// Pre-write admissibility query for an intent on the base view.
    Admissibility {
        /// Target option path.
        path: OptionPath,
        /// Requested operation.
        op: IntentOp,
        /// Requested value (literal or package).
        value: IntentValue,
    },
    /// Toplevel closure query (drvPath, assertions, warnings).
    SystemClosure {
        /// Whether failed assertions and warnings are requested.
        include_assertions: bool,
    },
    /// Module graph status/fallout query for exclusion proofs (CFG-4b C10).
    ModuleGraph {
        /// Requested module references.
        modules: Vec<ModuleRef>,
    },
    /// Paths-only option inventory (CFG-4b C10 fallout).
    OptionPaths,
    /// Effective package drvPath(s) plus expected ones (CFG-4b C21).
    PackageValue {
        /// Option path.
        path: OptionPath,
    },
    /// Metadata-only option definition index with optional transient
    /// counterfactual intents (CFG-4d F20).
    DefinitionIndex {
        /// Transient intents composed through `extendModules`; never written.
        #[serde(default)]
        counterfactual: Vec<crate::config_intent::IntentDocument>,
    },
    /// Batched bounded option values for up to 256 paths (CFG-4d F22).
    OptionValues {
        /// Requested paths (1..=256, sorted unique).
        paths: Vec<OptionPath>,
        /// Serializer and output bounds.
        bounds: OptionValueBounds,
        /// Transient intents composed through `extendModules`; never written.
        #[serde(default)]
        counterfactual: Vec<crate::config_intent::IntentDocument>,
    },
    /// Index of repository-declared options with files/types (CFG-4d F10).
    RepoOptionIndex,
}

/// Structural marker observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MarkerObservation {
    /// Whether the anchor marker option is present.
    pub present: bool,
    /// Marker ids when present and valid.
    #[serde(default)]
    pub ids: Vec<String>,
}

/// Raw detail (already redacted and capped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RawDetail {
    /// Redacted raw text.
    pub text: String,
    /// Whether redaction was applied.
    pub redacted: bool,
    /// Whether the text was truncated to the limit.
    pub truncated: bool,
    /// Set when raw output was omitted rather than returned.
    #[serde(default)]
    pub omitted_reason: Option<String>,
}

impl RawDetail {
    /// An omitted raw detail with a reason.
    pub fn omitted(reason: impl Into<String>) -> Self {
        Self {
            text: String::new(),
            redacted: true,
            truncated: false,
            omitted_reason: Some(reason.into()),
        }
    }
}

/// Loader file detection on an evaluated source snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderFileDetection {
    /// Detection is not available for this surface/adapter.
    Unknown,
    /// `nod/loader.nix` is missing.
    Missing,
    /// `nod/loader.nix` matches embedded canonical loader bytes.
    Canonical {
        /// Loader version marker (`"1"` or `"2"`).
        version: String,
        /// SHA-256 hex digest of the loader file.
        digest: String,
    },
    /// `nod/loader.nix` differs from the embedded canonical bytes.
    Modified {
        /// SHA-256 hex digest of the loader file.
        digest: String,
    },
    /// `nod/loader.nix` is a hand-owned frozen module (exact header).
    Frozen {
        /// SHA-256 hex digest of the frozen loader file.
        digest: String,
    },
}

/// Evaluated loader marker/version observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LoaderInfoObservation {
    /// Whether the anchor marker option exists on the system.
    pub present: bool,
    /// Loader version marker (for example `1`).
    #[serde(default)]
    pub version: Option<String>,
    /// Static system name exposed by the loader.
    #[serde(default)]
    pub system: Option<String>,
    /// Whether the loader applies intents.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Applied marker ids (sorted as evaluated).
    #[serde(default)]
    pub applied: Vec<String>,
    /// SHA-256 digest of the repository loader file when present.
    #[serde(default)]
    pub digest: Option<String>,
    /// Whether the repository loader file matches embedded loader v1.
    pub digest_matches: bool,
}

/// Toplevel closure observation for I3 and level 4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemClosureObservation {
    /// Whether `config.system.build.toplevel` exists.
    pub present: bool,
    /// Toplevel derivation path when evaluation succeeded.
    #[serde(default)]
    pub drv_path: Option<String>,
    /// Failed assertion messages when requested.
    #[serde(default)]
    pub failed_assertions: Vec<String>,
    /// Warning strings when requested.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Whether evaluating the toplevel failed.
    pub evaluation_failed: bool,
}

/// One module graph entry for a requested module reference (C10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModuleGraphEntry {
    /// Requested module reference.
    pub module: ModuleRef,
    /// Resolved module key (or module path when not present).
    pub key: String,
    /// Whether the key exists in `cfg.graph`.
    pub present: bool,
    /// Whether the graph marks the node disabled.
    pub disabled: bool,
    /// Files under the matched node subtree (bounded to 256).
    #[serde(default)]
    pub files: Vec<String>,
    /// Whether `files` was truncated to 256.
    #[serde(default)]
    pub files_truncated: bool,
}

/// Module graph observation for requested references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModuleGraphObservation {
    /// Entries in request order.
    pub entries: Vec<ModuleGraphEntry>,
}

/// Batched option-value serializer bounds (CFG-4d F19/F22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OptionValueBounds {
    /// Maximum serialization depth (default 4).
    pub max_depth: u32,
    /// Maximum items per list/attrs level (default 64).
    pub max_items_per_level: u32,
    /// Maximum string byte length before hashing (default 1024).
    pub max_string_bytes: u32,
    /// Maximum evaluator JSON output bytes (default 8 MiB).
    pub max_output_bytes: u64,
}

impl Default for OptionValueBounds {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_items_per_level: 64,
            max_string_bytes: 1024,
            max_output_bytes: 8 * 1024 * 1024,
        }
    }
}

/// One winning-definition file in an option index entry, classified by owner
/// like regular definition metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotFile {
    /// Repository-relative or `<external>/…` normalized path.
    #[serde(default)]
    pub file: Option<String>,
    /// Owner classification (nod, hand or unknown).
    pub owner: DefinitionOwner,
}

/// Declaration origin field for definition index entries (CFG-4d F20).
pub type OptionDeclarationOrigin = Option<DeclarationOrigin>;

/// One option metadata entry in the definition index (CFG-4d F20).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DefinitionIndexEntry {
    /// Option path.
    pub path: OptionPath,
    /// Highest Nix priority (always < 1500).
    pub highest_prio: i64,
    /// Number of explicit definitions at the winning priority.
    pub definition_count: u32,
    /// Winning definition files, normalized, sorted, bounded to 8.
    #[serde(default)]
    pub files: Vec<SnapshotFile>,
    /// Total number of winning definition files before the 8-entry bound.
    pub files_total: u32,
    /// SHA-256 over the full sorted normalized file list.
    pub files_digest: String,
    /// Declaration origin derived from normalized declaration files.
    #[serde(default)]
    pub declared_in: OptionDeclarationOrigin,
    /// Normalized declaration files, bounded to 8.
    #[serde(default)]
    pub declaration_files: Vec<String>,
}

/// Failed namespace entry in a definition index (CFG-4d F20).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IndexFailure {
    /// Top-level option namespace that failed.
    pub namespace: String,
}

/// Metadata-only option definition index observation (CFG-4d F20).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DefinitionIndexObservation {
    /// Entries sorted by option path.
    #[serde(default)]
    pub entries: Vec<DefinitionIndexEntry>,
    /// Explicit options seen before the 25,000 cap (including caught failures).
    #[serde(default)]
    pub scanned: u64,
    /// Internal/invisible options skipped.
    #[serde(default)]
    pub skipped_internal: u64,
    /// Whether `scanned` exceeded 25,000.
    #[serde(default)]
    pub truncated: bool,
    /// Failed namespaces, sorted.
    #[serde(default)]
    pub failed: Vec<IndexFailure>,
}

/// One requested option value entry (CFG-4d F22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OptionValueEntry {
    /// Requested option path.
    pub path: OptionPath,
    /// Whether the option was present in the evaluated config.
    pub present: bool,
    /// Bounded/redacted value representation.
    pub value: ValueRepr,
    /// Whether the value was truncated by the bounded serializer.
    #[serde(default)]
    pub value_truncated: bool,
}

/// Batched option-values observation (CFG-4d F22).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OptionValuesObservation {
    /// One entry per requested path, request order.
    #[serde(default)]
    pub entries: Vec<OptionValueEntry>,
    /// Evaluator calls spent (at most 24).
    #[serde(default)]
    pub evaluations: u32,
}

/// One entry of the repository-declared option index (CFG-4d F10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoOptionIndexEntry {
    /// Option path.
    pub path: OptionPath,
    /// Sorted normalized declaration files, bounded to 8.
    #[serde(default)]
    pub files: Vec<String>,
    /// Adapter-provided type token.
    pub type_name: String,
}

/// Repository-declared option index observation (CFG-4d F10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoOptionIndexObservation {
    /// Entries sorted by option path.
    #[serde(default)]
    pub entries: Vec<RepoOptionIndexEntry>,
    /// Whether the index was truncated by its bound.
    #[serde(default)]
    pub truncated: bool,
}

/// Package value observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PackageValueObservation {
    /// Whether the option path exists on this system.
    pub present: bool,
    /// Whether the effective value is a list.
    #[serde(default)]
    pub is_list: bool,
    /// Effective drvPath(s) on this evaluation.
    #[serde(default)]
    pub drv_paths: Vec<String>,
    /// Expected drvPath(s) resolved from package intents (Q only).
    #[serde(default)]
    pub expected_drv_paths: Vec<String>,
    /// Whether the package intent expects a list (`add`) rather than a scalar.
    #[serde(default)]
    pub expected_is_list: bool,
    /// Expected resolution failure (`missing_attr`/`not_derivation`), when any.
    #[serde(default)]
    pub expected_error: Option<String>,
}

/// Result of a typed surface query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Observation {
    /// Marker observation.
    Marker(MarkerObservation),
    /// Option observation.
    Option {
        /// Descriptor when the option is declared.
        #[serde(default)]
        descriptor: Option<OptionDescriptor>,
        /// Value/definition observation.
        observation: ObservationSummary,
        /// Optional redacted raw detail when requested.
        #[serde(default)]
        raw: Option<RawDetail>,
    },
    /// Inventory observation.
    Inventory {
        /// Declared paths.
        paths: Vec<OptionPath>,
        /// Descriptors in the same order as paths.
        #[serde(default)]
        descriptors: Vec<OptionDescriptor>,
        /// Optional redacted raw detail when requested.
        #[serde(default)]
        raw: Option<RawDetail>,
    },
    /// Value path observation.
    Value {
        /// Value/definition observation.
        observation: ObservationSummary,
        /// Optional redacted raw detail when requested.
        #[serde(default)]
        raw: Option<RawDetail>,
    },
    /// Loader marker/version observation.
    LoaderInfo(LoaderInfoObservation),
    /// Pre-write admissibility observation.
    Admissibility(AdmissibilityObservation),
    /// Toplevel closure observation.
    Closure(SystemClosureObservation),
    /// Module graph observation.
    ModuleGraph(ModuleGraphObservation),
    /// Paths-only option inventory observation.
    OptionPaths {
        /// Declared paths.
        paths: Vec<OptionPath>,
        /// Optional redacted raw detail.
        #[serde(default)]
        raw: Option<RawDetail>,
    },
    /// Package value observation.
    PackageValue(PackageValueObservation),
    /// Metadata-only definition index observation.
    DefinitionIndex(DefinitionIndexObservation),
    /// Batched option-values observation.
    OptionValues(OptionValuesObservation),
    /// Repository-declared option index observation.
    RepoOptionIndex(RepoOptionIndexObservation),
}

/// Typed evaluation request for [`crate::ports::config_layer::EvaluationPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalRequest {
    /// Source to evaluate.
    pub source: SourceState,
    /// Surface id (open).
    pub surface_id: String,
    /// System reference for system-scoped queries.
    pub system: Option<SystemRef>,
    /// Typed query.
    pub query: SurfaceQuery,
    /// Evaluator environment.
    pub env: EvalEnvironment,
    /// Whether raw detail is requested.
    pub raw: bool,
    /// Whether the loader-disabled base view is requested.
    pub base_view: bool,
}

/// Reference to one discovered system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemRef {
    /// Open surface id (`nixos` in CFG-2).
    pub surface_id: String,
    /// System name.
    pub name: String,
    /// Closure attribute.
    pub closure_attr: String,
}

/// Eval limits recorded in reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EvalLimits {
    /// Per-subprocess timeout in seconds.
    pub query_timeout_secs: u64,
    /// Total operation timeout in seconds.
    pub total_timeout_secs: u64,
    /// Closure query timeout (I3/level 4) in seconds.
    #[serde(default = "default_closure_timeout_secs")]
    pub closure_timeout_secs: u64,
    /// Evaluator concurrency limit.
    pub concurrency: u32,
    /// Bounded raw detail cap in bytes.
    pub raw_max_bytes: u64,
}

impl Default for EvalLimits {
    fn default() -> Self {
        Self {
            query_timeout_secs: DEFAULT_QUERY_TIMEOUT_SECS,
            total_timeout_secs: DEFAULT_TOTAL_TIMEOUT_SECS,
            closure_timeout_secs: DEFAULT_CLOSURE_TIMEOUT_SECS,
            concurrency: DEFAULT_CONCURRENCY,
            raw_max_bytes: DEFAULT_RAW_MAX_BYTES,
        }
    }
}

fn default_closure_timeout_secs() -> u64 {
    DEFAULT_CLOSURE_TIMEOUT_SECS
}

/// Hidden-system discovery state in coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HiddenSystems {
    /// Hidden systems were not discovered.
    NotDiscovered,
    /// Hidden systems are discovered via a project expression.
    ProjectExpression,
}

/// Coverage and limitations for a check/explain report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CoverageSummary {
    /// Surface id.
    pub surface_id: String,
    /// Mechanism through which systems were discovered.
    pub discovered_via: String,
    /// Hidden-system discovery state.
    pub hidden_systems: HiddenSystems,
    /// Surfaces not evaluated in CFG-2.
    #[serde(default)]
    pub unsupported_surfaces: Vec<String>,
    /// Coverage limitations.
    #[serde(default)]
    pub limitations: Vec<String>,
}

/// Base-view availability in a check report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BaseViewSummary {
    /// Whether the surface supports a base view.
    pub available: bool,
    /// Whether the base view was used.
    pub used: bool,
    /// Reason when unavailable/unused.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Apply-gate enablement (CFG-4c E14).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigApplyGate {
    /// No apply gate is required (default).
    #[default]
    Off,
    /// Plans and deploys require a matching `config_gate` record.
    Required,
}

impl ConfigApplyGate {
    /// Stable token (`off` / `required`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Required => "required",
        }
    }
}

/// Check depth: CFG-2 interactive default or CFG-3 full proof.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckDepth {
    /// CFG-2 interactive check (levels 0–2 and explicit-scope I2).
    #[default]
    Interactive,
    /// CFG-3 full check: loader/schema level 1, three-way I3, level 4.
    Full,
}

/// Level-4 full-system report details for one system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FullSystemReport {
    /// Evaluated toplevel derivation path, when available.
    #[serde(default)]
    pub drv_path: Option<String>,
    /// Failed assertion messages (empty when none or not evaluated).
    #[serde(default)]
    pub failed_assertions: Vec<String>,
    /// System warnings (stable strings).
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// One system's check report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemCheckReport {
    /// System reference.
    pub system: SystemRef,
    /// Per-system status.
    pub status: CheckStatus,
    /// Per-system proof results.
    pub proof: ProofLevels,
    /// Path changes (or requested paths).
    #[serde(default)]
    pub changes: Vec<PathChange>,
    /// Optional redacted raw detail when requested.
    #[serde(default)]
    pub raw: Option<RawDetail>,
    /// Per-system I3 closure attribution (out-of-scope systems, full depth).
    #[serde(default)]
    pub attribution: Option<ClosureAttribution>,
    /// Per-system derivation-graph diff attribution (out-of-scope systems
    /// whose drvPath changed, full depth; CFG-4c E9/E10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derivation_diff: Option<crate::config_drv_diff::SystemDerivationDiff>,
    /// Level-4 toplevel/assertion/warning summary (full depth).
    #[serde(default)]
    pub full_system: Option<FullSystemReport>,
}

/// Complete `config_check` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Overall status.
    pub status: CheckStatus,
    /// Base source summary.
    pub base: SourceSummary,
    /// Candidate source summary.
    pub candidate: SourceSummary,
    /// Base-view capability/use summary.
    pub base_view: BaseViewSummary,
    /// Evaluator environment.
    pub environment: EvalEnvironment,
    /// Evaluation limits.
    pub limits: EvalLimits,
    /// Coverage summary.
    pub coverage: CoverageSummary,
    /// Proof levels.
    pub proof: ProofLevels,
    /// Per-system reports in deterministic order.
    pub systems: Vec<SystemCheckReport>,
    /// CFG-4b drift findings (snapshot stale / selector drift); do not block
    /// writes for touched intents but fail `config_check --full` when present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<DriftFinding>,
    /// CFG-4d brings report when `--brings` was requested (full depth only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brings: Option<crate::config_brings::BringsReport>,
}

/// Reach entry for one system that could not be evaluated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReachNotEvaluated {
    /// System name.
    pub system: String,
    /// Reason.
    pub reason: ProofReason,
}

/// Explain reach across discovered systems.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReachReport {
    /// Systems with an explicit definition.
    #[serde(default)]
    pub defined_on: Vec<String>,
    /// Systems with an effective value.
    #[serde(default)]
    pub effective_on: Vec<String>,
    /// Systems where reach evaluation did not complete.
    #[serde(default)]
    pub not_evaluated: Vec<ReachNotEvaluated>,
}

/// One system's explain report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemExplainReport {
    /// System reference.
    pub system: SystemRef,
    /// Per-system status.
    pub status: CheckStatus,
    /// Derived state.
    pub state: DerivedState,
    /// Candidate observation summary.
    #[serde(default)]
    pub observation: Option<ObservationSummary>,
    /// Paired base observation summary.
    #[serde(default)]
    pub base_observation: Option<ObservationSummary>,
    /// Optional redacted raw detail when requested.
    #[serde(default)]
    pub raw: Option<RawDetail>,
}

/// Complete `config_explain` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExplainReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Resolved path (exact option or value path).
    pub path: ConfigPath,
    /// Option descriptor when this is an exact option with metadata.
    #[serde(default)]
    pub descriptor: Option<OptionDescriptor>,
    /// Candidate source summary.
    pub source: SourceSummary,
    /// Base source summary when `--base` was given.
    #[serde(default)]
    pub base: Option<SourceSummary>,
    /// Evaluator environment.
    pub environment: EvalEnvironment,
    /// Evaluation limits.
    pub limits: EvalLimits,
    /// Coverage summary.
    pub coverage: CoverageSummary,
    /// Reach across all discovered systems.
    pub reach: ReachReport,
    /// Per-system reports in deterministic order.
    pub systems: Vec<SystemExplainReport>,
    /// CFG-4d non-blocking repo-alternative findings (on by default).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preference: Vec<crate::config_brings::RepoAlternative>,
}

/// Inputs to pure state derivation.
pub struct StateInput<'a> {
    /// Candidate observation.
    pub candidate: &'a ObservationSummary,
    /// Base-revision observation when paired.
    pub base: Option<&'a ObservationSummary>,
    /// Candidate base-view observation when available.
    pub candidate_base_view: Option<&'a ObservationSummary>,
    /// Option descriptor when available.
    pub descriptor: Option<&'a OptionDescriptor>,
    /// Whether base pairing is active.
    pub paired: bool,
    /// Whether the surface supports a candidate base view.
    pub base_view_available: bool,
    /// Whether the path is a value path.
    pub value_path: bool,
    /// Whether base evaluation failed.
    pub base_evaluation_failed: bool,
    /// Whether candidate evaluation failed.
    pub candidate_evaluation_failed: bool,
}

/// Effective definitions (winners) from an observation.
pub fn winning_definitions(observation: &ObservationSummary) -> Vec<&Definition> {
    observation
        .definitions
        .iter()
        .filter(|definition| definition.effective)
        .collect()
}

/// Sorts definitions strongest first (priority ascending, then file/module).
pub fn sort_definitions(definitions: &mut [Definition]) {
    definitions.sort_by(|left, right| {
        left.priority
            .unwrap_or(i64::MAX)
            .cmp(&right.priority.unwrap_or(i64::MAX))
            .then_with(|| left.file.cmp(&right.file))
            .then_with(|| left.module.cmp(&right.module))
            .then_with(|| left.owner.cmp(&right.owner))
            .then_with(|| left.effective.cmp(&right.effective))
    });
}

fn files_of<'a>(definitions: impl IntoIterator<Item = &'a Definition>) -> Vec<String> {
    let mut files: BTreeSet<String> = BTreeSet::new();
    for definition in definitions {
        if let Some(file) = &definition.file {
            if !file.is_empty() {
                files.insert(file.clone());
            }
        }
    }
    files.into_iter().collect()
}

fn effective_hand_files(observation: Option<&ObservationSummary>) -> Vec<String> {
    let Some(observation) = observation else {
        return Vec::new();
    };
    files_of(
        winning_definitions(observation)
            .into_iter()
            .filter(|definition| definition.owner == DefinitionOwner::Hand),
    )
}

fn has_effective_hand(observation: &ObservationSummary) -> bool {
    winning_definitions(observation)
        .into_iter()
        .any(|definition| definition.owner == DefinitionOwner::Hand)
}

fn equal_winning_priority(observation: &ObservationSummary) -> bool {
    let winners = winning_definitions(observation);
    if winners.len() < 2 {
        return false;
    }
    let mut priorities: Vec<Option<i64>> = winners
        .iter()
        .map(|definition| definition.priority)
        .collect();
    let first = priorities.remove(0);
    if priorities.iter().any(|priority| *priority != first) {
        return false;
    }
    // Unknown priorities are treated as equal competing definitions only when
    // the adapter could not expose priority metadata; the caller sets the
    // structured reason for that case.
    true
}

type DefinitionSignature = (
    Option<String>,
    Option<String>,
    Option<i64>,
    DefinitionOwner,
    bool,
);

fn definition_signature(observation: &ObservationSummary) -> Vec<DefinitionSignature> {
    let mut signatures: Vec<_> = observation
        .definitions
        .iter()
        .map(|definition| {
            (
                definition.file.clone(),
                definition.module.clone(),
                definition.priority,
                definition.owner,
                definition.effective,
            )
        })
        .collect();
    signatures.sort();
    signatures
}

fn definitions_equal(left: &ObservationSummary, right: &ObservationSummary) -> bool {
    definition_signature(left) == definition_signature(right)
}

/// Effective value equality: JSON equality for serializable values,
/// definition signature equality for non-serializable values.
pub fn effective_values_equal(left: &ObservationSummary, right: &ObservationSummary) -> bool {
    match (&left.value, &right.value) {
        (ValueRepr::Json { value: l }, ValueRepr::Json { value: r }) => l == r,
        _ => definition_signature(left) == definition_signature(right),
    }
}

/// Derives the path state from paired/candidate observations (spec §17.4.2).
pub fn derive_state(input: &StateInput<'_>) -> DerivedState {
    if input.candidate_evaluation_failed {
        return DerivedState::unprovable(reason::CANDIDATE_EVALUATION_FAILED);
    }
    if input.base_evaluation_failed {
        return DerivedState::unprovable(reason::BASE_EVALUATION_FAILED);
    }
    let candidate = input.candidate;
    if let Some(unavailable) = candidate.value.unavailable_reason() {
        if unavailable == reason::INVALID_TYPE {
            let type_name = input
                .descriptor
                .map(|descriptor| descriptor.type_name.clone())
                .unwrap_or_else(|| "unknown".to_string());
            return DerivedState::Invalid { type_name };
        }
        if unavailable == reason::CONFLICTING_DEFINITIONS
            || (unavailable == "evaluation_failed" && equal_winning_priority(candidate))
        {
            return DerivedState::Conflicting {
                files: files_of(winning_definitions(candidate)),
            };
        }
        if unavailable == reason::REDACTION_UNAVAILABLE {
            return DerivedState::unprovable(reason::REDACTION_UNAVAILABLE);
        }
    }
    if !candidate.defined
        && candidate.definitions.is_empty()
        && candidate.value.unavailable_reason() != Some("evaluation_failed")
        && candidate.value.unavailable_reason() != Some(reason::REDACTION_UNAVAILABLE)
        && !(input.value_path
            && candidate.value.unavailable_reason() == Some(reason::OPTION_NOT_DECLARED))
    {
        return DerivedState::EffectiveDefault;
    }
    if !candidate.origin_status.available {
        return DerivedState::Unprovable {
            reason: ProofReason {
                code: reason::ORIGIN_UNAVAILABLE.to_string(),
                detail: candidate.origin_status.reason.clone(),
            },
        };
    }
    if candidate
        .definitions
        .iter()
        .any(|definition| definition.owner == DefinitionOwner::Unknown)
    {
        return DerivedState::Unprovable {
            reason: ProofReason::new(reason::ORIGIN_UNAVAILABLE),
        };
    }
    if candidate.value.unavailable_reason() == Some(reason::CONFLICTING_DEFINITIONS) {
        return DerivedState::Conflicting {
            files: files_of(winning_definitions(candidate)),
        };
    }
    if let Some(unavailable) = candidate.value.unavailable_reason() {
        if unavailable != reason::OPTION_NOT_DECLARED && unavailable != "evaluation_failed" {
            return DerivedState::Unprovable {
                reason: ProofReason::with_detail(
                    reason::CANDIDATE_EVALUATION_FAILED,
                    unavailable.to_string(),
                ),
            };
        }
    }
    if candidate.value.unavailable_reason() == Some("evaluation_failed") {
        let winners = winning_definitions(candidate);
        if winners.len() >= 2 && equal_winning_priority(candidate) {
            return DerivedState::Conflicting {
                files: files_of(winners),
            };
        }
        if candidate.definitions.is_empty() {
            return DerivedState::Unprovable {
                reason: ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED),
            };
        }
        return DerivedState::Unprovable {
            reason: ProofReason::new(reason::CANDIDATE_EVALUATION_FAILED),
        };
    }
    let winners = winning_definitions(candidate);
    if winners.is_empty() {
        if input.value_path && !candidate.defined {
            return DerivedState::Unprovable {
                reason: ProofReason::new(reason::OPTION_NOT_DECLARED),
            };
        }
        return DerivedState::EffectiveDefault;
    }
    let has_nod_effective = winners
        .iter()
        .any(|definition| definition.owner == DefinitionOwner::Nod);
    let has_hand_winner = winners
        .iter()
        .any(|definition| definition.owner == DefinitionOwner::Hand);
    let any_nod = candidate
        .definitions
        .iter()
        .any(|definition| definition.owner == DefinitionOwner::Nod);

    if has_nod_effective {
        if input.paired && !input.base_view_available {
            return DerivedState::unprovable(reason::HAND_UNDER_OVERRIDE_UNVERIFIED);
        }
        if input.paired {
            let mut base_hand_files = effective_hand_files(input.base);
            for file in effective_hand_files(input.candidate_base_view) {
                if !base_hand_files.contains(&file) {
                    base_hand_files.push(file);
                }
            }
            base_hand_files.sort();
            let candidate_hand_files = effective_hand_files(Some(candidate));
            if !base_hand_files.is_empty()
                && (candidate_hand_files.is_empty()
                    || base_hand_files
                        .iter()
                        .any(|file| !candidate_hand_files.contains(file)))
            {
                let shadowed_hand = input.candidate_base_view.is_some_and(has_effective_hand);
                return DerivedState::OverrulesHand {
                    files: base_hand_files,
                    shadowed_hand,
                };
            }
        }
        return if winners.len() == 1 {
            DerivedState::EffectiveSole
        } else {
            DerivedState::EffectiveMerged
        };
    }
    if any_nod && has_hand_winner {
        if !input.paired {
            return DerivedState::Unprovable {
                reason: ProofReason::new(reason::BASE_REQUIRED),
            };
        }
        let mut hand_winners: Vec<&Definition> = winners
            .iter()
            .copied()
            .filter(|definition| definition.owner == DefinitionOwner::Hand)
            .collect();
        hand_winners.sort_by_key(|definition| definition.priority.unwrap_or(i64::MAX));
        let priority = hand_winners
            .first()
            .and_then(|definition| definition.priority)
            .or(candidate.effective_priority);
        return DerivedState::Shadowed {
            files: files_of(hand_winners),
            priority,
        };
    }
    if input.paired {
        if let Some(base) = input.base {
            if candidate.defined
                && effective_values_equal(base, candidate)
                && !candidate.definitions.is_empty()
            {
                return DerivedState::AlreadySet;
            }
        }
    }
    if winners.len() == 1 {
        DerivedState::EffectiveSole
    } else {
        DerivedState::EffectiveMerged
    }
}

/// Derives the change kind from base and candidate observations.
pub fn derive_change(
    base: Option<&ObservationSummary>,
    candidate: Option<&ObservationSummary>,
    base_known: bool,
    candidate_known: bool,
) -> ChangeKind {
    if !base_known || !candidate_known {
        return ChangeKind::Unknown;
    }
    match (base, candidate) {
        (Some(base), Some(candidate)) => {
            let base_defined = base.defined;
            let cand_defined = candidate.defined;
            match (base_defined, cand_defined) {
                (false, false) => {
                    if effective_values_equal(base, candidate) && definitions_equal(base, candidate)
                    {
                        ChangeKind::Unchanged
                    } else {
                        ChangeKind::Modified
                    }
                }
                (false, true) => {
                    if effective_values_equal(base, candidate) {
                        ChangeKind::Modified
                    } else {
                        ChangeKind::Added
                    }
                }
                (true, false) => ChangeKind::Removed,
                (true, true) => {
                    if effective_values_equal(base, candidate) && definitions_equal(base, candidate)
                    {
                        ChangeKind::Unchanged
                    } else {
                        ChangeKind::Modified
                    }
                }
            }
        }
        (Some(_), None) | (None, Some(_)) => ChangeKind::Unknown,
        (None, None) => ChangeKind::Unchanged,
    }
}

/// Aggregates the overall check status from proof levels and system statuses
/// (spec §17.4.1). Deferred levels are excluded.
pub fn overall_check_status(levels: &ProofLevels, systems: &[SystemCheckReport]) -> CheckStatus {
    let mut applicable_results: Vec<&ProofResult> = Vec::new();
    applicable_results.push(&levels.schema_syntax);
    applicable_results.push(&levels.value_paired);
    if !levels.structural.is_not_evaluated_with(reason::NO_ANCHOR) {
        applicable_results.push(&levels.structural);
    }
    if !levels
        .isolation_target_path
        .is_not_evaluated_with(reason::NO_EXPLICIT_SCOPE)
    {
        applicable_results.push(&levels.isolation_target_path);
    }
    if !levels
        .isolation_closure
        .is_not_evaluated_with(reason::DEFERRED_CLOSURE_PROOF)
        && !levels
            .isolation_closure
            .is_not_evaluated_with(reason::NO_OUT_OF_SCOPE_SYSTEMS)
    {
        applicable_results.push(&levels.isolation_closure);
    }
    if !levels
        .full_systems
        .is_not_evaluated_with(reason::LEVEL4_DEFERRED)
    {
        applicable_results.push(&levels.full_systems);
    }

    if systems
        .iter()
        .any(|system| system.status == CheckStatus::Failed)
        || applicable_results
            .iter()
            .any(|result| matches!(result, ProofResult::Failed { .. }))
    {
        return CheckStatus::Failed;
    }
    if applicable_results
        .iter()
        .any(|result| matches!(result, ProofResult::Unprovable { .. }))
        || systems.iter().any(|system| {
            matches!(
                system.status,
                CheckStatus::Unprovable | CheckStatus::NotEvaluated
            )
        })
        || applicable_results
            .iter()
            .any(|result| matches!(result, ProofResult::NotEvaluated { .. }))
    {
        if applicable_results
            .iter()
            .all(|result| matches!(result, ProofResult::NotEvaluated { .. }))
            && systems
                .iter()
                .all(|system| system.status == CheckStatus::NotEvaluated)
        {
            return CheckStatus::NotEvaluated;
        }
        return CheckStatus::Unprovable;
    }
    if systems.is_empty()
        || !applicable_results
            .iter()
            .all(|result| matches!(result, ProofResult::Proven))
        || systems
            .iter()
            .any(|system| system.status != CheckStatus::Proven)
    {
        return CheckStatus::NotEvaluated;
    }
    CheckStatus::Proven
}

/// Canonical cache key components (spec §17.3.3).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EvalCacheKey(pub String);

impl EvalCacheKey {
    /// Computes the canonical SHA-256 cache key.
    pub fn compute(
        surface_id: &str,
        system: Option<&str>,
        source_digest: &str,
        lock_digest: Option<&str>,
        environment: &EvalEnvironment,
        query: &SurfaceQuery,
    ) -> Self {
        let payload = serde_json::json!({
            "schema_version": CONFIG_LAYER_SCHEMA_VERSION,
            "surface_id": surface_id,
            "system": system,
            "source_digest": source_digest,
            "lock_digest": lock_digest,
            "environment": environment,
            "query": query,
            "query_protocol_version": environment.query_protocol_version,
        });
        let canonical = canonical_json(&payload).unwrap_or_default();
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&canonical);
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        Self(out)
    }
}

/// Pure redaction rules: configured secret globs plus conservative patterns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactionRules {
    /// Configured secret globs from `[secrets.backends.<id>].secret_globs`.
    pub secret_globs: Vec<String>,
}

impl RedactionRules {
    /// Builds rules from secret globs.
    pub fn new(secret_globs: Vec<String>) -> Self {
        Self { secret_globs }
    }

    /// Whether a string matches a configured secret glob.
    pub fn matches_secret_glob(&self, value: &str) -> bool {
        let value = value.trim();
        if value.is_empty() {
            return false;
        }
        self.secret_globs
            .iter()
            .any(|pattern| glob_match(pattern, value))
    }

    /// Conservative secret-pattern detector. Never calls the value safe when
    /// an assignment/credential shape is present.
    pub fn string_looks_secret(&self, value: &str) -> bool {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed == "[REDACTED]" || trimmed == "<redacted>" {
            return false;
        }
        if self.matches_secret_glob(trimmed) {
            return true;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("-----begin ") && lower.contains("private key") {
            return true;
        }
        if trimmed.contains("ghp_")
            || trimmed.contains("github_pat_")
            || trimmed.contains("xoxb-")
            || trimmed.contains("xoxp-")
            || trimmed.contains("AKIA")
            || trimmed.contains("ASIA")
            || trimmed.contains("sk-")
            || lower.contains("bearer ")
            || looks_like_jwt(trimmed)
        {
            return true;
        }
        if has_url_userinfo(trimmed) {
            return true;
        }
        let keywords = [
            "password",
            "passwd",
            "pwd",
            "secret",
            "token",
            "api_key",
            "apikey",
            "api-key",
            "private_key",
            "private-key",
            "credential",
            "authorization",
        ];
        for line in trimmed.lines() {
            let line_lower = line.to_ascii_lowercase();
            for keyword in keywords {
                let mut start = 0;
                while let Some(position) = line_lower[start..].find(keyword) {
                    let keyword_start = start + position;
                    let after = &line_lower[keyword_start + keyword.len()..];
                    let after_trimmed = after.trim_start().trim_start_matches(['"', '\'']);
                    if let Some(rest) = after_trimmed
                        .strip_prefix('=')
                        .or_else(|| after_trimmed.strip_prefix(':'))
                    {
                        let rhs = rest.trim().trim_matches(|c| c == '"' || c == '\'');
                        if !rhs.is_empty()
                            && rhs != "[redacted]"
                            && rhs != "<redacted>"
                            && !rhs.starts_with("//")
                        {
                            return true;
                        }
                    }
                    start = keyword_start + keyword.len();
                    if start >= line_lower.len() {
                        break;
                    }
                }
            }
        }
        false
    }

    /// Whether any string **value** nested in a JSON value looks secret
    /// (object keys are not scanned; CFG-3 A20 value mode).
    pub fn value_contains_secret_in_values(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.string_looks_secret(text),
            Value::Array(items) => items
                .iter()
                .any(|item| self.value_contains_secret_in_values(item)),
            Value::Object(map) => map
                .values()
                .any(|item| self.value_contains_secret_in_values(item)),
            _ => false,
        }
    }

    /// Whether any string nested in a JSON value looks secret.
    pub fn value_contains_secret(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.string_looks_secret(text),
            Value::Array(items) => items.iter().any(|item| self.value_contains_secret(item)),
            Value::Object(map) => map.iter().any(|(key, item)| {
                self.string_looks_secret(key)
                    || (sensitive_key(key)
                        && match item {
                            Value::Null => false,
                            Value::String(text) => !text.trim().is_empty(),
                            _ => true,
                        })
                    || self.value_contains_secret(item)
            }),
            _ => false,
        }
    }

    /// Redacts sensitive content from text. Returns `(redacted_text, changed)`.
    pub fn redact_text(&self, text: &str) -> (String, bool) {
        if text.is_empty() {
            return (String::new(), false);
        }
        let lower = text.to_ascii_lowercase();
        if lower.contains("-----begin ") && lower.contains("private key") {
            return ("[REDACTED]".to_string(), true);
        }
        let mut changed = false;
        let mut lines = Vec::new();
        for line in text.lines() {
            let line_looks_secret = self.string_looks_secret(line);
            let token_secret = if line_looks_secret {
                true
            } else {
                line.split_whitespace().any(|token| {
                    self.matches_secret_glob(
                        token.trim_matches(|c| c == '"' || c == '\'' || c == ',' || c == ';'),
                    )
                })
            };
            if token_secret {
                changed = true;
                lines.push("[REDACTED]".to_string());
            } else {
                lines.push(line.to_string());
            }
        }
        let mut out = lines.join("\n");
        if text.ends_with('\n') {
            out.push('\n');
        }
        (out, changed)
    }
}

fn sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "secret",
        "token",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "private-key",
        "credential",
        "authorization",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
}

fn looks_like_jwt(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    parts[0].len() >= 8
        && parts[0].starts_with("eyJ")
        && parts[1].len() >= 8
        && parts[2].len() >= 8
        && parts.iter().all(|part| {
            part.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        })
}

fn has_url_userinfo(value: &str) -> bool {
    let Some(index) = value.find("://") else {
        return false;
    };
    let rest = &value[index + 3..];
    let authority = rest
        .split(['/', '?', '#', ' ', '\n', '\t'])
        .next()
        .unwrap_or("");
    let Some(at) = authority.rfind('@') else {
        return false;
    };
    let userinfo = &authority[..at];
    userinfo.contains(':')
        && userinfo
            .split(':')
            .nth(1)
            .is_some_and(|secret| !secret.is_empty())
}

/// Simple glob matcher supporting `*` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star: Option<usize> = None;
    let mut match_index = 0usize;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            match_index = t;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            match_index += 1;
            t = match_index;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_obs(value: Value) -> ObservationSummary {
        ObservationSummary {
            defined: true,
            value: ValueRepr::json(value),
            definitions: vec![Definition::new(
                Some("hand.nix".into()),
                None,
                Some(100),
                DefinitionOwner::Hand,
                true,
                None,
            )],
            effective_priority: Some(100),
            origin_status: OriginStatus::available(false),
        }
    }

    fn descriptor() -> OptionDescriptor {
        OptionDescriptor {
            type_name: "int".into(),
            structured: true,
            read_only: false,
            merge_strategy: "single".into(),
            destructive: false,
            privileged: false,
            value_paths_allowed: false,
            description: None,
            declared_in: None,
            declaration_files: Vec::new(),
        }
    }

    #[test]
    fn declaration_origin_truth_table() {
        let files = |values: &[&str]| -> Vec<String> {
            values.iter().map(|value| value.to_string()).collect()
        };
        assert_eq!(declaration_origin(&[]), DeclarationOrigin::Unknown);
        assert_eq!(
            declaration_origin(&files(&[""])),
            DeclarationOrigin::Unknown
        );
        assert_eq!(
            declaration_origin(&files(&["modules/feature.nix"])),
            DeclarationOrigin::Repo
        );
        assert_eq!(
            declaration_origin(&files(&["<external>/nixos/modules/x.nix"])),
            DeclarationOrigin::External
        );
        assert_eq!(
            declaration_origin(&files(&["/nix/store/a-x/modules/y.nix"])),
            DeclarationOrigin::External
        );
        assert_eq!(
            declaration_origin(&files(&[
                "modules/feature.nix",
                "<external>/nixos/modules/x.nix"
            ])),
            DeclarationOrigin::Mixed
        );
        assert_eq!(
            declaration_origin(&files(&["nod/loader.nix"])),
            DeclarationOrigin::Nod
        );
        assert_eq!(
            declaration_origin(&files(&[
                "nod/loader.nix",
                "nod/intents/one.json",
                "nod/intents/.gitkeep"
            ])),
            DeclarationOrigin::Nod
        );
        assert_eq!(
            declaration_origin(&files(&["nod/loader.nix", "modules/feature.nix"])),
            DeclarationOrigin::Repo
        );
        assert_eq!(
            declaration_origin(&files(&["nod/intents/Bad_File.json"])),
            DeclarationOrigin::Repo
        );
        assert_eq!(
            declaration_origin(&files(&["nod/loader.nix", "<external>/x.nix"])),
            DeclarationOrigin::Mixed
        );
    }

    #[test]
    fn declaration_origin_across_systems_requires_repo_everywhere() {
        assert_eq!(
            declaration_origin_across_systems(&[DeclarationOrigin::Repo, DeclarationOrigin::Repo]),
            DeclarationOrigin::Repo
        );
        assert_eq!(
            declaration_origin_across_systems(&[
                DeclarationOrigin::Repo,
                DeclarationOrigin::External
            ]),
            DeclarationOrigin::Unknown
        );
        assert_eq!(
            declaration_origin_across_systems(&[
                DeclarationOrigin::External,
                DeclarationOrigin::Mixed
            ]),
            DeclarationOrigin::Mixed
        );
        assert_eq!(
            declaration_origin_across_systems(&[]),
            DeclarationOrigin::Unknown
        );
    }

    #[test]
    fn option_path_rejects_empty_segments() {
        assert!(OptionPath::new(Vec::<String>::new()).is_err());
        assert!(OptionPath::new(vec!["".to_string()]).is_err());
        assert!(OptionPath::new(vec!["  ".to_string()]).is_err());
        let path = OptionPath::new(vec!["a".to_string(), "b".to_string()]).unwrap();
        assert_eq!(path.segments(), &["a".to_string(), "b".to_string()]);
        assert_eq!(path.display_dotted(), "a.b");
        assert!(ValuePath::new(path, vec![]).is_err());
    }

    #[test]
    fn state_effective_sole_merged_default_and_already_set() {
        let candidate = json_obs(serde_json::json!(1));
        let state = derive_state(&StateInput {
            candidate: &candidate,
            base: None,
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: false,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(state, DerivedState::EffectiveSole);

        let mut merged = candidate.clone();
        merged.definitions.push(Definition::new(
            Some("hand2.nix".into()),
            None,
            Some(100),
            DefinitionOwner::Hand,
            true,
            None,
        ));
        let state = derive_state(&StateInput {
            candidate: &merged,
            base: None,
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: false,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(state, DerivedState::EffectiveMerged);

        let mut default = candidate.clone();
        default.definitions.clear();
        default.defined = false;
        let state = derive_state(&StateInput {
            candidate: &default,
            base: None,
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: false,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(state, DerivedState::EffectiveDefault);

        let base = json_obs(serde_json::json!(1));
        let state = derive_state(&StateInput {
            candidate: &base,
            base: Some(&base),
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: true,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(state, DerivedState::AlreadySet);
    }

    #[test]
    fn state_overrules_and_shadowed_require_evidence() {
        let base = json_obs(serde_json::json!(1));
        let mut candidate = base.clone();
        candidate.definitions = vec![Definition::new(
            Some("nod/intents/one.json".into()),
            None,
            Some(50),
            DefinitionOwner::Nod,
            true,
            None,
        )];
        candidate.effective_priority = Some(50);
        let state = derive_state(&StateInput {
            candidate: &candidate,
            base: Some(&base),
            candidate_base_view: Some(&base),
            descriptor: Some(&descriptor()),
            paired: true,
            base_view_available: true,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(
            state,
            DerivedState::OverrulesHand {
                files: vec!["hand.nix".into()],
                shadowed_hand: true
            }
        );
        let state = derive_state(&StateInput {
            candidate: &candidate,
            base: Some(&base),
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: true,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(
            state,
            DerivedState::unprovable(reason::HAND_UNDER_OVERRIDE_UNVERIFIED)
        );

        let mut shadowed = candidate.clone();
        shadowed.definitions[0].effective = false;
        shadowed.definitions.push(Definition::new(
            Some("hand.nix".into()),
            None,
            Some(50),
            DefinitionOwner::Hand,
            true,
            None,
        ));
        shadowed.effective_priority = Some(50);
        let state = derive_state(&StateInput {
            candidate: &shadowed,
            base: Some(&base),
            candidate_base_view: Some(&base),
            descriptor: Some(&descriptor()),
            paired: true,
            base_view_available: true,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(
            state,
            DerivedState::Shadowed {
                files: vec!["hand.nix".into()],
                priority: Some(50)
            }
        );
    }

    #[test]
    fn state_conflict_invalid_origin_and_unprovable_never_proven() {
        let mut conflict = json_obs(serde_json::json!(1));
        conflict.value = ValueRepr::unavailable(reason::CONFLICTING_DEFINITIONS);
        conflict.definitions.push(Definition::new(
            Some("hand2.nix".into()),
            None,
            Some(100),
            DefinitionOwner::Hand,
            true,
            None,
        ));
        let state = derive_state(&StateInput {
            candidate: &conflict,
            base: None,
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: false,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert!(matches!(state, DerivedState::Conflicting { .. }));

        let mut invalid = json_obs(serde_json::json!(1));
        invalid.value = ValueRepr::unavailable(reason::INVALID_TYPE);
        let state = derive_state(&StateInput {
            candidate: &invalid,
            base: None,
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: false,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert_eq!(
            state,
            DerivedState::Invalid {
                type_name: "int".into()
            }
        );

        let mut origin_missing = json_obs(serde_json::json!(1));
        origin_missing.origin_status = OriginStatus::unavailable("no metadata", false);
        origin_missing.definitions.clear();
        let state = derive_state(&StateInput {
            candidate: &origin_missing,
            base: None,
            candidate_base_view: None,
            descriptor: Some(&descriptor()),
            paired: false,
            base_view_available: false,
            value_path: false,
            base_evaluation_failed: false,
            candidate_evaluation_failed: false,
        });
        assert!(matches!(
            state,
            DerivedState::Unprovable { ref reason } if reason.code == reason::ORIGIN_UNAVAILABLE
        ));
    }

    #[test]
    fn change_kind_covers_added_modified_removed_unchanged_unknown() {
        let base = json_obs(serde_json::json!(1));
        let candidate = json_obs(serde_json::json!(2));
        assert_eq!(
            derive_change(Some(&base), Some(&candidate), true, true),
            ChangeKind::Modified
        );
        let mut default = base.clone();
        default.defined = false;
        default.definitions.clear();
        assert_eq!(
            derive_change(Some(&default), Some(&candidate), true, true),
            ChangeKind::Added
        );
        assert_eq!(
            derive_change(Some(&base), Some(&default), true, true),
            ChangeKind::Removed
        );
        assert_eq!(
            derive_change(Some(&base), Some(&base), true, true),
            ChangeKind::Unchanged
        );
        assert_eq!(
            derive_change(None, Some(&candidate), true, true),
            ChangeKind::Unknown
        );
        assert_eq!(
            derive_change(Some(&base), Some(&candidate), false, true),
            ChangeKind::Unknown
        );
    }

    #[test]
    fn overall_status_is_monotone_and_defers_excluded() {
        let system = SystemCheckReport {
            system: SystemRef {
                surface_id: "test".into(),
                name: "a".into(),
                closure_attr: "a".into(),
            },
            status: CheckStatus::Proven,
            proof: ProofLevels::new(
                ProofResult::Proven,
                ProofResult::not_evaluated(reason::NO_ANCHOR),
                ProofResult::Proven,
                ProofResult::not_evaluated(reason::NO_EXPLICIT_SCOPE),
            ),
            changes: Vec::new(),
            raw: None,
            attribution: None,
            derivation_diff: None,
            full_system: None,
        };
        let mut levels = system.proof.clone();
        assert_eq!(
            overall_check_status(&levels, std::slice::from_ref(&system)),
            CheckStatus::Proven
        );
        levels.schema_syntax = ProofResult::Failed {
            failures: vec![ProofFailure {
                code: "syntax".into(),
                detail: "bad".into(),
                system: None,
                path: None,
            }],
        };
        assert_eq!(
            overall_check_status(&levels, std::slice::from_ref(&system)),
            CheckStatus::Failed
        );
        let mut unprovable = system.clone();
        unprovable.status = CheckStatus::NotEvaluated;
        assert_eq!(
            overall_check_status(&system.proof, std::slice::from_ref(&unprovable)),
            CheckStatus::Unprovable
        );
    }

    #[test]
    fn redaction_is_idempotent_and_sentinel_free() {
        let rules = RedactionRules::new(vec!["secrets/*.age".into()]);
        let secret = "password = hunter2\nurl = https://user:pass@example.com/x\ntoken: abcdef";
        let (once, changed) = rules.redact_text(secret);
        assert!(changed);
        assert!(!once.contains("hunter2"));
        assert!(!once.contains("user:pass"));
        assert!(!once.contains("abcdef"));
        let (twice, changed_again) = rules.redact_text(&once);
        assert!(!changed_again);
        assert_eq!(once, twice);
        assert!(rules.string_looks_secret("secrets/key.age"));
        assert!(!rules.string_looks_secret("ordinary text"));
        assert!(rules.value_contains_secret(&serde_json::json!({
            "a": ["ok", "password=secret"]
        })));
        assert!(!rules.value_contains_secret(&serde_json::json!({"a": [1, 2, true]})));
    }

    #[test]
    fn value_mode_secret_scan_ignores_key_names_and_accepts_runtime_paths() {
        let rules = RedactionRules::new(vec!["secrets/*.age".into()]);
        // Runtime path strings such as passwordFile values are allowed.
        assert!(!rules.value_contains_secret_in_values(&serde_json::json!({
            "passwordFile": "/run/secrets/registry-password",
            "tokenFile": "/run/secrets/token",
            "environment": { "APP_MODE": "production" }
        })));
        // Value patterns are still refused.
        for secret in [
            "password=hunter2",
            "ghp_0123456789abcdef0123456789abcdef",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghij",
            "https://user:pass@example.com/x",
            "-----BEGIN PRIVATE KEY-----",
        ] {
            assert!(
                rules.value_contains_secret_in_values(&serde_json::json!({ "v": secret })),
                "secret not detected: {secret}"
            );
        }
    }

    #[test]
    fn cache_key_changes_with_source_and_query() {
        let env = EvalEnvironment::default();
        let query = SurfaceQuery::Marker;
        let first = EvalCacheKey::compute("nixos", Some("a"), "src1", None, &env, &query);
        let second = EvalCacheKey::compute("nixos", Some("a"), "src2", None, &env, &query);
        assert_ne!(first, second);
        let third = EvalCacheKey::compute(
            "nixos",
            Some("a"),
            "src1",
            None,
            &env,
            &SurfaceQuery::Option {
                path: OptionPath::from_validated(vec!["a".into()]),
                include_descriptor: true,
                include_definitions: true,
            },
        );
        assert_ne!(first, third);
    }
}
