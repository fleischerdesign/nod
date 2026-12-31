//! Coordinator worker: node registry/presence, desired-state offline queue,
//! authority leases, fleet capability routing, audit collection and
//! artifact/secret port hooks.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::Duration as ChronoDuration;
use nod_application::coordinator::CoordinatorControlPort;
use nod_application::execution::ExecutionRouter;
use nod_application::remote_security::AuditForwardService;
use nod_domain::artifact::ArtifactHash;
use nod_domain::cache::model::CacheNamespace;
use nod_domain::cache::peer::CacheAvailabilityRecord;
use nod_domain::canonical::canonicalize_value;
use nod_domain::capability::{EffectiveCapability, NodeCapabilityId};
use nod_domain::coordinator::{
    CoordinatorAuditSummary, CoordinatorLeaseRecord, CoordinatorLeaseState, CoordinatorNodeRecord,
    CoordinatorQueueEntry, CoordinatorQueueState, CoordinatorSnapshot,
    COORDINATOR_AVAILABILITY_MAX_ENTRIES, COORDINATOR_AVAILABILITY_MAX_TTL_SECS,
    COORDINATOR_SNAPSHOT_VERSION,
};
use nod_domain::errors::NodError;
use nod_domain::host::{HostEntity, NodePeer};
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::node_config::CoordinatorEnrollmentConfig;
use nod_domain::ports::artifact::ArtifactCachePort;
use nod_domain::ports::cache_peer::CacheAvailabilityHintPort;
use nod_domain::ports::capability_executor::{
    CapabilityProgressCallback, CapabilityRequest, RemoteNodePort,
};
use nod_domain::ports::coordinator::CoordinatorSnapshotStorePort;
use nod_domain::ports::secret::SecretPort;
use nod_domain::secret::{RekeyOptions, RekeyReport, SecretCheckReport};
use nod_domain::time::Timestamp;
use nod_domain::trust::{ApprovalAssertion, DelegationGrant, Principal, TrustError};
use nod_infrastructure::crypto::random_nonce;
use nod_protocol::messages::{
    AuditAck, AuditForward, DesiredStateAck, DesiredStateUpdate, Heartbeat, LeaseRenew,
    LeaseRevoke, Presence,
};
use sha2::{Digest, Sha256};

/// Configuration for one coordinator worker identity and policy.
#[derive(Clone)]
pub struct CoordinatorWorkerConfig {
    /// Coordinator signing keypair / node identity.
    pub keypair: Arc<NodeKeypair>,
    /// Tenant binding; registered nodes must match.
    pub tenant: Option<String>,
    /// Trust-domain binding; registered nodes must match.
    pub trust_domain: Option<String>,
    /// Actor chain attached to fleet capability requests.
    pub actor_chain: Vec<Principal>,
    /// Presence timeout before a node is marked offline.
    pub heartbeat_timeout_secs: u64,
    /// Desired-state update validity window.
    pub desired_state_ttl_secs: u64,
    /// Default lease lifetime.
    pub lease_ttl_secs: u64,
    /// Retry backoff base for queued desired state.
    pub retry_backoff_secs: u64,
    /// Maximum delivery attempts before a queued update fails.
    pub max_attempts: u32,
    /// Default authority epoch.
    pub default_authority_epoch: u64,
    /// Coordinator remote-enrollment settings (disabled when unset).
    pub enrollment: Option<CoordinatorEnrollmentConfig>,
}

impl std::fmt::Debug for CoordinatorWorkerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordinatorWorkerConfig")
            .field("node_id", &self.keypair.node_id())
            .field("tenant", &self.tenant)
            .field("trust_domain", &self.trust_domain)
            .finish_non_exhaustive()
    }
}

impl CoordinatorWorkerConfig {
    /// Builds a default worker config for `keypair` bound to a tenant/domain.
    pub fn new(
        keypair: Arc<NodeKeypair>,
        tenant: Option<String>,
        trust_domain: Option<String>,
    ) -> Self {
        let actor_chain = vec![Principal::node(keypair.node_id(), tenant.clone())];
        Self {
            keypair,
            tenant,
            trust_domain,
            actor_chain,
            heartbeat_timeout_secs: 90,
            desired_state_ttl_secs: 3600,
            lease_ttl_secs: 60,
            retry_backoff_secs: 5,
            max_attempts: 8,
            default_authority_epoch: 1,
            enrollment: None,
        }
    }

    /// Sets the coordinator enrollment settings.
    pub fn with_enrollment_config(
        mut self,
        enrollment: Option<CoordinatorEnrollmentConfig>,
    ) -> Self {
        self.enrollment = enrollment;
        self
    }

    /// Sets the actor chain attached to fleet requests.
    pub fn with_actor_chain(mut self, actor_chain: Vec<Principal>) -> Self {
        if !actor_chain.is_empty() {
            self.actor_chain = actor_chain;
        }
        self
    }
}

/// Optional artifact and secret ports used by the coordinator worker.
#[derive(Clone, Default)]
pub struct CoordinatorPorts {
    /// Coordinator artifact cache port (test adapter or future control plane).
    pub artifacts: Option<Arc<dyn ArtifactCachePort>>,
    /// Coordinator secret port (test adapter or future secret vault adapter).
    pub secrets: Option<Arc<dyn SecretPort>>,
}

impl std::fmt::Debug for CoordinatorPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordinatorPorts")
            .field("artifacts", &self.artifacts.is_some())
            .field("secrets", &self.secrets.is_some())
            .finish()
    }
}

/// Node registration metadata supplied before presence is known.
#[derive(Debug, Clone)]
pub struct CoordinatorNodeRegistration {
    /// Node identity.
    pub node_id: NodeId,
    /// Logical name.
    pub name: String,
    /// Iroh endpoint ticket / address.
    pub endpoint: String,
    /// Tenant binding.
    pub tenant: Option<String>,
    /// Trust-domain binding.
    pub trust_domain: Option<String>,
    /// Advertised capabilities, when already known.
    pub capabilities: Vec<EffectiveCapability>,
    /// Labels.
    pub labels: BTreeMap<String, String>,
    /// Tags.
    pub tags: Vec<String>,
    /// Roles.
    pub roles: Vec<String>,
}

impl CoordinatorNodeRegistration {
    /// Builds a minimal registration with empty metadata.
    pub fn new(
        node_id: NodeId,
        name: impl Into<String>,
        endpoint: impl Into<String>,
        tenant: Option<String>,
        trust_domain: Option<String>,
    ) -> Self {
        Self {
            node_id,
            name: name.into(),
            endpoint: endpoint.into(),
            tenant,
            trust_domain,
            capabilities: Vec::new(),
            labels: BTreeMap::new(),
            tags: Vec::new(),
            roles: Vec::new(),
        }
    }
}

#[derive(Default)]
struct CoordinatorState {
    nodes: BTreeMap<NodeId, CoordinatorNodeRecord>,
    queue: BTreeMap<(NodeId, u64), CoordinatorQueueEntry>,
    leases: BTreeMap<(NodeId, String), CoordinatorLeaseRecord>,
    audit: CoordinatorAuditSummary,
    cache_availability: Vec<CacheAvailabilityRecord>,
}

fn availability_key(
    record: &CacheAvailabilityRecord,
) -> (
    NodeId,
    String,
    Option<String>,
    nod_domain::cache::peer::CacheTier,
    ArtifactHash,
) {
    (
        record.node_id,
        record.namespace.as_str().to_string(),
        record.store_path.clone(),
        record.tier,
        record.manifest_hash,
    )
}

fn sorted_availability(
    records: &[CacheAvailabilityRecord],
    namespace: Option<&CacheNamespace>,
    now: Timestamp,
) -> Vec<CacheAvailabilityRecord> {
    let mut out: Vec<CacheAvailabilityRecord> = records
        .iter()
        .filter(|record| now < record.expires_at)
        .filter(|record| namespace.is_none_or(|namespace| &record.namespace == namespace))
        .cloned()
        .collect();
    out.sort_by(|left, right| {
        left.namespace
            .cmp(&right.namespace)
            .then_with(|| left.store_path.cmp(&right.store_path))
            .then_with(|| left.tier.cmp(&right.tier))
            .then_with(|| left.node_id.cmp(&right.node_id))
            .then_with(|| left.manifest_hash.cmp(&right.manifest_hash))
            .then_with(|| left.expires_at.cmp(&right.expires_at))
    });
    out
}

/// Coordinator worker/library used by tests, the CLI and future platform workers.
pub struct CoordinatorWorker {
    config: CoordinatorWorkerConfig,
    state: Mutex<CoordinatorState>,
    remote: Arc<dyn RemoteNodePort>,
    control: Arc<dyn CoordinatorControlPort>,
    router: Arc<ExecutionRouter>,
    snapshot_store: Option<Arc<dyn CoordinatorSnapshotStorePort>>,
    ports: CoordinatorPorts,
    audit_collector: Arc<AuditForwardService>,
    enrollment_service: Option<Arc<nod_application::enrollment::EnrollmentService>>,
}

impl std::fmt::Debug for CoordinatorWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordinatorWorker")
            .field("coordinator_node_id", &self.config.keypair.node_id())
            .field("tenant", &self.config.tenant)
            .field("trust_domain", &self.config.trust_domain)
            .finish_non_exhaustive()
    }
}

impl CoordinatorWorker {
    /// Builds a coordinator worker over remote node transport, signed control
    /// transport and the shared capability execution router.
    pub fn new(
        config: CoordinatorWorkerConfig,
        remote: Arc<dyn RemoteNodePort>,
        control: Arc<dyn CoordinatorControlPort>,
        router: Arc<ExecutionRouter>,
    ) -> Self {
        let audit_collector = Arc::new(AuditForwardService::new(config.keypair.clone(), 4096));
        Self {
            config,
            state: Mutex::new(CoordinatorState::default()),
            remote,
            control,
            router,
            snapshot_store: None,
            ports: CoordinatorPorts::default(),
            audit_collector,
            enrollment_service: None,
        }
    }

    /// Binds the coordinator enrollment service exposed to embeddings and the
    /// test harness.
    pub fn with_enrollment(
        mut self,
        service: Option<Arc<nod_application::enrollment::EnrollmentService>>,
    ) -> Self {
        self.enrollment_service = service;
        self
    }

    /// The bound coordinator enrollment service, when configured.
    pub fn enrollment_service(
        &self,
    ) -> Option<Arc<nod_application::enrollment::EnrollmentService>> {
        self.enrollment_service.clone()
    }

    /// Binds a coordinator snapshot store for status persistence.
    pub fn with_snapshot_store(
        mut self,
        store: Option<Arc<dyn CoordinatorSnapshotStorePort>>,
    ) -> Self {
        self.snapshot_store = store;
        self
    }

    /// Binds artifact/secret test or production ports.
    pub fn with_ports(mut self, ports: CoordinatorPorts) -> Self {
        self.ports = ports;
        self
    }

    /// Coordinator node id.
    pub fn coordinator_node_id(&self) -> NodeId {
        self.config.keypair.node_id()
    }

    /// Shared audit collector used by the coordinator gateway server.
    pub fn audit_collector(&self) -> Arc<AuditForwardService> {
        self.audit_collector.clone()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CoordinatorState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn validate_binding(
        &self,
        tenant: Option<&str>,
        trust_domain: Option<&str>,
    ) -> Result<(), NodError> {
        if tenant != self.config.tenant.as_deref() {
            return Err(NodError::from(TrustError::WrongTenant));
        }
        if trust_domain != self.config.trust_domain.as_deref() {
            return Err(NodError::from(TrustError::WrongTrustDomain));
        }
        Ok(())
    }

    fn snapshot_locked(
        &self,
        state: &CoordinatorState,
        generated_at: Timestamp,
    ) -> CoordinatorSnapshot {
        let last_sequence_by_node = self
            .audit_collector
            .received_sequences()
            .into_iter()
            .map(|(node_id, sequence)| (node_id.to_hex(), sequence))
            .collect();
        let audit = CoordinatorAuditSummary {
            collected_batches: self.audit_collector.accepted_batches(),
            collected_records: self.audit_collector.collected_entries().len() as u64,
            last_sequence_by_node,
            last_error: state.audit.last_error.clone(),
        };
        CoordinatorSnapshot {
            schema_version: COORDINATOR_SNAPSHOT_VERSION,
            coordinator_node_id: self.config.keypair.node_id(),
            tenant: self.config.tenant.clone(),
            trust_domain: self.config.trust_domain.clone(),
            generated_at,
            nodes: state.nodes.values().cloned().collect(),
            queue: state.queue.values().cloned().collect(),
            leases: state.leases.values().cloned().collect(),
            audit,
            cache_availability: sorted_availability(&state.cache_availability, None, generated_at),
        }
    }

    /// Builds a current snapshot from worker state.
    pub fn snapshot(&self) -> CoordinatorSnapshot {
        let state = self.lock_state();
        self.snapshot_locked(&state, nod_domain::time::now())
    }

    /// Persists the current snapshot when a store is configured.
    pub fn persist_snapshot(&self) -> Result<(), NodError> {
        let Some(store) = &self.snapshot_store else {
            return Ok(());
        };
        let snapshot = self.snapshot();
        store.save(&snapshot)
    }

    /// Registers or updates a node's static metadata and endpoint.
    pub fn register_node(
        &self,
        registration: CoordinatorNodeRegistration,
    ) -> Result<CoordinatorNodeRecord, NodError> {
        if registration.name.trim().is_empty() {
            return Err(NodError::config("coordinator node name must not be empty"));
        }
        if registration.endpoint.trim().is_empty() {
            return Err(NodError::config(
                "coordinator node endpoint must not be empty",
            ));
        }
        self.validate_binding(
            registration.tenant.as_deref(),
            registration.trust_domain.as_deref(),
        )?;
        let record = {
            let mut state = self.lock_state();
            let existing = state.nodes.get(&registration.node_id).cloned();
            let record = CoordinatorNodeRecord {
                node_id: registration.node_id,
                name: registration.name,
                tenant: registration.tenant,
                trust_domain: registration.trust_domain,
                endpoint: registration.endpoint,
                online: existing.as_ref().is_some_and(|node| node.online),
                last_seen: existing.as_ref().and_then(|node| node.last_seen),
                last_heartbeat_sequence: existing
                    .as_ref()
                    .map_or(0, |node| node.last_heartbeat_sequence),
                labels: registration.labels,
                tags: registration.tags,
                roles: registration.roles,
                capabilities: registration.capabilities,
                last_desired_version: existing.as_ref().and_then(|node| node.last_desired_version),
                last_applied_revision: existing
                    .as_ref()
                    .and_then(|node| node.last_applied_revision.clone()),
                last_error: existing.as_ref().and_then(|node| node.last_error.clone()),
            };
            state.nodes.insert(record.node_id, record.clone());
            record
        };
        self.persist_snapshot()?;
        Ok(record)
    }

    /// Updates a registered node endpoint (for example after reconnect).
    pub fn update_node_endpoint(
        &self,
        node_id: NodeId,
        endpoint: impl Into<String>,
    ) -> Result<CoordinatorNodeRecord, NodError> {
        let endpoint = endpoint.into();
        if endpoint.trim().is_empty() {
            return Err(NodError::config(
                "coordinator node endpoint must not be empty",
            ));
        }
        let record = {
            let mut state = self.lock_state();
            let node = state
                .nodes
                .get_mut(&node_id)
                .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
            node.endpoint = endpoint;
            node.clone()
        };
        self.persist_snapshot()?;
        Ok(record)
    }

    /// Looks up one registered node.
    pub fn node(&self, node_id: &NodeId) -> Option<CoordinatorNodeRecord> {
        self.lock_state().nodes.get(node_id).cloned()
    }

    fn node_peer(&self, node: &CoordinatorNodeRecord) -> NodePeer {
        NodePeer {
            host: node.name.clone(),
            node_id: Some(node.node_id),
            endpoint: Some(node.endpoint.clone()),
            expected_capabilities: node.capabilities.iter().map(|cap| cap.id.clone()).collect(),
        }
    }

    /// Records one heartbeat for a registered node.
    pub fn record_heartbeat(
        &self,
        heartbeat: &Heartbeat,
        now: Timestamp,
    ) -> Result<CoordinatorNodeRecord, NodError> {
        let record = {
            let mut state = self.lock_state();
            let node = state
                .nodes
                .get_mut(&heartbeat.node_id)
                .ok_or_else(|| NodError::not_found(heartbeat.node_id.to_hex()))?;
            if heartbeat.sequence <= node.last_heartbeat_sequence
                && node.last_heartbeat_sequence > 0
            {
                return Err(NodError::conflict(format!(
                    "stale heartbeat sequence {} (last {}) for node {}",
                    heartbeat.sequence, node.last_heartbeat_sequence, heartbeat.node_id
                )));
            }
            node.last_heartbeat_sequence = heartbeat.sequence;
            node.online = true;
            node.last_seen = Some(now);
            node.last_error = None;
            node.clone()
        };
        self.persist_snapshot()?;
        Ok(record)
    }

    /// Records one presence announcement for a registered node.
    pub fn record_presence(
        &self,
        presence: &Presence,
        now: Timestamp,
    ) -> Result<CoordinatorNodeRecord, NodError> {
        let record = {
            let mut state = self.lock_state();
            let node = state
                .nodes
                .get_mut(&presence.node_id)
                .ok_or_else(|| NodError::not_found(presence.node_id.to_hex()))?;
            self.validate_binding(presence.tenant.as_deref(), node.trust_domain.as_deref())?;
            node.online = presence.online;
            if presence.online {
                node.last_seen = Some(now);
                node.last_error = None;
            }
            let record = node.clone();
            if !presence.online {
                state
                    .cache_availability
                    .retain(|record| record.node_id != presence.node_id);
            }
            record
        };
        self.persist_snapshot()?;
        Ok(record)
    }

    /// Connects to a node, validates its descriptor/tenant and updates presence.
    pub async fn refresh_node(
        &self,
        node_id: NodeId,
        now: Timestamp,
    ) -> Result<CoordinatorNodeRecord, NodError> {
        let node = self
            .node(&node_id)
            .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
        let peer = self.node_peer(&node);
        let descriptor = match self.remote.descriptor(&peer).await {
            Ok(descriptor) => descriptor,
            Err(error) => {
                self.mark_offline(node_id, Some(error.to_string()), now)?;
                return Err(error);
            }
        };
        if let Ok(descriptor_id) = NodeId::parse_hex(&descriptor.node_id) {
            if descriptor_id != node_id {
                let error = NodError::refused(format!(
                    "node descriptor id {} does not match registered node {}",
                    descriptor.node_id, node_id
                ));
                self.mark_offline(node_id, Some(error.to_string()), now)?;
                return Err(error);
            }
        }
        if let Err(error) = self.validate_binding(
            descriptor.tenant.as_deref(),
            descriptor.trust_domain.as_deref(),
        ) {
            self.mark_offline(node_id, Some(error.to_string()), now)?;
            return Err(error);
        }
        let record = {
            let mut state = self.lock_state();
            let node = state
                .nodes
                .get_mut(&node_id)
                .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
            node.capabilities = descriptor.capabilities;
            node.labels = descriptor.labels;
            node.tags = descriptor.tags;
            node.roles = descriptor.roles;
            node.online = true;
            node.last_seen = Some(now);
            node.last_error = None;
            node.clone()
        };
        self.persist_snapshot()?;
        Ok(record)
    }

    /// Marks one node offline.
    pub fn mark_offline(
        &self,
        node_id: NodeId,
        error: Option<String>,
        _now: Timestamp,
    ) -> Result<(), NodError> {
        {
            let mut state = self.lock_state();
            let node = state
                .nodes
                .get_mut(&node_id)
                .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
            node.online = false;
            node.last_error = error;
            state
                .cache_availability
                .retain(|record| record.node_id != node_id);
        }
        self.persist_snapshot()?;
        Ok(())
    }

    /// Marks nodes offline whose last presence is older than the configured timeout.
    pub fn expire_presence(&self, now: Timestamp) -> Result<usize, NodError> {
        let timeout = self.config.heartbeat_timeout_secs as i64;
        let mut changed = 0;
        {
            let mut state = self.lock_state();
            let mut stale_nodes = Vec::new();
            for node in state.nodes.values_mut() {
                if !node.online {
                    continue;
                }
                let stale = node
                    .last_seen
                    .is_some_and(|last| (now - last).num_seconds() > timeout);
                if stale {
                    node.online = false;
                    node.last_error = Some("presence timeout".into());
                    stale_nodes.push(node.node_id);
                    changed += 1;
                }
            }
            if !stale_nodes.is_empty() {
                state
                    .cache_availability
                    .retain(|record| !stale_nodes.contains(&record.node_id));
            }
            let before = state.cache_availability.len();
            state
                .cache_availability
                .retain(|record| now < record.expires_at);
            if before != state.cache_availability.len() {
                changed += 1;
            }
        }
        if changed > 0 {
            self.persist_snapshot()?;
        }
        Ok(changed)
    }

    /// Records a TTL-bound cache availability hint for an online registered
    /// node. Expired hints are rejected; future-clock hints are clamped to the
    /// coordinator maximum TTL (fail-closed), and the table is bounded.
    pub fn record_cache_availability(
        &self,
        mut record: CacheAvailabilityRecord,
        now: Timestamp,
    ) -> Result<CacheAvailabilityRecord, NodError> {
        record
            .validate()
            .map_err(|error| NodError::artifact("cache.availability.invalid", error.to_string()))?;
        if record.is_expired(now) {
            return Err(NodError::config(
                "cache availability hint must not already be expired",
            ));
        }
        let max_expiry =
            now + ChronoDuration::seconds(COORDINATOR_AVAILABILITY_MAX_TTL_SECS as i64);
        if record.expires_at > max_expiry {
            record.expires_at = max_expiry;
        }
        {
            let mut state = self.lock_state();
            let node = state
                .nodes
                .get(&record.node_id)
                .ok_or_else(|| NodError::not_found(record.node_id.to_hex()))?;
            self.validate_binding(node.tenant.as_deref(), node.trust_domain.as_deref())?;
            if !node.online {
                return Err(NodError::unavailable(
                    "cannot record availability for an offline node",
                ));
            }
            let key = availability_key(&record);
            state
                .cache_availability
                .retain(|existing| now < existing.expires_at && availability_key(existing) != key);
            while state.cache_availability.len() >= COORDINATOR_AVAILABILITY_MAX_ENTRIES {
                let Some((index, _)) =
                    state
                        .cache_availability
                        .iter()
                        .enumerate()
                        .min_by(|(_, left), (_, right)| {
                            left.expires_at
                                .cmp(&right.expires_at)
                                .then_with(|| left.node_id.cmp(&right.node_id))
                                .then_with(|| left.manifest_hash.cmp(&right.manifest_hash))
                        })
                else {
                    break;
                };
                state.cache_availability.swap_remove(index);
            }
            state.cache_availability.push(record.clone());
            state.cache_availability = sorted_availability(&state.cache_availability, None, now);
        }
        self.persist_snapshot()?;
        Ok(record)
    }

    /// Lists active (unexpired) cache availability hints, optionally scoped
    /// by namespace. Expired hints are never returned.
    pub fn cache_availability(
        &self,
        namespace: Option<&CacheNamespace>,
        now: Timestamp,
    ) -> Vec<CacheAvailabilityRecord> {
        let state = self.lock_state();
        sorted_availability(&state.cache_availability, namespace, now)
    }

    /// Removes expired hints. Returns how many entries were removed.
    pub fn expire_cache_availability(&self, now: Timestamp) -> Result<usize, NodError> {
        let removed = {
            let mut state = self.lock_state();
            let before = state.cache_availability.len();
            state
                .cache_availability
                .retain(|record| now < record.expires_at);
            before.saturating_sub(state.cache_availability.len())
        };
        if removed > 0 {
            self.persist_snapshot()?;
        }
        Ok(removed)
    }

    fn queue_update_from_entry(entry: &CoordinatorQueueEntry) -> DesiredStateUpdate {
        DesiredStateUpdate {
            version: entry.version,
            authority_epoch: entry.authority_epoch,
            tenant: entry.tenant.clone(),
            trust_domain: entry.trust_domain.clone(),
            revision: entry.revision.clone(),
            desired_state: entry.desired_state.clone(),
            issued_at: entry.issued_at,
            expires_at: entry.expires_at,
            nonce: entry.nonce,
            signer: entry.signer,
            signature: entry.signature,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sign_desired_state(
        &self,
        version: u64,
        authority_epoch: u64,
        tenant: Option<String>,
        trust_domain: Option<String>,
        revision: String,
        desired_state: serde_json::Value,
        now: Timestamp,
    ) -> Result<DesiredStateUpdate, NodError> {
        let mut update = DesiredStateUpdate {
            version,
            authority_epoch,
            tenant,
            trust_domain,
            revision,
            desired_state,
            issued_at: now,
            expires_at: now
                + ChronoDuration::seconds(self.config.desired_state_ttl_secs.max(1) as i64),
            nonce: random_nonce()?,
            signer: self.config.keypair.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        update
            .sign(&self.config.keypair)
            .map_err(|error| NodError::config(error.to_string()))?;
        Ok(update)
    }

    /// Enqueues one versioned desired-state update for a node. Delivery is
    /// attempted separately by [`Self::deliver_pending`].
    pub fn enqueue_desired_state(
        &self,
        node_id: NodeId,
        desired_state: serde_json::Value,
        revision: &str,
        authority_epoch: Option<u64>,
        now: Timestamp,
    ) -> Result<CoordinatorQueueEntry, NodError> {
        if revision.trim().is_empty() || revision.len() > 256 {
            return Err(NodError::config(
                "desired-state revision must be 1..=256 characters",
            ));
        }
        let (node, version, max_epoch) = {
            let state = self.lock_state();
            let node = state
                .nodes
                .get(&node_id)
                .cloned()
                .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
            self.validate_binding(node.tenant.as_deref(), node.trust_domain.as_deref())?;
            let max_version = state
                .queue
                .keys()
                .filter(|(id, _)| *id == node_id)
                .map(|(_, version)| *version)
                .max()
                .unwrap_or(0)
                .max(node.last_desired_version.unwrap_or(0));
            let max_epoch = state
                .queue
                .iter()
                .filter(|((id, _), _)| *id == node_id)
                .map(|(_, entry)| entry.authority_epoch)
                .max()
                .unwrap_or(0);
            (node, max_version.saturating_add(1), max_epoch)
        };
        let epoch = authority_epoch
            .unwrap_or(self.config.default_authority_epoch)
            .max(1);
        if epoch < max_epoch {
            return Err(NodError::policy(
                "authority.stale_epoch",
                format!("desired-state epoch {epoch} is older than accepted epoch {max_epoch}"),
                false,
            ));
        }
        let update = self.sign_desired_state(
            version,
            epoch,
            node.tenant.clone(),
            node.trust_domain.clone(),
            revision.to_string(),
            desired_state,
            now,
        )?;
        let digest = desired_state_digest(&update.desired_state)?;
        let entry = CoordinatorQueueEntry {
            node_id,
            version,
            authority_epoch: epoch,
            tenant: update.tenant.clone(),
            trust_domain: update.trust_domain.clone(),
            revision: update.revision.clone(),
            digest,
            desired_state: update.desired_state.clone(),
            issued_at: update.issued_at,
            expires_at: update.expires_at,
            nonce: update.nonce,
            signer: update.signer,
            signature: update.signature,
            state: CoordinatorQueueState::Pending,
            attempts: 0,
            next_attempt_at: None,
            last_error: None,
            updated_at: now,
        };
        {
            let mut state = self.lock_state();
            state.queue.insert((node_id, version), entry.clone());
        }
        self.persist_snapshot()?;
        Ok(entry)
    }

    /// Enqueues desired state and attempts one delivery pass.
    pub async fn set_desired_state(
        &self,
        node_id: NodeId,
        desired_state: serde_json::Value,
        revision: &str,
        authority_epoch: Option<u64>,
        now: Timestamp,
    ) -> Result<CoordinatorQueueEntry, NodError> {
        let entry =
            self.enqueue_desired_state(node_id, desired_state, revision, authority_epoch, now)?;
        self.deliver_pending(now).await?;
        Ok(self
            .lock_state()
            .queue
            .get(&(node_id, entry.version))
            .cloned()
            .unwrap_or(entry))
    }

    /// Delivers all due pending updates to online nodes. Offline nodes retain
    /// their queue entries until a later reconnect/refresh.
    pub async fn deliver_pending(
        &self,
        now: Timestamp,
    ) -> Result<Vec<CoordinatorQueueEntry>, NodError> {
        let due: Vec<(CoordinatorQueueEntry, CoordinatorNodeRecord)> = {
            let state = self.lock_state();
            state
                .queue
                .values()
                .filter(|entry| entry.state == CoordinatorQueueState::Pending)
                .filter(|entry| entry.next_attempt_at.is_none_or(|at| at <= now))
                .filter_map(|entry| {
                    let node = state.nodes.get(&entry.node_id)?;
                    node.online.then(|| (entry.clone(), node.clone()))
                })
                .collect()
        };
        let mut processed = Vec::new();
        for (mut entry, node) in due {
            if entry.expires_at <= now {
                let update = self.sign_desired_state(
                    entry.version,
                    entry.authority_epoch,
                    entry.tenant.clone(),
                    entry.trust_domain.clone(),
                    entry.revision.clone(),
                    entry.desired_state.clone(),
                    now,
                )?;
                entry.issued_at = update.issued_at;
                entry.expires_at = update.expires_at;
                entry.nonce = update.nonce;
                entry.signature = update.signature;
            }
            let update = Self::queue_update_from_entry(&entry);
            let peer = self.node_peer(&node);
            match self.control.send_desired_state(&peer, &update).await {
                Ok(DesiredStateAck {
                    accepted: true,
                    version,
                    authority_epoch,
                    revision,
                    ..
                }) if version == entry.version
                    && authority_epoch == entry.authority_epoch
                    && revision == entry.revision =>
                {
                    entry.state = CoordinatorQueueState::Acked;
                    entry.attempts = entry.attempts.saturating_add(1);
                    entry.next_attempt_at = None;
                    entry.last_error = None;
                    entry.updated_at = now;
                    {
                        let mut state = self.lock_state();
                        if let Some(node) = state.nodes.get_mut(&entry.node_id) {
                            node.last_desired_version =
                                Some(node.last_desired_version.unwrap_or(0).max(entry.version));
                            node.last_applied_revision = Some(entry.revision.clone());
                            node.last_error = None;
                            node.last_seen = Some(now);
                        }
                        state
                            .queue
                            .insert((entry.node_id, entry.version), entry.clone());
                    }
                }
                Ok(ack) => {
                    let error = if ack.accepted {
                        NodError::internal(format!(
                            "desired-state ack mismatch for version {} revision '{}'",
                            entry.version, entry.revision
                        ))
                    } else {
                        NodError::policy(
                            "authority.desired_state_rejected",
                            ack.error
                                .as_ref()
                                .map(|error| error.message.clone())
                                .unwrap_or_else(|| "desired-state update rejected".into()),
                            false,
                        )
                    };
                    entry.attempts = entry.attempts.saturating_add(1);
                    entry.last_error = Some(error.to_string());
                    entry.updated_at = now;
                    if is_permanent_delivery_error(&error)
                        || entry.attempts >= self.config.max_attempts
                    {
                        entry.state = CoordinatorQueueState::Failed;
                        entry.next_attempt_at = None;
                    } else {
                        entry.next_attempt_at = Some(retry_at(
                            now,
                            self.config.retry_backoff_secs,
                            entry.attempts,
                        ));
                    }
                    {
                        let mut state = self.lock_state();
                        if let Some(node) = state.nodes.get_mut(&entry.node_id) {
                            node.last_error = Some(error.to_string());
                        }
                        state
                            .queue
                            .insert((entry.node_id, entry.version), entry.clone());
                    }
                }
                Err(error) => {
                    entry.attempts = entry.attempts.saturating_add(1);
                    entry.last_error = Some(error.to_string());
                    entry.updated_at = now;
                    if is_permanent_delivery_error(&error)
                        || entry.attempts >= self.config.max_attempts
                    {
                        entry.state = CoordinatorQueueState::Failed;
                        entry.next_attempt_at = None;
                    } else {
                        entry.next_attempt_at = Some(retry_at(
                            now,
                            self.config.retry_backoff_secs,
                            entry.attempts,
                        ));
                    }
                    {
                        let mut state = self.lock_state();
                        if let Some(node) = state.nodes.get_mut(&entry.node_id) {
                            if is_transport_error(&error) {
                                node.online = false;
                            }
                            node.last_error = Some(error.to_string());
                        }
                        state
                            .queue
                            .insert((entry.node_id, entry.version), entry.clone());
                    }
                }
            }
            processed.push(entry);
        }
        self.persist_snapshot()?;
        Ok(processed)
    }

    /// Renews/acquires a lease on a node and records the result.
    pub async fn renew_lease(
        &self,
        node_id: NodeId,
        lease_id: &str,
        holder: NodeId,
        ttl_secs: Option<u64>,
        authority_epoch: Option<u64>,
        now: Timestamp,
    ) -> Result<CoordinatorLeaseRecord, NodError> {
        let node = self
            .node(&node_id)
            .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
        self.validate_binding(node.tenant.as_deref(), node.trust_domain.as_deref())?;
        let epoch = authority_epoch
            .unwrap_or(self.config.default_authority_epoch)
            .max(1);
        let ttl = ttl_secs.unwrap_or(self.config.lease_ttl_secs).max(1);
        let mut renew = LeaseRenew {
            lease_id: lease_id.to_string(),
            authority_epoch: epoch,
            holder,
            ttl_secs: ttl,
            issued_at: now,
            expires_at: now + ChronoDuration::seconds(ttl as i64),
            nonce: random_nonce()?,
            signer: self.config.keypair.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        renew
            .sign(&self.config.keypair)
            .map_err(|error| NodError::config(error.to_string()))?;
        let peer = self.node_peer(&node);
        let result = if node.online {
            self.control.renew_lease(&peer, &renew).await
        } else {
            Err(NodError::unavailable(format!(
                "node {} is offline",
                node_id
            )))
        };
        let record = match result {
            Ok(ack) if ack.accepted && ack.lease_id == lease_id && ack.authority_epoch == epoch => {
                CoordinatorLeaseRecord {
                    node_id,
                    lease_id: lease_id.to_string(),
                    authority_epoch: epoch,
                    holder,
                    issued_at: renew.issued_at,
                    expires_at: renew.expires_at,
                    state: CoordinatorLeaseState::Active,
                    last_error_code: None,
                    last_error: None,
                    updated_at: now,
                }
            }
            Ok(ack) => {
                let error = NodError::policy(
                    "authority.lease_rejected",
                    ack.error
                        .map(|body| body.message)
                        .unwrap_or_else(|| "lease request rejected".into()),
                    false,
                );
                self.lease_error_record(node_id, lease_id, epoch, holder, now, &error)
            }
            Err(error) => {
                if is_transport_error(&error) {
                    let _ = self.mark_offline(node_id, Some(error.to_string()), now);
                }
                self.lease_error_record(node_id, lease_id, epoch, holder, now, &error)
            }
        };
        {
            let mut state = self.lock_state();
            state
                .leases
                .insert((node_id, lease_id.to_string()), record.clone());
        }
        self.persist_snapshot()?;
        if record.state == CoordinatorLeaseState::Active {
            Ok(record)
        } else {
            Err(NodError::policy(
                record
                    .last_error_code
                    .clone()
                    .unwrap_or_else(|| "authority.lease_failed".into()),
                record
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "lease request failed".into()),
                false,
            ))
        }
    }

    fn lease_error_record(
        &self,
        node_id: NodeId,
        lease_id: &str,
        authority_epoch: u64,
        holder: NodeId,
        now: Timestamp,
        error: &NodError,
    ) -> CoordinatorLeaseRecord {
        let code = error_code(error);
        let state = match code.as_str() {
            "authority.lease_conflict" => CoordinatorLeaseState::Conflict,
            "authority.stale_epoch" => CoordinatorLeaseState::StaleEpoch,
            _ if is_transport_error(error) => CoordinatorLeaseState::Offline,
            _ => CoordinatorLeaseState::Failed,
        };
        let (issued_at, expires_at) = self
            .lock_state()
            .leases
            .get(&(node_id, lease_id.to_string()))
            .map(|lease| (lease.issued_at, lease.expires_at))
            .unwrap_or((now, now));
        CoordinatorLeaseRecord {
            node_id,
            lease_id: lease_id.to_string(),
            authority_epoch,
            holder,
            issued_at,
            expires_at,
            state,
            last_error_code: Some(code),
            last_error: Some(error.to_string()),
            updated_at: now,
        }
    }

    /// Revokes a lease on a node and records the result.
    pub async fn revoke_lease(
        &self,
        node_id: NodeId,
        lease_id: &str,
        authority_epoch: Option<u64>,
        reason: &str,
        now: Timestamp,
    ) -> Result<CoordinatorLeaseRecord, NodError> {
        let node = self
            .node(&node_id)
            .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
        self.validate_binding(node.tenant.as_deref(), node.trust_domain.as_deref())?;
        let existing = self
            .lock_state()
            .leases
            .get(&(node_id, lease_id.to_string()))
            .cloned()
            .ok_or_else(|| {
                NodError::policy(
                    "authority.lease_not_found",
                    format!("lease `{lease_id}` is not tracked for node {node_id}"),
                    false,
                )
            })?;
        let epoch = authority_epoch.unwrap_or(existing.authority_epoch).max(1);
        let mut revoke = LeaseRevoke {
            lease_id: lease_id.to_string(),
            authority_epoch: epoch,
            reason: reason.to_string(),
            issued_at: now,
            expires_at: now
                + ChronoDuration::seconds(self.config.desired_state_ttl_secs.max(1) as i64),
            nonce: random_nonce()?,
            signer: self.config.keypair.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        revoke
            .sign(&self.config.keypair)
            .map_err(|error| NodError::config(error.to_string()))?;
        let peer = self.node_peer(&node);
        let result = if node.online {
            self.control.revoke_lease(&peer, &revoke).await
        } else {
            Err(NodError::unavailable(format!(
                "node {} is offline",
                node_id
            )))
        };
        let mut record = existing;
        match result {
            Ok(ack) if ack.accepted && ack.lease_id == lease_id && ack.authority_epoch == epoch => {
                record.state = CoordinatorLeaseState::Revoked;
                record.authority_epoch = epoch;
                record.last_error_code = None;
                record.last_error = None;
                record.updated_at = now;
            }
            Ok(ack) => {
                let error = NodError::policy(
                    "authority.lease_rejected",
                    ack.error
                        .map(|body| body.message)
                        .unwrap_or_else(|| "lease revocation rejected".into()),
                    false,
                );
                record.state = CoordinatorLeaseState::Failed;
                record.last_error_code = Some(error_code(&error));
                record.last_error = Some(error.to_string());
                record.updated_at = now;
            }
            Err(error) => {
                if is_transport_error(&error) {
                    let _ = self.mark_offline(node_id, Some(error.to_string()), now);
                    record.state = CoordinatorLeaseState::Offline;
                } else if error_code(&error) == "authority.stale_epoch" {
                    record.state = CoordinatorLeaseState::StaleEpoch;
                } else {
                    record.state = CoordinatorLeaseState::Failed;
                }
                record.last_error_code = Some(error_code(&error));
                record.last_error = Some(error.to_string());
                record.updated_at = now;
            }
        }
        {
            let mut state = self.lock_state();
            state
                .leases
                .insert((node_id, lease_id.to_string()), record.clone());
        }
        self.persist_snapshot()?;
        if record.state == CoordinatorLeaseState::Revoked {
            Ok(record)
        } else {
            Err(NodError::policy(
                record
                    .last_error_code
                    .clone()
                    .unwrap_or_else(|| "authority.lease_failed".into()),
                record
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "lease revocation failed".into()),
                false,
            ))
        }
    }

    /// Marks active leases whose expiry elapsed as expired.
    pub fn expire_leases(&self, now: Timestamp) -> Result<usize, NodError> {
        let mut changed = 0;
        {
            let mut state = self.lock_state();
            for lease in state.leases.values_mut() {
                if lease.state == CoordinatorLeaseState::Active && lease.expires_at <= now {
                    lease.state = CoordinatorLeaseState::Expired;
                    lease.updated_at = now;
                    changed += 1;
                }
            }
        }
        if changed > 0 {
            self.persist_snapshot()?;
        }
        Ok(changed)
    }

    /// Executes one capability on a registered node through the capability router.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_capability(
        &self,
        node_id: NodeId,
        capability: &str,
        arguments: serde_json::Value,
        plan_hash: Option<String>,
        approval_assertion: Option<ApprovalAssertion>,
        delegation_grant: Option<DelegationGrant>,
        authority_epoch: Option<u64>,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<serde_json::Value, NodError> {
        let node = self
            .node(&node_id)
            .ok_or_else(|| NodError::not_found(node_id.to_hex()))?;
        self.validate_binding(node.tenant.as_deref(), node.trust_domain.as_deref())?;
        let capability = NodeCapabilityId::parse(capability)
            .map_err(|error| NodError::config(error.to_string()))?;
        let mut host = HostEntity::new(node.name.clone(), node.endpoint.clone(), false);
        host.node_id = Some(node.node_id);
        host.expected_capabilities = node.capabilities.iter().map(|cap| cap.id.clone()).collect();
        host.tags = node.tags.clone();
        host.roles = node.roles.clone();
        let request = CapabilityRequest::new(capability, host.name.clone(), arguments)
            .with_actor_chain(self.config.actor_chain.clone())
            .with_plan_hash(plan_hash)
            .with_approval_assertion(approval_assertion)
            .with_delegation_grant(delegation_grant)
            .with_authority_epoch(authority_epoch);
        self.router
            .execute_request_for_host(&host, request, progress)
            .await
    }

    /// Accepts and records one forwarded audit batch from `expected_peer`.
    pub fn accept_audit_forward(
        &self,
        forward: &AuditForward,
        expected_peer: NodeId,
        now: Timestamp,
    ) -> Result<AuditAck, NodError> {
        match self
            .audit_collector
            .accept_forward(forward, expected_peer, now)
        {
            Ok(ack) => {
                {
                    let mut state = self.lock_state();
                    state.audit.last_error = None;
                }
                self.persist_snapshot()?;
                Ok(ack)
            }
            Err(error) => {
                {
                    let mut state = self.lock_state();
                    state.audit.last_error = Some(error.to_string());
                }
                let _ = self.persist_snapshot();
                Err(error)
            }
        }
    }

    /// Stored artifacts through the optional artifact cache port.
    pub fn artifact_port(&self) -> Result<Arc<dyn ArtifactCachePort>, NodError> {
        self.ports
            .artifacts
            .clone()
            .ok_or_else(|| NodError::missing_binding("ArtifactCachePort"))
    }

    /// Stores one artifact blob through the configured port.
    pub async fn store_artifact(
        &self,
        hash: &nod_domain::artifact::ArtifactHash,
        data: &[u8],
    ) -> Result<(), NodError> {
        self.artifact_port()?.put_bytes(hash, data).await
    }

    /// Loads one artifact blob through the configured port.
    pub async fn load_artifact(
        &self,
        hash: &nod_domain::artifact::ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        self.artifact_port()?.get_bytes(hash, max_bytes).await
    }

    /// Checks secrets through the optional secret port.
    pub async fn check_secrets(
        &self,
        host: &HostEntity,
        flake_path: &Path,
    ) -> Result<SecretCheckReport, NodError> {
        let port = self
            .ports
            .secrets
            .clone()
            .ok_or_else(|| NodError::missing_binding("SecretPort"))?;
        port.check_secrets(host, flake_path).await
    }

    /// Rekeys secrets through the optional secret port.
    pub async fn rekey_secrets(
        &self,
        host: &HostEntity,
        flake_path: &Path,
        options: &RekeyOptions,
    ) -> Result<RekeyReport, NodError> {
        let port = self
            .ports
            .secrets
            .clone()
            .ok_or_else(|| NodError::missing_binding("SecretPort"))?;
        port.rekey_secrets(host, flake_path, options).await
    }
}

fn desired_state_digest(value: &serde_json::Value) -> Result<String, NodError> {
    let bytes = canonicalize_value(value)
        .map_err(|error| NodError::config(format!("invalid desired state: {error}")))?;
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

fn retry_at(now: Timestamp, base_secs: u64, attempts: u32) -> Timestamp {
    let multiplier = u64::from(attempts.max(1)).min(64);
    now + ChronoDuration::seconds((base_secs.max(1) * multiplier) as i64)
}

fn error_code(error: &NodError) -> String {
    match error {
        NodError::Policy { code, .. }
        | NodError::Capability { code, .. }
        | NodError::Transport { code, .. }
        | NodError::Artifact { code, .. } => code.clone(),
        NodError::Refused { code, .. } => code.clone(),
        NodError::Unauthorized { .. } => "auth.unauthorized".into(),
        NodError::Auth { .. } => "auth".into(),
        NodError::Unavailable { .. } => "unavailable".into(),
        NodError::Timeout { .. } => "timeout".into(),
        NodError::Conflict { .. } => "conflict".into(),
        NodError::RateLimited { .. } => "rate_limited".into(),
        _ => "internal".into(),
    }
}

fn is_transport_error(error: &NodError) -> bool {
    matches!(
        error,
        NodError::Transport { .. }
            | NodError::Unavailable { .. }
            | NodError::Timeout { .. }
            | NodError::Busy { .. }
    )
}

fn is_permanent_delivery_error(error: &NodError) -> bool {
    match error {
        NodError::Policy { code, .. } => {
            code.starts_with("authority.") || code.starts_with("policy.") || code == "plan.required"
        }
        NodError::Auth { .. } | NodError::Refused { .. } | NodError::Unauthorized { .. } => true,
        _ => false,
    }
}

#[async_trait::async_trait]
impl CacheAvailabilityHintPort for CoordinatorWorker {
    async fn hints(
        &self,
        namespace: &CacheNamespace,
        now: Timestamp,
    ) -> Result<Vec<CacheAvailabilityRecord>, NodError> {
        namespace.validate()?;
        Ok(self.cache_availability(Some(namespace), now))
    }

    async fn publish(&self, record: &CacheAvailabilityRecord) -> Result<(), NodError> {
        self.record_cache_availability(record.clone(), nod_domain::time::now())?;
        Ok(())
    }
}
