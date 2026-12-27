//! Nix build-system adapter (planner, local step executor and verifier hooks).
//!
//! Planner: pinned source -> deterministic `BuildGraph` using the validated
//! Lix/Nix CLI surface `nix derivation show -r`. Evaluation runs with
//! `allow-import-from-derivation = false` AND `eval-cache = false` (fresh
//! evaluation) so IFD is always rejected before any build; it never passes
//! `--impure` and rejects explicit impure requests/shapes. Pure evaluation
//! rejects `__impure`/`builtins.currentSystem` and cannot statically detect
//! impure builtins that evaluate to empty under pure mode (for example
//! `builtins.getEnv`): that pure-mode limitation is documented and the graph
//! is deterministic for the pure value. CA derivations are rejected typed on
//! Lix 2.95.x (CppNix support requires a validated runtime/adapter).
//! Graph extraction instantiates `.drv`/path-source metadata in the store
//! without building output paths.
//!
//! Executor: verifies/materializes inputs via the existing Nix store /
//! artifact service primitives, invokes a local sandboxed Nix build for the
//! step's declared outputs under timeout/cancellation policy, verifies output
//! paths/identities, acquires explicit GC-root leases for outputs and exports
//! one signed artifact + evidence per declared output/closure.
//!
//! Verifier: TrustedBuilder/ContentAddressed checks and canonical NAR/content
//! digests for RebuildVerify. Rebuild comparability is explicit metadata
//! (FOD content hashes or an explicit `rebuild_verify_names` opt-in list),
//! never inferred from Nix derivation JSON.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::build::nix_store::LocalNixStoreAdapter;
use nod_domain::artifact::{ArtifactCancellation, ArtifactHash};
use nod_domain::build::descriptor::{
    ActionKind, ActionSchema, BuildRebuildSupport, BuildRequirements, BuildSystemDescriptor,
    BuildSystemId, FeatureLabel, IsolationPolicy, NetworkPolicy, OutputName, PlatformLabel,
    RebuildVerifiability, VerificationMode, BUILD_DESCRIPTOR_SCHEMA_VERSION,
};
use nod_domain::build::error::BuildError;
use nod_domain::build::lease::BuildLeaseIdentity;
use nod_domain::build::model::MAX_GRAPH_STEPS;
use nod_domain::build::model::{
    canonical_build_json, canonical_digest_from_base64, validate_text, ActionEnvelope,
    BuildContentRef, BuildGraph, BuildInput, BuildOutputEvidence, BuildOutputSpec, BuildProvenance,
    BuildRequest, BuildStep, BuildStepResult, BuildStepResultStatus, BuildUsage, CanonicalDigest,
    GraphDigest, OutputRef, VerificationRecord,
};
use nod_domain::build::verify::{compare_rebuild_digests, CanonicalOutputDigest};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::artifact::GcRootLeasePort;
use nod_domain::ports::build::{
    BuildCanonicalDigestRequest, BuildPlannerConfig, BuildPlannerOutcome, BuildPlannerPort,
    BuildStepExecutionRequest, BuildStepExecutorPort, BuildStepVerifierPort, BuildSystemAdapter,
    BuildVerificationOutcome, BuildVerificationRequest,
};
use nod_domain::ports::store_path::StorePathDistributionPort;

fn validate_nix_store_path(value: &str) -> Result<(), BuildError> {
    nod_domain::store_path::validate_nix_store_path(value)
        .map_err(|error| BuildError::GraphInvalid(error.to_string()))
}

/// Open Nix adapter id.
pub const NIX_ADAPTER_ID: &str = "nix";
/// Nix adapter version label (included in descriptor/graph/plan identity).
pub const NIX_ADAPTER_VERSION: &str = "1";
/// Nix action kind for derivation steps.
pub const NIX_ACTION_KIND: &str = "nix.derivation";
/// Supported Nix action payload schema version.
pub const NIX_ACTION_SCHEMA_VERSION: u32 = 1;
/// Planner setting listing derivation names explicitly opted in for
/// `RebuildVerify` comparability (comma/whitespace separated).
pub const NIX_REBUILD_OPT_IN_SETTING: &str = "rebuild_verify_names";

/// Configuration for the Nix build adapter components.
#[derive(Debug, Clone)]
pub struct NixAdapterConfig {
    /// Custom local Nix store root (`--store <root>`), or `None` for the
    /// system store.
    pub store_root: Option<PathBuf>,
    /// Directory for explicit GC-root lease links.
    pub gc_roots_dir: PathBuf,
    /// Nix CLI program name/path.
    pub nix_program: String,
    /// nix-store CLI program name/path.
    pub nix_store_program: String,
    /// Planner evaluation timeout in seconds.
    pub eval_timeout_secs: u64,
    /// Minimum free space required before local step execution.
    pub min_free_bytes: u64,
}

impl NixAdapterConfig {
    /// Creates config with default programs and bounds.
    pub fn new(gc_roots_dir: impl Into<PathBuf>) -> Self {
        Self {
            store_root: None,
            gc_roots_dir: gc_roots_dir.into(),
            nix_program: "nix".into(),
            nix_store_program: "nix-store".into(),
            eval_timeout_secs: 120,
            min_free_bytes: 64 * 1024 * 1024,
        }
    }

    /// Sets a custom local store root.
    pub fn with_store_root(mut self, root: Option<PathBuf>) -> Self {
        self.store_root = root;
        self
    }

    /// Sets the planner evaluation timeout in seconds.
    pub fn with_eval_timeout_secs(mut self, seconds: u64) -> Self {
        self.eval_timeout_secs = seconds;
        self
    }

    /// Sets the minimum free-space guard in bytes.
    pub fn with_min_free_bytes(mut self, bytes: u64) -> Self {
        self.min_free_bytes = bytes;
        self
    }

    fn store_args(&self) -> Vec<String> {
        match &self.store_root {
            Some(root) => vec!["--store".into(), root.display().to_string()],
            None => Vec::new(),
        }
    }
}

/// Nix build-system descriptor with explicit capabilities/limitations.
pub fn nix_descriptor() -> BuildSystemDescriptor {
    let mut metadata = BTreeMap::new();
    metadata.insert("nix.graph_surface".into(), "nix derivation show -r".into());
    metadata.insert(
        "nix.ifd_detection".into(),
        "allow-import-from-derivation=false;eval-cache=false".into(),
    );
    metadata.insert(
        "nix.pure_evaluation".into(),
        "no --impure; explicit impure requests/shapes rejected; pure-mode getEnv-like limitation documented".into(),
    );
    metadata.insert(
        "nix.ca_derivations".into(),
        "unsupported on Lix 2.95.x; requires validated CppNix runtime/adapter".into(),
    );
    metadata.insert(
        "nix.rebuild_opt_in_setting".into(),
        NIX_REBUILD_OPT_IN_SETTING.into(),
    );
    metadata.insert(
        "nix.eval_side_effect".into(),
        "instantiates .drv and path-source metadata in the store without building outputs".into(),
    );
    BuildSystemDescriptor {
        adapter_id: BuildSystemId::parse(NIX_ADAPTER_ID).expect("built-in adapter id is valid"),
        adapter_version: NIX_ADAPTER_VERSION.into(),
        descriptor_schema_version: BUILD_DESCRIPTOR_SCHEMA_VERSION,
        action_schemas: vec![ActionSchema {
            action_kind: ActionKind::parse(NIX_ACTION_KIND).expect("built-in action kind is valid"),
            schema_version: NIX_ACTION_SCHEMA_VERSION,
        }],
        verification_modes: vec![
            VerificationMode::TrustedBuilder,
            VerificationMode::ContentAddressed,
            VerificationMode::RebuildVerify,
        ],
        platforms: Vec::new(),
        features: Vec::new(),
        isolation: vec![IsolationPolicy::Sandboxed],
        network_policies: vec![NetworkPolicy::None, NetworkPolicy::FixedOutput],
        supports_distributed_graph: true,
        rebuild_support: BuildRebuildSupport {
            comparable: true,
            content_addressed: true,
            requires_explicit_opt_in: true,
        },
        metadata,
    }
}

fn build_error(error: BuildError) -> NodError {
    NodError::build(error)
}

fn sanitize_detail(value: &str, max: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= max {
        trimmed.to_string()
    } else {
        let mut cut = max.min(trimmed.len());
        while cut > 0 && !trimmed.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}...", &trimmed[..cut])
    }
}

fn parse_opt_in_names(config: &BuildPlannerConfig) -> Result<BTreeSet<String>, BuildError> {
    config.validate()?;
    let mut names = BTreeSet::new();
    if let Some(value) = config.settings.get(NIX_REBUILD_OPT_IN_SETTING) {
        for name in value.split(|character: char| character == ',' || character.is_whitespace()) {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            validate_text("rebuild opt-in derivation name", name, 256)?;
            if name.chars().any(char::is_whitespace) {
                return Err(BuildError::AdapterUnsupported(
                    "rebuild_verify_names entries must not contain whitespace".into(),
                ));
            }
            names.insert(name.to_string());
        }
    }
    Ok(names)
}

/// Fixed-output metadata carried in a Nix action payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NixFixedOutput {
    /// Expected hash as lowercase hex.
    pub hash: String,
    /// Hash algorithm (only `sha256` verified in this adapter).
    pub hash_algo: String,
    /// Hash mode (`flat` or `recursive`).
    pub hash_mode: String,
}

/// One output entry in a Nix action payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NixOutputPayload {
    /// Output name.
    pub name: String,
    /// Declared Nix store path.
    pub path: String,
    /// Fixed-output descriptor, when applicable.
    #[serde(default)]
    pub fixed_output: Option<NixFixedOutput>,
}

/// Opaque action payload owned by the Nix adapter (schema version 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NixActionPayload {
    /// Payload schema version.
    pub schema_version: u32,
    /// Materialized derivation path.
    pub drv_path: String,
    /// Derivation name.
    pub derivation_name: String,
    /// Nix system label.
    pub system: String,
    /// Declared outputs sorted by name.
    pub outputs: Vec<NixOutputPayload>,
    /// Input derivation paths (sorted unique).
    #[serde(default)]
    pub input_drv_paths: Vec<String>,
    /// Input output store paths required in the local store (sorted unique).
    #[serde(default)]
    pub input_output_paths: Vec<String>,
    /// Input source store paths required in the local store (sorted unique).
    #[serde(default)]
    pub input_src_paths: Vec<String>,
    /// Required system features (sorted unique).
    #[serde(default)]
    pub required_features: Vec<String>,
}

/// Parses and validates the Nix action payload envelope of a step.
pub fn parse_nix_action_payload(step: &BuildStep) -> Result<NixActionPayload, BuildError> {
    if step.action.adapter_id.as_str() != NIX_ADAPTER_ID
        || step.action.action_kind.as_str() != NIX_ACTION_KIND
        || step.action.schema_version != NIX_ACTION_SCHEMA_VERSION
    {
        return Err(BuildError::AdapterUnsupported(format!(
            "step `{}` uses unsupported action `{}`/{} schema version {}",
            step.id, step.action.action_kind, step.action.adapter_id, step.action.schema_version
        )));
    }
    step.action.validate()?;
    let payload: NixActionPayload =
        serde_json::from_slice(&step.action.payload).map_err(|error| {
            BuildError::GraphInvalid(format!(
                "step `{}` has an invalid Nix action payload: {error}",
                step.id
            ))
        })?;
    if payload.schema_version != NIX_ACTION_SCHEMA_VERSION {
        return Err(BuildError::AdapterUnsupported(format!(
            "step `{}` Nix action payload schema version {} is unsupported",
            step.id, payload.schema_version
        )));
    }
    validate_nix_store_path(&payload.drv_path)
        .map_err(|error| BuildError::GraphInvalid(error.to_string()))?;
    if !payload.drv_path.ends_with(".drv") {
        return Err(BuildError::GraphInvalid(
            "Nix action drv_path must name a .drv store path".into(),
        ));
    }
    validate_text("Nix derivation_name", &payload.derivation_name, 256)?;
    PlatformLabel::parse(&payload.system)?;
    if payload.outputs.is_empty() {
        return Err(BuildError::GraphInvalid(
            "Nix action payload must declare at least one output".into(),
        ));
    }
    let mut seen_outputs = BTreeSet::new();
    for output in &payload.outputs {
        OutputName::parse(&output.name)?;
        validate_nix_store_path(&output.path)
            .map_err(|error| BuildError::GraphInvalid(error.to_string()))?;
        if !seen_outputs.insert(output.name.as_str()) {
            return Err(BuildError::GraphInvalid(format!(
                "Nix action payload declares duplicate output `{}`",
                output.name
            )));
        }
        if let Some(fixed) = &output.fixed_output {
            validate_fixed_output(fixed)?;
        }
    }
    for list in [
        ("input_drv_paths", &payload.input_drv_paths),
        ("input_output_paths", &payload.input_output_paths),
        ("input_src_paths", &payload.input_src_paths),
    ] {
        if list.1.len() > 100_000 {
            return Err(BuildError::GraphInvalid(format!(
                "Nix action {} exceeds bounds",
                list.0
            )));
        }
        for path in list.1 {
            validate_nix_store_path(path)
                .map_err(|error| BuildError::GraphInvalid(error.to_string()))?;
        }
    }
    for feature in &payload.required_features {
        FeatureLabel::parse(feature)?;
    }
    Ok(payload)
}

fn validate_fixed_output(fixed: &NixFixedOutput) -> Result<(), BuildError> {
    if fixed.hash_algo != "sha256" {
        return Err(BuildError::AdapterUnsupported(format!(
            "fixed-output hash algorithm `{}` is unsupported (only sha256 is verified)",
            fixed.hash_algo
        )));
    }
    validate_hash_hex(&fixed.hash)?;
    match fixed.hash_mode.as_str() {
        "flat" | "recursive" => Ok(()),
        other => Err(BuildError::AdapterUnsupported(format!(
            "fixed-output hash mode `{other}` is unsupported"
        ))),
    }
}

fn validate_hash_hex(value: &str) -> Result<(), BuildError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(BuildError::GraphInvalid(format!(
            "fixed-output hash `{value}` must be 64 lowercase hex characters"
        )));
    }
    Ok(())
}

fn validate_payload_against_step(
    payload: &NixActionPayload,
    step: &BuildStep,
) -> Result<(), BuildError> {
    let payload_names: BTreeSet<&str> = payload
        .outputs
        .iter()
        .map(|output| output.name.as_str())
        .collect();
    let spec_names: BTreeSet<&str> = step
        .outputs
        .iter()
        .map(|output| output.name.as_str())
        .collect();
    if payload_names != spec_names {
        return Err(BuildError::GraphInvalid(format!(
            "step `{}` outputs do not match declared Nix action outputs",
            step.id
        )));
    }
    for spec in &step.outputs {
        let Some(output) = payload
            .outputs
            .iter()
            .find(|output| output.name == spec.name.as_str())
        else {
            return Err(BuildError::GraphInvalid(format!(
                "step `{}` is missing output `{}` in action payload",
                step.id, spec.name
            )));
        };
        match (&output.fixed_output, &spec.expected_identity) {
            (Some(fixed), Some(expected)) => {
                if fixed.hash_algo != expected.algorithm() || fixed.hash != expected.value() {
                    return Err(BuildError::VerificationUnsupported(format!(
                        "step `{}` output `{}` expected identity does not match Nix fixed-output hash",
                        step.id, spec.name
                    )));
                }
                let mode = spec
                    .verification_hints
                    .get("content_mode")
                    .map(String::as_str)
                    .unwrap_or("");
                if mode != fixed.hash_mode {
                    return Err(BuildError::VerificationUnsupported(format!(
                        "step `{}` output `{}` content_mode hint does not match Nix fixed-output mode",
                        step.id, spec.name
                    )));
                }
            }
            (Some(_), None) => {
                return Err(BuildError::GraphInvalid(format!(
                    "step `{}` output `{}` fixed-output action is missing its expected identity",
                    step.id, spec.name
                )));
            }
            (None, Some(_)) => {
                return Err(BuildError::GraphInvalid(format!(
                    "step `{}` output `{}` declares an expected identity without a Nix fixed-output action",
                    step.id, spec.name
                )));
            }
            (None, None) => {}
        }
    }
    if !step
        .requirements
        .systems
        .contains(&PlatformLabel::parse(&payload.system)?)
    {
        return Err(BuildError::GraphInvalid(format!(
            "step `{}` system requirements do not match Nix action system `{}`",
            step.id, payload.system
        )));
    }
    let payload_features: BTreeSet<&str> = payload
        .required_features
        .iter()
        .map(String::as_str)
        .collect();
    let spec_features: BTreeSet<&str> = step
        .requirements
        .features
        .iter()
        .map(FeatureLabel::as_str)
        .collect();
    if payload_features != spec_features {
        return Err(BuildError::GraphInvalid(format!(
            "step `{}` feature requirements do not match Nix action payload",
            step.id
        )));
    }
    Ok(())
}

pub(crate) fn canonical_nar_digest_from_path_info(
    nar_hash: &str,
) -> Result<CanonicalDigest, BuildError> {
    let encoded = nar_hash.strip_prefix("sha256-").ok_or_else(|| {
        BuildError::OutputCorrupt(format!("unsupported NAR hash format `{nar_hash}`"))
    })?;
    canonical_digest_from_base64("sha256", encoded)
}

pub(crate) async fn canonical_nar_digest(
    store: &LocalNixStoreAdapter,
    store_path: &str,
) -> Result<CanonicalDigest, BuildError> {
    validate_nix_store_path(store_path)
        .map_err(|error| BuildError::OutputMismatch(error.to_string()))?;
    let nar_hash = store
        .query_nar_hash(store_path)
        .await
        .map_err(|error| BuildError::OutputCorrupt(error.to_string()))?
        .ok_or_else(|| {
            BuildError::OutputCorrupt(format!(
                "store path `{store_path}` has no NAR hash in path-info metadata"
            ))
        })?;
    canonical_nar_digest_from_path_info(&nar_hash)
}

async fn compute_flat_content_sha256(
    store: &LocalNixStoreAdapter,
    store_path: &str,
) -> Result<CanonicalDigest, BuildError> {
    let actual = match store.store_root_path() {
        Some(root) => root.join(store_path.trim_start_matches('/')),
        None => PathBuf::from(store_path),
    };
    let bytes = tokio::fs::read(&actual).await.map_err(|error| {
        BuildError::OutputCorrupt(format!(
            "cannot read flat fixed-output `{store_path}`: {error}"
        ))
    })?;
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(64);
    use std::fmt::Write as _;
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    CanonicalDigest::sha256_hex(&hex)
}

async fn verify_output_content_identity(
    store: &LocalNixStoreAdapter,
    output_path: &str,
    spec: &BuildOutputSpec,
) -> Result<(), BuildError> {
    let Some(expected) = &spec.expected_identity else {
        return Ok(());
    };
    if expected.algorithm() != "sha256" {
        return Err(BuildError::VerificationUnsupported(format!(
            "Nix adapter can only verify sha256 output identities, got `{}`",
            expected.algorithm()
        )));
    }
    let mode = spec
        .verification_hints
        .get("content_mode")
        .map(String::as_str)
        .ok_or_else(|| {
            BuildError::VerificationUnsupported(format!(
                "output `{}` has an expected identity without a content_mode hint",
                spec.name
            ))
        })?;
    let computed = match mode {
        "flat" => compute_flat_content_sha256(store, output_path).await?,
        "recursive" => canonical_nar_digest(store, output_path).await?,
        other => {
            return Err(BuildError::VerificationUnsupported(format!(
                "unsupported fixed-output content mode `{other}`"
            )))
        }
    };
    if &computed != expected {
        return Err(BuildError::VerificationFailed(format!(
            "output `{}` content digest {computed} does not match expected identity {expected}",
            spec.name
        )));
    }
    Ok(())
}

/// Validates produced output paths and identities, returning canonical NAR
/// digests per declared output.
async fn verify_produced_outputs(
    store: &LocalNixStoreAdapter,
    payload: &NixActionPayload,
    step: &BuildStep,
) -> Result<Vec<(NixOutputPayload, CanonicalDigest)>, BuildError> {
    validate_payload_against_step(payload, step)?;
    let mut verified = Vec::with_capacity(payload.outputs.len());
    for output in &payload.outputs {
        let present = store
            .has_store_path(&output.path)
            .await
            .map_err(|error| BuildError::OutputMismatch(error.to_string()))?;
        if !present {
            return Err(BuildError::OutputMismatch(format!(
                "declared output `{}` path `{}` was not produced",
                output.name, output.path
            )));
        }
        let spec = step
            .outputs
            .iter()
            .find(|spec| spec.name.as_str() == output.name)
            .ok_or_else(|| {
                BuildError::OutputMismatch(format!(
                    "produced output `{}` is not declared by step `{}`",
                    output.name, step.id
                ))
            })?;
        verify_output_content_identity(store, &output.path, spec).await?;
        let digest = canonical_nar_digest(store, &output.path).await?;
        verified.push((output.clone(), digest));
    }
    verified.sort_by(|left, right| left.0.name.cmp(&right.0.name));
    Ok(verified)
}

fn step_id_for_drv_path(drv_path: &str) -> Result<nod_domain::build::StepId, BuildError> {
    let hash = ArtifactHash::of_bytes(drv_path.as_bytes()).to_hex();
    nod_domain::build::StepId::parse(&format!("nix-{}", &hash[..48]))
}

fn parse_hash_hex(algo: &str, raw: &str) -> Result<String, BuildError> {
    if algo != "sha256" {
        return Err(BuildError::AdapterUnsupported(format!(
            "unsupported Nix hash algorithm `{algo}`"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.len() == 64
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(trimmed.to_string());
    }
    if let Some(encoded) = trimmed.strip_prefix("sha256-") {
        let digest = canonical_digest_from_base64("sha256", encoded)?;
        return Ok(digest.value().to_string());
    }
    if let Some(hex) = trimmed.strip_prefix("sha256:") {
        validate_hash_hex(hex)?;
        return Ok(hex.to_string());
    }
    Err(BuildError::GraphInvalid(format!(
        "cannot parse Nix hash `{raw}` for algorithm `{algo}`"
    )))
}

struct ParsedOutput {
    name: String,
    path: String,
    fixed: Option<NixFixedOutput>,
}

struct ParsedDerivation {
    drv_path: String,
    name: String,
    system: PlatformLabel,
    outputs: BTreeMap<String, ParsedOutput>,
    input_drvs: Vec<(String, Vec<String>)>,
    input_srcs: Vec<String>,
    features: Vec<FeatureLabel>,
    fixed_network: bool,
    rebuild_verifiability: RebuildVerifiability,
}

#[derive(Debug)]
enum ClassifiedFailure {
    NotDistributable(String),
    Error(BuildError),
}

impl From<BuildError> for ClassifiedFailure {
    fn from(error: BuildError) -> Self {
        ClassifiedFailure::Error(error)
    }
}

impl From<nod_domain::artifact::ArtifactError> for ClassifiedFailure {
    fn from(error: nod_domain::artifact::ArtifactError) -> Self {
        ClassifiedFailure::Error(BuildError::GraphInvalid(error.to_string()))
    }
}

fn json_object<'a>(
    value: &'a serde_json::Value,
    field: &str,
) -> Result<&'a serde_json::Map<String, serde_json::Value>, ClassifiedFailure> {
    value
        .get(field)
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                "Nix derivation field `{field}` must be an object"
            )))
        })
}

fn parse_derivation(
    drv_path: &str,
    value: &serde_json::Value,
    opt_in_names: &BTreeSet<String>,
) -> Result<ParsedDerivation, ClassifiedFailure> {
    validate_nix_store_path(drv_path)
        .map_err(|error| BuildError::GraphInvalid(error.to_string()))?;
    if !drv_path.ends_with(".drv") {
        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
            "derivation key `{drv_path}` is not a .drv store path"
        ))));
    }
    let object = value.as_object().ok_or_else(|| {
        ClassifiedFailure::Error(BuildError::GraphInvalid(
            "derivation entry must be a JSON object".into(),
        ))
    })?;
    let env = object
        .get("env")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    let env_str = |key: &str| -> Option<String> {
        env.get(key)
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
    };
    if env_str("__impure").is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        || object.get("impure").and_then(serde_json::Value::as_bool) == Some(true)
    {
        return Err(ClassifiedFailure::NotDistributable(
            "impure derivation is not distributable".into(),
        ));
    }
    if env_str("__contentAddressed")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    {
        return Err(ClassifiedFailure::Error(BuildError::AdapterUnsupported(
            "content-addressed derivations require a validated CppNix runtime/adapter; Lix rejects CA derivations".into(),
        )));
    }
    let name = object
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| env_str("name"))
        .ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix derivation missing name".into(),
            ))
        })?;
    validate_text("Nix derivation name", &name, 512)?;
    let system_raw = object
        .get("system")
        .and_then(serde_json::Value::as_str)
        .or_else(|| env.get("system").and_then(serde_json::Value::as_str))
        .ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix derivation missing system".into(),
            ))
        })?;
    let system = PlatformLabel::parse(system_raw)?;
    let builder = object
        .get("builder")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix derivation missing builder".into(),
            ))
        })?;
    if builder.trim().is_empty() {
        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
            "Nix derivation builder must not be empty".into(),
        )));
    }
    if let Some(args) = object.get("args") {
        let Some(args) = args.as_array() else {
            return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix derivation args must be an array".into(),
            )));
        };
        for arg in args {
            if !arg.is_string() {
                return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
                    "Nix derivation args entries must be strings".into(),
                )));
            }
        }
    }
    let outputs_object = json_object(value, "outputs")?;
    if outputs_object.is_empty() {
        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
            "Nix derivation has no outputs".into(),
        )));
    }
    let env_output_hash = env_str("outputHash");
    let env_output_hash_algo = env_str("outputHashAlgo");
    let env_output_hash_mode = env_str("outputHashMode");
    let mut outputs = BTreeMap::new();
    let mut fixed_network = false;
    for (output_name, output_value) in outputs_object {
        OutputName::parse(output_name)?;
        let output_object = output_value.as_object().ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                "Nix derivation output `{output_name}` must be an object"
            )))
        })?;
        let path = output_object
            .get("path")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                    "Nix derivation output `{output_name}` missing path"
                )))
            })?
            .to_string();
        validate_nix_store_path(&path)?;
        if output_object
            .get("ca")
            .is_some_and(|value| !value.is_null())
            || output_object
                .get("contentAddressed")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        {
            return Err(ClassifiedFailure::Error(BuildError::AdapterUnsupported(
                "content-addressed derivations require a validated CppNix runtime/adapter; Lix rejects CA derivations".into(),
            )));
        }
        let output_hash = output_object
            .get("hash")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let output_hash_algo = output_object
            .get("hashAlgo")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let fixed = if let Some(hash_raw) = output_hash.or_else(|| {
            if output_name == "out" {
                env_output_hash.clone()
            } else {
                None
            }
        }) {
            let algo = output_hash_algo
                .or_else(|| env_output_hash_algo.clone())
                .ok_or_else(|| {
                    ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                        "fixed-output derivation output `{output_name}` missing hash algorithm"
                    )))
                })?;
            let mode = env_output_hash_mode.clone().ok_or_else(|| {
                ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                    "fixed-output derivation output `{output_name}` missing outputHashMode"
                )))
            })?;
            let hash = parse_hash_hex(&algo, &hash_raw)?;
            let fixed = NixFixedOutput {
                hash,
                hash_algo: algo,
                hash_mode: mode,
            };
            validate_fixed_output(&fixed)?;
            fixed_network = true;
            Some(fixed)
        } else {
            // A hash-bearing output without env.outputHash is an unsupported
            // CA/floating shape rather than a generic fixed output.
            if output_hash_algo.is_some() && env_output_hash.is_none() {
                return Err(ClassifiedFailure::Error(BuildError::AdapterUnsupported(
                    "content-addressed/floating derivation outputs are unsupported on Lix".into(),
                )));
            }
            None
        };
        outputs.insert(
            output_name.clone(),
            ParsedOutput {
                name: output_name.clone(),
                path,
                fixed,
            },
        );
    }
    let features_raw = env_str("requiredSystemFeatures").unwrap_or_default();
    let mut features = Vec::new();
    for feature in features_raw.split_whitespace() {
        features.push(FeatureLabel::parse(feature)?);
    }
    features.sort();
    features.dedup();
    let mut input_drvs = Vec::new();
    if let Some(input_drvs_value) = object.get("inputDrvs") {
        let Some(input_map) = input_drvs_value.as_object() else {
            return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix derivation inputDrvs must be an object".into(),
            )));
        };
        for (dep_drv, dep_value) in input_map {
            validate_nix_store_path(dep_drv)?;
            if !dep_drv.ends_with(".drv") {
                return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                    "input derivation `{dep_drv}` is not a .drv store path"
                ))));
            }
            let dep_object = dep_value.as_object().ok_or_else(|| {
                ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                    "inputDrvs entry for `{dep_drv}` must be an object"
                )))
            })?;
            if let Some(dynamic) = dep_object
                .get("dynamicOutputs")
                .and_then(serde_json::Value::as_object)
            {
                if !dynamic.is_empty() {
                    return Err(ClassifiedFailure::NotDistributable(
                        "dynamic derivations are not distributable".into(),
                    ));
                }
            }
            let selected_outputs = if let Some(list) = dep_object.get("outputs") {
                let Some(list) = list.as_array() else {
                    return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                        "inputDrvs outputs for `{dep_drv}` must be an array"
                    ))));
                };
                let mut names = Vec::with_capacity(list.len());
                for item in list {
                    let Some(name) = item.as_str() else {
                        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                            "inputDrvs outputs for `{dep_drv}` must be strings"
                        ))));
                    };
                    OutputName::parse(name)?;
                    names.push(name.to_string());
                }
                names
            } else {
                Vec::new()
            };
            input_drvs.push((dep_drv.clone(), selected_outputs));
        }
    }
    input_drvs.sort();
    let mut input_srcs = Vec::new();
    if let Some(value) = object.get("inputSrcs") {
        let Some(list) = value.as_array() else {
            return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix derivation inputSrcs must be an array".into(),
            )));
        };
        for item in list {
            let Some(path) = item.as_str() else {
                return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
                    "Nix derivation inputSrcs entries must be strings".into(),
                )));
            };
            validate_nix_store_path(path)?;
            input_srcs.push(path.to_string());
        }
    }
    input_srcs.sort();
    input_srcs.dedup();
    let is_fixed = fixed_network || outputs.values().any(|output| output.fixed.is_some());
    let rebuild_verifiability = if is_fixed {
        RebuildVerifiability::ContentAddressed
    } else if opt_in_names.contains(&name) {
        RebuildVerifiability::Comparable
    } else {
        RebuildVerifiability::NotSupported
    };
    Ok(ParsedDerivation {
        drv_path: drv_path.to_string(),
        name,
        system,
        outputs,
        input_drvs,
        input_srcs,
        features,
        fixed_network: is_fixed,
        rebuild_verifiability,
    })
}

fn normalize_derivation_locator(raw: &str) -> Result<String, ClassifiedFailure> {
    let full = if raw.starts_with("/nix/store/") {
        raw.to_string()
    } else {
        format!("/nix/store/{raw}")
    };
    validate_nix_store_path(&full)
        .map_err(|error| ClassifiedFailure::Error(BuildError::GraphInvalid(error.to_string())))?;
    Ok(full)
}

fn normalize_format4_entry(
    value: &serde_json::Value,
) -> Result<serde_json::Value, ClassifiedFailure> {
    let mut object = value
        .as_object()
        .ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(
                "derivation entry must be a JSON object".into(),
            ))
        })?
        .clone();
    if let Some(inputs) = object.remove("inputs") {
        let inputs = inputs.as_object().ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix derivation inputs must be an object".into(),
            ))
        })?;
        if !object.contains_key("inputDrvs") {
            let mut normalized = serde_json::Map::new();
            if let Some(raw_drvs) = inputs.get("drvs") {
                let drvs = raw_drvs.as_object().ok_or_else(|| {
                    ClassifiedFailure::Error(BuildError::GraphInvalid(
                        "Nix derivation inputs.drvs must be an object".into(),
                    ))
                })?;
                for (drv, entry) in drvs {
                    normalized.insert(normalize_derivation_locator(drv)?, entry.clone());
                }
            }
            object.insert("inputDrvs".into(), serde_json::Value::Object(normalized));
        }
        if !object.contains_key("inputSrcs") {
            let mut srcs = Vec::new();
            if let Some(raw_srcs) = inputs.get("srcs") {
                let entries = raw_srcs.as_array().ok_or_else(|| {
                    ClassifiedFailure::Error(BuildError::GraphInvalid(
                        "Nix derivation inputs.srcs must be an array".into(),
                    ))
                })?;
                for entry in entries {
                    let raw = entry.as_str().ok_or_else(|| {
                        ClassifiedFailure::Error(BuildError::GraphInvalid(
                            "Nix derivation inputs.srcs entries must be strings".into(),
                        ))
                    })?;
                    srcs.push(serde_json::Value::String(normalize_derivation_locator(
                        raw,
                    )?));
                }
            }
            object.insert("inputSrcs".into(), serde_json::Value::Array(srcs));
        }
    }
    if let Some(outputs) = object
        .get_mut("outputs")
        .and_then(serde_json::Value::as_object_mut)
    {
        for output in outputs.values_mut() {
            let Some(output) = output.as_object_mut() else {
                continue;
            };
            if let Some(path) = output.get_mut("path") {
                if let Some(raw) = path.as_str() {
                    *path = serde_json::Value::String(normalize_derivation_locator(raw)?);
                }
            }
        }
    }
    Ok(serde_json::Value::Object(object))
}

fn parse_derivation_graph(
    raw_json: &str,
    opt_in_names: &BTreeSet<String>,
) -> Result<BTreeMap<String, ParsedDerivation>, ClassifiedFailure> {
    let value: serde_json::Value = serde_json::from_str(raw_json).map_err(|error| {
        ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
            "cannot parse nix derivation show JSON: {error}"
        )))
    })?;
    let Some(object) = value.as_object() else {
        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
            "nix derivation show JSON must be an object".into(),
        )));
    };
    let format4 = object.get("derivations").is_some();
    let entries = if let Some(derivations) = object.get("derivations") {
        derivations.as_object().ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(
                "nix derivation show derivations field must be an object".into(),
            ))
        })?
    } else {
        object
    };
    let mut parsed = BTreeMap::new();
    for (raw_drv_path, entry) in entries {
        let drv_path = if format4 {
            normalize_derivation_locator(raw_drv_path)?
        } else {
            raw_drv_path.clone()
        };
        let normalized = if format4 && entry.get("inputs").is_some() {
            normalize_format4_entry(entry)?
        } else {
            entry.clone()
        };
        parsed.insert(
            drv_path.clone(),
            parse_derivation(&drv_path, &normalized, opt_in_names)?,
        );
    }
    Ok(parsed)
}

fn installable_for(source_locator: &str, target: &str) -> String {
    let target = target.trim();
    if target.starts_with('/') {
        return target.to_string();
    }
    let source = source_locator.trim();
    if source.ends_with('#') {
        format!("{source}{target}")
    } else {
        format!("{source}#{target}")
    }
}

fn classify_nix_stderr(stderr: &str, context: &str) -> ClassifiedFailure {
    let detail = sanitize_detail(stderr, 2000);
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("ca derivations are not supported")
        || lower.contains("content-addressed derivations are not supported")
        || (lower.contains("content-addressed") && lower.contains("not supported"))
    {
        return ClassifiedFailure::Error(BuildError::AdapterUnsupported(format!(
            "Nix/Lix runtime rejected content-addressed derivations ({context}); CppNix CA support requires a validated runtime: {detail}"
        )));
    }
    if lower.contains("impure derivations are not supported") || lower.contains("__impure") {
        return ClassifiedFailure::NotDistributable(format!(
            "impure derivation is not distributable ({context}): {detail}"
        ));
    }
    if lower.contains("dynamic-derivations") || lower.contains("dynamic derivation") {
        return ClassifiedFailure::NotDistributable(format!(
            "dynamic derivations are not distributable ({context}): {detail}"
        ));
    }
    if lower.contains("allow-import-from-derivation") || lower.contains("import-from-derivation") {
        return ClassifiedFailure::NotDistributable(format!(
            "import-from-derivation (IFD) is not distributable ({context}): {detail}"
        ));
    }
    if lower.contains("currentsystem") || lower.contains("impure evaluation") {
        return ClassifiedFailure::NotDistributable(format!(
            "impure/currentSystem evaluation is not distributable in pure mode ({context}): {detail}"
        ));
    }
    if lower.contains("experimental feature") && lower.contains("unknown") {
        return ClassifiedFailure::Error(BuildError::AdapterUnsupported(format!(
            "Nix runtime feature unsupported ({context}): {detail}"
        )));
    }
    ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
        "Nix graph extraction failed ({context}): {detail}"
    )))
}

async fn run_command_with_timeout(
    program: &str,
    args: &[String],
    timeout_secs: u64,
) -> Result<String, ClassifiedFailure> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), command.output())
        .await
        .map_err(|_| {
            ClassifiedFailure::Error(BuildError::Timeout(format!(
                "`{program} {}` exceeded {timeout_secs}s",
                args.join(" ")
            )))
        })?
        .map_err(|error| {
            ClassifiedFailure::Error(BuildError::AdapterUnsupported(format!(
                "cannot launch `{program}`: {error}"
            )))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(classify_nix_stderr(
            &stderr,
            &format!("{program} {}", args.join(" ")),
        ));
    }
    if output.stdout.len() > 64 * 1024 * 1024 {
        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
            "`{program}` output exceeds 64 MiB"
        ))));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Nix graph planner.
#[derive(Debug, Clone)]
pub struct NixBuildPlanner {
    config: Arc<NixAdapterConfig>,
}

impl NixBuildPlanner {
    /// Creates a planner with the given adapter config.
    pub fn new(config: Arc<NixAdapterConfig>) -> Self {
        Self { config }
    }

    fn eval_options(&self) -> Vec<String> {
        let mut args = self.config.store_args();
        args.extend([
            "--option".into(),
            "allow-import-from-derivation".into(),
            "false".into(),
            "--option".into(),
            "eval-cache".into(),
            "false".into(),
            "--option".into(),
            "substituters".into(),
            "".into(),
        ]);
        args
    }

    async fn resolve_top_drv(
        &self,
        installable: &str,
        options: &[String],
    ) -> Result<String, ClassifiedFailure> {
        let mut args = vec!["path-info".to_string(), "--derivation".into()];
        args.extend(options.iter().cloned());
        args.push(installable.to_string());
        let stdout = run_command_with_timeout(
            &self.config.nix_program,
            &args,
            self.config.eval_timeout_secs,
        )
        .await?;
        let drv_path = stdout
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .ok_or_else(|| {
                ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                    "nix path-info --derivation returned no path for `{installable}`"
                )))
            })?
            .to_string();
        validate_nix_store_path(&drv_path)?;
        if !drv_path.ends_with(".drv") {
            return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                "nix path-info --derivation returned non-.drv path `{drv_path}`"
            ))));
        }
        Ok(drv_path)
    }

    async fn plan_inner(
        &self,
        request: &BuildRequest,
        config: &BuildPlannerConfig,
    ) -> Result<BuildPlannerOutcome, ClassifiedFailure> {
        request.validate()?;
        if request.constraints.allow_impure_evaluation {
            return Err(ClassifiedFailure::NotDistributable(
                "impure evaluation was explicitly requested and is never used by the Nix planner"
                    .into(),
            ));
        }
        let source_locator = request.source.locator.as_deref().ok_or_else(|| {
            ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix planner requires a pinned source locator".into(),
            ))
        })?;
        if source_locator.trim().is_empty() {
            return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(
                "Nix planner source locator is empty".into(),
            )));
        }
        let opt_in_names = parse_opt_in_names(config)?;
        let options = self.eval_options();
        let mut merged: BTreeMap<String, ParsedDerivation> = BTreeMap::new();
        let mut roots: Vec<String> = Vec::new();
        for target in &request.targets {
            let installable = installable_for(source_locator, target.as_str());
            let mut show_args = vec!["derivation".to_string(), "show".into(), "-r".into()];
            show_args.extend(options.iter().cloned());
            show_args.push(installable.clone());
            let stdout = run_command_with_timeout(
                &self.config.nix_program,
                &show_args,
                self.config.eval_timeout_secs,
            )
            .await?;
            let parsed = parse_derivation_graph(&stdout, &opt_in_names)?;
            let top_drv = self.resolve_top_drv(&installable, &options).await?;
            if !parsed.contains_key(&top_drv) {
                return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                    "top-level derivation `{top_drv}` is missing from the extracted graph"
                ))));
            }
            roots.push(top_drv);
            for (drv_path, derivation) in parsed {
                match merged.get(&drv_path) {
                    Some(existing)
                        if existing.system != derivation.system
                            || existing.name != derivation.name
                            || existing.outputs.len() != derivation.outputs.len()
                            || existing.outputs.iter().any(|(name, output)| {
                                derivation.outputs.get(name).is_none_or(|other| {
                                    other.path != output.path || other.fixed != output.fixed
                                })
                            }) =>
                    {
                        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                            "conflicting derivation metadata for `{drv_path}`"
                        ))));
                    }
                    _ => {
                        merged.insert(drv_path, derivation);
                    }
                }
            }
        }
        roots.sort();
        roots.dedup();
        if merged.len() > request.constraints.max_steps || merged.len() > MAX_GRAPH_STEPS {
            return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                "extracted graph has {} steps, limit is {}",
                merged.len(),
                request.constraints.max_steps.min(MAX_GRAPH_STEPS)
            ))));
        }
        let mut step_ids: BTreeMap<String, nod_domain::build::StepId> = BTreeMap::new();
        for drv_path in merged.keys() {
            step_ids.insert(drv_path.clone(), step_id_for_drv_path(drv_path)?);
        }
        let adapter_id = BuildSystemId::parse(NIX_ADAPTER_ID).expect("built-in adapter id valid");
        let action_kind = ActionKind::parse(NIX_ACTION_KIND).expect("built-in action kind valid");
        let mut steps = Vec::with_capacity(merged.len());
        for derivation in merged.values() {
            let step_id = step_ids[&derivation.drv_path].clone();
            if derivation.fixed_network && !request.constraints.allow_fixed_output {
                return Err(ClassifiedFailure::NotDistributable(format!(
                    "step `{}` ({}) is a fixed-output/network derivation but the request did not allow fixed-output policy",
                    step_id, derivation.name
                )));
            }
            let mut inputs: Vec<BuildInput> = Vec::new();
            let mut depends_on: Vec<nod_domain::build::StepId> = Vec::new();
            let mut input_drv_paths: Vec<String> = Vec::new();
            let mut input_output_paths: Vec<String> = Vec::new();
            for (dep_drv, selected) in &derivation.input_drvs {
                let Some(dep) = merged.get(dep_drv) else {
                    return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                        "derivation `{}` references missing input derivation `{dep_drv}`",
                        derivation.drv_path
                    ))));
                };
                let dep_step_id = step_ids[dep_drv].clone();
                input_drv_paths.push(dep_drv.clone());
                depends_on.push(dep_step_id.clone());
                let selected_names: Vec<String> = if selected.is_empty() {
                    dep.outputs.keys().cloned().collect()
                } else {
                    selected.clone()
                };
                for output_name in selected_names {
                    let Some(dep_output) = dep.outputs.get(&output_name) else {
                        return Err(ClassifiedFailure::Error(BuildError::GraphInvalid(format!(
                            "derivation `{}` references missing output `{output_name}` of `{dep_drv}`",
                            derivation.drv_path
                        ))));
                    };
                    inputs.push(BuildInput::StepOutput {
                        step_id: dep_step_id.clone(),
                        output: OutputName::parse(&output_name)?,
                    });
                    input_output_paths.push(dep_output.path.clone());
                }
            }
            for source_path in &derivation.input_srcs {
                inputs.push(BuildInput::External {
                    locator: source_path.clone(),
                    digest: None,
                });
            }
            // The derivation metadata itself must be transferable to a remote
            // builder (its closure includes input derivations and sources).
            inputs.push(BuildInput::External {
                locator: derivation.drv_path.clone(),
                digest: None,
            });
            input_drv_paths.sort();
            input_drv_paths.dedup();
            input_output_paths.sort();
            input_output_paths.dedup();
            let mut outputs_payload: Vec<NixOutputPayload> = Vec::new();
            let mut output_specs: Vec<BuildOutputSpec> = Vec::new();
            for output in derivation.outputs.values() {
                let expected_identity = output
                    .fixed
                    .as_ref()
                    .map(|fixed| CanonicalDigest::new(&fixed.hash_algo, &fixed.hash))
                    .transpose()?;
                let mut hints = BTreeMap::new();
                if let Some(fixed) = &output.fixed {
                    hints.insert("content_mode".into(), fixed.hash_mode.clone());
                    hints.insert("hash_algo".into(), fixed.hash_algo.clone());
                }
                outputs_payload.push(NixOutputPayload {
                    name: output.name.clone(),
                    path: output.path.clone(),
                    fixed_output: output.fixed.clone(),
                });
                output_specs.push(BuildOutputSpec {
                    name: OutputName::parse(&output.name)?,
                    expected_identity,
                    verification_hints: hints,
                });
            }
            outputs_payload.sort_by(|left, right| left.name.cmp(&right.name));
            let payload = NixActionPayload {
                schema_version: NIX_ACTION_SCHEMA_VERSION,
                drv_path: derivation.drv_path.clone(),
                derivation_name: derivation.name.clone(),
                system: derivation.system.as_str().to_string(),
                outputs: outputs_payload,
                input_drv_paths,
                input_output_paths,
                input_src_paths: derivation.input_srcs.clone(),
                required_features: derivation
                    .features
                    .iter()
                    .map(FeatureLabel::as_str)
                    .map(ToOwned::to_owned)
                    .collect(),
            };
            let payload_bytes = canonical_build_json(&payload)?;
            let action = ActionEnvelope::new(
                adapter_id.clone(),
                action_kind.clone(),
                NIX_ACTION_SCHEMA_VERSION,
                payload_bytes,
            )?;
            let requirements = BuildRequirements {
                systems: vec![derivation.system.clone()],
                features: derivation.features.clone(),
                slots: 1,
                resources: Default::default(),
                network: if derivation.fixed_network {
                    NetworkPolicy::FixedOutput
                } else {
                    NetworkPolicy::None
                },
                isolation: IsolationPolicy::Sandboxed,
                timeout_ms: None,
                rebuild_verifiability: derivation.rebuild_verifiability,
            };
            steps.push(BuildStep {
                id: step_id,
                action,
                inputs,
                depends_on,
                outputs: output_specs,
                requirements,
                metadata: BTreeMap::new(),
            });
        }
        let mut targets = Vec::new();
        for root in &roots {
            let derivation = &merged[root];
            let step_id = step_ids[root].clone();
            for output in derivation.outputs.keys() {
                targets.push(OutputRef {
                    step_id: step_id.clone(),
                    output: OutputName::parse(output)?,
                });
            }
        }
        let mut metadata = BTreeMap::new();
        metadata.insert("nix.graph_surface".into(), "derivation-show-r".into());
        metadata.insert(
            "nix.eval_cache".into(),
            "disabled-for-fresh-ifd-detection".into(),
        );
        metadata.insert("nix.ifd_policy".into(), "disabled".into());
        let graph = BuildGraph::new(
            request.source.clone(),
            adapter_id,
            NIX_ADAPTER_VERSION,
            BUILD_DESCRIPTOR_SCHEMA_VERSION,
            steps,
            targets,
            metadata,
            None,
        )?;
        graph.validate()?;
        Ok(BuildPlannerOutcome::distributable(graph))
    }
}

#[async_trait]
impl BuildPlannerPort for NixBuildPlanner {
    async fn plan(
        &self,
        request: &nod_domain::build::BuildRequest,
        config: &BuildPlannerConfig,
    ) -> Result<BuildPlannerOutcome, NodError> {
        match self.plan_inner(request, config).await {
            Ok(outcome) => Ok(outcome),
            Err(ClassifiedFailure::NotDistributable(reason)) => {
                let detail = sanitize_detail(&reason, 2000);
                Ok(BuildPlannerOutcome::not_distributable(
                    detail.clone(),
                    nod_domain::build::BuildFallback::single_builder_closure(detail),
                ))
            }
            Err(ClassifiedFailure::Error(error)) => Err(build_error(error)),
        }
    }
}

fn action_executable_support(request: &BuildStepExecutionRequest) -> Result<(), NodError> {
    let descriptor = nix_descriptor();
    if !descriptor.supports_verification(request.verification) {
        return Err(build_error(BuildError::VerificationUnsupported(format!(
            "Nix adapter does not support verification mode `{}`",
            request.verification.as_str()
        ))));
    }
    if !descriptor.supports_action(
        &ActionKind::parse(NIX_ACTION_KIND).expect("built-in action kind valid"),
        NIX_ACTION_SCHEMA_VERSION,
    ) {
        return Err(build_error(BuildError::AdapterUnsupported(
            "Nix action schema unavailable".into(),
        )));
    }
    if !descriptor.supports_isolation(request.step.requirements.isolation) {
        return Err(build_error(BuildError::FeatureUnsupported(format!(
            "Nix adapter does not support isolation `{}`",
            request.step.requirements.isolation.as_str()
        ))));
    }
    if !descriptor.supports_network(request.step.requirements.network) {
        return Err(build_error(BuildError::FeatureUnsupported(format!(
            "Nix adapter does not support network policy `{}`",
            request.step.requirements.network.as_str()
        ))));
    }
    Ok(())
}

async fn run_build_command(
    program: &str,
    args: &[String],
    timeout: Option<Duration>,
    cancellation: &ArtifactCancellation,
) -> Result<Result<String, String>, BuildError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let future = command.output();
    tokio::pin!(future);
    let deadline = timeout.map(|duration| Instant::now() + duration);
    loop {
        if cancellation.is_cancelled() {
            return Err(BuildError::Cancelled("build execution cancelled".into()));
        }
        let sleep = tokio::time::sleep(Duration::from_millis(50));
        tokio::pin!(sleep);
        tokio::select! {
            result = &mut future => {
                let output = result.map_err(|error| {
                    BuildError::AdapterUnsupported(format!("cannot launch `{program}`: {error}"))
                })?;
                if output.status.success() {
                    return Ok(Ok(String::from_utf8_lossy(&output.stdout).to_string()));
                }
                let stderr = sanitize_detail(&String::from_utf8_lossy(&output.stderr), 2000);
                let stdout = sanitize_detail(&String::from_utf8_lossy(&output.stdout), 1000);
                let detail = if stderr.is_empty() { stdout } else { stderr };
                return Ok(Err(format!(
                    "`{program}` exited with {}: {detail}",
                    output.status
                )));
            }
            _ = &mut sleep => {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(BuildError::Timeout(format!(
                        "`{program}` exceeded build timeout"
                    )));
                }
            }
        }
    }
}

fn gc_root_lease_label(
    graph_digest: &GraphDigest,
    step_id: &nod_domain::build::StepId,
    attempt: u32,
    lease: Option<&BuildLeaseIdentity>,
) -> String {
    let lease_id = lease.map(|lease| lease.lease_id.as_str()).unwrap_or("");
    let hash = ArtifactHash::of_bytes(
        format!("{graph_digest}\0{step_id}\0{attempt}\0{lease_id}").as_bytes(),
    )
    .to_hex();
    format!("build-{}", &hash[..48])
}

/// Local Nix step executor.
pub struct NixBuildExecutor {
    config: Arc<NixAdapterConfig>,
    store: Arc<LocalNixStoreAdapter>,
    distribution: Arc<dyn StorePathDistributionPort>,
    signer: Arc<NodeKeypair>,
}

impl NixBuildExecutor {
    /// Creates an executor with local store, core store-path distribution
    /// service (input materialization/output publication) and builder signing
    /// key.
    pub fn new(
        config: Arc<NixAdapterConfig>,
        store: Arc<LocalNixStoreAdapter>,
        distribution: Arc<dyn StorePathDistributionPort>,
        signer: Arc<NodeKeypair>,
    ) -> Self {
        Self {
            config,
            store,
            distribution,
            signer,
        }
    }

    fn build_failed_result(
        &self,
        request: &BuildStepExecutionRequest,
        status: BuildStepResultStatus,
        error: &BuildError,
        usage: BuildUsage,
        started: Instant,
    ) -> BuildStepResult {
        let mut usage = usage;
        usage.wall_time_ms = usage
            .wall_time_ms
            .saturating_add(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        let mut result = BuildStepResult::failed(
            request.graph_digest.clone(),
            request.step.id.clone(),
            request.attempt,
            request.builder_node_id,
            status,
            error,
            usage,
        );
        result.campaign_id = request.campaign_id.clone();
        result.plan_hash = request.plan_hash.clone();
        result.lease_id = request.lease.as_ref().map(|lease| lease.lease_id.clone());
        result.fencing_token = request.lease.as_ref().map(|lease| lease.fencing_token);
        if let Err(sign_error) = result.sign(&self.signer) {
            let failure = nod_domain::build::BuildFailure::from_error(&sign_error);
            result.failure = Some(failure);
        }
        result
    }

    async fn materialize_inputs(
        &self,
        request: &BuildStepExecutionRequest,
    ) -> Result<u64, NodError> {
        let mut bytes_in = 0u64;
        for materialization in &request.input_artifacts {
            materialization.validate().map_err(NodError::from)?;
            match &materialization.reference {
                BuildContentRef::StoreClosure(reference) => {
                    let report = self
                        .distribution
                        .materialize_closure(reference)
                        .await
                        .map_err(|error| {
                            build_error(BuildError::InputUnavailable(format!(
                                "cannot materialize store closure input {}: {error}",
                                reference.root
                            )))
                        })?;
                    bytes_in = bytes_in.saturating_add(report.bytes_downloaded);
                    if !self.store.has_store_path(&reference.root).await? {
                        return Err(build_error(BuildError::InputUnavailable(format!(
                            "input store closure {} is not present after materialization",
                            reference.root
                        ))));
                    }
                }
                BuildContentRef::Artifact(artifact) => {
                    if let Some(locator) = &artifact.native_locator {
                        if self.store.has_store_path(locator).await? {
                            continue;
                        }
                    }
                    return Err(build_error(BuildError::InputUnavailable(format!(
                        "generic artifact input {} has no materialized store path for the Nix executor",
                        artifact.content_hash
                    ))));
                }
            }
        }
        Ok(bytes_in)
    }

    async fn verify_inputs_present(&self, payload: &NixActionPayload) -> Result<(), NodError> {
        let mut required: BTreeSet<&str> = BTreeSet::new();
        required.insert(payload.drv_path.as_str());
        for path in &payload.input_drv_paths {
            required.insert(path.as_str());
        }
        for path in &payload.input_output_paths {
            required.insert(path.as_str());
        }
        for path in &payload.input_src_paths {
            required.insert(path.as_str());
        }
        for path in required {
            if !self.store.has_store_path(path).await? {
                return Err(build_error(BuildError::InputUnavailable(format!(
                    "required input `{path}` is missing from the local store"
                ))));
            }
        }
        Ok(())
    }

    async fn collect_input_digests(
        &self,
        payload: &NixActionPayload,
        step: &BuildStep,
    ) -> Vec<CanonicalDigest> {
        let mut digests = Vec::new();
        for input in &step.inputs {
            if let BuildInput::Artifact(artifact) = input {
                digests.push(CanonicalDigest::blake3_content(&artifact.content_hash));
            }
            if let BuildInput::External {
                digest: Some(digest),
                ..
            } = input
            {
                digests.push(digest.clone());
            }
        }
        for path in payload
            .input_output_paths
            .iter()
            .chain(payload.input_src_paths.iter())
        {
            if let Ok(digest) = canonical_nar_digest(&self.store, path).await {
                digests.push(digest);
            }
        }
        digests.sort();
        digests.dedup();
        digests
    }
}

#[async_trait]
impl BuildStepExecutorPort for NixBuildExecutor {
    async fn execute(
        &self,
        request: &BuildStepExecutionRequest,
    ) -> Result<BuildStepResult, NodError> {
        request.validate().map_err(NodError::from)?;
        action_executable_support(request)?;
        if self.signer.node_id() != request.builder_node_id {
            return Err(build_error(BuildError::StateInconsistent(
                "execution builder_node_id does not match configured signing key".into(),
            )));
        }
        let payload = parse_nix_action_payload(&request.step).map_err(NodError::from)?;
        validate_payload_against_step(&payload, &request.step).map_err(NodError::from)?;
        if payload
            .outputs
            .iter()
            .any(|output| output.fixed_output.is_some())
            && !request.step.requirements.network.allows_fixed_output()
        {
            return Err(build_error(BuildError::FeatureUnsupported(
                "fixed-output step requires explicit FixedOutput network policy".into(),
            )));
        }
        let available = self.store.available_bytes().await?;
        if available < self.config.min_free_bytes {
            return Err(build_error(BuildError::DiskFull(format!(
                "store filesystem has {available} bytes available, below minimum {}",
                self.config.min_free_bytes
            ))));
        }
        let started = Instant::now();
        let mut usage = BuildUsage {
            attempts: 1,
            ..BuildUsage::default()
        };
        let bytes_in = self.materialize_inputs(request).await?;
        usage.bytes_in = bytes_in;
        self.verify_inputs_present(&payload).await?;
        if request.cancellation.is_cancelled() {
            return Ok(self.build_failed_result(
                request,
                BuildStepResultStatus::Cancelled,
                &BuildError::Cancelled("build execution cancelled".into()),
                usage,
                started,
            ));
        }
        let timeout = request.effective_timeout_ms().map(Duration::from_millis);
        let mut args = self.config.store_args();
        args.extend([
            "--realise".into(),
            payload.drv_path.clone(),
            "--option".into(),
            "substituters".into(),
            "".into(),
            "--option".into(),
            "fallback".into(),
            "false".into(),
            "--option".into(),
            "sandbox".into(),
            "true".into(),
        ]);
        let command_result = run_build_command(
            &self.config.nix_store_program,
            &args,
            timeout,
            &request.cancellation,
        )
        .await;
        match command_result {
            Err(error) => {
                let status = match &error {
                    BuildError::Timeout(_) => BuildStepResultStatus::TimedOut,
                    BuildError::Cancelled(_) => BuildStepResultStatus::Cancelled,
                    _ => BuildStepResultStatus::Failed,
                };
                return Ok(self.build_failed_result(request, status, &error, usage, started));
            }
            Ok(Err(detail)) => {
                let error = BuildError::ExecutionFailed(detail);
                return Ok(self.build_failed_result(
                    request,
                    BuildStepResultStatus::Failed,
                    &error,
                    usage,
                    started,
                ));
            }
            Ok(Ok(_)) => {}
        }
        let verified_outputs =
            match verify_produced_outputs(&self.store, &payload, &request.step).await {
                Ok(outputs) => outputs,
                Err(error) => {
                    return Ok(self.build_failed_result(
                        request,
                        BuildStepResultStatus::Failed,
                        &error,
                        usage,
                        started,
                    ));
                }
            };
        let output_paths: Vec<String> = verified_outputs
            .iter()
            .map(|(output, _)| output.path.clone())
            .collect();
        let lease_label = gc_root_lease_label(
            &request.graph_digest,
            &request.step.id,
            request.attempt,
            request.lease.as_ref(),
        );
        let gc_lease = match self
            .store
            .acquire_gc_root_lease(&lease_label, &output_paths)
            .await
        {
            Ok(lease) => lease,
            Err(error) => {
                let build_error = BuildError::OutputCorrupt(format!(
                    "cannot acquire GC-root lease for outputs: {error}"
                ));
                return Ok(self.build_failed_result(
                    request,
                    BuildStepResultStatus::Failed,
                    &build_error,
                    usage,
                    started,
                ));
            }
        };
        let input_digests = self.collect_input_digests(&payload, &request.step).await;
        let action_digest = request
            .step
            .action
            .action_digest()
            .map_err(NodError::from)?;
        let verification_record = match request.verification {
            VerificationMode::RebuildVerify => VerificationRecord::pending(
                VerificationMode::RebuildVerify,
                "canonical digests computed locally; independent rebuild comparison required",
            ),
            mode => VerificationRecord::verified(mode),
        };
        let mut evidence = Vec::with_capacity(verified_outputs.len());
        let mut export_failure: Option<BuildError> = None;
        let publication_owner = format!(
            "build-{}",
            ArtifactHash::of_bytes(
                format!(
                    "{}\0{}\0{}\0{}",
                    request
                        .campaign_id
                        .as_ref()
                        .map(|id| id.as_str())
                        .unwrap_or("local"),
                    request.step.id,
                    request.attempt,
                    request
                        .lease
                        .as_ref()
                        .map(|lease| lease.lease_id.as_str())
                        .unwrap_or("none")
                )
                .as_bytes()
            )
            .to_hex()
        );
        for (output, canonical_digest) in &verified_outputs {
            let output_name = match OutputName::parse(&output.name) {
                Ok(name) => name,
                Err(error) => {
                    export_failure = Some(error);
                    break;
                }
            };
            let reference = match self
                .distribution
                .publish_closure(
                    &output.path,
                    &publication_owner,
                    Some(self.distribution.publication_ttl_secs()),
                )
                .await
            {
                Ok(reference) => reference,
                Err(error) => {
                    export_failure = Some(BuildError::OutputCorrupt(format!(
                        "cannot publish output `{}` store closure: {error}",
                        output_name
                    )));
                    break;
                }
            };
            let summary = match self.distribution.closure_summary(&output.path).await {
                Ok(summary) => summary,
                Err(error) => {
                    export_failure = Some(BuildError::OutputCorrupt(format!(
                        "cannot summarize output `{}` store closure: {error}",
                        output_name
                    )));
                    break;
                }
            };
            usage.outputs_size_bytes = usage
                .outputs_size_bytes
                .saturating_add(summary.total_nar_bytes);
            usage.bytes_out = usage.bytes_out.saturating_add(summary.total_nar_bytes);
            usage.outputs_count = usage.outputs_count.saturating_add(1);
            let mut item = BuildOutputEvidence {
                output: output_name,
                reference: BuildContentRef::StoreClosure(reference),
                canonical_digest: canonical_digest.clone(),
                provenance: BuildProvenance {
                    step_id: request.step.id.clone(),
                    graph_digest: request.graph_digest.clone(),
                    builder_node_id: request.builder_node_id,
                    adapter_id: BuildSystemId::parse(NIX_ADAPTER_ID)
                        .expect("built-in adapter id valid"),
                    action_digest,
                    input_digests: input_digests.clone(),
                    lease_id: request.lease.as_ref().map(|lease| lease.lease_id.clone()),
                    fencing_token: request.lease.as_ref().map(|lease| lease.fencing_token),
                },
                verification: verification_record.clone(),
                builder_signature: None,
            };
            item.normalize();
            if let Err(error) = item.sign(&self.signer) {
                export_failure = Some(error);
                break;
            }
            evidence.push(item);
        }
        if let Some(error) = export_failure {
            let _ = self.store.release_gc_root_lease(&gc_lease).await;
            return Ok(self.build_failed_result(
                request,
                BuildStepResultStatus::Failed,
                &error,
                usage,
                started,
            ));
        }
        usage.wall_time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut result = BuildStepResult::succeeded(
            request.graph_digest.clone(),
            request.step.id.clone(),
            request.attempt,
            request.builder_node_id,
            evidence,
            usage,
        );
        result.campaign_id = request.campaign_id.clone();
        result.plan_hash = request.plan_hash.clone();
        result.lease_id = request.lease.as_ref().map(|lease| lease.lease_id.clone());
        result.fencing_token = request.lease.as_ref().map(|lease| lease.fencing_token);
        result.gc_root_leases = vec![gc_lease];
        result.validate().map_err(NodError::from)?;
        result.sign(&self.signer).map_err(NodError::from)?;
        Ok(result)
    }
}

/// Nix output verifier and canonical digest provider.
pub struct NixBuildVerifier {
    store: Arc<LocalNixStoreAdapter>,
}

impl NixBuildVerifier {
    /// Creates a verifier over the local Nix store adapter.
    pub fn new(store: Arc<LocalNixStoreAdapter>) -> Self {
        Self { store }
    }

    async fn verify_result_evidence(
        &self,
        request: &BuildVerificationRequest,
        payload: &NixActionPayload,
    ) -> Result<Vec<CanonicalOutputDigest>, BuildError> {
        let result = &request.result;
        if result.status != BuildStepResultStatus::Succeeded {
            return Err(BuildError::VerificationFailed(format!(
                "cannot verify a non-successful step result (status {:?})",
                result.status
            )));
        }
        result.verify_signature()?;
        let action_digest = request.step.action.action_digest()?;
        let mut digests = Vec::new();
        for spec in &request.step.outputs {
            let payload_output = payload
                .outputs
                .iter()
                .find(|output| output.name == spec.name.as_str())
                .ok_or_else(|| {
                    BuildError::OutputMismatch(format!(
                        "step output `{}` is missing from Nix action payload",
                        spec.name
                    ))
                })?;
            let evidence = result
                .outputs
                .iter()
                .find(|output| output.output == spec.name)
                .ok_or_else(|| {
                    BuildError::VerificationFailed(format!(
                        "step result is missing evidence for output `{}`",
                        spec.name
                    ))
                })?;
            evidence.verify_signature()?;
            if evidence.provenance.step_id != request.step.id
                || evidence.provenance.graph_digest != request.graph_digest
                || evidence.provenance.builder_node_id != result.builder_node_id
                || evidence.provenance.adapter_id.as_str() != NIX_ADAPTER_ID
                || evidence.provenance.action_digest != action_digest
            {
                return Err(BuildError::VerificationFailed(format!(
                    "output `{}` provenance does not match step/result identity",
                    spec.name
                )));
            }
            let BuildContentRef::StoreClosure(closure_reference) = &evidence.reference else {
                return Err(BuildError::OutputMismatch(format!(
                    "output `{}` evidence must carry a store closure reference",
                    spec.name
                )));
            };
            closure_reference
                .validate()
                .map_err(|error| BuildError::OutputMismatch(error.to_string()))?;
            let native_locator = closure_reference.root.as_str();
            if native_locator != payload_output.path {
                return Err(BuildError::OutputMismatch(format!(
                    "output `{}` closure root `{native_locator}` does not match declared path `{}`",
                    spec.name, payload_output.path
                )));
            }
            let local_present = self
                .store
                .has_store_path(native_locator)
                .await
                .map_err(|error| BuildError::OutputMismatch(error.to_string()))?;
            let computed = if local_present {
                verify_output_content_identity(&self.store, native_locator, spec).await?;
                let computed = canonical_nar_digest(&self.store, native_locator).await?;
                if computed != evidence.canonical_digest {
                    return Err(BuildError::OutputCorrupt(format!(
                        "output `{}` canonical digest {} does not match evidence {}",
                        spec.name, computed, evidence.canonical_digest
                    )));
                }
                computed
            } else if request.verification == VerificationMode::RebuildVerify {
                // RebuildVerify on the coordinator verifies the remote closure
                // digest without importing the output path into the local
                // store; the coordinator's remote streaming check binds this
                // signed canonical digest to the source closure.
                evidence.canonical_digest.clone()
            } else {
                return Err(BuildError::OutputMismatch(format!(
                    "output `{}` store path `{native_locator}` is not present in the local store",
                    spec.name
                )));
            };
            match request.verification {
                VerificationMode::TrustedBuilder => {
                    if !evidence.verification.verified
                        || !evidence
                            .verification
                            .mode
                            .satisfies(VerificationMode::TrustedBuilder)
                    {
                        return Err(BuildError::VerificationFailed(format!(
                            "output `{}` is not verified for trusted-builder mode",
                            spec.name
                        )));
                    }
                }
                VerificationMode::ContentAddressed => {
                    if spec.expected_identity.is_none() {
                        return Err(BuildError::VerificationUnsupported(format!(
                            "output `{}` has no expected content identity for content-addressed mode",
                            spec.name
                        )));
                    }
                    if !evidence.verification.verified
                        || !evidence
                            .verification
                            .mode
                            .satisfies(VerificationMode::ContentAddressed)
                    {
                        return Err(BuildError::VerificationFailed(format!(
                            "output `{}` is not verified for content-addressed mode",
                            spec.name
                        )));
                    }
                }
                VerificationMode::RebuildVerify => {
                    if !matches!(
                        request.step.requirements.rebuild_verifiability,
                        RebuildVerifiability::Comparable | RebuildVerifiability::ContentAddressed
                    ) {
                        return Err(BuildError::VerificationUnsupported(
                            "step is not explicitly declared rebuild-comparable/content-addressed"
                                .into(),
                        ));
                    }
                    if evidence.verification.mode != VerificationMode::RebuildVerify {
                        return Err(BuildError::VerificationFailed(format!(
                            "output `{}` verification record mode does not match rebuild-verify",
                            spec.name
                        )));
                    }
                }
            }
            digests.push(CanonicalOutputDigest {
                output: spec.name.clone(),
                digest: computed,
            });
        }
        if result.outputs.len() != request.step.outputs.len() {
            return Err(BuildError::VerificationFailed(
                "step result carries undeclared output evidence".into(),
            ));
        }
        digests.sort_by(|left, right| left.output.cmp(&right.output));
        Ok(digests)
    }
}

#[async_trait]
impl BuildStepVerifierPort for NixBuildVerifier {
    async fn verify(
        &self,
        request: &BuildVerificationRequest,
    ) -> Result<BuildVerificationOutcome, NodError> {
        request.validate().map_err(NodError::from)?;
        let descriptor = nix_descriptor();
        if !descriptor.supports_verification(request.verification) {
            return Err(build_error(BuildError::VerificationUnsupported(format!(
                "Nix adapter does not support verification mode `{}`",
                request.verification.as_str()
            ))));
        }
        let payload = parse_nix_action_payload(&request.step).map_err(NodError::from)?;
        validate_payload_against_step(&payload, &request.step).map_err(NodError::from)?;
        let digests = self
            .verify_result_evidence(request, &payload)
            .await
            .map_err(NodError::from)?;
        let detail = if request.verification == VerificationMode::RebuildVerify {
            Some("canonical digests computed; independent rebuild comparison required".to_string())
        } else {
            None
        };
        Ok(BuildVerificationOutcome {
            mode: request.verification,
            verified: true,
            digests,
            detail,
        })
    }

    async fn canonical_digests(
        &self,
        request: &BuildCanonicalDigestRequest,
    ) -> Result<Vec<CanonicalOutputDigest>, NodError> {
        request.step.validate().map_err(NodError::from)?;
        let payload = parse_nix_action_payload(&request.step).map_err(NodError::from)?;
        validate_payload_against_step(&payload, &request.step).map_err(NodError::from)?;
        let mut digests = Vec::new();
        for spec in &request.step.outputs {
            let payload_output = payload
                .outputs
                .iter()
                .find(|output| output.name == spec.name.as_str())
                .ok_or_else(|| {
                    build_error(BuildError::OutputMismatch(format!(
                        "output `{}` missing from Nix action payload",
                        spec.name
                    )))
                })?;
            let path = request
                .result
                .outputs
                .iter()
                .find(|output| output.output == spec.name)
                .and_then(|output| output.reference.native_locator())
                .unwrap_or(payload_output.path.as_str());
            if path != payload_output.path {
                return Err(build_error(BuildError::OutputMismatch(format!(
                    "output `{}` location `{path}` does not match declared path `{}`",
                    spec.name, payload_output.path
                ))));
            }
            if !self.store.has_store_path(path).await? {
                return Err(build_error(BuildError::OutputMismatch(format!(
                    "output `{}` path `{path}` is missing from the local store",
                    spec.name
                ))));
            }
            let digest = canonical_nar_digest(&self.store, path)
                .await
                .map_err(NodError::from)?;
            digests.push(CanonicalOutputDigest {
                output: spec.name.clone(),
                digest,
            });
        }
        digests.sort_by(|left, right| left.output.cmp(&right.output));
        Ok(digests)
    }

    fn compare_rebuild_outputs(
        &self,
        first: &[CanonicalOutputDigest],
        second: &[CanonicalOutputDigest],
    ) -> Result<(), NodError> {
        compare_rebuild_digests(first, second).map_err(NodError::from)
    }
}

/// Complete Nix build-system adapter bundle.
pub struct NixBuildAdapter {
    config: Arc<NixAdapterConfig>,
    descriptor: BuildSystemDescriptor,
    store: Arc<LocalNixStoreAdapter>,
    planner: Arc<NixBuildPlanner>,
    verifier: Arc<NixBuildVerifier>,
    executor: Option<Arc<NixBuildExecutor>>,
}

impl NixBuildAdapter {
    /// Creates the adapter with planner and verifier; execution requires an
    /// artifact export service and builder signing key.
    pub fn new(config: NixAdapterConfig) -> Self {
        let config = Arc::new(config);
        let store = Arc::new(LocalNixStoreAdapter::new(
            config.store_root.clone(),
            config.gc_roots_dir.clone(),
        ));
        let descriptor = nix_descriptor()
            .normalized_validated()
            .expect("built-in Nix descriptor is valid");
        let planner = Arc::new(NixBuildPlanner::new(config.clone()));
        let verifier = Arc::new(NixBuildVerifier::new(store.clone()));
        Self {
            config,
            descriptor,
            store,
            planner,
            verifier,
            executor: None,
        }
    }

    /// Attaches the core store-path distribution service and builder signing
    /// key used by local step execution.
    pub fn with_execution(
        mut self,
        distribution: Arc<dyn StorePathDistributionPort>,
        signer: Arc<NodeKeypair>,
    ) -> Self {
        self.executor = Some(Arc::new(NixBuildExecutor::new(
            self.config.clone(),
            self.store.clone(),
            distribution,
            signer,
        )));
        self
    }

    /// The planner component.
    pub fn planner_port(&self) -> Arc<dyn BuildPlannerPort> {
        self.planner.clone()
    }

    /// The local Nix store adapter used for presence/GC roots.
    pub fn store(&self) -> Arc<LocalNixStoreAdapter> {
        self.store.clone()
    }
}

impl BuildSystemAdapter for NixBuildAdapter {
    fn descriptor(&self) -> BuildSystemDescriptor {
        self.descriptor.clone()
    }

    fn planner(&self) -> Option<Arc<dyn BuildPlannerPort>> {
        Some(self.planner.clone())
    }

    fn executor(&self) -> Option<Arc<dyn BuildStepExecutorPort>> {
        self.executor
            .as_ref()
            .map(|executor| executor.clone() as Arc<dyn BuildStepExecutorPort>)
    }

    fn verifier(&self) -> Option<Arc<dyn BuildStepVerifierPort>> {
        Some(self.verifier.clone())
    }
}

/// Rebuild comparison helper usable without a verifier instance.
pub fn compare_nix_rebuild_digests(
    first: &[CanonicalOutputDigest],
    second: &[CanonicalOutputDigest],
) -> Result<(), BuildError> {
    compare_rebuild_digests(first, second)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn sample_normal_json() -> serde_json::Value {
        serde_json::json!({
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-leaf.drv": {
                "args": ["-c", "echo leaf > $out"],
                "builder": "/bin/sh",
                "env": {
                    "name": "leaf",
                    "out": "/nix/store/11111111111111111111111111111111-leaf",
                    "system": "x86_64-linux"
                },
                "inputDrvs": {},
                "inputSrcs": [],
                "name": "leaf",
                "outputs": {
                    "out": { "path": "/nix/store/11111111111111111111111111111111-leaf" }
                },
                "system": "x86_64-linux"
            }
        })
    }

    #[test]
    fn descriptor_is_valid_and_documents_limitations() {
        let descriptor = nix_descriptor().normalized_validated().unwrap();
        assert_eq!(descriptor.adapter_id.as_str(), NIX_ADAPTER_ID);
        assert!(descriptor.supports_distributed_graph);
        assert!(descriptor.supports_verification(VerificationMode::TrustedBuilder));
        assert!(descriptor.supports_verification(VerificationMode::ContentAddressed));
        assert!(descriptor.supports_verification(VerificationMode::RebuildVerify));
        assert!(descriptor.rebuild_support.requires_explicit_opt_in);
        assert!(descriptor.supports_isolation(IsolationPolicy::Sandboxed));
        assert!(!descriptor.supports_isolation(IsolationPolicy::Unsandboxed));
        assert!(descriptor.supports_network(NetworkPolicy::FixedOutput));
        assert!(!descriptor.supports_network(NetworkPolicy::Allowed));
        assert!(descriptor.metadata["nix.ca_derivations"].contains("Lix"));
        assert!(descriptor.metadata["nix.ifd_detection"].contains("eval-cache=false"));
        assert!(descriptor.metadata["nix.pure_evaluation"].contains("getEnv"));
        assert!(descriptor.metadata["nix.graph_surface"].contains("nix derivation show -r"));
    }

    #[test]
    fn parses_normal_multi_output_fod_and_features() {
        let parsed =
            parse_derivation_graph(&sample_normal_json().to_string(), &BTreeSet::new()).unwrap();
        let entry = parsed
            .get("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-leaf.drv")
            .unwrap();
        assert_eq!(entry.name, "leaf");
        assert_eq!(entry.system.as_str(), "x86_64-linux");
        assert_eq!(entry.outputs.len(), 1);
        assert!(entry.outputs["out"].fixed.is_none());
        assert_eq!(
            entry.rebuild_verifiability,
            RebuildVerifiability::NotSupported
        );
        assert!(!entry.fixed_network);

        // Multi-output with selected dev output dependency.
        let leaf_drv = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-multi.drv";
        let parent_drv = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-parent.drv";
        let multi = serde_json::json!({
            leaf_drv: {
                "args": ["-c", "true"],
                "builder": "/bin/sh",
                "env": {
                    "name": "multi",
                    "outputs": "out dev",
                    "system": "x86_64-linux",
                    "requiredSystemFeatures": "kvm big-parallel",
                },
                "inputDrvs": {},
                "inputSrcs": ["/nix/store/22222222222222222222222222222222-source"],
                "name": "multi",
                "outputs": {
                    "out": { "path": "/nix/store/33333333333333333333333333333333-multi" },
                    "dev": { "path": "/nix/store/44444444444444444444444444444444-multi-dev" }
                },
                "system": "x86_64-linux"
            },
            parent_drv: {
                "args": ["-c", "true"],
                "builder": "/bin/sh",
                "env": { "name": "parent", "system": "x86_64-linux" },
                "inputDrvs": {
                    leaf_drv: { "outputs": ["dev"], "dynamicOutputs": {} }
                },
                "inputSrcs": [],
                "name": "parent",
                "outputs": {
                    "out": { "path": "/nix/store/55555555555555555555555555555555-parent" }
                },
                "system": "x86_64-linux"
            }
        });
        let parsed = parse_derivation_graph(&multi.to_string(), &BTreeSet::new()).unwrap();
        let multi_entry = parsed.get(leaf_drv).unwrap();
        assert_eq!(multi_entry.outputs.len(), 2);
        assert_eq!(
            multi_entry
                .features
                .iter()
                .map(FeatureLabel::as_str)
                .collect::<Vec<_>>(),
            vec!["big-parallel", "kvm"]
        );
        let parent = parsed.get(parent_drv).unwrap();
        assert_eq!(parent.input_drvs[0].1, vec!["dev"]);
        assert_eq!(parent.input_srcs.len(), 0);
        assert!(multi_entry
            .input_srcs
            .contains(&"/nix/store/22222222222222222222222222222222-source".to_string()));

        // Fixed-output derivation.
        let fod_drv = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-fod.drv";
        let fod = serde_json::json!({
            fod_drv: {
                "args": ["-c", "true"],
                "builder": "/bin/sh",
                "env": {
                    "name": "fod",
                    "out": "/nix/store/66666666666666666666666666666666-fod",
                    "system": "x86_64-linux",
                    "outputHash": "sha256-A+ISN7Jk2qS33GvFraHCS6nWRqKXIMMdHAqwnMWwOGc=",
                    "outputHashAlgo": "sha256",
                    "outputHashMode": "flat"
                },
                "inputDrvs": {},
                "inputSrcs": [],
                "name": "fod",
                "outputs": {
                    "out": {
                        "path": "/nix/store/66666666666666666666666666666666-fod",
                        "hash": "03e21237f264daa4b7dc6bc5ab1a1c24dcca5c9a9d040ea30b0c01f3c00e1c67",
                        "hashAlgo": "sha256"
                    }
                },
                "system": "x86_64-linux"
            }
        });
        let parsed = parse_derivation_graph(&fod.to_string(), &BTreeSet::new()).unwrap();
        let entry = parsed.get(fod_drv).unwrap();
        assert!(entry.fixed_network);
        let fixed = entry.outputs["out"].fixed.as_ref().unwrap();
        assert_eq!(fixed.hash_mode, "flat");
        assert_eq!(fixed.hash_algo, "sha256");
        assert_eq!(fixed.hash.len(), 64);
        assert_eq!(
            entry.rebuild_verifiability,
            RebuildVerifiability::ContentAddressed
        );

        // Explicit opt-in marks a normal derivation rebuild-comparable.
        let mut opt_in = BTreeSet::new();
        opt_in.insert("leaf".to_string());
        let parsed = parse_derivation_graph(&sample_normal_json().to_string(), &opt_in).unwrap();
        let entry = parsed
            .get("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-leaf.drv")
            .unwrap();
        assert_eq!(
            entry.rebuild_verifiability,
            RebuildVerifiability::Comparable
        );
        let config =
            BuildPlannerConfig::empty().with_setting(NIX_REBUILD_OPT_IN_SETTING, "leaf, parent");
        assert_eq!(
            parse_opt_in_names(&config).unwrap(),
            BTreeSet::from(["leaf".to_string(), "parent".to_string()])
        );
    }

    #[test]
    fn parses_nix_2_34_format4_derivation_show_graph() {
        let leaf = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-leaf.drv";
        let parent = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-parent.drv";
        let format4 = serde_json::json!({
            "version": 4,
            "derivations": {
                "0123456789abcdfghijklmnpqrsvwxyz-leaf.drv": {
                    "args": ["-c", "echo leaf > $out"],
                    "builder": "/bin/sh",
                    "env": {
                        "name": "leaf",
                        "out": "/nix/store/11111111111111111111111111111111-leaf",
                        "system": "x86_64-linux"
                    },
                    "inputs": {"drvs": {}, "srcs": []},
                    "name": "leaf",
                    "outputs": {
                        "out": {"path": "11111111111111111111111111111111-leaf"}
                    },
                    "system": "x86_64-linux",
                    "version": 4
                },
                "0123456789abcdfghijklmnpqrsvwxyz-parent.drv": {
                    "args": ["-c", "cat $LEAF > $out"],
                    "builder": "/bin/sh",
                    "env": {
                        "name": "parent",
                        "system": "x86_64-linux"
                    },
                    "inputs": {
                        "drvs": {
                            "0123456789abcdfghijklmnpqrsvwxyz-leaf.drv": {
                                "outputs": ["out"],
                                "dynamicOutputs": {}
                            }
                        },
                        "srcs": ["22222222222222222222222222222222-source"]
                    },
                    "name": "parent",
                    "outputs": {
                        "out": {"path": "33333333333333333333333333333333-parent"}
                    },
                    "system": "x86_64-linux",
                    "version": 4
                }
            }
        });
        let mut opt_in = BTreeSet::new();
        opt_in.insert("parent".to_string());
        let parsed = parse_derivation_graph(&format4.to_string(), &opt_in).unwrap();
        let leaf_entry = parsed.get(leaf).unwrap();
        assert_eq!(
            leaf_entry.outputs["out"].path,
            "/nix/store/11111111111111111111111111111111-leaf"
        );
        let parent_entry = parsed.get(parent).unwrap();
        assert_eq!(parent_entry.input_drvs[0].0, leaf);
        assert_eq!(parent_entry.input_drvs[0].1, vec!["out"]);
        assert_eq!(
            parent_entry.input_srcs,
            vec!["/nix/store/22222222222222222222222222222222-source".to_string()]
        );
        assert_eq!(
            parent_entry.outputs["out"].path,
            "/nix/store/33333333333333333333333333333333-parent"
        );
        assert_eq!(
            parent_entry.rebuild_verifiability,
            RebuildVerifiability::Comparable
        );
    }

    #[test]
    fn rejects_impure_ca_dynamic_and_malformed_derivations() {
        let mut impure = sample_normal_json();
        let drv = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-leaf.drv";
        impure[drv]["env"]["__impure"] = serde_json::json!("1");
        assert!(matches!(
            parse_derivation_graph(&impure.to_string(), &BTreeSet::new()),
            Err(ClassifiedFailure::NotDistributable(_))
        ));

        let mut ca = sample_normal_json();
        ca[drv]["env"]["__contentAddressed"] = serde_json::json!("true");
        assert!(matches!(
            parse_derivation_graph(&ca.to_string(), &BTreeSet::new()),
            Err(ClassifiedFailure::Error(BuildError::AdapterUnsupported(_)))
        ));

        let mut dynamic = sample_normal_json();
        let parent = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-parent.drv";
        dynamic[drv] = serde_json::json!({
            "args": ["-c", "true"],
            "builder": "/bin/sh",
            "env": { "name": "parent", "system": "x86_64-linux" },
            "inputDrvs": {
                parent: {
                    "outputs": ["out"],
                    "dynamicOutputs": { "dyn": { "derivation": "x" } }
                }
            },
            "inputSrcs": [],
            "name": "parent",
            "outputs": { "out": { "path": "/nix/store/55555555555555555555555555555555-parent" } },
            "system": "x86_64-linux"
        });
        assert!(matches!(
            parse_derivation_graph(&dynamic.to_string(), &BTreeSet::new()),
            Err(ClassifiedFailure::NotDistributable(_))
        ));

        let mut malformed = sample_normal_json();
        malformed[drv].as_object_mut().unwrap().remove("outputs");
        assert!(matches!(
            parse_derivation_graph(&malformed.to_string(), &BTreeSet::new()),
            Err(ClassifiedFailure::Error(BuildError::GraphInvalid(_)))
        ));

        let mut bad_path = sample_normal_json();
        bad_path[drv]["outputs"]["out"]["path"] = serde_json::json!("/tmp/not-a-store-path");
        assert!(matches!(
            parse_derivation_graph(&bad_path.to_string(), &BTreeSet::new()),
            Err(ClassifiedFailure::Error(BuildError::GraphInvalid(_)))
        ));

        let mut bad_algo = sample_normal_json();
        bad_algo[drv]["env"]["outputHash"] = serde_json::json!("sha256-AAAA");
        bad_algo[drv]["env"]["outputHashAlgo"] = serde_json::json!("md5");
        bad_algo[drv]["env"]["outputHashMode"] = serde_json::json!("flat");
        assert!(matches!(
            parse_derivation_graph(&bad_algo.to_string(), &BTreeSet::new()),
            Err(ClassifiedFailure::Error(BuildError::AdapterUnsupported(_)))
        ));
        assert!(serde_json::from_str::<serde_json::Value>("not json").is_err());
    }

    #[test]
    fn stderr_classification_covers_ifd_ca_impure_dynamic_and_generic_errors() {
        match classify_nix_stderr(
            "error: cannot build '/nix/store/x.drv^out' during evaluation because the option 'allow-import-from-derivation' is disabled",
            "eval",
        ) {
            ClassifiedFailure::NotDistributable(detail) => {
                assert!(detail.contains("import-from-derivation"))
            }
            _ => panic!("expected IFD not distributable"),
        }
        match classify_nix_stderr("error: ca derivations are not supported in Lix", "eval") {
            ClassifiedFailure::Error(BuildError::AdapterUnsupported(detail)) => {
                assert!(detail.contains("content-addressed"))
            }
            _ => panic!("expected CA adapter unsupported"),
        }
        match classify_nix_stderr("error: impure derivations are not supported in Lix", "eval") {
            ClassifiedFailure::NotDistributable(detail) => {
                assert!(detail.contains("impure"))
            }
            _ => panic!("expected impure not distributable"),
        }
        match classify_nix_stderr(
            "error: the experimental feature 'dynamic-derivations' is unknown",
            "eval",
        ) {
            ClassifiedFailure::NotDistributable(detail) => {
                assert!(detail.contains("dynamic"))
            }
            _ => panic!("expected dynamic not distributable"),
        }
        match classify_nix_stderr("error: attribute 'currentSystem' missing", "eval") {
            ClassifiedFailure::NotDistributable(detail) => {
                assert!(detail.contains("currentSystem"))
            }
            _ => panic!("expected pure currentSystem not distributable"),
        }
        match classify_nix_stderr("error: some generic failure\u{0}", "eval") {
            ClassifiedFailure::Error(BuildError::GraphInvalid(detail)) => {
                assert!(detail.contains("generic failure"));
                assert!(!detail.contains('\0'));
            }
            _ => panic!("expected graph invalid"),
        }
    }

    #[test]
    fn nix_action_payload_parses_and_rejects_malformed_envelopes() {
        let payload = NixActionPayload {
            schema_version: 1,
            drv_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-leaf.drv".into(),
            derivation_name: "leaf".into(),
            system: "x86_64-linux".into(),
            outputs: vec![NixOutputPayload {
                name: "out".into(),
                path: "/nix/store/11111111111111111111111111111111-leaf".into(),
                fixed_output: None,
            }],
            input_drv_paths: Vec::new(),
            input_output_paths: Vec::new(),
            input_src_paths: Vec::new(),
            required_features: Vec::new(),
        };
        let bytes = canonical_build_json(&payload).unwrap();
        let action = ActionEnvelope::new(
            BuildSystemId::parse(NIX_ADAPTER_ID).unwrap(),
            ActionKind::parse(NIX_ACTION_KIND).unwrap(),
            NIX_ACTION_SCHEMA_VERSION,
            bytes,
        )
        .unwrap();
        let spec = BuildOutputSpec {
            name: OutputName::parse("out").unwrap(),
            expected_identity: None,
            verification_hints: BTreeMap::new(),
        };
        spec.validate().unwrap();
        let step = BuildStep {
            id: nod_domain::build::StepId::parse("nix-test").unwrap(),
            action,
            inputs: Vec::new(),
            depends_on: Vec::new(),
            outputs: vec![spec],
            requirements: BuildRequirements::for_platform(
                PlatformLabel::parse("x86_64-linux").unwrap(),
            ),
            metadata: BTreeMap::new(),
        };
        let parsed = parse_nix_action_payload(&step).unwrap();
        assert_eq!(parsed.drv_path, payload.drv_path);
        validate_payload_against_step(&parsed, &step).unwrap();

        let mut wrong_kind = step.clone();
        wrong_kind.action.action_kind = ActionKind::parse("nix.other").unwrap();
        assert!(matches!(
            parse_nix_action_payload(&wrong_kind),
            Err(BuildError::AdapterUnsupported(_))
        ));
        let mut bad_payload_digest = step.clone();
        bad_payload_digest.action.payload_digest = ArtifactHash::of_bytes(b"other");
        assert!(matches!(
            parse_nix_action_payload(&bad_payload_digest),
            Err(BuildError::GraphInvalid(_))
        ));
        let mut missing_output = step.clone();
        missing_output.outputs.clear();
        assert!(matches!(
            validate_payload_against_step(&parsed, &missing_output),
            Err(BuildError::GraphInvalid(_))
        ));
    }

    #[test]
    fn fixed_output_hashing_and_config_bounds_validate() {
        let digest = CanonicalDigest::new("sha256", &"ab".repeat(32)).unwrap();
        assert_eq!(digest.value(), "ab".repeat(32));
        let hex = parse_hash_hex("sha256", &"ab".repeat(32)).unwrap();
        assert_eq!(hex, "ab".repeat(32));
        let sri = format!(
            "sha256-{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0xabu8; 32])
        );
        assert_eq!(parse_hash_hex("sha256", &sri).unwrap(), "ab".repeat(32));
        assert!(parse_hash_hex("md5", "ab").is_err());
        let mode_hex = format!("sha256:{}", "cd".repeat(32));
        assert_eq!(
            parse_hash_hex("sha256", &mode_hex).unwrap(),
            "cd".repeat(32)
        );
        assert!(parse_hash_hex("sha256", "not-a-hash").is_err());

        let config = NixAdapterConfig::new("/tmp/gc")
            .with_store_root(Some(PathBuf::from("/tmp/store")))
            .with_eval_timeout_secs(5)
            .with_min_free_bytes(0);
        assert_eq!(
            config.store_args(),
            vec!["--store".to_string(), "/tmp/store".to_string()]
        );
        assert_eq!(config.eval_timeout_secs, 5);
        let installable = installable_for("/src/fixture", "leaf");
        assert_eq!(installable, "/src/fixture#leaf");
        assert_eq!(installable_for("/src/#", "leaf"), "/src/#leaf");
        assert_eq!(
            installable_for("/src", "/nix/store/x.drv"),
            "/nix/store/x.drv"
        );
        let bad_config =
            BuildPlannerConfig::empty().with_setting(NIX_REBUILD_OPT_IN_SETTING, "a".repeat(300));
        assert!(parse_opt_in_names(&bad_config).is_err());
    }
}
