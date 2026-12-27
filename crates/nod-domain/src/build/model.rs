//! Build-system-agnostic request, action, artifact, graph and digest models.
//!
//! These types are pure domain values: they carry opaque content-addressed
//! action payloads, canonical digests and open locator strings, never build
//! system specific types or behavior. Graph and digest canonicalisation are
//! deterministic: unordered collections are sorted, semantic ordering is
//! preserved where defined, and timestamps/volatile data never enter hashes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::artifact::{validate_artifact_id, ArtifactHash};
use crate::build::descriptor::{
    validate_open_metadata, ActionKind, AuthorityId, BuildRequirements, BuildSystemId, CampaignId,
    FeatureLabel, LeaseId, NetworkPolicy, OutputName, PlatformLabel, StepId, TargetSelector,
    VerificationMode,
};
use crate::build::error::{BuildError, BuildFailure};
use crate::canonical::canonical_json;
use crate::identity::{NodeId, Signature};
use crate::store_path::StoreClosureRef;
use crate::trust::MAX_CLOCK_SKEW_SECS;

/// Supported build graph schema version.
pub const BUILD_GRAPH_SCHEMA_VERSION: u32 = 2;
/// Maximum number of steps in one graph.
pub const MAX_GRAPH_STEPS: usize = 100_000;
/// Maximum outputs per build step.
pub const MAX_STEP_OUTPUTS: usize = 64;
/// Maximum inputs per build step.
pub const MAX_STEP_INPUTS: usize = 4096;
/// Maximum opaque action payload bytes.
pub const MAX_ACTION_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Maximum metadata/target entries per graph.
pub const MAX_GRAPH_TARGETS: usize = 1024;

macro_rules! sha256_hex_id {
    ($name:ident, $label:literal) => {
        #[doc = concat!("Canonical SHA-256 ", $label, " (`sha256:<64 lowercase hex>`).")]
        #[derive(
            Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Parses a `sha256:<64 lowercase hex>` digest.
            pub fn parse(value: &str) -> Result<Self, BuildError> {
                let Some(hex) = value.strip_prefix("sha256:") else {
                    return Err(BuildError::GraphInvalid(format!(
                        concat!($label, " `{}` must use sha256:<hex>"),
                        value
                    )));
                };
                if hex.len() != 64
                    || !hex
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    return Err(BuildError::GraphInvalid(format!(
                        concat!($label, " `{}` must carry 64 lowercase hex characters"),
                        value
                    )));
                }
                Ok(Self(value.to_string()))
            }

            /// Builds the canonical digest from 64 lowercase hex characters.
            pub fn from_hex(hex: &str) -> Result<Self, BuildError> {
                Self::parse(&format!("sha256:{hex}"))
            }

            /// The canonical digest text.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = BuildError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = BuildError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(&value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

sha256_hex_id!(GraphDigest, "graph digest");
sha256_hex_id!(BuildPlanHash, "build plan hash");

/// Canonical content or NAR digest (`<algorithm>:<lowercase hex>`).
///
/// Used for output identities, input digests and provenance. Never a
/// timestamped artifact manifest hash.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct CanonicalDigest(String);

impl CanonicalDigest {
    /// Parses `<algorithm>:<hex>` where algorithm is an open lowercase label
    /// and the value is 32..=128 lowercase hex characters.
    pub fn parse(value: &str) -> Result<Self, BuildError> {
        let Some((algorithm, hex)) = value.split_once(':') else {
            return Err(BuildError::GraphInvalid(format!(
                "canonical digest `{value}` must be <algorithm>:<hex>"
            )));
        };
        validate_digest_algorithm(algorithm)?;
        if hex.len() < 32
            || hex.len() > 128
            || hex.len() % 2 != 0
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(BuildError::GraphInvalid(format!(
                "canonical digest `{value}` must carry 32..=128 even lowercase hex characters"
            )));
        }
        Ok(Self(value.to_string()))
    }

    /// Builds a canonical digest from algorithm and lowercase hex value.
    pub fn new(algorithm: &str, hex: &str) -> Result<Self, BuildError> {
        Self::parse(&format!("{algorithm}:{hex}"))
    }

    /// Builds a canonical SHA-256 digest from lowercase hex.
    pub fn sha256_hex(hex: &str) -> Result<Self, BuildError> {
        Self::new("sha256", hex)
    }

    /// Builds a canonical BLAKE3 digest from an artifact content hash.
    pub fn blake3_content(hash: &ArtifactHash) -> Self {
        Self(format!("blake3:{}", hash.to_hex()))
    }

    /// Canonical digest text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Digest algorithm label.
    pub fn algorithm(&self) -> &str {
        self.0
            .split_once(':')
            .map(|(algorithm, _)| algorithm)
            .unwrap_or("")
    }

    /// Digest lowercase hex value.
    pub fn value(&self) -> &str {
        self.0.split_once(':').map(|(_, value)| value).unwrap_or("")
    }
}

fn validate_digest_algorithm(algorithm: &str) -> Result<(), BuildError> {
    if algorithm.is_empty()
        || algorithm.len() > 32
        || !algorithm
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    {
        return Err(BuildError::GraphInvalid(format!(
            "digest algorithm `{algorithm}` is invalid"
        )));
    }
    Ok(())
}

impl fmt::Display for CanonicalDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for CanonicalDigest {
    type Err = BuildError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<String> for CanonicalDigest {
    type Error = BuildError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<CanonicalDigest> for String {
    fn from(value: CanonicalDigest) -> Self {
        value.0
    }
}

/// Opaque base64 serialization for action payload bytes.
mod base64_bytes {
    use base64::Engine as _;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(text.as_bytes())
            .map_err(|error| D::Error::custom(format!("invalid base64 action payload: {error}")))
    }
}

/// Pinned source identity used for deterministic planning and resumption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourcePin {
    /// Source revision/commit identifier.
    pub revision: String,
    /// Canonical content digest of the pinned source, when available.
    #[serde(default)]
    pub digest: Option<CanonicalDigest>,
    /// Opaque adapter-owned pinned source locator (for example a snapshot
    /// reference); the core never interprets it.
    #[serde(default)]
    pub locator: Option<String>,
    /// Whether the source was resolved to an immutable pinned snapshot.
    #[serde(default)]
    pub pinned: bool,
}

impl SourcePin {
    /// Builds a pinned source identity.
    pub fn pinned(
        revision: impl Into<String>,
        digest: Option<CanonicalDigest>,
        locator: Option<String>,
    ) -> Result<Self, BuildError> {
        let pin = Self {
            revision: revision.into(),
            digest,
            locator,
            pinned: true,
        };
        pin.validate()?;
        Ok(pin)
    }

    /// Validates bounded source identity fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        validate_text("source revision", &self.revision, 512)?;
        if let Some(locator) = &self.locator {
            validate_locator("source locator", locator)?;
        }
        Ok(())
    }
}

/// Request-level build constraints and quotas (declared, never live load).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildRequestConstraints {
    /// Explicitly allow fixed-output derivations/network-hash steps.
    #[serde(default)]
    pub allow_fixed_output: bool,
    /// Explicitly allow general network access in steps.
    #[serde(default)]
    pub allow_network: bool,
    /// Explicit impure-evaluation request; planners classify it as not
    /// distributable before planning rather than silently falling back.
    #[serde(default)]
    pub allow_impure_evaluation: bool,
    /// Maximum number of steps accepted in the graph.
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    /// Maximum parallel steps for the campaign/plan.
    #[serde(default)]
    pub max_parallel: Option<u32>,
    /// Retry budget for the campaign/plan.
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Default per-step timeout in milliseconds.
    #[serde(default)]
    pub step_timeout_ms: Option<u64>,
}

fn default_max_steps() -> usize {
    MAX_GRAPH_STEPS
}

impl Default for BuildRequestConstraints {
    fn default() -> Self {
        Self {
            allow_fixed_output: false,
            allow_network: false,
            allow_impure_evaluation: false,
            max_steps: default_max_steps(),
            max_parallel: None,
            max_retries: None,
            step_timeout_ms: None,
        }
    }
}

impl BuildRequestConstraints {
    /// Validates bounds and contradictory combinations.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.max_steps == 0 || self.max_steps > MAX_GRAPH_STEPS {
            return Err(BuildError::GraphInvalid(format!(
                "request max_steps must be 1..={MAX_GRAPH_STEPS}"
            )));
        }
        if let Some(parallel) = self.max_parallel {
            if parallel == 0 {
                return Err(BuildError::GraphInvalid(
                    "request max_parallel must be greater than zero".into(),
                ));
            }
        }
        if let Some(timeout) = self.step_timeout_ms {
            if timeout == 0 {
                return Err(BuildError::GraphInvalid(
                    "request step_timeout_ms must be greater than zero".into(),
                ));
            }
        }
        if self.allow_network && !self.allow_fixed_output {
            return Err(BuildError::GraphInvalid(
                "allow_network requires allow_fixed_output to be enabled explicitly".into(),
            ));
        }
        Ok(())
    }
}

/// Authority identity and scope policy bound into a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildAuthorityPolicy {
    /// Authority identifier (open token; for example a coordinator node id).
    pub authority_id: AuthorityId,
    /// Authority scope labels/selectors (unordered set).
    #[serde(default)]
    pub scope: Vec<String>,
    /// Tenant binding, when configured.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding, when configured.
    #[serde(default)]
    pub trust_domain: Option<String>,
}

impl BuildAuthorityPolicy {
    /// Normalizes unordered scope fields.
    pub fn normalize(&mut self) {
        self.scope.sort();
        self.scope.dedup();
    }

    /// Validates scope and binding fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.scope.len() > 128 {
            return Err(BuildError::GraphInvalid(
                "authority scope exceeds 128 selectors".into(),
            ));
        }
        for item in &self.scope {
            validate_text("authority scope selector", item, 256)?;
        }
        if let Some(tenant) = &self.tenant {
            validate_text("authority tenant", tenant, 128)?;
        }
        if let Some(domain) = &self.trust_domain {
            validate_text("authority trust_domain", domain, 128)?;
        }
        Ok(())
    }
}

/// Content-addressed build request passed to a build-system planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildRequest {
    /// Build-system/adapter id handling this request.
    pub adapter_id: BuildSystemId,
    /// Pinned source snapshot/reference.
    pub source: SourcePin,
    /// Target output selectors interpreted by the adapter (for example a
    /// flake attribute or package target).
    pub targets: Vec<TargetSelector>,
    /// Requested verification mode (policy may strengthen, never weaken).
    #[serde(default)]
    pub verification: Option<VerificationMode>,
    /// Request constraints and quotas.
    #[serde(default)]
    pub constraints: BuildRequestConstraints,
    /// Optional authority/scope context.
    #[serde(default)]
    pub authority: Option<BuildAuthorityPolicy>,
    /// Optional campaign identifier used for deterministic tie-breaks.
    #[serde(default)]
    pub campaign_id: Option<CampaignId>,
    /// Opaque bounded metadata (never secrets).
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl BuildRequest {
    /// Normalizes unordered collections for deterministic hashing.
    pub fn normalize(&mut self) {
        self.targets.sort();
        self.targets.dedup();
        if let Some(authority) = &mut self.authority {
            authority.normalize();
        }
    }

    /// Validates request fields, source pin, targets and metadata.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.source.validate()?;
        if self.targets.is_empty() {
            return Err(BuildError::GraphInvalid(
                "build request requires at least one target selector".into(),
            ));
        }
        if self.targets.len() > 1024 {
            return Err(BuildError::GraphInvalid(
                "build request exceeds 1024 target selectors".into(),
            ));
        }
        self.constraints.validate()?;
        if let Some(authority) = &self.authority {
            authority.validate()?;
        }
        validate_open_metadata(&self.metadata)?;
        Ok(())
    }
}

/// Opaque, content-addressed action payload envelope.
///
/// The core validates the envelope (`adapter_id`, action kind/schema version,
/// bounded payload and content digest) but never parses the payload bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionEnvelope {
    /// Adapter that owns this action payload.
    pub adapter_id: BuildSystemId,
    /// Open action kind (for example `nix.derivation`).
    pub action_kind: ActionKind,
    /// Adapter action payload schema version (> 0).
    pub schema_version: u32,
    /// Opaque action payload bytes (base64 in JSON).
    #[serde(with = "base64_bytes")]
    #[schemars(with = "String")]
    pub payload: Vec<u8>,
    /// BLAKE3 digest of `payload`.
    pub payload_digest: ArtifactHash,
}

impl ActionEnvelope {
    /// Builds an envelope and computes its payload digest.
    pub fn new(
        adapter_id: BuildSystemId,
        action_kind: ActionKind,
        schema_version: u32,
        payload: Vec<u8>,
    ) -> Result<Self, BuildError> {
        if schema_version == 0 {
            return Err(BuildError::GraphInvalid(
                "action schema_version must be greater than zero".into(),
            ));
        }
        if payload.len() > MAX_ACTION_PAYLOAD_BYTES {
            return Err(BuildError::GraphInvalid(format!(
                "action payload exceeds {MAX_ACTION_PAYLOAD_BYTES} bytes"
            )));
        }
        let payload_digest = ArtifactHash::of_bytes(&payload);
        Ok(Self {
            adapter_id,
            action_kind,
            schema_version,
            payload,
            payload_digest,
        })
    }

    /// Validates bounds and payload digest integrity.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.schema_version == 0 {
            return Err(BuildError::GraphInvalid(
                "action schema_version must be greater than zero".into(),
            ));
        }
        if self.payload.len() > MAX_ACTION_PAYLOAD_BYTES {
            return Err(BuildError::GraphInvalid(format!(
                "action payload exceeds {MAX_ACTION_PAYLOAD_BYTES} bytes"
            )));
        }
        let actual = ArtifactHash::of_bytes(&self.payload);
        if actual != self.payload_digest {
            return Err(BuildError::GraphInvalid(format!(
                "action payload digest mismatch: declared {}, actual {}",
                self.payload_digest.to_hex(),
                actual.to_hex()
            )));
        }
        Ok(())
    }

    /// Canonical BLAKE3 digest over the full envelope (adapter, kind, schema
    /// and payload) used in provenance.
    pub fn action_digest(&self) -> Result<ArtifactHash, BuildError> {
        self.validate()?;
        let bytes = canonical_json(self).map_err(|error| {
            BuildError::GraphInvalid(format!("cannot canonicalize action envelope: {error}"))
        })?;
        Ok(ArtifactHash::of_bytes(&bytes))
    }
}

/// Reference to a content-addressed artifact output/input.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    /// BLAKE3 content hash of the artifact payload.
    pub content_hash: ArtifactHash,
    /// Payload size in bytes.
    pub size_bytes: u64,
    /// Stable artifact identifier, when assigned.
    #[serde(default)]
    pub artifact_id: Option<String>,
    /// Optional adapter-native locator (for example a store path); the core
    /// never interprets it.
    #[serde(default)]
    pub native_locator: Option<String>,
    /// Hash of the canonical signed artifact manifest blob, when this
    /// reference is transferable over the artifact plane.
    #[serde(default)]
    pub manifest_hash: Option<String>,
    /// Public Iroh/endpoint ticket of the node serving this artifact, when
    /// known: public node id and addressing metadata only, never credentials
    /// or private key material.
    #[serde(default)]
    pub source_ticket: Option<String>,
    /// Signatures/trust evidence attached to the artifact reference.
    #[serde(default)]
    pub signatures: Vec<String>,
}

impl ArtifactRef {
    /// Sorts/deduplicates unordered signature fields.
    pub fn normalize(&mut self) {
        self.signatures.sort();
        self.signatures.dedup();
    }

    /// Validates bounded fields and identifiers.
    pub fn validate(&self) -> Result<(), BuildError> {
        if let Some(artifact_id) = &self.artifact_id {
            validate_artifact_id(artifact_id)
                .map_err(|error| BuildError::GraphInvalid(error.to_string()))?;
        }
        if let Some(locator) = &self.native_locator {
            validate_locator("artifact native_locator", locator)?;
        }
        if let Some(manifest_hash) = &self.manifest_hash {
            crate::artifact::ArtifactHash::parse_hex(manifest_hash).map_err(|error| {
                BuildError::GraphInvalid(format!("artifact manifest_hash is invalid: {error}"))
            })?;
        }
        if let Some(ticket) = &self.source_ticket {
            if ticket.trim().is_empty()
                || ticket.trim() != ticket
                || ticket.len() > 8192
                || ticket.chars().any(char::is_control)
            {
                return Err(BuildError::GraphInvalid(
                    "artifact source_ticket must be 1..=8192 trimmed non-control characters".into(),
                ));
            }
        }
        if self.signatures.len() > 32 {
            return Err(BuildError::GraphInvalid(
                "artifact reference exceeds 32 signatures".into(),
            ));
        }
        for signature in &self.signatures {
            validate_text("artifact signature", signature, 1024)?;
        }
        Ok(())
    }
}

/// Content reference carried by build evidence, lease inputs and presence
/// checks: either opaque generic artifact content or a native store closure.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuildContentRef {
    /// Opaque generic artifact content (graphs, blobs, non-Nix adapters).
    Artifact(ArtifactRef),
    /// Native Nix store closure pinned by root and deterministic digest.
    StoreClosure(StoreClosureRef),
}

impl BuildContentRef {
    /// Sorts/deduplicates unordered fields of the wrapped reference.
    pub fn normalize(&mut self) {
        if let BuildContentRef::Artifact(artifact) = self {
            artifact.normalize();
        }
    }

    /// Validates the wrapped reference; StoreClosure uses shared validation.
    pub fn validate(&self) -> Result<(), BuildError> {
        match self {
            BuildContentRef::Artifact(artifact) => artifact.validate(),
            BuildContentRef::StoreClosure(reference) => reference
                .validate()
                .map_err(|error| BuildError::GraphInvalid(error.to_string())),
        }
    }

    /// Native store-path locator when known.
    pub fn native_locator(&self) -> Option<&str> {
        match self {
            BuildContentRef::Artifact(artifact) => artifact.native_locator.as_deref(),
            BuildContentRef::StoreClosure(reference) => Some(reference.root.as_str()),
        }
    }

    /// Canonical digest of the reference identity for lease input digests.
    pub fn input_digest(&self) -> CanonicalDigest {
        match self {
            BuildContentRef::Artifact(artifact) => {
                CanonicalDigest::blake3_content(&artifact.content_hash)
            }
            BuildContentRef::StoreClosure(reference) => {
                CanonicalDigest::blake3_content(&reference.closure_digest)
            }
        }
    }

    /// Generic artifact reference, when this is an artifact.
    pub fn as_artifact(&self) -> Option<&ArtifactRef> {
        match self {
            BuildContentRef::Artifact(artifact) => Some(artifact),
            BuildContentRef::StoreClosure(_) => None,
        }
    }

    /// Store closure reference, when this is a store closure.
    pub fn as_store_closure(&self) -> Option<&StoreClosureRef> {
        match self {
            BuildContentRef::Artifact(_) => None,
            BuildContentRef::StoreClosure(reference) => Some(reference),
        }
    }
}

impl From<ArtifactRef> for BuildContentRef {
    fn from(value: ArtifactRef) -> Self {
        Self::Artifact(value)
    }
}

impl From<StoreClosureRef> for BuildContentRef {
    fn from(value: StoreClosureRef) -> Self {
        Self::StoreClosure(value)
    }
}

/// One input dependency of a build step.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuildInput {
    /// A content-addressed input artifact.
    Artifact(ArtifactRef),
    /// An upstream step output referenced by step id and output name.
    StepOutput {
        /// Upstream step id.
        step_id: StepId,
        /// Upstream output name.
        output: OutputName,
    },
    /// An opaque external/native input supplied by the adapter (for example a
    /// pinned source path); adapters resolve and verify it.
    External {
        /// Open adapter-owned locator.
        locator: String,
        /// Optional canonical content digest.
        #[serde(default)]
        digest: Option<CanonicalDigest>,
    },
}

impl BuildInput {
    /// Validates input fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        match self {
            BuildInput::Artifact(artifact) => artifact.validate(),
            BuildInput::StepOutput { .. } => Ok(()),
            BuildInput::External { locator, .. } => validate_locator("input locator", locator),
        }
    }
}

/// Output specification declared by a build step.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildOutputSpec {
    /// Output name (for example `out`, `dev`).
    pub name: OutputName,
    /// Optional expected content identity (fixed-output/CA).
    #[serde(default)]
    pub expected_identity: Option<CanonicalDigest>,
    /// Adapter-owned verification hints (open bounded metadata).
    #[serde(default)]
    pub verification_hints: BTreeMap<String, String>,
}

impl BuildOutputSpec {
    /// Validates verification hints (bounded, no secrets).
    pub fn validate(&self) -> Result<(), BuildError> {
        validate_open_metadata(&self.verification_hints)
    }
}

/// Reference to one step output in a graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputRef {
    /// Producing step id.
    pub step_id: StepId,
    /// Output name on that step.
    pub output: OutputName,
}

/// One atomic build step in a [`BuildGraph`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStep {
    /// Stable step id derived from adapter recipe/identity.
    pub id: StepId,
    /// Opaque content-addressed action payload envelope.
    pub action: ActionEnvelope,
    /// Inputs (artifacts, upstream step outputs, adapter external inputs).
    #[serde(default)]
    pub inputs: Vec<BuildInput>,
    /// Step dependencies derived from upstream step-output inputs.
    #[serde(default)]
    pub depends_on: Vec<StepId>,
    /// Declared outputs.
    pub outputs: Vec<BuildOutputSpec>,
    /// Semantic core requirements.
    pub requirements: BuildRequirements,
    /// Open bounded step metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl BuildStep {
    /// Sorts/deduplicates unordered step collections into canonical form.
    pub fn normalize(&mut self) {
        self.inputs.sort();
        self.inputs.dedup();
        self.depends_on.sort();
        self.depends_on.dedup();
        self.outputs
            .sort_by(|left, right| left.name.cmp(&right.name));
        self.requirements.normalize();
    }

    /// Sorted unique step ids referenced by upstream step-output inputs.
    pub fn derived_dependencies(&self) -> Vec<StepId> {
        let mut deps: Vec<StepId> = self
            .inputs
            .iter()
            .filter_map(|input| match input {
                BuildInput::StepOutput { step_id, .. } => Some(step_id.clone()),
                _ => None,
            })
            .collect();
        deps.sort();
        deps.dedup();
        deps
    }

    /// Validates step fields, action envelope, requirements and dependencies.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.action.validate()?;
        if self.inputs.len() > MAX_STEP_INPUTS {
            return Err(BuildError::GraphInvalid(format!(
                "step `{}` exceeds {MAX_STEP_INPUTS} inputs",
                self.id
            )));
        }
        for input in &self.inputs {
            input.validate()?;
        }
        if self.outputs.is_empty() || self.outputs.len() > MAX_STEP_OUTPUTS {
            return Err(BuildError::GraphInvalid(format!(
                "step `{}` must declare 1..={MAX_STEP_OUTPUTS} outputs",
                self.id
            )));
        }
        let mut output_names = BTreeSet::new();
        for output in &self.outputs {
            if !output_names.insert(output.name.as_str()) {
                return Err(BuildError::GraphInvalid(format!(
                    "step `{}` declares duplicate output `{}`",
                    self.id, output.name
                )));
            }
            output.validate()?;
        }
        self.requirements.validate()?;
        validate_open_metadata(&self.metadata)?;
        let derived = self.derived_dependencies();
        let mut declared = self.depends_on.clone();
        declared.sort();
        declared.dedup();
        if derived != declared || self.depends_on.len() != declared.len() {
            return Err(BuildError::GraphInvalid(format!(
                "step `{}` depends_on must match sorted unique upstream step-output inputs",
                self.id
            )));
        }
        for dependency in &self.depends_on {
            if dependency == &self.id {
                return Err(BuildError::GraphInvalid(format!(
                    "step `{}` depends on itself",
                    self.id
                )));
            }
        }
        Ok(())
    }

    /// Looks up a declared output specification by name.
    pub fn output(&self, name: &OutputName) -> Option<&BuildOutputSpec> {
        self.outputs.iter().find(|output| &output.name == name)
    }
}

/// Adapter-declared fallback marker for non-distributable/single-builder paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildFallback {
    /// Open fallback kind (for example `single-builder-closure`).
    pub kind: String,
    /// Human-readable reason/detail (no secrets).
    #[serde(default)]
    pub detail: Option<String>,
    /// Open bounded fallback metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl BuildFallback {
    /// Builds a single-builder closure fallback marker.
    pub fn single_builder_closure(detail: impl Into<String>) -> Self {
        Self {
            kind: "single-builder-closure".into(),
            detail: Some(detail.into()),
            metadata: BTreeMap::new(),
        }
    }

    /// Validates bounded fallback fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        validate_text("fallback kind", &self.kind, 128)?;
        if self.kind.chars().any(char::is_whitespace) {
            return Err(BuildError::GraphInvalid(
                "fallback kind must not contain whitespace".into(),
            ));
        }
        if let Some(detail) = &self.detail {
            validate_text("fallback detail", detail, 4096)?;
        }
        validate_open_metadata(&self.metadata)
    }
}

/// Content-addressed build graph produced by a planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildGraph {
    /// Graph schema version (must be [`BUILD_GRAPH_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Pinned source identity.
    pub source: SourcePin,
    /// Adapter id that owns the graph/actions.
    pub adapter_id: BuildSystemId,
    /// Adapter version label.
    pub adapter_version: String,
    /// Descriptor schema version used to produce the graph.
    pub descriptor_schema_version: u32,
    /// Canonical steps (sorted by step id after normalisation).
    pub steps: Vec<BuildStep>,
    /// Top-level target outputs (sorted/deduplicated after normalisation).
    pub targets: Vec<OutputRef>,
    /// Open bounded graph metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// Adapter-declared fallback marker, when any.
    #[serde(default)]
    pub fallback: Option<BuildFallback>,
    /// Canonical content digest over the normalised graph excluding itself.
    pub digest: GraphDigest,
}

impl BuildGraph {
    /// Builds a graph, normalises it, validates and stamps its canonical digest.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source: SourcePin,
        adapter_id: BuildSystemId,
        adapter_version: impl Into<String>,
        descriptor_schema_version: u32,
        steps: Vec<BuildStep>,
        targets: Vec<OutputRef>,
        metadata: BTreeMap<String, String>,
        fallback: Option<BuildFallback>,
    ) -> Result<Self, BuildError> {
        let mut graph = Self {
            schema_version: BUILD_GRAPH_SCHEMA_VERSION,
            source,
            adapter_id,
            adapter_version: adapter_version.into(),
            descriptor_schema_version,
            steps,
            targets,
            metadata,
            fallback,
            digest: GraphDigest::parse(&format!("sha256:{}", "0".repeat(64)))
                .expect("zero digest is valid"),
        };
        graph.normalize();
        graph.validate_structure()?;
        graph.digest = graph.compute_digest()?;
        Ok(graph)
    }

    /// Sorts/deduplicates unordered graph and step collections.
    pub fn normalize(&mut self) {
        self.targets.sort();
        self.targets.dedup();
        self.steps.sort_by(|left, right| left.id.cmp(&right.id));
        for step in &mut self.steps {
            step.normalize();
        }
        if let Some(fallback) = &mut self.fallback {
            let _ = fallback;
        }
    }

    /// Normalised clone used for digest verification.
    pub fn normalized(&self) -> Self {
        let mut normalized = self.clone();
        normalized.normalize();
        normalized
    }

    /// Computes the canonical graph digest over the normalised graph with the
    /// stored digest field cleared.
    pub fn compute_digest(&self) -> Result<GraphDigest, BuildError> {
        let mut normalized = self.normalized();
        normalized.digest = GraphDigest::parse(&format!("sha256:{}", "0".repeat(64)))
            .expect("zero digest is valid");
        let value = serde_json::to_value(&normalized).map_err(|error| {
            BuildError::GraphInvalid(format!("cannot serialize build graph: {error}"))
        })?;
        let bytes = canonical_json(&value).map_err(|error| {
            BuildError::GraphInvalid(format!("cannot canonicalize graph: {error}"))
        })?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let digest = hasher.finalize();
        GraphDigest::from_hex(&to_hex(&digest))
    }

    /// Verifies that the stored digest matches the canonical content.
    pub fn verify_digest(&self) -> Result<(), BuildError> {
        let expected = self.compute_digest()?;
        if expected != self.digest {
            return Err(BuildError::GraphInvalid(format!(
                "graph digest mismatch: declared {}, recomputed {}",
                self.digest, expected
            )));
        }
        Ok(())
    }

    /// Validates schema, structure, step references, cycles and digest.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.validate_structure()?;
        self.verify_digest()
    }

    /// Validates structure without recomputing the digest.
    pub fn validate_structure(&self) -> Result<(), BuildError> {
        if self.schema_version != BUILD_GRAPH_SCHEMA_VERSION {
            return Err(BuildError::GraphInvalid(format!(
                "unsupported build graph schema version {}",
                self.schema_version
            )));
        }
        if self.adapter_version.trim().is_empty()
            || self.adapter_version.len() > 128
            || self.adapter_version.chars().any(char::is_control)
        {
            return Err(BuildError::GraphInvalid(
                "graph adapter_version is invalid".into(),
            ));
        }
        if self.descriptor_schema_version == 0 {
            return Err(BuildError::GraphInvalid(
                "graph descriptor_schema_version must be greater than zero".into(),
            ));
        }
        self.source.validate()?;
        validate_open_metadata(&self.metadata)?;
        if let Some(fallback) = &self.fallback {
            fallback.validate()?;
        }
        if self.steps.is_empty() || self.steps.len() > MAX_GRAPH_STEPS {
            return Err(BuildError::GraphInvalid(format!(
                "build graph must contain 1..={MAX_GRAPH_STEPS} steps"
            )));
        }
        if self.targets.is_empty() || self.targets.len() > MAX_GRAPH_TARGETS {
            return Err(BuildError::GraphInvalid(format!(
                "build graph must declare 1..={MAX_GRAPH_TARGETS} targets"
            )));
        }
        let mut step_map: BTreeMap<&str, &BuildStep> = BTreeMap::new();
        for step in &self.steps {
            step.validate()?;
            if step.action.adapter_id != self.adapter_id {
                return Err(BuildError::GraphInvalid(format!(
                    "step `{}` action adapter `{}` does not match graph adapter `{}`",
                    step.id, step.action.adapter_id, self.adapter_id
                )));
            }
            if step_map.insert(step.id.as_str(), step).is_some() {
                return Err(BuildError::GraphInvalid(format!(
                    "duplicate step id `{}`",
                    step.id
                )));
            }
        }
        for step in &self.steps {
            for dependency in &step.depends_on {
                if !step_map.contains_key(dependency.as_str()) {
                    return Err(BuildError::GraphInvalid(format!(
                        "step `{}` depends on unknown step `{dependency}`",
                        step.id
                    )));
                }
            }
            for input in &step.inputs {
                if let BuildInput::StepOutput { step_id, output } = input {
                    let Some(upstream) = step_map.get(step_id.as_str()) else {
                        return Err(BuildError::GraphInvalid(format!(
                            "step `{}` references unknown upstream step `{step_id}`",
                            step.id
                        )));
                    };
                    if upstream.output(output).is_none() {
                        return Err(BuildError::GraphInvalid(format!(
                            "step `{}` references missing output `{output}` of upstream step `{step_id}`",
                            step.id
                        )));
                    }
                }
            }
        }
        for target in &self.targets {
            let Some(step) = step_map.get(target.step_id.as_str()) else {
                return Err(BuildError::GraphInvalid(format!(
                    "target references unknown step `{}`",
                    target.step_id
                )));
            };
            if step.output(&target.output).is_none() {
                return Err(BuildError::GraphInvalid(format!(
                    "target references missing output `{}` of step `{}`",
                    target.output, target.step_id
                )));
            }
        }
        self.validate_acyclic(step_map)
    }

    fn validate_acyclic(&self, step_map: BTreeMap<&str, &BuildStep>) -> Result<(), BuildError> {
        // Kahn's algorithm with deterministic ordering; reports a cycle path.
        let mut indegree: BTreeMap<&str, usize> = step_map.keys().map(|id| (*id, 0usize)).collect();
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for step in &self.steps {
            for dependency in &step.depends_on {
                *indegree.entry(step.id.as_str()).or_default() += 1;
                dependents
                    .entry(dependency.as_str())
                    .or_default()
                    .push(step.id.as_str());
            }
        }
        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut visited = 0usize;
        while let Some(id) = ready.iter().next().copied() {
            ready.remove(id);
            visited += 1;
            if let Some(children) = dependents.get(id) {
                for child in children {
                    if let Some(degree) = indegree.get_mut(child) {
                        *degree = degree.saturating_sub(1);
                        if *degree == 0 {
                            ready.insert(child);
                        }
                    }
                }
            }
        }
        if visited != self.steps.len() {
            let cyclic: Vec<&str> = indegree
                .iter()
                .filter(|(_, degree)| **degree > 0)
                .map(|(id, _)| *id)
                .collect();
            return Err(BuildError::GraphInvalid(format!(
                "build graph contains a dependency cycle involving: {}",
                cyclic.join(", ")
            )));
        }
        Ok(())
    }

    /// Looks up a step by id.
    pub fn step(&self, id: &StepId) -> Option<&BuildStep> {
        self.steps.iter().find(|step| &step.id == id)
    }

    /// Deterministic topological order of step ids (dependencies first).
    pub fn deterministic_step_order(&self) -> Result<Vec<StepId>, BuildError> {
        let mut indegree: BTreeMap<&str, usize> = self
            .steps
            .iter()
            .map(|step| (step.id.as_str(), 0usize))
            .collect();
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for step in &self.steps {
            for dependency in &step.depends_on {
                *indegree.entry(step.id.as_str()).or_default() += 1;
                dependents
                    .entry(dependency.as_str())
                    .or_default()
                    .push(step.id.as_str());
            }
        }
        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut order = Vec::with_capacity(self.steps.len());
        while let Some(id) = ready.iter().next().copied() {
            ready.remove(id);
            if let Some(step) = self.steps.iter().find(|step| step.id.as_str() == id) {
                order.push(step.id.clone());
            }
            if let Some(children) = dependents.get(id) {
                for child in children {
                    if let Some(degree) = indegree.get_mut(child) {
                        *degree = degree.saturating_sub(1);
                        if *degree == 0 {
                            ready.insert(child);
                        }
                    }
                }
            }
        }
        if order.len() != self.steps.len() {
            return Err(BuildError::GraphInvalid(
                "cannot topologically order a cyclic build graph".into(),
            ));
        }
        Ok(order)
    }

    /// Canonical graph summary digest for plan previews.
    pub fn digest_text(&self) -> &str {
        self.digest.as_str()
    }
}

/// Provenance recorded for a produced output artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildProvenance {
    /// Step that produced the output.
    pub step_id: StepId,
    /// Graph digest the step belongs to.
    pub graph_digest: GraphDigest,
    /// Builder node identity.
    pub builder_node_id: NodeId,
    /// Build-system adapter id.
    pub adapter_id: BuildSystemId,
    /// Canonical digest of the executed action envelope.
    pub action_digest: ArtifactHash,
    /// Canonical digests of input artifacts/outputs (sorted unique).
    #[serde(default)]
    pub input_digests: Vec<CanonicalDigest>,
    /// Lease id that authorized execution, when any.
    #[serde(default)]
    pub lease_id: Option<LeaseId>,
    /// Fencing token of the authorizing lease, when any.
    #[serde(default)]
    pub fencing_token: Option<u64>,
}

impl BuildProvenance {
    /// Sorts/deduplicates input digests.
    pub fn normalize(&mut self) {
        self.input_digests.sort();
        self.input_digests.dedup();
    }

    /// Validates provenance bounds.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.input_digests.len() > MAX_STEP_INPUTS {
            return Err(BuildError::GraphInvalid(
                "provenance exceeds input digest bounds".into(),
            ));
        }
        Ok(())
    }
}

/// Verification result attached to output evidence and step records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerificationRecord {
    /// Verification mode applied.
    pub mode: VerificationMode,
    /// Whether verification succeeded/verified the output.
    pub verified: bool,
    /// Optional bounded detail (never secrets).
    #[serde(default)]
    pub detail: Option<String>,
}

impl VerificationRecord {
    /// A verified result for `mode`.
    pub fn verified(mode: VerificationMode) -> Self {
        Self {
            mode,
            verified: true,
            detail: None,
        }
    }

    /// A pending result (for example awaiting independent rebuild comparison).
    pub fn pending(mode: VerificationMode, detail: impl Into<String>) -> Self {
        Self {
            mode,
            verified: false,
            detail: Some(detail.into()),
        }
    }

    /// A failed verification result.
    pub fn failed(mode: VerificationMode, detail: impl Into<String>) -> Self {
        Self {
            mode,
            verified: false,
            detail: Some(detail.into()),
        }
    }

    /// Validates bounded detail.
    pub fn validate(&self) -> Result<(), BuildError> {
        if let Some(detail) = &self.detail {
            validate_text("verification detail", detail, 4096)?;
        }
        Ok(())
    }
}

/// Signed evidence for one produced output artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildOutputEvidence {
    /// Declared output name.
    pub output: OutputName,
    /// Content reference for this output/closure.
    pub reference: BuildContentRef,
    /// Canonical content/NAR digest of the produced output.
    pub canonical_digest: CanonicalDigest,
    /// Execution provenance.
    pub provenance: BuildProvenance,
    /// Verification result/provenance.
    pub verification: VerificationRecord,
    /// Builder signature over the canonical evidence, when signed.
    #[serde(default)]
    pub builder_signature: Option<Signature>,
}

impl BuildOutputEvidence {
    /// Normalizes unordered fields.
    pub fn normalize(&mut self) {
        self.reference.normalize();
        self.provenance.normalize();
    }

    /// Validates evidence fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.reference.validate()?;
        self.provenance.validate()?;
        self.verification.validate()
    }

    /// Canonical signing bytes excluding `builder_signature`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, BuildError> {
        crate::canonical::canonical_json_without_fields(self, &["builder_signature"]).map_err(
            |error| {
                BuildError::StateInconsistent(format!(
                    "cannot canonicalize output evidence: {error}"
                ))
            },
        )
    }

    /// Signs the output evidence with the builder keypair.
    pub fn sign(&mut self, keypair: &crate::identity::NodeKeypair) -> Result<(), BuildError> {
        if keypair.node_id() != self.provenance.builder_node_id {
            return Err(BuildError::StateInconsistent(
                "output evidence builder_node_id does not match signing key".into(),
            ));
        }
        let bytes = self.signing_bytes()?;
        self.builder_signature = Some(keypair.sign(&bytes));
        Ok(())
    }

    /// Verifies the builder signature against the provenance builder id.
    pub fn verify_signature(&self) -> Result<(), BuildError> {
        let signature = self.builder_signature.as_ref().ok_or_else(|| {
            BuildError::StateInconsistent("output evidence signature is missing".into())
        })?;
        let bytes = self.signing_bytes()?;
        if !self.provenance.builder_node_id.verify(&bytes, signature) {
            return Err(BuildError::StateInconsistent(
                "output evidence builder signature does not verify".into(),
            ));
        }
        Ok(())
    }
}

/// Usage accounting for one executed step/attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildUsage {
    /// Input bytes materialized/transferred.
    #[serde(default)]
    pub bytes_in: u64,
    /// Output bytes exported.
    #[serde(default)]
    pub bytes_out: u64,
    /// Total output artifact size in bytes.
    #[serde(default)]
    pub outputs_size_bytes: u64,
    /// Number of outputs produced.
    #[serde(default)]
    pub outputs_count: u32,
    /// Wall-clock execution time in milliseconds.
    #[serde(default)]
    pub wall_time_ms: u64,
    /// Attempts consumed.
    #[serde(default)]
    pub attempts: u32,
    /// Cache hits observed.
    #[serde(default)]
    pub cache_hits: u32,
}

impl BuildUsage {
    /// Adds another usage record into this one (saturating).
    pub fn add(&mut self, other: &BuildUsage) {
        self.bytes_in = self.bytes_in.saturating_add(other.bytes_in);
        self.bytes_out = self.bytes_out.saturating_add(other.bytes_out);
        self.outputs_size_bytes = self
            .outputs_size_bytes
            .saturating_add(other.outputs_size_bytes);
        self.outputs_count = self.outputs_count.saturating_add(other.outputs_count);
        self.wall_time_ms = self.wall_time_ms.saturating_add(other.wall_time_ms);
        self.attempts = self.attempts.saturating_add(other.attempts);
        self.cache_hits = self.cache_hits.saturating_add(other.cache_hits);
    }
}

/// Result status of one step execution/lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuildStepResultStatus {
    /// Outputs were produced, verified and exported.
    Succeeded,
    /// Execution or verification failed.
    Failed,
    /// Execution was cancelled.
    Cancelled,
    /// Execution exceeded its timeout.
    TimedOut,
}

/// Terminal per-step result carried by a builder/result message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStepResult {
    /// Result schema version.
    pub schema_version: u32,
    /// Campaign identifier, when running in a campaign.
    #[serde(default)]
    pub campaign_id: Option<CampaignId>,
    /// Graph digest the step belongs to.
    pub graph_digest: GraphDigest,
    /// Plan hash the lease was issued under, when any.
    #[serde(default)]
    pub plan_hash: Option<BuildPlanHash>,
    /// Step identifier.
    pub step_id: StepId,
    /// Attempt number starting at 1.
    pub attempt: u32,
    /// Lease identifier, when executed under a lease.
    #[serde(default)]
    pub lease_id: Option<LeaseId>,
    /// Lease fencing token, when executed under a lease.
    #[serde(default)]
    pub fencing_token: Option<u64>,
    /// Campaign authority identity echoed from the lease, when any.
    #[serde(default)]
    pub authority_id: Option<AuthorityId>,
    /// Campaign authority epoch echoed from the lease, when any.
    #[serde(default)]
    pub authority_epoch: Option<u64>,
    /// Campaign authority sequence echoed from the lease, when any.
    #[serde(default)]
    pub authority_sequence: Option<u64>,
    /// Tenant binding, when configured.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding, when configured.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Builder node identity.
    pub builder_node_id: NodeId,
    /// Terminal status.
    pub status: BuildStepResultStatus,
    /// Produced output evidence (one per declared output).
    #[serde(default)]
    pub outputs: Vec<BuildOutputEvidence>,
    /// Stable typed failure code/detail, when failed/cancelled/timed out.
    #[serde(default)]
    pub failure: Option<BuildFailure>,
    /// Usage accounting for this attempt.
    #[serde(default)]
    pub usage: BuildUsage,
    /// GC-root leases acquired for produced output paths (caller releases on
    /// success/failure/cancel).
    #[serde(default)]
    pub gc_root_leases: Vec<crate::ports::artifact::GcRootLease>,
    /// Completion time.
    pub completed_at: crate::time::Timestamp,
    /// Replay-protection nonce assigned by the builder, when signed as a
    /// transport message.
    #[serde(default)]
    pub nonce: Option<crate::identity::Nonce>,
    /// Result message expiry, when signed as a transport message.
    #[serde(default)]
    pub expires_at: Option<crate::time::Timestamp>,
    /// Builder signature over canonical JSON without this field.
    #[serde(default)]
    pub builder_signature: Option<Signature>,
}

/// Supported step result schema version.
pub const BUILD_STEP_RESULT_SCHEMA_VERSION: u32 = 2;

impl BuildStepResult {
    /// Creates a successful result.
    #[allow(clippy::too_many_arguments)]
    pub fn succeeded(
        graph_digest: GraphDigest,
        step_id: StepId,
        attempt: u32,
        builder_node_id: NodeId,
        mut outputs: Vec<BuildOutputEvidence>,
        usage: BuildUsage,
    ) -> Self {
        for output in &mut outputs {
            output.normalize();
        }
        outputs.sort_by(|left, right| left.output.cmp(&right.output));
        Self {
            schema_version: BUILD_STEP_RESULT_SCHEMA_VERSION,
            campaign_id: None,
            graph_digest,
            plan_hash: None,
            step_id,
            attempt,
            lease_id: None,
            fencing_token: None,
            authority_id: None,
            authority_epoch: None,
            authority_sequence: None,
            tenant: None,
            trust_domain: None,
            builder_node_id,
            status: BuildStepResultStatus::Succeeded,
            outputs,
            failure: None,
            usage,
            gc_root_leases: Vec::new(),
            completed_at: crate::time::now(),
            nonce: None,
            expires_at: None,
            builder_signature: None,
        }
    }

    /// Creates a failed/cancelled/timed-out result carrying a typed failure.
    pub fn failed(
        graph_digest: GraphDigest,
        step_id: StepId,
        attempt: u32,
        builder_node_id: NodeId,
        status: BuildStepResultStatus,
        error: &BuildError,
        usage: BuildUsage,
    ) -> Self {
        Self {
            schema_version: BUILD_STEP_RESULT_SCHEMA_VERSION,
            campaign_id: None,
            graph_digest,
            plan_hash: None,
            step_id,
            attempt,
            lease_id: None,
            fencing_token: None,
            authority_id: None,
            authority_epoch: None,
            authority_sequence: None,
            tenant: None,
            trust_domain: None,
            builder_node_id,
            status,
            outputs: Vec::new(),
            failure: Some(BuildFailure::from_error(error)),
            usage,
            gc_root_leases: Vec::new(),
            completed_at: crate::time::now(),
            nonce: None,
            expires_at: None,
            builder_signature: None,
        }
    }

    /// Canonical signing bytes (all fields except `builder_signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, BuildError> {
        crate::canonical::canonical_json_without_fields(self, &["builder_signature"]).map_err(
            |error| {
                BuildError::StateInconsistent(format!("cannot canonicalize step result: {error}"))
            },
        )
    }

    /// Signs the result with the builder keypair.
    pub fn sign(&mut self, keypair: &crate::identity::NodeKeypair) -> Result<(), BuildError> {
        if keypair.node_id() != self.builder_node_id {
            return Err(BuildError::StateInconsistent(
                "step result builder_node_id does not match signing key".into(),
            ));
        }
        let bytes = self.signing_bytes()?;
        self.builder_signature = Some(keypair.sign(&bytes));
        Ok(())
    }

    /// Verifies structure and the builder signature when present/required.
    pub fn verify_signature(&self) -> Result<(), BuildError> {
        let signature = self.builder_signature.as_ref().ok_or_else(|| {
            BuildError::StateInconsistent("step result signature is missing".into())
        })?;
        let bytes = self.signing_bytes()?;
        if !self.builder_node_id.verify(&bytes, signature) {
            return Err(BuildError::StateInconsistent(
                "step result builder signature does not verify".into(),
            ));
        }
        Ok(())
    }

    /// Validates result fields and output evidence.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.schema_version != BUILD_STEP_RESULT_SCHEMA_VERSION {
            return Err(BuildError::StateInconsistent(format!(
                "unsupported step result schema version {}",
                self.schema_version
            )));
        }
        if self.attempt == 0 {
            return Err(BuildError::StateInconsistent(
                "step result attempt must be greater than zero".into(),
            ));
        }
        if self.status == BuildStepResultStatus::Succeeded {
            if self.failure.is_some() {
                return Err(BuildError::StateInconsistent(
                    "successful step result must not carry a failure".into(),
                ));
            }
            if self.outputs.is_empty() {
                return Err(BuildError::StateInconsistent(
                    "successful step result must carry output evidence".into(),
                ));
            }
        } else if self.failure.is_none() {
            return Err(BuildError::StateInconsistent(
                "failed/cancelled/timed-out step result must carry a failure".into(),
            ));
        }
        if let Some(failure) = &self.failure {
            failure.validate()?;
        }
        let mut outputs = BTreeSet::new();
        for output in &self.outputs {
            output.validate()?;
            if !outputs.insert(output.output.as_str()) {
                return Err(BuildError::StateInconsistent(format!(
                    "duplicate output evidence `{}`",
                    output.output
                )));
            }
        }
        for lease in &self.gc_root_leases {
            lease
                .validate()
                .map_err(|error| BuildError::StateInconsistent(error.to_string()))?;
        }
        if self.authority_id.is_some() != self.authority_epoch.is_some()
            || self.authority_epoch.is_some() != self.authority_sequence.is_some()
        {
            return Err(BuildError::StateInconsistent(
                "step result authority identity/epoch/sequence must be set together".into(),
            ));
        }
        if let Some(epoch) = self.authority_epoch {
            if epoch == 0 {
                return Err(BuildError::StateInconsistent(
                    "step result authority_epoch must be greater than zero".into(),
                ));
            }
        }
        if let Some(sequence) = self.authority_sequence {
            if sequence == 0 {
                return Err(BuildError::StateInconsistent(
                    "step result authority_sequence must be greater than zero".into(),
                ));
            }
        }
        if let Some(tenant) = &self.tenant {
            validate_text("result tenant", tenant, 256)?;
        }
        if let Some(domain) = &self.trust_domain {
            validate_text("result trust_domain", domain, 256)?;
        }
        if let Some(expires_at) = self.expires_at {
            if expires_at <= self.completed_at {
                return Err(BuildError::StateInconsistent(
                    "step result expires_at must be after completed_at".into(),
                ));
            }
            if self.nonce.is_none() {
                return Err(BuildError::StateInconsistent(
                    "step result with expires_at must carry a nonce".into(),
                ));
            }
        }
        Ok(())
    }

    /// Verifies the result message expiry window at `now` with bounded skew.
    pub fn verify_expiry(&self, now: crate::time::Timestamp) -> Result<(), BuildError> {
        let Some(expires_at) = self.expires_at else {
            return Ok(());
        };
        self.validate()?;
        let skew = chrono::Duration::seconds(MAX_CLOCK_SKEW_SECS);
        if now > expires_at + skew {
            return Err(BuildError::LeaseExpired(
                "step result message validity window elapsed".into(),
            ));
        }
        if now < self.completed_at - skew {
            return Err(BuildError::LeaseConflict(
                "step result completion time is in the future".into(),
            ));
        }
        Ok(())
    }
}

/// Canonical JSON bytes for a serializable value, mapped to build errors.
pub fn canonical_build_json<T: Serialize>(value: &T) -> Result<Vec<u8>, BuildError> {
    let value = serde_json::to_value(value).map_err(|error| {
        BuildError::GraphInvalid(format!("cannot serialize build value: {error}"))
    })?;
    canonical_json(&value).map_err(|error| {
        BuildError::GraphInvalid(format!("cannot canonicalize build value: {error}"))
    })
}

/// SHA-256 hex helper over canonical JSON (shared with plan hashing).
pub fn sha256_canonical<T: Serialize>(value: &T) -> Result<String, BuildError> {
    let bytes = canonical_build_json(value)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(to_hex(&hasher.finalize()))
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Validates bounded text fields (trimmed, non-control, explicit max length).
pub fn validate_text(field: &str, value: &str, max: usize) -> Result<(), BuildError> {
    if value.trim().is_empty()
        || value.trim() != value
        || value.len() > max
        || value.chars().any(char::is_control)
    {
        return Err(BuildError::GraphInvalid(format!(
            "{field} must be 1..={max} trimmed characters without control characters"
        )));
    }
    Ok(())
}

/// Validates an opaque locator string (non-empty, bounded, no control chars).
pub fn validate_locator(field: &str, value: &str) -> Result<(), BuildError> {
    if value.trim().is_empty()
        || value.len() > 4096
        || value.chars().any(|c| c.is_control() || c == '\0')
    {
        return Err(BuildError::GraphInvalid(format!(
            "{field} must be non-empty, at most 4096 characters and free of control characters"
        )));
    }
    Ok(())
}

/// Validates an op action payload equals expected bytes; used by adapters.
pub fn action_payload_equals(
    envelope: &ActionEnvelope,
    expected: &[u8],
    kind: &ActionKind,
) -> bool {
    &envelope.action_kind == kind && envelope.payload == expected
}

/// Returns true when a feature/platform label is explicitly supported by a
/// descriptor's open lists (empty list means adapter does not restrict).
pub fn descriptor_supports_features(
    descriptor: &crate::build::descriptor::BuildSystemDescriptor,
    requirements: &BuildRequirements,
) -> Result<(), BuildError> {
    for feature in &requirements.features {
        if !descriptor.supports_feature(feature) {
            return Err(BuildError::FeatureUnsupported(format!(
                "adapter `{}` does not support feature `{feature}`",
                descriptor.adapter_id
            )));
        }
    }
    for system in &requirements.systems {
        if !descriptor.supports_platform(system) {
            return Err(BuildError::FeatureUnsupported(format!(
                "adapter `{}` does not support platform `{system}`",
                descriptor.adapter_id
            )));
        }
    }
    if requirements.network != NetworkPolicy::None
        && !descriptor.supports_network(requirements.network)
    {
        return Err(BuildError::FeatureUnsupported(format!(
            "adapter `{}` does not support network policy `{}`",
            descriptor.adapter_id,
            requirements.network.as_str()
        )));
    }
    if !descriptor.supports_isolation(requirements.isolation) {
        return Err(BuildError::FeatureUnsupported(format!(
            "adapter `{}` does not support isolation `{}`",
            descriptor.adapter_id,
            requirements.isolation.as_str()
        )));
    }
    Ok(())
}

/// Returns true when all outputs of a step have expected content identities.
pub fn step_has_expected_identities(step: &BuildStep) -> bool {
    step.outputs
        .iter()
        .all(|output| output.expected_identity.is_some())
}

/// Returns the union of all distinct systems/features in a graph.
pub fn graph_requirements_summary(graph: &BuildGraph) -> (Vec<PlatformLabel>, Vec<FeatureLabel>) {
    let mut systems = BTreeSet::new();
    let mut features = BTreeSet::new();
    for step in &graph.steps {
        systems.extend(step.requirements.systems.iter().cloned());
        features.extend(step.requirements.features.iter().cloned());
    }
    (
        systems.into_iter().collect(),
        features.into_iter().collect(),
    )
}

/// True when an input points at another step's output.
pub fn input_step_ref(input: &BuildInput) -> Option<(&StepId, &OutputName)> {
    match input {
        BuildInput::StepOutput { step_id, output } => Some((step_id, output)),
        _ => None,
    }
}

/// Helper for plans/graphs that want a fallback marker detached from a graph.
pub fn fallback_for_non_distributable(detail: impl Into<String>) -> BuildFallback {
    BuildFallback::single_builder_closure(detail)
}

/// True when a mode is ContentAddressed and requires expected output
/// identities on every output spec.
pub fn required_identity_missing(mode: VerificationMode, step: &BuildStep) -> bool {
    mode == VerificationMode::ContentAddressed && !step_has_expected_identities(step)
}

/// Checks whether an unsupported fallback error should be returned alongside
/// the typed detail; keeps fallback construction consistent.
pub fn fallback_eligible(error: &BuildError) -> bool {
    error.allows_auto_fallback()
}

/// Converts base64 `sha256-...` SRI strings used by Nix tooling into canonical
/// digests. Adapters call this while mapping their own metadata.
pub fn canonical_digest_from_base64(
    algorithm: &str,
    value: &str,
) -> Result<CanonicalDigest, BuildError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.as_bytes())
        .map_err(|error| BuildError::GraphInvalid(format!("invalid base64 digest: {error}")))?;
    CanonicalDigest::new(algorithm, &to_hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::descriptor::{
        BuildRebuildSupport, BuildRequirements, IsolationPolicy, RebuildVerifiability,
    };
    use crate::time::from_unix_secs;

    fn adapter() -> BuildSystemId {
        BuildSystemId::parse("test").unwrap()
    }

    fn action(kind: &str, payload: &[u8]) -> ActionEnvelope {
        ActionEnvelope::new(
            adapter(),
            ActionKind::parse(kind).unwrap(),
            1,
            payload.to_vec(),
        )
        .unwrap()
    }

    fn output(name: &str) -> BuildOutputSpec {
        BuildOutputSpec {
            name: OutputName::parse(name).unwrap(),
            expected_identity: None,
            verification_hints: BTreeMap::new(),
        }
    }

    fn step(id: &str, deps: &[&str], outputs: &[&str]) -> BuildStep {
        let mut inputs = Vec::new();
        for dep in deps {
            inputs.push(BuildInput::StepOutput {
                step_id: StepId::parse(dep).unwrap(),
                output: OutputName::parse("out").unwrap(),
            });
        }
        BuildStep {
            id: StepId::parse(id).unwrap(),
            action: action("test.action", id.as_bytes()),
            inputs,
            depends_on: deps.iter().map(|dep| StepId::parse(dep).unwrap()).collect(),
            outputs: outputs.iter().map(|name| output(name)).collect(),
            requirements: BuildRequirements::default(),
            metadata: BTreeMap::new(),
        }
    }

    fn sample_graph() -> BuildGraph {
        let leaf = step("leaf", &[], &["out"]);
        let mut parent = step("parent", &["leaf"], &["out"]);
        parent.requirements.features = vec![FeatureLabel::parse("kvm").unwrap()];
        let targets = vec![OutputRef {
            step_id: StepId::parse("parent").unwrap(),
            output: OutputName::parse("out").unwrap(),
        }];
        BuildGraph::new(
            SourcePin::pinned("rev-1", None, Some("/pinned/source".into())).unwrap(),
            adapter(),
            "1",
            crate::build::descriptor::BUILD_DESCRIPTOR_SCHEMA_VERSION,
            vec![parent, leaf],
            targets,
            BTreeMap::new(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn canonical_digest_parses_and_rejects_malformed_values() {
        let digest = CanonicalDigest::new("sha256", &"ab".repeat(32)).unwrap();
        assert_eq!(digest.algorithm(), "sha256");
        assert_eq!(digest.value(), "ab".repeat(32));
        assert_eq!(digest.as_str(), format!("sha256:{}", "ab".repeat(32)));
        assert!(CanonicalDigest::parse("sha256:zz").is_err());
        assert!(CanonicalDigest::parse("sha256:AB").is_err());
        assert!(CanonicalDigest::parse(&format!("sha256:{}", "a".repeat(63))).is_err());
        assert!(CanonicalDigest::parse(&format!("SHA:{}", "a".repeat(64))).is_err());
        let hash = ArtifactHash::of_bytes(b"payload");
        let content = CanonicalDigest::blake3_content(&hash);
        assert!(content.as_str().starts_with("blake3:"));
    }

    #[test]
    fn graph_digest_is_order_independent_normalised_and_tamper_evident() {
        let graph = sample_graph();
        graph.validate().unwrap();
        let original = graph.digest.clone();

        // Reordering steps, inputs, dependencies and targets yields same digest.
        let mut reordered = graph.clone();
        reordered.steps.reverse();
        for step in &mut reordered.steps {
            step.inputs.reverse();
            step.depends_on.reverse();
            step.outputs.reverse();
        }
        reordered.targets.reverse();
        reordered.normalize();
        assert_eq!(reordered.compute_digest().unwrap(), original);
        reordered.digest = original.clone();
        reordered.validate().unwrap();

        // Changing any semantic field changes the digest.
        let mut changed = graph.clone();
        changed.steps[0].requirements.features = vec![FeatureLabel::parse("gpu").unwrap()];
        changed.normalize();
        assert_ne!(changed.compute_digest().unwrap(), original);

        let mut changed_target = graph.clone();
        changed_target.targets[0].step_id = StepId::parse("leaf").unwrap();
        changed_target.normalize();
        assert_ne!(changed_target.compute_digest().unwrap(), original);

        let mut changed_source = graph.clone();
        changed_source.source.revision = "rev-2".into();
        assert_ne!(changed_source.compute_digest().unwrap(), original);

        // Tampering with a stored digest fails validation.
        let mut tampered = graph.clone();
        tampered.digest = GraphDigest::parse(&format!("sha256:{}", "f".repeat(64))).unwrap();
        assert!(matches!(
            tampered.validate(),
            Err(BuildError::GraphInvalid(_))
        ));

        // Tampering with a step after digest computation fails validation.
        let mut tampered_step = graph.clone();
        tampered_step.steps[1].requirements.features.clear();
        assert!(matches!(
            tampered_step.verify_digest(),
            Err(BuildError::GraphInvalid(_))
        ));
    }

    #[test]
    fn graph_validation_rejects_cycles_missing_refs_and_bad_envelopes() {
        let mut cyclic = sample_graph();
        let leaf = cyclic
            .steps
            .iter_mut()
            .find(|step| step.id.as_str() == "leaf")
            .unwrap();
        leaf.inputs.push(BuildInput::StepOutput {
            step_id: StepId::parse("parent").unwrap(),
            output: OutputName::parse("out").unwrap(),
        });
        leaf.depends_on.push(StepId::parse("parent").unwrap());
        leaf.normalize();
        assert!(matches!(
            cyclic.validate_structure(),
            Err(BuildError::GraphInvalid(_))
        ));

        let mut graph = sample_graph();
        graph.steps[0].depends_on = vec![StepId::parse("missing").unwrap()];
        assert!(matches!(
            graph.validate_structure(),
            Err(BuildError::GraphInvalid(_))
        ));

        let mut graph = sample_graph();
        graph.steps[0].action.payload_digest = ArtifactHash::of_bytes(b"other");
        assert!(matches!(
            graph.validate_structure(),
            Err(BuildError::GraphInvalid(_))
        ));

        let mut graph = sample_graph();
        graph.targets = vec![OutputRef {
            step_id: StepId::parse("leaf").unwrap(),
            output: OutputName::parse("missing").unwrap(),
        }];
        assert!(matches!(
            graph.validate_structure(),
            Err(BuildError::GraphInvalid(_))
        ));

        let mut graph = sample_graph();
        graph.steps[0].outputs.push(output("out"));
        assert!(matches!(
            graph.validate_structure(),
            Err(BuildError::GraphInvalid(_))
        ));
    }

    #[test]
    fn graph_step_order_and_requirements_summary_are_deterministic() {
        let graph = sample_graph();
        let order = graph.deterministic_step_order().unwrap();
        let ids: Vec<&str> = order.iter().map(StepId::as_str).collect();
        assert_eq!(ids, vec!["leaf", "parent"]);
        let (systems, features) = graph_requirements_summary(&graph);
        assert_eq!(systems.len(), 1);
        assert_eq!(features[0].as_str(), "kvm");
    }

    #[test]
    fn action_envelope_content_addresses_payload_and_rejects_tamper() {
        let envelope = action("test.action", b"payload");
        envelope.validate().unwrap();
        let digest = envelope.action_digest().unwrap();
        assert_ne!(digest, envelope.payload_digest);
        let mut tampered = envelope.clone();
        tampered.payload = b"other".to_vec();
        assert!(matches!(
            tampered.validate(),
            Err(BuildError::GraphInvalid(_))
        ));
        let json = serde_json::to_string(&envelope).unwrap();
        assert!(json.contains("cGF5bG9hZA=="));
        let parsed: ActionEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, envelope);
        assert!(
            ActionEnvelope::new(adapter(), ActionKind::parse("x.y").unwrap(), 0, vec![]).is_err()
        );
    }

    #[test]
    fn request_and_source_pin_validate_impure_and_network_constraints() {
        let mut request = BuildRequest {
            adapter_id: adapter(),
            source: SourcePin::pinned("rev", None, None).unwrap(),
            targets: vec![TargetSelector::parse("graph").unwrap()],
            verification: Some(VerificationMode::RebuildVerify),
            constraints: BuildRequestConstraints::default(),
            authority: None,
            campaign_id: Some(CampaignId::parse("campaign-1").unwrap()),
            metadata: BTreeMap::new(),
        };
        request.validate().unwrap();
        request.constraints.allow_network = true;
        assert!(request.validate().is_err());
        request.constraints.allow_fixed_output = true;
        request.validate().unwrap();
        request.source.revision = " ".into();
        assert!(request.validate().is_err());
        let mut metadata = BTreeMap::new();
        metadata.insert("api_token".into(), "x".into());
        request.source.revision = "rev".into();
        request.metadata = metadata;
        assert!(request.validate().is_err());
    }

    #[test]
    fn result_signing_verifies_and_rejects_tampering() {
        let key = crate::identity::NodeKeypair::from_secret_bytes([3; 32]);
        let graph_digest = sample_graph().digest;
        let provenance = BuildProvenance {
            step_id: StepId::parse("leaf").unwrap(),
            graph_digest: graph_digest.clone(),
            builder_node_id: key.node_id(),
            adapter_id: adapter(),
            action_digest: ArtifactHash::of_bytes(b"action"),
            input_digests: Vec::new(),
            lease_id: Some(LeaseId::parse("lease-1").unwrap()),
            fencing_token: Some(7),
        };
        let evidence = BuildOutputEvidence {
            output: OutputName::parse("out").unwrap(),
            reference: BuildContentRef::Artifact(ArtifactRef {
                content_hash: ArtifactHash::of_bytes(b"payload"),
                size_bytes: 7,
                artifact_id: Some("artifact-1".into()),
                native_locator: Some("/nix/store/00000000000000000000000000000000-out".into()),
                manifest_hash: None,
                source_ticket: None,
                signatures: vec!["sig".into()],
            }),
            canonical_digest: CanonicalDigest::sha256_hex(&"ab".repeat(32)).unwrap(),
            provenance,
            verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
            builder_signature: None,
        };
        let mut result = BuildStepResult::succeeded(
            graph_digest,
            StepId::parse("leaf").unwrap(),
            1,
            key.node_id(),
            vec![evidence],
            BuildUsage {
                outputs_count: 1,
                ..BuildUsage::default()
            },
        );
        result.completed_at = from_unix_secs(1_700_000_000);
        result.validate().unwrap();
        result.sign(&key).unwrap();
        result.verify_signature().unwrap();
        let mut tampered = result.clone();
        tampered.attempt = 2;
        assert!(tampered.verify_signature().is_err());

        let failed = BuildStepResult::failed(
            tap_graph_digest(),
            StepId::parse("leaf").unwrap(),
            1,
            key.node_id(),
            BuildStepResultStatus::Failed,
            &BuildError::OutputMismatch("x".into()),
            BuildUsage::default(),
        );
        failed.validate().unwrap();
        assert_eq!(failed.failure.unwrap().code, "build.output_mismatch");
    }

    fn tap_graph_digest() -> GraphDigest {
        GraphDigest::parse(&format!("sha256:{}", "b".repeat(64))).unwrap()
    }

    #[test]
    fn canonical_digest_from_base64_converts_standard_encoding() {
        let base64 = base64::engine::general_purpose::STANDARD.encode([0xabu8; 32]);
        let digest = canonical_digest_from_base64("sha256", &base64).unwrap();
        assert_eq!(digest.value(), "ab".repeat(32));
    }

    #[test]
    fn descriptor_requirement_helpers_cover_network_isolation_and_features() {
        let desc = crate::build::descriptor::BuildSystemDescriptor {
            adapter_id: crate::build::descriptor::BuildSystemId::parse("test").unwrap(),
            adapter_version: "1".into(),
            descriptor_schema_version: crate::build::descriptor::BUILD_DESCRIPTOR_SCHEMA_VERSION,
            action_schemas: vec![crate::build::descriptor::ActionSchema {
                action_kind: ActionKind::parse("test.action").unwrap(),
                schema_version: 1,
            }],
            verification_modes: vec![VerificationMode::TrustedBuilder],
            platforms: vec![PlatformLabel::parse("x86_64-linux").unwrap()],
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![NetworkPolicy::None],
            supports_distributed_graph: true,
            rebuild_support: BuildRebuildSupport::default(),
            metadata: BTreeMap::new(),
        };
        let mut requirements = BuildRequirements {
            systems: vec![PlatformLabel::parse("x86_64-linux").unwrap()],
            ..BuildRequirements::default()
        };
        descriptor_supports_features(&desc, &requirements).unwrap();
        requirements.features = vec![FeatureLabel::parse("gpu").unwrap()];
        assert!(matches!(
            descriptor_supports_features(&desc, &requirements),
            Err(BuildError::FeatureUnsupported(_))
        ));
        requirements.features.clear();
        requirements.network = NetworkPolicy::FixedOutput;
        assert!(matches!(
            descriptor_supports_features(&desc, &requirements),
            Err(BuildError::FeatureUnsupported(_))
        ));
        requirements.network = NetworkPolicy::None;
        requirements.isolation = IsolationPolicy::Unsandboxed;
        assert!(matches!(
            descriptor_supports_features(&desc, &requirements),
            Err(BuildError::FeatureUnsupported(_))
        ));
        assert!(!step_has_expected_identities(&step("a", &[], &["out"])));
        let req = BuildRequirements {
            rebuild_verifiability: RebuildVerifiability::Comparable,
            ..BuildRequirements::default()
        };
        assert!(req.validate().is_ok());
    }
}
