//! Open build-system identifiers, descriptors, verification modes and
//! semantic step requirements.
//!
//! Build systems, features, platforms and adapter metadata are open validated
//! labels; only protocol/state semantics (verification mode, network/
//! isolation policy, rebuild-verifiability marker) are closed enums.
//! No build-system-specific names, paths or payload semantics appear here.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::error::BuildError;

/// Supported descriptor schema version.
pub const BUILD_DESCRIPTOR_SCHEMA_VERSION: u32 = 1;
/// Maximum number of action schema declarations per descriptor.
pub const MAX_ACTION_SCHEMAS: usize = 32;
/// Maximum open metadata entries per descriptor.
pub const MAX_OPEN_METADATA_ENTRIES: usize = 64;

macro_rules! open_id {
    ($name:ident, $label:literal, $max:expr, $check:expr) => {
        #[doc = concat!("Open validated ", $label, " identifier.")]
        #[derive(
            Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Parses and validates the identifier.
            pub fn parse(value: &str) -> Result<Self, BuildError> {
                let check: fn(&str) -> bool = $check;
                if !check(value) {
                    return Err(BuildError::GraphInvalid(format!(
                        concat!($label, " `{}` is invalid"),
                        value
                    )));
                }
                if value.len() > $max {
                    return Err(BuildError::GraphInvalid(format!(
                        concat!($label, " `{}` exceeds {} characters"),
                        value, $max
                    )));
                }
                Ok(Self(value.to_string()))
            }

            /// The identifier text.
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

fn valid_id_request(value: &str) -> bool {
    if value.is_empty() || value.trim() != value {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

fn valid_token(value: &str) -> bool {
    if value.is_empty() || value.trim() != value {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-' | '+' | '/'))
}

fn valid_label(value: &str) -> bool {
    if value.is_empty() || value.trim() != value {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-' | '+'))
}

fn valid_output_name(value: &str) -> bool {
    if value.is_empty() || value.trim() != value {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
}

open_id!(BuildSystemId, "build system id", 64, valid_id_request);
open_id!(ActionKind, "action kind", 128, valid_id_request);
open_id!(StepId, "step id", 128, valid_id_request);
open_id!(CampaignId, "campaign id", 128, valid_id_request);
open_id!(LeaseId, "lease id", 128, valid_id_request);
open_id!(AuthorityId, "authority id", 128, valid_id_request);
open_id!(CandidateId, "builder candidate id", 128, valid_id_request);
open_id!(OutputName, "output name", 64, valid_output_name);
open_id!(FeatureLabel, "feature label", 64, valid_label);
open_id!(PlatformLabel, "platform label", 64, valid_label);
open_id!(TargetSelector, "target selector", 256, valid_token);

/// Requested or effective output verification mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum VerificationMode {
    /// Trust the explicitly trusted builder's signed provenance and declared
    /// output identities.
    #[default]
    TrustedBuilder,
    /// Verify outputs against content identities/hashes supplied by the
    /// adapter before the build (for example fixed-output content hashes).
    ContentAddressed,
    /// Rebuild the step on an independent builder and compare canonical
    /// content/NAR output digests.
    RebuildVerify,
}

impl VerificationMode {
    /// Canonical kebab-case string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            VerificationMode::TrustedBuilder => "trusted-builder",
            VerificationMode::ContentAddressed => "content-addressed",
            VerificationMode::RebuildVerify => "rebuild-verify",
        }
    }

    /// Parses a TOML/CLI verification mode value.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "trusted-builder" | "trusted_builder" | "trusted" => {
                Some(VerificationMode::TrustedBuilder)
            }
            "content-addressed" | "content_addressed" | "content" => {
                Some(VerificationMode::ContentAddressed)
            }
            "rebuild-verify" | "rebuild_verify" | "rebuild" => {
                Some(VerificationMode::RebuildVerify)
            }
            _ => None,
        }
    }

    /// Whether an actual mode satisfies a required minimum mode.
    ///
    /// Policy may strengthen a mode but never weaken it: trusted-builder is
    /// satisfied by any stronger mode, content-addressed requires content
    /// verification (or an independent rebuild comparing canonical digests),
    /// and rebuild-verify requires rebuild verification.
    pub fn satisfies(&self, required: VerificationMode) -> bool {
        match required {
            VerificationMode::TrustedBuilder => true,
            VerificationMode::ContentAddressed => matches!(
                self,
                VerificationMode::ContentAddressed | VerificationMode::RebuildVerify
            ),
            VerificationMode::RebuildVerify => *self == VerificationMode::RebuildVerify,
        }
    }
}

/// Explicit step-level rebuild-verifiability marker.
///
/// Never inferred from graph shape; the adapter declares it from descriptor
/// metadata/policy (for example fixed outputs or an explicit opt-in list).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RebuildVerifiability {
    /// Not declared rebuildable/comparable for independent rebuild verification.
    #[default]
    NotSupported,
    /// Adapter declares comparable canonical output digests for rebuilds.
    Comparable,
    /// Outputs have pre-declared content identities (fixed-output/CA).
    ContentAddressed,
}

impl RebuildVerifiability {
    /// Canonical string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            RebuildVerifiability::NotSupported => "not_supported",
            RebuildVerifiability::Comparable => "comparable",
            RebuildVerifiability::ContentAddressed => "content_addressed",
        }
    }
}

/// Semantic step network requirement/policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// No network access; sandboxed build only.
    #[default]
    None,
    /// Fixed-output step allowed to fetch network content with hash
    /// verification; no other network access.
    FixedOutput,
    /// Explicitly allowed general network access (still sandboxed).
    Allowed,
}

impl NetworkPolicy {
    /// Canonical string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            NetworkPolicy::None => "none",
            NetworkPolicy::FixedOutput => "fixed_output",
            NetworkPolicy::Allowed => "allowed",
        }
    }

    /// Whether a fixed-output step is permitted by this policy.
    pub fn allows_fixed_output(&self) -> bool {
        matches!(self, NetworkPolicy::FixedOutput | NetworkPolicy::Allowed)
    }

    /// Whether general network access is permitted by this policy.
    pub fn allows_network(&self) -> bool {
        matches!(self, NetworkPolicy::Allowed)
    }
}

/// Semantic isolation requirement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IsolationPolicy {
    /// Build must run inside the adapter's local sandbox.
    #[default]
    Sandboxed,
    /// Requested unsandboxed execution; adapters must reject this typed.
    Unsandboxed,
}

impl IsolationPolicy {
    /// Canonical string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            IsolationPolicy::Sandboxed => "sandboxed",
            IsolationPolicy::Unsandboxed => "unsandboxed",
        }
    }
}

/// Resource hints/limits attached to a build step (declared, never live data).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourceHints {
    /// CPU cores hint.
    #[serde(default)]
    pub cpu_cores: Option<u32>,
    /// Memory limit hint in bytes.
    #[serde(default)]
    pub memory_bytes: Option<u64>,
    /// Disk space limit hint in bytes.
    #[serde(default)]
    pub disk_bytes: Option<u64>,
}

impl ResourceHints {
    /// Validates bounded resource hints.
    pub fn validate(&self) -> Result<(), BuildError> {
        if let Some(cores) = self.cpu_cores {
            if cores == 0 || cores > 1024 {
                return Err(BuildError::GraphInvalid(
                    "resource hint cpu_cores must be 1..=1024".into(),
                ));
            }
        }
        for (name, value) in [
            ("memory_bytes", self.memory_bytes),
            ("disk_bytes", self.disk_bytes),
        ] {
            if let Some(value) = value {
                if value == 0 || value > 1 << 60 {
                    return Err(BuildError::GraphInvalid(format!(
                        "resource hint {name} must be 1..=2^60 bytes"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Semantic requirements the core scheduler understands for one build step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildRequirements {
    /// Open platform/system labels required by the step (at least one).
    pub systems: Vec<PlatformLabel>,
    /// Open feature labels required by the step.
    #[serde(default)]
    pub features: Vec<FeatureLabel>,
    /// Builder slots the step occupies (default 1).
    pub slots: u32,
    /// Resource hints/limits.
    #[serde(default)]
    pub resources: ResourceHints,
    /// Network policy/requirement.
    #[serde(default)]
    pub network: NetworkPolicy,
    /// Isolation requirement (sandboxed by default).
    #[serde(default)]
    pub isolation: IsolationPolicy,
    /// Per-step timeout in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Explicit adapter-declared rebuild-verifiability marker.
    #[serde(default)]
    pub rebuild_verifiability: RebuildVerifiability,
}

impl Default for BuildRequirements {
    fn default() -> Self {
        Self {
            systems: vec![PlatformLabel::parse("linux").expect("built-in platform is valid")],
            features: Vec::new(),
            slots: 1,
            resources: ResourceHints::default(),
            network: NetworkPolicy::None,
            isolation: IsolationPolicy::Sandboxed,
            timeout_ms: None,
            rebuild_verifiability: RebuildVerifiability::NotSupported,
        }
    }
}

impl BuildRequirements {
    /// Creates requirements for one platform with default policies.
    pub fn for_platform(system: PlatformLabel) -> Self {
        Self {
            systems: vec![system],
            ..Self::default()
        }
    }

    /// Sorts and deduplicates unordered set fields for canonical hashing.
    pub fn normalize(&mut self) {
        self.systems.sort();
        self.systems.dedup();
        self.features.sort();
        self.features.dedup();
    }

    /// Validates requirement bounds and semantic combinations.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.systems.is_empty() {
            return Err(BuildError::GraphInvalid(
                "step requirements must name at least one system".into(),
            ));
        }
        if self.systems.len() > 16 || self.features.len() > 64 {
            return Err(BuildError::GraphInvalid(
                "step requirements exceed platform/feature bounds".into(),
            ));
        }
        if self.slots == 0 || self.slots > 64 {
            return Err(BuildError::GraphInvalid("step slots must be 1..=64".into()));
        }
        if let Some(timeout_ms) = self.timeout_ms {
            if timeout_ms == 0 {
                return Err(BuildError::GraphInvalid(
                    "step timeout_ms must be greater than zero".into(),
                ));
            }
        }
        if self.network == NetworkPolicy::FixedOutput
            && self.rebuild_verifiability == RebuildVerifiability::NotSupported
        {
            // Fixed-output steps are content-addressed unless the adapter says
            // otherwise; this is not an error, but callers should not assume
            // rebuild comparability. Nothing to validate.
        }
        self.resources.validate()
    }

    /// Whether these requirements need network/hash-verified FOD policy.
    pub fn requires_fixed_output_policy(&self) -> bool {
        self.network.allows_fixed_output()
    }
}

/// One adapter-declared action schema version.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct ActionSchema {
    /// Open action kind identifier.
    pub action_kind: ActionKind,
    /// Exact supported action payload schema version (must be > 0).
    pub schema_version: u32,
}

/// Explicit adapter metadata describing rebuild verification support.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildRebuildSupport {
    /// Adapter can declare steps comparable for independent rebuilds.
    pub comparable: bool,
    /// Adapter provides content-addressed output identities for some steps.
    pub content_addressed: bool,
    /// Comparable steps require explicit opt-in metadata/policy rather than
    /// being inferred from graph shape.
    pub requires_explicit_opt_in: bool,
}

/// Runtime-registered, open build-system adapter descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildSystemDescriptor {
    /// Open adapter/build-system id.
    pub adapter_id: BuildSystemId,
    /// Adapter version label.
    pub adapter_version: String,
    /// Descriptor schema version (must be [`BUILD_DESCRIPTOR_SCHEMA_VERSION`]).
    pub descriptor_schema_version: u32,
    /// Action kinds/schema versions the adapter can plan, execute and verify.
    pub action_schemas: Vec<ActionSchema>,
    /// Verification modes the adapter supports.
    pub verification_modes: Vec<VerificationMode>,
    /// Open platform labels the adapter can handle.
    #[serde(default)]
    pub platforms: Vec<PlatformLabel>,
    /// Open feature labels declared by the adapter.
    #[serde(default)]
    pub features: Vec<FeatureLabel>,
    /// Isolation policies the adapter supports (must include Sandboxed).
    pub isolation: Vec<IsolationPolicy>,
    /// Network policies the adapter supports.
    pub network_policies: Vec<NetworkPolicy>,
    /// Whether the adapter can plan a distributed graph (false = fallback only).
    pub supports_distributed_graph: bool,
    /// Explicit rebuild-verifiability metadata.
    pub rebuild_support: BuildRebuildSupport,
    /// Open adapter metadata (version matrix, limitations, settings names).
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl BuildSystemDescriptor {
    /// Sorts/deduplicates unordered collections into canonical form.
    pub fn normalize(&mut self) {
        self.action_schemas.sort();
        self.action_schemas.dedup();
        self.verification_modes.sort_by_key(|mode| mode.as_str());
        self.verification_modes.dedup();
        self.platforms.sort();
        self.platforms.dedup();
        self.features.sort();
        self.features.dedup();
        self.isolation.sort_by_key(|policy| policy.as_str());
        self.isolation.dedup();
        self.network_policies.sort_by_key(|policy| policy.as_str());
        self.network_policies.dedup();
    }

    /// Validates descriptor bounds, schema version and open metadata.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.descriptor_schema_version != BUILD_DESCRIPTOR_SCHEMA_VERSION {
            return Err(BuildError::AdapterUnsupported(format!(
                "adapter `{}` descriptor schema version {} is unsupported (expected {})",
                self.adapter_id, self.descriptor_schema_version, BUILD_DESCRIPTOR_SCHEMA_VERSION
            )));
        }
        if self.adapter_version.trim().is_empty()
            || self.adapter_version.len() > 128
            || self.adapter_version.chars().any(char::is_control)
        {
            return Err(BuildError::AdapterUnsupported(format!(
                "adapter `{}` has an invalid adapter_version",
                self.adapter_id
            )));
        }
        if self.action_schemas.is_empty() || self.action_schemas.len() > MAX_ACTION_SCHEMAS {
            return Err(BuildError::AdapterUnsupported(format!(
                "adapter `{}` must declare 1..={MAX_ACTION_SCHEMAS} action schemas",
                self.adapter_id
            )));
        }
        for schema in &self.action_schemas {
            if schema.schema_version == 0 {
                return Err(BuildError::AdapterUnsupported(format!(
                    "adapter `{}` action schema version must be > 0",
                    self.adapter_id
                )));
            }
        }
        if self.verification_modes.is_empty() {
            return Err(BuildError::AdapterUnsupported(format!(
                "adapter `{}` must declare supported verification modes",
                self.adapter_id
            )));
        }
        if !self.isolation.contains(&IsolationPolicy::Sandboxed) {
            return Err(BuildError::AdapterUnsupported(format!(
                "adapter `{}` must support sandboxed isolation",
                self.adapter_id
            )));
        }
        validate_open_metadata(&self.metadata)?;
        if self.rebuild_support.requires_explicit_opt_in
            && !(self.rebuild_support.comparable || self.rebuild_support.content_addressed)
        {
            return Err(BuildError::AdapterUnsupported(
                "rebuild opt-in metadata declared without comparable/content-addressed support"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Normalizes and validates the descriptor.
    pub fn normalized_validated(&self) -> Result<Self, BuildError> {
        let mut normalized = self.clone();
        normalized.normalize();
        normalized.validate()?;
        Ok(normalized)
    }

    /// Whether the descriptor supports the action kind/schema version.
    pub fn supports_action(&self, action_kind: &ActionKind, schema_version: u32) -> bool {
        self.action_schemas.iter().any(|schema| {
            &schema.action_kind == action_kind && schema.schema_version == schema_version
        })
    }

    /// Whether the descriptor declares support for a verification mode.
    pub fn supports_verification(&self, mode: VerificationMode) -> bool {
        self.verification_modes.contains(&mode)
    }

    /// Whether the descriptor supports an isolation policy.
    pub fn supports_isolation(&self, policy: IsolationPolicy) -> bool {
        self.isolation.contains(&policy)
    }

    /// Whether the descriptor supports a network policy.
    pub fn supports_network(&self, policy: NetworkPolicy) -> bool {
        self.network_policies.contains(&policy)
    }

    /// Whether the descriptor declares a required platform (empty = any).
    pub fn supports_platform(&self, platform: &PlatformLabel) -> bool {
        self.platforms.is_empty() || self.platforms.contains(platform)
    }

    /// Whether the descriptor supports a required feature.
    pub fn supports_feature(&self, feature: &FeatureLabel) -> bool {
        self.features.is_empty() || self.features.contains(feature)
    }

    /// Validates that a verification mode is both declared and applicable to
    /// the graph requirements, returning a typed refusal otherwise.
    pub fn require_verification(
        &self,
        mode: VerificationMode,
        requirements: &[BuildRequirements],
    ) -> Result<(), BuildError> {
        if !self.supports_verification(mode) {
            return Err(BuildError::VerificationUnsupported(format!(
                "adapter `{}` does not support verification mode `{}`",
                self.adapter_id,
                mode.as_str()
            )));
        }
        match mode {
            VerificationMode::TrustedBuilder => Ok(()),
            VerificationMode::ContentAddressed => {
                if !self.rebuild_support.content_addressed {
                    return Err(BuildError::VerificationUnsupported(format!(
                        "adapter `{}` does not provide content-addressed output identities",
                        self.adapter_id
                    )));
                }
                if requirements.iter().any(|requirements| {
                    requirements.rebuild_verifiability != RebuildVerifiability::ContentAddressed
                }) {
                    return Err(BuildError::VerificationUnsupported(
                        "content-addressed verification requires a content identity for every step; the graph contains steps without one".into(),
                    ));
                }
                Ok(())
            }
            VerificationMode::RebuildVerify => {
                if !self.rebuild_support.comparable {
                    return Err(BuildError::VerificationUnsupported(format!(
                        "adapter `{}` does not declare rebuild-comparable steps",
                        self.adapter_id
                    )));
                }
                if requirements.iter().any(|requirements| {
                    !matches!(
                        requirements.rebuild_verifiability,
                        RebuildVerifiability::Comparable | RebuildVerifiability::ContentAddressed
                    )
                }) {
                    return Err(BuildError::VerificationUnsupported(
                        "rebuild verification requires every step to be explicitly declared rebuild-comparable or content-addressed".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Validates bounded open metadata maps (no control characters or secret keys).
pub fn validate_open_metadata(metadata: &BTreeMap<String, String>) -> Result<(), BuildError> {
    if metadata.len() > MAX_OPEN_METADATA_ENTRIES {
        return Err(BuildError::GraphInvalid(format!(
            "metadata exceeds {MAX_OPEN_METADATA_ENTRIES} entries"
        )));
    }
    for (key, value) in metadata {
        if key.is_empty()
            || key.len() > 128
            || key.trim() != key
            || key.chars().any(char::is_control)
        {
            return Err(BuildError::GraphInvalid(format!(
                "metadata key `{key}` must be 1..=128 trimmed non-control characters"
            )));
        }
        let lower = key.to_ascii_lowercase();
        if [
            "secret",
            "token",
            "password",
            "passphrase",
            "private_key",
            "credential",
            "api_key",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            return Err(BuildError::GraphInvalid(format!(
                "metadata key `{key}` may carry secret material"
            )));
        }
        if value.len() > 1024 || value.chars().any(char::is_control) {
            return Err(BuildError::GraphInvalid(format!(
                "metadata value for `{key}` exceeds 1024 characters or contains control characters"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> BuildSystemDescriptor {
        BuildSystemDescriptor {
            adapter_id: BuildSystemId::parse("nix").unwrap(),
            adapter_version: "1".into(),
            descriptor_schema_version: BUILD_DESCRIPTOR_SCHEMA_VERSION,
            action_schemas: vec![ActionSchema {
                action_kind: ActionKind::parse("nix.derivation").unwrap(),
                schema_version: 1,
            }],
            verification_modes: vec![
                VerificationMode::TrustedBuilder,
                VerificationMode::ContentAddressed,
                VerificationMode::RebuildVerify,
            ],
            platforms: vec![PlatformLabel::parse("x86_64-linux").unwrap()],
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![NetworkPolicy::None, NetworkPolicy::FixedOutput],
            supports_distributed_graph: true,
            rebuild_support: BuildRebuildSupport {
                comparable: true,
                content_addressed: true,
                requires_explicit_opt_in: true,
            },
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn identifiers_validate_and_reject_malformed_values() {
        assert_eq!(BuildSystemId::parse("nix").unwrap().as_str(), "nix");
        assert!(BuildSystemId::parse("").is_err());
        assert!(BuildSystemId::parse("nix build").is_err());
        assert!(BuildSystemId::parse("../nix").is_err());
        assert!(StepId::parse("step-1").is_ok());
        assert!(OutputName::parse("out").is_ok());
        assert!(OutputName::parse("a/b").is_err());
        assert!(FeatureLabel::parse("big-parallel").is_ok());
        assert!(PlatformLabel::parse("x86_64-linux").is_ok());
        let parsed: BuildSystemId = serde_json::from_str("\"nix\"").unwrap();
        assert_eq!(parsed.as_str(), "nix");
        assert!(serde_json::from_str::<BuildSystemId>("\"bad id\"").is_err());
    }

    #[test]
    fn descriptor_normalizes_and_validates_schema_and_metadata() {
        let mut desc = descriptor();
        desc.platforms
            .push(PlatformLabel::parse("aarch64-linux").unwrap());
        desc.platforms
            .push(PlatformLabel::parse("aarch64-linux").unwrap());
        let normalized = desc.normalized_validated().unwrap();
        assert_eq!(normalized.platforms.len(), 2);
        assert!(normalized.supports_action(&ActionKind::parse("nix.derivation").unwrap(), 1));
        assert!(!normalized.supports_action(&ActionKind::parse("nix.derivation").unwrap(), 2));
        assert!(normalized.supports_verification(VerificationMode::RebuildVerify));
        assert!(normalized.supports_isolation(IsolationPolicy::Sandboxed));
        assert!(!normalized.supports_isolation(IsolationPolicy::Unsandboxed));

        let mut bad_version = descriptor();
        bad_version.descriptor_schema_version = 99;
        assert!(matches!(
            bad_version.validate(),
            Err(BuildError::AdapterUnsupported(_))
        ));
        let mut no_sandbox = descriptor();
        no_sandbox.isolation = Vec::new();
        assert!(matches!(
            no_sandbox.validate(),
            Err(BuildError::AdapterUnsupported(_))
        ));
        let mut secret = descriptor();
        secret.metadata.insert("api_key".into(), "x".into());
        assert!(matches!(
            secret.validate(),
            Err(BuildError::GraphInvalid(_))
        ));
    }

    #[test]
    fn verification_mode_strength_never_weakens_required_policy() {
        assert!(VerificationMode::TrustedBuilder.satisfies(VerificationMode::TrustedBuilder));
        assert!(VerificationMode::ContentAddressed.satisfies(VerificationMode::TrustedBuilder));
        assert!(VerificationMode::RebuildVerify.satisfies(VerificationMode::TrustedBuilder));
        assert!(VerificationMode::ContentAddressed.satisfies(VerificationMode::ContentAddressed));
        assert!(!VerificationMode::TrustedBuilder.satisfies(VerificationMode::ContentAddressed));
        assert!(VerificationMode::RebuildVerify.satisfies(VerificationMode::ContentAddressed));
        assert!(!VerificationMode::ContentAddressed.satisfies(VerificationMode::RebuildVerify));
        assert!(VerificationMode::RebuildVerify.satisfies(VerificationMode::RebuildVerify));
        assert_eq!(
            VerificationMode::parse("trusted-builder"),
            Some(VerificationMode::TrustedBuilder)
        );
        assert_eq!(VerificationMode::parse("nope"), None);
    }

    #[test]
    fn verification_requirements_reject_unsupported_combinations() {
        let desc = descriptor().normalized_validated().unwrap();
        let normal = vec![BuildRequirements::default()];
        assert!(desc
            .require_verification(VerificationMode::TrustedBuilder, &normal)
            .is_ok());
        assert!(matches!(
            desc.require_verification(VerificationMode::ContentAddressed, &normal),
            Err(BuildError::VerificationUnsupported(_))
        ));
        assert!(matches!(
            desc.require_verification(VerificationMode::RebuildVerify, &normal),
            Err(BuildError::VerificationUnsupported(_))
        ));
        let mut comparable = BuildRequirements {
            rebuild_verifiability: RebuildVerifiability::Comparable,
            ..BuildRequirements::default()
        };
        assert!(desc
            .require_verification(VerificationMode::RebuildVerify, &[comparable.clone()])
            .is_ok());
        comparable.rebuild_verifiability = RebuildVerifiability::ContentAddressed;
        assert!(desc
            .require_verification(VerificationMode::ContentAddressed, &[comparable])
            .is_ok());
        let mut no_ca = descriptor();
        no_ca.rebuild_support.content_addressed = false;
        no_ca
            .verification_modes
            .retain(|mode| *mode != VerificationMode::ContentAddressed);
        let no_ca = no_ca.normalized_validated().unwrap();
        assert!(matches!(
            no_ca.require_verification(
                VerificationMode::ContentAddressed,
                &[BuildRequirements {
                    rebuild_verifiability: RebuildVerifiability::ContentAddressed,
                    ..BuildRequirements::default()
                }]
            ),
            Err(BuildError::VerificationUnsupported(_))
        ));
    }

    #[test]
    fn requirements_validate_slots_systems_timeouts_and_normalize() {
        let mut req = BuildRequirements {
            systems: vec![
                PlatformLabel::parse("b-linux").unwrap(),
                PlatformLabel::parse("a-linux").unwrap(),
                PlatformLabel::parse("a-linux").unwrap(),
            ],
            features: vec![
                FeatureLabel::parse("kvm").unwrap(),
                FeatureLabel::parse("big-parallel").unwrap(),
            ],
            ..BuildRequirements::default()
        };
        req.normalize();
        assert_eq!(req.systems.len(), 2);
        assert_eq!(req.systems[0].as_str(), "a-linux");
        assert_eq!(req.features[0].as_str(), "big-parallel");
        req.validate().unwrap();
        req.slots = 0;
        assert!(req.validate().is_err());
        req.slots = 1;
        req.systems.clear();
        assert!(req.validate().is_err());
        let bad_timeout = BuildRequirements {
            timeout_ms: Some(0),
            ..BuildRequirements::default()
        };
        assert!(bad_timeout.validate().is_err());
        assert!(NetworkPolicy::FixedOutput.allows_fixed_output());
        assert!(!NetworkPolicy::FixedOutput.allows_network());
        assert!(!NetworkPolicy::None.allows_fixed_output());
    }
}
