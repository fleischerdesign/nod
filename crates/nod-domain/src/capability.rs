//! Pure capability model: capability identifiers, descriptors, the built-in
//! registry, runtime preconditions and the advertised node descriptor.
//!
//! Capabilities describe what a node can execute locally. They are not node
//! modes: a role is a configuration preset over a subset of capabilities.
//! Unknown/plugin capabilities may be advertised only when explicitly declared
//! in the registry; they are never authorized or routed implicitly.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

use crate::errors::NodError;

/// Maximum accepted capability identifier length.
pub const MAX_CAPABILITY_ID_LEN: usize = 128;

/// Built-in capability names from the architecture briefs.
pub mod builtin {
    /// Evaluate a NixOS configuration locally.
    pub const EXEC_EVAL: &str = "exec.eval";
    /// Build a NixOS toplevel closure locally.
    pub const EXEC_BUILD: &str = "exec.build";
    /// Distributed build step execution on a builder node (`build-graph-v1`).
    pub const BUILD_EXECUTE: &str = "build.execute";
    /// Activate a closure locally.
    pub const EXEC_ACTIVATE: &str = "exec.activate";
    /// Roll back a local generation.
    pub const EXEC_ROLLBACK: &str = "exec.rollback";
    /// Verify local system health.
    pub const EXEC_HEALTH: &str = "exec.health";
    /// Probe reachability.
    pub const EXEC_PROBE: &str = "exec.probe";
    /// Report local status.
    pub const EXEC_STATUS: &str = "exec.status";
    /// List local NixOS profile generations.
    pub const EXEC_GENERATIONS: &str = "exec.generations";
    /// Perform local store maintenance (garbage collection, copy, optimize, cache push).
    pub const EXEC_STORE: &str = "exec.store";
    /// Read local event streams.
    pub const EXEC_EVENTS: &str = "exec.events";
    /// Read local logs.
    pub const EXEC_LOGS: &str = "exec.logs";
    /// Optional argv-only command execution (disabled by default).
    pub const EXEC_COMMAND: &str = "exec.command";
    /// Pull content-addressed store artifacts.
    pub const STORE_PULL: &str = "store.pull";
    /// Push content-addressed store artifacts.
    pub const STORE_PUSH: &str = "store.push";
    /// Serve store artifacts.
    pub const STORE_SERVE: &str = "store.serve";
    /// Synchronise Git sources locally.
    pub const GIT_SYNC: &str = "git.sync";
    /// Import a verified source snapshot/bundle.
    pub const SOURCE_IMPORT: &str = "source.import";
    /// Run provider operations.
    pub const PROVIDER_RUN: &str = "provider.run";
    /// Plan fleet operations.
    pub const COORDINATE_PLAN: &str = "coordinate.plan";
    /// Apply fleet operations.
    pub const COORDINATE_APPLY: &str = "coordinate.apply";
    /// Run the sync coordinator loop.
    pub const COORDINATE_SYNC: &str = "coordinate.sync";
    /// Coordinate provider operations.
    pub const COORDINATE_PROVIDER: &str = "coordinate.provider";
    /// Accept authenticated peer connections.
    pub const PEER_CONNECT: &str = "peer.connect";
    /// TLS gateway fallback transport.
    pub const TRANSPORT_TLS: &str = "transport.tls";
    /// Iroh transport.
    pub const TRANSPORT_IROH: &str = "transport.iroh";
    /// Sign audit log entries.
    pub const SIGN_AUDIT: &str = "sign.audit";
    /// Mediate approval requests.
    pub const APPROVALS_MEDIATE: &str = "approvals.mediate";
    /// Local GitOps desired-state loop.
    pub const DESIRED_GITOPS: &str = "desired.gitops";
    /// Serve a local artifact cache.
    pub const CACHE_SERVE: &str = "cache.serve";
    /// Report cache namespace status.
    pub const CACHE_STATUS: &str = "cache.status";
    /// Push Nix store closures into the cache.
    pub const CACHE_PUSH: &str = "cache.push";
    /// Verify cache manifests/chunks/variants.
    pub const CACHE_VERIFY: &str = "cache.verify";
    /// Plan/run closure-aware cache garbage collection.
    pub const CACHE_GC: &str = "cache.gc";
    /// Create cache pins/leases.
    pub const CACHE_PIN: &str = "cache.pin";
    /// Remove cache pins/leases.
    pub const CACHE_UNPIN: &str = "cache.unpin";
    /// Export namespace cache metadata/objects.
    pub const CACHE_EXPORT: &str = "cache.export";
    /// Delete cache paths or an entire namespace.
    pub const CACHE_DELETE: &str = "cache.delete";
    /// Rebuild the embedded cache metadata index from storage.
    pub const CACHE_REBUILD: &str = "cache.rebuild";
    /// Fetch and verify a cached store-path closure over peer tiers/upstream.
    pub const CACHE_FETCH: &str = "cache.fetch";
    /// List configured cache peers, grants and TTL-bound availability hints.
    pub const CACHE_PEERS: &str = "cache.peers";
    /// Optional bounded Tier 1b peer-cache serving role (no pins).
    pub const CACHE_PEER: &str = "cache.peer";
    /// Explicit policy-gated prefetch (Nix store or Tier 1b peer cache).
    pub const CACHE_PREFETCH: &str = "cache.prefetch";
    /// Administer cache signing-key lifecycle/revocations.
    pub const CACHE_KEYS: &str = "cache.keys";
    /// Run non-destructive cache scrub/integrity scans.
    pub const CACHE_SCRUB: &str = "cache.scrub";
    /// Repair/quarantine corrupt cache objects and mark affected paths unavailable.
    pub const CACHE_REPAIR: &str = "cache.repair";
}

/// A validated, namespaced node capability identifier (`exec.build`,
/// `provider.run.cloudflare`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeCapabilityId(String);

impl NodeCapabilityId {
    /// Validates and wraps a capability identifier.
    pub fn new(value: impl Into<String>) -> Result<Self, NodError> {
        let value = value.into();
        validate_capability_id(&value)?;
        Ok(Self(value))
    }

    /// Parses a capability identifier.
    pub fn parse(value: &str) -> Result<Self, NodError> {
        Self::new(value)
    }

    /// The identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn validate_capability_id(value: &str) -> Result<(), NodError> {
    if value.is_empty() {
        return Err(NodError::config("capability id must not be empty"));
    }
    if value.len() > MAX_CAPABILITY_ID_LEN {
        return Err(NodError::config(format!(
            "capability id '{value}' exceeds {MAX_CAPABILITY_ID_LEN} characters"
        )));
    }
    let segments: Vec<&str> = value.split('.').collect();
    if segments.len() < 2 {
        return Err(NodError::config(format!(
            "capability id '{value}' must be namespaced (for example `exec.eval`)"
        )));
    }
    for segment in segments {
        if segment.is_empty() {
            return Err(NodError::config(format!(
                "capability id '{value}' contains an empty segment"
            )));
        }
        let mut chars = segment.chars();
        let Some(first) = chars.next() else {
            return Err(NodError::config(format!(
                "capability id '{value}' contains an empty segment"
            )));
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(NodError::config(format!(
                "capability id '{value}' segment '{segment}' must start with a lowercase letter or digit"
            )));
        }
        if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-') {
            return Err(NodError::config(format!(
                "capability id '{value}' segment '{segment}' contains invalid characters"
            )));
        }
    }
    Ok(())
}

impl fmt::Display for NodeCapabilityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for NodeCapabilityId {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<String> for NodeCapabilityId {
    type Error = NodError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<NodeCapabilityId> for String {
    fn from(value: NodeCapabilityId) -> Self {
        value.0
    }
}

impl Serialize for NodeCapabilityId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for NodeCapabilityId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        NodeCapabilityId::new(value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for NodeCapabilityId {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "NodeCapabilityId".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::NodeCapabilityId").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[a-z0-9][a-z0-9_-]*(\\.[a-z0-9][a-z0-9_-]*)+$",
            "maxLength": MAX_CAPABILITY_ID_LEN,
            "description": "Namespaced node capability identifier (for example `exec.build`)."
        })
    }
}

/// Runtime preconditions a capability may require.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilityRequirements {
    /// Requires a local Nix installation.
    #[serde(default)]
    pub nix: bool,
    /// Requires systemd.
    #[serde(default)]
    pub systemd: bool,
    /// Requires root privileges.
    #[serde(default)]
    pub root: bool,
    /// Requires network access.
    #[serde(default)]
    pub network: bool,
    /// Supported architectures; empty means any architecture.
    #[serde(default)]
    pub architectures: Vec<String>,
    /// Required provider binary name, when the capability is provider-backed.
    #[serde(default)]
    pub provider_binary: Option<String>,
    /// Required provider plugin version, checked against the runtime map.
    #[serde(default)]
    pub provider_plugin_version: Option<String>,
    /// Required transport names (for example `iroh` or `tls`).
    #[serde(default)]
    pub transports: Vec<String>,
    /// Required runtime feature labels (open extension point for adapters and
    /// plugins, for example `artifacts` or `exec.command`).
    #[serde(default)]
    pub features: Vec<String>,
}

/// Resource limits advertised for a capability.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilityLimits {
    /// Maximum concurrent operations for this capability.
    #[serde(default)]
    pub max_concurrency: Option<u32>,
    /// Maximum blob size accepted, in bytes.
    #[serde(default)]
    pub max_blob_bytes: Option<u64>,
    /// Default operation timeout in seconds.
    #[serde(default)]
    pub operation_timeout_secs: Option<u64>,
    /// Idle timeout in seconds.
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
}

/// Capability stability classification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStability {
    /// Stable contract.
    #[default]
    Stable,
    /// Experimental, may change.
    Experimental,
    /// Deprecated, scheduled for removal.
    Deprecated,
}

/// One declared capability descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilityDescriptor {
    /// Capability identifier.
    pub id: NodeCapabilityId,
    /// Descriptor version.
    pub version: String,
    /// Protocol features offered by this capability.
    #[serde(default)]
    pub protocol_features: Vec<String>,
    /// Human-readable description.
    pub description: String,
    /// Runtime preconditions.
    #[serde(default)]
    pub requirements: CapabilityRequirements,
    /// Advertised limits.
    #[serde(default)]
    pub limits: CapabilityLimits,
    /// Stream names this capability exposes.
    #[serde(default)]
    pub streams: Vec<String>,
    /// Event kinds this capability emits.
    #[serde(default)]
    pub events: Vec<String>,
    /// Optional schema reference for the input payload.
    #[serde(default)]
    pub input_schema: Option<String>,
    /// Optional schema reference for the result payload.
    #[serde(default)]
    pub output_schema: Option<String>,
    /// Stability classification.
    #[serde(default)]
    pub stability: CapabilityStability,
    /// Opaque descriptor metadata (never secrets).
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl CapabilityDescriptor {
    /// Validates descriptor invariants.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.version.trim().is_empty() {
            return Err(NodError::config(format!(
                "capability '{}' has an empty version",
                self.id
            )));
        }
        if self.description.trim().is_empty() {
            return Err(NodError::config(format!(
                "capability '{}' has an empty description",
                self.id
            )));
        }
        if let Some(max) = self.limits.max_concurrency {
            if max == 0 {
                return Err(NodError::config(format!(
                    "capability '{}' max_concurrency must be greater than zero",
                    self.id
                )));
            }
        }
        if let Some(max) = self.limits.max_blob_bytes {
            if max == 0 {
                return Err(NodError::config(format!(
                    "capability '{}' max_blob_bytes must be greater than zero",
                    self.id
                )));
            }
        }
        if let Some(secs) = self.limits.operation_timeout_secs {
            if secs == 0 {
                return Err(NodError::config(format!(
                    "capability '{}' operation_timeout_secs must be greater than zero",
                    self.id
                )));
            }
        }
        if let Some(secs) = self.limits.idle_timeout_secs {
            if secs == 0 {
                return Err(NodError::config(format!(
                    "capability '{}' idle_timeout_secs must be greater than zero",
                    self.id
                )));
            }
        }
        if self
            .requirements
            .transports
            .iter()
            .any(|t| t.trim().is_empty())
        {
            return Err(NodError::config(format!(
                "capability '{}' has an empty transport requirement",
                self.id
            )));
        }
        if let Some(binary) = &self.requirements.provider_binary {
            if binary.trim().is_empty() {
                return Err(NodError::config(format!(
                    "capability '{}' has an empty provider_binary requirement",
                    self.id
                )));
            }
        }
        if let Some(version) = &self.requirements.provider_plugin_version {
            if version.trim().is_empty() {
                return Err(NodError::config(format!(
                    "capability '{}' has an empty provider_plugin_version requirement",
                    self.id
                )));
            }
        }
        if self
            .requirements
            .architectures
            .iter()
            .any(|a| a.trim().is_empty())
        {
            return Err(NodError::config(format!(
                "capability '{}' has an empty architecture requirement",
                self.id
            )));
        }
        if self
            .requirements
            .features
            .iter()
            .any(|feature| feature.trim().is_empty() || feature.trim() != feature)
        {
            return Err(NodError::config(format!(
                "capability '{}' has an invalid feature requirement",
                self.id
            )));
        }
        Ok(())
    }

    /// Whether `environment` satisfies this descriptor's preconditions.
    pub fn preconditions_met(&self, environment: &CapabilityEnvironment) -> bool {
        self.unmet_preconditions(environment).is_empty()
    }

    /// Labels of unmet preconditions, empty when the capability can exist.
    pub fn unmet_preconditions(&self, environment: &CapabilityEnvironment) -> Vec<String> {
        let mut unmet = Vec::new();
        let req = &self.requirements;
        if req.nix && !environment.nix {
            unmet.push("nix".to_string());
        }
        if req.systemd && !environment.systemd {
            unmet.push("systemd".to_string());
        }
        if req.root && !environment.root {
            unmet.push("root".to_string());
        }
        if req.network && !environment.network {
            unmet.push("network".to_string());
        }
        if !req.architectures.is_empty() && !req.architectures.contains(&environment.arch) {
            unmet.push(format!("arch:{}", environment.arch));
        }
        if let Some(binary) = &req.provider_binary {
            if !environment.provider_binaries.contains(binary) {
                unmet.push(format!("provider_binary:{binary}"));
            }
            if let Some(version) = &req.provider_plugin_version {
                if environment
                    .provider_versions
                    .get(binary)
                    .map(String::as_str)
                    != Some(version.as_str())
                {
                    unmet.push(format!("provider_plugin_version:{binary}={version}"));
                }
            }
        } else if let Some(version) = &req.provider_plugin_version {
            let _ = version;
            unmet.push("provider_plugin_version:missing-binary".to_string());
        }
        for transport in &req.transports {
            if !environment.transports.contains(transport) {
                unmet.push(format!("transport:{transport}"));
            }
        }
        for feature in &req.features {
            if !environment.features.contains(feature) {
                unmet.push(format!("feature:{feature}"));
            }
        }
        if let Some(allowed) = &environment.policy_allowed {
            if !allowed.contains(&self.id) {
                unmet.push("policy".to_string());
            }
        }
        unmet
    }

    /// Precondition labels satisfied for this descriptor.
    pub fn satisfied_preconditions(&self, environment: &CapabilityEnvironment) -> Vec<String> {
        let mut labels = Vec::new();
        let req = &self.requirements;
        if req.nix {
            labels.push("nix".to_string());
        }
        if req.systemd {
            labels.push("systemd".to_string());
        }
        if req.root {
            labels.push("root".to_string());
        }
        if req.network {
            labels.push("network".to_string());
        }
        if !req.architectures.is_empty() {
            labels.push(format!("arch:{}", environment.arch));
        }
        if let Some(binary) = &req.provider_binary {
            labels.push(format!("provider_binary:{binary}"));
            if req.provider_plugin_version.is_some() {
                labels.push(format!("provider_plugin_version:{binary}"));
            }
        }
        for transport in &req.transports {
            labels.push(format!("transport:{transport}"));
        }
        for feature in &req.features {
            labels.push(format!("feature:{feature}"));
        }
        labels
    }
}

/// Locally verified preconditions and policy gate for effective capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityEnvironment {
    /// Local Nix is usable.
    pub nix: bool,
    /// systemd is the service manager.
    pub systemd: bool,
    /// Runtime has root privileges.
    pub root: bool,
    /// Host networking is considered available.
    pub network: bool,
    /// Host architecture string (`x86_64`, `aarch64`, ...).
    pub arch: String,
    /// Provider binaries present locally.
    pub provider_binaries: BTreeSet<String>,
    /// Provider binary name to plugin version map.
    pub provider_versions: BTreeMap<String, String>,
    /// Available transport names (`iroh`, `tls`, ...).
    pub transports: BTreeSet<String>,
    /// Runtime feature labels advertised by the adapters (open extension
    /// point; plugins can require arbitrary labels here).
    pub features: BTreeSet<String>,
    /// Local policy allow-list for capability existence; `None` means no
    /// additional restriction beyond configuration and preconditions.
    pub policy_allowed: Option<BTreeSet<NodeCapabilityId>>,
}

/// One effective capability advertised by a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EffectiveCapability {
    /// Capability identifier.
    pub id: NodeCapabilityId,
    /// Advertised descriptor version.
    pub version: String,
    /// Protocol features offered.
    #[serde(default)]
    pub protocol_features: Vec<String>,
    /// Advertised limits.
    #[serde(default)]
    pub limits: CapabilityLimits,
    /// Precondition labels verified for this capability.
    #[serde(default)]
    pub preconditions: Vec<String>,
    /// Stability classification.
    #[serde(default)]
    pub stability: CapabilityStability,
}

/// Node runtime limits advertised in the node descriptor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeLimits {
    /// Maximum concurrent peer connections.
    #[serde(default)]
    pub max_connections: Option<u32>,
    /// Maximum concurrent streams per connection.
    #[serde(default)]
    pub max_streams: Option<u32>,
}

/// Secret-free descriptor of one configured transport's runtime readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeTransportDescriptor {
    /// Transport identifier (`iroh`, `tls_fallback`).
    pub transport: String,
    /// Whether the transport is enabled in configuration.
    #[serde(default)]
    pub enabled: bool,
    /// Whether the adapter is bound/usable.
    #[serde(default)]
    pub ready: bool,
    /// Public address/ticket/endpoint, when the transport exposes one.
    #[serde(default)]
    pub address: Option<String>,
    /// Relay mode for relay-capable transports.
    #[serde(default)]
    pub relay_mode: Option<String>,
    /// Configured relay URLs.
    #[serde(default)]
    pub relay_urls: Vec<String>,
    /// Relay URLs with an established connection.
    #[serde(default)]
    pub connected_relays: Vec<String>,
    /// Optional safe status/error detail.
    #[serde(default)]
    pub detail: Option<String>,
}

/// Secret-free descriptor advertised by a node runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeDescriptor {
    /// Node identifier/public key placeholder (empty until identity is loaded).
    #[serde(default)]
    pub node_id: String,
    /// Tenant binding, when connected to a platform/coordinator.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust domain binding, when configured.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Free-form node labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Operator tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Open role labels advertised by the node.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Node runtime version.
    #[serde(default)]
    pub agent_version: String,
    /// Supported node protocol versions (for example `nod-node/1`).
    #[serde(default)]
    pub protocol_versions: Vec<String>,
    /// Effective capabilities with versions, limits and verified preconditions.
    #[serde(default)]
    pub capabilities: Vec<EffectiveCapability>,
    /// Node runtime limits.
    #[serde(default)]
    pub limits: NodeLimits,
    /// Configured transport readiness and public addresses.
    #[serde(default)]
    pub transports: Vec<NodeTransportDescriptor>,
}

impl NodeDescriptor {
    /// Whether this node advertises `capability`.
    pub fn has_capability(&self, capability: &NodeCapabilityId) -> bool {
        self.capabilities
            .iter()
            .any(|entry| &entry.id == capability)
    }

    /// The advertised effective capability, when present.
    pub fn capability(&self, capability: &NodeCapabilityId) -> Option<&EffectiveCapability> {
        self.capabilities
            .iter()
            .find(|entry| &entry.id == capability)
    }
}

/// Built-in descriptors plus explicitly registered plugin descriptors.
///
/// This is the single registry for capability validation and effective
/// capability computation. Unknown identifiers never become effective through
/// configuration alone.
#[derive(Debug, Clone)]
pub struct NodeCapabilitySet {
    descriptors: BTreeMap<NodeCapabilityId, CapabilityDescriptor>,
    builtin_ids: BTreeSet<NodeCapabilityId>,
}

/// Alias used in architecture text.
pub type CapabilityRegistry = NodeCapabilitySet;

/// Alias matching the capability-set terminology.
pub type NodeCapabilityRegistry = NodeCapabilitySet;

impl NodeCapabilitySet {
    /// Builds the registry with all built-in descriptors.
    pub fn builtin() -> Self {
        let mut set = Self {
            descriptors: BTreeMap::new(),
            builtin_ids: BTreeSet::new(),
        };
        for descriptor in builtin_descriptors() {
            let id = descriptor.id.clone();
            set.builtin_ids.insert(id.clone());
            set.descriptors.insert(id, descriptor);
        }
        set
    }

    /// Builds the built-in registry and registers plugin descriptors.
    pub fn with_plugins(
        plugins: impl IntoIterator<Item = CapabilityDescriptor>,
    ) -> Result<Self, NodError> {
        let mut set = Self::builtin();
        for descriptor in plugins {
            set.register_plugin(descriptor)?;
        }
        Ok(set)
    }

    /// Registers one plugin-declared descriptor.
    ///
    /// Plugin descriptors must be valid, must not duplicate an existing id and
    /// must not shadow a built-in capability.
    pub fn register_plugin(&mut self, descriptor: CapabilityDescriptor) -> Result<(), NodError> {
        descriptor.validate()?;
        if self.builtin_ids.contains(&descriptor.id) {
            return Err(NodError::config(format!(
                "plugin capability '{}' shadows a built-in capability",
                descriptor.id
            )));
        }
        if self.descriptors.contains_key(&descriptor.id) {
            return Err(NodError::config(format!(
                "duplicate capability descriptor '{}'",
                descriptor.id
            )));
        }
        self.descriptors.insert(descriptor.id.clone(), descriptor);
        Ok(())
    }

    /// Looks up one descriptor.
    pub fn get(&self, id: &NodeCapabilityId) -> Option<&CapabilityDescriptor> {
        self.descriptors.get(id)
    }

    /// Whether the registry contains `id`.
    pub fn contains(&self, id: &NodeCapabilityId) -> bool {
        self.descriptors.contains_key(id)
    }

    /// Whether `id` is a built-in capability.
    pub fn is_builtin(&self, id: &NodeCapabilityId) -> bool {
        self.builtin_ids.contains(id)
    }

    /// All descriptors in deterministic id order.
    pub fn descriptors(&self) -> Vec<CapabilityDescriptor> {
        self.descriptors.values().cloned().collect()
    }

    /// All descriptor ids in deterministic order.
    pub fn ids(&self) -> Vec<NodeCapabilityId> {
        self.descriptors.keys().cloned().collect()
    }

    /// Built-in descriptor ids in deterministic order.
    pub fn builtin_ids(&self) -> Vec<NodeCapabilityId> {
        self.builtin_ids.iter().cloned().collect()
    }

    /// Validates every descriptor in the registry.
    pub fn validate(&self) -> Result<(), NodError> {
        for descriptor in self.descriptors.values() {
            descriptor.validate()?;
        }
        Ok(())
    }

    /// Configured capability ids that are not declared in the registry.
    pub fn unknown_configured(&self, configured: &[NodeCapabilityId]) -> Vec<NodeCapabilityId> {
        configured
            .iter()
            .filter(|id| !self.descriptors.contains_key(*id))
            .cloned()
            .collect()
    }

    /// Computes the effective capability set: configured ∩ runtime
    /// preconditions ∩ local policy allowance.
    ///
    /// The result is deterministic and deduplicated. Unknown configured ids
    /// are ignored here; callers can report them with [`Self::unknown_configured`].
    pub fn effective_capabilities(
        &self,
        configured: &[NodeCapabilityId],
        environment: &CapabilityEnvironment,
    ) -> Vec<EffectiveCapability> {
        let mut seen = BTreeSet::new();
        let mut effective = Vec::new();
        for id in configured {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(descriptor) = self.descriptors.get(id) else {
                continue;
            };
            if !descriptor.preconditions_met(environment) {
                continue;
            }
            effective.push(EffectiveCapability {
                id: descriptor.id.clone(),
                version: descriptor.version.clone(),
                protocol_features: descriptor.protocol_features.clone(),
                limits: descriptor.limits.clone(),
                preconditions: descriptor.satisfied_preconditions(environment),
                stability: descriptor.stability,
            });
        }
        effective.sort_by(|left, right| left.id.cmp(&right.id));
        effective
    }

    /// Computes the effective capability set with a sorted stable order.
    pub fn effective(
        &self,
        configured: &[NodeCapabilityId],
        environment: &CapabilityEnvironment,
    ) -> Vec<EffectiveCapability> {
        self.effective_capabilities(configured, environment)
    }
}

/// Built-in descriptors in deterministic id order.
pub fn builtin_descriptors() -> Vec<CapabilityDescriptor> {
    let mut descriptors = vec![
        descriptor(
            builtin::EXEC_EVAL,
            "1",
            "Evaluate a NixOS configuration locally.",
            CapabilityRequirements {
                nix: true,
                ..Default::default()
            },
            limits(Some(2), None, Some(1800), None),
            &["progress"],
            &["operation_progress"],
            "exec-eval.schema.json",
            "exec-eval-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_BUILD,
            "1",
            "Build a NixOS toplevel closure locally.",
            CapabilityRequirements {
                nix: true,
                network: true,
                ..Default::default()
            },
            limits(Some(2), None, Some(3600), None),
            &["progress"],
            &["operation_progress"],
            "exec-build.schema.json",
            "exec-build-result.schema.json",
        ),
        descriptor(
            builtin::BUILD_EXECUTE,
            "1",
            "Accept, execute and prove distributed build-graph steps locally.",
            CapabilityRequirements {
                features: vec!["artifacts".to_string()],
                ..Default::default()
            },
            limits(Some(16), None, Some(3600), None),
            &["progress"],
            &["operation_progress"],
            "build-execute.schema.json",
            "build-execute-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_ACTIVATE,
            "1",
            "Activate a closure on the local machine.",
            CapabilityRequirements {
                nix: true,
                systemd: true,
                root: true,
                ..Default::default()
            },
            limits(Some(1), None, Some(900), None),
            &["progress"],
            &["operation_progress"],
            "exec-activate.schema.json",
            "exec-activate-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_ROLLBACK,
            "1",
            "Roll back the local machine to a previous generation.",
            CapabilityRequirements {
                nix: true,
                systemd: true,
                root: true,
                ..Default::default()
            },
            limits(Some(1), None, Some(900), None),
            &[],
            &["operation_progress"],
            "exec-rollback.schema.json",
            "exec-rollback-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_HEALTH,
            "1",
            "Verify local system health.",
            CapabilityRequirements {
                systemd: true,
                ..Default::default()
            },
            limits(Some(8), None, Some(120), None),
            &[],
            &[],
            "exec-health.schema.json",
            "exec-health-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_PROBE,
            "1",
            "Probe reachability of a peer or host.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(16), None, Some(30), None),
            &[],
            &[],
            "exec-probe.schema.json",
            "exec-probe-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_STATUS,
            "1",
            "Report local node and generation status.",
            CapabilityRequirements::default(),
            limits(Some(8), None, Some(30), None),
            &[],
            &[],
            "exec-status.schema.json",
            "exec-status-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_GENERATIONS,
            "1",
            "List local NixOS profile generations.",
            CapabilityRequirements {
                nix: true,
                ..Default::default()
            },
            limits(Some(8), None, Some(30), None),
            &[],
            &[],
            "exec-generations.schema.json",
            "exec-generations-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_STORE,
            "1",
            "Perform local Nix store maintenance and closure copies.",
            CapabilityRequirements {
                nix: true,
                ..Default::default()
            },
            limits(Some(2), None, Some(3600), None),
            &["progress"],
            &["operation_progress"],
            "exec-store.schema.json",
            "exec-store-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_EVENTS,
            "1",
            "Read local event streams and journal pages.",
            CapabilityRequirements::default(),
            limits(Some(8), None, Some(30), None),
            &["events"],
            &["event"],
            "exec-events.schema.json",
            "exec-events-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_LOGS,
            "1",
            "Read local service logs.",
            CapabilityRequirements {
                systemd: true,
                ..Default::default()
            },
            limits(Some(4), None, Some(60), None),
            &["logs"],
            &[],
            "exec-logs.schema.json",
            "exec-logs-result.schema.json",
        ),
        descriptor(
            builtin::EXEC_COMMAND,
            "1",
            "Run an argv-only command on this node (disabled by default).",
            CapabilityRequirements {
                features: vec!["exec.command".to_string()],
                ..Default::default()
            },
            limits(Some(1), None, Some(60), None),
            &[],
            &["operation_progress"],
            "exec-command.schema.json",
            "exec-command-result.schema.json",
        ),
        descriptor(
            builtin::STORE_PULL,
            "1",
            "Pull and verify content-addressed store artifacts.",
            CapabilityRequirements {
                nix: true,
                network: true,
                features: vec!["artifacts".to_string()],
                ..Default::default()
            },
            limits(Some(4), Some(8 * 1024 * 1024 * 1024), Some(3600), None),
            &["progress"],
            &["operation_progress"],
            "store-pull.schema.json",
            "store-pull-result.schema.json",
        ),
        descriptor(
            builtin::STORE_PUSH,
            "1",
            "Push content-addressed store artifacts.",
            CapabilityRequirements {
                nix: true,
                network: true,
                features: vec!["artifacts".to_string()],
                ..Default::default()
            },
            limits(Some(4), Some(8 * 1024 * 1024 * 1024), Some(3600), None),
            &["progress"],
            &["operation_progress"],
            "store-push.schema.json",
            "store-push-result.schema.json",
        ),
        descriptor(
            builtin::STORE_SERVE,
            "1",
            "Serve local Nix store paths/artifacts to authorized peers on demand.",
            CapabilityRequirements {
                nix: true,
                network: true,
                transports: vec!["iroh".to_string()],
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(8), Some(8 * 1024 * 1024 * 1024), Some(3600), None),
            &[],
            &[],
            "store-serve.schema.json",
            "store-serve-result.schema.json",
        ),
        descriptor(
            builtin::GIT_SYNC,
            "1",
            "Synchronise a local Git repository or bundle.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(2), None, Some(300), None),
            &[],
            &["operation_progress"],
            "git-sync.schema.json",
            "git-sync-result.schema.json",
        ),
        descriptor(
            builtin::SOURCE_IMPORT,
            "1",
            "Import a verified source snapshot or bundle.",
            CapabilityRequirements {
                nix: true,
                ..Default::default()
            },
            limits(Some(2), Some(4 * 1024 * 1024 * 1024), Some(600), None),
            &["progress"],
            &["operation_progress"],
            "source-import.schema.json",
            "source-import-result.schema.json",
        ),
        descriptor(
            builtin::PROVIDER_RUN,
            "1",
            "Run provider operations on this node.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(1), None, Some(300), None),
            &["progress"],
            &["operation_progress"],
            "provider-run.schema.json",
            "provider-run-result.schema.json",
        ),
        descriptor(
            builtin::COORDINATE_PLAN,
            "1",
            "Plan fleet operations as coordinator.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(2), None, Some(600), None),
            &["progress"],
            &["operation_progress"],
            "coordinate-plan.schema.json",
            "coordinate-plan-result.schema.json",
        ),
        descriptor(
            builtin::COORDINATE_APPLY,
            "1",
            "Apply fleet operations as coordinator.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(1), None, Some(1800), None),
            &["progress"],
            &["operation_progress"],
            "coordinate-apply.schema.json",
            "coordinate-apply-result.schema.json",
        ),
        descriptor(
            builtin::COORDINATE_SYNC,
            "1",
            "Run the sync coordinator loop.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(1), None, Some(1800), None),
            &["events"],
            &["event"],
            "coordinate-sync.schema.json",
            "coordinate-sync-result.schema.json",
        ),
        descriptor(
            builtin::COORDINATE_PROVIDER,
            "1",
            "Coordinate provider operations across nodes.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(2), None, Some(600), None),
            &["progress"],
            &["operation_progress"],
            "coordinate-provider.schema.json",
            "coordinate-provider-result.schema.json",
        ),
        descriptor(
            builtin::PEER_CONNECT,
            "1",
            "Accept authenticated peer connections.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(64), None, None, Some(120)),
            &["control"],
            &["event"],
            "peer-connect.schema.json",
            "peer-connect-result.schema.json",
        ),
        descriptor(
            builtin::TRANSPORT_TLS,
            "1",
            "Use the optional TLS gateway fallback transport.",
            CapabilityRequirements {
                network: true,
                transports: vec!["tls".to_string()],
                ..Default::default()
            },
            limits(Some(64), None, None, Some(120)),
            &["control"],
            &[],
            "transport-tls.schema.json",
            "transport-tls-result.schema.json",
        ),
        descriptor(
            builtin::TRANSPORT_IROH,
            "1",
            "Use the Iroh QUIC node transport.",
            CapabilityRequirements {
                network: true,
                transports: vec!["iroh".to_string()],
                ..Default::default()
            },
            limits(Some(64), None, None, Some(120)),
            &["control"],
            &[],
            "transport-iroh.schema.json",
            "transport-iroh-result.schema.json",
        ),
        descriptor(
            builtin::SIGN_AUDIT,
            "1",
            "Sign audit log entries with the node audit key.",
            CapabilityRequirements::default(),
            limits(Some(1), None, Some(30), None),
            &[],
            &["audit"],
            "sign-audit.schema.json",
            "sign-audit-result.schema.json",
        ),
        descriptor(
            builtin::APPROVALS_MEDIATE,
            "1",
            "Mediate local approval requests.",
            CapabilityRequirements::default(),
            limits(Some(8), None, Some(30), None),
            &[],
            &["approval"],
            "approvals-mediate.schema.json",
            "approvals-mediate-result.schema.json",
        ),
        descriptor(
            builtin::DESIRED_GITOPS,
            "1",
            "Run the local GitOps desired-state loop.",
            CapabilityRequirements {
                network: true,
                ..Default::default()
            },
            limits(Some(1), None, Some(600), None),
            &["events"],
            &["event"],
            "desired-gitops.schema.json",
            "desired-gitops-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_SERVE,
            "1",
            "Serve a local content-addressed cache (opt-in HTTP binary cache and peer allowlists).",
            CapabilityRequirements {
                nix: true,
                network: true,
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(8), Some(8 * 1024 * 1024 * 1024), None, None),
            &[],
            &[],
            "cache-serve.schema.json",
            "cache-serve-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_STATUS,
            "1",
            "Report namespace cache status, quotas and usage metrics.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(8), None, Some(30), None),
            &[],
            &[],
            "cache-status.schema.json",
            "cache-status-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_PUSH,
            "1",
            "Push and sign Nix closures into the local cache engine.",
            CapabilityRequirements {
                nix: true,
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(4), Some(8 * 1024 * 1024 * 1024), Some(3600), None),
            &[],
            &[],
            "cache-push.schema.json",
            "cache-push-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_VERIFY,
            "1",
            "Verify cache manifests, chunks and HTTP variants.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(2), None, Some(3600), None),
            &[],
            &[],
            "cache-verify.schema.json",
            "cache-verify-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_GC,
            "1",
            "Plan and execute closure-aware cache garbage collection.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(2), None, Some(3600), None),
            &[],
            &[],
            "cache-gc.schema.json",
            "cache-gc-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_PIN,
            "1",
            "Create cache retention pins/leases.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(8), None, Some(30), None),
            &[],
            &[],
            "cache-pin.schema.json",
            "cache-pin-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_UNPIN,
            "1",
            "Remove cache retention pins/leases.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(8), None, Some(30), None),
            &[],
            &[],
            "cache-unpin.schema.json",
            "cache-unpin-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_EXPORT,
            "1",
            "Export namespace cache metadata and objects.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(2), None, Some(3600), None),
            &[],
            &[],
            "cache-export.schema.json",
            "cache-export-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_DELETE,
            "1",
            "Delete cache paths or namespaces with tombstones.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(2), None, Some(3600), None),
            &[],
            &[],
            "cache-delete.schema.json",
            "cache-delete-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_REBUILD,
            "1",
            "Rebuild the embedded cache metadata index from storage.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(1), None, Some(3600), None),
            &[],
            &[],
            "cache-rebuild.schema.json",
            "cache-rebuild-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_FETCH,
            "1",
            "Fetch and verify a cached store-path closure over authorized peers or explicit upstream HTTP caches.",
            CapabilityRequirements {
                nix: true,
                network: true,
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(4), Some(8 * 1024 * 1024 * 1024), Some(3600), None),
            &["progress"],
            &["operation_progress"],
            "cache-fetch.schema.json",
            "cache-fetch-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_PEERS,
            "1",
            "List configured cache peers, explicit namespace grants and TTL-bound availability hints.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(8), None, Some(30), None),
            &[],
            &[],
            "cache-peers.schema.json",
            "cache-peers-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_PEER,
            "1",
            "Serve authorized peers from an optional bounded, evictable Tier 1b content cache with a hard quota and no pins.",
            CapabilityRequirements {
                network: true,
                transports: vec!["iroh".to_string()],
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(8), Some(8 * 1024 * 1024 * 1024), Some(3600), None),
            &[],
            &[],
            "cache-peer.schema.json",
            "cache-peer-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_PREFETCH,
            "1",
            "Explicitly prefetch closures into a configured store or Tier 1b peer cache under policy, audit and events.",
            CapabilityRequirements {
                nix: true,
                network: true,
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(4), Some(8 * 1024 * 1024 * 1024), Some(3600), None),
            &["progress"],
            &["operation_progress"],
            "cache-prefetch.schema.json",
            "cache-prefetch-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_KEYS,
            "1",
            "Administer cache signing-key rotation overlap, retirement and revocation.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(1), None, Some(60), None),
            &[],
            &[],
            "cache-keys.schema.json",
            "cache-keys-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_SCRUB,
            "1",
            "Scrub cache manifests, chunks, variants and object/index consistency.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(1), None, Some(3600), None),
            &[],
            &[],
            "cache-scrub.schema.json",
            "cache-scrub-result.schema.json",
        ),
        descriptor(
            builtin::CACHE_REPAIR,
            "1",
            "Repair/quarantine corrupt cache objects and mark affected paths unavailable.",
            CapabilityRequirements {
                features: vec!["cache".to_string()],
                ..Default::default()
            },
            limits(Some(1), None, Some(3600), None),
            &[],
            &[],
            "cache-repair.schema.json",
            "cache-repair-result.schema.json",
        ),
    ];
    descriptors.sort_by(|left, right| left.id.cmp(&right.id));
    descriptors
}

fn limits(
    max_concurrency: Option<u32>,
    max_blob_bytes: Option<u64>,
    operation_timeout_secs: Option<u64>,
    idle_timeout_secs: Option<u64>,
) -> CapabilityLimits {
    CapabilityLimits {
        max_concurrency,
        max_blob_bytes,
        operation_timeout_secs,
        idle_timeout_secs,
    }
}

#[allow(clippy::too_many_arguments)]
fn descriptor(
    id: &str,
    version: &str,
    description: &str,
    requirements: CapabilityRequirements,
    limits: CapabilityLimits,
    streams: &[&str],
    events: &[&str],
    input_schema: &str,
    output_schema: &str,
) -> CapabilityDescriptor {
    CapabilityDescriptor {
        id: NodeCapabilityId::new(id).expect("built-in capability id is valid"),
        version: version.to_string(),
        protocol_features: Vec::new(),
        description: description.to_string(),
        requirements,
        limits,
        streams: streams.iter().map(|value| (*value).to_string()).collect(),
        events: events.iter().map(|value| (*value).to_string()).collect(),
        input_schema: Some(input_schema.to_string()),
        output_schema: Some(output_schema.to_string()),
        stability: CapabilityStability::Stable,
        metadata: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> CapabilityEnvironment {
        let mut transports = BTreeSet::new();
        transports.insert("iroh".to_string());
        transports.insert("tls".to_string());
        let mut provider_binaries = BTreeSet::new();
        provider_binaries.insert("cloudflare".to_string());
        let mut provider_versions = BTreeMap::new();
        provider_versions.insert("cloudflare".to_string(), "0.1.0".to_string());
        CapabilityEnvironment {
            nix: true,
            systemd: true,
            root: true,
            network: true,
            arch: "x86_64".to_string(),
            provider_binaries,
            provider_versions,
            transports,
            features: BTreeSet::new(),
            policy_allowed: None,
        }
    }

    #[test]
    fn capability_ids_validate_namespaced_syntax() {
        for valid in [
            "exec.eval",
            "provider.run.cloudflare",
            "store.pull",
            "transport.tls",
            "exec-2.build_v1",
        ] {
            let id = NodeCapabilityId::parse(valid).unwrap();
            assert_eq!(id.as_str(), valid);
            assert_eq!(id.to_string(), valid);
        }
        for invalid in [
            "",
            "exec",
            ".exec",
            "exec.",
            "exec..build",
            "Exec.Build",
            "exec build",
            "exec/b",
            "exec.ü",
            &format!("exec.{}", "a".repeat(MAX_CAPABILITY_ID_LEN)),
        ] {
            assert!(
                NodeCapabilityId::parse(invalid).is_err(),
                "expected invalid capability id: {invalid:?}"
            );
        }
    }

    #[test]
    fn capability_id_serde_rejects_invalid_values() {
        let id: NodeCapabilityId = serde_json::from_str("\"exec.eval\"").unwrap();
        assert_eq!(id.as_str(), "exec.eval");
        assert!(serde_json::from_str::<NodeCapabilityId>("\"exec\"").is_err());
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"exec.eval\"");
    }

    #[test]
    fn builtin_registry_contains_all_brief_capabilities_and_validates() {
        let registry = NodeCapabilitySet::builtin();
        registry.validate().unwrap();
        let ids: BTreeSet<String> = registry.ids().into_iter().map(|id| id.0).collect();
        for expected in [
            builtin::EXEC_EVAL,
            builtin::EXEC_BUILD,
            builtin::EXEC_ACTIVATE,
            builtin::EXEC_ROLLBACK,
            builtin::EXEC_HEALTH,
            builtin::EXEC_PROBE,
            builtin::EXEC_STATUS,
            builtin::EXEC_EVENTS,
            builtin::EXEC_LOGS,
            builtin::EXEC_COMMAND,
            builtin::STORE_PULL,
            builtin::STORE_PUSH,
            builtin::STORE_SERVE,
            builtin::GIT_SYNC,
            builtin::SOURCE_IMPORT,
            builtin::PROVIDER_RUN,
            builtin::COORDINATE_PLAN,
            builtin::COORDINATE_APPLY,
            builtin::COORDINATE_SYNC,
            builtin::COORDINATE_PROVIDER,
            builtin::PEER_CONNECT,
            builtin::TRANSPORT_TLS,
            builtin::TRANSPORT_IROH,
            builtin::SIGN_AUDIT,
            builtin::APPROVALS_MEDIATE,
            builtin::DESIRED_GITOPS,
            builtin::CACHE_SERVE,
        ] {
            assert!(ids.contains(expected), "missing built-in {expected}");
        }
        assert_eq!(ids.len(), registry.ids().len());
    }

    #[test]
    fn effective_capabilities_are_configured_intersection_preconditions() {
        let registry = NodeCapabilitySet::builtin();
        let configured = vec![
            NodeCapabilityId::parse(builtin::EXEC_BUILD).unwrap(),
            NodeCapabilityId::parse(builtin::EXEC_EVAL).unwrap(),
            NodeCapabilityId::parse(builtin::EXEC_BUILD).unwrap(),
            NodeCapabilityId::parse(builtin::TRANSPORT_IROH).unwrap(),
            NodeCapabilityId::parse("provider.run.cloudflare").unwrap(),
        ];
        let effective = registry.effective_capabilities(&configured, &env());
        let ids: Vec<&str> = effective.iter().map(|entry| entry.id.as_str()).collect();
        // Sorted, deduplicated; unknown plugin capability is ignored.
        assert_eq!(ids, vec!["exec.build", "exec.eval", "transport.iroh"]);
        let build = effective
            .iter()
            .find(|entry| entry.id.as_str() == "exec.build")
            .unwrap();
        assert_eq!(build.version, "1");
        assert!(build.preconditions.contains(&"nix".to_string()));
        assert!(build.preconditions.contains(&"network".to_string()));
    }

    #[test]
    fn missing_preconditions_remove_capabilities() {
        let registry = NodeCapabilitySet::builtin();
        let configured = vec![
            NodeCapabilityId::parse(builtin::EXEC_ACTIVATE).unwrap(),
            NodeCapabilityId::parse(builtin::EXEC_EVAL).unwrap(),
            NodeCapabilityId::parse(builtin::EXEC_STATUS).unwrap(),
            NodeCapabilityId::parse(builtin::TRANSPORT_IROH).unwrap(),
        ];
        let mut environment = env();
        environment.nix = false;
        environment.systemd = false;
        environment.root = false;
        environment.transports.clear();
        let effective = registry.effective_capabilities(&configured, &environment);
        let ids: Vec<&str> = effective.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["exec.status"]);
        let status = registry
            .get(&NodeCapabilityId::parse(builtin::EXEC_STATUS).unwrap())
            .unwrap();
        assert_eq!(
            status.unmet_preconditions(&environment),
            Vec::<String>::new()
        );
        let eval = registry
            .get(&NodeCapabilityId::parse(builtin::EXEC_EVAL).unwrap())
            .unwrap();
        assert_eq!(eval.unmet_preconditions(&environment), vec!["nix"]);
        let activate = registry
            .get(&NodeCapabilityId::parse(builtin::EXEC_ACTIVATE).unwrap())
            .unwrap();
        assert_eq!(
            activate.unmet_preconditions(&environment),
            vec!["nix", "systemd", "root"]
        );
    }

    #[test]
    fn policy_can_restrict_capability_existence() {
        let registry = NodeCapabilitySet::builtin();
        let configured = vec![
            NodeCapabilityId::parse(builtin::EXEC_EVAL).unwrap(),
            NodeCapabilityId::parse(builtin::EXEC_STATUS).unwrap(),
        ];
        let mut environment = env();
        let mut allowed = BTreeSet::new();
        allowed.insert(NodeCapabilityId::parse(builtin::EXEC_STATUS).unwrap());
        environment.policy_allowed = Some(allowed);
        let effective = registry.effective_capabilities(&configured, &environment);
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].id.as_str(), "exec.status");
    }

    #[test]
    fn architecture_and_provider_preconditions_are_checked() {
        let plugin = CapabilityDescriptor {
            id: NodeCapabilityId::parse("provider.run.cloudflare").unwrap(),
            version: "0.1.0".to_string(),
            protocol_features: vec!["v1".to_string()],
            description: "Cloudflare provider runner.".to_string(),
            requirements: CapabilityRequirements {
                provider_binary: Some("cloudflare".to_string()),
                provider_plugin_version: Some("0.1.0".to_string()),
                architectures: vec!["x86_64".to_string()],
                ..Default::default()
            },
            limits: CapabilityLimits::default(),
            streams: Vec::new(),
            events: Vec::new(),
            input_schema: None,
            output_schema: None,
            stability: CapabilityStability::Experimental,
            metadata: BTreeMap::new(),
        };
        let registry = NodeCapabilitySet::with_plugins([plugin]).unwrap();
        let configured = vec![NodeCapabilityId::parse("provider.run.cloudflare").unwrap()];
        let mut environment = env();
        let effective = registry.effective_capabilities(&configured, &environment);
        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].stability, CapabilityStability::Experimental);
        assert!(effective[0]
            .preconditions
            .contains(&"provider_binary:cloudflare".to_string()));

        environment.arch = "aarch64".to_string();
        assert!(registry
            .effective_capabilities(&configured, &environment)
            .is_empty());

        environment.arch = "x86_64".to_string();
        environment
            .provider_versions
            .insert("cloudflare".to_string(), "0.2.0".to_string());
        assert!(registry
            .effective_capabilities(&configured, &environment)
            .is_empty());

        environment.provider_versions.remove("cloudflare");
        assert!(registry
            .effective_capabilities(&configured, &environment)
            .is_empty());
    }

    #[test]
    fn plugin_registration_rejects_shadowing_duplicates_and_invalid_descriptors() {
        let registry = NodeCapabilitySet::builtin();
        let shadow = registry
            .get(&NodeCapabilityId::parse(builtin::EXEC_EVAL).unwrap())
            .unwrap()
            .clone();
        let mut set = NodeCapabilitySet::builtin();
        assert!(set.register_plugin(shadow).is_err());

        let mut plugin = CapabilityDescriptor {
            id: NodeCapabilityId::parse("provider.run.example").unwrap(),
            version: "1".to_string(),
            protocol_features: Vec::new(),
            description: "Example provider.".to_string(),
            requirements: CapabilityRequirements::default(),
            limits: CapabilityLimits::default(),
            streams: Vec::new(),
            events: Vec::new(),
            input_schema: None,
            output_schema: None,
            stability: CapabilityStability::Stable,
            metadata: BTreeMap::new(),
        };
        set.register_plugin(plugin.clone()).unwrap();
        assert!(set.register_plugin(plugin.clone()).is_err());

        plugin.id = NodeCapabilityId::parse("provider.run.other").unwrap();
        plugin.version = " ".to_string();
        assert!(set.register_plugin(plugin).is_err());
    }

    #[test]
    fn unknown_configured_capabilities_are_reported_and_not_effective() {
        let registry = NodeCapabilitySet::builtin();
        let unknown = NodeCapabilityId::parse("provider.run.unknown").unwrap();
        let configured = vec![unknown.clone()];
        assert_eq!(registry.unknown_configured(&configured), vec![unknown]);
        assert!(registry
            .effective_capabilities(&configured, &env())
            .is_empty());
    }

    #[test]
    fn node_descriptor_round_trips_and_has_no_secret_fields() {
        let registry = NodeCapabilitySet::builtin();
        let configured = vec![NodeCapabilityId::parse(builtin::EXEC_STATUS).unwrap()];
        let descriptor = NodeDescriptor {
            node_id: "node-placeholder".to_string(),
            tenant: Some("acme".to_string()),
            trust_domain: Some("default".to_string()),
            labels: BTreeMap::from([("region".to_string(), "eu".to_string())]),
            tags: vec!["prod".to_string()],
            roles: vec!["coordinator".to_string()],
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_versions: vec!["nod-node/1".to_string()],
            capabilities: registry.effective_capabilities(&configured, &env()),
            limits: NodeLimits {
                max_connections: Some(16),
                max_streams: Some(64),
            },
            transports: Vec::new(),
        };
        assert!(descriptor.has_capability(&NodeCapabilityId::parse("exec.status").unwrap()));
        let json = serde_json::to_value(&descriptor).unwrap();
        for forbidden in ["key", "secret", "token", "password"] {
            assert!(
                !json.to_string().to_lowercase().contains(forbidden),
                "descriptor unexpectedly contains {forbidden}"
            );
        }
        let parsed: NodeDescriptor = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, descriptor);
        let schema = serde_json::to_value(schemars::schema_for!(NodeDescriptor)).unwrap();
        assert!(schema.to_string().contains("capabilities"));
    }
}
