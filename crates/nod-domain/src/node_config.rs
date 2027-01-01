//! Strict node configuration model shared by the TOML file and the generated
//! NixOS module options.
//!
//! The document is intentionally strict (`deny_unknown_fields` at every
//! level) and validated in pure Rust. Identity, enrollment, trust and policy
//! fields are parsed and validated here; paths that define durable state must
//! be absolute.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::{
    ArtifactLimits, ArtifactTrustPolicy, DEFAULT_MAX_ARTIFACT_BYTES, DEFAULT_MAX_ARTIFACT_CHUNKS,
    DEFAULT_MAX_MANIFEST_BYTES, MAX_ARTIFACT_CHUNK_BYTES,
};
use crate::cache::CacheConfig;
use crate::capability::{
    CapabilityDescriptor, CapabilityEnvironment, NodeCapabilityId, NodeCapabilitySet,
    NodeDescriptor, NodeLimits,
};
use crate::errors::NodError;
use crate::host::validate_role_labels;
use crate::identity::{NodeId, TrustAnchors};
use crate::plan::RolloutStrategy;
use crate::store_path::{
    validate_nix_store_path, StoreCleanupLimits, StorePathLimits, StoreStagingLimits,
    StoreTransferLimits, StoreTrustPolicy,
};

/// Complete node configuration document (`node.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Node labels advertised in the node descriptor.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Operator tags advertised in the node descriptor.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Role presets advertised in the node descriptor.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Node identity key path and pinned node id.
    #[serde(default)]
    pub identity: IdentityConfig,
    /// Coordinator enrollment settings.
    #[serde(default)]
    pub enrollment: EnrollmentConfig,
    /// Tenant/trust-domain binding, trust anchors and revocation list.
    #[serde(default)]
    pub trust: TrustConfig,
    /// Enabled capabilities.
    #[serde(default)]
    pub capabilities: CapabilitiesConfig,
    /// Explicit node peers (node id, endpoint/ticket and expected capabilities).
    #[serde(default)]
    pub peers: BTreeMap<String, NodePeerConfig>,
    /// Transport configuration.
    #[serde(default)]
    pub transport: TransportConfig,
    /// State directory layout.
    #[serde(default)]
    pub state: StateConfig,
    /// Policy trust anchors.
    #[serde(default)]
    pub policy: PolicyConfig,
    /// Integration reconciliation loop configuration.
    #[serde(default)]
    pub integrations: IntegrationsConfig,
    /// Provider adapter plugin runner configuration.
    #[serde(default)]
    pub providers: ProviderRunnersConfig,
    /// Optional local GitOps loop.
    #[serde(default)]
    pub gitops: Option<GitOpsConfig>,
    /// Optional coordinator peer configuration.
    #[serde(default)]
    pub coordinator: Option<CoordinatorConfig>,
    /// Optional desired-state authority configuration.
    #[serde(default)]
    pub authority: Option<AuthorityConfig>,
    /// Optional desired-state lease configuration.
    #[serde(default)]
    pub lease: Option<LeaseConfig>,
    /// Optional command execution capability (disabled by default).
    #[serde(default)]
    pub exec: ExecConfig,
    /// Generic artifact transfer configuration (opaque content only).
    #[serde(default)]
    pub artifacts: ArtifactsConfig,
    /// Namespace-scoped cache engine and opt-in HTTP binary-cache listener.
    #[serde(default)]
    pub cache: CacheConfig,
    /// Core store-path distribution configuration (`[store]`).
    #[serde(default)]
    pub store: StoreConfig,
    /// Optional distributed build adapter/builder/coordinator configuration.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub build: crate::build::config::BuildConfig,
    /// Audit forwarding configuration.
    #[serde(default)]
    pub audit: AuditConfig,
}

impl NodeConfig {
    /// Parses and validates a node configuration document from TOML text.
    pub fn parse(raw: &str) -> Result<Self, NodError> {
        let config: Self = toml::from_str(raw)
            .map_err(|error| NodError::config(format!("invalid node config: {error}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Validates cross-field and value constraints.
    pub fn validate(&self) -> Result<(), NodError> {
        for key in self.labels.keys() {
            if key.trim().is_empty() {
                return Err(NodError::config("node config label keys must not be empty"));
            }
        }
        validate_non_empty_list("node config tags", &self.tags)?;
        validate_role_labels(&self.roles)?;

        self.identity.validate()?;
        self.enrollment.validate()?;
        self.trust.validate()?;
        self.capabilities.validate()?;
        for (name, peer) in &self.peers {
            validate_token("peers.name", name)?;
            peer.validate(name)?;
        }
        self.transport.validate()?;
        self.state.validate()?;
        self.policy.validate()?;
        self.integrations.validate()?;
        self.providers.validate()?;
        if let Some(gitops) = &self.gitops {
            gitops.validate()?;
        }
        if let Some(coordinator) = &self.coordinator {
            coordinator.validate()?;
            if coordinator.enrollment.enabled {
                let coordinator_id = coordinator.parsed_node_id()?.ok_or_else(|| {
                    NodError::config("coordinator.enrollment.enabled requires coordinator.node_id")
                })?;
                if let Some(pinned) = self.pinned_node_id()? {
                    if pinned != coordinator_id {
                        return Err(NodError::config(
                            "coordinator.node_id must equal identity.node_id when coordinator.enrollment.enabled = true",
                        ));
                    }
                }
                let tenant = self.trust.tenant.as_deref().ok_or_else(|| {
                    NodError::config("coordinator.enrollment.enabled requires trust.tenant")
                })?;
                validate_token("trust.tenant", tenant)?;
                let trust_domain = self.trust.trust_domain.as_deref().ok_or_else(|| {
                    NodError::config("coordinator.enrollment.enabled requires trust.trust_domain")
                })?;
                validate_token("trust.trust_domain", trust_domain)?;
            }
        }
        if self.enrollment.remote {
            if !self.identity_enabled() {
                return Err(NodError::config(
                    "enrollment.remote = true requires node identity configuration ([identity])",
                ));
            }
            if !self.transport.iroh.enabled {
                return Err(NodError::config(
                    "enrollment.remote = true requires [transport.iroh] enabled = true",
                ));
            }
            let tenant = self.trust.tenant.as_deref().ok_or_else(|| {
                NodError::config("enrollment.remote = true requires trust.tenant")
            })?;
            validate_token("trust.tenant", tenant)?;
            let trust_domain = self.trust.trust_domain.as_deref().ok_or_else(|| {
                NodError::config("enrollment.remote = true requires trust.trust_domain")
            })?;
            validate_token("trust.trust_domain", trust_domain)?;
        }
        if let Some(authority) = &self.authority {
            authority.validate()?;
        }
        self.validate_customer_held()?;
        if let Some(lease) = &self.lease {
            lease.validate()?;
        }
        self.exec.validate()?;
        self.artifacts.validate()?;
        self.cache.validate()?;
        self.store.validate()?;
        if self.store.serve.enabled
            && !self
                .capabilities
                .enabled
                .iter()
                .any(|id| id.as_str() == crate::capability::builtin::STORE_SERVE)
        {
            return Err(NodError::config(
                "store.serve.enabled requires capabilities.enabled to include store.serve",
            ));
        }
        if self
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == crate::capability::builtin::STORE_PULL)
        {
            if !self.transport.iroh.enabled {
                return Err(NodError::config(
                    "store.pull capability requires [transport.iroh] enabled = true",
                ));
            }
            if !self.identity_enabled() {
                return Err(NodError::config(
                    "store.pull capability requires node identity configuration ([identity])",
                ));
            }
        }
        self.build.validate()?;
        self.validate_build_role()?;
        if let Some(gitops) = &self.gitops {
            if gitops.build.distributed != crate::build::plan::DistributedBuildMode::Off
                && self.build.adapters.is_empty()
            {
                return Err(NodError::config(
                    "gitops.build.distributed requires at least one adapter in [build].adapters",
                ));
            }
        }
        self.audit.validate(&self.peers)?;

        if let Some(gitops) = &self.gitops {
            let needs_gitops_capability = gitops.has_scope() || gitops.pull.enabled;
            if needs_gitops_capability
                && !self
                    .capabilities
                    .enabled
                    .iter()
                    .any(|id| id.as_str() == crate::capability::builtin::DESIRED_GITOPS)
            {
                return Err(NodError::config(
                    "gitops configuration requires capabilities.enabled to include desired.gitops",
                ));
            }
            if gitops.pull.enabled && self.authority.is_none() {
                return Err(NodError::config(
                    "gitops.pull.enabled requires an [authority] configuration",
                ));
            }
            if gitops.pull.enabled {
                self.validate_pull_executor(gitops)?;
            }
            if gitops.release_authorizations_dir.is_some() && !gitops.has_scope() {
                return Err(NodError::config(
                    "gitops.release_authorizations_dir requires a coordinator gitops scope",
                ));
            }
        }

        Ok(())
    }

    /// Whether this node is configured as a distributed build worker/builder.
    pub fn is_build_builder(&self) -> bool {
        self.build.pull_mode
            || self
                .capabilities
                .enabled
                .iter()
                .any(|id| id.as_str() == crate::capability::builtin::BUILD_EXECUTE)
    }

    /// Whether `authority.kind = "customer_held"` is configured.
    pub fn is_customer_held(&self) -> bool {
        self.authority
            .as_ref()
            .is_some_and(|authority| authority.kind == AuthorityKind::CustomerHeld)
    }

    /// Effective `gitops.pull.local_rollback`: explicit value when set,
    /// otherwise default true in customer-held mode and false otherwise
    /// (the NixOS module materializes the device-profile default as explicit).
    pub fn local_rollback_effective(&self) -> bool {
        self.gitops
            .as_ref()
            .and_then(|gitops| gitops.pull.local_rollback)
            .unwrap_or_else(|| self.is_customer_held())
    }

    fn validate_customer_held(&self) -> Result<(), NodError> {
        let Some(authority) = &self.authority else {
            return Ok(());
        };
        if authority.kind != AuthorityKind::CustomerHeld {
            return Ok(());
        }
        let authority_coordinator = authority
            .coordinator_node_id
            .as_deref()
            .map(NodeId::parse_hex)
            .transpose()
            .map_err(|error| NodError::config(format!("authority.coordinator_node_id: {error}")))?
            .ok_or_else(|| {
                NodError::config(
                    "authority.kind = customer_held requires authority.coordinator_node_id",
                )
            })?;
        let keys: Vec<NodeId> = authority
            .authorization_keys
            .iter()
            .map(|value| {
                NodeId::parse_hex(value).map_err(|error| {
                    NodError::config(format!("authority.authorization_keys: {error}"))
                })
            })
            .collect::<Result<_, _>>()?;

        // Rule 2 and 3: local identity and anchor/peer overlap checks.
        let mut identities: Vec<(&str, NodeId)> = Vec::new();
        if let Some(local) = self.pinned_node_id()? {
            identities.push(("identity.node_id", local));
        }
        if let Some(local) = self
            .identity
            .node_id
            .as_deref()
            .map(NodeId::parse_hex)
            .transpose()
            .map_err(|error| NodError::config(format!("identity.node_id: {error}")))?
        {
            if !identities.iter().any(|(_, existing)| *existing == local) {
                identities.push(("identity.node_id", local));
            }
        }
        for anchor in self.trust_anchors()?.iter() {
            identities.push(("trust.trust_anchors", *anchor));
        }
        for (name, peer) in &self.peers {
            let id = peer
                .node_id()
                .map_err(|error| NodError::config(format!("peers.{name}.node_id: {error}")))?;
            identities.push(("peers", id));
        }
        if let Some(anchor) = &self.enrollment.trust_anchor {
            let id = NodeId::parse_hex(anchor)
                .map_err(|error| NodError::config(format!("enrollment.trust_anchor: {error}")))?;
            identities.push(("enrollment.trust_anchor", id));
        }
        if let Some(coordinator) = &self.coordinator {
            if let Some(id) = coordinator.parsed_node_id()? {
                identities.push(("coordinator.node_id", id));
            }
            if let Some(anchor) = &coordinator.trust_anchor {
                let id = NodeId::parse_hex(anchor).map_err(|error| {
                    NodError::config(format!("coordinator.trust_anchor: {error}"))
                })?;
                identities.push(("coordinator.trust_anchor", id));
            }
        }
        if let Some(pin) = self.coordinator_node_id()? {
            if pin != authority_coordinator {
                return Err(NodError::config(
                    "enrollment.coordinator_node_id must equal authority.coordinator_node_id in customer-held mode",
                ));
            }
        }
        for (field, id) in &identities {
            if *id == authority_coordinator {
                return Err(NodError::config(format!(
                    "authority.coordinator_node_id must not equal {field} in customer-held mode"
                )));
            }
            if keys.contains(id) {
                return Err(NodError::config(format!(
                    "authority.authorization_keys must not overlap {field} in customer-held mode"
                )));
            }
        }
        if keys.contains(&authority_coordinator) {
            return Err(NodError::config(
                "authority.coordinator_node_id must not be an authorization key in customer-held mode",
            ));
        }
        if !self.policy.trust_anchors.is_empty() {
            return Err(NodError::config(
                "authority.kind = customer_held rejects non-empty policy.trust_anchors",
            ));
        }

        // Rule 4: expose no remote path outside the closed list.
        let Some(gitops) = &self.gitops else {
            return Err(NodError::config(
                "authority.kind = customer_held requires [gitops.pull] enabled",
            ));
        };
        if gitops.has_scope() {
            return Err(NodError::config(
                "authority.kind = customer_held must not declare a local gitops coordinator scope",
            ));
        }
        if !gitops.pull.enabled {
            return Err(NodError::config(
                "authority.kind = customer_held requires gitops.pull.enabled = true",
            ));
        }
        if gitops.pull.actions.contains(&GitOpsPullAction::Rollback) {
            return Err(NodError::config(
                "authority.kind = customer_held rejects gitops.pull.actions rollback",
            ));
        }
        if self.integrations.reconcile {
            return Err(NodError::config(
                "authority.kind = customer_held rejects integrations.reconcile = true",
            ));
        }
        let is_builder_role = self
            .roles
            .iter()
            .any(|role| role.eq_ignore_ascii_case("builder"));
        if self.is_build_builder() || is_builder_role {
            return Err(NodError::config(
                "authority.kind = customer_held rejects builder configuration and builder roles",
            ));
        }
        let store_serve_enabled = self
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == crate::capability::builtin::STORE_SERVE)
            || self.store.serve.enabled;
        if store_serve_enabled {
            return Err(NodError::config(
                "authority.kind = customer_held rejects store serving (store.serve)",
            ));
        }
        Ok(())
    }

    /// Role-aware `[build]` validation. A builder node requires `build.execute`,
    /// at least one configured adapter and core store serving (`store.serve`
    /// capability + `[store.serve].enabled`). Coordinator-only nodes need no
    /// builder capability.
    fn validate_build_role(&self) -> Result<(), NodError> {
        if !self.is_build_builder() {
            return Ok(());
        }
        if !self
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == crate::capability::builtin::BUILD_EXECUTE)
        {
            return Err(NodError::config(
                "build.pull_mode requires capabilities.enabled to include build.execute",
            ));
        }
        if self.build.adapters.is_empty() {
            return Err(NodError::config(
                "builder nodes require at least one adapter in [build].adapters",
            ));
        }
        if !self
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == crate::capability::builtin::STORE_SERVE)
        {
            return Err(NodError::config(
                "builder nodes require capabilities.enabled to include store.serve",
            ));
        }
        if !self.store.serve.enabled {
            return Err(NodError::config(
                "builder output serving requires [store.serve].enabled = true",
            ));
        }
        if !self.transport.iroh.enabled {
            return Err(NodError::config(
                "builder nodes require [transport.iroh] enabled = true",
            ));
        }
        if !self.identity_enabled() {
            return Err(NodError::config(
                "builder nodes require node identity configuration ([identity])",
            ));
        }
        Ok(())
    }

    fn validate_pull_executor(&self, gitops: &GitOpsConfig) -> Result<(), NodError> {
        if !self.transport.iroh.enabled {
            return Err(NodError::config(
                "gitops.pull.enabled requires [transport.iroh] enabled = true",
            ));
        }
        if !self.identity_enabled() {
            return Err(NodError::config(
                "gitops.pull.enabled requires node identity configuration ([identity])",
            ));
        }
        let mut required = vec![
            crate::capability::builtin::STORE_PULL,
            crate::capability::builtin::EXEC_HEALTH,
            crate::capability::builtin::EXEC_STATUS,
        ];
        if gitops
            .pull
            .actions
            .iter()
            .any(|action| *action != GitOpsPullAction::Rollback)
        {
            required.push(crate::capability::builtin::EXEC_ACTIVATE);
        }
        if gitops.pull.actions.contains(&GitOpsPullAction::Rollback)
            || (self.is_customer_held() && self.local_rollback_effective())
        {
            required.push(crate::capability::builtin::EXEC_ROLLBACK);
        }
        for capability in required {
            if !self
                .capabilities
                .enabled
                .iter()
                .any(|id| id.as_str() == capability)
            {
                return Err(NodError::config(format!(
                    "gitops.pull.enabled requires capabilities.enabled to include `{capability}`"
                )));
            }
        }
        Ok(())
    }

    /// Builds the advertised node descriptor from this config, the capability
    /// registry and the locally verified runtime environment.
    pub fn descriptor(
        &self,
        agent_version: impl Into<String>,
        protocol_versions: Vec<String>,
        registry: &NodeCapabilitySet,
        environment: &CapabilityEnvironment,
    ) -> NodeDescriptor {
        NodeDescriptor {
            node_id: self.identity.node_id.clone().unwrap_or_default(),
            tenant: self.trust.tenant.clone(),
            trust_domain: self.trust.trust_domain.clone(),
            labels: self.labels.clone(),
            tags: self.tags.clone(),
            roles: self.roles.clone(),
            agent_version: agent_version.into(),
            protocol_versions,
            capabilities: registry.effective_capabilities(&self.capabilities.enabled, environment),
            limits: NodeLimits {
                max_connections: self.transport.iroh.max_connections,
                max_streams: self.transport.iroh.max_streams,
            },
            transports: Vec::new(),
        }
    }

    /// Whether node identity material is enabled by key path or pinned id.
    pub fn identity_enabled(&self) -> bool {
        self.identity.key_path.is_some() || self.identity.node_id.is_some()
    }

    /// The pinned node id, when configured.
    pub fn pinned_node_id(&self) -> Result<Option<NodeId>, NodError> {
        self.identity
            .node_id
            .as_deref()
            .map(|value| {
                NodeId::parse_hex(value)
                    .map_err(|error| NodError::config(format!("identity.node_id: {error}")))
            })
            .transpose()
    }

    /// The configured trust anchors parsed as Ed25519 node ids.
    pub fn trust_anchors(&self) -> Result<TrustAnchors, NodError> {
        TrustAnchors::parse(&self.trust.trust_anchors)
            .map_err(|error| NodError::config(format!("trust.trust_anchors: {error}")))
    }

    /// Trust anchors plus explicitly configured peer node ids.
    pub fn peer_trust_anchors(&self) -> Result<TrustAnchors, NodError> {
        let mut anchors: Vec<NodeId> = self.trust_anchors()?.iter().copied().collect();
        for peer in self.peers.values() {
            anchors.push(peer.node_id()?);
        }
        if !self.is_customer_held() {
            if let Some(coordinator) = self.coordinator_node_id()? {
                anchors.push(coordinator);
            }
        }
        if let Some(anchor) = &self.enrollment.trust_anchor {
            let node_id = NodeId::parse_hex(anchor)
                .map_err(|error| NodError::config(format!("enrollment.trust_anchor: {error}")))?;
            anchors.push(node_id);
        }
        Ok(TrustAnchors::new(anchors))
    }

    /// Looks up an explicit peer by node id.
    pub fn peer_by_node_id(&self, node_id: &NodeId) -> Option<&NodePeerConfig> {
        self.peers
            .values()
            .find(|peer| peer.node_id().ok().as_ref() == Some(node_id))
    }

    /// The pinned coordinator node id, when configured.
    pub fn coordinator_node_id(&self) -> Result<Option<NodeId>, NodError> {
        self.enrollment
            .coordinator_node_id
            .as_deref()
            .map(|value| {
                NodeId::parse_hex(value).map_err(|error| {
                    NodError::config(format!("enrollment.coordinator_node_id: {error}"))
                })
            })
            .transpose()
    }
}

/// Deserializes a missing or JSON `null` value as `T::default()`.
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Deserializes the NixOS module's `nod.node` JSON object into [`NodeConfig`].
///
/// The module emits camelCase keys and may emit JSON `null` for unset
/// submodules (for example `build`). `NodeConfig` stays strict snake_case for
/// TOML; normalize keys at this boundary while preserving user-keyed maps.
pub(crate) fn deserialize_nix_node_config<'de, D>(
    deserializer: D,
) -> Result<Option<NodeConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => {
            let normalized = normalize_nix_json_keys(value);
            serde_json::from_value(normalized)
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
    }
}

fn normalize_nix_json_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, value) in map {
                let snake = camel_to_snake(&key);
                let value = match snake.as_str() {
                    // These are user-keyed maps, not config field objects.
                    "labels" | "coordinator_quotas" | "adapter_settings" => value,
                    "peers" => normalize_peer_map(value),
                    _ => normalize_nix_json_keys(value),
                };
                out.insert(snake, value);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(normalize_nix_json_keys).collect())
        }
        other => other,
    }
}

fn normalize_peer_map(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(name, config)| (name, normalize_nix_json_keys(config)))
                .collect(),
        ),
        other => normalize_nix_json_keys(other),
    }
}

fn camel_to_snake(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for (index, ch) in key.char_indices() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Node identity key path and pinned node id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdentityConfig {
    /// Path to the node Ed25519 key.
    #[serde(default)]
    pub key_path: Option<PathBuf>,
    /// Pinned/advertised node id (64 lowercase hex Ed25519 public key).
    #[serde(default)]
    pub node_id: Option<String>,
}

impl IdentityConfig {
    fn validate(&self) -> Result<(), NodError> {
        if let Some(path) = &self.key_path {
            validate_path("identity.key_path", path)?;
        }
        if let Some(node_id) = &self.node_id {
            validate_node_id("identity.node_id", node_id)?;
        }
        Ok(())
    }
}

/// Coordinator enrollment settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentConfig {
    /// File containing a one-time enrollment token (never inline).
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Coordinator node id to enroll with.
    #[serde(default)]
    pub coordinator_node_id: Option<String>,
    /// Coordinator addresses/tickets.
    #[serde(default)]
    pub coordinator_addresses: Vec<String>,
    /// Pinned coordinator trust anchor.
    #[serde(default)]
    pub trust_anchor: Option<String>,
    /// Enable remote coordinator enrollment instead of the local token path.
    #[serde(default)]
    pub remote: bool,
    /// Optional human display label (defaults to the OS hostname).
    #[serde(default)]
    pub display_label: Option<String>,
    /// Base retry/poll interval in seconds (1..=300, default 5).
    #[serde(default = "default_enrollment_retry_interval_secs")]
    pub retry_interval_secs: u64,
    /// Maximum retry backoff in seconds (>= retry_interval_secs, <= 3600, default 300).
    #[serde(default = "default_enrollment_max_backoff_secs")]
    pub max_backoff_secs: u64,
}

pub(crate) fn default_enrollment_retry_interval_secs() -> u64 {
    5
}

pub(crate) fn default_enrollment_max_backoff_secs() -> u64 {
    300
}

impl Default for EnrollmentConfig {
    fn default() -> Self {
        Self {
            token_file: None,
            coordinator_node_id: None,
            coordinator_addresses: Vec::new(),
            trust_anchor: None,
            remote: false,
            display_label: None,
            retry_interval_secs: default_enrollment_retry_interval_secs(),
            max_backoff_secs: default_enrollment_max_backoff_secs(),
        }
    }
}

impl EnrollmentConfig {
    /// The single pinned coordinator id (coordinator_node_id or trust_anchor);
    /// fails when both are set and differ.
    pub fn pinned_coordinator_id(&self) -> Result<Option<NodeId>, NodError> {
        let from_node_id = self
            .coordinator_node_id
            .as_deref()
            .map(|value| {
                NodeId::parse_hex(value).map_err(|error| {
                    NodError::config(format!("enrollment.coordinator_node_id: {error}"))
                })
            })
            .transpose()?;
        let from_anchor = self
            .trust_anchor
            .as_deref()
            .map(|value| {
                NodeId::parse_hex(value)
                    .map_err(|error| NodError::config(format!("enrollment.trust_anchor: {error}")))
            })
            .transpose()?;
        match (from_node_id, from_anchor) {
            (Some(left), Some(right)) if left != right => Err(NodError::config(
                "enrollment.coordinator_node_id and enrollment.trust_anchor must match when both are set",
            )),
            (Some(node_id), _) | (_, Some(node_id)) => Ok(Some(node_id)),
            (None, None) => Ok(None),
        }
    }

    fn validate(&self) -> Result<(), NodError> {
        if let Some(path) = &self.token_file {
            validate_path("enrollment.token_file", path)?;
        }
        if let Some(node_id) = &self.coordinator_node_id {
            validate_node_id("enrollment.coordinator_node_id", node_id)?;
        }
        validate_non_empty_list(
            "enrollment.coordinator_addresses",
            &self.coordinator_addresses,
        )?;
        if let Some(anchor) = &self.trust_anchor {
            validate_node_id("enrollment.trust_anchor", anchor)?;
        }
        if !(1..=300).contains(&self.retry_interval_secs) {
            return Err(NodError::config(
                "enrollment.retry_interval_secs must be 1..=300",
            ));
        }
        if self.max_backoff_secs < self.retry_interval_secs || self.max_backoff_secs > 3600 {
            return Err(NodError::config(
                "enrollment.max_backoff_secs must be >= enrollment.retry_interval_secs and <= 3600",
            ));
        }
        if let Some(label) = &self.display_label {
            let count = label.chars().count();
            if count == 0
                || count > 64
                || label.trim().is_empty()
                || label.chars().any(char::is_control)
            {
                return Err(NodError::config(
                    "enrollment.display_label must be 1..=64 printable characters without control characters",
                ));
            }
        }
        let pin = self.pinned_coordinator_id()?;
        if self.remote {
            if self.token_file.is_none() {
                return Err(NodError::config(
                    "enrollment.remote = true requires enrollment.token_file",
                ));
            }
            if pin.is_none() {
                return Err(NodError::config(
                    "enrollment.remote = true requires enrollment.coordinator_node_id or enrollment.trust_anchor",
                ));
            }
            if self.coordinator_addresses.is_empty() {
                return Err(NodError::config(
                    "enrollment.remote = true requires at least one enrollment.coordinator_addresses entry",
                ));
            }
        }
        Ok(())
    }
}

/// Tenant/trust-domain binding, trust anchors and revocation list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrustConfig {
    /// Tenant binding advertised when connected.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust domain advertised when connected.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Trusted Ed25519 public keys/anchors.
    #[serde(default)]
    pub trust_anchors: Vec<String>,
    /// Optional revocation list path.
    #[serde(default)]
    pub revocation_file: Option<PathBuf>,
}

impl TrustConfig {
    fn validate(&self) -> Result<(), NodError> {
        if let Some(tenant) = &self.tenant {
            validate_token("trust.tenant", tenant)?;
        }
        if let Some(domain) = &self.trust_domain {
            validate_token("trust.trust_domain", domain)?;
        }
        validate_node_ids("trust.trust_anchors", &self.trust_anchors)?;
        if let Some(path) = &self.revocation_file {
            validate_path("trust.revocation_file", path)?;
        }
        Ok(())
    }
}

/// Explicit peer configuration for node-to-node routing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodePeerConfig {
    /// Peer node identity (64 lowercase hex Ed25519 public key).
    pub node_id: String,
    /// Explicit Iroh endpoint ticket or node address.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Capabilities expected from this peer (`store.serve`, `cache.serve`,
    /// coordinator/runtime capabilities).
    #[serde(default)]
    pub expected_capabilities: Vec<NodeCapabilityId>,
    /// Explicit cache namespace grants exchanged with this peer. Empty means
    /// no cache access (default deny). Cache-only; `[store.serve]` no longer
    /// carries namespaces.
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Explicit core store-path serving grant for this authenticated peer
    /// (default deny).
    #[serde(default)]
    pub store_serve: bool,
    /// Per-peer concurrent store/cache request cap (`None` uses the default).
    #[serde(default)]
    pub max_concurrent_requests: Option<u32>,
    /// Per-peer cache bandwidth cap in bytes/sec (`None`/0 = unlimited).
    #[serde(default)]
    pub max_bytes_per_sec: Option<u64>,
}

impl NodePeerConfig {
    fn validate(&self, name: &str) -> Result<(), NodError> {
        validate_node_id(&format!("peers.{name}.node_id"), &self.node_id)?;
        if let Some(endpoint) = &self.endpoint {
            validate_token(&format!("peers.{name}.endpoint"), endpoint)?;
        }
        let mut seen = std::collections::BTreeSet::new();
        for capability in &self.expected_capabilities {
            if !seen.insert(capability.clone()) {
                return Err(NodError::config(format!(
                    "peers.{name}.expected_capabilities contains duplicate `{capability}`"
                )));
            }
        }
        let mut namespaces = std::collections::BTreeSet::new();
        for namespace in &self.namespaces {
            let parsed = crate::cache::CacheNamespace::parse(namespace)
                .map_err(|error| NodError::config(format!("peers.{name}.namespaces: {error}")))?;
            if !namespaces.insert(parsed) {
                return Err(NodError::config(format!(
                    "peers.{name}.namespaces contains duplicates"
                )));
            }
        }
        if let Some(max) = self.max_concurrent_requests {
            if max == 0 || max > 256 {
                return Err(NodError::config(format!(
                    "peers.{name}.max_concurrent_requests must be 1..=256"
                )));
            }
        }
        if let Some(bytes) = self.max_bytes_per_sec {
            if bytes == 0 {
                return Err(NodError::config(format!(
                    "peers.{name}.max_bytes_per_sec must be greater than zero when set"
                )));
            }
        }
        Ok(())
    }

    /// The configured peer node id, parsed.
    pub fn node_id(&self) -> Result<NodeId, NodError> {
        NodeId::parse_hex(&self.node_id)
            .map_err(|error| NodError::config(format!("peer node_id: {error}")))
    }
}

/// Enabled capabilities configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesConfig {
    /// Explicitly enabled capability ids. Empty means no capabilities.
    #[serde(default)]
    pub enabled: Vec<NodeCapabilityId>,
    /// Plugin capability descriptors declared directly in node config.
    #[serde(default)]
    pub descriptors: Vec<CapabilityDescriptor>,
}

impl CapabilitiesConfig {
    fn validate(&self) -> Result<(), NodError> {
        let mut seen = std::collections::BTreeSet::new();
        for id in &self.enabled {
            if !seen.insert(id.clone()) {
                return Err(NodError::config(format!(
                    "duplicate enabled capability `{id}`"
                )));
            }
        }
        let mut descriptor_ids = std::collections::BTreeSet::new();
        for descriptor in &self.descriptors {
            descriptor.validate()?;
            if !descriptor_ids.insert(descriptor.id.clone()) {
                return Err(NodError::config(format!(
                    "duplicate capability descriptor `{}`",
                    descriptor.id
                )));
            }
        }
        Ok(())
    }
}

/// Transport configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransportConfig {
    /// Iroh QUIC transport settings.
    #[serde(default)]
    pub iroh: IrohTransportConfig,
    /// Optional TLS gateway fallback transport.
    #[serde(default)]
    pub tls_fallback: Option<TlsFallbackConfig>,
}

impl TransportConfig {
    fn validate(&self) -> Result<(), NodError> {
        self.iroh.validate()?;
        if let Some(tls) = &self.tls_fallback {
            tls.validate()?;
        }
        Ok(())
    }
}

/// Iroh relay selection mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IrohRelayMode {
    /// Relay use disabled.
    Disabled,
    /// Direct connections only, no relay fallback.
    #[default]
    DirectOnly,
    /// Use the configured `relay_urls`.
    Configured,
    /// Explicit opt-in to default/public relays.
    Default,
}

/// Iroh discovery settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IrohDiscoveryConfig {
    /// Enable discovery (off by default; no mandatory public discovery).
    #[serde(default)]
    pub enabled: bool,
    /// Optional discovery service URLs.
    #[serde(default)]
    pub urls: Vec<String>,
}

impl IrohDiscoveryConfig {
    fn validate(&self) -> Result<(), NodError> {
        validate_url_list("transport.iroh.discovery.urls", &self.urls, false)?;
        Ok(())
    }
}

/// Maximum number of inclusive ports allowed in a standalone serving range.
pub const MAX_STANDALONE_PORT_RANGE_PORTS: u16 = 16;

/// Inclusive UDP port range for short-lived standalone CLI serving endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    /// First candidate port in the inclusive range (must be at least `1`).
    #[schemars(range(min = 1))]
    pub start: u16,
    /// Last candidate port in the inclusive range (at most `65535`).
    #[schemars(range(min = 1))]
    pub end: u16,
}

impl PortRange {
    /// Whether `port` lies inside this inclusive range.
    pub fn contains(&self, port: u16) -> bool {
        port >= self.start && port <= self.end
    }

    /// Number of ports in the inclusive range (0 when inverted).
    pub fn span(&self) -> u32 {
        if self.end < self.start {
            0
        } else {
            u32::from(self.end) - u32::from(self.start) + 1
        }
    }

    /// Validates range ordering and the bounded span.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.start == 0 {
            return Err(NodError::config(
                "transport.iroh.standalone_port_range.start must be at least 1",
            ));
        }
        if self.end < self.start {
            return Err(NodError::config(format!(
                "transport.iroh.standalone_port_range must have start <= end (got {}-{})",
                self.start, self.end
            )));
        }
        let span = self.span();
        if span > u32::from(MAX_STANDALONE_PORT_RANGE_PORTS) {
            return Err(NodError::config(format!(
                "transport.iroh.standalone_port_range {}-{} spans {span} ports; at most {MAX_STANDALONE_PORT_RANGE_PORTS} ports are allowed",
                self.start, self.end
            )));
        }
        Ok(())
    }
}

impl std::fmt::Display for PortRange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}-{}", self.start, self.end)
    }
}

/// Iroh transport configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IrohTransportConfig {
    /// Whether the Iroh endpoint is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Relay mode.
    #[serde(default)]
    pub relay_mode: IrohRelayMode,
    /// Configured relay URLs (required for `relay_mode = "configured"`).
    #[serde(default)]
    pub relay_urls: Vec<String>,
    /// Additional CA certificate files (PEM or DER) trusted for configured
    /// self-hosted relays.
    #[serde(default)]
    pub relay_tls_roots: Vec<PathBuf>,
    /// Discovery configuration.
    #[serde(default)]
    pub discovery: IrohDiscoveryConfig,
    /// Bind address/IPv4/IPv6 options.
    #[serde(default)]
    pub bind_addr: Option<String>,
    /// Bind IPv4.
    #[serde(default = "default_true")]
    pub ipv4: bool,
    /// Bind IPv6.
    #[serde(default = "default_true")]
    pub ipv6: bool,
    /// UDP port (`0` selects an ephemeral port).
    #[serde(default)]
    pub port: u16,
    /// Optional inclusive UDP port range for short-lived standalone CLI
    /// serving endpoints. When set, standalone serving binds the first free
    /// port in ascending order instead of the fixed `port`; the daemon always
    /// keeps the configured fixed `port`. Unset preserves the fixed-port
    /// behavior. The range must not include a non-zero `port`.
    #[serde(default)]
    pub standalone_port_range: Option<PortRange>,
    /// Maximum concurrent connections.
    #[serde(default)]
    pub max_connections: Option<u32>,
    /// Maximum concurrent streams per connection.
    #[serde(default)]
    pub max_streams: Option<u32>,
    /// Idle connection timeout in seconds.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    /// Keepalive interval in seconds.
    #[serde(default)]
    pub keepalive_interval_secs: Option<u64>,
    /// ALPN/protocol identifier.
    #[serde(default)]
    pub alpn: Option<String>,
}

fn default_true() -> bool {
    true
}

impl Default for IrohTransportConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            relay_mode: IrohRelayMode::DirectOnly,
            relay_urls: Vec::new(),
            relay_tls_roots: Vec::new(),
            discovery: IrohDiscoveryConfig::default(),
            bind_addr: None,
            ipv4: true,
            ipv6: true,
            port: 0,
            standalone_port_range: None,
            max_connections: None,
            max_streams: None,
            idle_timeout_secs: None,
            keepalive_interval_secs: None,
            alpn: None,
        }
    }
}

impl IrohTransportConfig {
    /// Validates transport configuration constraints.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.relay_mode == IrohRelayMode::Configured {
            if self.relay_urls.is_empty() {
                return Err(NodError::config(
                    "transport.iroh.relay_mode = configured requires non-empty relay_urls",
                ));
            }
            validate_url_list("transport.iroh.relay_urls", &self.relay_urls, true)?;
        } else if !self.relay_urls.is_empty() {
            return Err(NodError::config(
                "transport.iroh.relay_urls requires relay_mode = configured",
            ));
        }
        if !self.relay_tls_roots.is_empty() && self.relay_mode != IrohRelayMode::Configured {
            return Err(NodError::config(
                "transport.iroh.relay_tls_roots requires relay_mode = configured",
            ));
        }
        for root in &self.relay_tls_roots {
            validate_absolute_path("transport.iroh.relay_tls_roots", root)?;
        }
        self.discovery.validate()?;
        if !self.ipv4 && !self.ipv6 {
            return Err(NodError::config(
                "transport.iroh must enable at least one of ipv4 or ipv6",
            ));
        }
        if let Some(bind_addr) = &self.bind_addr {
            let ip = bind_addr.parse::<IpAddr>().map_err(|_| {
                NodError::config(format!(
                    "transport.iroh.bind_addr `{bind_addr}` is not a valid IP address"
                ))
            })?;
            if ip.is_ipv4() && !self.ipv4 {
                return Err(NodError::config(
                    "transport.iroh.bind_addr is IPv4 but ipv4 is disabled",
                ));
            }
            if ip.is_ipv6() && !self.ipv6 {
                return Err(NodError::config(
                    "transport.iroh.bind_addr is IPv6 but ipv6 is disabled",
                ));
            }
        }
        if let Some(range) = &self.standalone_port_range {
            range.validate()?;
            if self.port != 0 && range.contains(self.port) {
                return Err(NodError::config(format!(
                    "transport.iroh.standalone_port_range {range} must not include configured transport.iroh.port {}; choose a range that excludes the stable daemon port or set port = 0",
                    self.port
                )));
            }
        }
        if let Some(max) = self.max_connections {
            if max == 0 {
                return Err(NodError::config(
                    "transport.iroh.max_connections must be greater than zero",
                ));
            }
        }
        if let Some(max) = self.max_streams {
            if max == 0 {
                return Err(NodError::config(
                    "transport.iroh.max_streams must be greater than zero",
                ));
            }
        }
        if let Some(secs) = self.idle_timeout_secs {
            if secs == 0 {
                return Err(NodError::config(
                    "transport.iroh.idle_timeout_secs must be greater than zero",
                ));
            }
        }
        if let Some(secs) = self.keepalive_interval_secs {
            if secs == 0 {
                return Err(NodError::config(
                    "transport.iroh.keepalive_interval_secs must be greater than zero",
                ));
            }
        }
        if let Some(alpn) = &self.alpn {
            validate_alpn(alpn)?;
        }
        Ok(())
    }
}

/// Optional outbound mTLS/HTTP2 TLS gateway fallback transport (same node
/// protocol; off by default; never opens an inbound listener).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TlsFallbackConfig {
    /// Whether the fallback is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Outbound mTLS endpoint URL (`https://...`).
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Expected server name/SNI.
    #[serde(default)]
    pub server_name: Option<String>,
    /// Pinned trust anchor: path to a CA certificate file (PEM or DER) when
    /// set; unset uses the compiled-in public root set.
    #[serde(default)]
    pub trust_anchor: Option<String>,
    /// Connect/operation timeout in seconds.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl TlsFallbackConfig {
    /// Validates TLS fallback transport configuration constraints.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.enabled {
            let endpoint = self.endpoint.as_deref().ok_or_else(|| {
                NodError::config(
                    "transport.tls_fallback.enabled requires transport.tls_fallback.endpoint",
                )
            })?;
            validate_https_url("transport.tls_fallback.endpoint", endpoint)?;
        } else if let Some(endpoint) = &self.endpoint {
            validate_https_url("transport.tls_fallback.endpoint", endpoint)?;
        }
        if let Some(name) = &self.server_name {
            validate_token("transport.tls_fallback.server_name", name)?;
        }
        if let Some(anchor) = &self.trust_anchor {
            validate_token("transport.tls_fallback.trust_anchor", anchor)?;
        }
        if let Some(secs) = self.timeout_secs {
            if secs == 0 {
                return Err(NodError::config(
                    "transport.tls_fallback.timeout_secs must be greater than zero",
                ));
            }
        }
        Ok(())
    }
}

/// Core store-path distribution configuration (`[store]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreConfig {
    /// Optional local Nix store root passed as `--store` (defaults to the
    /// system Nix store).
    #[serde(default)]
    pub nix_store_root: Option<PathBuf>,
    /// Optional shared store-path state directory (defaults to
    /// `<state.root>/shared/store`).
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// Core store serving policy.
    #[serde(default)]
    pub serve: StoreServeConfig,
    /// Pull/serve trust policy.
    #[serde(default)]
    pub trust: StoreTrustPolicy,
    /// Path/manifest/protocol limits.
    #[serde(default)]
    pub limits: StorePathLimits,
    /// Transfer/flight policy.
    #[serde(default)]
    pub transfer: StoreTransferLimits,
    /// Shared staging quota/cleanup policy.
    #[serde(default)]
    pub staging: StoreStagingLimits,
    /// Temp/lease/publication cleanup TTLs.
    #[serde(default)]
    pub cleanup: StoreCleanupLimits,
}

impl StoreConfig {
    fn validate(&self) -> Result<(), NodError> {
        if let Some(path) = &self.nix_store_root {
            validate_absolute_path("store.nix_store_root", path)?;
        }
        if let Some(path) = &self.state_dir {
            validate_absolute_path("store.state_dir", path)?;
        }
        self.serve.validate()?;
        self.trust
            .validate()
            .map_err(|error| NodError::config(format!("store.trust: {error}")))?;
        self.limits
            .validate()
            .map_err(|error| NodError::config(format!("store.limits: {error}")))?;
        self.transfer
            .validate()
            .map_err(|error| NodError::config(format!("store.transfer: {error}")))?;
        self.staging
            .validate()
            .map_err(|error| NodError::config(format!("store.staging: {error}")))?;
        self.cleanup
            .validate()
            .map_err(|error| NodError::config(format!("store.cleanup: {error}")))?;
        Ok(())
    }

    /// Resolved shared store-path state directory for a state configuration.
    pub fn resolved_state_dir(&self, state: &StateConfig) -> PathBuf {
        self.state_dir.clone().unwrap_or_else(|| {
            state
                .shared_dir
                .clone()
                .unwrap_or_else(|| state.root.join("shared"))
                .join("store")
        })
    }
}

/// `[store.serve]` core store-path serving policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreServeConfig {
    /// Enable core store-path serving (`store.serve` capability also required).
    #[serde(default)]
    pub enabled: bool,
    /// Static roots published for serving at startup.
    #[serde(default)]
    pub serve_paths: Vec<String>,
    /// Maximum concurrent on-demand NAR exports/chunk streams (1..=64).
    #[serde(default = "default_store_serve_concurrency")]
    pub max_concurrent_exports: u32,
    /// Request rate cap (0 = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: u32,
    /// Bandwidth cap in bytes/sec (0 = unlimited).
    #[serde(default)]
    pub max_bandwidth_bytes_per_sec: u64,
    /// Bounded in-memory served manifest metadata cache entries (1..=4096).
    #[serde(default = "default_store_manifest_cache_entries")]
    pub manifest_cache_entries: u32,
    /// Optional absolute temporary directory for NAR export/assembly.
    #[serde(default)]
    pub temp_dir: Option<PathBuf>,
}

fn default_store_serve_concurrency() -> u32 {
    4
}

fn default_store_manifest_cache_entries() -> u32 {
    256
}

impl Default for StoreServeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            serve_paths: Vec::new(),
            max_concurrent_exports: default_store_serve_concurrency(),
            max_requests_per_sec: 0,
            max_bandwidth_bytes_per_sec: 0,
            manifest_cache_entries: default_store_manifest_cache_entries(),
            temp_dir: None,
        }
    }
}

impl StoreServeConfig {
    /// Validates core serving configuration.
    pub fn validate(&self) -> Result<(), NodError> {
        let mut paths = std::collections::BTreeSet::new();
        for path in &self.serve_paths {
            validate_nix_store_path(path)
                .map_err(|error| NodError::config(format!("store.serve.serve_paths: {error}")))?;
            if !paths.insert(path.as_str()) {
                return Err(NodError::config(format!(
                    "store.serve.serve_paths contains duplicate path `{path}`"
                )));
            }
        }
        if self.max_concurrent_exports == 0 || self.max_concurrent_exports > 64 {
            return Err(NodError::config(
                "store.serve.max_concurrent_exports must be 1..=64",
            ));
        }
        if self.manifest_cache_entries == 0 || self.manifest_cache_entries > 4096 {
            return Err(NodError::config(
                "store.serve.manifest_cache_entries must be 1..=4096",
            ));
        }
        if let Some(path) = &self.temp_dir {
            validate_absolute_path("store.serve.temp_dir", path)?;
        }
        Ok(())
    }
}

/// Generic artifact transfer and local cache configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactsConfig {
    /// Whether the generic artifact/blob service is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Content-addressed cache root (defaults to `<state.root>/shared/artifacts`).
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// Maximum artifact payload size in bytes.
    #[serde(default = "default_max_artifact_bytes")]
    pub max_blob_bytes: u64,
    /// Maximum bytes per chunk (at most 1 MiB).
    #[serde(default = "default_max_artifact_chunk_bytes")]
    pub max_chunk_bytes: u64,
    /// Maximum chunks per manifest.
    #[serde(default = "default_max_artifact_chunks")]
    pub max_chunks: u32,
    /// Maximum parallel chunk pulls.
    #[serde(default = "default_max_parallel_pulls")]
    pub max_parallel_pulls: u32,
    /// Maximum canonical manifest size in bytes.
    #[serde(default = "default_max_manifest_bytes")]
    pub max_manifest_bytes: u32,
    /// Require a valid manifest signature by a trusted serving node.
    #[serde(default = "default_true")]
    pub require_manifest_signature: bool,
    /// Trusted serving node ids allowed to serve artifacts to this node.
    #[serde(default)]
    pub trusted_nodes: Vec<String>,
    /// Optional read-only HTTP content-addressed cache source.
    #[serde(default)]
    pub http_cache: Option<HttpCacheConfig>,
}

fn default_max_artifact_bytes() -> u64 {
    DEFAULT_MAX_ARTIFACT_BYTES
}

fn default_max_artifact_chunk_bytes() -> u64 {
    MAX_ARTIFACT_CHUNK_BYTES
}

fn default_max_artifact_chunks() -> u32 {
    DEFAULT_MAX_ARTIFACT_CHUNKS as u32
}

fn default_max_parallel_pulls() -> u32 {
    4
}

fn default_max_manifest_bytes() -> u32 {
    DEFAULT_MAX_MANIFEST_BYTES as u32
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cache_dir: None,
            max_blob_bytes: default_max_artifact_bytes(),
            max_chunk_bytes: default_max_artifact_chunk_bytes(),
            max_chunks: default_max_artifact_chunks(),
            max_parallel_pulls: default_max_parallel_pulls(),
            max_manifest_bytes: default_max_manifest_bytes(),
            require_manifest_signature: true,
            trusted_nodes: Vec::new(),
            http_cache: None,
        }
    }
}

impl ArtifactsConfig {
    /// Validates artifact configuration bounds and trust material.
    pub fn validate(&self) -> Result<(), NodError> {
        if let Some(path) = &self.cache_dir {
            validate_absolute_path("artifacts.cache_dir", path)?;
        }
        if self.max_blob_bytes == 0 {
            return Err(NodError::config(
                "artifacts.max_blob_bytes must be greater than zero",
            ));
        }
        if self.max_chunk_bytes == 0 || self.max_chunk_bytes > MAX_ARTIFACT_CHUNK_BYTES {
            return Err(NodError::config(format!(
                "artifacts.max_chunk_bytes must be between 1 and {MAX_ARTIFACT_CHUNK_BYTES}"
            )));
        }
        if self.max_chunks == 0 {
            return Err(NodError::config(
                "artifacts.max_chunks must be greater than zero",
            ));
        }
        if self.max_parallel_pulls == 0 || self.max_parallel_pulls > 64 {
            return Err(NodError::config(
                "artifacts.max_parallel_pulls must be between 1 and 64",
            ));
        }
        if self.max_manifest_bytes == 0 {
            return Err(NodError::config(
                "artifacts.max_manifest_bytes must be greater than zero",
            ));
        }
        validate_node_ids("artifacts.trusted_nodes", &self.trusted_nodes)?;
        if let Some(http) = &self.http_cache {
            http.validate()?;
        }
        Ok(())
    }

    /// Effective artifact bounds.
    pub fn limits(&self) -> ArtifactLimits {
        ArtifactLimits {
            max_blob_bytes: self.max_blob_bytes,
            max_chunk_bytes: self.max_chunk_bytes,
            max_chunks: self.max_chunks as usize,
            max_manifest_bytes: self.max_manifest_bytes as usize,
            max_parallel_pulls: self.max_parallel_pulls as usize,
        }
    }

    /// Effective trust policy for generic artifact transfer.
    pub fn artifact_trust_policy(&self) -> Result<ArtifactTrustPolicy, NodError> {
        let trusted_nodes = self
            .trusted_nodes
            .iter()
            .map(|value| {
                NodeId::parse_hex(value)
                    .map_err(|error| NodError::config(format!("artifacts.trusted_nodes: {error}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ArtifactTrustPolicy {
            trusted_nodes,
            require_manifest_signature: self.require_manifest_signature,
        })
    }

    /// Resolved cache directory for a state configuration.
    pub fn resolved_cache_dir(&self, state: &StateConfig) -> PathBuf {
        self.cache_dir
            .clone()
            .unwrap_or_else(|| state.root.join("shared").join("artifacts"))
    }
}

/// Optional read-only HTTP content-addressed cache source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HttpCacheConfig {
    /// Base URL of the HTTP cache (`http://` or `https://`).
    pub base_url: String,
    /// Request timeout in seconds.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl HttpCacheConfig {
    /// Validates the HTTP cache URL and timeout.
    pub fn validate(&self) -> Result<(), NodError> {
        validate_http_url("artifacts.http_cache.base_url", &self.base_url)?;
        if let Some(secs) = self.timeout_secs {
            if secs == 0 {
                return Err(NodError::config(
                    "artifacts.http_cache.timeout_secs must be greater than zero",
                ));
            }
        }
        Ok(())
    }
}

/// State directory layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StateConfig {
    /// Root state directory.
    #[serde(default = "default_state_root")]
    pub root: PathBuf,
    /// Private state directory (defaults to `<root>/private`).
    #[serde(default)]
    pub private_dir: Option<PathBuf>,
    /// Shared state directory (defaults to `<root>/shared`).
    #[serde(default)]
    pub shared_dir: Option<PathBuf>,
}

fn default_state_root() -> PathBuf {
    PathBuf::from("/var/lib/nod")
}

impl Default for StateConfig {
    fn default() -> Self {
        Self {
            root: default_state_root(),
            private_dir: None,
            shared_dir: None,
        }
    }
}

impl StateConfig {
    fn validate(&self) -> Result<(), NodError> {
        validate_absolute_path("state.root", &self.root)?;
        if let Some(path) = &self.private_dir {
            validate_absolute_path("state.private_dir", path)?;
        }
        if let Some(path) = &self.shared_dir {
            validate_absolute_path("state.shared_dir", path)?;
        }
        Ok(())
    }
}

/// Policy trust anchors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyConfig {
    /// Trusted policy signer anchors (unique 64-hex Ed25519 public keys).
    #[serde(default)]
    pub trust_anchors: Vec<String>,
}

impl PolicyConfig {
    fn validate(&self) -> Result<(), NodError> {
        validate_node_ids("policy.trust_anchors", &self.trust_anchors)?;
        Ok(())
    }
}

/// Integration reconciliation loop configuration (`[integrations]`).
///
/// This switch schedules the declared integrations in the daemon and is
/// separate from the provider adapter plugin runners under `[providers]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegrationsConfig {
    /// Reconcile integration declarations from the flake/config in the daemon.
    #[serde(default)]
    pub reconcile: bool,
    /// Maximum concurrent integration workers spawned by the daemon.
    #[serde(default = "default_integrations_max_parallel")]
    pub max_parallel: u32,
}

fn default_integrations_max_parallel() -> u32 {
    2
}

impl Default for IntegrationsConfig {
    fn default() -> Self {
        Self {
            reconcile: false,
            max_parallel: default_integrations_max_parallel(),
        }
    }
}

impl IntegrationsConfig {
    fn validate(&self) -> Result<(), NodError> {
        if !(1..=16).contains(&self.max_parallel) {
            return Err(NodError::config(
                "integrations.max_parallel must be between 1 and 16",
            ));
        }
        Ok(())
    }
}

/// Provider adapter plugin runner configuration (`[providers]`).
///
/// These entries describe node capability plugin providers (manifests,
/// binaries, descriptors); they are not declared fleet integrations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderRunnersConfig {
    /// Directory holding provider adapter manifests/configurations.
    #[serde(default)]
    pub config_dir: Option<PathBuf>,
    /// Explicitly enabled provider adapter plugin runners.
    #[serde(default)]
    pub enabled: Vec<ProviderRunnerConfig>,
}

impl ProviderRunnersConfig {
    fn validate(&self) -> Result<(), NodError> {
        if let Some(path) = &self.config_dir {
            validate_path("providers.config_dir", path)?;
        }
        let mut names = std::collections::BTreeSet::new();
        for provider in &self.enabled {
            provider.validate()?;
            if !names.insert(provider.name.as_str()) {
                return Err(NodError::config(format!(
                    "duplicate provider config `{}`",
                    provider.name
                )));
            }
        }
        Ok(())
    }
}

/// One provider adapter plugin runner configured on the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderRunnerConfig {
    /// Provider adapter name.
    pub name: String,
    /// Provider executable path.
    #[serde(default)]
    pub command: Option<PathBuf>,
    /// Provider settings file path.
    #[serde(default)]
    pub settings_file: Option<PathBuf>,
    /// Capabilities this provider adapter offers (for example `provider.run.cloudflare`).
    #[serde(default)]
    pub capabilities: Vec<NodeCapabilityId>,
    /// Plugin capability descriptors declared by this provider config.
    #[serde(default)]
    pub capability_descriptors: Vec<CapabilityDescriptor>,
}

impl ProviderRunnerConfig {
    fn validate(&self) -> Result<(), NodError> {
        validate_token("providers.enabled.name", &self.name)?;
        if let Some(path) = &self.command {
            validate_path("providers.enabled.command", path)?;
        }
        if let Some(path) = &self.settings_file {
            validate_path("providers.enabled.settings_file", path)?;
        }
        let mut seen = std::collections::BTreeSet::new();
        for capability in &self.capabilities {
            if !seen.insert(capability.clone()) {
                return Err(NodError::config(format!(
                    "duplicate capability `{capability}` for provider `{}`",
                    self.name
                )));
            }
        }
        let mut descriptor_ids = std::collections::BTreeSet::new();
        for descriptor in &self.capability_descriptors {
            descriptor.validate()?;
            if !descriptor_ids.insert(descriptor.id.clone()) {
                return Err(NodError::config(format!(
                    "duplicate capability descriptor `{}` for provider `{}`",
                    descriptor.id, self.name
                )));
            }
        }
        Ok(())
    }
}

/// Local GitOps loop configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitOpsConfig {
    /// Git remote name.
    #[serde(default = "default_gitops_remote")]
    pub remote: String,
    /// Git branch to reconcile.
    #[serde(default = "default_gitops_branch")]
    pub branch: String,
    /// Optional flake root.
    #[serde(default)]
    pub flake_path: Option<PathBuf>,
    /// Reconciliation interval in seconds.
    #[serde(default = "default_gitops_interval")]
    pub interval_secs: u64,
    /// Remote-head check interval in seconds (0 disables the gate).
    #[serde(default = "default_gitops_gate_interval")]
    pub gate_interval_secs: u64,
    /// First retry delay in seconds for an unreachable host.
    #[serde(default = "default_gitops_offline_backoff")]
    pub offline_backoff_secs: u64,
    /// Ceiling in seconds for the offline retry delay.
    #[serde(default = "default_gitops_offline_backoff_max")]
    pub offline_backoff_max_secs: u64,
    /// Seconds offline before a host is reported as gone (0 disables).
    #[serde(default = "default_gitops_gone_after")]
    pub gone_after_secs: u64,
    /// Random spread applied to intervals, in percent (0-50).
    #[serde(default = "default_gitops_jitter")]
    pub jitter_percent: u8,
    /// Explicit target names/globs selected by this worker.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Whether every discovered host is selected.
    #[serde(default)]
    pub all: bool,
    /// Tag filter selected by this worker.
    #[serde(default)]
    pub tag: Option<String>,
    /// Role filter selected by this worker.
    #[serde(default)]
    pub role: Option<String>,
    /// Rollout strategy (`all`, `canary` or `batch`).
    #[serde(default)]
    pub strategy: RolloutStrategy,
    /// Wave size for the batch strategy.
    #[serde(default = "default_gitops_batch_size")]
    pub batch_size: usize,
    /// Maximum in-flight hosts.
    #[serde(default = "default_gitops_concurrency")]
    pub concurrency: usize,
    /// Abort the rollout on the first failed host.
    #[serde(default)]
    pub fail_fast: bool,
    /// Roll an unhealthy host back to its previous generation.
    #[serde(default = "default_true")]
    pub auto_rollback: bool,
    /// Seconds to hold a canary before promoting remaining waves.
    #[serde(default)]
    pub canary_hold_secs: u64,
    /// Require the canary to be healthy before promoting remaining waves.
    #[serde(default)]
    pub require_canary_healthy: bool,
    /// Allow integrating a revision that is not a descendant of the applied one.
    #[serde(default)]
    pub allow_downgrade: bool,
    /// Require a verified signature on the integrated revision.
    #[serde(default)]
    pub require_signature: bool,
    /// Hosts that must be deployed after every other target.
    #[serde(default)]
    pub last_hosts: Vec<String>,
    /// Build placement pool and bounds.
    #[serde(default)]
    pub build: GitOpsBuildConfig,
    /// Target-side pull permit worker configuration.
    #[serde(default)]
    pub pull: GitOpsPullConfig,
    /// Coordinator-side directory of customer release authorization documents
    /// (`customer_held` targets; coordinator scope only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_authorizations_dir: Option<PathBuf>,
}

impl Default for GitOpsConfig {
    fn default() -> Self {
        Self {
            remote: default_gitops_remote(),
            branch: default_gitops_branch(),
            flake_path: None,
            interval_secs: default_gitops_interval(),
            gate_interval_secs: default_gitops_gate_interval(),
            offline_backoff_secs: default_gitops_offline_backoff(),
            offline_backoff_max_secs: default_gitops_offline_backoff_max(),
            gone_after_secs: default_gitops_gone_after(),
            jitter_percent: default_gitops_jitter(),
            targets: Vec::new(),
            all: false,
            tag: None,
            role: None,
            strategy: RolloutStrategy::Batch,
            batch_size: default_gitops_batch_size(),
            concurrency: default_gitops_concurrency(),
            fail_fast: false,
            auto_rollback: true,
            canary_hold_secs: 0,
            require_canary_healthy: false,
            allow_downgrade: false,
            require_signature: false,
            last_hosts: Vec::new(),
            build: GitOpsBuildConfig::default(),
            pull: GitOpsPullConfig::default(),
            release_authorizations_dir: None,
        }
    }
}

fn default_gitops_remote() -> String {
    "origin".to_string()
}

fn default_gitops_branch() -> String {
    "main".to_string()
}

fn default_gitops_interval() -> u64 {
    60
}

fn default_gitops_gate_interval() -> u64 {
    15
}

fn default_gitops_offline_backoff() -> u64 {
    60
}

fn default_gitops_offline_backoff_max() -> u64 {
    1800
}

fn default_gitops_gone_after() -> u64 {
    86400
}

fn default_gitops_jitter() -> u8 {
    10
}

fn default_gitops_batch_size() -> usize {
    1
}

fn default_gitops_concurrency() -> usize {
    4
}

impl GitOpsConfig {
    /// Whether this configuration declares a coordinator worker scope.
    pub fn has_scope(&self) -> bool {
        self.all || !self.targets.is_empty() || self.tag.is_some() || self.role.is_some()
    }

    /// The canonical normalized scope, or `None` when no scope is declared.
    ///
    /// `targets = ["all"]` normalizes to `all = true` with an empty target
    /// list, and target lists are sorted for deterministic ownership/plan
    /// comparisons.
    pub fn scope_summary(&self) -> Option<crate::control::ScopeSummary> {
        if !self.has_scope() {
            return None;
        }
        let normalized_all = self.all
            || (self.targets.len() == 1 && self.targets.first().map(String::as_str) == Some("all"));
        let mut targets = if normalized_all {
            Vec::new()
        } else {
            self.targets.clone()
        };
        targets.sort();
        Some(crate::control::ScopeSummary {
            targets,
            all: normalized_all,
            tag: self.tag.clone(),
            role: self.role.clone(),
        })
    }

    fn validate(&self) -> Result<(), NodError> {
        validate_token("gitops.remote", &self.remote)?;
        validate_token("gitops.branch", &self.branch)?;
        if let Some(path) = &self.flake_path {
            validate_path("gitops.flake_path", path)?;
        }
        if self.interval_secs < 15 {
            return Err(NodError::config(
                "gitops.interval_secs must be at least 15 seconds",
            ));
        }
        if self.gate_interval_secs > 0 && self.gate_interval_secs < 5 {
            return Err(NodError::config(
                "gitops.gate_interval_secs must be 0 or at least 5 seconds",
            ));
        }
        if self.jitter_percent > 50 {
            return Err(NodError::config("gitops.jitter_percent must be at most 50"));
        }
        if self.offline_backoff_secs == 0 {
            return Err(NodError::config(
                "gitops.offline_backoff_secs must be at least 1 second",
            ));
        }
        if self.offline_backoff_max_secs < self.offline_backoff_secs {
            return Err(NodError::config(
                "gitops.offline_backoff_max_secs must not be smaller than offline_backoff_secs",
            ));
        }
        if self.concurrency == 0 {
            return Err(NodError::config("gitops.concurrency must be at least 1"));
        }
        if self.batch_size == 0 {
            return Err(NodError::config("gitops.batch_size must be at least 1"));
        }
        validate_non_empty_list("gitops.last_hosts", &self.last_hosts)?;
        validate_non_empty_list("gitops.targets", &self.targets)?;
        if self.all && !self.targets.is_empty() {
            return Err(NodError::config(
                "gitops.all and gitops.targets are mutually exclusive",
            ));
        }
        if self.targets.iter().any(|target| target == "all") && self.targets.len() > 1 {
            return Err(NodError::config(
                "gitops.targets must not mix `all` with explicit targets",
            ));
        }
        let mut seen_targets = std::collections::BTreeSet::new();
        for target in &self.targets {
            if !seen_targets.insert(target.as_str()) {
                return Err(NodError::config(format!(
                    "gitops.targets contains duplicate value `{target}`"
                )));
            }
        }
        if let Some(tag) = &self.tag {
            validate_token("gitops.tag", tag)?;
        }
        if let Some(role) = &self.role {
            validate_token("gitops.role", role)?;
        }
        if !self.has_scope() && !self.pull.enabled {
            return Err(NodError::config(
                "gitops must declare a coordinator scope (targets/all/tag/role) or enable gitops.pull",
            ));
        }
        if let Some(path) = &self.release_authorizations_dir {
            validate_absolute_path("gitops.release_authorizations_dir", path)?;
        }
        self.build.validate()?;
        self.pull.validate()?;
        Ok(())
    }
}

/// Build pool placement settings under `[gitops.build]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitOpsBuildConfig {
    /// Ordered builder selectors (`host`, `tag:<tag>`, `role:<role>`,
    /// `local`, `target`).
    #[serde(default)]
    pub pool: Vec<String>,
    /// Allow a target to build its own closure when no other candidate applies.
    #[serde(default = "default_true")]
    pub allow_self_build: bool,
    /// Allow the executor to build locally as a final fallback.
    #[serde(default = "default_true")]
    pub allow_local_fallback: bool,
    /// Maximum concurrent builder groups (also bounds distributed campaign
    /// parallelism).
    #[serde(default = "default_gitops_build_parallel")]
    pub max_parallel: usize,
    /// Distributed build mode: `off` keeps the existing single-builder
    /// closure path unchanged; `auto` tries a distributed graph build and
    /// falls back deterministically before building; `required` fails typed.
    #[serde(default)]
    pub distributed: crate::build::plan::DistributedBuildMode,
    /// Required output verification policy for distributed builds.
    #[serde(default)]
    pub verification: crate::build::descriptor::VerificationMode,
}

fn default_gitops_build_parallel() -> usize {
    4
}

impl Default for GitOpsBuildConfig {
    fn default() -> Self {
        Self {
            pool: Vec::new(),
            allow_self_build: true,
            allow_local_fallback: true,
            max_parallel: default_gitops_build_parallel(),
            distributed: crate::build::plan::DistributedBuildMode::Off,
            verification: crate::build::descriptor::VerificationMode::TrustedBuilder,
        }
    }
}

impl GitOpsBuildConfig {
    fn validate(&self) -> Result<(), NodError> {
        let mut seen = std::collections::BTreeSet::new();
        for selector in &self.pool {
            validate_token("gitops.build.pool", selector)?;
            let parsed = if selector == "local" || selector == "target" {
                selector.clone()
            } else if let Some(tag) = selector.strip_prefix("tag:") {
                validate_token("gitops.build.pool tag selector", tag)?;
                selector.clone()
            } else if let Some(role) = selector.strip_prefix("role:") {
                validate_token("gitops.build.pool role selector", role)?;
                selector.clone()
            } else if selector.starts_with("tag:") || selector.starts_with("role:") {
                return Err(NodError::config(format!(
                    "gitops.build.pool selector `{selector}` is missing its value"
                )));
            } else if selector.contains(['*', '?']) {
                return Err(NodError::config(format!(
                    "gitops.build.pool selector `{selector}` must be an exact host, tag:<tag>, role:<role>, local or target"
                )));
            } else {
                selector.clone()
            };
            if !seen.insert(parsed) {
                return Err(NodError::config(format!(
                    "gitops.build.pool contains duplicate selector `{selector}`"
                )));
            }
        }
        if self.max_parallel == 0 {
            return Err(NodError::config(
                "gitops.build.max_parallel must be at least 1",
            ));
        }
        if self.distributed == crate::build::plan::DistributedBuildMode::Off
            && self.verification != crate::build::descriptor::VerificationMode::TrustedBuilder
        {
            return Err(NodError::config(
                "gitops.build.verification requires gitops.build.distributed = auto or required",
            ));
        }
        Ok(())
    }
}

/// Actions a pull executor may perform from a signed permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsPullAction {
    /// Activate the new generation.
    Switch,
    /// Run `switch-to-configuration test`.
    Test,
    /// Set the default boot generation.
    Boot,
    /// Roll back to the previous generation.
    Rollback,
}

impl GitOpsPullAction {
    /// Canonical string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            GitOpsPullAction::Switch => "switch",
            GitOpsPullAction::Test => "test",
            GitOpsPullAction::Boot => "boot",
            GitOpsPullAction::Rollback => "rollback",
        }
    }
}

/// Target-side pull permit executor configuration under `[gitops.pull]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitOpsPullConfig {
    /// Whether the target runs the signed permit executor.
    #[serde(default)]
    pub enabled: bool,
    /// Actions accepted from signed permits.
    #[serde(default = "default_gitops_pull_actions")]
    pub actions: Vec<GitOpsPullAction>,
    /// Roll back to the captured running closure after a `Degraded`
    /// post-activation verdict (ADR-098). `None` resolves through
    /// [`NodeConfig::local_rollback_effective`]: true in customer-held mode,
    /// otherwise false unless the NixOS module materialized the device-profile
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_rollback: Option<bool>,
}

fn default_gitops_pull_actions() -> Vec<GitOpsPullAction> {
    vec![GitOpsPullAction::Switch]
}

impl Default for GitOpsPullConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            actions: default_gitops_pull_actions(),
            local_rollback: None,
        }
    }
}

impl GitOpsPullConfig {
    fn validate(&self) -> Result<(), NodError> {
        if self.actions.is_empty() {
            return Err(NodError::config(
                "gitops.pull.actions must contain at least one action",
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for action in &self.actions {
            if !seen.insert(action.as_str()) {
                return Err(NodError::config(format!(
                    "gitops.pull.actions contains duplicate action `{}`",
                    action.as_str()
                )));
            }
        }
        Ok(())
    }
}

impl GitOpsConfig {
    /// Whether a coordinator scope is declared.
    pub fn has_coordinator_scope(&self) -> bool {
        self.has_scope()
    }
}

/// Coordinator enrollment registry configuration (`[coordinator.enrollment]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorEnrollmentConfig {
    /// Enable the coordinator enrollment registry and protocol handler.
    #[serde(default)]
    pub enabled: bool,
    /// Pending device retention in seconds (3600..=2592000, default 86400).
    #[serde(default = "default_coordinator_enrollment_pending_ttl_secs")]
    pub pending_ttl_secs: u64,
    /// Maximum pending devices (1..=10000, default 1024).
    #[serde(default = "default_coordinator_enrollment_max_pending_devices")]
    pub max_pending_devices: u32,
    /// Maximum retained token records (1..=65536, default 4096).
    #[serde(default = "default_coordinator_enrollment_max_tokens")]
    pub max_tokens: u32,
    /// Per-node-id enrollment request limit per minute (1..=600, default 10).
    #[serde(default = "default_coordinator_enrollment_rate_limit_per_minute")]
    pub rate_limit_per_minute: u32,
}

fn default_coordinator_enrollment_pending_ttl_secs() -> u64 {
    crate::enrollment::registry::DEFAULT_PENDING_TTL_SECS
}

fn default_coordinator_enrollment_max_pending_devices() -> u32 {
    crate::enrollment::registry::DEFAULT_MAX_PENDING_DEVICES
}

fn default_coordinator_enrollment_max_tokens() -> u32 {
    crate::enrollment::registry::DEFAULT_MAX_TOKENS
}

fn default_coordinator_enrollment_rate_limit_per_minute() -> u32 {
    crate::enrollment::registry::DEFAULT_RATE_LIMIT_PER_MINUTE
}

impl Default for CoordinatorEnrollmentConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pending_ttl_secs: default_coordinator_enrollment_pending_ttl_secs(),
            max_pending_devices: default_coordinator_enrollment_max_pending_devices(),
            max_tokens: default_coordinator_enrollment_max_tokens(),
            rate_limit_per_minute: default_coordinator_enrollment_rate_limit_per_minute(),
        }
    }
}

impl CoordinatorEnrollmentConfig {
    /// Validates value bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        if !(3_600..=2_592_000).contains(&self.pending_ttl_secs) {
            return Err(NodError::config(
                "coordinator.enrollment.pending_ttl_secs must be 3600..=2592000",
            ));
        }
        if !(1..=10_000).contains(&self.max_pending_devices) {
            return Err(NodError::config(
                "coordinator.enrollment.max_pending_devices must be 1..=10000",
            ));
        }
        if !(1..=65_536).contains(&self.max_tokens) {
            return Err(NodError::config(
                "coordinator.enrollment.max_tokens must be 1..=65536",
            ));
        }
        if !(1..=600).contains(&self.rate_limit_per_minute) {
            return Err(NodError::config(
                "coordinator.enrollment.rate_limit_per_minute must be 1..=600",
            ));
        }
        Ok(())
    }
}

/// Coordinator peer configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorConfig {
    /// Whether the coordinator role is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Coordinator node id.
    #[serde(default)]
    pub node_id: Option<String>,
    /// Coordinator addresses/tickets.
    #[serde(default)]
    pub addresses: Vec<String>,
    /// Pinned coordinator trust anchor.
    #[serde(default)]
    pub trust_anchor: Option<String>,
    /// Coordinator enrollment registry settings.
    #[serde(default)]
    pub enrollment: CoordinatorEnrollmentConfig,
}

impl CoordinatorConfig {
    /// Parsed coordinator node id.
    pub fn parsed_node_id(&self) -> Result<Option<NodeId>, NodError> {
        self.node_id
            .as_deref()
            .map(|value| {
                NodeId::parse_hex(value)
                    .map_err(|error| NodError::config(format!("coordinator.node_id: {error}")))
            })
            .transpose()
    }

    fn validate(&self) -> Result<(), NodError> {
        if self.enabled {
            let node_id = self.node_id.as_deref().ok_or_else(|| {
                NodError::config("coordinator.enabled requires coordinator.node_id")
            })?;
            validate_node_id("coordinator.node_id", node_id)?;
        } else if let Some(node_id) = &self.node_id {
            validate_node_id("coordinator.node_id", node_id)?;
        }
        validate_non_empty_list("coordinator.addresses", &self.addresses)?;
        if let Some(anchor) = &self.trust_anchor {
            validate_node_id("coordinator.trust_anchor", anchor)?;
        }
        self.enrollment.validate()?;
        if self.enrollment.enabled && !self.enabled {
            return Err(NodError::config(
                "coordinator.enrollment.enabled requires coordinator.enabled = true",
            ));
        }
        Ok(())
    }
}

/// Desired-state authority kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityKind {
    /// Platform tenant is the authority.
    Platform,
    /// A designated coordinator node is the authority.
    Coordinator,
    /// Local GitOps is the authority.
    LocalGitops,
    /// Customer-held deployment authorization (ADR-091): the coordinator only
    /// schedules and delivers; the customer signs what may run.
    CustomerHeld,
}

/// Desired-state authority configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuthorityConfig {
    /// Authority kind.
    pub kind: AuthorityKind,
    /// Coordinator node id when `kind = coordinator` or `customer_held`.
    #[serde(default)]
    pub coordinator_node_id: Option<String>,
    /// Tenant binding for platform authority.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Customer authorization public keys (`customer_held` only, 2..=16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorization_keys: Vec<String>,
    /// Local validity cap in days (`customer_held` only; `None` means 30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_validity_days: Option<u32>,
}

impl AuthorityConfig {
    fn validate(&self) -> Result<(), NodError> {
        if matches!(
            self.kind,
            AuthorityKind::Coordinator | AuthorityKind::CustomerHeld
        ) {
            let node_id = self.coordinator_node_id.as_deref().ok_or_else(|| {
                NodError::config(format!(
                    "authority.kind = {} requires authority.coordinator_node_id",
                    match self.kind {
                        AuthorityKind::CustomerHeld => "customer_held",
                        _ => "coordinator",
                    }
                ))
            })?;
            validate_node_id("authority.coordinator_node_id", node_id)?;
        } else if let Some(node_id) = &self.coordinator_node_id {
            validate_node_id("authority.coordinator_node_id", node_id)?;
        }
        if let Some(tenant) = &self.tenant {
            validate_token("authority.tenant", tenant)?;
        }
        if self.kind != AuthorityKind::CustomerHeld {
            if !self.authorization_keys.is_empty() {
                return Err(NodError::config(
                    "authority.authorization_keys is only valid with authority.kind = customer_held",
                ));
            }
            if self.max_validity_days.is_some() {
                return Err(NodError::config(
                    "authority.max_validity_days is only valid with authority.kind = customer_held",
                ));
            }
            return Ok(());
        }
        if !(2..=16).contains(&self.authorization_keys.len()) {
            return Err(NodError::config(
                "authority.authorization_keys requires 2..=16 distinct Ed25519 keys in customer-held mode",
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for key in &self.authorization_keys {
            validate_node_id("authority.authorization_keys", key)?;
            if !seen.insert(key.as_str()) {
                return Err(NodError::config(
                    "authority.authorization_keys contains a duplicate key",
                ));
            }
        }
        if let Some(days) = self.max_validity_days {
            if !(1..=365).contains(&days) {
                return Err(NodError::config(
                    "authority.max_validity_days must be 1..=365",
                ));
            }
        }
        Ok(())
    }

    /// Parsed customer authorization keys.
    pub fn authorization_key_ids(&self) -> Result<Vec<NodeId>, NodError> {
        self.authorization_keys
            .iter()
            .map(|value| {
                NodeId::parse_hex(value).map_err(|error| {
                    NodError::config(format!("authority.authorization_keys: {error}"))
                })
            })
            .collect()
    }

    /// Effective local validity cap in days (default 30).
    pub fn max_validity_days_effective(&self) -> u32 {
        self.max_validity_days.unwrap_or(30)
    }
}

/// Desired-state lease configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseConfig {
    /// Lease lifetime in seconds.
    #[serde(default = "default_lease_ttl")]
    pub ttl_secs: u64,
    /// Renew interval in seconds.
    #[serde(default = "default_lease_renew")]
    pub renew_interval_secs: u64,
}

fn default_lease_ttl() -> u64 {
    60
}

fn default_lease_renew() -> u64 {
    20
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            ttl_secs: default_lease_ttl(),
            renew_interval_secs: default_lease_renew(),
        }
    }
}

impl LeaseConfig {
    fn validate(&self) -> Result<(), NodError> {
        if self.ttl_secs == 0 {
            return Err(NodError::config("lease.ttl_secs must be greater than zero"));
        }
        if self.renew_interval_secs == 0 {
            return Err(NodError::config(
                "lease.renew_interval_secs must be greater than zero",
            ));
        }
        if self.renew_interval_secs >= self.ttl_secs {
            return Err(NodError::config(
                "lease.renew_interval_secs must be less than lease.ttl_secs",
            ));
        }
        Ok(())
    }
}

/// Audit forwarding configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditConfig {
    /// Signed audit forwarding to a configured platform/coordinator peer.
    #[serde(default)]
    pub forward: AuditForwardConfig,
}

impl AuditConfig {
    fn validate(&self, peers: &BTreeMap<String, NodePeerConfig>) -> Result<(), NodError> {
        self.forward.validate(peers)
    }
}

/// Bounded background audit forwarding settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditForwardConfig {
    /// Configured `[peers.<name>]` target; unset disables forwarding.
    #[serde(default)]
    pub peer: Option<String>,
    /// Poll/flush interval in seconds.
    #[serde(default = "default_audit_forward_interval")]
    pub interval_secs: u64,
    /// Maximum records per forwarding batch.
    #[serde(default = "default_audit_forward_max_records")]
    pub max_records: usize,
    /// Initial retry backoff in seconds.
    #[serde(default = "default_audit_forward_retry_backoff")]
    pub retry_backoff_secs: u64,
    /// Maximum retry backoff in seconds.
    #[serde(default = "default_audit_forward_max_backoff")]
    pub max_backoff_secs: u64,
}

fn default_audit_forward_interval() -> u64 {
    5
}

fn default_audit_forward_max_records() -> usize {
    64
}

fn default_audit_forward_retry_backoff() -> u64 {
    5
}

fn default_audit_forward_max_backoff() -> u64 {
    300
}

impl Default for AuditForwardConfig {
    fn default() -> Self {
        Self {
            peer: None,
            interval_secs: default_audit_forward_interval(),
            max_records: default_audit_forward_max_records(),
            retry_backoff_secs: default_audit_forward_retry_backoff(),
            max_backoff_secs: default_audit_forward_max_backoff(),
        }
    }
}

impl AuditForwardConfig {
    fn validate(&self, peers: &BTreeMap<String, NodePeerConfig>) -> Result<(), NodError> {
        if self.interval_secs == 0 {
            return Err(NodError::config(
                "audit.forward.interval_secs must be greater than zero",
            ));
        }
        if self.max_records == 0 || self.max_records > 1024 {
            return Err(NodError::config(
                "audit.forward.max_records must be 1..=1024",
            ));
        }
        if self.retry_backoff_secs == 0 {
            return Err(NodError::config(
                "audit.forward.retry_backoff_secs must be greater than zero",
            ));
        }
        if self.max_backoff_secs < self.retry_backoff_secs {
            return Err(NodError::config(
                "audit.forward.max_backoff_secs must be at least retry_backoff_secs",
            ));
        }
        if let Some(peer) = &self.peer {
            if peer.trim().is_empty() || peer.trim() != peer {
                return Err(NodError::config(
                    "audit.forward.peer must be a non-empty configured peer name",
                ));
            }
            let Some(configured) = peers.get(peer) else {
                return Err(NodError::config(format!(
                    "audit.forward.peer `{peer}` is not configured under [peers]"
                )));
            };
            if configured.endpoint.as_deref().is_none_or(str::is_empty) {
                return Err(NodError::config(format!(
                    "audit.forward.peer `{peer}` must configure an Iroh endpoint ticket"
                )));
            }
        }
        Ok(())
    }
}

/// Optional command execution configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecConfig {
    /// `exec.command` settings.
    #[serde(default)]
    pub command: ExecCommandConfig,
}

impl ExecConfig {
    fn validate(&self) -> Result<(), NodError> {
        self.command.validate()
    }
}

/// `exec.command` settings (disabled by default).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecCommandConfig {
    /// Whether the optional argv-only command capability may exist.
    #[serde(default)]
    pub enabled: bool,
    /// Per-command timeout in seconds.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl ExecCommandConfig {
    fn validate(&self) -> Result<(), NodError> {
        if let Some(secs) = self.timeout_secs {
            if secs == 0 {
                return Err(NodError::config(
                    "exec.command.timeout_secs must be greater than zero",
                ));
            }
        }
        Ok(())
    }
}

fn validate_token(field: &str, value: &str) -> Result<(), NodError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(NodError::config(format!("{field} must not be empty")));
    }
    if trimmed != value || value.chars().any(char::is_whitespace) {
        return Err(NodError::config(format!(
            "{field} must not contain whitespace"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(NodError::config(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(())
}

fn validate_path(field: &str, path: &std::path::Path) -> Result<(), NodError> {
    if path.as_os_str().is_empty() {
        return Err(NodError::config(format!("{field} must not be empty")));
    }
    if path.to_string_lossy().contains('\0') {
        return Err(NodError::config(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn validate_absolute_path(field: &str, path: &std::path::Path) -> Result<(), NodError> {
    validate_path(field, path)?;
    if !path.is_absolute() {
        return Err(NodError::config(format!(
            "{field} must be an absolute path"
        )));
    }
    Ok(())
}

fn validate_non_empty_list(field: &str, values: &[String]) -> Result<(), NodError> {
    for value in values {
        validate_token(field, value)?;
    }
    Ok(())
}

fn validate_unique_non_empty(field: &str, values: &[String]) -> Result<(), NodError> {
    validate_non_empty_list(field, values)?;
    let mut seen = std::collections::BTreeSet::new();
    for value in values {
        if !seen.insert(value.as_str()) {
            return Err(NodError::config(format!(
                "{field} contains duplicate value `{value}`"
            )));
        }
    }
    Ok(())
}

fn validate_node_id(field: &str, value: &str) -> Result<(), NodError> {
    NodeId::parse_hex(value)
        .map(|_| ())
        .map_err(|error| NodError::config(format!("{field}: {error}")))
}

fn validate_node_ids(field: &str, values: &[String]) -> Result<(), NodError> {
    TrustAnchors::parse(values)
        .map(|_| ())
        .map_err(|error| NodError::config(format!("{field}: {error}")))
}

fn validate_url_list(field: &str, urls: &[String], require_https: bool) -> Result<(), NodError> {
    validate_unique_non_empty(field, urls)?;
    for url in urls {
        if require_https {
            validate_https_url(field, url)?;
        } else {
            validate_http_url(field, url)?;
        }
    }
    Ok(())
}

fn validate_http_url(field: &str, url: &str) -> Result<(), NodError> {
    validate_url_scheme(field, url, &["http://", "https://"])
}

fn validate_https_url(field: &str, url: &str) -> Result<(), NodError> {
    validate_url_scheme(field, url, &["https://"])
}

fn validate_url_scheme(field: &str, url: &str, schemes: &[&str]) -> Result<(), NodError> {
    let rest = schemes
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .ok_or_else(|| {
            NodError::config(format!(
                "{field} `{url}` must use one of: {}",
                schemes.join(", ")
            ))
        })?;
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() || host.starts_with(':') || url.chars().any(char::is_whitespace) {
        return Err(NodError::config(format!(
            "{field} `{url}` is not a valid URL"
        )));
    }
    Ok(())
}

fn validate_alpn(value: &str) -> Result<(), NodError> {
    if value.is_empty() {
        return Err(NodError::config("transport.iroh.alpn must not be empty"));
    }
    if value.len() > 128 {
        return Err(NodError::config(
            "transport.iroh.alpn must be at most 128 bytes",
        ));
    }
    if value
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || !c.is_ascii_graphic())
    {
        return Err(NodError::config(
            "transport.iroh.alpn must be ASCII without whitespace",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> CapabilityEnvironment {
        let mut transports = std::collections::BTreeSet::new();
        transports.insert("iroh".to_string());
        transports.insert("tls".to_string());
        CapabilityEnvironment {
            nix: true,
            systemd: true,
            root: true,
            network: true,
            arch: "x86_64".to_string(),
            provider_binaries: std::collections::BTreeSet::new(),
            provider_versions: BTreeMap::new(),
            transports,
            features: std::collections::BTreeSet::new(),
            policy_allowed: None,
        }
    }

    #[test]
    fn default_config_is_strict_and_has_no_enabled_capabilities() {
        let config = NodeConfig::default();
        config.validate().unwrap();
        assert!(config.capabilities.enabled.is_empty());
        assert!(!config.exec.command.enabled);
        assert!(!config.transport.iroh.enabled);
        assert_eq!(config.state.root, PathBuf::from("/var/lib/nod"));
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &env(),
        );
        assert!(descriptor.capabilities.is_empty());
        assert_eq!(descriptor.agent_version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn full_config_parses_and_validates() {
        let raw = r#"
labels = { region = "eu" }
tags = ["prod"]
roles = ["executor"]

[identity]
key_path = "/var/lib/nod/private/node.key"
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"

[enrollment]
token_file = "/run/secrets/enroll-token"
coordinator_node_id = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
coordinator_addresses = ["https://coord.example.org"]
trust_anchor = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"

[trust]
tenant = "acme"
trust_domain = "acme.example"
trust_anchors = ["ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1", "ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c"]
revocation_file = "/etc/nod/revocations.json"

[capabilities]
enabled = ["exec.eval", "exec.status", "transport.iroh", "desired.gitops"]

[transport.iroh]
enabled = true
relay_mode = "configured"
relay_urls = ["https://relay.example.org"]
relay_tls_roots = ["/etc/nod/relay-ca.pem"]
discovery = { enabled = true, urls = ["https://discovery.example.org"] }
bind_addr = "0.0.0.0"
ipv4 = true
ipv6 = false
port = 0
max_connections = 64
max_streams = 128
idle_timeout_secs = 60
keepalive_interval_secs = 15
alpn = "nod-node/1"

[transport.tls_fallback]
enabled = true
endpoint = "https://gateway.example.org/nod"
server_name = "gateway.example.org"
trust_anchor = "gateway-ca"
timeout_secs = 10

[state]
root = "/var/lib/nod"
private_dir = "/var/lib/nod/private"
shared_dir = "/var/lib/nod/shared"

[policy]
trust_anchors = ["6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1"]

[integrations]
reconcile = true

[providers]
config_dir = "/etc/nod/providers"

[[providers.enabled]]
name = "cloudflare"
command = "/run/current-system/sw/bin/nod-provider-cloudflare"
settings_file = "/etc/nod/cloudflare.json"
capabilities = ["provider.run.cloudflare"]

[gitops]
remote = "origin"
branch = "main"
interval_secs = 60
flake_path = "/srv/nod"
targets = ["web-01"]

[coordinator]
enabled = true
node_id = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
addresses = ["https://coord.example.org"]
trust_anchor = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"

[authority]
kind = "coordinator"
coordinator_node_id = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
tenant = "acme"

[lease]
ttl_secs = 60
renew_interval_secs = 20

[exec.command]
enabled = false
timeout_secs = 30
"#;
        let config = NodeConfig::parse(raw).unwrap();
        assert_eq!(config.capabilities.enabled.len(), 4);
        assert_eq!(config.transport.iroh.relay_mode, IrohRelayMode::Configured);
        assert_eq!(config.labels.get("region").map(String::as_str), Some("eu"));
        assert_eq!(config.providers.enabled.len(), 1);
        assert!(config.integrations.reconcile);
        assert!(config.transport.tls_fallback.as_ref().unwrap().enabled);
        assert_eq!(config.lease.as_ref().unwrap().ttl_secs, 60);
        assert_eq!(config.trust_anchors().unwrap().len(), 2);
        assert_eq!(
            config.pinned_node_id().unwrap().unwrap().to_hex(),
            "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
        );
        assert_eq!(
            config.coordinator_node_id().unwrap().unwrap().to_hex(),
            "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
        );
    }

    #[test]
    fn unknown_fields_are_rejected_at_every_level() {
        for raw in [
            "bogus = true",
            "[identity]\nbogus = 1",
            "[transport.iroh]\nbogus = 1",
            "[transport.tls_fallback]\nbogus = 1",
            "[exec.command]\nbogus = 1",
            "[artifacts]\nbogus = 1",
            "[artifacts.http_cache]\nbogus = 1",
            "[cache]\nbogus = 1",
            "[cache.http]\nbogus = 1",
            "[cache.trust]\nbogus = 1",
            "[store]\nbogus = 1",
            "[store.serve]\nbogus = 1",
            "[store.trust]\nbogus = 1",
            "[store.limits]\nbogus = 1",
            "[store.transfer]\nbogus = 1",
            "[store.staging]\nbogus = 1",
            "[store.cleanup]\nbogus = 1",
            "[capabilities]\nenabled = [\"exec.eval\"]\nbogus = 1",
        ] {
            assert!(NodeConfig::parse(raw).is_err(), "accepted: {raw}");
        }
    }

    #[test]
    fn explicit_peers_parse_and_validate_node_ids_and_capabilities() {
        let config = NodeConfig::parse(
            r#"
[peers.control]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
endpoint = "nod-iroh:v1:ticket"
expected_capabilities = ["exec.build", "exec.activate"]
"#,
        )
        .unwrap();
        let peer = config.peers.get("control").unwrap();
        assert_eq!(
            peer.node_id,
            "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
        );
        assert_eq!(peer.expected_capabilities.len(), 2);
        assert_eq!(config.peer_trust_anchors().unwrap().len(), 1);
        let pinned = NodeConfig::parse(
            r#"
[enrollment]
coordinator_node_id = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
trust_anchor = "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
"#,
        )
        .unwrap();
        assert_eq!(pinned.peer_trust_anchors().unwrap().len(), 1);
        assert!(NodeConfig::parse("[peers.control]\nnode_id = \"not-a-node-id\"\n").is_err());
        assert!(NodeConfig::parse(
            "[peers.control]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\nexpected_capabilities = [\"exec.build\", \"exec.build\"]\n"
        )
        .is_err());
    }

    #[test]
    fn invalid_capability_ids_and_duplicates_are_rejected() {
        assert!(NodeConfig::parse("[capabilities]\nenabled = [\"exec\"]").is_err());
        assert!(
            NodeConfig::parse("[capabilities]\nenabled = [\"exec.eval\", \"exec.eval\"]").is_err()
        );
    }

    #[test]
    fn exec_command_is_disabled_by_default_and_requires_runtime_feature() {
        let config = NodeConfig::parse("").unwrap();
        assert!(!config.exec.command.enabled);
        let config = NodeConfig::parse(
            "[capabilities]\nenabled = [\"exec.command\"]\n[exec.command]\nenabled = true\n",
        )
        .unwrap();
        let without_feature = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &env(),
        );
        assert!(!without_feature.has_capability(&NodeCapabilityId::parse("exec.command").unwrap()));
        let mut enabled = env();
        enabled.features.insert("exec.command".to_string());
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &enabled,
        );
        assert!(descriptor.has_capability(&NodeCapabilityId::parse("exec.command").unwrap()));
    }

    #[test]
    fn transport_capabilities_follow_runtime_transport_preconditions() {
        let config = NodeConfig::parse(
            "[capabilities]\nenabled = [\"transport.iroh\"]\n[transport.iroh]\nenabled = true\n",
        )
        .unwrap();
        let mut environment = env();
        environment.transports.remove("iroh");
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &environment,
        );
        assert!(!descriptor.has_capability(&NodeCapabilityId::parse("transport.iroh").unwrap()));
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &env(),
        );
        assert!(descriptor.has_capability(&NodeCapabilityId::parse("transport.iroh").unwrap()));
    }

    #[test]
    fn enrollment_options_defaults_bounds_and_remote_requirements() {
        let default = NodeConfig::default();
        assert!(!default.enrollment.remote);
        assert!(default.enrollment.display_label.is_none());
        assert_eq!(default.enrollment.retry_interval_secs, 5);
        assert_eq!(default.enrollment.max_backoff_secs, 300);
        assert!(default.coordinator.is_none());

        let coord = CoordinatorConfig::default();
        assert!(!coord.enrollment.enabled);
        assert_eq!(coord.enrollment.pending_ttl_secs, 86_400);
        assert_eq!(coord.enrollment.max_pending_devices, 1024);
        assert_eq!(coord.enrollment.max_tokens, 4096);
        assert_eq!(coord.enrollment.rate_limit_per_minute, 10);

        let base = r#"
[identity]
key_path = "/var/lib/nod/private/node.key"
[trust]
tenant = "acme"
trust_domain = "default"
[transport.iroh]
enabled = true
bind_addr = "127.0.0.1"
"#;
        // Valid remote config with matching pins.
        let valid = NodeConfig::parse(&format!(
            "{base}\n[enrollment]\nremote = true\ntoken_file = \"/run/secret/token\"\ncoordinator_node_id = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\ntrust_anchor = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\ncoordinator_addresses = [\"nod-iroh:v1:ticket\"]\ndisplay_label = \"Device One\"\nretry_interval_secs = 2\nmax_backoff_secs = 10\n"
        ))
        .unwrap();
        assert!(valid.enrollment.remote);
        assert_eq!(
            valid
                .enrollment
                .pinned_coordinator_id()
                .unwrap()
                .unwrap()
                .to_hex(),
            "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394"
        );

        for invalid in [
            // differing pins
            format!("{base}\n[enrollment]\ncoordinator_node_id = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\ntrust_anchor = \"ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c\"\n"),
            // bounds
            format!("{base}\n[enrollment]\nretry_interval_secs = 0\n"),
            format!("{base}\n[enrollment]\nretry_interval_secs = 301\n"),
            format!("{base}\n[enrollment]\nretry_interval_secs = 10\nmax_backoff_secs = 5\n"),
            format!("{base}\n[enrollment]\nmax_backoff_secs = 3601\n"),
            // bad label
            format!("{base}\n[enrollment]\ndisplay_label = \"bad\\nlabel\"\n"),
            format!("{base}\n[enrollment]\ndisplay_label = \"{}\"\n", "x".repeat(65)),
            // remote missing token_file
            format!("{base}\n[enrollment]\nremote = true\ncoordinator_node_id = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\ncoordinator_addresses = [\"ticket\"]\n"),
            // remote missing pin
            format!("{base}\n[enrollment]\nremote = true\ntoken_file = \"/t\"\ncoordinator_addresses = [\"ticket\"]\n"),
            // remote missing address
            format!("{base}\n[enrollment]\nremote = true\ntoken_file = \"/t\"\ncoordinator_node_id = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\n"),
            // remote missing identity
            "[trust]\ntenant = \"acme\"\ntrust_domain = \"default\"\n[transport.iroh]\nenabled = true\n[enrollment]\nremote = true\ntoken_file = \"/t\"\ncoordinator_node_id = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\ncoordinator_addresses = [\"ticket\"]\n".to_string(),
            // remote missing transport
            "[identity]\nkey_path = \"/var/lib/nod/private/node.key\"\n[trust]\ntenant = \"acme\"\ntrust_domain = \"default\"\n[enrollment]\nremote = true\ntoken_file = \"/t\"\ncoordinator_node_id = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\ncoordinator_addresses = [\"ticket\"]\n".to_string(),
            // remote missing tenant/trust domain
            "[identity]\nkey_path = \"/var/lib/nod/private/node.key\"\n[transport.iroh]\nenabled = true\n[enrollment]\nremote = true\ntoken_file = \"/t\"\ncoordinator_node_id = \"8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394\"\ncoordinator_addresses = [\"ticket\"]\n".to_string(),
        ] {
            assert!(NodeConfig::parse(&invalid).is_err(), "accepted: {invalid}");
        }
    }

    #[test]
    fn coordinator_enrollment_config_bounds_roles_and_identity_equality() {
        let base = r#"
[identity]
key_path = "/var/lib/nod/private/node.key"
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
[trust]
tenant = "acme"
trust_domain = "default"
[coordinator]
enabled = true
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
[coordinator.enrollment]
enabled = true
"#;
        let config = NodeConfig::parse(base).unwrap();
        let coordinator = config.coordinator.as_ref().unwrap();
        assert!(coordinator.enrollment.enabled);
        assert_eq!(coordinator.enrollment.pending_ttl_secs, 86_400);

        for invalid in [
            base.replace("[coordinator]\nenabled = true", "[coordinator]\nenabled = false"),
            base.replace(
                "node_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\n[coordinator.enrollment]",
                "node_id = \"ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c\"\n[coordinator.enrollment]",
            ),
            base.replace("tenant = \"acme\"\n", ""),
            base.replace("[coordinator.enrollment]\nenabled = true\n", "[coordinator.enrollment]\nenabled = true\npending_ttl_secs = 3599\n"),
            base.replace("[coordinator.enrollment]\nenabled = true\n", "[coordinator.enrollment]\nenabled = true\nmax_pending_devices = 0\n"),
            base.replace("[coordinator.enrollment]\nenabled = true\n", "[coordinator.enrollment]\nenabled = true\nmax_tokens = 65537\n"),
            base.replace("[coordinator.enrollment]\nenabled = true\n", "[coordinator.enrollment]\nenabled = true\nrate_limit_per_minute = 601\n"),
        ] {
            assert!(NodeConfig::parse(&invalid).is_err(), "accepted: {invalid}");
        }
    }

    #[test]
    fn tls_fallback_is_off_by_default_and_strict_iroh_only_config_is_valid() {
        let config = NodeConfig::parse("[transport.iroh]\nenabled = true\n").unwrap();
        assert!(config.transport.tls_fallback.is_none());
        assert_eq!(config.transport.iroh.relay_mode, IrohRelayMode::DirectOnly);
        assert!(NodeConfig::parse(
            "[transport.iroh]\nenabled = true\nbind_addr = \"127.0.0.1\"\nipv4 = false\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[transport.iroh]\nenabled = true\nbind_addr = \"::1\"\nipv6 = false\n"
        )
        .is_err());
    }

    #[test]
    fn relay_and_tls_validation_is_strict() {
        assert!(NodeConfig::parse("[transport.iroh]\nrelay_mode = \"configured\"\n").is_err());
        assert!(NodeConfig::parse(
            "[transport.iroh]\nrelay_mode = \"configured\"\nrelay_urls = [\"http://relay\"]\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[transport.iroh]\nrelay_mode = \"direct_only\"\nrelay_urls = [\"https://relay\"]\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[transport.iroh]\nrelay_mode = \"configured\"\nrelay_urls = [\"https://relay\"]\nrelay_tls_roots = [\"relative.pem\"]\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[transport.iroh]\nrelay_mode = \"direct_only\"\nrelay_tls_roots = [\"/etc/nod/relay-ca.pem\"]\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[transport.iroh]\nrelay_mode = \"configured\"\nrelay_urls = [\"https://relay\"]\nrelay_tls_roots = [\"/etc/nod/relay-ca.pem\"]\n"
        )
        .is_ok());
        assert!(NodeConfig::parse(
            "[transport.tls_fallback]\nenabled = true\nendpoint = \"http://gateway\"\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[transport.tls_fallback]\nenabled = true\nendpoint = \"https://gateway\"\n"
        )
        .is_ok());
        assert!(NodeConfig::parse("[transport.iroh]\nbind_addr = \"not-an-ip\"\n").is_err());
        assert!(NodeConfig::parse("[transport.iroh]\nipv4 = false\nipv6 = false\n").is_err());
    }

    #[test]
    fn standalone_port_range_defaults_unset_and_parses_toml() {
        let default = NodeConfig::parse("").unwrap();
        assert_eq!(default.transport.iroh.standalone_port_range, None);

        let config = NodeConfig::parse(
            "[transport.iroh]\nenabled = true\nport = 4100\nstandalone_port_range = { start = 4101, end = 4109 }\n",
        )
        .unwrap();
        assert_eq!(
            config.transport.iroh.standalone_port_range,
            Some(PortRange {
                start: 4101,
                end: 4109
            })
        );

        // The port-0 ephemeral option does not overlap any standalone range.
        let ephemeral = NodeConfig::parse(
            "[transport.iroh]\nport = 0\nstandalone_port_range = { start = 1, end = 16 }\n",
        )
        .unwrap();
        assert_eq!(
            ephemeral.transport.iroh.standalone_port_range,
            Some(PortRange { start: 1, end: 16 })
        );
        let boundary = NodeConfig::parse(
            "[transport.iroh]\nport = 17\nstandalone_port_range = { start = 65520, end = 65535 }\n",
        )
        .unwrap();
        assert_eq!(
            boundary.transport.iroh.standalone_port_range,
            Some(PortRange {
                start: 65520,
                end: 65535
            })
        );
    }

    #[test]
    fn standalone_port_range_validation_is_strict() {
        for (raw, needle) in [
            (
                "[transport.iroh]\nstandalone_port_range = { start = 0, end = 2 }\n",
                "at least 1",
            ),
            (
                "[transport.iroh]\nstandalone_port_range = { start = 4102, end = 4101 }\n",
                "start <= end",
            ),
            (
                "[transport.iroh]\nstandalone_port_range = { start = 4100, end = 4116 }\n",
                "at most 16 ports",
            ),
            (
                "[transport.iroh]\nport = 4104\nstandalone_port_range = { start = 4101, end = 4109 }\n",
                "must not include configured transport.iroh.port 4104",
            ),
            (
                "[transport.iroh]\nport = 4101\nstandalone_port_range = { start = 4101, end = 4109 }\n",
                "must not include configured transport.iroh.port 4101",
            ),
        ] {
            let error = NodeConfig::parse(raw).unwrap_err();
            assert!(
                error.to_string().contains(needle),
                "raw={raw}\nerror={error}"
            );
        }
        // `end` must fit in a u16 and unknown fields are rejected.
        assert!(NodeConfig::parse(
            "[transport.iroh]\nstandalone_port_range = { start = 4101, end = 70000 }\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[transport.iroh]\nstandalone_port_range = { start = 4101, end = 4109, bogus = 1 }\n"
        )
        .is_err());
    }

    #[test]
    fn trust_anchor_and_node_id_fields_require_valid_node_ids() {
        assert!(NodeConfig::parse("[identity]\nnode_id = \"not-a-node-id\"\n").is_err());
        assert!(NodeConfig::parse("[trust]\ntrust_anchors = [\"anchor-a\"]\n").is_err());
        assert!(NodeConfig::parse(
            "[trust]\ntrust_anchors = [\"ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1\", \"ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1\"]\n"
        )
        .is_err());
        assert!(NodeConfig::parse("[enrollment]\ncoordinator_node_id = \"coord-node\"\n").is_err());
    }

    #[test]
    fn state_paths_must_be_absolute() {
        assert!(NodeConfig::parse("[state]\nroot = \"relative/state\"\n").is_err());
        assert!(
            NodeConfig::parse("[state]\nroot = \"/var/lib/nod\"\nprivate_dir = \"private\"\n")
                .is_err()
        );
    }

    #[test]
    fn legacy_policy_path_fields_are_rejected() {
        assert!(NodeConfig::parse(
            "[policy]\ntrust_anchors = [\"6e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1\"]\n"
        )
        .is_ok());
        for raw in [
            "[policy]\nsystem_path = \"/etc/nod/policy.toml\"\n",
            "[policy]\nlocal_path = \"/etc/nod/local-policy.toml\"\n",
        ] {
            let error = NodeConfig::parse(raw).unwrap_err();
            assert!(
                error.to_string().contains("unknown field"),
                "unexpected error for {raw}: {error}"
            );
        }
    }

    #[test]
    fn lease_authority_and_coordinator_constraints_are_checked() {
        assert!(NodeConfig::parse("[lease]\nttl_secs = 10\nrenew_interval_secs = 10\n").is_err());
        assert!(NodeConfig::parse("[authority]\nkind = \"coordinator\"\n").is_err());
        assert!(NodeConfig::parse("[coordinator]\nenabled = true\n").is_err());
        assert!(NodeConfig::parse("[authority]\nkind = \"local_gitops\"\n").is_ok());
        assert!(NodeConfig::parse(
            "[authority]\nkind = \"coordinator\"\ncoordinator_node_id = \"ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c\"\n"
        )
        .is_ok());
    }

    #[test]
    fn descriptor_reflects_config_labels_trust_and_effective_capabilities() {
        let config = NodeConfig::parse(
            r#"
labels = { region = "eu" }
tags = ["prod"]
roles = ["executor"]

[identity]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"

[trust]
tenant = "acme"
trust_domain = "default"

[capabilities]
enabled = ["exec.status", "exec.build", "exec.activate"]

[transport.iroh]
max_connections = 32
max_streams = 64
"#,
        )
        .unwrap();
        let mut environment = env();
        environment.root = false;
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &environment,
        );
        assert_eq!(
            descriptor.node_id,
            "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
        );
        assert_eq!(descriptor.tenant.as_deref(), Some("acme"));
        assert_eq!(descriptor.trust_domain.as_deref(), Some("default"));
        assert_eq!(
            descriptor.labels.get("region").map(String::as_str),
            Some("eu")
        );
        assert_eq!(descriptor.tags, vec!["prod"]);
        assert_eq!(descriptor.roles, vec!["executor"]);
        assert_eq!(descriptor.limits.max_connections, Some(32));
        assert_eq!(descriptor.limits.max_streams, Some(64));
        let ids: Vec<&str> = descriptor
            .capabilities
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(ids, vec!["exec.build", "exec.status"]);
    }

    #[test]
    fn store_capabilities_follow_transport_preconditions_without_artifacts_or_cache() {
        let config = NodeConfig::parse(
            r#"
[identity]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"

[capabilities]
enabled = ["store.pull", "store.serve", "cache.serve", "build.execute"]

[transport.iroh]
enabled = true

[build]
adapters = ["nix"]

[store.serve]
enabled = true
serve_paths = ["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-hello"]

[store.trust]
trusted_nodes = ["8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"]
trusted_nix_keys = ["cache.example.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="]
"#,
        )
        .unwrap();
        assert!(!config.artifacts.enabled);
        assert!(!config.cache.enabled);
        assert!(config.store.serve.enabled);
        let environment = env();
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &environment,
        );
        for id in ["store.pull", "store.serve", "build.execute"] {
            assert!(descriptor.has_capability(&NodeCapabilityId::parse(id).unwrap()));
        }
        for capability in &descriptor.capabilities {
            if capability.id.as_str() == "store.pull" || capability.id.as_str() == "store.serve" {
                assert_eq!(capability.version, "2");
            }
        }
        assert!(!descriptor.has_capability(&NodeCapabilityId::parse("cache.serve").unwrap()));
        let mut environment = env();
        environment.transports.remove("iroh");
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &environment,
        );
        assert!(!descriptor.has_capability(&NodeCapabilityId::parse("store.pull").unwrap()));
        assert!(!descriptor.has_capability(&NodeCapabilityId::parse("store.serve").unwrap()));
        assert_eq!(
            config.store.resolved_state_dir(&config.state),
            PathBuf::from("/var/lib/nod/shared/store")
        );
    }

    #[test]
    fn store_config_defaults_and_bounds_validate_strictly() {
        let default = NodeConfig::default();
        default.validate().unwrap();
        assert!(default.store.nix_store_root.is_none());
        assert!(default.store.state_dir.is_none());
        assert!(!default.store.serve.enabled);
        assert!(default.store.serve.serve_paths.is_empty());
        assert_eq!(default.store.serve.max_concurrent_exports, 4);
        assert_eq!(default.store.serve.max_requests_per_sec, 0);
        assert_eq!(default.store.serve.max_bandwidth_bytes_per_sec, 0);
        assert_eq!(default.store.serve.manifest_cache_entries, 256);
        assert!(default.store.trust.trusted_nodes.is_empty());
        assert!(default.store.trust.require_manifest_signature);
        assert!(default.store.trust.require_nix_signatures);
        assert!(default.store.trust.content_addressed_exempt);
        assert_eq!(default.store.limits.max_chunk_bytes, 1_048_576);
        assert_eq!(default.store.limits.max_closure_paths, 1_000_000);
        assert_eq!(
            default.store.limits.max_closure_spool_bytes,
            256 * 1024 * 1024
        );
        assert_eq!(
            default.store.limits.max_plan_metadata_bytes,
            512 * 1024 * 1024
        );
        assert_eq!(default.store.transfer.max_parallel_paths, 2);
        assert_eq!(default.store.staging.max_disk_percent, 50);
        assert_eq!(default.store.cleanup.published_root_ttl_secs, 86_400);

        let valid = NodeConfig::parse(
            r#"
[capabilities]
enabled = ["store.serve"]

[store]
nix_store_root = "/var/lib/nod/custom-store"
state_dir = "/var/lib/nod/store-state"

[store.serve]
enabled = true
serve_paths = ["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root"]
max_concurrent_exports = 2
max_requests_per_sec = 10
max_bandwidth_bytes_per_sec = 4096
manifest_cache_entries = 32
temp_dir = "/var/tmp/nod-store"

[store.trust]
trusted_nodes = ["8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"]
trusted_nix_keys = ["node-test-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="]
revoked_nix_keys = ["retired-1", "pinned-2:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="]
require_manifest_signature = false
require_nix_signatures = false
content_addressed_exempt = false

[store.limits]
max_chunk_bytes = 65536
max_chunks = 128
max_manifest_bytes = 1048576
max_nar_bytes = 1048576
max_closure_paths = 64
max_references_per_path = 32
max_closure_page_entries = 16
max_chunk_request_entries = 8
max_closure_spool_bytes = 1048576
max_plan_metadata_bytes = 2097152

[store.transfer]
max_parallel_paths = 4
max_parallel_chunks = 16
max_sources = 2
request_timeout_secs = 10
path_timeout_secs = 120
quarantine_secs = 30
retry_attempts = 1

[store.staging]
max_bytes = 1048576
max_disk_percent = 40
min_free_bytes = 1048576
ttl_secs = 120
max_concurrent_transfers = 2
cleanup_interval_secs = 15

[store.cleanup]
temp_ttl_secs = 120
stale_lease_ttl_secs = 3600
published_root_ttl_secs = 7200
"#,
        )
        .unwrap();
        assert_eq!(
            valid.store.nix_store_root,
            Some(PathBuf::from("/var/lib/nod/custom-store"))
        );
        assert_eq!(
            valid.store.resolved_state_dir(&valid.state),
            PathBuf::from("/var/lib/nod/store-state")
        );
        assert_eq!(valid.store.trust.trusted_nodes.len(), 1);
        assert_eq!(valid.store.transfer.max_sources, 2);
        assert_eq!(valid.store.cleanup.published_root_ttl_secs, 7200);

        for raw in [
            "[artifacts]\nnix_store_root = \"/nix/store\"\n",
            "[artifacts]\nmax_closure_paths = 10\n",
            "[artifacts]\nrequire_nix_signatures = true\n",
            "[artifacts]\ntrusted_nix_public_keys = []\n",
            "[artifacts]\nserve_store_paths = []\n",
            "[store.serve]\nnamespaces = [\"default\"]\n",
            "[store.serve]\nallow_store_paths = [\"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root\"]\n",
            "[store.serve]\nenabled = true\n",
            "[store.serve]\nserve_paths = [\"relative\"]\n",
            "[store.serve]\nserve_paths = [\"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root\", \"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root\"]\n",
            "[store.serve]\nmax_concurrent_exports = 0\n",
            "[store.serve]\nmax_concurrent_exports = 65\n",
            "[store.serve]\nmanifest_cache_entries = 0\n",
            "[store.serve]\nmanifest_cache_entries = 4097\n",
            "[store.serve]\ntemp_dir = \"relative\"\n",
            "[store]\nnix_store_root = \"relative\"\n",
            "[store]\nstate_dir = \"relative\"\n",
            "[store.trust]\ntrusted_nodes = [\"not-a-node-id\"]\n",
            "[store.trust]\ntrusted_nodes = [\"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\", \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"]\n",
            "[store.trust]\ntrusted_nix_keys = [\"missing-colon\"]\n",
            "[store.trust]\ntrusted_nix_keys = [\"dup-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=\", \"dup-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=\"]\n",
            "[store.trust]\nrevoked_nix_keys = [\"bad:key:extra\"]\n",
            "[store.limits]\nmax_chunk_bytes = 0\n",
            "[store.limits]\nmax_chunk_bytes = 1048577\n",
            "[store.limits]\nmax_chunks = 0\n",
            "[store.limits]\nmax_manifest_bytes = 0\n",
            "[store.limits]\nmax_closure_paths = 0\n",
            "[store.limits]\nmax_references_per_path = 0\n",
            "[store.limits]\nmax_closure_page_entries = 0\n",
            "[store.limits]\nmax_chunk_request_entries = 0\n",
            "[store.limits]\nmax_closure_spool_bytes = 0\n",
            "[store.limits]\nmax_plan_metadata_bytes = 0\n",
            "[store.transfer]\nmax_parallel_paths = 0\n",
            "[store.transfer]\nmax_parallel_paths = 17\n",
            "[store.transfer]\nmax_parallel_chunks = 0\n",
            "[store.transfer]\nmax_parallel_chunks = 65\n",
            "[store.transfer]\nmax_sources = 0\n",
            "[store.transfer]\nmax_sources = 9\n",
            "[store.transfer]\nrequest_timeout_secs = 0\n",
            "[store.transfer]\npath_timeout_secs = 0\n",
            "[store.transfer]\nretry_attempts = 17\n",
            "[store.staging]\nmax_disk_percent = 0\n",
            "[store.staging]\nmax_disk_percent = 91\n",
            "[store.staging]\nttl_secs = 0\n",
            "[store.staging]\nmax_concurrent_transfers = 0\n",
            "[store.staging]\ncleanup_interval_secs = 0\n",
            "[store.cleanup]\ntemp_ttl_secs = 0\n",
            "[store.cleanup]\nstale_lease_ttl_secs = 0\n",
            "[store.cleanup]\npublished_root_ttl_secs = 0\n",
        ] {
            assert!(NodeConfig::parse(raw).is_err(), "accepted: {raw}");
        }
    }

    #[test]
    fn artifacts_config_bounds_and_trust_material_are_validated() {
        for raw in [
            "[artifacts]\nmax_chunk_bytes = 0\n",
            "[artifacts]\nmax_chunk_bytes = 1048577\n",
            "[artifacts]\nmax_parallel_pulls = 0\n",
            "[artifacts]\nmax_parallel_pulls = 65\n",
            "[artifacts]\nmax_blob_bytes = 0\n",
            "[artifacts]\nmax_chunks = 0\n",
            "[artifacts]\nmax_manifest_bytes = 0\n",
            "[artifacts]\ncache_dir = \"relative\"\n",
            "[artifacts]\ntrusted_nodes = [\"not-a-node-id\"]\n",
            "[artifacts.http_cache]\nbase_url = \"ftp://cache\"\n",
            "[artifacts.http_cache]\nbase_url = \"http://cache\"\ntimeout_secs = 0\n",
        ] {
            assert!(NodeConfig::parse(raw).is_err(), "accepted: {raw}");
        }
        assert!(NodeConfig::parse(
            "[artifacts]\nenabled = true\nhttp_cache = { base_url = \"https://cache.example.org\", timeout_secs = 5 }\n"
        )
        .is_ok());
        let config = NodeConfig::parse(
            "[artifacts]\nenabled = true\ntrusted_nodes = [\"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"]\n",
        )
        .unwrap();
        assert!(config.artifacts.enabled);
        assert_eq!(config.artifacts.limits().max_parallel_pulls, 4);
        assert_eq!(
            config.artifacts.resolved_cache_dir(&config.state),
            PathBuf::from("/var/lib/nod/shared/artifacts")
        );
        let policy = config.artifacts.artifact_trust_policy().unwrap();
        assert_eq!(policy.trusted_nodes.len(), 1);
        assert!(policy.require_manifest_signature);
    }

    #[test]
    fn artifacts_capabilities_are_removed_from_descriptor_when_disabled() {
        let config = NodeConfig::parse("[capabilities]\nenabled = [\"exec.status\"]\n").unwrap();
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &env(),
        );
        assert!(!descriptor.has_capability(&NodeCapabilityId::parse("store.pull").unwrap()));
    }
    #[test]
    fn audit_forward_config_validates_peer_and_bounds() {
        let config = NodeConfig::default();
        assert_eq!(config.audit.forward.peer, None);
        assert_eq!(config.audit.forward.interval_secs, 5);
        assert_eq!(config.audit.forward.max_records, 64);

        let valid = NodeConfig::parse(
            r#"
[peers.coordinator]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
endpoint = "nod-iroh:v1:ticket"

[audit.forward]
peer = "coordinator"
interval_secs = 2
max_records = 16
retry_backoff_secs = 1
max_backoff_secs = 30
"#,
        )
        .unwrap();
        assert_eq!(valid.audit.forward.peer.as_deref(), Some("coordinator"));

        assert!(NodeConfig::parse("[audit.forward]\npeer = \"missing\"\n").is_err());
        assert!(NodeConfig::parse(
            "[peers.coordinator]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\n[audit.forward]\npeer = \"coordinator\"\n"
        )
        .is_err());
        assert!(NodeConfig::parse("[audit.forward]\ninterval_secs = 0\n").is_err());
        assert!(NodeConfig::parse(
            "[audit.forward]\nretry_backoff_secs = 10\nmax_backoff_secs = 5\n"
        )
        .is_err());
    }

    #[test]
    fn store_serve_and_peer_cache_grants_parse_and_validate() {
        let valid = NodeConfig::parse(
            r#"
[capabilities]
enabled = ["store.serve"]

[peers.cache]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
endpoint = "nod-iroh:v1:ticket"
expected_capabilities = ["store.serve"]
namespaces = ["default"]
store_serve = true
max_concurrent_requests = 4
max_bytes_per_sec = 1048576

[store.serve]
enabled = true
serve_paths = ["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root"]
max_concurrent_exports = 2
max_requests_per_sec = 10
max_bandwidth_bytes_per_sec = 4096
manifest_cache_entries = 32
temp_dir = "/var/tmp/nod-tier0"
"#,
        )
        .unwrap();
        let peer = &valid.peers["cache"];
        assert_eq!(peer.namespaces, vec!["default".to_string()]);
        assert!(peer.store_serve);
        assert_eq!(peer.max_concurrent_requests, Some(4));
        assert_eq!(peer.max_bytes_per_sec, Some(1048576));
        assert!(valid
            .peer_trust_anchors()
            .unwrap()
            .contains(&peer.node_id().unwrap()));
        assert!(valid.store.serve.enabled);
        assert_eq!(
            valid.store.serve.serve_paths,
            vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".to_string()]
        );
        assert_eq!(valid.store.serve.max_concurrent_exports, 2);
        assert_eq!(valid.store.serve.manifest_cache_entries, 32);
        assert_eq!(
            valid.store.serve.temp_dir,
            Some(PathBuf::from("/var/tmp/nod-tier0"))
        );
        // store_serve grant defaults to false (default deny).
        let default_peer = NodeConfig::parse(
            "[peers.cache]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\n",
        )
        .unwrap();
        assert!(!default_peer.peers["cache"].store_serve);
        for raw in [
            "[store.serve]\nenabled = true\n",
            "[store.serve]\nenabled = true\nnamespaces = [\"default\"]\n",
            "[store.serve]\nenabled = true\nallow_store_paths = [\"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root\"]\n",
            "[store.serve]\nmax_concurrent_exports = 0\n",
            "[store.serve]\nmanifest_cache_entries = 0\n",
            "[store.serve]\ntemp_dir = \"relative\"\n",
            "[peers.cache]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\nnamespaces = [\"default\", \"default\"]\n",
            "[peers.cache]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\nnamespaces = [\"bad namespace\"]\n",
            "[peers.cache]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\nmax_concurrent_requests = 0\n",
            "[peers.cache]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\nmax_concurrent_requests = 257\n",
            "[peers.cache]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\nmax_bytes_per_sec = 0\n",
        ] {
            assert!(NodeConfig::parse(raw).is_err(), "accepted: {raw}");
        }
    }
    #[test]
    fn gitops_scope_validation_normalizes_all_and_rejects_ambiguous_scopes() {
        let valid = NodeConfig::parse(
            r#"
[capabilities]
enabled = ["desired.gitops"]
[gitops]
targets = ["all"]
"#,
        )
        .unwrap();
        let gitops = valid.gitops.as_ref().unwrap();
        let scope = gitops.scope_summary().unwrap();
        assert!(scope.all);
        assert!(scope.targets.is_empty());
        assert_eq!(gitops.remote, "origin");
        assert_eq!(gitops.branch, "main");
        assert!(gitops.build.allow_self_build);
        assert!(gitops.build.allow_local_fallback);
        assert_eq!(gitops.build.max_parallel, 4);
        assert_eq!(gitops.pull.actions, vec![GitOpsPullAction::Switch]);

        for raw in [
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\nall = true\ntargets = [\"web-01\"]\n",
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntargets = [\"all\", \"web-01\"]\n",
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntargets = [\"web-01\"]\ninterval_secs = 5\n",
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntargets = [\"web-01\"]\nbuild = { max_parallel = 0 }\n",
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntargets = [\"web-01\"]\nbuild = { pool = [\"tag:\"] }\n",
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntargets = [\"web-01\"]\nbuild = { pool = [\"web-*\"] }\n",
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\npull = { actions = [] }\n",
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\nremote = \"origin\"\n",
        ] {
            assert!(NodeConfig::parse(raw).is_err(), "accepted: {raw}");
        }
        // Tag/role-only scopes select over all discovered hosts and are valid.
        let tagged = NodeConfig::parse(
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntag = \"prod\"\n",
        )
        .unwrap();
        let scope = tagged.gitops.as_ref().unwrap().scope_summary().unwrap();
        assert!(scope.targets.is_empty());
        assert!(!scope.all);
        assert_eq!(scope.tag.as_deref(), Some("prod"));
    }

    #[test]
    fn gitops_capability_and_pull_authority_are_required() {
        let error = NodeConfig::parse("[gitops]\ntargets = [\"web-01\"]\n").unwrap_err();
        assert!(error.to_string().contains("desired.gitops"), "{error}");
        let error = NodeConfig::parse(
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops.pull]\nenabled = true\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("authority"), "{error}");
        let pull_base = r#"
[identity]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"

[transport.iroh]
enabled = true

[capabilities]
enabled = ["desired.gitops", "store.pull", "exec.activate", "exec.rollback", "exec.health", "exec.status"]

[authority]
kind = "local_gitops"

[gitops.pull]
enabled = true
actions = ["switch", "rollback"]
"#;
        let config = NodeConfig::parse(pull_base).unwrap();
        assert!(!config.artifacts.enabled);
        assert!(config.gitops.as_ref().unwrap().pull.enabled);
        assert_eq!(
            config.gitops.as_ref().unwrap().pull.actions,
            vec![GitOpsPullAction::Switch, GitOpsPullAction::Rollback]
        );
        let without_identity = pull_base.replace(
            "[identity]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\n",
            "",
        );
        assert!(NodeConfig::parse(&without_identity).is_err());
        let without_iroh = pull_base.replace("[transport.iroh]\nenabled = true\n", "");
        assert!(NodeConfig::parse(&without_iroh).is_err());
        for (from, to) in [
            ("\"store.pull\", ", ""),
            ("\"exec.activate\", ", ""),
            ("\"exec.health\", ", ""),
            ("\"exec.status\"", "\"exec.health\""),
        ] {
            assert!(NodeConfig::parse(&pull_base.replace(from, to)).is_err());
        }
        assert!(NodeConfig::parse(&pull_base.replace(
            "actions = [\"switch\", \"rollback\"]",
            "actions = [\"destroy\"]"
        ))
        .is_err());
        assert!(NodeConfig::parse(&pull_base.replace(
            "actions = [\"switch\", \"rollback\"]",
            "actions = [\"switch\", \"switch\"]"
        ))
        .is_err());
        assert!(NodeConfig::parse(&pull_base.replace(
            "actions = [\"switch\", \"rollback\"]",
            "actions = [\"rollback\"]"
        ))
        .is_ok());
        assert!(NodeConfig::parse(&pull_base.replace("\"exec.rollback\", ", "")).is_err());
        // Rollback-only pull execution requires exec.rollback.
        assert!(
            NodeConfig::parse(&pull_base.replace("\"exec.rollback\", ", "").replace(
                "actions = [\"switch\", \"rollback\"]",
                "actions = [\"rollback\"]"
            ))
            .is_err()
        );
    }
    #[test]
    fn integrations_reconcile_parses_and_defaults_false() {
        assert!(!NodeConfig::default().integrations.reconcile);
        assert_eq!(NodeConfig::default().integrations.max_parallel, 2);
        let config = NodeConfig::parse("[integrations]\nreconcile = true\n").unwrap();
        assert!(config.integrations.reconcile);
        assert_eq!(config.integrations.max_parallel, 2);
        let config = NodeConfig::parse("[integrations]\nmax_parallel = 16\n").unwrap();
        assert_eq!(config.integrations.max_parallel, 16);
        for invalid in [0, 17] {
            assert!(
                NodeConfig::parse(&format!("[integrations]\nmax_parallel = {invalid}\n")).is_err(),
                "max_parallel {invalid} must be rejected"
            );
        }
        assert!(
            NodeConfig::parse("[providers]\nreconcile = true\n").is_err(),
            "the old ambiguous providers.reconcile key is rejected"
        );
    }
    #[test]
    fn build_role_config_validation_requires_builder_capability_and_store_serve() {
        let builder = r#"
[identity]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"

[transport.iroh]
enabled = true

[capabilities]
enabled = ["build.execute", "store.serve", "exec.status"]
[store.serve]
enabled = true
[build]
adapters = ["nix"]
slots = 2
lease_ttl_secs = 90
lease_renew_interval_secs = 30
[build.coordinator_quotas]
"node:coordinator" = 2
"#;
        let config = NodeConfig::parse(builder).unwrap();
        assert!(config.is_build_builder());
        assert!(!config.artifacts.enabled);
        assert_eq!(config.build.coordinator_quota("node:coordinator"), Some(2));
        let descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".to_string()],
            &NodeCapabilitySet::builtin(),
            &env(),
        );
        assert!(descriptor.has_capability(&NodeCapabilityId::parse("build.execute").unwrap()));

        // Missing capability for pull mode.
        assert!(NodeConfig::parse(
            "[build]\npull_mode = true\nadapters = [\"nix\"]\n[capabilities]\nenabled = [\"store.serve\"]\n[store.serve]\nenabled = true\n"
        )
        .is_err());
        // Missing adapters.
        assert!(NodeConfig::parse(
            "[capabilities]\nenabled = [\"build.execute\", \"store.serve\"]\n[store.serve]\nenabled = true\n"
        )
        .is_err());
        // Artifacts are not required for a builder node.
        assert!(NodeConfig::parse(
            "[identity]\nnode_id = \"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\"\n[transport.iroh]\nenabled = true\n[capabilities]\nenabled = [\"build.execute\", \"store.serve\"]\n[store.serve]\nenabled = true\n[build]\nadapters = [\"nix\"]\n"
        )
        .is_ok());
        // Missing store.serve capability.
        assert!(NodeConfig::parse(
            "[capabilities]\nenabled = [\"build.execute\"]\n[build]\nadapters = [\"nix\"]\n"
        )
        .is_err());
        // Missing store.serve.enabled.
        assert!(NodeConfig::parse(
            "[capabilities]\nenabled = [\"build.execute\", \"store.serve\"]\n[build]\nadapters = [\"nix\"]\n"
        )
        .is_err());
        // Coordinator-only node needs no builder capability.
        let coordinator = NodeConfig::parse("[build]\nadapters = [\"nix\"]\n").unwrap();
        assert!(!coordinator.is_build_builder());
        // Coordinator quota bounds and key validation.
        assert!(NodeConfig::parse(
            "[capabilities]\nenabled = [\"build.execute\", \"store.serve\"]\n[store.serve]\nenabled = true\n[build]\nadapters = [\"nix\"]\n[build.coordinator_quotas]\n\"node:a\" = 0\n"
        )
        .is_err());
        // Invalid lease renewal timing under [build] fails closed.
        assert!(NodeConfig::parse(
            "[capabilities]\nenabled = [\"build.execute\", \"store.serve\"]\n[store.serve]\nenabled = true\n[build]\nadapters = [\"nix\"]\nlease_ttl_secs = 30\nlease_renew_interval_secs = 30\n"
        )
        .is_err());
    }
}

#[cfg(test)]
mod d3_gitops_distributed_config_tests {
    use super::*;

    #[test]
    fn gitops_distributed_and_verification_config_is_strict() {
        // Default off/trusted-builder remains valid and unchanged.
        let default = NodeConfig::parse(
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntargets = [\"t\"]\n[gitops.build]\npool = [\"tag:builder\"]\n",
        )
        .unwrap();
        let build = default.gitops.unwrap().build;
        assert_eq!(
            build.distributed,
            crate::build::plan::DistributedBuildMode::Off
        );
        assert_eq!(
            build.verification,
            crate::build::descriptor::VerificationMode::TrustedBuilder
        );

        // Verification without distributed build is a no-op and rejected.
        assert!(NodeConfig::parse(
            "[gitops]\ntargets = [\"t\"]\n[gitops.build]\ndistributed = \"off\"\nverification = \"content-addressed\"\n"
        )
        .is_err());
        // Distributed build requires configured adapters.
        assert!(NodeConfig::parse(
            "[gitops]\ntargets = [\"t\"]\n[gitops.build]\ndistributed = \"auto\"\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[gitops]\ntargets = [\"t\"]\n[gitops.build]\ndistributed = \"required\"\nverification = \"rebuild-verify\"\n[build]\nadapters = [\"nix\"]\n"
        )
        .is_err());
        let valid = NodeConfig::parse(
            "[gitops]\ntargets = [\"t\"]\n[gitops.build]\ndistributed = \"required\"\nverification = \"rebuild-verify\"\n[build]\nadapters = [\"nix\"]\n"
        );
        // Scope requires desired.gitops capability as today.
        assert!(valid.is_err());
        let valid = NodeConfig::parse(
            "[capabilities]\nenabled = [\"desired.gitops\"]\n[gitops]\ntargets = [\"t\"]\n[gitops.build]\ndistributed = \"required\"\nverification = \"rebuild-verify\"\n[build]\nadapters = [\"nix\"]\n"
        )
        .unwrap();
        let build = valid.gitops.unwrap().build;
        assert_eq!(
            build.distributed,
            crate::build::plan::DistributedBuildMode::Required
        );
        assert_eq!(
            build.verification,
            crate::build::descriptor::VerificationMode::RebuildVerify
        );

        // Adapter settings and platform/feature declarations validate strictly.
        assert!(NodeConfig::parse(
            "[build]\nadapters = [\"nix\"]\n[build.adapter_settings]\nsecret_token = \"x\"\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[build]\nadapters = [\"nix\"]\n[build.adapter_settings]\nrebuild_verify_names = \"leaf parent\"\n"
        )
        .is_ok());
        assert!(NodeConfig::parse(
            "[build]\nadapters = [\"nix\"]\nplatforms = [\"linux\", \"linux\"]\n"
        )
        .is_err());
        assert!(NodeConfig::parse(
            "[build]\nadapters = [\"nix\"]\nplatforms = [\"x86_64-linux\"]\nfeatures = [\"kvm\"]\n"
        )
        .is_ok());
    }
}

#[cfg(test)]
mod nix_json_boundary_tests {
    use super::*;

    #[test]
    fn json_null_build_deserializes_as_default() {
        let config: NodeConfig = serde_json::from_str(r#"{"build": null}"#).unwrap();
        assert_eq!(config.build, crate::build::config::BuildConfig::default());
        assert!(config.build.adapters.is_empty());
    }

    #[test]
    fn toml_build_parsing_is_unchanged() {
        let config = NodeConfig::parse("[build]\nadapters = [\"nix\"]\n").unwrap();
        assert_eq!(config.build.adapters.len(), 1);
        assert!(NodeConfig::parse("[build]\nadapters = []\n").is_ok());
    }

    #[derive(Deserialize)]
    struct DiscoveredNode {
        #[serde(
            default,
            deserialize_with = "crate::node_config::deserialize_nix_node_config"
        )]
        node: Option<NodeConfig>,
    }

    #[test]
    fn discovery_local_rollback_null_and_missing_deserialize_to_none() {
        for raw in [
            r#"{"node":{"gitops":{"pull":{"enabled":true,"localRollback":null}}}}"#,
            r#"{"node":{"gitops":{"pull":{"enabled":true}}}}"#,
        ] {
            let discovered: DiscoveredNode = serde_json::from_str(raw).unwrap();
            let node = discovered.node.unwrap();
            assert!(
                node.gitops.as_ref().unwrap().pull.local_rollback.is_none(),
                "{raw}"
            );
            assert!(!node.local_rollback_effective());
        }
        let false_value: DiscoveredNode = serde_json::from_str(
            r#"{"node":{"gitops":{"pull":{"enabled":true,"localRollback":false}}}}"#,
        )
        .unwrap();
        assert_eq!(
            false_value
                .node
                .unwrap()
                .gitops
                .unwrap()
                .pull
                .local_rollback,
            Some(false)
        );
    }

    fn customer_keys() -> (NodeId, NodeId, String, String) {
        let first = crate::identity::NodeKeypair::from_secret_bytes([41; 32]).node_id();
        let second = crate::identity::NodeKeypair::from_secret_bytes([42; 32]).node_id();
        (first, second, first.to_hex(), second.to_hex())
    }

    fn customer_base() -> String {
        let local = crate::identity::NodeKeypair::from_secret_bytes([40; 32])
            .node_id()
            .to_hex();
        let coordinator = crate::identity::NodeKeypair::from_secret_bytes([43; 32])
            .node_id()
            .to_hex();
        let (_, _, key1, key2) = customer_keys();
        format!(
            r#"
[identity]
node_id = "{local}"

[transport.iroh]
enabled = true

[capabilities]
enabled = ["desired.gitops", "store.pull", "exec.activate", "exec.rollback", "exec.health", "exec.status"]

[authority]
kind = "customer_held"
coordinator_node_id = "{coordinator}"
authorization_keys = ["{key1}", "{key2}"]

[gitops.pull]
enabled = true
actions = ["switch"]
"#
        )
    }

    #[test]
    fn customer_held_config_accepts_valid_and_effective_defaults() {
        let config = NodeConfig::parse(&customer_base()).unwrap();
        let authority = config.authority.as_ref().unwrap();
        assert_eq!(authority.kind, AuthorityKind::CustomerHeld);
        assert_eq!(authority.max_validity_days_effective(), 30);
        assert!(config.local_rollback_effective());
        config.trust_anchors().unwrap();
        // The delivery peer pin is not returned as a general trust anchor.
        assert!(config.peer_trust_anchors().unwrap().is_empty());

        let with_pin = customer_base().replace(
            "[authority]",
            &format!(
                "[enrollment]\ncoordinator_node_id = \"{}\"\n\n[authority]",
                crate::identity::NodeKeypair::from_secret_bytes([43; 32])
                    .node_id()
                    .to_hex()
            ),
        );
        let pinned = NodeConfig::parse(&with_pin).unwrap();
        assert!(pinned.peer_trust_anchors().unwrap().is_empty());

        let explicit_false = customer_base().replace(
            "actions = [\"switch\"]",
            "actions = [\"switch\"]\nlocal_rollback = false",
        );
        let config = NodeConfig::parse(&explicit_false).unwrap();
        assert!(!config.local_rollback_effective());
        let no_rollback_capability = explicit_false.replace("\"exec.rollback\", ", "");
        assert!(NodeConfig::parse(&no_rollback_capability).is_ok());
        assert!(NodeConfig::parse(&customer_base().replace("\"exec.rollback\", ", "")).is_err());
    }

    #[test]
    fn customer_held_config_rejects_rule_violations() {
        let (_, _, key1, key2) = customer_keys();
        let local = crate::identity::NodeKeypair::from_secret_bytes([40; 32])
            .node_id()
            .to_hex();
        let coordinator = crate::identity::NodeKeypair::from_secret_bytes([43; 32])
            .node_id()
            .to_hex();
        let third = crate::identity::NodeKeypair::from_secret_bytes([44; 32])
            .node_id()
            .to_hex();
        let base = customer_base();
        let invalid = [
            // Rule 1: keys and coordinator.
            base.replace(&format!("coordinator_node_id = \"{coordinator}\"\n"), ""),
            base.replace(
                &format!("[\"{key1}\", \"{key2}\"]"),
                &format!("[\"{key1}\"]"),
            ),
            base.replace(
                &format!("[\"{key1}\", \"{key2}\"]"),
                &format!("[\"{key1}\", \"{key1}\"]"),
            ),
            base.replace(
                &format!("[\"{key1}\", \"{key2}\"]"),
                &format!(
                    "[{}]",
                    (50..67)
                        .map(|seed| format!(
                            "\"{}\"",
                            crate::identity::NodeKeypair::from_secret_bytes([seed; 32])
                                .node_id()
                                .to_hex()
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ),
            base.replace(
                "kind = \"customer_held\"",
                "kind = \"customer_held\"\nmax_validity_days = 0",
            ),
            base.replace(
                "kind = \"customer_held\"",
                "kind = \"customer_held\"\nmax_validity_days = 366",
            ),
            // Rule 2: coordinator overlaps.
            base.replace(
                &format!("authorization_keys = [\"{key1}\", \"{key2}\"]"),
                &format!("authorization_keys = [\"{key1}\", \"{coordinator}\"]"),
            ),
            base.replace(
                &format!("node_id = \"{local}\""),
                &format!("node_id = \"{coordinator}\""),
            ),
            base.replace(
                "[transport.iroh]",
                &format!("[trust]\ntrust_anchors = [\"{coordinator}\"]\n\n[transport.iroh]"),
            ),
            base.replace(
                "[transport.iroh]",
                &format!("[peers.x]\nnode_id = \"{coordinator}\"\n\n[transport.iroh]"),
            ),
            base.replace(
                "[authority]",
                &format!("[enrollment]\ncoordinator_node_id = \"{key1}\"\n\n[authority]"),
            ),
            // Rule 3: keys overlap anchors/peers.
            base.replace(
                "[transport.iroh]",
                &format!("[trust]\ntrust_anchors = [\"{key1}\"]\n\n[transport.iroh]"),
            ),
            base.replace(
                "[transport.iroh]",
                &format!("[peers.x]\nnode_id = \"{key1}\"\n\n[transport.iroh]"),
            ),
            // Rule 4: exposed paths.
            base.replace(
                "[gitops.pull]",
                "[gitops]\ntargets = [\"target\"]\n\n[gitops.pull]",
            ),
            base.replace("enabled = true", "enabled = false"),
            base.replace(
                "actions = [\"switch\"]",
                "actions = [\"switch\", \"rollback\"]",
            ),
            format!("{base}\n[integrations]\nreconcile = true\n"),
            base.replace(
                "[capabilities]",
                "[capabilities]\n# build.execute is rejected",
            )
            .replace(
                "enabled = [\"desired.gitops\"",
                "enabled = [\"build.execute\", \"desired.gitops\"",
            ),
            format!("{base}\n[store.serve]\nenabled = true\n"),
            base.replace(
                "enabled = [\"desired.gitops\"",
                "enabled = [\"store.serve\", \"desired.gitops\"",
            ),
            // Rule 5: customer-held fields with another kind.
            base.replace("kind = \"customer_held\"", "kind = \"local_gitops\""),
            // Rule 6: missing pull prerequisites.
            base.replace("\"exec.health\", ", ""),
            base.replace("\"exec.status\"", "\"exec.health\""),
            base.replace("\"store.pull\", ", ""),
            base.replace("enabled = [\"desired.gitops\", ", "enabled = ["),
            // Rule 7: unknown fields.
            base.replace("[authority]", "[authority]\nextra = true"),
            base.replace(
                "actions = [\"switch\"]",
                "actions = [\"switch\"]\nextra = true",
            ),
            // Rule 8: policy trust anchors.
            format!("{base}\n[policy]\ntrust_anchors = [\"{third}\"]\n"),
        ];
        for raw in invalid {
            assert!(
                NodeConfig::parse(&raw).is_err(),
                "customer-held config unexpectedly accepted:\n{raw}"
            );
        }
        // Other modes reject customer-held fields.
        let other_mode = base
            .replace("kind = \"customer_held\"", "kind = \"local_gitops\"")
            .replace(&format!("coordinator_node_id = \"{coordinator}\"\n"), "")
            .replace(
                &format!("authorization_keys = [\"{key1}\", \"{key2}\"]\n"),
                &format!("authorization_keys = [\"{key1}\", \"{key2}\"]\nmax_validity_days = 30\n"),
            );
        assert!(NodeConfig::parse(&other_mode).is_err());
    }

    #[test]
    fn release_authorizations_dir_requires_coordinator_scope_and_absolute_path() {
        let base = r#"
[capabilities]
enabled = ["desired.gitops"]
[gitops]
targets = ["target"]
release_authorizations_dir = "/etc/nod/authorizations"
"#;
        let config = NodeConfig::parse(base).unwrap();
        assert_eq!(
            config
                .gitops
                .as_ref()
                .unwrap()
                .release_authorizations_dir
                .as_deref(),
            Some(std::path::Path::new("/etc/nod/authorizations"))
        );
        assert!(
            NodeConfig::parse(&base.replace("targets = [\"target\"]", "targets = []\n")).is_err()
        );
        assert!(NodeConfig::parse(
            &base.replace("/etc/nod/authorizations", "relative/authorizations")
        )
        .is_err());
    }
}
