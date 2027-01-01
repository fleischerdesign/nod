//! Application-layer daemon runtime (ADR-048).
//!
//! One event loop owns scheduling, pause/trigger/reload/drain state and at most
//! one running activity (`Gate`, `Sweep`, `Provider`, `Reload`). Activities
//! run as tasks and report back over a channel, so control commands remain
//! responsive while work is in flight and the shared snapshot is readable
//! without waiting for the loop.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::daemon::enrollment_client::{EnrollmentClient, EnrollmentExchange};
use crate::daemon::event_bus::EventBus;
use crate::daemon::transports::RuntimeTransports;
use crate::daemon::EventSubscription;
use nod_application::agent::AgentService;
use nod_application::approval::ApprovalService;
use nod_application::audit::AuditService;
use nod_application::build::InMemoryBuildAdapterRegistry;
use nod_application::build_campaign::{BuildCampaignCoordinator, BuildCampaignCoordinatorConfig};
use nod_application::build_protocol::CompositeBuildProtocolHandler;
use nod_application::build_worker::{
    BuildBuilderWorker, BuildBuilderWorkerConfig, BuildNodeBinding,
};
use nod_application::catalog::CapabilityId;
use nod_application::context::AppContext;
use nod_application::contract::ApiError;
use nod_application::governance::evaluate_policy;
use nod_application::observability::BuildLifecycleEventBridge;
use nod_application::pull::{PullPermitRuntime, PullPermitWorker};
use nod_application::remote_security::{
    run_audit_forward_loop, AuditForwardService, AuditForwarder, RemoteSecurityService,
};
use nod_application::use_cases::integration_execution::{
    execute_integration, load_integration_snapshot, IntegrationRunResult, IntegrationSnapshot,
    ResolvedIntegration,
};
use nod_application::use_cases::integration_schedule::IntegrationSchedule;
use nod_application::use_cases::self_check;
use nod_application::use_cases::sync_cycle;
use nod_domain::actor::Actor;
use nod_domain::agent::{AgentAuthError, AgentCredentialMetadata, IssuedAgentCredential};
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::build::builder_state::BuilderLeaseStatus;
use nod_domain::capability::{CapabilityEnvironment, NodeCapabilitySet};
use nod_domain::control::{
    Activity, BuildRuntimeSnapshot, BuildWorkerStatus, GateSnapshot, IntegrationRunOutcome,
    IntegrationRuntimeSnapshot, Lifecycle, PullWorkerSnapshot, RolloutSummary, RuntimeSnapshot,
    RuntimeWorkersSnapshot, ScheduleSnapshot, ScopeSummary, TriggerKind, TriggerOutcome,
    SNAPSHOT_SCHEMA_VERSION,
};
use nod_domain::desired::Desired;
use nod_domain::enrollment::EnrollmentRuntimeMetrics;
use nod_domain::errors::NodError;
use nod_domain::event::{new_instance_id, CycleId, Event, EventCursor, EventsPage};
use nod_domain::governance::PolicySet;
use nod_domain::host::NodePeer;
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::node_config::NodeConfig;
use nod_domain::policy::Policy;
use nod_domain::ports::approval_store::{
    Approval, ApprovalError, ApprovalRequest, ApprovalSnapshot,
};
use nod_domain::ports::audit_store::{AuditInfo, AuditStorePort, AuditVerifyResult};
use nod_domain::ports::build::{
    BuildAdapterRegistryPort, BuildBuilderStatePort, BuildContentTransferPort, BuildEventSinkPort,
    BuildProtocolHandlerPort, BuildTransportPort, BuildUsagePort, BuildUsageRecord,
};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
    NodeEventQueryPort,
};
use nod_domain::ports::daemon_control::DaemonControlError;
use nod_domain::ports::enrollment::EnrollmentProtocolHandlerPort;
use nod_domain::ports::events::{EventBroadcastPort, EventLogPort, EventSink};
use nod_domain::ports::policy_loader::PolicyLoaderPort;
use nod_domain::ports::store_path::{StorePathDistributionPort, StorePathServePort};
use nod_domain::ports::sync_lock::LockGuard;
use nod_domain::provider::{IntegrationFailurePolicy, IntegrationOrder};
use nod_domain::sync::SyncReport;
use nod_domain::time::{now, Timestamp};
use nod_domain::watch::SyncOptions;
use nod_infrastructure::artifacts::RuntimeArtifacts;
use nod_infrastructure::build::LocalNixStoreAdapter;
use nod_infrastructure::build::{
    build_artifacts_root, LocalBuildArtifactTransfer, NixAdapterConfig, NixBuildAdapter,
    NodeProtocolBuildTransport, PrivateBuildBuilderStateStore, RemoteBuildArtifactTransfer,
};
use nod_infrastructure::cache::RuntimeCache;
use nod_infrastructure::execution::LocalCapabilityHandler;
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::node_protocol::{IrohRemoteNodePort, NodeProtocolServer};
use nod_infrastructure::state::FileEnrollmentRegistryStore;
use nod_infrastructure::store_path::runtime::RuntimeStorePath;
use nod_infrastructure::store_path::server::StorePathServeRouter;
use nod_protocol::{NODE_PROTOCOL_NAME, NODE_PROTOCOL_VERSION};

/// Grace period a service shutdown (SIGTERM/SIGINT) waits for the active
/// activity before aborting it and exiting. The detached activation unit (if
/// any) is independent and continues to completion; persisted rollout state
/// and the durable activation record let the next daemon resume/reconcile.
pub const SERVICE_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Configuration for one daemon runtime.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Flake root being reconciled.
    pub flake_path: PathBuf,
    /// Reconciler options.
    pub options: SyncOptions,
    /// Whether providers are scheduled and reloaded.
    pub reconcile_integrations: bool,
    /// Explicit configuration file override.
    pub config_path: Option<PathBuf>,
    /// Governance policy loaded for unattended sweeps and provider runs.
    pub policy: Option<Arc<PolicySet>>,
    /// Optional command invoked with each event record JSON line on stdin.
    pub event_notify: Option<String>,
    /// Binary version reported in the snapshot and `daemon_started`.
    pub version: String,
    /// Agent credential service used by control requests.
    pub agent_service: Option<Arc<AgentService>>,
    /// Daemon-private approval service used by control requests.
    pub approval_service: Option<Arc<ApprovalService>>,
    /// Daemon-private signed audit service used by control requests.
    pub audit_service: Option<Arc<AuditService>>,
    /// Policy loader used to reload the effective policy set.
    pub policy_loader: Option<Arc<dyn PolicyLoaderPort>>,
    /// Node configuration loaded from the node config file (strict schema).
    pub node_config: NodeConfig,
    /// Locally verified capability preconditions; detected when unset.
    pub runtime_environment: Option<CapabilityEnvironment>,
    /// Capability registry used to compute effective capabilities.
    pub capability_registry: NodeCapabilitySet,
    /// Loaded/generated node identity public key, when identity is enabled.
    pub node_identity: Option<NodeId>,
    /// Loaded/generated node keypair used to start the Iroh/TLS transports.
    pub node_keypair: Option<Arc<NodeKeypair>>,
    /// Remote identity/policy/approval/authority security service.
    pub remote_security: Option<Arc<RemoteSecurityService>>,
    /// Offline audit forwarding service.
    pub audit_forwarder: Option<Arc<AuditForwardService>>,
    /// Target-side pull permit runtime, when `[gitops.pull]` is enabled.
    pub pull_runtime: Option<Arc<PullPermitRuntime>>,
}

impl DaemonConfig {
    /// Builds a config with default provider scheduling disabled.
    pub fn new(flake_path: impl Into<PathBuf>, options: SyncOptions) -> Self {
        Self {
            flake_path: flake_path.into(),
            options,
            reconcile_integrations: false,
            config_path: None,
            policy: None,
            event_notify: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            agent_service: None,
            approval_service: None,
            audit_service: None,
            policy_loader: None,
            node_config: NodeConfig::default(),
            runtime_environment: None,
            capability_registry: NodeCapabilitySet::builtin(),
            node_identity: None,
            node_keypair: None,
            remote_security: None,
            audit_forwarder: None,
            pull_runtime: None,
        }
    }

    /// Binds the daemon-private signed audit service.
    pub fn with_audit_service(mut self, service: Arc<AuditService>) -> Self {
        self.audit_service = Some(service);
        self
    }

    /// Binds the daemon-private approval service used by control requests.
    pub fn with_approval_service(mut self, service: Arc<ApprovalService>) -> Self {
        self.approval_service = Some(service);
        self
    }

    /// Binds the policy loader used by reload/SIGHUP.
    pub fn with_policy_loader(mut self, loader: Option<Arc<dyn PolicyLoaderPort>>) -> Self {
        self.policy_loader = loader;
        self
    }

    /// Binds the agent credential service used by control requests.
    pub fn with_agent_service(mut self, service: Arc<AgentService>) -> Self {
        self.agent_service = Some(service);
        self
    }

    /// Enables or disables provider scheduling.
    pub fn with_reconcile_integrations(mut self, enabled: bool) -> Self {
        self.reconcile_integrations = enabled;
        self
    }

    /// Whether the GitOps worker is enabled by node-config or CLI scope.
    pub fn gitops_enabled(&self) -> bool {
        self.options.has_scope()
            || self
                .node_config
                .gitops
                .as_ref()
                .is_some_and(|gitops| gitops.has_scope())
    }

    /// Whether the provider reconciliation loop is enabled.
    pub fn integrations_enabled(&self) -> bool {
        self.reconcile_integrations || self.node_config.integrations.reconcile
    }

    /// Whether the pull permit worker is configured.
    pub fn pull_enabled(&self) -> bool {
        self.node_config
            .gitops
            .as_ref()
            .is_some_and(|gitops| gitops.pull.enabled)
    }

    /// Sets an explicit configuration file path.
    pub fn with_config_path(mut self, path: Option<PathBuf>) -> Self {
        self.config_path = path;
        self
    }

    /// Binds the governance policy used for unattended daemon activities.
    pub fn with_policy(mut self, policy: impl Into<Option<Arc<PolicySet>>>) -> Self {
        self.policy = policy.into();
        self
    }

    /// Sets the optional asynchronous event notification command.
    pub fn with_event_notify(mut self, command: Option<String>) -> Self {
        self.event_notify = command;
        self
    }

    /// Binds the strict node configuration used for capability advertisement.
    pub fn with_node_config(mut self, node_config: NodeConfig) -> Self {
        self.node_config = node_config;
        self
    }

    /// Overrides the detected capability preconditions (tests/adapters).
    pub fn with_runtime_environment(mut self, environment: CapabilityEnvironment) -> Self {
        self.runtime_environment = Some(environment);
        self
    }

    /// Overrides the capability registry (built-ins plus plugin descriptors).
    pub fn with_capability_registry(mut self, registry: NodeCapabilitySet) -> Self {
        self.capability_registry = registry;
        self
    }

    /// Binds the loaded/generated node identity public key.
    pub fn with_node_identity(mut self, node_identity: Option<NodeId>) -> Self {
        self.node_identity = node_identity;
        self
    }

    /// Binds the loaded/generated node keypair used by node transports.
    pub fn with_node_keypair(mut self, node_keypair: Option<Arc<NodeKeypair>>) -> Self {
        self.node_keypair = node_keypair;
        self
    }

    /// Binds the remote security service used by the node protocol.
    pub fn with_remote_security(mut self, service: Option<Arc<RemoteSecurityService>>) -> Self {
        self.remote_security = service;
        self
    }

    /// Binds the offline audit forwarding service.
    pub fn with_audit_forwarder(mut self, service: Option<Arc<AuditForwardService>>) -> Self {
        self.audit_forwarder = service;
        self
    }

    /// Binds the target-side pull permit runtime.
    pub fn with_pull_runtime(mut self, runtime: Option<Arc<PullPermitRuntime>>) -> Self {
        self.pull_runtime = runtime;
        self
    }
}

struct PolicyDeferral {
    reason: String,
    until: Timestamp,
    delay: Duration,
}

fn read_policy(slot: &Arc<RwLock<Option<Arc<PolicySet>>>>) -> Option<Arc<PolicySet>> {
    slot.read().ok().and_then(|current| current.clone())
}

fn daemon_policy_deferral_current(
    ctx: &AppContext,
    config: &DaemonConfig,
    slot: &Arc<RwLock<Option<Arc<PolicySet>>>>,
    capability: &str,
    default_interval_secs: u64,
) -> Option<PolicyDeferral> {
    let policy = read_policy(slot);
    daemon_policy_deferral(
        ctx,
        config,
        capability,
        default_interval_secs,
        policy.as_deref(),
    )
}

fn daemon_policy_deferral(
    ctx: &AppContext,
    _config: &DaemonConfig,
    capability: &str,
    default_interval_secs: u64,
    policy: Option<&PolicySet>,
) -> Option<PolicyDeferral> {
    let policy = policy?;
    let actor = ctx.actor().unwrap_or_default();
    let now_ts = now();
    let interval = Duration::from_secs(default_interval_secs.max(1));
    match evaluate_policy(&actor, Some(policy), capability, &[], now_ts) {
        Ok(permit) => {
            if permit.requires_approval {
                return Some(PolicyDeferral {
                    reason: format!(
                        "policy.approval_required: unattended daemon capability '{capability}' requires approval"
                    ),
                    until: now_ts + chrono::Duration::from_std(interval).unwrap_or_default(),
                    delay: interval,
                });
            }
            if permit.constraints.plan_required {
                return Some(PolicyDeferral {
                    reason: format!(
                        "plan.required: unattended daemon capability '{capability}' requires a plan hash"
                    ),
                    until: now_ts + chrono::Duration::from_std(interval).unwrap_or_default(),
                    delay: interval,
                });
            }
            None
        }
        Err(failure) => {
            let delay = failure
                .next_open
                .and_then(|until| (until - now_ts).to_std().ok())
                .filter(|delay| !delay.is_zero())
                .unwrap_or(interval);
            let until = failure
                .next_open
                .unwrap_or_else(|| now_ts + chrono::Duration::from_std(delay).unwrap_or_default());
            Some(PolicyDeferral {
                reason: format!("{}: {}", failure.code, failure.detail),
                until,
                delay,
            })
        }
    }
}

/// Result type for control requests.
pub type ControlResult<T> = Result<T, DaemonControlError>;

/// Control requests accepted by the runtime loop.
pub enum ControlCommand {
    /// Trigger a sweep now or queue it behind the active activity.
    Trigger {
        respond: oneshot::Sender<ControlResult<TriggerOutcome>>,
    },
    /// Pause new sweeps and provider runs.
    Pause {
        respond: oneshot::Sender<ControlResult<()>>,
    },
    /// Resume paused scheduling.
    Resume {
        respond: oneshot::Sender<ControlResult<()>>,
    },
    /// Reload providers and the fleet declaration; fails while busy.
    Reload {
        respond: oneshot::Sender<ControlResult<u32>>,
    },
    /// SIGHUP-style deferred reload: apply when idle.
    ReloadDeferred,
    /// Drain the daemon and stop after the active activity finishes.
    Drain {
        respond: oneshot::Sender<ControlResult<()>>,
    },
    /// Service shutdown: drain and wait up to `grace` for the active activity,
    /// then abort that activity and exit cleanly.
    Shutdown {
        grace: Duration,
        respond: oneshot::Sender<ControlResult<()>>,
    },
}

/// Adapts the daemon event bus to the `exec.events` capability query port.
struct EventBusQuery(Arc<EventBus>);

impl NodeEventQueryPort for EventBusQuery {
    fn read_events(
        &self,
        after: Option<EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, NodError> {
        self.0
            .read_page(after.as_ref(), tail, limit)
            .map_err(|error| NodError::unavailable(error.to_string()))
    }
}

/// Cloneable client handle used by the CLI/transport and tests.
#[derive(Clone)]
pub struct RuntimeHandle {
    snapshot: Arc<RwLock<RuntimeSnapshot>>,
    control: mpsc::UnboundedSender<ControlCommand>,
    event_bus: Arc<EventBus>,
    policy_slot: Arc<RwLock<Option<Arc<PolicySet>>>>,
    agent_service: Option<Arc<AgentService>>,
    approval_service: Option<Arc<ApprovalService>>,
    audit_service: Option<Arc<AuditService>>,
    capability_executor: Arc<RwLock<Option<Arc<dyn CapabilityExecutorPort>>>>,
    live_transports: Arc<RwLock<Option<Arc<RuntimeTransports>>>>,
    enrollment_metrics: Arc<RwLock<Option<Arc<Mutex<EnrollmentRuntimeMetrics>>>>>,
    node_config: NodeConfig,
}

fn agent_control_error(error: AgentAuthError) -> DaemonControlError {
    match error {
        AgentAuthError::InvalidToken => {
            DaemonControlError::InvalidToken("agent token is invalid or revoked".to_string())
        }
        AgentAuthError::OwnerMismatch { .. } => {
            DaemonControlError::OwnerMismatch(error.to_string())
        }
    }
}

fn nod_control_error(error: NodError) -> DaemonControlError {
    ApiError::from(error).into()
}

fn approval_control_error(error: ApprovalError) -> DaemonControlError {
    match error {
        ApprovalError::Unavailable(detail) => DaemonControlError::Unavailable(detail),
        other => DaemonControlError::ApprovalInvalid {
            detail: other.to_string(),
            reason: other.reason().to_string(),
        },
    }
}

impl RuntimeHandle {
    /// Governance policy used to authorize non-root control-socket peers.
    pub fn control_policy(&self) -> Option<Arc<PolicySet>> {
        self.policy_slot
            .read()
            .ok()
            .and_then(|current| current.clone())
    }

    /// Resolves the effective actor for a peer and optional agent token.
    pub async fn resolve_actor(
        &self,
        base: &Actor,
        token: Option<&str>,
    ) -> Result<Actor, DaemonControlError> {
        let Some(token) = token else {
            return Ok(base.clone());
        };
        let Some(service) = &self.agent_service else {
            return Err(DaemonControlError::InvalidToken(
                "agent token supplied but no credential store is configured".to_string(),
            ));
        };
        service
            .resolve_actor(base, Some(token))
            .await
            .map_err(agent_control_error)
    }

    /// Binds the local capability executor once startup has assembled it.
    pub fn set_capability_executor(&self, executor: Arc<dyn CapabilityExecutorPort>) {
        if let Ok(mut slot) = self.capability_executor.write() {
            *slot = Some(executor);
        }
    }

    /// Publishes live transport state so snapshots carry current tickets and
    /// relay readiness after relay connections establish.
    fn set_live_transports(&self, transports: Arc<RuntimeTransports>) {
        if let Ok(mut slot) = self.live_transports.write() {
            *slot = Some(transports);
        }
    }

    /// Publishes the coordinator enrollment request-path metrics handle.
    fn set_enrollment_metrics(&self, metrics: Arc<Mutex<EnrollmentRuntimeMetrics>>) {
        if let Ok(mut slot) = self.enrollment_metrics.write() {
            *slot = Some(metrics);
        }
    }

    /// Executes one local capability request through the bound provider.
    pub async fn execute_capability(
        &self,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, DaemonControlError> {
        let executor = self
            .capability_executor
            .read()
            .ok()
            .and_then(|slot| slot.clone())
            .ok_or_else(|| {
                DaemonControlError::Unavailable(
                    "node capability providers are not started yet".to_string(),
                )
            })?;
        executor
            .execute_capability(request, progress)
            .await
            .map_err(|error| ApiError::from(error).into())
    }

    /// Adds an agent credential.
    pub async fn agent_add(
        &self,
        name: &str,
        owner_user: Option<&str>,
    ) -> Result<IssuedAgentCredential, DaemonControlError> {
        let service = self.agent_service.as_ref().ok_or_else(|| {
            DaemonControlError::Config("no agent credential store is configured".into())
        })?;
        service
            .add(name, owner_user)
            .await
            .map_err(nod_control_error)
    }

    /// Lists agent credential metadata.
    pub async fn agent_list(&self) -> Result<Vec<AgentCredentialMetadata>, DaemonControlError> {
        let service = self.agent_service.as_ref().ok_or_else(|| {
            DaemonControlError::Config("no agent credential store is configured".into())
        })?;
        service.list().await.map_err(nod_control_error)
    }

    /// Revokes an agent credential.
    pub async fn agent_revoke(
        &self,
        identifier: &str,
    ) -> Result<AgentCredentialMetadata, DaemonControlError> {
        let service = self.agent_service.as_ref().ok_or_else(|| {
            DaemonControlError::Config("no agent credential store is configured".into())
        })?;
        service.revoke(identifier).await.map_err(nod_control_error)
    }

    /// Rotates an agent credential token.
    pub async fn agent_rotate(
        &self,
        name: &str,
    ) -> Result<IssuedAgentCredential, DaemonControlError> {
        let service = self.agent_service.as_ref().ok_or_else(|| {
            DaemonControlError::Config("no agent credential store is configured".into())
        })?;
        service.rotate(name).await.map_err(nod_control_error)
    }

    fn approval_service(&self) -> Result<&Arc<ApprovalService>, DaemonControlError> {
        self.approval_service
            .as_ref()
            .ok_or_else(|| DaemonControlError::Config("no approval store is configured".into()))
    }

    /// Creates an approval, or approves a pending request by id.
    pub async fn approval_create(
        &self,
        actor: &Actor,
        capability: Option<&str>,
        plan_hash: Option<&str>,
        ttl_secs: Option<u64>,
        request_id: Option<uuid::Uuid>,
    ) -> Result<Approval, DaemonControlError> {
        let service = self.approval_service()?;
        let policy = self.control_policy();
        service
            .create(
                actor,
                capability,
                plan_hash,
                ttl_secs,
                request_id,
                policy.as_deref(),
                now(),
            )
            .await
            .map_err(approval_control_error)
    }

    /// Creates a pending approval request.
    pub async fn approval_request(
        &self,
        actor: &Actor,
        capability: &str,
        plan_hash: Option<&str>,
        reason: &str,
        ttl_secs: Option<u64>,
    ) -> Result<ApprovalRequest, DaemonControlError> {
        let service = self.approval_service()?;
        service
            .request(actor, capability, plan_hash, reason, ttl_secs, now())
            .await
            .map_err(approval_control_error)
    }

    /// Lists approvals and pending requests.
    pub async fn approval_list(&self) -> Result<ApprovalSnapshot, DaemonControlError> {
        let service = self.approval_service()?;
        service.snapshot().await.map_err(nod_control_error)
    }

    /// Validates and consumes an approval for the authenticated requester.
    pub async fn approval_consume(
        &self,
        actor: &Actor,
        approval_id: uuid::Uuid,
        capability: &str,
        plan_hash: Option<&str>,
    ) -> Result<Approval, DaemonControlError> {
        let service = self.approval_service()?;
        let policy = self.control_policy();
        service
            .consume(
                actor,
                approval_id,
                capability,
                plan_hash,
                policy.as_deref(),
                now(),
            )
            .await
            .map_err(approval_control_error)
    }

    fn audit_service(&self) -> Result<&Arc<AuditService>, DaemonControlError> {
        self.audit_service
            .as_ref()
            .ok_or_else(|| DaemonControlError::Config("no audit store is configured".into()))
    }

    /// Whether a daemon audit service is configured.
    pub fn has_audit_service(&self) -> bool {
        self.audit_service.is_some()
    }

    /// Appends a signed audit entry with the daemon-assigned actor/timestamp.
    pub async fn audit_record(
        &self,
        actor: &Actor,
        entry: AuditEntry,
    ) -> Result<AuditEntry, DaemonControlError> {
        let service = self.audit_service()?;
        service
            .record(actor, entry)
            .await
            .map_err(nod_control_error)
    }

    /// Lists signed audit entries newest-first.
    pub async fn audit_list(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, DaemonControlError> {
        let service = self.audit_service()?;
        service.list(host, limit).await.map_err(nod_control_error)
    }

    /// Verifies the signed audit log.
    pub async fn audit_verify(&self) -> Result<AuditVerifyResult, DaemonControlError> {
        let service = self.audit_service()?;
        service.verify().await.map_err(nod_control_error)
    }

    /// Returns the audit public key info.
    pub async fn audit_info(&self) -> Result<AuditInfo, DaemonControlError> {
        let service = self.audit_service()?;
        service.info().await.map_err(nod_control_error)
    }

    /// Records an admin-action audit entry when audit is configured.
    pub async fn audit_admin(
        &self,
        actor: &Actor,
        operation: AuditOperation,
        detail: String,
    ) -> Result<(), DaemonControlError> {
        if !self.has_audit_service() {
            return Ok(());
        }
        let entry = AuditEntry::new("daemon", operation, "completed")
            .with_actor(Some(actor.clone()))
            .with_detail(detail);
        self.audit_record(actor, entry).await.map(|_| ())
    }

    /// Reads the current snapshot without blocking activities.
    pub fn snapshot(&self) -> RuntimeSnapshot {
        let mut snapshot = match self.snapshot.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let transports = self
            .live_transports
            .read()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(transports) = transports {
            snapshot.node_descriptor.transports = transports.descriptors(&self.node_config);
        }
        let elapsed = now().signed_duration_since(snapshot.started_at);
        snapshot.metrics.uptime_secs = u64::try_from(elapsed.num_seconds()).unwrap_or(0);
        if let Some(metrics) = self
            .enrollment_metrics
            .read()
            .ok()
            .and_then(|slot| slot.clone())
        {
            snapshot.metrics.enrollment = metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
        }
        snapshot
    }

    /// Reads a page of journal events with the control validation rules.
    pub async fn events_read(
        &self,
        after: Option<EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, DaemonControlError> {
        if after.is_some() && tail.is_some() {
            return Err(DaemonControlError::InvalidInput(
                "after and tail are mutually exclusive".to_string(),
            ));
        }
        let limit = limit.unwrap_or(100);
        if limit == 0 || limit > 1000 {
            return Err(DaemonControlError::InvalidInput(
                "limit must be between 1 and 1000".to_string(),
            ));
        }
        let tail = if after.is_none() {
            Some(tail.unwrap_or(100))
        } else {
            None
        };
        self.event_bus.read_page(after.as_ref(), tail, Some(limit))
    }

    /// Subscribes to events with replay and live delivery.
    pub async fn events_follow(
        &self,
        after: Option<EventCursor>,
    ) -> Result<EventSubscription, DaemonControlError> {
        self.event_bus.follow(after)
    }

    /// Requests a sweep now or queues one behind the active activity.
    pub async fn trigger(&self) -> ControlResult<TriggerOutcome> {
        match self.snapshot().lifecycle {
            Lifecycle::Starting => return Err(DaemonControlError::Starting),
            Lifecycle::Draining => return Err(DaemonControlError::Draining),
            Lifecycle::Running => {}
        }
        self.request(|respond| ControlCommand::Trigger { respond })
            .await
    }

    /// Pauses new sweeps and provider runs.
    pub async fn pause(&self) -> ControlResult<()> {
        self.request(|respond| ControlCommand::Pause { respond })
            .await
    }

    /// Resumes paused scheduling.
    pub async fn resume(&self) -> ControlResult<()> {
        self.request(|respond| ControlCommand::Resume { respond })
            .await
    }

    /// Reloads providers and the fleet declaration.
    pub async fn reload(&self) -> ControlResult<u32> {
        self.request(|respond| ControlCommand::Reload { respond })
            .await
    }

    /// Requests a deferred SIGHUP-style reload.
    pub fn request_reload(&self) -> ControlResult<()> {
        self.control
            .send(ControlCommand::ReloadDeferred)
            .map_err(|_| DaemonControlError::Unavailable("daemon runtime is not running".into()))
    }

    /// Drains the daemon.
    pub async fn drain(&self) -> ControlResult<()> {
        self.request(|respond| ControlCommand::Drain { respond })
            .await
    }

    /// Requests a bounded service shutdown: waits up to `grace` for the active
    /// activity, then aborts it and exits without failing/rolling back the
    /// interrupted rollout.
    pub async fn shutdown(&self, grace: Duration) -> ControlResult<()> {
        self.request(|respond| ControlCommand::Shutdown { grace, respond })
            .await
    }

    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<ControlResult<T>>) -> ControlCommand,
    ) -> ControlResult<T> {
        let (respond, receiver) = oneshot::channel();
        self.control
            .send(make(respond))
            .map_err(|_| DaemonControlError::Unavailable("daemon runtime is not running".into()))?;
        receiver
            .await
            .map_err(|_| DaemonControlError::Unavailable("daemon runtime stopped".to_string()))?
    }
}

/// The application daemon runtime.
pub struct DaemonRuntime {
    ctx: Arc<AppContext>,
    config: DaemonConfig,
    snapshot: Arc<RwLock<RuntimeSnapshot>>,
    event_bus: Arc<EventBus>,
    control_rx: mpsc::UnboundedReceiver<ControlCommand>,
    handle: RuntimeHandle,
    policy_slot: Arc<RwLock<Option<Arc<PolicySet>>>>,
    capability_executor: Arc<RwLock<Option<Arc<dyn CapabilityExecutorPort>>>>,
}

impl DaemonRuntime {
    /// Builds a runtime with its initial `starting` snapshot and event bus.
    ///
    /// The event bus sink is bound into the application context before any
    /// use case runs.
    pub fn new(
        ctx: AppContext,
        mut config: DaemonConfig,
        event_log: Arc<dyn EventLogPort>,
        event_broadcast: Arc<dyn EventBroadcastPort>,
    ) -> Self {
        // When constructed directly with node config GitOps defaults (tests or
        // embedders), fill an empty CLI option set from `[gitops]` once.
        if !config.options.has_scope() {
            if let Some(gitops) = config.node_config.gitops.as_ref() {
                config.options.apply_gitops_defaults(gitops);
            }
        }
        let gitops_enabled = config.gitops_enabled();
        let integrations_enabled = config.integrations_enabled();
        let pull_enabled = config.pull_enabled();
        let mut normalized_options = config.options.clone();
        let _ = normalized_options.normalize_scope();
        let normalized_scope = normalized_options.has_scope().then(|| ScopeSummary {
            targets: normalized_options.targets.clone(),
            all: normalized_options.all,
            tag: normalized_options.tag.clone(),
            role: normalized_options.role.clone(),
        });
        let instance_id = new_instance_id();
        let started_at = now();
        let initial_policy = config.policy.clone().or_else(|| ctx.policy());
        let policy_slot = Arc::new(RwLock::new(initial_policy));
        let agent_service = config.agent_service.clone();
        let approval_service = config.approval_service.clone();
        let audit_service = config.audit_service.clone();
        let environment = config.runtime_environment.clone().unwrap_or_else(|| {
            nod_infrastructure::capabilities::detect_runtime_environment(&config.node_config)
        });
        let mut capability_registry = config.capability_registry.clone();
        if let Err(error) = nod_infrastructure::capabilities::register_configured_capabilities(
            &mut capability_registry,
            &config.node_config,
        ) {
            tracing::error!(%error, "cannot load configured plugin capability descriptors");
        }
        let mut node_descriptor = config.node_config.descriptor(
            config.version.clone(),
            vec![format!("{NODE_PROTOCOL_NAME}/{NODE_PROTOCOL_VERSION}")],
            &capability_registry,
            &environment,
        );
        if let Some(keypair) = &config.node_keypair {
            node_descriptor.node_id = keypair.node_id().to_hex();
        } else if let Some(node_id) = config.node_identity {
            node_descriptor.node_id = node_id.to_hex();
        }
        let node_descriptor_for_runtime = node_descriptor.clone();
        let build_total_slots = u64::from(config.node_config.build.slots);
        let build_enabled =
            config.node_config.is_build_builder() || !config.node_config.build.adapters.is_empty();
        let build_snapshot = build_enabled.then(|| BuildRuntimeSnapshot {
            worker: config
                .node_config
                .is_build_builder()
                .then_some(BuildWorkerStatus {
                    slots: config.node_config.build.slots,
                    active_slots: 0,
                    active_leases: 0,
                    unacked_results: 0,
                }),
            active_campaigns: 0,
            active_leases: 0,
            active_steps: 0,
            queue_depth: 0,
            active_slots: 0,
            total_slots: build_total_slots,
            campaign_id: None,
            plan_hash: None,
            graph_digest: None,
            verification: None,
            campaign_phase: None,
        });
        let snapshot = Arc::new(RwLock::new(RuntimeSnapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            instance_id: instance_id.clone(),
            pid: std::process::id(),
            version: config.version.clone(),
            started_at,
            lifecycle: Lifecycle::Starting,
            paused: false,
            activity: Activity::Idle,
            schedule: gitops_enabled.then(|| ScheduleSnapshot {
                next_sweep_at: Some(started_at),
                next_gate_at: (config.options.gate_interval_secs > 0).then_some(started_at),
                interval_secs: config.options.interval_secs,
                gate_interval_secs: config.options.gate_interval_secs,
                backoff_until: None,
                backoff_rev: None,
            }),
            integrations: Vec::new(),
            last_cycle: None,
            pending_trigger: None,
            last_gate: None,
            metrics: nod_domain::control::RuntimeMetrics {
                build_total_slots,
                ..nod_domain::control::RuntimeMetrics::default()
            },
            scope: normalized_scope,
            repo: gitops_enabled
                .then(|| format!("{}/{}", config.options.remote, config.options.branch)),
            branch: gitops_enabled.then(|| config.options.branch.clone()),
            flake_path: (!config.flake_path.as_os_str().is_empty())
                .then(|| config.flake_path.display().to_string()),
            state_dir: config.options.state_dir.display().to_string(),
            workers: RuntimeWorkersSnapshot {
                gitops: gitops_enabled,
                integrations: integrations_enabled,
                pull: pull_enabled,
                build: config.node_config.is_build_builder()
                    || !config.node_config.build.adapters.is_empty(),
            },
            rollout: None,
            pull: None,
            build: build_snapshot,
            node_descriptor,
        }));
        let event_bus = EventBus::new(instance_id, event_log, event_broadcast, snapshot.clone());
        let event_bus = match config.event_notify.as_deref() {
            Some(command) if !command.trim().is_empty() => event_bus.with_notify(Arc::new(
                crate::daemon::EventNotifier::spawn(command.to_string()),
            )),
            _ => event_bus,
        };
        let event_bus = Arc::new(event_bus);
        let ctx = Arc::new(ctx.with_event_sink(event_bus.clone()));
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let capability_executor: Arc<RwLock<Option<Arc<dyn CapabilityExecutorPort>>>> =
            Arc::new(RwLock::new(None));
        let live_transports = Arc::new(RwLock::new(None));
        let handle = RuntimeHandle {
            snapshot: snapshot.clone(),
            control: control_tx,
            event_bus: event_bus.clone(),
            policy_slot: policy_slot.clone(),
            agent_service,
            approval_service,
            audit_service,
            capability_executor: capability_executor.clone(),
            live_transports,
            enrollment_metrics: Arc::new(RwLock::new(None)),
            node_config: config.node_config.clone(),
        };
        let _ = node_descriptor_for_runtime;
        Self {
            ctx,
            config,
            snapshot,
            event_bus,
            control_rx,
            handle,
            policy_slot,
            capability_executor,
        }
    }

    /// Returns the observation/control handle before the runtime starts.
    pub fn handle(&self) -> RuntimeHandle {
        self.handle.clone()
    }

    /// Validates options, acquires the runtime lock (and GitOps lock when a
    /// GitOps worker is enabled) and runs the daemon.
    pub async fn run(self) -> Result<(), NodError> {
        let mut options = self.config.options.clone();
        options.normalize_scope()?;
        sync_cycle::validate_options(&options)?;
        let runtime_lock = self.ctx.runtime_lock()?.acquire(&options.state_dir)?;
        let sync_lock = if self.config.gitops_enabled() {
            Some(self.ctx.sync_lock()?.acquire(&options.state_dir)?)
        } else {
            None
        };
        self.run_prepared(&runtime_lock, sync_lock.as_ref()).await
    }

    /// Runs startup and the event loop with the runtime lock (and optional
    /// GitOps lock) already held and options already validated (ADR-048 startup
    /// order: the composition root validates, locks and binds the control
    /// socket before this runs).
    pub async fn run_prepared(
        self,
        _runtime_lock: &LockGuard,
        _gitops_lock: Option<&LockGuard>,
    ) -> Result<(), NodError> {
        let DaemonRuntime {
            ctx,
            config,
            snapshot,
            event_bus,
            mut control_rx,
            handle,
            policy_slot,
            capability_executor: _capability_slot,
        } = self;
        let gitops_enabled = config.gitops_enabled();
        let mut options = config.options.clone();
        options.normalize_scope()?;
        let config = DaemonConfig { options, ..config };
        let enrollment_service = build_daemon_enrollment_service(&config, &ctx, event_bus.clone())?;
        if let Some(service) = &enrollment_service {
            handle.set_enrollment_metrics(service.runtime_metrics_handle());
            if let Some(remote_security) = &config.remote_security {
                remote_security.set_enrollment_gate(service.clone());
            }
        }

        let (activity_tx, mut activity_rx) = mpsc::unbounded_channel::<ActivityResult>();
        let (integration_tx, mut integration_rx) = mpsc::unbounded_channel::<IntegrationEvent>();
        let (startup_tx, mut startup_rx) =
            oneshot::channel::<Result<LoadedIntegrations, NodError>>();
        let startup_task = {
            let startup_ctx = ctx.clone();
            let flake_path = config.flake_path.clone();
            let options = config.options.clone();
            let integrations_enabled = config.integrations_enabled();
            let config_path = config.config_path.clone();
            tokio::spawn(async move {
                let result = async {
                    if gitops_enabled {
                        if flake_path.as_os_str().is_empty() {
                            return Err(NodError::config(
                                "GitOps worker requires a flake path (--flake or gitops.flake_path)",
                            ));
                        }
                        crate::daemon::ownership::preflight(&startup_ctx, &flake_path, &options)
                            .await?;
                        match self_check::execute(&startup_ctx, &flake_path).await
                        {
                            Ok(Some(verdict)) => {
                                tracing::info!(?verdict, "local self-check recorded")
                            }
                            Ok(None) => {}
                            Err(error) => tracing::warn!(%error, "local self-check failed"),
                        }
                    }
                    if integrations_enabled {
                        if flake_path.as_os_str().is_empty() && config_path.is_none() {
                            return Err(NodError::config(
                                "integration reconciliation requires a flake path or --config for declarations",
                            ));
                        }
                        Ok(if gitops_enabled {
                            let verified = latest_verified_revision(&startup_ctx).await?;
                            match verified {
                                Some(revision) => {
                                    let git = startup_ctx.git_port()?;
                                    let head = git.local_head(&flake_path).await?;
                                    if head == revision {
                                        load_snapshot_at_revision(
                                            &startup_ctx,
                                            &flake_path,
                                            config_path.as_deref(),
                                            Some(&revision),
                                        )
                                        .await?
                                    } else {
                                        tracing::info!(
                                            checkout = %head,
                                            verified = %revision,
                                            "integration snapshot waits for the verified checkout"
                                        );
                                        LoadedIntegrations::default()
                                    }
                                }
                                None => {
                                    tracing::info!(
                                        "no verified revision yet; integration snapshot waits for a verified rollout"
                                    );
                                    LoadedIntegrations::default()
                                }
                            }
                        } else {
                            load_local_integrations(
                                &startup_ctx,
                                &flake_path,
                                config_path.as_deref(),
                            )
                            .await?
                        })
                    } else {
                        Ok(LoadedIntegrations::default())
                    }
                }
                .await;
                let _ = startup_tx.send(result);
            })
        };
        let mut startup_task = Some(startup_task);

        let mut paused = false;
        let mut draining = false;
        let mut shutdown_deadline: Option<Instant> = None;
        let mut reload_pending = false;
        let mut pending_trigger: Option<TriggerKind> = None;
        let mut pending_provider_trigger = false;
        let mut observed_head: Option<String> = None;
        let mut supervisor = IntegrationSupervisor::new();
        let mut next_sweep_trigger = TriggerKind::Schedule;
        let mut after_hosts_pending = !gitops_enabled;
        let mut backoff_until_wall: Option<Timestamp> = None;
        let mut backoff_rev: Option<String> = None;
        let mut active: Option<ActiveActivity> = None;
        let mut control_open = true;

        // Startup phase: the handle is available with lifecycle `starting`;
        // control commands are answered while the self-check and provider load
        // run, and `daemon_started` is emitted only once they finish.
        let mut startup_pending = true;
        let mut startup_error: Option<NodError> = None;
        while startup_pending {
            let deadline = shutdown_deadline;
            tokio::select! {
                result = &mut startup_rx => {
                    startup_pending = false;
                    match result {
                        Ok(Ok(loaded)) => supervisor.install(loaded),
                        Ok(Err(error)) => startup_error = Some(error),
                        Err(_) => startup_error = Some(NodError::internal("startup task cancelled")),
                    }
                }
                command = control_rx.recv(), if control_open => match command {
                    Some(command) => handle_startup_control(
                        command,
                        &snapshot,
                        &event_bus,
                        &mut paused,
                        &mut draining,
                        &mut reload_pending,
                        &mut shutdown_deadline,
                    ),
                    None => control_open = false,
                },
                _ = wait_shutdown_deadline(deadline), if deadline.is_some() => {
                    if let Some(task) = startup_task.take() {
                        task.abort();
                        let _ = task.await;
                    }
                    event_bus.emit(Event::DaemonStopped {});
                    if let Err(flush_error) = event_bus.flush() {
                        tracing::warn!(%flush_error, "cannot flush daemon journal during startup shutdown");
                    }
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    return Ok(());
                }
            }
        }
        drop(startup_task.take());
        if let Some(error) = startup_error {
            event_bus.emit(Event::DaemonStopped {});
            if let Err(flush_error) = event_bus.flush() {
                tracing::warn!(%flush_error, "cannot flush daemon journal after startup refusal");
            }
            event_bus.shutdown();
            drain_event_notifications(&event_bus).await;
            return Err(error);
        }
        if draining {
            event_bus.emit(Event::DaemonStopped {});
            event_bus.flush()?;
            event_bus.shutdown();
            drain_event_notifications(&event_bus).await;
            return Ok(());
        }

        if config.node_config.audit.forward.peer.is_some() {
            if !config.node_config.transport.iroh.enabled {
                event_bus.emit(Event::DaemonStopped {});
                let _ = event_bus.flush();
                event_bus.shutdown();
                drain_event_notifications(&event_bus).await;
                return Err(NodError::config(
                    "audit.forward.peer requires transport.iroh to be enabled",
                ));
            }
            if config.node_keypair.is_none() {
                event_bus.emit(Event::DaemonStopped {});
                let _ = event_bus.flush();
                event_bus.shutdown();
                drain_event_notifications(&event_bus).await;
                return Err(NodError::config(
                    "audit.forward.peer requires a configured node identity keypair",
                ));
            }
        }
        let transports = match RuntimeTransports::start(
            &config.node_config,
            config.node_keypair.as_deref(),
        )
        .await
        {
            Ok(transports) => Arc::new(transports),
            Err(error) => {
                event_bus.emit(Event::DaemonStopped {});
                if let Err(flush_error) = event_bus.flush() {
                    tracing::warn!(%flush_error, "cannot flush daemon journal after transport startup refusal");
                }
                event_bus.shutdown();
                drain_event_notifications(&event_bus).await;
                return Err(error);
            }
        };
        if let (Some(router), Some(iroh), Some(keypair)) = (
            ctx.execution_router(),
            transports.iroh(),
            config.node_keypair.clone(),
        ) {
            router.set_remote(Arc::new(IrohRemoteNodePort::new_with_transport(
                config.node_config.clone(),
                keypair,
                iroh.clone(),
            )));
        }
        let mut enrollment_reload_handle: Option<Arc<tokio::sync::Notify>> = None;
        let mut enrollment_worker_task = if config.node_config.enrollment.remote {
            match (config.node_keypair.clone(), transports.iroh().cloned()) {
                (Some(keypair), Some(iroh)) => {
                    let exchange: Arc<dyn EnrollmentExchange> =
                        Arc::new(IrohRemoteNodePort::new_with_transport(
                            config.node_config.clone(),
                            keypair.clone(),
                            iroh,
                        ));
                    let identity_store =
                        Arc::new(FileIdentityStateStore::for_state(&config.options.state_dir));
                    let client = EnrollmentClient::new(
                        config.options.state_dir.clone(),
                        config.node_config.clone(),
                        keypair,
                        identity_store,
                        exchange,
                    )
                    .with_event_sink(event_bus.clone() as Arc<dyn EventSink>)
                    .with_audit_service(config.audit_service.clone());
                    enrollment_reload_handle = Some(client.reload_handle());
                    let (shutdown, shutdown_rx) = watch::channel(false);
                    let join = tokio::spawn(client.run(shutdown_rx));
                    Some(EnrollmentWorkerTask { shutdown, join })
                }
                (None, _) => {
                    event_bus.emit(Event::DaemonStopped {});
                    let _ = event_bus.flush();
                    transports.shutdown().await;
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    return Err(NodError::config(
                        "enrollment.remote requires a configured node identity keypair",
                    ));
                }
                (_, None) => {
                    event_bus.emit(Event::DaemonStopped {});
                    let _ = event_bus.flush();
                    transports.shutdown().await;
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    return Err(NodError::config(
                        "enrollment.remote requires transport.iroh to be enabled",
                    ));
                }
            }
        } else {
            None
        };
        let artifacts = if config.node_config.artifacts.enabled {
            match RuntimeArtifacts::start(
                &config.node_config,
                config.node_keypair.as_deref(),
                transports.iroh(),
            )
            .await
            {
                Ok(artifacts) => Some(artifacts),
                Err(error) => {
                    event_bus.emit(Event::DaemonStopped {});
                    if let Err(flush_error) = event_bus.flush() {
                        tracing::warn!(%flush_error, "cannot flush daemon journal after artifact startup refusal");
                    }
                    transports.shutdown().await;
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let cache_runtime = if config.node_config.cache.enabled {
            let audit: Option<Arc<dyn nod_domain::ports::audit_store::AuditStorePort>> =
                config.audit_service.as_ref().map(|service| {
                    service.clone() as Arc<dyn nod_domain::ports::audit_store::AuditStorePort>
                });
            let events: Option<Arc<dyn EventSink>> = Some(event_bus.clone() as Arc<dyn EventSink>);
            match RuntimeCache::start(
                &config.node_config,
                config.node_keypair.clone(),
                audit,
                events,
                None,
                transports.iroh(),
            )
            .await
            {
                Ok(runtime) => Some(runtime),
                Err(error) => {
                    event_bus.emit(Event::DaemonStopped {});
                    if let Err(flush_error) = event_bus.flush() {
                        tracing::warn!(%flush_error, "cannot flush daemon journal after cache startup refusal");
                    }
                    if let Some(artifacts) = &artifacts {
                        artifacts.shutdown().await;
                    }
                    transports.shutdown().await;
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let store_capability_enabled = config.node_config.capabilities.enabled.iter().any(|id| {
            id.as_str() == nod_domain::capability::builtin::STORE_PULL
                || id.as_str() == nod_domain::capability::builtin::STORE_SERVE
        });
        let store_path_runtime = if config.node_config.store.serve.enabled
            || store_capability_enabled
        {
            match RuntimeStorePath::start(
                &config.node_config,
                config.node_keypair.clone(),
                transports.iroh(),
                Some(event_bus.clone() as Arc<dyn EventSink>),
            )
            .await
            {
                Ok(runtime) => Some(Arc::new(runtime)),
                Err(error) => {
                    event_bus.emit(Event::DaemonStopped {});
                    if let Err(flush_error) = event_bus.flush() {
                        tracing::warn!(%flush_error, "cannot flush daemon journal after store-path startup refusal");
                    }
                    if let Some(artifacts) = &artifacts {
                        artifacts.shutdown().await;
                    }
                    if let Some(cache) = &cache_runtime {
                        cache.shutdown().await;
                    }
                    transports.shutdown().await;
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let mut runtime_ctx = ctx.as_ref().clone();
        if let Some(service) = &enrollment_service {
            runtime_ctx = runtime_ctx.with_enrollment_service(Some(service.clone()));
        }
        if let Some(artifacts) = &artifacts {
            runtime_ctx = runtime_ctx.with_artifact_service(artifacts.service());
        }
        if let Some(store_path) = &store_path_runtime {
            runtime_ctx = runtime_ctx.with_store_path_service(store_path.service());
            if let Ok(stats) = store_path.service().staging_stats().await {
                let active_exports = u64::from(store_path.service().active_exports());
                let staging_bytes = stats.used_bytes.saturating_add(stats.reserved_bytes);
                update_snapshot_runtime(&snapshot, |current| {
                    current.metrics.store_distribution.staging_bytes = staging_bytes;
                    current.metrics.store_distribution.active_exports = active_exports;
                });
            }
        }
        if !config.node_config.build.adapters.is_empty() {
            let (registry, transfer) = rebuild_build_runtime(
                &config.node_config,
                &config.options.state_dir,
                config.node_keypair.as_ref(),
                artifacts.as_ref().map(|runtime| runtime.service()),
                store_path_runtime.as_ref().map(|runtime| runtime.service()),
            )?;
            runtime_ctx = runtime_ctx
                .with_build_registry(registry)
                .with_build_artifacts(transfer);
            if let (Some(iroh), Some(keypair)) = (transports.iroh(), config.node_keypair.clone()) {
                let client = Arc::new(IrohRemoteNodePort::new_with_transport(
                    config.node_config.clone(),
                    keypair,
                    iroh.clone(),
                ));
                runtime_ctx = runtime_ctx.with_build_transport(Arc::new(
                    NodeProtocolBuildTransport::new(client, &config.node_config)?,
                ));
            }
        }
        let build_usage: Option<Arc<dyn BuildUsagePort>> = Some(Arc::new(DaemonBuildUsage {
            snapshot: snapshot.clone(),
        }));
        let build_coordinator = if !config.node_config.build.adapters.is_empty() {
            match (
                runtime_ctx.node_keypair(),
                runtime_ctx.build_state_store(),
                runtime_ctx.build_artifacts(),
                runtime_ctx.build_transport(),
                runtime_ctx.build_registry(),
            ) {
                (
                    Some(keypair),
                    Some(state_store),
                    Some(artifacts),
                    Some(transport),
                    Some(registry),
                ) => {
                    let events: Arc<dyn BuildEventSinkPort> = Arc::new(
                        BuildLifecycleEventBridge::new(event_bus.clone() as Arc<dyn EventSink>),
                    );
                    let audit = config
                        .audit_service
                        .clone()
                        .map(|service| service as Arc<dyn AuditStorePort>);
                    Some(Arc::new(BuildCampaignCoordinator::new(
                        BuildCampaignCoordinatorConfig {
                            keypair,
                            config: config.node_config.build.clone(),
                            binding: BuildNodeBinding {
                                tenant: config.node_config.trust.tenant.clone(),
                                trust_domain: config.node_config.trust.trust_domain.clone(),
                            },
                            state_store,
                            lock: runtime_ctx.build_lock(),
                            artifacts,
                            transport,
                            registry,
                            policy: None,
                            events: Some(events),
                            usage: build_usage.clone(),
                            audit,
                        },
                    )))
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some(coordinator) = &build_coordinator {
            runtime_ctx = runtime_ctx.with_build_coordinator(coordinator.clone());
        }
        let ctx = Arc::new(runtime_ctx);
        handle.set_live_transports(transports.clone());
        let transport_descriptors = transports.descriptors(&config.node_config);

        let mut next_sweep = if gitops_enabled {
            Instant::now()
        } else {
            Instant::now() + Duration::from_secs(24 * 60 * 60)
        };
        let mut next_gate =
            (gitops_enabled && config.options.gate_interval_secs > 0).then(Instant::now);
        let mut lifecycle = Lifecycle::Running;
        update_snapshot_runtime(&snapshot, |current| {
            current.lifecycle = Lifecycle::Running;
            current.paused = paused;
            current.pending_trigger = pending_trigger;
            if gitops_enabled {
                current.schedule = Some(schedule_snapshot(
                    &config.options,
                    next_sweep,
                    next_gate,
                    backoff_until_wall,
                    backoff_rev.clone(),
                ));
            } else {
                current.schedule = None;
            }
            current.integrations = supervisor.snapshots();
            current.node_descriptor.transports = transport_descriptors;
        });
        let runtime_descriptor = snapshot
            .read()
            .map(|current| current.node_descriptor.clone())
            .unwrap_or_default();
        let mut handler_app = ctx.as_ref().clone();
        if let Some(artifacts) = &artifacts {
            handler_app = handler_app.with_artifact_service(artifacts.service());
        }
        if let Some(store_path) = &store_path_runtime {
            handler_app = handler_app.with_store_path_service(store_path.service());
        }
        if let Some(cache) = &cache_runtime {
            handler_app = handler_app
                .with_cache_service(cache.service())
                .with_cache_peer_service(cache.peer_service())
                .with_cache_namespace(cache.namespace().clone())
                .with_cache_http_listen(cache.http_addr().map(|addr| addr.to_string()));
        }
        let handler_ctx = Arc::new(handler_app);
        let local_handler = LocalCapabilityHandler::new(
            handler_ctx.clone(),
            config.flake_path.clone(),
            config.options.state_dir.clone(),
            config.node_config.clone(),
            runtime_descriptor.clone(),
        )
        .with_enforce_capabilities(true)
        .with_enforce_policy(true)
        .with_policy_slot(policy_slot.clone())
        .with_event_source(Arc::new(EventBusQuery(event_bus.clone())));
        if let Err(error) = local_handler.recover_interrupted_operations().await {
            tracing::warn!(%error, "failed to recover interrupted capability journal operations");
        }
        let handler: Arc<dyn CapabilityExecutorPort> = Arc::new(local_handler);
        handle.set_capability_executor(handler.clone());
        if let Err(error) =
            nod_application::use_cases::boot_assessment::reconcile_boot_assessment(&ctx, &handler)
                .await
        {
            tracing::warn!(%error, "boot assessment reconciliation failed");
        }
        if let Some(router) = ctx.execution_router() {
            router.set_local_executor(handler.clone());
            if let Some(store_path) = &store_path_runtime {
                let distribution: Arc<dyn StorePathDistributionPort> = store_path.service();
                router.set_store_distribution(distribution);
            }
            if let Some(keypair) = &config.node_keypair {
                router.set_node_keypair(keypair.clone());
            }
        }
        let build_worker = if config.node_config.is_build_builder() {
            let registry = ctx.build_registry().ok_or_else(|| {
                NodError::config("builder node requires a distributed build adapter registry")
            })?;
            let artifacts = ctx.build_artifacts().ok_or_else(|| {
                NodError::config("builder node requires a build artifact transfer adapter")
            })?;
            let state_store: Arc<dyn BuildBuilderStatePort> = Arc::new(
                PrivateBuildBuilderStateStore::new(&config.options.state_dir),
            );
            let keypair = config
                .node_keypair
                .clone()
                .ok_or_else(|| NodError::config("builder node requires a node identity keypair"))?;
            let events: Arc<dyn BuildEventSinkPort> = Arc::new(BuildLifecycleEventBridge::new(
                event_bus.clone() as Arc<dyn EventSink>,
            ));
            let audit = config
                .audit_service
                .clone()
                .map(|service| service as Arc<dyn AuditStorePort>);
            let worker = Arc::new(
                BuildBuilderWorker::new(BuildBuilderWorkerConfig {
                    keypair,
                    config: config.node_config.build.clone(),
                    binding: BuildNodeBinding {
                        tenant: config.node_config.trust.tenant.clone(),
                        trust_domain: config.node_config.trust.trust_domain.clone(),
                    },
                    coordinator_allowlist: build_coordinator_allowlist(&config.node_config)?,
                    registry,
                    artifacts,
                    state_store,
                    policy: None,
                    events: Some(events),
                    usage: build_usage.clone(),
                    audit,
                })
                .await?,
            );
            worker.recover_after_restart(now()).await?;
            Some(worker)
        } else {
            None
        };
        let builder_handler: Option<Arc<dyn BuildProtocolHandlerPort>> = build_worker
            .clone()
            .map(|worker| worker as Arc<dyn BuildProtocolHandlerPort>);
        let coordinator_handler: Option<Arc<dyn BuildProtocolHandlerPort>> = build_coordinator
            .clone()
            .map(|coordinator| coordinator as Arc<dyn BuildProtocolHandlerPort>);
        let build_handler: Option<Arc<dyn BuildProtocolHandlerPort>> =
            match (builder_handler, coordinator_handler) {
                (None, None) => None,
                (Some(builder), None) => Some(builder),
                (None, Some(coordinator)) => Some(coordinator),
                (Some(builder), Some(coordinator)) => Some(Arc::new(
                    CompositeBuildProtocolHandler::new(Some(builder), Some(coordinator)),
                )),
            };
        let protocol_server = match (transports.iroh(), config.node_keypair.as_ref()) {
            (Some(iroh), Some(keypair)) => {
                let Some(remote_security) = config.remote_security.clone() else {
                    event_bus.emit(Event::DaemonStopped {});
                    let _ = event_bus.flush();
                    if let Some(artifacts) = &artifacts {
                        artifacts.shutdown().await;
                    }
                    if let Some(cache) = &cache_runtime {
                        cache.shutdown().await;
                    }
                    if let Some(store_path) = &store_path_runtime {
                        store_path.shutdown().await;
                    }
                    transports.shutdown().await;
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    return Err(NodError::config(
                        "remote security service is required when Iroh node protocol is enabled",
                    ));
                };
                let enrollment_handler: Option<Arc<dyn EnrollmentProtocolHandlerPort>> =
                    enrollment_service
                        .clone()
                        .map(|service| service as Arc<dyn EnrollmentProtocolHandlerPort>);
                let security = RemoteSecurityService::protocol_context_with_handlers(
                    remote_security,
                    policy_slot.clone(),
                    config.audit_service.clone(),
                    config.audit_forwarder.clone(),
                    Some(event_bus.clone() as Arc<dyn EventSink>),
                    build_handler.clone(),
                    enrollment_handler,
                );
                let cache_peer = cache_runtime.as_ref().map(|cache| {
                    cache.peer_service()
                        as Arc<dyn nod_domain::ports::store_path::StorePathServePort>
                });
                let store_path_handler: Option<Arc<dyn StorePathServePort>> =
                    if store_path_runtime.is_some() || cache_peer.is_some() {
                        Some(Arc::new(StorePathServeRouter::new(
                            store_path_runtime
                                .as_ref()
                                .map(|runtime| runtime.serve_port()),
                            cache_peer,
                        )))
                    } else {
                        None
                    };
                match NodeProtocolServer::start(
                    iroh.clone(),
                    config.node_config.clone(),
                    keypair.clone(),
                    runtime_descriptor,
                    handler.clone(),
                    security,
                    store_path_handler,
                )
                .await
                {
                    Ok(server) => Some(server),
                    Err(error) => {
                        event_bus.emit(Event::DaemonStopped {});
                        if let Err(flush_error) = event_bus.flush() {
                            tracing::warn!(%flush_error, "cannot flush daemon journal after protocol startup refusal");
                        }
                        if let Some(artifacts) = &artifacts {
                            artifacts.shutdown().await;
                        }
                        if let Some(cache) = &cache_runtime {
                            cache.shutdown().await;
                        }
                        if let Some(store_path) = &store_path_runtime {
                            store_path.shutdown().await;
                        }
                        transports.shutdown().await;
                        event_bus.shutdown();
                        drain_event_notifications(&event_bus).await;
                        return Err(error);
                    }
                }
            }
            _ => None,
        };
        let build_transport: Option<Arc<NodeProtocolBuildTransport>> = if build_worker.is_some() {
            match (transports.iroh(), config.node_keypair.clone()) {
                (Some(iroh), Some(keypair)) => {
                    let client = Arc::new(IrohRemoteNodePort::new_with_transport(
                        config.node_config.clone(),
                        keypair,
                        iroh.clone(),
                    ));
                    Some(Arc::new(NodeProtocolBuildTransport::new(
                        client,
                        &config.node_config,
                    )?))
                }
                _ => None,
            }
        } else {
            None
        };
        let mut build_worker_task = if let Some(worker) = build_worker.clone() {
            if let Some(transport) = build_transport.clone() {
                {
                    let worker_slots = config.node_config.build.slots;
                    let (shutdown, mut shutdown_rx) = watch::channel(false);
                    let snapshot_for_worker = snapshot.clone();
                    let join = tokio::spawn(async move {
                        let _ = worker.resend_unacked(transport.as_ref(), now()).await;
                        loop {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            let state = worker.state_snapshot().await;
                            for entry in &state.leases {
                                if entry.status != BuilderLeaseStatus::Queued {
                                    continue;
                                }
                                match worker.execute_lease(&entry.lease.lease_id, now()).await {
                                    Ok(results) => {
                                        for result in results {
                                            let coordinator = entry.lease.coordinator_node_id;
                                            match transport
                                                .send_step_result(coordinator, &result)
                                                .await
                                            {
                                                Ok(ack) => {
                                                    let _ = worker
                                                        .handle_result_ack(&ack, coordinator, now())
                                                        .await;
                                                }
                                                Err(error) => {
                                                    tracing::debug!(%error, "build result delivery failed");
                                                }
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, "build step execution failed");
                                        let coordinator = entry.lease.coordinator_node_id;
                                        match worker
                                            .fail_lease_execution(
                                                &entry.lease.lease_id,
                                                &error,
                                                now(),
                                            )
                                            .await
                                        {
                                            Ok(results) => {
                                                for result in results {
                                                    match transport
                                                        .send_step_result(coordinator, &result)
                                                        .await
                                                    {
                                                        Ok(ack) => {
                                                            let _ = worker
                                                                .handle_result_ack(
                                                                    &ack,
                                                                    coordinator,
                                                                    now(),
                                                                )
                                                                .await;
                                                        }
                                                        Err(error) => {
                                                            tracing::debug!(
                                                                %error,
                                                                "failed build result delivery failed"
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            Err(fail_error) => {
                                                tracing::warn!(
                                                    %fail_error,
                                                    "failed to persist terminal build failure"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            if let Err(error) =
                                worker.resend_unacked(transport.as_ref(), now()).await
                            {
                                tracing::debug!(%error, "build result resend failed");
                            }
                            let state = worker.state_snapshot().await;
                            let active_slots = state.active_slots();
                            let active_leases = state.active_lease_count() as u32;
                            let unacked = state.unacked_results().len() as u32;
                            update_snapshot_runtime(&snapshot_for_worker, |current| {
                                let previous = current.build.clone().unwrap_or_default();
                                current.build = Some(BuildRuntimeSnapshot {
                                    worker: Some(BuildWorkerStatus {
                                        slots: worker_slots,
                                        active_slots,
                                        active_leases,
                                        unacked_results: unacked,
                                    }),
                                    active_leases: previous.active_leases,
                                    ..previous
                                });
                                current.metrics.build_active_slots = u64::from(active_slots);
                                current.metrics.build_total_slots = u64::from(worker_slots);
                            });
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            tokio::select! {
                                changed = shutdown_rx.changed() => {
                                    if changed.is_err() || *shutdown_rx.borrow() {
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                            }
                        }
                    });
                    Some(PullWorkerTask { shutdown, join })
                }
            } else {
                None
            }
        } else {
            None
        };
        let claim_coordinators = if config.node_config.build.pull_mode {
            build_claim_coordinators(&config.node_config)?
        } else {
            Vec::new()
        };
        let mut build_claim_task = if !claim_coordinators.is_empty() {
            match (build_worker.clone(), build_transport.clone()) {
                (Some(worker), Some(transport)) => {
                    let (shutdown, mut shutdown_rx) = watch::channel(false);
                    let join = tokio::spawn(async move {
                        loop {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            for coordinator in &claim_coordinators {
                                if let Err(error) = worker
                                    .claim_work(*coordinator, transport.as_ref(), now())
                                    .await
                                {
                                    tracing::debug!(
                                        %error,
                                        "builder claim request failed"
                                    );
                                }
                            }
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            tokio::select! {
                                changed = shutdown_rx.changed() => {
                                    if changed.is_err() || *shutdown_rx.borrow() {
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                            }
                        }
                    });
                    Some(PullWorkerTask { shutdown, join })
                }
                _ => None,
            }
        } else {
            None
        };
        let mut pull_worker_task = if config.pull_enabled() {
            match config.pull_runtime.clone() {
                Some(runtime) => {
                    let worker = Arc::new(PullPermitWorker::new(
                        handler_ctx.clone(),
                        runtime.clone(),
                        handler.clone(),
                    ));
                    let (shutdown, mut shutdown_rx) = watch::channel(false);
                    let snapshot_for_worker = snapshot.clone();
                    let join = tokio::spawn(async move {
                        let mut processed_total = 0u64;
                        loop {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            match worker.process_pending().await {
                                Ok(count) => {
                                    processed_total = processed_total.saturating_add(count as u64);
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "pull permit worker pass failed");
                                }
                            }
                            let status = worker.status().await;
                            update_snapshot_runtime(&snapshot_for_worker, |current| {
                                current.pull = Some(PullWorkerSnapshot {
                                    status,
                                    processed_this_run: processed_total,
                                });
                            });
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            tokio::select! {
                                changed = shutdown_rx.changed() => {
                                    if changed.is_err() || *shutdown_rx.borrow() {
                                        break;
                                    }
                                }
                                _ = runtime.notified() => {}
                                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                            }
                        }
                    });
                    Some(PullWorkerTask { shutdown, join })
                }
                None => {
                    tracing::warn!(
                        "gitops.pull is enabled but no pull permit runtime was configured"
                    );
                    None
                }
            }
        } else {
            None
        };
        let mut enrollment_cleanup_task = enrollment_service.clone().map(|service| {
            let (shutdown, mut shutdown_rx) = watch::channel(false);
            let join = tokio::spawn(async move {
                loop {
                    if let Err(error) = service.cleanup_tick(now()).await {
                        tracing::warn!(%error, "enrollment cleanup tick failed");
                    }
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                    }
                }
            });
            EnrollmentCleanupTask { shutdown, join }
        });
        let mut audit_forward_task = match config.node_config.audit.forward.peer.as_deref() {
            Some(peer_name) => {
                let peer = configured_audit_peer(&config.node_config, peer_name)?;
                let iroh = transports.iroh().cloned().ok_or_else(|| {
                    NodError::config("audit.forward.peer requires an active Iroh transport")
                })?;
                let keypair = config.node_keypair.clone().ok_or_else(|| {
                    NodError::config("audit.forward.peer requires a node identity keypair")
                })?;
                let forwarder_service = config.audit_forwarder.clone().ok_or_else(|| {
                    NodError::config("audit.forward.peer requires the audit forwarder service")
                })?;
                let sender: Arc<dyn nod_application::remote_security::AuditForwardSender> =
                    Arc::new(IrohRemoteNodePort::new_with_transport(
                        config.node_config.clone(),
                        keypair,
                        iroh.clone(),
                    ));
                let forwarder = Arc::new(AuditForwarder::new(
                    forwarder_service,
                    peer,
                    config.node_config.audit.forward.max_records,
                ));
                let (shutdown, shutdown_rx) = watch::channel(false);
                let join = tokio::spawn(run_audit_forward_loop(
                    forwarder,
                    sender,
                    Duration::from_secs(config.node_config.audit.forward.interval_secs),
                    Duration::from_secs(config.node_config.audit.forward.retry_backoff_secs),
                    Duration::from_secs(config.node_config.audit.forward.max_backoff_secs),
                    shutdown_rx,
                ));
                Some(AuditForwardTask { shutdown, join })
            }
            None => None,
        };
        event_bus.emit(Event::DaemonStarted {
            pid: std::process::id(),
            version: config.version.clone(),
        });
        if paused {
            event_bus.emit(Event::DaemonPaused {});
        }

        loop {
            if draining {
                if shutdown_deadline.is_none() && supervisor.has_running() {
                    abort_integration_runs(&mut supervisor, &snapshot, &event_bus).await;
                }
                if active.is_none() && !supervisor.has_running() {
                    if let Some(handle) = supervisor.snapshot_handle.take() {
                        handle.abort();
                        let _ = handle.await;
                    }
                    supervisor.snapshot_loading = false;
                    event_bus.emit(Event::DaemonStopped {});
                    let flush_result = event_bus.flush();
                    if let Some(task) = build_worker_task.take() {
                        task.shutdown().await;
                    }
                    if let Some(task) = build_claim_task.take() {
                        task.shutdown().await;
                    }
                    if let Some(task) = pull_worker_task.take() {
                        task.shutdown().await;
                    }
                    if let Some(task) = audit_forward_task.take() {
                        task.shutdown().await;
                    }
                    if let Some(task) = enrollment_cleanup_task.take() {
                        task.shutdown().await;
                    }
                    if let Some(task) = enrollment_worker_task.take() {
                        task.shutdown().await;
                    }
                    if let Some(server) = protocol_server {
                        server.shutdown().await;
                    }
                    if let Some(artifacts) = &artifacts {
                        artifacts.shutdown().await;
                    }
                    if let Some(cache) = &cache_runtime {
                        cache.shutdown().await;
                    }
                    if let Some(store_path) = &store_path_runtime {
                        store_path.shutdown().await;
                    }
                    transports.shutdown().await;
                    event_bus.shutdown();
                    drain_event_notifications(&event_bus).await;
                    flush_result?;
                    return Ok(());
                }
            }

            if lifecycle == Lifecycle::Running && !draining {
                if !paused {
                    let manual = pending_provider_trigger;
                    start_due_integrations(
                        &ctx,
                        &config,
                        &snapshot,
                        &event_bus,
                        &integration_tx,
                        &mut supervisor,
                        paused,
                        &mut after_hosts_pending,
                        gitops_enabled,
                        manual,
                        &policy_slot,
                    );
                    if manual {
                        let max_parallel =
                            usize::try_from(config.node_config.integrations.max_parallel.max(1))
                                .unwrap_or(2)
                                .max(1);
                        let all_running = !supervisor.entries.is_empty()
                            && supervisor
                                .entries
                                .iter()
                                .all(|entry| supervisor.running.contains_key(&entry.name));
                        if supervisor.running.len() < max_parallel || all_running {
                            pending_provider_trigger = false;
                        }
                    }
                }
                start_pending_snapshot_load(&ctx, &config, &mut supervisor, &integration_tx);
            }

            if active.is_none() && lifecycle == Lifecycle::Running && !draining {
                if reload_pending {
                    reload_pending = false;
                    if let Some(reload) = &enrollment_reload_handle {
                        reload.notify_one();
                    }
                    active = Some(spawn_reload(
                        &ctx,
                        &config,
                        &snapshot,
                        &activity_tx,
                        None,
                        &policy_slot,
                    ));
                    continue;
                }
                if !paused {
                    if let Some(trigger) = pending_trigger.take() {
                        pending_trigger = None;
                        update_snapshot_runtime(&snapshot, |current| {
                            current.pending_trigger = None;
                        });
                        if let Some(deferral) = daemon_policy_deferral_current(
                            &ctx,
                            &config,
                            &policy_slot,
                            CapabilityId::SyncApply.as_str(),
                            config.options.interval_secs,
                        ) {
                            next_sweep = Instant::now() + deferral.delay;
                            next_sweep_trigger = TriggerKind::Schedule;
                            update_snapshot_runtime(&snapshot, |current| {
                                current.schedule = Some(schedule_snapshot(
                                    &config.options,
                                    next_sweep,
                                    next_gate,
                                    backoff_until_wall,
                                    backoff_rev.clone(),
                                ));
                            });
                            event_bus.emit(Event::CycleDeferred {
                                reason: deferral.reason,
                                until: Some(deferral.until),
                            });
                            continue;
                        }
                        next_sweep_trigger = TriggerKind::Schedule;
                        active = Some(spawn_sweep(
                            &ctx,
                            &config,
                            &snapshot,
                            &activity_tx,
                            trigger,
                            read_policy(&policy_slot),
                        ));
                        continue;
                    }
                }

                let now_instant = Instant::now();
                if let Some(gate_deadline) = next_gate {
                    if gate_deadline <= now_instant {
                        active = Some(spawn_gate(&ctx, &config, &snapshot, &activity_tx));
                        continue;
                    }
                }

                if !paused && gitops_enabled && next_sweep <= now_instant {
                    if let Some(deferral) = daemon_policy_deferral_current(
                        &ctx,
                        &config,
                        &policy_slot,
                        CapabilityId::SyncApply.as_str(),
                        config.options.interval_secs,
                    ) {
                        next_sweep = Instant::now() + deferral.delay;
                        next_sweep_trigger = TriggerKind::Schedule;
                        update_snapshot_runtime(&snapshot, |current| {
                            current.schedule = Some(schedule_snapshot(
                                &config.options,
                                next_sweep,
                                next_gate,
                                backoff_until_wall,
                                backoff_rev.clone(),
                            ));
                        });
                        event_bus.emit(Event::CycleDeferred {
                            reason: deferral.reason,
                            until: Some(deferral.until),
                        });
                        continue;
                    }
                    let trigger = next_sweep_trigger;
                    next_sweep_trigger = TriggerKind::Schedule;
                    active = Some(spawn_sweep(
                        &ctx,
                        &config,
                        &snapshot,
                        &activity_tx,
                        trigger,
                        read_policy(&policy_slot),
                    ));
                    continue;
                }
            }

            enum Wake {
                Control(Option<ControlCommand>),
                Activity(Option<Box<ActivityResult>>),
                Integration(Option<Box<IntegrationEvent>>),
                Timer,
                ShutdownDeadline,
            }
            let shutdown_at = shutdown_deadline;
            let max_parallel = usize::try_from(config.node_config.integrations.max_parallel.max(1))
                .unwrap_or(2)
                .max(1);
            let deadline = if active.is_none() {
                next_wake(
                    next_sweep,
                    next_gate,
                    &supervisor,
                    paused,
                    after_hosts_pending,
                    gitops_enabled,
                    max_parallel,
                )
            } else {
                None
            };
            if !control_open
                && active.is_none()
                && !supervisor.has_running()
                && deadline.is_none()
                && shutdown_at.is_none()
            {
                break;
            }
            let wake = tokio::select! {
                command = control_rx.recv(), if control_open => Wake::Control(command),
                event = integration_rx.recv() => Wake::Integration(event.map(Box::new)),
                done = activity_rx.recv(), if active.is_some() => Wake::Activity(done.map(Box::new)),
                _ = wait_shutdown_deadline(shutdown_at), if shutdown_at.is_some() => Wake::ShutdownDeadline,
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => Wake::Timer,
            };

            match wake {
                Wake::Timer => continue,
                Wake::ShutdownDeadline => {
                    if let Some(activity) = active.take() {
                        tracing::warn!(
                            activity = activity.label(),
                            "service shutdown grace elapsed; aborting active activity"
                        );
                        activity.abort().await;
                        update_snapshot_runtime(&snapshot, |current| {
                            current.activity = Activity::Idle;
                        });
                    }
                    if supervisor.has_running() {
                        tracing::warn!(
                            "service shutdown grace elapsed; aborting integration workers"
                        );
                        abort_integration_runs(&mut supervisor, &snapshot, &event_bus).await;
                    }
                    continue;
                }
                Wake::Integration(None) => continue,
                Wake::Integration(Some(event)) => {
                    match *event {
                        IntegrationEvent::Finished {
                            name,
                            generation,
                            revision,
                            result,
                        } => {
                            let now_wall = now();
                            let now_instant = Instant::now();
                            if supervisor
                                .running
                                .get(&name)
                                .is_some_and(|run| run.generation == generation)
                            {
                                supervisor.running.remove(&name);
                            }
                            if let Some(entry) = supervisor
                                .entries
                                .iter_mut()
                                .find(|entry| entry.name == name && entry.generation == generation)
                            {
                                entry.last_run_at = Some(now_wall);
                                if !result.plan_hash.is_empty() {
                                    entry.last_plan_hash = Some(result.plan_hash.clone());
                                }
                                if result.outcome == IntegrationRunOutcome::Deferred {
                                    entry.schedule.deferred(now_instant);
                                } else if result.task_failed {
                                    let (delay, changed) = entry.schedule.failed(
                                        now_instant,
                                        result.condition.as_deref(),
                                        result.retry_after,
                                    );
                                    if changed {
                                        tracing::warn!(
                                            integration = %name,
                                            detail = %result.detail.clone().unwrap_or_default(),
                                            delay_secs = delay.as_secs(),
                                            "integration reconcile failed; backing off"
                                        );
                                    } else {
                                        tracing::debug!(
                                            integration = %name,
                                            detail = %result.detail.clone().unwrap_or_default(),
                                            "integration reconcile failed again"
                                        );
                                    }
                                } else {
                                    entry.schedule.succeeded(now_instant);
                                }
                                entry.last_outcome = Some(result.outcome);
                            }
                            update_snapshot_runtime(&snapshot, |current| {
                                current.integrations = supervisor.snapshots();
                            });
                            let plan_hash =
                                (!result.plan_hash.is_empty()).then_some(result.plan_hash.clone());
                            let detail = result.detail.clone();
                            event_bus.emit(Event::IntegrationFinished {
                                integration: name,
                                outcome: result.outcome,
                                detail,
                                revision: Some(revision),
                                plan_hash,
                            });
                        }
                        IntegrationEvent::SnapshotLoaded { result } => {
                            supervisor.snapshot_handle = None;
                            supervisor.snapshot_loading = false;
                            match result {
                                Ok(loaded) => {
                                    let revision = loaded.revision.clone();
                                    if let Some(revision) = &revision {
                                        if supervisor.revision.as_deref() == Some(revision.as_str())
                                        {
                                            if supervisor.pending_verified_revision.as_deref()
                                                == Some(revision.as_str())
                                            {
                                                supervisor.pending_verified_revision = None;
                                            }
                                            supervisor.snapshot_retry_at = None;
                                            continue;
                                        }
                                    }
                                    supervisor.install(loaded);
                                    supervisor.snapshot_retry_at = None;
                                    update_snapshot_runtime(&snapshot, |current| {
                                        current.integrations = supervisor.snapshots();
                                    });
                                    if let Some(revision) = revision {
                                        tracing::info!(
                                            revision = %revision,
                                            integrations = supervisor.entries.len(),
                                            "installed verified integration snapshot"
                                        );
                                    }
                                }
                                Err(failure) => {
                                    if failure.retryable {
                                        tracing::info!(
                                            error = %failure.error,
                                            "verified integration snapshot not ready; retrying"
                                        );
                                        supervisor.snapshot_retry_at =
                                            Some(Instant::now() + Duration::from_millis(250));
                                    } else {
                                        tracing::warn!(
                                            error = %failure.error,
                                            "cannot load verified integration snapshot"
                                        );
                                        supervisor.pending_verified_revision = None;
                                        supervisor.snapshot_retry_at = None;
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                Wake::Control(None) => {
                    control_open = false;
                    continue;
                }
                Wake::Control(Some(command)) => {
                    handle_control(
                        command,
                        &snapshot,
                        &event_bus,
                        &ctx,
                        &config,
                        &activity_tx,
                        &mut lifecycle,
                        &mut paused,
                        &mut draining,
                        &mut reload_pending,
                        &mut pending_trigger,
                        &mut pending_provider_trigger,
                        &supervisor,
                        &mut active,
                        &mut next_sweep_trigger,
                        &policy_slot,
                        &mut shutdown_deadline,
                        enrollment_reload_handle.as_ref(),
                    );
                    continue;
                }
                Wake::Activity(None) => {
                    active = None;
                    continue;
                }
                Wake::Activity(Some(result)) => {
                    let finished = active.take();
                    match *result {
                        ActivityResult::Sweep {
                            cycle_id,
                            trigger,
                            started_at,
                            started_instant,
                            result,
                        } => {
                            let duration_ms = u64::try_from(started_instant.elapsed().as_millis())
                                .unwrap_or(u64::MAX);
                            refresh_build_snapshot(&ctx, &snapshot).await;
                            match *result {
                                Ok(report) => {
                                    if let Err(error) = sync_cycle::record_sync_audit(
                                        &ctx,
                                        &report,
                                        Some(duration_ms),
                                    )
                                    .await
                                    {
                                        tracing::error!(
                                            %error,
                                            "failed to record daemon sweep audit entries"
                                        );
                                    }
                                    let wait = if report.backoff_secs > 0 {
                                        report.backoff_secs
                                    } else {
                                        jittered(
                                            config.options.interval_secs,
                                            config.options.jitter_percent,
                                        )
                                    };
                                    next_sweep = Instant::now() + Duration::from_secs(wait);
                                    next_sweep_trigger = TriggerKind::Schedule;
                                    if report.backoff_secs > 0 {
                                        backoff_until_wall = Some(
                                            now()
                                                + chrono::Duration::seconds(
                                                    report.backoff_secs as i64,
                                                ),
                                        );
                                        backoff_rev = Some(report.revision.clone());
                                    } else {
                                        backoff_until_wall = None;
                                        backoff_rev = None;
                                    }
                                    after_hosts_pending = true;
                                    if gitops_enabled
                                        && config.integrations_enabled()
                                        && report.verified
                                        && supervisor.revision.as_deref()
                                            != Some(report.revision.as_str())
                                    {
                                        supervisor.pending_verified_revision =
                                            Some(report.revision.clone());
                                        supervisor.snapshot_retry_at = None;
                                    }
                                    let finished_at = now();
                                    let persisted_rollout = match ctx.gitops_rollout() {
                                        Some(store) => store.load().await.ok().flatten(),
                                        None => None,
                                    };
                                    update_snapshot_runtime(&snapshot, |current| {
                                        current.activity = Activity::Idle;
                                        current.last_cycle =
                                            Some(nod_domain::control::CycleSnapshot {
                                                cycle_id: cycle_id.clone(),
                                                trigger,
                                                started_at,
                                                finished_at,
                                                report: report.clone(),
                                            });
                                        current.rollout = Some(RolloutSummary {
                                            revision: report.revision.clone(),
                                            plan_hash: report.plan_hash.clone(),
                                            applied: report.applied,
                                            verified: report.verified,
                                            hosts_total: report.hosts.len() as u32,
                                            hosts_deployed: report
                                                .hosts
                                                .iter()
                                                .filter(|host| {
                                                    host.result
                                                        == nod_domain::sync::SyncHostResult::Deployed
                                                })
                                                .count()
                                                as u32,
                                            hosts_failed: report
                                                .hosts
                                                .iter()
                                                .filter(|host| host.result.is_failure())
                                                .count()
                                                as u32,
                                            phase: persisted_rollout
                                                .as_ref()
                                                .map(|state| state.phase.as_str().to_string()),
                                            wave_index: persisted_rollout
                                                .as_ref()
                                                .map(|state| state.wave_index),
                                            authority_epoch: persisted_rollout
                                                .as_ref()
                                                .map(|state| state.authority_epoch),
                                            pending_permits: persisted_rollout
                                                .as_ref()
                                                .map(|state| state.pending_permits.len() as u32)
                                                .unwrap_or(0),
                                            finished_at: Some(finished_at),
                                            integrations: persisted_rollout
                                                .as_ref()
                                                .map(|state| {
                                                    state.integrations.values().cloned().collect()
                                                })
                                                .unwrap_or_default(),
                                        });
                                        current.schedule = Some(schedule_snapshot(
                                            &config.options,
                                            next_sweep,
                                            next_gate,
                                            backoff_until_wall,
                                            backoff_rev.clone(),
                                        ));
                                        current.integrations = supervisor.snapshots();
                                        current.metrics.last_cycle_duration_ms = Some(duration_ms);
                                    });
                                }
                                Err(error) => {
                                    tracing::error!("reconciliation cycle failed: {error}");
                                    let wait = jittered(
                                        config.options.interval_secs.max(30),
                                        config.options.jitter_percent,
                                    );
                                    next_sweep = Instant::now() + Duration::from_secs(wait);
                                    next_sweep_trigger = TriggerKind::Schedule;
                                    after_hosts_pending = false;
                                    backoff_until_wall = None;
                                    backoff_rev = None;
                                    update_snapshot_runtime(&snapshot, |current| {
                                        current.activity = Activity::Idle;
                                        current.integrations = supervisor.snapshots();
                                        current.schedule = Some(schedule_snapshot(
                                            &config.options,
                                            next_sweep,
                                            next_gate,
                                            backoff_until_wall,
                                            backoff_rev.clone(),
                                        ));
                                        current.metrics.last_cycle_duration_ms = Some(duration_ms);
                                    });
                                }
                            }
                        }
                        ActivityResult::Gate { result } => {
                            let observed_at = now();
                            let gate_failed = result.is_err();
                            update_snapshot_runtime(&snapshot, |current| {
                                current.metrics.gate_checks =
                                    current.metrics.gate_checks.saturating_add(1);
                                if gate_failed {
                                    current.metrics.gate_failures =
                                        current.metrics.gate_failures.saturating_add(1);
                                }
                            });
                            match result {
                                Ok(head) => {
                                    let previous = observed_head.clone();
                                    let changed = previous.as_deref() != Some(head.as_str());
                                    observed_head = Some(head.clone());
                                    update_snapshot_runtime(&snapshot, |current| {
                                        current.last_gate = Some(GateSnapshot {
                                            observed_at,
                                            head: head.clone(),
                                        });
                                    });
                                    if changed {
                                        event_bus.emit(Event::GateHeadChanged {
                                            previous: previous.clone(),
                                            head: head.clone(),
                                        });
                                        if previous.is_some() {
                                            next_sweep = Instant::now();
                                            next_sweep_trigger = TriggerKind::Gate;
                                        }
                                    }
                                }
                                Err(error) => {
                                    tracing::debug!(%error, "gate remote-head check failed");
                                }
                            }
                            next_gate = Some(
                                Instant::now()
                                    + Duration::from_secs(jittered(
                                        config.options.gate_interval_secs,
                                        config.options.jitter_percent,
                                    )),
                            );
                            update_snapshot_runtime(&snapshot, |current| {
                                current.activity = Activity::Idle;
                                current.schedule = Some(schedule_snapshot(
                                    &config.options,
                                    next_sweep,
                                    next_gate,
                                    backoff_until_wall,
                                    backoff_rev.clone(),
                                ));
                            });
                        }
                        ActivityResult::Reload { result } => {
                            let responder =
                                finished.and_then(|activity| activity.into_reload_responder());
                            match result {
                                Ok(loaded) => {
                                    supervisor.install(loaded.integrations);
                                    if let Ok(mut slot) = policy_slot.write() {
                                        *slot = loaded.policy;
                                    }
                                    let count =
                                        u32::try_from(supervisor.entries.len()).unwrap_or(u32::MAX);
                                    update_snapshot_runtime(&snapshot, |current| {
                                        current.activity = Activity::Idle;
                                        current.integrations = supervisor.snapshots();
                                    });
                                    event_bus.emit(Event::DaemonReloaded {
                                        integrations: count,
                                    });
                                    if let Some(responder) = responder {
                                        let _ = responder.send(Ok(count));
                                    }
                                }
                                Err(error) => {
                                    tracing::error!(
                                        %error,
                                        "reload failed; keeping the previous declaration"
                                    );
                                    update_snapshot_runtime(&snapshot, |current| {
                                        current.activity = Activity::Idle;
                                    });
                                    event_bus.emit(Event::DaemonReloadFailed {
                                        message: error.to_string(),
                                    });
                                    if let Some(responder) = responder {
                                        let _ = responder.send(Err(DaemonControlError::Config(
                                            error.to_string(),
                                        )));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(task) = build_worker_task.take() {
            task.shutdown().await;
        }
        if let Some(task) = build_claim_task.take() {
            task.shutdown().await;
        }
        if let Some(task) = pull_worker_task.take() {
            task.shutdown().await;
        }
        if let Some(task) = audit_forward_task.take() {
            task.shutdown().await;
        }
        if let Some(task) = enrollment_cleanup_task.take() {
            task.shutdown().await;
        }
        if let Some(task) = enrollment_worker_task.take() {
            task.shutdown().await;
        }
        if let Some(handle) = supervisor.snapshot_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(artifacts) = &artifacts {
            artifacts.shutdown().await;
        }
        if let Some(cache) = &cache_runtime {
            cache.shutdown().await;
        }
        transports.shutdown().await;
        Ok(())
    }
}

type BuildRuntimeAdapters = (
    Arc<dyn BuildAdapterRegistryPort>,
    Arc<dyn BuildContentTransferPort>,
);

fn rebuild_build_runtime(
    config: &NodeConfig,
    state_dir: &Path,
    keypair: Option<&Arc<NodeKeypair>>,
    artifact_service: Option<Arc<nod_application::artifacts::ArtifactService>>,
    store_path_service: Option<Arc<nod_application::store_path::StoreDistributionService>>,
) -> Result<BuildRuntimeAdapters, NodError> {
    let build_gc_roots = config
        .artifacts
        .resolved_cache_dir(&config.state)
        .join("gcroots");
    let nix_store = Arc::new(LocalNixStoreAdapter::new(
        config.store.nix_store_root.clone(),
        &build_gc_roots,
    ));
    let mut local_transfer =
        LocalBuildArtifactTransfer::new(build_artifacts_root(state_dir)).with_nix_store(nix_store);
    if let Some(service) = &store_path_service {
        local_transfer = local_transfer.with_store_distribution(service.clone());
    }
    let transfer: Arc<dyn BuildContentTransferPort> = match &artifact_service {
        Some(service) => {
            let mut remote =
                RemoteBuildArtifactTransfer::new(local_transfer).with_artifacts(service.clone());
            if let Some(store) = &store_path_service {
                remote = remote.with_store_distribution(store.clone());
            }
            Arc::new(remote)
        }
        None => Arc::new(local_transfer),
    };
    let registry = InMemoryBuildAdapterRegistry::new();
    for adapter_id in &config.build.adapters {
        if adapter_id.as_str() != nod_infrastructure::build::NIX_ADAPTER_ID {
            return Err(NodError::config(format!(
                "build adapter `{adapter_id}` is not available in this node runtime"
            )));
        }
        let nix_config = NixAdapterConfig::new(build_gc_roots.clone())
            .with_store_root(config.store.nix_store_root.clone());
        let mut adapter = NixBuildAdapter::new(nix_config);
        if let (Some(service), Some(keypair)) = (&store_path_service, keypair) {
            let distribution: Arc<dyn StorePathDistributionPort> = service.clone();
            adapter = adapter.with_execution(distribution, keypair.clone());
        }
        registry
            .register(Arc::new(adapter))
            .map_err(|error| NodError::config(format!("build adapter registration: {error}")))?;
    }
    let registry: Arc<dyn BuildAdapterRegistryPort> = Arc::new(registry);
    Ok((registry, transfer))
}

fn build_claim_coordinators(config: &NodeConfig) -> Result<Vec<NodeId>, NodError> {
    let mut candidates = Vec::new();
    for key in config.build.coordinator_quotas.keys() {
        let raw = key.strip_prefix("node:").unwrap_or(key);
        if let Ok(id) = NodeId::parse_hex(raw) {
            candidates.push(id);
        }
    }
    if let Some(coordinator) = &config.coordinator {
        if coordinator.enabled {
            if let Some(raw) = &coordinator.node_id {
                if let Ok(id) = NodeId::parse_hex(raw) {
                    candidates.push(id);
                }
            }
        }
    }
    if let Some(authority) = &config.authority {
        if let Some(raw) = &authority.coordinator_node_id {
            if let Ok(id) = NodeId::parse_hex(raw) {
                candidates.push(id);
            }
        }
    }
    let peer_ids: Vec<NodeId> = config
        .peers
        .values()
        .filter_map(|peer| peer.node_id().ok())
        .collect();
    candidates.sort();
    candidates.dedup();
    candidates.retain(|id| peer_ids.contains(id));
    Ok(candidates)
}

struct DaemonBuildUsage {
    snapshot: Arc<RwLock<RuntimeSnapshot>>,
}

impl BuildUsagePort for DaemonBuildUsage {
    fn record_usage(&self, record: &BuildUsageRecord) -> Result<(), NodError> {
        record.validate().map_err(NodError::from)?;
        update_snapshot_runtime(&self.snapshot, |current| {
            current.metrics.build_bytes_in = current
                .metrics
                .build_bytes_in
                .saturating_add(record.usage.bytes_in);
            current.metrics.build_bytes_out = current
                .metrics
                .build_bytes_out
                .saturating_add(record.usage.bytes_out);
        });
        Ok(())
    }
}

async fn refresh_build_snapshot(ctx: &AppContext, snapshot: &Arc<RwLock<RuntimeSnapshot>>) {
    let Some(coordinator) = ctx.build_coordinator() else {
        return;
    };
    let Ok(states) = coordinator.list_campaigns().await else {
        return;
    };
    let active_campaigns = states
        .iter()
        .filter(|state| !state.phase.is_terminal())
        .count() as u32;
    let mut active_leases = 0u64;
    let mut active_steps = 0u64;
    let mut queue_depth = 0u64;
    for state in &states {
        active_leases = active_leases.saturating_add(
            state
                .leases
                .iter()
                .filter(|lease| lease.status.is_active())
                .count() as u64,
        );
        for step in state.steps.values() {
            if step.status.has_active_lease() {
                active_steps = active_steps.saturating_add(1);
            }
            if matches!(
                step.status,
                nod_domain::build::BuildStepStatus::Pending
                    | nod_domain::build::BuildStepStatus::Ready
                    | nod_domain::build::BuildStepStatus::Retrying
                    | nod_domain::build::BuildStepStatus::Blocked
            ) {
                queue_depth = queue_depth.saturating_add(1);
            }
        }
    }
    let latest = states.iter().max_by_key(|state| state.updated_at);
    update_snapshot_runtime(snapshot, |current| {
        let previous = current.build.clone().unwrap_or_default();
        current.build = Some(BuildRuntimeSnapshot {
            active_campaigns,
            active_leases,
            active_steps,
            queue_depth,
            campaign_id: latest.map(|state| state.campaign_id.to_string()),
            plan_hash: latest.map(|state| state.plan_hash.to_string()),
            graph_digest: latest.map(|state| state.graph_digest.to_string()),
            verification: latest.map(|state| state.verification.as_str().to_string()),
            campaign_phase: latest.map(|state| state.phase.as_str().to_string()),
            ..previous
        });
        current.metrics.build_active_leases = active_leases;
        current.metrics.build_active_steps = active_steps;
        current.metrics.build_queue_depth = queue_depth;
    });
}

fn build_coordinator_allowlist(config: &NodeConfig) -> Result<Vec<NodeId>, NodError> {
    let mut ids = Vec::new();
    for key in config.build.coordinator_quotas.keys() {
        let raw = key.strip_prefix("node:").unwrap_or(key);
        if let Ok(id) = NodeId::parse_hex(raw) {
            ids.push(id);
        }
    }
    for anchor in &config.trust.trust_anchors {
        if let Ok(id) = NodeId::parse_hex(anchor) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

fn configured_audit_peer(config: &NodeConfig, name: &str) -> Result<NodePeer, NodError> {
    let peer = config.peers.get(name).ok_or_else(|| {
        NodError::config(format!(
            "audit.forward.peer `{name}` is not configured under [peers]"
        ))
    })?;
    Ok(NodePeer {
        host: name.to_string(),
        node_id: Some(peer.node_id()?),
        endpoint: peer.endpoint.clone(),
        expected_capabilities: Vec::new(),
    })
}

struct AuditForwardTask {
    shutdown: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl AuditForwardTask {
    async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.join.await;
    }
}

struct PullWorkerTask {
    shutdown: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl PullWorkerTask {
    async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let mut join = self.join;
        if tokio::time::timeout(SERVICE_SHUTDOWN_GRACE, &mut join)
            .await
            .is_err()
        {
            tracing::warn!(
                "pull worker did not stop within shutdown grace; aborting it \
                 (durable permit state is resumed by the next daemon)"
            );
            join.abort();
            let _ = join.await;
        }
    }
}

struct EnrollmentCleanupTask {
    shutdown: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl EnrollmentCleanupTask {
    async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.join.await;
    }
}

struct EnrollmentWorkerTask {
    shutdown: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl EnrollmentWorkerTask {
    async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.join.await;
    }
}

fn build_daemon_enrollment_service(
    config: &DaemonConfig,
    ctx: &AppContext,
    event_bus: Arc<EventBus>,
) -> Result<Option<Arc<nod_application::enrollment::EnrollmentService>>, NodError> {
    let Some(coordinator) = config
        .node_config
        .coordinator
        .as_ref()
        .filter(|coordinator| coordinator.enrollment.enabled)
    else {
        return Ok(None);
    };
    if !coordinator.enabled {
        return Err(NodError::config(
            "coordinator.enrollment.enabled requires coordinator.enabled = true",
        ));
    }
    let coordinator_id = coordinator.parsed_node_id()?.ok_or_else(|| {
        NodError::config("coordinator.enrollment.enabled requires coordinator.node_id")
    })?;
    let keypair = config.node_keypair.clone().ok_or_else(|| {
        NodError::config("coordinator enrollment requires a node identity keypair")
    })?;
    if coordinator_id != keypair.node_id() {
        return Err(NodError::config(
            "coordinator.node_id must equal the coordinator node identity key",
        ));
    }
    let tenant = config
        .node_config
        .trust
        .tenant
        .clone()
        .ok_or_else(|| NodError::config("coordinator enrollment requires trust.tenant"))?;
    let trust_domain = config
        .node_config
        .trust
        .trust_domain
        .clone()
        .ok_or_else(|| NodError::config("coordinator enrollment requires trust.trust_domain"))?;
    coordinator.enrollment.validate()?;
    let store = FileEnrollmentRegistryStore::new(
        &config.options.state_dir,
        coordinator_id,
        tenant.clone(),
        trust_domain.clone(),
    );
    let audit: Option<Arc<dyn AuditStorePort>> = config
        .audit_service
        .clone()
        .map(|service| service as Arc<dyn AuditStorePort>)
        .or_else(|| ctx.audit_store().ok());
    let service = nod_application::enrollment::EnrollmentService::new(
        keypair,
        coordinator.enrollment.clone(),
        tenant,
        trust_domain,
        Arc::new(store),
        audit,
        Some(event_bus),
    )?;
    Ok(Some(Arc::new(service)))
}

#[derive(Clone, Default)]
struct LoadedIntegrations {
    entries: Vec<IntegrationEntry>,
    revision: Option<String>,
}

#[derive(Clone)]
struct ReloadOutcome {
    integrations: LoadedIntegrations,
    policy: Option<Arc<PolicySet>>,
}

#[derive(Clone)]
struct IntegrationEntry {
    name: String,
    command: PathBuf,
    settings: serde_json::Value,
    desired: Desired,
    apply: bool,
    interval_secs: u64,
    order: IntegrationOrder,
    schedule: IntegrationSchedule,
    policy: Policy,
    env: Vec<String>,
    env_files: Vec<PathBuf>,
    timeout: Duration,
    failure_policy: IntegrationFailurePolicy,
    runs_on: Option<String>,
    depends_on: Vec<String>,
    revision: String,
    generation: u64,
    last_run_at: Option<Timestamp>,
    last_outcome: Option<IntegrationRunOutcome>,
    last_plan_hash: Option<String>,
}

impl IntegrationEntry {
    fn resolved(&self) -> ResolvedIntegration {
        ResolvedIntegration {
            name: self.name.clone(),
            command: self.command.clone(),
            settings: self.settings.clone(),
            desired: Some(self.desired.clone()),
            apply: self.apply,
            interval_secs: self.interval_secs,
            timeout_secs: self.timeout.as_secs(),
            order: self.order,
            env: self.env.clone(),
            env_files: self.env_files.clone(),
            policy: self.policy.clone(),
            depends_on: self.depends_on.clone(),
            failure_policy: self.failure_policy,
            runs_on: self.runs_on.clone(),
        }
    }
}

struct RunningIntegration {
    generation: u64,
    #[allow(dead_code)]
    revision: String,
    #[allow(dead_code)]
    order: IntegrationOrder,
    started_at: Timestamp,
    handle: tokio::task::JoinHandle<()>,
}

enum IntegrationEvent {
    Finished {
        name: String,
        generation: u64,
        revision: String,
        result: Box<IntegrationRunResult>,
    },
    SnapshotLoaded {
        result: Result<LoadedIntegrations, SnapshotLoadFailure>,
    },
}

struct SnapshotLoadFailure {
    error: NodError,
    retryable: bool,
}

struct IntegrationSupervisor {
    entries: Vec<IntegrationEntry>,
    running: std::collections::BTreeMap<String, RunningIntegration>,
    generation: u64,
    revision: Option<String>,
    pending_verified_revision: Option<String>,
    snapshot_loading: bool,
    snapshot_retry_at: Option<Instant>,
    snapshot_handle: Option<tokio::task::JoinHandle<()>>,
}

impl IntegrationSupervisor {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            running: std::collections::BTreeMap::new(),
            generation: 0,
            revision: None,
            pending_verified_revision: None,
            snapshot_loading: false,
            snapshot_retry_at: None,
            snapshot_handle: None,
        }
    }

    fn install(&mut self, loaded: LoadedIntegrations) {
        self.generation = self.generation.saturating_add(1);
        let generation = self.generation;
        let mut entries = loaded.entries;
        for entry in &mut entries {
            entry.generation = generation;
        }
        self.entries = entries;
        self.revision = loaded.revision;
        if let Some(revision) = &self.revision {
            if self.pending_verified_revision.as_deref() == Some(revision.as_str()) {
                self.pending_verified_revision = None;
                self.snapshot_retry_at = None;
            }
        }
    }

    fn has_running(&self) -> bool {
        !self.running.is_empty()
    }

    fn snapshots(&self) -> Vec<IntegrationRuntimeSnapshot> {
        let now_instant = Instant::now();
        let now_wall = now();
        self.entries
            .iter()
            .map(|entry| {
                let running = self.running.get(&entry.name);
                IntegrationRuntimeSnapshot {
                    integration: entry.name.clone(),
                    order: entry.order,
                    apply: entry.apply,
                    interval_secs: entry.interval_secs,
                    next_run_at: wall_deadline(entry.schedule.next_run(), now_instant, now_wall),
                    failures: entry.schedule.failures(),
                    condition: entry.schedule.condition().map(str::to_string),
                    last_run_at: entry.last_run_at,
                    last_outcome: entry.last_outcome,
                    revision: entry.revision.clone(),
                    running: running.is_some(),
                    running_since: running.map(|run| run.started_at),
                    plan_hash: entry.last_plan_hash.clone(),
                }
            })
            .collect()
    }
}

enum ActiveActivityKind {
    Sweep,
    Gate,
    Reload {
        responder: Option<oneshot::Sender<ControlResult<u32>>>,
    },
}

impl ActiveActivityKind {
    fn label(&self) -> &'static str {
        match self {
            ActiveActivityKind::Sweep => "sweep",
            ActiveActivityKind::Gate => "gate",
            ActiveActivityKind::Reload { .. } => "reload",
        }
    }
}

struct ActiveActivity {
    kind: ActiveActivityKind,
    task: tokio::task::JoinHandle<()>,
}

impl ActiveActivity {
    fn new(kind: ActiveActivityKind, task: tokio::task::JoinHandle<()>) -> Self {
        Self { kind, task }
    }

    fn label(&self) -> &'static str {
        self.kind.label()
    }

    fn into_reload_responder(self) -> Option<oneshot::Sender<ControlResult<u32>>> {
        match self.kind {
            ActiveActivityKind::Reload { responder } => responder,
            _ => None,
        }
    }

    async fn abort(self) {
        self.task.abort();
        // Give cancellation a bounded moment to run so cleanup/drop guards of
        // the aborted activity settle before the runtime finishes shutdown.
        let _ = tokio::time::timeout(Duration::from_secs(1), self.task).await;
    }
}

async fn wait_shutdown_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

enum ActivityResult {
    Sweep {
        cycle_id: CycleId,
        trigger: TriggerKind,
        started_at: Timestamp,
        started_instant: Instant,
        result: Box<Result<SyncReport, NodError>>,
    },
    Gate {
        result: Result<String, NodError>,
    },
    Reload {
        result: Result<ReloadOutcome, NodError>,
    },
}

async fn latest_verified_revision(ctx: &AppContext) -> Result<Option<String>, NodError> {
    let Ok(store) = ctx.sync_state() else {
        return Ok(None);
    };
    Ok(store
        .load()
        .await?
        .and_then(|state| state.last_verified_rev))
}

async fn load_snapshot_at_revision(
    ctx: &AppContext,
    flake_path: &Path,
    config_path: Option<&Path>,
    revision: Option<&str>,
) -> Result<LoadedIntegrations, NodError> {
    let port = ctx.integration_declarations()?;
    let snapshot =
        load_integration_snapshot(port.as_ref(), flake_path, config_path, revision).await?;
    let hostname = ctx.system().hostname();
    Ok(build_loaded_integrations(
        snapshot,
        &hostname,
        0,
        Instant::now(),
    ))
}

async fn load_local_integrations(
    ctx: &AppContext,
    flake_path: &Path,
    config_path: Option<&Path>,
) -> Result<LoadedIntegrations, NodError> {
    load_snapshot_at_revision(ctx, flake_path, config_path, None).await
}

async fn load_verified_integrations(
    ctx: &AppContext,
    flake_path: &Path,
    config_path: Option<&Path>,
    verified_revision: &str,
) -> Result<LoadedIntegrations, NodError> {
    let git = ctx.git_port()?;
    let head = git.local_head(flake_path).await?;
    if head != verified_revision {
        return Err(NodError::config(format!(
            "checkout revision `{head}` does not match verified revision `{verified_revision}`"
        )));
    }
    load_snapshot_at_revision(ctx, flake_path, config_path, Some(verified_revision)).await
}

fn build_loaded_integrations(
    snapshot: IntegrationSnapshot,
    hostname: &str,
    generation: u64,
    now_instant: Instant,
) -> LoadedIntegrations {
    let revision = snapshot.revision;
    let mut entries = Vec::new();
    for resolved in snapshot.entries {
        if !resolved.matches_hostname(hostname) {
            continue;
        }
        let Some(desired) = resolved.desired.clone() else {
            tracing::warn!(
                integration = %resolved.name,
                "no desired state declared; integration is not scheduled"
            );
            continue;
        };
        entries.push(IntegrationEntry {
            name: resolved.name,
            command: resolved.command,
            settings: resolved.settings,
            desired,
            apply: resolved.apply,
            interval_secs: resolved.interval_secs,
            order: resolved.order,
            schedule: IntegrationSchedule::new(
                Duration::from_secs(resolved.interval_secs),
                now_instant,
            ),
            policy: resolved.policy,
            env: resolved.env,
            env_files: resolved.env_files,
            timeout: Duration::from_secs(resolved.timeout_secs),
            failure_policy: resolved.failure_policy,
            runs_on: resolved.runs_on,
            depends_on: resolved.depends_on,
            revision: revision.clone(),
            generation,
            last_run_at: None,
            last_outcome: None,
            last_plan_hash: None,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    LoadedIntegrations {
        entries,
        revision: Some(revision),
    }
}

fn start_pending_snapshot_load(
    ctx: &Arc<AppContext>,
    config: &DaemonConfig,
    supervisor: &mut IntegrationSupervisor,
    integration_tx: &mpsc::UnboundedSender<IntegrationEvent>,
) {
    let Some(revision) = supervisor.pending_verified_revision.clone() else {
        return;
    };
    if supervisor.revision.as_deref() == Some(revision.as_str()) {
        supervisor.pending_verified_revision = None;
        supervisor.snapshot_retry_at = None;
        return;
    }
    if supervisor.snapshot_loading {
        return;
    }
    if let Some(retry) = supervisor.snapshot_retry_at {
        if retry > Instant::now() {
            return;
        }
    }
    supervisor.snapshot_loading = true;
    supervisor.snapshot_retry_at = None;
    supervisor.snapshot_handle = Some(spawn_integration_snapshot_load(
        ctx.clone(),
        config.flake_path.clone(),
        config.config_path.clone(),
        revision,
        integration_tx.clone(),
    ));
}

fn spawn_integration_snapshot_load(
    ctx: Arc<AppContext>,
    flake_path: PathBuf,
    config_path: Option<PathBuf>,
    verified_revision: String,
    integration_tx: mpsc::UnboundedSender<IntegrationEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let result: Result<LoadedIntegrations, SnapshotLoadFailure> = async {
            let git = ctx.git_port().map_err(|error| SnapshotLoadFailure {
                error,
                retryable: true,
            })?;
            let head = git
                .local_head(&flake_path)
                .await
                .map_err(|error| SnapshotLoadFailure {
                    error,
                    retryable: true,
                })?;
            if head != verified_revision {
                return Err(SnapshotLoadFailure {
                    error: NodError::config(format!(
                        "checkout revision `{head}` does not match verified revision `{verified_revision}`"
                    )),
                    retryable: true,
                });
            }
            let port = ctx
                .integration_declarations()
                .map_err(|error| SnapshotLoadFailure {
                    error,
                    retryable: false,
                })?;
            let snapshot = load_integration_snapshot(
                port.as_ref(),
                &flake_path,
                config_path.as_deref(),
                Some(&verified_revision),
            )
            .await
            .map_err(|error| SnapshotLoadFailure {
                error,
                retryable: false,
            })?;
            let hostname = ctx.system().hostname();
            Ok(build_loaded_integrations(
                snapshot,
                &hostname,
                0,
                Instant::now(),
            ))
        }
        .await;
        let _ = integration_tx.send(IntegrationEvent::SnapshotLoaded { result });
    })
}

async fn abort_integration_runs(
    supervisor: &mut IntegrationSupervisor,
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    event_bus: &Arc<EventBus>,
) {
    let running = std::mem::take(&mut supervisor.running);
    let mut handles = Vec::new();
    for (name, run) in running {
        run.handle.abort();
        handles.push(run.handle);
        event_bus.emit(Event::IntegrationFinished {
            integration: name,
            outcome: IntegrationRunOutcome::Failed,
            detail: Some("cancelled during daemon shutdown".to_string()),
            revision: Some(run.revision),
            plan_hash: None,
        });
    }
    if !handles.is_empty() {
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            for handle in handles {
                let _ = handle.await;
            }
        })
        .await;
    }
    if let Some(handle) = supervisor.snapshot_handle.take() {
        handle.abort();
        let _ = handle.await;
    }
    supervisor.snapshot_loading = false;
    update_snapshot_runtime(snapshot, |current| {
        current.integrations = supervisor.snapshots();
    });
}

#[allow(clippy::too_many_arguments)]
fn start_due_integrations(
    ctx: &Arc<AppContext>,
    config: &DaemonConfig,
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    event_bus: &Arc<EventBus>,
    integration_tx: &mpsc::UnboundedSender<IntegrationEvent>,
    supervisor: &mut IntegrationSupervisor,
    paused: bool,
    after_hosts_pending: &mut bool,
    gitops_enabled: bool,
    manual: bool,
    policy_slot: &Arc<RwLock<Option<Arc<PolicySet>>>>,
) -> bool {
    if paused {
        return false;
    }
    let max_parallel = usize::try_from(config.node_config.integrations.max_parallel.max(1))
        .unwrap_or(2)
        .max(1);
    let mut changed = false;
    while supervisor.running.len() < max_parallel {
        let now_instant = Instant::now();
        let after_ok = !gitops_enabled || *after_hosts_pending;
        let candidate = supervisor.entries.iter().position(|entry| {
            if supervisor.running.contains_key(&entry.name) {
                return false;
            }
            if manual {
                return true;
            }
            let order_ok = entry.order != IntegrationOrder::AfterHosts || after_ok;
            order_ok && entry.schedule.due(now_instant)
        });
        let Some(index) = candidate else {
            break;
        };
        if !manual {
            let interval = supervisor.entries[index].interval_secs;
            if let Some(deferral) = daemon_policy_deferral_current(
                ctx,
                config,
                policy_slot,
                CapabilityId::IntegrationApply.as_str(),
                interval,
            ) {
                supervisor.entries[index]
                    .schedule
                    .defer_for(now_instant, deferral.delay);
                event_bus.emit(Event::CycleDeferred {
                    reason: deferral.reason,
                    until: Some(deferral.until),
                });
                changed = true;
                continue;
            }
        }
        let entry = supervisor.entries[index].clone();
        let name = entry.name.clone();
        let generation = entry.generation;
        let revision = entry.revision.clone();
        let order = entry.order;
        let started_at = now();
        let spec = entry.resolved();
        event_bus.emit(Event::IntegrationStarted {
            integration: name.clone(),
            revision: Some(revision.clone()),
        });
        let task_tx = integration_tx.clone();
        let task_ctx = ctx.clone();
        let state_dir = config.options.state_dir.clone();
        let task_name = name.clone();
        let task_revision = revision.clone();
        let handle = tokio::spawn(async move {
            let result = execute_integration(&task_ctx, &spec, &state_dir, &task_revision).await;
            let _ = task_tx.send(IntegrationEvent::Finished {
                name: task_name,
                generation,
                revision: task_revision,
                result: Box::new(result),
            });
        });
        supervisor.running.insert(
            name,
            RunningIntegration {
                generation,
                revision,
                order,
                started_at,
                handle,
            },
        );
        changed = true;
    }
    if gitops_enabled && *after_hosts_pending {
        let now_instant = Instant::now();
        let due_after = supervisor.entries.iter().any(|entry| {
            entry.order == IntegrationOrder::AfterHosts
                && !supervisor.running.contains_key(&entry.name)
                && entry.schedule.due(now_instant)
        });
        if !due_after {
            *after_hosts_pending = false;
        }
    }
    if changed {
        update_snapshot_runtime(snapshot, |current| {
            current.integrations = supervisor.snapshots();
        });
    }
    changed
}

fn handle_startup_control(
    command: ControlCommand,
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    event_bus: &Arc<EventBus>,
    paused: &mut bool,
    draining: &mut bool,
    reload_pending: &mut bool,
    shutdown_deadline: &mut Option<Instant>,
) {
    match command {
        ControlCommand::Trigger { respond } => {
            let _ = respond.send(Err(DaemonControlError::Starting));
        }
        ControlCommand::Reload { respond } => {
            let _ = respond.send(Err(DaemonControlError::Starting));
        }
        ControlCommand::Pause { respond } => {
            if *draining {
                let _ = respond.send(Err(DaemonControlError::Draining));
            } else {
                if !*paused {
                    *paused = true;
                    update_snapshot_runtime(snapshot, |current| current.paused = true);
                }
                let _ = respond.send(Ok(()));
            }
        }
        ControlCommand::Resume { respond } => {
            if *draining {
                let _ = respond.send(Err(DaemonControlError::Draining));
            } else {
                if *paused {
                    *paused = false;
                    update_snapshot_runtime(snapshot, |current| current.paused = false);
                }
                let _ = respond.send(Ok(()));
            }
        }
        ControlCommand::ReloadDeferred => {
            if !*draining {
                *reload_pending = true;
            }
        }
        ControlCommand::Drain { respond } => {
            if !*draining {
                *draining = true;
                update_snapshot_runtime(snapshot, |current| {
                    current.lifecycle = Lifecycle::Draining;
                });
                event_bus.emit(Event::DaemonDraining {});
            }
            let _ = respond.send(Ok(()));
        }
        ControlCommand::Shutdown { grace, respond } => {
            if !*draining {
                *draining = true;
                update_snapshot_runtime(snapshot, |current| {
                    current.lifecycle = Lifecycle::Draining;
                });
                event_bus.emit(Event::DaemonDraining {});
            }
            let deadline = Instant::now() + grace;
            *shutdown_deadline = Some(match *shutdown_deadline {
                Some(current) => current.min(deadline),
                None => deadline,
            });
            let _ = respond.send(Ok(()));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_control(
    command: ControlCommand,
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    event_bus: &Arc<EventBus>,
    ctx: &Arc<AppContext>,
    config: &DaemonConfig,
    activity_tx: &mpsc::UnboundedSender<ActivityResult>,
    lifecycle: &mut Lifecycle,
    paused: &mut bool,
    draining: &mut bool,
    reload_pending: &mut bool,
    pending_trigger: &mut Option<TriggerKind>,
    pending_provider_trigger: &mut bool,
    supervisor: &IntegrationSupervisor,
    active: &mut Option<ActiveActivity>,
    next_sweep_trigger: &mut TriggerKind,
    policy_slot: &Arc<RwLock<Option<Arc<PolicySet>>>>,
    shutdown_deadline: &mut Option<Instant>,
    enrollment_reload: Option<&Arc<tokio::sync::Notify>>,
) {
    match command {
        ControlCommand::Trigger { respond } => {
            if *draining || *lifecycle == Lifecycle::Draining {
                let _ = respond.send(Err(DaemonControlError::Draining));
            } else if *lifecycle == Lifecycle::Starting {
                let _ = respond.send(Err(DaemonControlError::Starting));
            } else if *paused {
                let _ = respond.send(Err(DaemonControlError::Paused));
            } else if !config.gitops_enabled() && !config.integrations_enabled() {
                let _ = respond.send(Err(DaemonControlError::InvalidInput(
                    "daemon has no GitOps or integration worker configured".to_string(),
                )));
            } else {
                let integrations_enabled = config.integrations_enabled();
                let has_entries = !supervisor.entries.is_empty();
                let max_parallel =
                    usize::try_from(config.node_config.integrations.max_parallel.max(1))
                        .unwrap_or(2)
                        .max(1);
                let has_unrunning_entry = supervisor
                    .entries
                    .iter()
                    .any(|entry| !supervisor.running.contains_key(&entry.name));
                let can_start_integration = integrations_enabled
                    && has_entries
                    && has_unrunning_entry
                    && supervisor.running.len() < max_parallel;
                if !config.gitops_enabled() && integrations_enabled && !has_entries {
                    let _ = respond.send(Err(DaemonControlError::Config(
                        "daemon has no integration declarations to reconcile".to_string(),
                    )));
                    return;
                }
                if integrations_enabled && has_entries {
                    *pending_provider_trigger = can_start_integration;
                    if config.gitops_enabled() {
                        let sweep_started = if active.is_some() {
                            *pending_trigger = Some(TriggerKind::Manual);
                            update_snapshot_runtime(snapshot, |current| {
                                current.pending_trigger = Some(TriggerKind::Manual);
                            });
                            false
                        } else {
                            *pending_trigger = None;
                            update_snapshot_runtime(snapshot, |current| {
                                current.pending_trigger = None;
                            });
                            *next_sweep_trigger = TriggerKind::Schedule;
                            *active = Some(spawn_sweep(
                                ctx,
                                config,
                                snapshot,
                                activity_tx,
                                TriggerKind::Manual,
                                read_policy(policy_slot),
                            ));
                            true
                        };
                        let outcome = if can_start_integration || sweep_started {
                            TriggerOutcome::Started
                        } else {
                            TriggerOutcome::Queued
                        };
                        let _ = respond.send(Ok(outcome));
                    } else {
                        let outcome = if can_start_integration {
                            TriggerOutcome::Started
                        } else {
                            TriggerOutcome::Queued
                        };
                        let _ = respond.send(Ok(outcome));
                    }
                } else if config.gitops_enabled() {
                    if active.is_some() {
                        *pending_trigger = Some(TriggerKind::Manual);
                        update_snapshot_runtime(snapshot, |current| {
                            current.pending_trigger = Some(TriggerKind::Manual);
                        });
                        let _ = respond.send(Ok(TriggerOutcome::Queued));
                    } else {
                        *pending_trigger = None;
                        update_snapshot_runtime(snapshot, |current| {
                            current.pending_trigger = None;
                        });
                        *next_sweep_trigger = TriggerKind::Schedule;
                        *active = Some(spawn_sweep(
                            ctx,
                            config,
                            snapshot,
                            activity_tx,
                            TriggerKind::Manual,
                            read_policy(policy_slot),
                        ));
                        let _ = respond.send(Ok(TriggerOutcome::Started));
                    }
                } else {
                    let _ = respond.send(Err(DaemonControlError::Config(
                        "daemon has no integration declarations to reconcile".to_string(),
                    )));
                }
            }
        }
        ControlCommand::Pause { respond } => {
            if *draining {
                let _ = respond.send(Err(DaemonControlError::Draining));
            } else {
                if !*paused {
                    *paused = true;
                    update_snapshot_runtime(snapshot, |current| current.paused = true);
                    event_bus.emit(Event::DaemonPaused {});
                }
                let _ = respond.send(Ok(()));
            }
        }
        ControlCommand::Resume { respond } => {
            if *draining {
                let _ = respond.send(Err(DaemonControlError::Draining));
            } else {
                if *paused {
                    *paused = false;
                    update_snapshot_runtime(snapshot, |current| current.paused = false);
                    event_bus.emit(Event::DaemonResumed {});
                }
                let _ = respond.send(Ok(()));
            }
        }
        ControlCommand::Reload { respond } => {
            if *draining {
                let _ = respond.send(Err(DaemonControlError::Draining));
            } else if *lifecycle == Lifecycle::Starting {
                let _ = respond.send(Err(DaemonControlError::Starting));
            } else if let Some(current) = active.as_ref() {
                let _ = respond.send(Err(DaemonControlError::BusyActivity(
                    current.label().to_string(),
                )));
            } else {
                if let Some(reload) = enrollment_reload {
                    reload.notify_one();
                }
                *active = Some(spawn_reload(
                    ctx,
                    config,
                    snapshot,
                    activity_tx,
                    Some(respond),
                    policy_slot,
                ));
            }
        }
        ControlCommand::ReloadDeferred => {
            if *draining {
                return;
            }
            if *lifecycle == Lifecycle::Starting || active.is_some() {
                *reload_pending = true;
            } else {
                *reload_pending = false;
                if let Some(reload) = enrollment_reload {
                    reload.notify_one();
                }
                *active = Some(spawn_reload(
                    ctx,
                    config,
                    snapshot,
                    activity_tx,
                    None,
                    policy_slot,
                ));
            }
        }
        ControlCommand::Drain { respond } => {
            if !*draining {
                *draining = true;
                *lifecycle = Lifecycle::Draining;
                update_snapshot_runtime(snapshot, |current| {
                    current.lifecycle = Lifecycle::Draining;
                });
                event_bus.emit(Event::DaemonDraining {});
            }
            let _ = respond.send(Ok(()));
        }
        ControlCommand::Shutdown { grace, respond } => {
            if !*draining {
                *draining = true;
                *lifecycle = Lifecycle::Draining;
                update_snapshot_runtime(snapshot, |current| {
                    current.lifecycle = Lifecycle::Draining;
                });
                event_bus.emit(Event::DaemonDraining {});
            }
            let deadline = Instant::now() + grace;
            *shutdown_deadline = Some(match *shutdown_deadline {
                Some(current) => current.min(deadline),
                None => deadline,
            });
            let _ = respond.send(Ok(()));
        }
    }
}

fn spawn_sweep(
    ctx: &Arc<AppContext>,
    config: &DaemonConfig,
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    activity_tx: &mpsc::UnboundedSender<ActivityResult>,
    trigger: TriggerKind,
    policy: Option<Arc<PolicySet>>,
) -> ActiveActivity {
    let cycle_id = CycleId::generate();
    let started_at = now();
    let started_instant = Instant::now();
    update_snapshot_runtime(snapshot, |current| {
        current.activity = Activity::Sweep {
            started_at,
            trigger,
            cycle_id: Some(cycle_id.clone()),
            hosts: Vec::new(),
        };
    });
    let activity_tx = activity_tx.clone();
    let base: AppContext = (**ctx).clone();
    let ctx = Arc::new(base.with_policy(policy));
    let flake_path = config.flake_path.clone();
    let options = config.options.clone();
    let cycle_for_task = cycle_id.clone();
    let task = tokio::spawn(async move {
        let result = sync_cycle::cycle(
            &ctx,
            &flake_path,
            &options,
            trigger,
            Some(cycle_for_task.clone()),
        )
        .await;
        let _ = activity_tx.send(ActivityResult::Sweep {
            cycle_id: cycle_for_task,
            trigger,
            started_at,
            started_instant,
            result: Box::new(result),
        });
    });
    ActiveActivity::new(ActiveActivityKind::Sweep, task)
}

fn spawn_gate(
    ctx: &Arc<AppContext>,
    config: &DaemonConfig,
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    activity_tx: &mpsc::UnboundedSender<ActivityResult>,
) -> ActiveActivity {
    let started_at = now();
    update_snapshot_runtime(snapshot, |current| {
        current.activity = Activity::Gate { started_at };
    });
    let activity_tx = activity_tx.clone();
    let ctx = ctx.clone();
    let flake_path = config.flake_path.clone();
    let options = config.options.clone();
    let task = tokio::spawn(async move {
        let result = async {
            ctx.git_port()?
                .remote_head(&flake_path, &options.remote, &options.branch)
                .await
        }
        .await;
        let _ = activity_tx.send(ActivityResult::Gate { result });
    });
    ActiveActivity::new(ActiveActivityKind::Gate, task)
}

fn spawn_reload(
    ctx: &Arc<AppContext>,
    config: &DaemonConfig,
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    activity_tx: &mpsc::UnboundedSender<ActivityResult>,
    responder: Option<oneshot::Sender<ControlResult<u32>>>,
    policy_slot: &Arc<RwLock<Option<Arc<PolicySet>>>>,
) -> ActiveActivity {
    let started_at = now();
    update_snapshot_runtime(snapshot, |current| {
        current.activity = Activity::Reload { started_at };
    });
    let activity_tx = activity_tx.clone();
    let ctx = ctx.clone();
    let flake_path = config.flake_path.clone();
    let config_path = config.config_path.clone();
    let reconcile_integrations = config.integrations_enabled();
    let gitops_enabled = config.gitops_enabled();
    let policy_loader = config.policy_loader.clone();
    let remote_security = config.remote_security.clone();
    let current_policy = read_policy(policy_slot);
    let task = tokio::spawn(async move {
        let result = async {
            let integrations = if reconcile_integrations {
                if gitops_enabled {
                    let verified = latest_verified_revision(&ctx).await?.ok_or_else(|| {
                        NodError::config(
                            "integration snapshot requires a verified checkout revision",
                        )
                    })?;
                    load_verified_integrations(&ctx, &flake_path, config_path.as_deref(), &verified)
                        .await?
                } else {
                    load_local_integrations(&ctx, &flake_path, config_path.as_deref()).await?
                }
            } else {
                LoadedIntegrations::default()
            };
            let mut policy = match policy_loader {
                Some(loader) => {
                    let loaded = loader.load()?;
                    if loaded.is_empty() {
                        None
                    } else {
                        Some(loaded)
                    }
                }
                None => current_policy.as_deref().cloned(),
            };
            if let Some(security) = remote_security.as_ref() {
                if let Some(layer) = security.load_platform_layer(now())? {
                    let base = policy.unwrap_or_default().with_platform(layer);
                    policy = Some(base);
                } else if let Some(existing) = policy.as_mut() {
                    existing.platform = None;
                }
            }
            let policy = policy.map(Arc::new);
            Ok(ReloadOutcome {
                integrations,
                policy,
            })
        }
        .await;
        let _ = activity_tx.send(ActivityResult::Reload { result });
    });
    ActiveActivity::new(ActiveActivityKind::Reload { responder }, task)
}

/// Gives an event notify hook a short moment to deliver queued records on
/// shutdown without holding the daemon open behind a stuck command.
async fn drain_event_notifications(event_bus: &EventBus) {
    if tokio::time::timeout(Duration::from_secs(2), event_bus.shutdown_notifications())
        .await
        .is_err()
    {
        tracing::warn!("event notify hook did not drain before daemon shutdown");
    }
}

fn update_snapshot_runtime(
    snapshot: &Arc<RwLock<RuntimeSnapshot>>,
    update: impl FnOnce(&mut RuntimeSnapshot),
) {
    match snapshot.write() {
        Ok(mut guard) => update(&mut guard),
        Err(poisoned) => update(&mut poisoned.into_inner()),
    }
}

fn wall_deadline(deadline: Instant, now_instant: Instant, now_wall: Timestamp) -> Timestamp {
    if deadline <= now_instant {
        return now_wall;
    }
    let delta = deadline.saturating_duration_since(now_instant);
    let chrono_delta =
        chrono::Duration::from_std(delta).unwrap_or_else(|_| chrono::Duration::zero());
    now_wall + chrono_delta
}

fn schedule_snapshot(
    options: &SyncOptions,
    next_sweep: Instant,
    next_gate: Option<Instant>,
    backoff_until: Option<Timestamp>,
    backoff_rev: Option<String>,
) -> ScheduleSnapshot {
    let now_instant = Instant::now();
    let now_wall = now();
    ScheduleSnapshot {
        next_sweep_at: Some(wall_deadline(next_sweep, now_instant, now_wall)),
        next_gate_at: next_gate.map(|deadline| wall_deadline(deadline, now_instant, now_wall)),
        interval_secs: options.interval_secs,
        gate_interval_secs: options.gate_interval_secs,
        backoff_until,
        backoff_rev,
    }
}

fn next_wake(
    next_sweep: Instant,
    next_gate: Option<Instant>,
    supervisor: &IntegrationSupervisor,
    paused: bool,
    after_hosts_pending: bool,
    gitops_enabled: bool,
    max_parallel: usize,
) -> Option<Instant> {
    let mut wake: Option<Instant> = None;
    let mut consider = |instant: Instant| {
        wake = Some(match wake {
            Some(current) => current.min(instant),
            None => instant,
        });
    };
    if let Some(gate) = next_gate {
        consider(gate);
    }
    if !paused {
        if gitops_enabled {
            consider(next_sweep);
        }
        if supervisor.running.len() < max_parallel {
            for entry in &supervisor.entries {
                if supervisor.running.contains_key(&entry.name) {
                    continue;
                }
                let include = match entry.order {
                    IntegrationOrder::AfterHosts => after_hosts_pending,
                    IntegrationOrder::Independent | IntegrationOrder::BeforeHosts => true,
                };
                if include {
                    consider(entry.schedule.next_run());
                }
            }
        }
    }
    if let Some(retry) = supervisor.snapshot_retry_at {
        consider(retry);
    }
    wake
}

/// Spreads `seconds` by up to `percent` in either direction.
pub fn jittered(seconds: u64, percent: u8) -> u64 {
    if percent == 0 || seconds == 0 {
        return seconds;
    }
    let span = seconds.saturating_mul(u64::from(percent)) / 100;
    if span == 0 {
        return seconds;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::from(duration.subsec_nanos()))
        .unwrap_or(0);
    let offset = nanos % (span.saturating_mul(2).saturating_add(1));
    seconds.saturating_sub(span).saturating_add(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;

    use crate::daemon::{FollowCloseReason, FollowItem};
    use nod_application::contract::ApiError;
    use nod_domain::actor::Actor;
    use nod_domain::control::{Lifecycle, TriggerOutcome};
    use nod_domain::desired::{Desired, DesiredSource};
    use nod_domain::event::EventRecord;
    use nod_domain::governance::{PolicyDocument, PolicySet};
    use nod_domain::health::{DeploymentReport, HealthVerdict};
    use nod_domain::host::{BuilderHost, HostEntity};
    use nod_domain::ownership::Ownership;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::events::{
        EventBroadcastPort, EventLogPort, EventSubscriptionError, EventSubscriptionPort,
    };
    use nod_domain::ports::git::GitPort;
    use nod_domain::ports::integration_runtime::{
        IntegrationDeclaration, IntegrationDeclarationPort, IntegrationStatePort,
        ProviderFactoryPort, ProviderSessionPort,
    };
    use nod_domain::ports::pull_permit::PullPermitStatePort;
    use nod_domain::ports::sync_lock::{LockGuard, RuntimeLockPort, SyncLockPort};
    use nod_domain::ports::sync_state::SyncStatePort;
    use nod_domain::ports::system::SystemPort;
    use nod_domain::provider::RollbackPlan;
    use nod_domain::provider::{
        AppliedChange, ApplyResponse, Change, DesiredResource, Handshake, ObserveResponse,
        ObservedResource, OwnershipMode, PlanResponse,
    };
    use nod_domain::sync::now_secs;
    use nod_domain::sync::SyncState;
    use tokio::sync::Notify;

    struct TestLog {
        records: Mutex<Vec<EventRecord>>,
    }

    impl TestLog {
        fn new() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
            }
        }

        fn records(&self) -> Vec<EventRecord> {
            self.records.lock().unwrap().clone()
        }

        fn kinds(&self) -> Vec<&'static str> {
            self.records()
                .iter()
                .map(|record| record.event.kind())
                .collect()
        }

        fn count(&self, kind: &str) -> usize {
            self.kinds()
                .into_iter()
                .filter(|entry| *entry == kind)
                .count()
        }
    }

    impl EventLogPort for TestLog {
        fn append(&self, record: EventRecord) -> Result<(), NodError> {
            self.records.lock().unwrap().push(record);
            Ok(())
        }

        fn read(
            &self,
            after: Option<&EventCursor>,
            tail: Option<u32>,
            limit: Option<u32>,
        ) -> Result<EventsPage, NodError> {
            let records = self.records.lock().unwrap().clone();
            let latest = records
                .last()
                .map(|record| EventCursor::new(record.instance_id.clone(), record.seq));
            let mut selected = if let Some(cursor) = after {
                let Some(position) = records.iter().position(|record| {
                    record.instance_id == cursor.instance_id && record.seq == cursor.seq
                }) else {
                    return Err(NodError::cursor_expired("missing cursor", None, None));
                };
                records[position + 1..].to_vec()
            } else {
                let tail = tail.map(|value| value as usize).unwrap_or(records.len());
                let start = records.len().saturating_sub(tail);
                records[start..].to_vec()
            };
            let mut truncated = after.is_none() && selected.len() < records.len();
            if let Some(limit) = limit {
                if selected.len() > limit as usize {
                    selected.truncate(limit as usize);
                    truncated = true;
                }
            }
            let next = selected
                .last()
                .map(|record| EventCursor::new(record.instance_id.clone(), record.seq));
            Ok(EventsPage {
                records: selected,
                next_cursor: next,
                latest_cursor: latest,
                truncated,
            })
        }
    }

    struct TestBroadcast {
        sender: tokio::sync::broadcast::Sender<EventRecord>,
    }

    impl TestBroadcast {
        fn new(capacity: usize) -> Self {
            let (sender, _) = tokio::sync::broadcast::channel(capacity.max(1));
            Self { sender }
        }
    }

    struct TestSubscription {
        receiver: tokio::sync::broadcast::Receiver<EventRecord>,
    }

    #[async_trait]
    impl EventSubscriptionPort for TestSubscription {
        async fn recv(&mut self) -> Option<Result<EventRecord, EventSubscriptionError>> {
            match self.receiver.recv().await {
                Ok(record) => Some(Ok(record)),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    Some(Err(EventSubscriptionError::Lagged))
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
            }
        }

        fn try_recv(&mut self) -> Option<Result<EventRecord, EventSubscriptionError>> {
            match self.receiver.try_recv() {
                Ok(record) => Some(Ok(record)),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                    Some(Err(EventSubscriptionError::Lagged))
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => None,
            }
        }
    }

    impl EventBroadcastPort for TestBroadcast {
        fn publish(&self, record: EventRecord) {
            let _ = self.sender.send(record);
        }

        fn subscribe(&self) -> Box<dyn EventSubscriptionPort> {
            Box::new(TestSubscription {
                receiver: self.sender.subscribe(),
            })
        }
    }

    struct TestLock {
        acquire_calls: AtomicUsize,
        release_calls: Arc<AtomicUsize>,
    }

    impl TestLock {
        fn new() -> Self {
            Self {
                acquire_calls: AtomicUsize::new(0),
                release_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    struct TestLockGuard {
        release_calls: Arc<AtomicUsize>,
    }

    impl Drop for TestLockGuard {
        fn drop(&mut self) {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl SyncLockPort for TestLock {
        fn is_held(&self, _state_dir: &Path) -> bool {
            false
        }

        fn acquire(&self, _state_dir: &Path) -> Result<LockGuard, NodError> {
            self.acquire_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(TestLockGuard {
                release_calls: self.release_calls.clone(),
            }))
        }
    }

    impl RuntimeLockPort for TestLock {
        fn is_held(&self, _state_dir: &Path) -> bool {
            false
        }

        fn acquire(&self, _state_dir: &Path) -> Result<LockGuard, NodError> {
            Ok(Box::new(TestLockGuard {
                release_calls: self.release_calls.clone(),
            }))
        }
    }

    struct TestGit {
        local_head: Mutex<String>,
        remote_head: String,
        dirty: bool,
        dirty_error: AtomicBool,
        remote_error: AtomicBool,
        remote_calls: AtomicUsize,
        block_remote: AtomicBool,
        remote_entered: Notify,
        remote_release: Notify,
        remote_cancelled: AtomicBool,
    }

    struct CancelFlag<'a> {
        flag: &'a AtomicBool,
        armed: bool,
    }

    impl Drop for CancelFlag<'_> {
        fn drop(&mut self) {
            if self.armed {
                self.flag.store(true, Ordering::SeqCst);
            }
        }
    }

    impl TestGit {
        fn set_local_head(&self, head: &str) {
            *self.local_head.lock().unwrap() = head.to_string();
        }

        fn new(head: &str) -> Self {
            Self {
                local_head: Mutex::new(head.to_string()),
                remote_head: head.to_string(),
                dirty: false,
                dirty_error: AtomicBool::new(false),
                remote_error: AtomicBool::new(false),
                remote_calls: AtomicUsize::new(0),
                block_remote: AtomicBool::new(false),
                remote_entered: Notify::new(),
                remote_release: Notify::new(),
                remote_cancelled: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl GitPort for TestGit {
        async fn is_dirty(&self, _repo: &Path) -> Result<bool, NodError> {
            if self.dirty_error.load(Ordering::SeqCst) {
                return Err(NodError::deployment("git failed"));
            }
            Ok(self.dirty)
        }

        async fn local_head(&self, _repo: &Path) -> Result<String, NodError> {
            Ok(self.local_head.lock().unwrap().clone())
        }

        async fn remote_head(
            &self,
            _repo: &Path,
            _remote: &str,
            _branch: &str,
        ) -> Result<String, NodError> {
            self.remote_calls.fetch_add(1, Ordering::SeqCst);
            if self.block_remote.swap(false, Ordering::SeqCst) {
                self.remote_entered.notify_one();
                let mut cancel = CancelFlag {
                    flag: &self.remote_cancelled,
                    armed: true,
                };
                self.remote_release.notified().await;
                cancel.armed = false;
            }
            if self.remote_error.load(Ordering::SeqCst) {
                return Err(NodError::deployment("network down"));
            }
            Ok(self.remote_head.clone())
        }

        async fn fetch(&self, _repo: &Path, _remote: &str, _branch: &str) -> Result<(), NodError> {
            Ok(())
        }

        async fn fast_forward(
            &self,
            _repo: &Path,
            _remote: &str,
            _branch: &str,
        ) -> Result<String, NodError> {
            Ok(self.remote_head.clone())
        }

        async fn is_ancestor(
            &self,
            _repo: &Path,
            _ancestor: &str,
            _descendant: &str,
        ) -> Result<bool, NodError> {
            Ok(true)
        }

        async fn verify_signature(&self, _repo: &Path, _rev: &str) -> Result<bool, NodError> {
            Ok(true)
        }
    }

    struct TestSyncState {
        state: Mutex<Option<SyncState>>,
    }

    impl TestSyncState {
        fn new(state: Option<SyncState>) -> Self {
            Self {
                state: Mutex::new(state),
            }
        }
    }

    #[async_trait]
    impl SyncStatePort for TestSyncState {
        async fn load(&self) -> Result<Option<SyncState>, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }

        async fn save(&self, state: &SyncState) -> Result<(), NodError> {
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(())
        }
    }

    struct TestEvaluator {
        hosts: Vec<HostEntity>,
        block_discover: AtomicBool,
        fail_discover: AtomicBool,
        discover_entered: Notify,
        discover_release: Notify,
        discover_calls: AtomicUsize,
    }

    impl TestEvaluator {
        fn new(hosts: Vec<HostEntity>) -> Self {
            Self {
                hosts,
                block_discover: AtomicBool::new(false),
                fail_discover: AtomicBool::new(false),
                discover_entered: Notify::new(),
                discover_release: Notify::new(),
                discover_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl EvaluatorPort for TestEvaluator {
        async fn discover_hosts(
            &self,
            _flake_path: &Path,
            _verbose: bool,
        ) -> Result<Vec<HostEntity>, NodError> {
            self.discover_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_discover.load(Ordering::SeqCst) {
                return Err(NodError::evaluation("eval boom"));
            }
            if self.block_discover.swap(false, Ordering::SeqCst) {
                self.discover_entered.notify_one();
                self.discover_release.notified().await;
            }
            Ok(self.hosts.clone())
        }

        async fn build_toplevel<'a>(
            &self,
            _flake_path: &Path,
            _host_name: &str,
            _closure_attr: Option<String>,
            _builder: Option<&'a BuilderHost>,
            _verbose: bool,
        ) -> Result<PathBuf, NodError> {
            Ok(PathBuf::from("/nix/store/runtime-test"))
        }
    }

    struct TestDeployer;

    #[async_trait]
    impl DeployerPort for TestDeployer {
        async fn check_reachability(&self, _host: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }

        async fn current_closure(&self, _host: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(Some(PathBuf::from("/nix/store/runtime-test")))
        }

        async fn deploy_and_activate(
            &self,
            _host: &HostEntity,
            _closure: &Path,
            _action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            Ok(DeploymentReport::healthy())
        }

        async fn rollback(&self, _host: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }

        async fn observe_health(&self, _host: &HostEntity) -> Result<HealthVerdict, NodError> {
            Ok(HealthVerdict::Healthy)
        }
    }

    struct IntermittentOfflineDeployer;

    #[async_trait]
    impl DeployerPort for IntermittentOfflineDeployer {
        async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError> {
            Ok(host.name == "self")
        }

        async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok((host.name == "self").then(|| PathBuf::from("/nix/store/runtime-test")))
        }

        async fn deploy_and_activate(
            &self,
            _host: &HostEntity,
            _closure: &Path,
            _action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            Ok(DeploymentReport::healthy())
        }

        async fn rollback(&self, _host: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }

        async fn observe_health(&self, _host: &HostEntity) -> Result<HealthVerdict, NodError> {
            Ok(HealthVerdict::Healthy)
        }
    }

    struct TestDeclarations {
        declarations: Mutex<Vec<IntegrationDeclaration>>,
        calls: AtomicUsize,
        fail_next: AtomicBool,
        block: AtomicBool,
        entered: Notify,
        release: Notify,
    }

    impl TestDeclarations {
        fn new(declarations: Vec<IntegrationDeclaration>) -> Self {
            Self {
                declarations: Mutex::new(declarations),
                calls: AtomicUsize::new(0),
                fail_next: AtomicBool::new(false),
                block: AtomicBool::new(false),
                entered: Notify::new(),
                release: Notify::new(),
            }
        }
    }

    #[async_trait]
    impl IntegrationDeclarationPort for TestDeclarations {
        async fn declarations(
            &self,
            _flake_path: &Path,
            _config: Option<&Path>,
        ) -> Result<Vec<IntegrationDeclaration>, NodError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.block.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(NodError::config("reload failed"));
            }
            Ok(self.declarations.lock().unwrap().clone())
        }

        fn resolve_desired(&self, _source: &DesiredSource) -> Result<Desired, NodError> {
            Ok(Desired {
                resources: Vec::new(),
                absent: Vec::new(),
                derive: Vec::new(),
            })
        }
    }

    struct TestProviderState {
        lock_fail: AtomicBool,
        active_locks: Arc<AtomicUsize>,
    }

    struct CountedLock(Arc<AtomicUsize>);

    impl Drop for CountedLock {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl TestProviderState {
        fn new() -> Self {
            Self {
                lock_fail: AtomicBool::new(false),
                active_locks: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn active_locks(&self) -> usize {
            self.active_locks.load(Ordering::SeqCst)
        }
    }

    impl IntegrationStatePort for TestProviderState {
        fn load_ownership(
            &self,
            _state_dir: &Path,
            _provider: &str,
        ) -> Result<Ownership, NodError> {
            Ok(Ownership::default())
        }

        fn save_ownership(&self, _state_dir: &Path, _record: &Ownership) -> Result<(), NodError> {
            Ok(())
        }

        fn save_plan(&self, _state_dir: &Path, _plan: &RollbackPlan) -> Result<(), NodError> {
            Ok(())
        }

        fn load_plan(
            &self,
            _state_dir: &Path,
            _provider: &str,
        ) -> Result<Option<RollbackPlan>, NodError> {
            Ok(None)
        }

        fn clear_plan(&self, _state_dir: &Path, _provider: &str) -> Result<(), NodError> {
            Ok(())
        }

        fn load_revisions(
            &self,
            _state_dir: &Path,
            _integration: &str,
        ) -> Result<Option<nod_domain::integration_revision::IntegrationRevisionHistory>, NodError>
        {
            Ok(None)
        }

        fn save_revisions(
            &self,
            _state_dir: &Path,
            _history: &nod_domain::integration_revision::IntegrationRevisionHistory,
        ) -> Result<(), NodError> {
            Ok(())
        }

        fn acquire_lock(&self, _state_dir: &Path, provider: &str) -> Result<LockGuard, NodError> {
            if self.lock_fail.load(Ordering::SeqCst) {
                return Err(NodError::config(format!("provider `{provider}` is locked")));
            }
            self.active_locks.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountedLock(self.active_locks.clone())))
        }
    }

    #[derive(Debug)]
    struct TestPolicyLoader {
        state: Mutex<Result<PolicySet, String>>,
    }

    impl TestPolicyLoader {
        fn new(policy: PolicySet) -> Self {
            Self {
                state: Mutex::new(Ok(policy)),
            }
        }

        fn set_policy(&self, policy: PolicySet) {
            *self.state.lock().unwrap() = Ok(policy);
        }

        fn set_error(&self, message: &str) {
            *self.state.lock().unwrap() = Err(message.to_string());
        }
    }

    impl PolicyLoaderPort for TestPolicyLoader {
        fn load(&self) -> Result<PolicySet, NodError> {
            match &*self.state.lock().unwrap() {
                Ok(policy) => Ok(policy.clone()),
                Err(message) => Err(NodError::config(message.clone())),
            }
        }
    }

    struct Ports {
        log: Arc<TestLog>,
        broadcast: Arc<TestBroadcast>,
        lock: Arc<TestLock>,
        runtime_lock: Arc<TestLock>,
        git: Arc<TestGit>,
        sync_state: Arc<TestSyncState>,
        evaluator: Arc<TestEvaluator>,
        deployer: Arc<dyn DeployerPort>,
        declarations: Arc<TestDeclarations>,
        integration_state: Arc<TestProviderState>,
    }

    fn idle_state(head: &str) -> SyncState {
        let mut state = SyncState::new("origin/main", "main");
        state.last_applied_rev = Some(head.to_string());
        state.last_verified_rev = Some(head.to_string());
        state.verified_at = Some(now_secs());
        state.last_verification_at = Some(now_secs());
        state
    }

    fn ports() -> Ports {
        Ports {
            log: Arc::new(TestLog::new()),
            broadcast: Arc::new(TestBroadcast::new(64)),
            lock: Arc::new(TestLock::new()),
            runtime_lock: Arc::new(TestLock::new()),
            git: Arc::new(TestGit::new("aaa")),
            sync_state: Arc::new(TestSyncState::new(Some(idle_state("aaa")))),
            evaluator: Arc::new(TestEvaluator::new(vec![gitops_scope_host(
                "self",
                true,
                true,
                &["self"],
            )])),
            deployer: Arc::new(TestDeployer),
            declarations: Arc::new(TestDeclarations::new(Vec::new())),
            integration_state: Arc::new(TestProviderState::new()),
        }
    }

    fn options() -> SyncOptions {
        SyncOptions {
            interval_secs: 60,
            gate_interval_secs: 0,
            jitter_percent: 0,
            concurrency: 1,
            strategy: nod_domain::plan::RolloutStrategy::All,
            targets: vec!["self".to_string()],
            state_dir: PathBuf::from("/tmp/nod-runtime-test-state"),
            ..Default::default()
        }
    }

    fn closed_window_policy(capability: &str) -> PolicyDocument {
        use chrono::Datelike;
        let closed_day = if chrono::Utc::now().weekday() == chrono::Weekday::Mon {
            "Tue"
        } else {
            "Mon"
        };
        PolicyDocument::from_toml_str(&format!(
            r#"version = 1
default = "allow"

[[rules]]
id = "window"
actors = ["*"]
capabilities = ["{capability}"]
effect = "allow"
windows = [{{ days = ["{closed_day}"], start = "00:00", end = "23:59", timezone = "UTC" }}]
"#
        ))
        .unwrap()
    }

    fn runtime_for(
        ports: &Ports,
        options: SyncOptions,
        reconcile_integrations: bool,
    ) -> (DaemonRuntime, RuntimeHandle) {
        runtime_for_policy(ports, options, reconcile_integrations, None)
    }

    fn runtime_for_policy(
        ports: &Ports,
        options: SyncOptions,
        reconcile_integrations: bool,
        policy: Option<Arc<PolicySet>>,
    ) -> (DaemonRuntime, RuntimeHandle) {
        runtime_for_policy_loader(ports, options, reconcile_integrations, policy, None)
    }

    fn runtime_for_policy_loader(
        ports: &Ports,
        options: SyncOptions,
        reconcile_integrations: bool,
        policy: Option<Arc<PolicySet>>,
        policy_loader: Option<Arc<dyn PolicyLoaderPort>>,
    ) -> (DaemonRuntime, RuntimeHandle) {
        let ctx = AppContext::new(
            ports.evaluator.clone(),
            ports.deployer.clone(),
            ports.deployer.clone(),
        )
        .with_git_port(ports.git.clone())
        .with_sync_state(ports.sync_state.clone())
        .with_sync_lock(ports.lock.clone())
        .with_runtime_lock(ports.runtime_lock.clone())
        .with_integration_declarations(ports.declarations.clone())
        .with_integration_state(ports.integration_state.clone());
        let config = DaemonConfig::new("/flake", options)
            .with_reconcile_integrations(reconcile_integrations)
            .with_policy(policy)
            .with_policy_loader(policy_loader);
        let runtime = DaemonRuntime::new(ctx, config, ports.log.clone(), ports.broadcast.clone());
        let handle = runtime.handle();
        (runtime, handle)
    }

    fn runtime_for_with_node_config(
        ports: &Ports,
        options: SyncOptions,
        reconcile_integrations: bool,
        node_config: NodeConfig,
        flake_path: &str,
    ) -> (DaemonRuntime, RuntimeHandle) {
        let ctx = AppContext::new(
            ports.evaluator.clone(),
            ports.deployer.clone(),
            ports.deployer.clone(),
        )
        .with_git_port(ports.git.clone())
        .with_sync_state(ports.sync_state.clone())
        .with_sync_lock(ports.lock.clone())
        .with_runtime_lock(ports.runtime_lock.clone())
        .with_integration_declarations(ports.declarations.clone())
        .with_integration_state(ports.integration_state.clone());
        let config = DaemonConfig::new(flake_path, options)
            .with_reconcile_integrations(reconcile_integrations)
            .with_node_config(node_config);
        let runtime = DaemonRuntime::new(ctx, config, ports.log.clone(), ports.broadcast.clone());
        let handle = runtime.handle();
        (runtime, handle)
    }

    fn provider_declaration(name: &str, order: IntegrationOrder) -> IntegrationDeclaration {
        IntegrationDeclaration {
            name: name.to_string(),
            command: PathBuf::from("/bin/true"),
            settings: serde_json::Value::Object(serde_json::Map::new()),
            desired: Some(DesiredSource::Inline(Desired {
                resources: Vec::new(),
                absent: Vec::new(),
                derive: Vec::new(),
            })),
            apply: false,
            interval_secs: 300,
            timeout_secs: 5,
            order,
            env: Vec::new(),
            env_files: Vec::new(),
            policy: Policy::default(),
            depends_on: Vec::new(),
            failure_policy: nod_domain::provider::IntegrationFailurePolicy::Abort,
            runs_on: None,
        }
    }

    async fn wait_until<F: Fn() -> bool>(condition: F, label: &str) {
        for _ in 0..10_000 {
            if condition() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("timed out waiting for {label}");
    }

    async fn wait_running_idle(handle: &RuntimeHandle, log: &TestLog) {
        wait_until(
            || {
                let snapshot = handle.snapshot();
                snapshot.lifecycle == Lifecycle::Running && snapshot.activity == Activity::Idle
            },
            "runtime running and idle",
        )
        .await;
        let _ = log;
    }

    #[tokio::test]
    async fn control_policy_is_exposed_from_daemon_config() {
        let ports = ports();
        let policy = Arc::new(PolicySet::from(
            PolicyDocument::from_toml_str(
                "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"t\"\nactors = [\"user:philipp\"]\ncapabilities = [\"daemon_trigger\"]\neffect = \"allow\"\n",
            )
            .unwrap(),
        ));
        let (runtime, handle) = runtime_for_policy(&ports, options(), false, Some(policy));
        assert!(handle.control_policy().is_some());
        drop(runtime);
    }

    #[tokio::test]
    async fn invalid_options_fail_before_acquiring_the_lock() {
        let ports = ports();
        let mut opts = options();
        opts.interval_secs = 5;
        let (runtime, _handle) = runtime_for(&ports, opts, false);
        let error = runtime.run().await.unwrap_err();
        assert!(error.to_string().contains("--interval"));
        assert_eq!(ports.lock.acquire_calls.load(Ordering::SeqCst), 0);
        assert!(ports.log.records().is_empty());
    }

    #[tokio::test]
    async fn startup_orders_lock_self_check_providers_and_daemon_started() {
        let ports = ports();
        ports.evaluator.block_discover.store(true, Ordering::SeqCst);
        ports.declarations.block.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), true);
        let task = tokio::spawn(runtime.run());

        ports.evaluator.discover_entered.notified().await;
        assert_eq!(handle.snapshot().lifecycle, Lifecycle::Starting);
        assert_eq!(ports.lock.acquire_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ports.declarations.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            handle.trigger().await.unwrap_err(),
            DaemonControlError::Starting
        );
        assert_eq!(ports.log.count("daemon_started"), 0);

        ports.evaluator.discover_release.notify_one();
        ports.declarations.entered.notified().await;
        assert_eq!(handle.snapshot().lifecycle, Lifecycle::Starting);
        assert_eq!(ports.log.count("daemon_started"), 0);
        ports.declarations.release.notify_one();

        wait_until(
            || handle.snapshot().lifecycle == Lifecycle::Running,
            "lifecycle running",
        )
        .await;
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.schema_version, 1);
        assert_eq!(snapshot.version, env!("CARGO_PKG_VERSION"));
        let schedule = snapshot.schedule.as_ref().expect("gitops schedule");
        assert!(schedule.next_sweep_at.is_some());
        assert_eq!(schedule.interval_secs, 60);
        assert_eq!(schedule.gate_interval_secs, 0);
        let started = ports
            .log
            .records()
            .into_iter()
            .find(|record| record.event.kind() == "daemon_started")
            .expect("daemon_started emitted");
        assert_eq!(started.seq, 1);
        assert!(matches!(started.event, Event::DaemonStarted { .. }));

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
        let kinds = ports.log.kinds();
        assert!(kinds.contains(&"daemon_draining"));
        assert!(kinds.contains(&"daemon_stopped"));
    }

    fn gitops_scope_host(name: &str, is_self: bool, enable: bool, targets: &[&str]) -> HostEntity {
        let mut host = HostEntity::new(name, "127.0.0.1", is_self);
        host.nod_config.daemon.enable = enable;
        host.nod_config.node = Some(NodeConfig {
            gitops: Some(nod_domain::node_config::GitOpsConfig {
                targets: targets.iter().map(|value| value.to_string()).collect(),
                ..Default::default()
            }),
            ..Default::default()
        });
        host
    }

    fn declared_daemon_host(
        name: &str,
        is_self: bool,
        enable: bool,
        targets: &[&str],
    ) -> HostEntity {
        gitops_scope_host(name, is_self, enable, targets)
    }

    #[tokio::test]
    async fn startup_refuses_scope_mismatch_and_emits_daemon_stopped() {
        let mut ports = ports();
        ports.evaluator = Arc::new(TestEvaluator::new(vec![declared_daemon_host(
            "self",
            true,
            true,
            &["declared"],
        )]));
        let mut opts = options();
        opts.all = false;
        opts.targets = vec!["runtime".to_string()];
        let (runtime, _handle) = runtime_for(&ports, opts, false);
        let error = runtime.run().await.unwrap_err();
        match error {
            NodError::Refused { code, hosts, .. } => {
                assert_eq!(code, "ownership.scope_mismatch");
                assert!(hosts.is_empty());
            }
            other => panic!("expected ownership refusal, got {other:?}"),
        }
        let kinds = ports.log.kinds();
        assert!(!kinds.contains(&"daemon_started"));
        assert!(kinds.contains(&"daemon_stopped"));
    }

    #[tokio::test]
    async fn startup_refuses_overlapping_declared_scope_and_emits_daemon_stopped() {
        let mut ports = ports();
        ports.evaluator = Arc::new(TestEvaluator::new(vec![
            declared_daemon_host("self", true, true, &["web-01"]),
            declared_daemon_host("other", false, true, &["web-01"]),
        ]));
        let mut opts = options();
        opts.all = false;
        opts.targets = vec!["web-01".to_string()];
        let (runtime, _handle) = runtime_for(&ports, opts, false);
        let error = runtime.run().await.unwrap_err();
        match error {
            NodError::Refused { code, hosts, .. } => {
                assert_eq!(code, "ownership.overlap");
                assert_eq!(hosts, vec!["other"]);
            }
            other => panic!("expected ownership refusal, got {other:?}"),
        }
        let kinds = ports.log.kinds();
        assert!(!kinds.contains(&"daemon_started"));
        assert!(kinds.contains(&"daemon_stopped"));
    }

    #[tokio::test]
    async fn startup_fails_closed_on_discovery_failure_and_emits_daemon_stopped() {
        let ports = ports();
        ports.evaluator.fail_discover.store(true, Ordering::SeqCst);
        let (runtime, _handle) = runtime_for(&ports, options(), false);
        let error = runtime.run().await.unwrap_err();
        match error {
            NodError::Config { detail } => {
                assert!(detail.contains("ownership preflight failed"), "{detail}");
                assert!(detail.contains("eval boom"), "{detail}");
            }
            other => panic!("expected config error, got {other:?}"),
        }
        let kinds = ports.log.kinds();
        assert!(!kinds.contains(&"daemon_started"));
        assert!(kinds.contains(&"daemon_stopped"));
    }

    #[tokio::test]
    async fn trigger_idle_starts_a_manual_sweep() {
        let ports = ports();
        let (runtime, handle) = runtime_for(&ports, options(), false);
        let task = tokio::spawn(runtime.run());
        wait_running_idle(&handle, &ports.log).await;
        wait_until(|| ports.log.count("cycle_finished") >= 1, "initial sweep").await;

        let outcome = handle.trigger().await.unwrap();
        assert_eq!(outcome, TriggerOutcome::Started);
        wait_until(|| ports.log.count("cycle_finished") >= 2, "manual sweep").await;
        let started: Vec<TriggerKind> = ports
            .log
            .records()
            .into_iter()
            .filter_map(|record| match record.event {
                Event::CycleStarted { trigger, .. } => Some(trigger),
                _ => None,
            })
            .collect();
        assert_eq!(started, vec![TriggerKind::Schedule, TriggerKind::Manual]);
        wait_until(
            || {
                let metrics = &handle.snapshot().metrics;
                metrics.cycles_finished >= 2 && metrics.last_cycle_duration_ms.is_some()
            },
            "cycle metrics recorded",
        )
        .await;
        let metrics = handle.snapshot().metrics;
        assert_eq!(metrics.cycles_started, 2);
        assert_eq!(metrics.cycles_finished, 2);
        assert!(metrics.events_emitted >= 4);

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn trigger_while_busy_queues_one_coalesced_pending_trigger() {
        let ports = ports();
        ports.git.block_remote.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), false);
        let task = tokio::spawn(runtime.run());

        ports.git.remote_entered.notified().await;
        wait_until(
            || matches!(handle.snapshot().activity, Activity::Sweep { .. }),
            "sweep activity",
        )
        .await;
        assert_eq!(handle.trigger().await.unwrap(), TriggerOutcome::Queued);
        assert_eq!(handle.snapshot().pending_trigger, Some(TriggerKind::Manual));
        assert_eq!(handle.trigger().await.unwrap(), TriggerOutcome::Queued);
        assert_eq!(handle.snapshot().pending_trigger, Some(TriggerKind::Manual));

        ports.git.remote_release.notify_one();
        wait_until(
            || ports.log.count("cycle_finished") >= 2,
            "queued manual sweep",
        )
        .await;
        let triggers: Vec<TriggerKind> = ports
            .log
            .records()
            .into_iter()
            .filter_map(|record| match record.event {
                Event::CycleStarted { trigger, .. } => Some(trigger),
                _ => None,
            })
            .collect();
        assert_eq!(triggers, vec![TriggerKind::Schedule, TriggerKind::Manual]);
        assert_eq!(handle.snapshot().pending_trigger, None);

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pause_during_activity_finishes_it_without_starting_another_sweep() {
        let ports = ports();
        ports.git.block_remote.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), false);
        let task = tokio::spawn(runtime.run());

        ports.git.remote_entered.notified().await;
        handle.pause().await.unwrap();
        assert!(handle.snapshot().paused);
        ports.git.remote_release.notify_one();
        wait_until(|| ports.log.count("cycle_finished") >= 1, "sweep finishes").await;
        wait_until(
            || handle.snapshot().activity == Activity::Idle,
            "activity idle",
        )
        .await;
        assert_eq!(ports.log.count("cycle_started"), 1);
        assert!(handle.snapshot().paused);
        assert_eq!(
            handle.trigger().await.unwrap_err(),
            DaemonControlError::Paused
        );

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn gate_keeps_running_while_paused_and_no_sweep_starts() {
        let ports = ports();
        ports.evaluator.block_discover.store(true, Ordering::SeqCst);
        let mut opts = options();
        opts.gate_interval_secs = 5;
        let (runtime, handle) = runtime_for(&ports, opts, false);
        let task = tokio::spawn(runtime.run());

        ports.evaluator.discover_entered.notified().await;
        handle.pause().await.unwrap();
        ports.evaluator.discover_release.notify_one();
        wait_until(
            || handle.snapshot().lifecycle == Lifecycle::Running,
            "running",
        )
        .await;
        wait_until(
            || ports.git.remote_calls.load(Ordering::SeqCst) >= 1,
            "first gate check",
        )
        .await;
        assert_eq!(ports.log.count("cycle_started"), 0);
        assert!(handle.snapshot().last_gate.is_some());

        tokio::time::advance(Duration::from_secs(5)).await;
        wait_until(
            || ports.git.remote_calls.load(Ordering::SeqCst) >= 2,
            "second gate check",
        )
        .await;
        wait_until(
            || handle.snapshot().metrics.gate_checks >= 2,
            "gate metrics recorded",
        )
        .await;
        assert_eq!(ports.log.count("cycle_started"), 0);
        assert_eq!(ports.log.count("gate_head_changed"), 1);
        let metrics = handle.snapshot().metrics;
        assert!(metrics.gate_checks >= 2);
        assert_eq!(metrics.gate_failures, 0);

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn resume_reevaluates_due_work_respecting_backoff() {
        let ports = ports();
        ports.git.remote_error.store(true, Ordering::SeqCst);
        ports.sync_state.state.lock().unwrap().take();
        let (runtime, handle) = runtime_for(&ports, options(), false);
        let task = tokio::spawn(runtime.run());

        wait_until(
            || ports.log.count("cycle_finished") >= 1,
            "failed cycle finishes",
        )
        .await;
        wait_until(
            || handle.snapshot().activity == Activity::Idle,
            "activity idle",
        )
        .await;
        assert_eq!(ports.log.count("cycle_started"), 1);
        assert!(handle
            .snapshot()
            .schedule
            .as_ref()
            .is_some_and(|schedule| schedule.backoff_until.is_some()));

        handle.pause().await.unwrap();
        handle.resume().await.unwrap();
        tokio::time::advance(Duration::from_secs(29)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(ports.log.count("cycle_started"), 1);

        tokio::time::advance(Duration::from_secs(2)).await;
        wait_until(
            || ports.log.count("cycle_started") >= 2,
            "sweep starts after backoff",
        )
        .await;

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reload_updates_policy_atomically_and_invalid_policy_keeps_last_known_good() {
        let ports = ports();
        let allow = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                r#"version = 1
default = "deny"

[[rules]]
id = "allow-sync"
actors = ["*"]
capabilities = ["sync_apply"]
effect = "allow"
"#,
            )
            .unwrap(),
        );
        let deny = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                r#"version = 1
default = "deny"

[[rules]]
id = "deny-sync"
actors = ["*"]
capabilities = ["sync_apply"]
effect = "deny"
"#,
            )
            .unwrap(),
        );
        let loader = Arc::new(TestPolicyLoader::new(allow.clone()));
        let (runtime, handle) = runtime_for_policy_loader(
            &ports,
            options(),
            false,
            Some(Arc::new(allow.clone())),
            Some(loader.clone()),
        );
        let task = tokio::spawn(runtime.run());
        wait_running_idle(&handle, &ports.log).await;

        let actor = Actor::default();
        let allowed = |handle: &RuntimeHandle| {
            evaluate_policy(
                &actor,
                handle.control_policy().as_deref(),
                "sync_apply",
                &[],
                now(),
            )
            .is_ok()
        };
        assert!(allowed(&handle));

        loader.set_policy(deny.clone());
        handle.reload().await.unwrap();
        wait_until(
            || ports.log.count("daemon_reloaded") == 1,
            "daemon_reloaded after policy reload",
        )
        .await;
        assert!(!allowed(&handle));

        loader.set_error("invalid system policy");
        let error = handle.reload().await.unwrap_err();
        assert!(matches!(error, DaemonControlError::Config(_)));
        wait_until(
            || ports.log.count("daemon_reload_failed") == 1,
            "daemon_reload_failed for invalid policy",
        )
        .await;
        // Last-known-good policy remains active after a failed reload.
        assert!(!allowed(&handle));
        assert!(handle.control_policy().is_some());

        loader.set_policy(allow);
        handle.reload().await.unwrap();
        wait_until(
            || ports.log.count("daemon_reloaded") == 2,
            "daemon_reloaded after fixed policy",
        )
        .await;
        assert!(allowed(&handle));

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reload_returns_provider_count_and_failure_is_observable() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "example",
            IntegrationOrder::AfterHosts,
        )]));
        ports.evaluator.block_discover.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), true);
        let task = tokio::spawn(runtime.run());

        ports.evaluator.discover_entered.notified().await;
        handle.pause().await.unwrap();
        ports.evaluator.discover_release.notify_one();
        wait_until(
            || handle.snapshot().lifecycle == Lifecycle::Running,
            "running",
        )
        .await;
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.integrations.len(), 1);
        assert_eq!(snapshot.integrations[0].integration, "example");
        assert_eq!(snapshot.integrations[0].order, IntegrationOrder::AfterHosts);
        assert_eq!(snapshot.integrations[0].interval_secs, 300);
        assert_eq!(snapshot.integrations[0].failures, 0);
        assert!(snapshot.integrations[0]
            .next_run_at
            .to_rfc3339()
            .contains('T'));

        let count = handle.reload().await.unwrap();
        assert_eq!(count, 1);
        wait_until(
            || ports.log.count("daemon_reloaded") == 1,
            "daemon_reloaded",
        )
        .await;
        assert_eq!(ports.declarations.calls.load(Ordering::SeqCst), 2);

        ports.declarations.fail_next.store(true, Ordering::SeqCst);
        let error = handle.reload().await.unwrap_err();
        assert!(matches!(error, DaemonControlError::Config(_)));
        wait_until(
            || ports.log.count("daemon_reload_failed") == 1,
            "daemon_reload_failed",
        )
        .await;
        assert_eq!(handle.snapshot().integrations.len(), 1);

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reload_while_busy_errors_and_sighup_is_deferred() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "example",
            IntegrationOrder::AfterHosts,
        )]));
        ports.git.block_remote.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), true);
        let task = tokio::spawn(runtime.run());

        ports.git.remote_entered.notified().await;
        wait_until(
            || matches!(handle.snapshot().activity, Activity::Sweep { .. }),
            "sweep activity",
        )
        .await;
        let error = handle.reload().await.unwrap_err();
        let api = ApiError::from(error);
        assert_eq!(api.body.code, "daemon.busy");
        assert_eq!(api.body.details.unwrap()["activity"], "sweep");
        assert_eq!(ports.log.count("daemon_reloaded"), 0);

        handle.request_reload().unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(ports.log.count("daemon_reloaded"), 0);
        ports.git.remote_release.notify_one();
        wait_until(
            || ports.log.count("daemon_reloaded") == 1,
            "deferred reload after sweep",
        )
        .await;
        assert_eq!(ports.declarations.calls.load(Ordering::SeqCst), 2);
        let kinds = ports.log.kinds();
        let cycle_done = kinds
            .iter()
            .position(|kind| *kind == "cycle_finished")
            .unwrap();
        let reloaded = kinds
            .iter()
            .position(|kind| *kind == "daemon_reloaded")
            .unwrap();
        assert!(cycle_done < reloaded);

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn drain_waits_for_activity_is_idempotent_and_closes_followers() {
        let ports = ports();
        ports.git.block_remote.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), false);
        let task = tokio::spawn(runtime.run());

        ports.git.remote_entered.notified().await;
        let mut subscription = handle.events_follow(None).await.unwrap();
        assert!(!subscription.subscription_id.is_empty());
        handle.drain().await.unwrap();
        assert_eq!(handle.snapshot().lifecycle, Lifecycle::Draining);
        handle.drain().await.unwrap();
        assert_eq!(ports.log.count("daemon_draining"), 1);
        assert_eq!(
            handle.trigger().await.unwrap_err(),
            DaemonControlError::Draining
        );
        assert_eq!(
            handle.reload().await.unwrap_err(),
            DaemonControlError::Draining
        );
        assert_eq!(
            handle.pause().await.unwrap_err(),
            DaemonControlError::Draining
        );
        assert_eq!(
            handle.resume().await.unwrap_err(),
            DaemonControlError::Draining
        );
        assert_eq!(ports.log.count("daemon_stopped"), 0);

        ports.git.remote_release.notify_one();
        task.await.unwrap().unwrap();
        assert_eq!(ports.log.count("daemon_stopped"), 1);
        assert_eq!(handle.snapshot().lifecycle, Lifecycle::Draining);

        let mut followed = Vec::new();
        while let Some(item) = subscription.recv().await {
            match item {
                FollowItem::Event(record) => followed.push(record.event.kind()),
                FollowItem::Closed(reason) => {
                    assert_eq!(reason, FollowCloseReason::Shutdown);
                    break;
                }
            }
        }
        assert!(followed.contains(&"daemon_draining"));
        assert!(followed.contains(&"cycle_finished"));
        assert!(followed.contains(&"daemon_stopped"));

        let page = handle.events_read(None, None, None).await.unwrap();
        assert!(page
            .records
            .last()
            .is_some_and(|record| record.event.kind() == "daemon_stopped"));
    }

    #[tokio::test]
    async fn service_shutdown_aborts_blocked_activity_after_grace_and_cleans_up() {
        let ports = ports();
        ports.git.block_remote.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), false);
        let task = tokio::spawn(runtime.run());

        ports.git.remote_entered.notified().await;
        wait_until(
            || matches!(handle.snapshot().activity, Activity::Sweep { .. }),
            "sweep activity",
        )
        .await;
        let mut subscription = handle.events_follow(None).await.unwrap();
        let started = std::time::Instant::now();
        handle.shutdown(Duration::from_millis(150)).await.unwrap();
        assert_eq!(handle.snapshot().lifecycle, Lifecycle::Draining);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !task.is_finished(),
            "service shutdown must wait for the grace window before aborting"
        );
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("service shutdown must be bounded")
            .unwrap();
        assert!(result.is_ok(), "service shutdown exits cleanly: {result:?}");
        assert!(
            started.elapsed() >= Duration::from_millis(130),
            "shutdown waited about the configured grace: {:?}",
            started.elapsed()
        );
        assert!(
            ports.git.remote_cancelled.load(Ordering::SeqCst),
            "blocked active activity task must be aborted at the deadline"
        );
        assert_eq!(
            ports.lock.release_calls.load(Ordering::SeqCst),
            1,
            "GitOps lock released on shutdown"
        );
        assert_eq!(
            ports.runtime_lock.release_calls.load(Ordering::SeqCst),
            1,
            "runtime lock released on shutdown"
        );
        let kinds = ports.log.kinds();
        assert!(kinds.contains(&"daemon_draining"));
        assert!(kinds.contains(&"daemon_stopped"));
        assert!(
            !kinds.contains(&"cycle_finished"),
            "aborted sweep must not be reported as finished"
        );
        assert_eq!(handle.snapshot().activity, Activity::Idle);

        let mut followed = Vec::new();
        loop {
            match subscription.recv().await {
                Some(FollowItem::Event(record)) => followed.push(record.event.kind()),
                Some(FollowItem::Closed(reason)) => {
                    assert_eq!(reason, FollowCloseReason::Shutdown);
                    break;
                }
                None => break,
            }
        }
        assert!(followed.contains(&"daemon_draining"));
        assert!(followed.contains(&"daemon_stopped"));
    }

    #[tokio::test]
    async fn graceful_drain_still_waits_for_blocked_activity_without_deadline() {
        let ports = ports();
        ports.git.block_remote.store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), false);
        let task = tokio::spawn(runtime.run());

        ports.git.remote_entered.notified().await;
        wait_until(
            || matches!(handle.snapshot().activity, Activity::Sweep { .. }),
            "sweep activity",
        )
        .await;
        handle.drain().await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !task.is_finished(),
            "graceful drain must wait for the active activity"
        );
        assert_eq!(ports.log.count("daemon_stopped"), 0);
        assert!(!ports.git.remote_cancelled.load(Ordering::SeqCst));

        ports.git.remote_release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("drain should finish after release")
            .unwrap();
        assert!(result.is_ok());
        let kinds = ports.log.kinds();
        assert!(kinds.contains(&"cycle_finished"));
        assert!(kinds.contains(&"daemon_stopped"));
        assert_eq!(ports.lock.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ports.runtime_lock.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn provider_run_emits_events_and_updates_snapshot() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "example",
            IntegrationOrder::Independent,
        )]));
        let (runtime, handle) = runtime_for(&ports, options(), true);
        let task = tokio::spawn(runtime.run());

        wait_until(
            || ports.log.count("integration_finished") >= 1,
            "provider finished",
        )
        .await;
        let kinds = ports.log.kinds();
        let started = kinds
            .iter()
            .position(|kind| *kind == "integration_started")
            .unwrap();
        let finished = kinds
            .iter()
            .position(|kind| *kind == "integration_finished")
            .unwrap();
        assert!(started < finished);
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.integrations.len(), 1);
        assert_eq!(snapshot.integrations[0].integration, "example");
        assert_eq!(
            snapshot.integrations[0].last_outcome,
            Some(IntegrationRunOutcome::Failed)
        );
        assert!(snapshot.integrations[0].failures >= 1);
        assert!(snapshot.integrations[0].last_run_at.is_some());
        match ports
            .log
            .records()
            .into_iter()
            .find(|record| record.event.kind() == "integration_finished")
            .unwrap()
            .event
        {
            Event::IntegrationFinished {
                integration,
                outcome,
                detail,
                ..
            } => {
                assert_eq!(integration, "example");
                assert_eq!(outcome, IntegrationRunOutcome::Failed);
                assert!(detail.is_some());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn integration_lock_deferral_is_visible_in_events_and_snapshot() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "example",
            IntegrationOrder::Independent,
        )]));
        ports
            .integration_state
            .lock_fail
            .store(true, Ordering::SeqCst);
        let (runtime, handle) = runtime_for(&ports, options(), true);
        let task = tokio::spawn(runtime.run());

        wait_until(
            || ports.log.count("integration_finished") >= 1,
            "provider deferred",
        )
        .await;
        let snapshot = handle.snapshot();
        assert_eq!(
            snapshot.integrations[0].last_outcome,
            Some(IntegrationRunOutcome::Deferred)
        );
        assert_eq!(snapshot.integrations[0].failures, 0);
        match ports
            .log
            .records()
            .into_iter()
            .find(|record| record.event.kind() == "integration_finished")
            .unwrap()
            .event
        {
            Event::IntegrationFinished {
                outcome, detail, ..
            } => {
                assert_eq!(outcome, IntegrationRunOutcome::Deferred);
                assert!(detail.unwrap().contains("lock"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn runtime_persists_events_and_follows_from_a_cursor() {
        use nod_infrastructure::state::event_journal::{JsonlEventLog, TokioEventBroadcast};

        let dir = tempfile::tempdir().unwrap();
        let ports = ports();
        let mut opts = options();
        opts.state_dir = dir.path().to_path_buf();
        let ctx = AppContext::new(
            ports.evaluator.clone(),
            ports.deployer.clone(),
            ports.deployer.clone(),
        )
        .with_git_port(ports.git.clone())
        .with_sync_state(ports.sync_state.clone())
        .with_sync_lock(ports.lock.clone())
        .with_runtime_lock(ports.runtime_lock.clone())
        .with_integration_declarations(ports.declarations.clone())
        .with_integration_state(ports.integration_state.clone());
        let runtime = DaemonRuntime::new(
            ctx,
            DaemonConfig::new("/flake", opts),
            Arc::new(JsonlEventLog::new(dir.path())),
            Arc::new(TokioEventBroadcast::new(64)),
        );
        let handle = runtime.handle();
        let task = tokio::spawn(runtime.run());
        wait_until(
            || handle.snapshot().last_cycle.is_some(),
            "initial cycle completes",
        )
        .await;

        let page = handle
            .events_read(None, Some(100), Some(100))
            .await
            .unwrap();
        let kinds: Vec<&str> = page.records.iter().map(|r| r.event.kind()).collect();
        assert!(kinds.contains(&"daemon_started"));
        assert!(kinds.contains(&"cycle_started"));
        assert!(kinds.contains(&"cycle_finished"));
        let cursor = page.next_cursor.expect("journal has a cursor");
        let journal = std::fs::read_to_string(dir.path().join("shared/events.jsonl")).unwrap();
        assert_eq!(journal.lines().count(), page.records.len());

        let mut subscription = handle.events_follow(Some(cursor)).await.unwrap();
        let outcome = handle.trigger().await.unwrap();
        assert_eq!(outcome, TriggerOutcome::Started);
        wait_until(
            || {
                handle
                    .snapshot()
                    .last_cycle
                    .as_ref()
                    .is_some_and(|cycle| cycle.trigger == TriggerKind::Manual)
            },
            "manual cycle",
        )
        .await;
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();

        let mut followed = Vec::new();
        let mut closed = false;
        while let Some(item) = subscription.recv().await {
            match item {
                FollowItem::Event(record) => followed.push(record.event.kind()),
                FollowItem::Closed(reason) => {
                    assert_eq!(reason, FollowCloseReason::Shutdown);
                    closed = true;
                    break;
                }
            }
        }
        assert!(closed);
        assert!(followed.contains(&"cycle_started"));
        assert!(followed.contains(&"cycle_finished"));
        assert!(followed.contains(&"daemon_draining"));
        assert!(followed.contains(&"daemon_stopped"));
    }
    #[tokio::test]
    async fn window_closed_sweep_is_deferred_to_next_open_and_snapshot_reflects_it() {
        let ports = ports();
        let policy_doc = closed_window_policy("sync_apply");
        let expected = policy_doc.rules[0].windows[0].next_open(now()).unwrap();
        let policy = Arc::new(PolicySet::from(policy_doc));
        let (runtime, handle) = runtime_for_policy(&ports, options(), false, Some(policy));
        let task = tokio::spawn(runtime.run());
        wait_until(|| ports.log.count("cycle_deferred") >= 1, "cycle deferred").await;

        assert_eq!(ports.log.count("cycle_started"), 0);
        let (reason, until) = ports
            .log
            .records()
            .into_iter()
            .find_map(|record| match record.event {
                Event::CycleDeferred { reason, until } => Some((reason, until)),
                _ => None,
            })
            .expect("cycle_deferred emitted");
        assert!(reason.contains("policy.window_closed"), "reason: {reason}");
        let until = until.expect("deferred until next open");
        assert!(
            (until - expected).num_seconds().abs() <= 1,
            "until {until} should match next_open {expected}"
        );
        let snapshot = handle.snapshot();
        let next_sweep = snapshot
            .schedule
            .as_ref()
            .expect("schedule")
            .next_sweep_at
            .expect("next_sweep_at is set");
        assert!(next_sweep > snapshot.started_at);
        assert!(
            (next_sweep - until).num_seconds().abs() <= 1,
            "next_sweep_at {next_sweep} should reflect deferral until {until}"
        );

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn window_closed_provider_run_is_deferred_to_next_open() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "example",
            IntegrationOrder::Independent,
        )]));
        let policy_doc = closed_window_policy("integration_apply");
        let expected = policy_doc.rules[0].windows[0].next_open(now()).unwrap();
        let policy = Arc::new(PolicySet::from(policy_doc));
        let (runtime, handle) = runtime_for_policy(&ports, options(), true, Some(policy));
        let task = tokio::spawn(runtime.run());
        wait_until(
            || ports.log.count("cycle_deferred") >= 1,
            "provider cycle deferred",
        )
        .await;

        assert_eq!(ports.log.count("integration_started"), 0);
        let (reason, until) = ports
            .log
            .records()
            .into_iter()
            .find_map(|record| match record.event {
                Event::CycleDeferred { reason, until } => Some((reason, until)),
                _ => None,
            })
            .expect("cycle_deferred emitted");
        assert!(reason.contains("policy.window_closed"), "reason: {reason}");
        let until = until.expect("deferred until next open");
        assert!((until - expected).num_seconds().abs() <= 1);
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.integrations.len(), 1);
        let next_run = snapshot.integrations[0].next_run_at;
        assert!(
            (next_run - until).num_seconds().abs() <= 1,
            "provider next_run_at {next_run} should reflect deferral until {until}"
        );

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn policy_denied_sweep_is_deferred_and_emits_cycle_deferred() {
        let ports = ports();
        let policy = Arc::new(PolicySet::from(
            PolicyDocument::from_toml_str(
                r#"version = 1
default = "allow"

[[rules]]
id = "deny-sync"
actors = ["*"]
capabilities = ["sync_apply"]
effect = "deny"
"#,
            )
            .unwrap(),
        ));
        let (runtime, handle) = runtime_for_policy(&ports, options(), false, Some(policy));
        let task = tokio::spawn(runtime.run());
        wait_running_idle(&handle, &ports.log).await;
        wait_until(|| ports.log.count("cycle_deferred") >= 1, "cycle deferred").await;

        assert_eq!(ports.log.count("cycle_started"), 0);
        let deferred = ports
            .log
            .records()
            .into_iter()
            .find_map(|record| match record.event {
                Event::CycleDeferred { reason, until } => Some((reason, until)),
                _ => None,
            })
            .expect("cycle_deferred emitted");
        assert!(
            deferred.0.contains("policy.denied"),
            "reason: {}",
            deferred.0
        );
        assert!(deferred.1.is_some(), "deferred until next attempt");

        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[test]
    fn snapshot_advertises_effective_capabilities_from_node_config() {
        let ports = ports();
        let ctx = AppContext::new(
            ports.evaluator.clone(),
            ports.deployer.clone(),
            ports.deployer.clone(),
        )
        .with_git_port(ports.git.clone())
        .with_sync_state(ports.sync_state.clone())
        .with_sync_lock(ports.lock.clone())
        .with_runtime_lock(ports.runtime_lock.clone())
        .with_integration_declarations(ports.declarations.clone())
        .with_integration_state(ports.integration_state.clone());
        let node_config = NodeConfig::parse(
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
enabled = ["exec.status", "exec.activate", "transport.iroh"]

[transport.iroh]
enabled = true
max_connections = 16
max_streams = 32
"#,
        )
        .unwrap();
        let mut transports = std::collections::BTreeSet::new();
        transports.insert("iroh".to_string());
        let environment = CapabilityEnvironment {
            nix: true,
            systemd: true,
            root: false,
            network: true,
            arch: "x86_64".to_string(),
            provider_binaries: std::collections::BTreeSet::new(),
            provider_versions: std::collections::BTreeMap::new(),
            transports,
            features: std::collections::BTreeSet::new(),
            policy_allowed: None,
        };
        let config = DaemonConfig::new("/flake", options())
            .with_node_config(node_config)
            .with_runtime_environment(environment);
        let runtime = DaemonRuntime::new(ctx, config, ports.log.clone(), ports.broadcast.clone());
        let descriptor = runtime.handle().snapshot().node_descriptor;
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
        assert_eq!(descriptor.limits.max_connections, Some(16));
        assert_eq!(descriptor.limits.max_streams, Some(32));
        assert_eq!(descriptor.protocol_versions, vec!["nod-node/1"]);
        // exec.activate requires root, which is not available here.
        let ids: Vec<&str> = descriptor
            .capabilities
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(ids, vec!["exec.status", "transport.iroh"]);
    }

    #[test]
    fn daemon_policy_deferral_treats_approval_and_window_as_deferrals() {
        let ctx = AppContext::new(
            Arc::new(TestEvaluator::new(Vec::new())),
            Arc::new(TestDeployer),
            Arc::new(TestDeployer),
        )
        .with_actor(Actor {
            uid: 1000,
            user: "daemon".to_string(),
            groups: Vec::new(),

            agent: None,
        });
        let approval_policy = PolicySet::from(
            PolicyDocument::from_toml_str(
                r#"version = 1
default = "allow"

[[rules]]
id = "approval"
actors = ["*"]
capabilities = ["integration_apply"]
effect = "require_approval"
"#,
            )
            .unwrap(),
        );
        let config =
            DaemonConfig::new("/flake", options()).with_policy(Some(Arc::new(approval_policy)));
        let deferral = daemon_policy_deferral(
            &ctx,
            &config,
            "integration_apply",
            30,
            config.policy.as_deref(),
        )
        .unwrap();
        assert!(deferral.reason.contains("policy.approval_required"));

        let window_policy = PolicySet::from(closed_window_policy("sync_apply"));
        let expected = window_policy.local.as_ref().unwrap().rules[0].windows[0]
            .next_open(now())
            .unwrap();
        let config =
            DaemonConfig::new("/flake", options()).with_policy(Some(Arc::new(window_policy)));
        let deferral =
            daemon_policy_deferral(&ctx, &config, "sync_apply", 30, config.policy.as_deref())
                .unwrap();
        assert!(deferral.reason.contains("policy.window_closed"));
        assert_eq!(deferral.until, expected);
        assert!(deferral.delay > Duration::ZERO);
    }
    struct MemoryPullStore {
        state: Mutex<Option<nod_domain::permit::PullPermitState>>,
    }

    #[async_trait]
    impl PullPermitStatePort for MemoryPullStore {
        async fn load(&self) -> Result<Option<nod_domain::permit::PullPermitState>, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }

        async fn save(&self, state: &nod_domain::permit::PullPermitState) -> Result<(), NodError> {
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn pull_only_daemon_runs_its_worker_and_exposes_permit_status() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let node_config = NodeConfig::parse(&format!(
            r#"
[state]
root = "{}"

[identity]
key_path = "/tmp/nod-pull-only-test.key"

[transport.iroh]
enabled = true
bind_addr = "127.0.0.1"
ipv4 = true
ipv6 = false
port = 0

[capabilities]
enabled = ["desired.gitops", "store.pull", "exec.activate", "exec.health", "exec.status"]

[authority]
kind = "local_gitops"

[gitops.pull]
enabled = true
actions = ["switch"]
"#,
            state_dir.display()
        ))
        .unwrap();
        let ports = ports();
        let mut opts = options();
        opts.clear_scope();
        opts.state_dir = state_dir.clone();
        let authority = NodeKeypair::from_secret_bytes([77; 32]);
        let now_ts = now();
        let permit = nod_domain::permit::GitOpsPermit {
            permit_id: "queued-1".into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: hostname::get().unwrap().to_string_lossy().into_owned(),
            action: nod_domain::node_config::GitOpsPullAction::Switch,
            expected_closure: format!("/nix/store/{}", "0".repeat(32) + "-target"),
            expected_closure_digest: "b".repeat(64),
            store_sources: vec![nod_domain::permit::StoreClosureSource {
                node_id: authority.node_id(),
                source_ticket: "nod-iroh:v1:ticket".into(),
            }],
            release_authorization: None,
            authority_epoch: 1,
            sequence: 1,
            tenant: None,
            trust_domain: None,
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            nonce: nod_domain::identity::Nonce::from_bytes([5; 32]),
            signer: authority.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        // A structurally valid but unsigned permit reaches the worker and is
        // rejected at authorization without invoking local capabilities.
        let mut pull_state = nod_domain::permit::PullPermitState::new(permit.target_host.clone());
        pull_state.accept(permit.clone(), now_ts);
        let store = Arc::new(MemoryPullStore {
            state: Mutex::new(Some(pull_state)),
        });
        let target_host = permit.target_host.clone();
        let runtime = PullPermitRuntime::new(
            store.clone(),
            target_host.clone(),
            vec![nod_domain::node_config::GitOpsPullAction::Switch],
        );
        let ctx = AppContext::new(
            ports.evaluator.clone(),
            ports.deployer.clone(),
            ports.deployer.clone(),
        )
        .with_git_port(ports.git.clone())
        .with_sync_state(ports.sync_state.clone())
        .with_sync_lock(ports.lock.clone())
        .with_runtime_lock(ports.runtime_lock.clone())
        .with_integration_declarations(ports.declarations.clone())
        .with_integration_state(ports.integration_state.clone())
        .with_pull_permit_state(store.clone());
        let identity_store = Arc::new(
            nod_infrastructure::identity_store::FileIdentityStateStore::for_state(&state_dir),
        );
        let authority_store = Arc::new(nod_infrastructure::state::PrivateAuthorityStore::new(
            &state_dir,
        ));
        let approval_store = Arc::new(nod_infrastructure::state::PrivateApprovalStore::new(
            &state_dir,
        ));
        let platform_policy_store = Arc::new(
            nod_infrastructure::state::PrivatePlatformPolicyStore::new(&state_dir),
        );
        let remote_security = Arc::new(
            RemoteSecurityService::new(
                identity_store,
                authority_store,
                approval_store,
                platform_policy_store,
                None,
                &node_config,
            )
            .unwrap()
            .with_pull_permits(runtime.clone()),
        );
        let config = DaemonConfig::new("", opts)
            .with_node_config(node_config)
            .with_node_keypair(Some(Arc::new(NodeKeypair::from_secret_bytes([78; 32]))))
            .with_remote_security(Some(remote_security))
            .with_pull_runtime(Some(runtime));
        let runtime = DaemonRuntime::new(ctx, config, ports.log.clone(), ports.broadcast.clone());
        let handle = runtime.handle();
        let task = tokio::spawn(runtime.run());
        wait_until(
            || {
                handle
                    .snapshot()
                    .pull
                    .as_ref()
                    .is_some_and(|pull| pull.processed_this_run >= 1)
            },
            "pull worker processed queued permit",
        )
        .await;
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.lifecycle, Lifecycle::Running);
        assert!(snapshot.workers.pull);
        assert!(!snapshot.workers.gitops);
        assert!(snapshot.schedule.is_none());
        let pull = snapshot.pull.expect("pull snapshot");
        assert!(pull.status.enabled);
        assert_eq!(
            pull.status.target_host.as_deref(),
            Some(target_host.as_str())
        );
        assert_eq!(pull.status.last_sequence, 1);
        assert_eq!(pull.status.executed_count, 1);
        let result = pull.status.latest_result.expect("pull result");
        assert_eq!(result.permit_id, "queued-1");
        assert_eq!(result.stage, "authorization");
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
        let kinds = ports.log.kinds();
        assert!(kinds.contains(&"gitops_permit_executed"));
    }

    #[tokio::test]
    async fn runtime_only_daemon_starts_without_flake_preflight_or_gitops_lock() {
        let ports = ports();
        let mut opts = options();
        opts.clear_scope();
        let (runtime, handle) =
            runtime_for_with_node_config(&ports, opts, false, NodeConfig::default(), "");
        let task = tokio::spawn(runtime.run());
        wait_running_idle(&handle, &ports.log).await;

        let snapshot = handle.snapshot();
        assert_eq!(snapshot.lifecycle, Lifecycle::Running);
        assert!(snapshot.schedule.is_none());
        assert!(snapshot.scope.is_none());
        assert!(snapshot.repo.is_none());
        assert!(snapshot.branch.is_none());
        assert!(snapshot.flake_path.is_none());
        assert!(!snapshot.workers.gitops);
        assert!(!snapshot.workers.integrations);
        assert!(!snapshot.workers.pull);
        assert!(snapshot.last_cycle.is_none());
        assert_eq!(ports.evaluator.discover_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ports.lock.acquire_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ports.log.count("daemon_started"), 1);

        let error = handle.trigger().await.unwrap_err();
        assert!(matches!(error, DaemonControlError::InvalidInput(_)));
        handle.pause().await.unwrap();
        handle.resume().await.unwrap();
        assert_eq!(handle.reload().await.unwrap(), 0);
        wait_until(
            || ports.log.count("daemon_reloaded") == 1,
            "daemon reloaded",
        )
        .await;
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
        let kinds = ports.log.kinds();
        assert!(kinds.contains(&"daemon_paused"));
        assert!(kinds.contains(&"daemon_resumed"));
        assert!(kinds.contains(&"daemon_draining"));
        assert!(kinds.contains(&"daemon_stopped"));
    }

    #[tokio::test]
    async fn gitops_worker_without_flake_fails_closed() {
        let ports = ports();
        let (runtime, _handle) =
            runtime_for_with_node_config(&ports, options(), false, NodeConfig::default(), "");
        let error = runtime.run().await.unwrap_err();
        assert!(
            error.to_string().contains("requires a flake path"),
            "{error}"
        );
        let kinds = ports.log.kinds();
        assert!(!kinds.contains(&"daemon_started"));
        assert!(kinds.contains(&"daemon_stopped"));
    }

    #[tokio::test]
    async fn provider_only_daemon_starts_without_gitops_and_triggers_provider_pass() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "example",
            IntegrationOrder::Independent,
        )]));
        let mut opts = options();
        opts.clear_scope();
        let mut node_config = NodeConfig::default();
        node_config.integrations.reconcile = true;
        let (runtime, handle) =
            runtime_for_with_node_config(&ports, opts, false, node_config, "/flake");
        let task = tokio::spawn(runtime.run());
        wait_until(
            || ports.log.count("integration_finished") >= 1,
            "initial provider run",
        )
        .await;
        wait_until(
            || handle.snapshot().activity == Activity::Idle,
            "idle after provider",
        )
        .await;
        let snapshot = handle.snapshot();
        assert!(!snapshot.workers.gitops);
        assert!(snapshot.workers.integrations);
        assert!(snapshot.schedule.is_none());
        assert_eq!(ports.evaluator.discover_calls.load(Ordering::SeqCst), 0);
        assert_eq!(ports.lock.acquire_calls.load(Ordering::SeqCst), 0);

        assert_eq!(handle.trigger().await.unwrap(), TriggerOutcome::Started);
        wait_until(
            || ports.log.count("integration_finished") >= 2,
            "manual provider pass",
        )
        .await;
        assert_eq!(handle.reload().await.unwrap(), 1);
        wait_until(
            || ports.log.count("daemon_reloaded") == 1,
            "provider reload",
        )
        .await;
        handle.pause().await.unwrap();
        handle.resume().await.unwrap();
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn provider_loop_without_flake_or_config_fails_closed() {
        let ports = ports();
        let mut opts = options();
        opts.clear_scope();
        let mut node_config = NodeConfig::default();
        node_config.integrations.reconcile = true;
        let (runtime, _handle) = runtime_for_with_node_config(&ports, opts, false, node_config, "");
        let error = runtime.run().await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("requires a flake path or --config"),
            "{error}"
        );
        let kinds = ports.log.kinds();
        assert!(!kinds.contains(&"daemon_started"));
        assert!(kinds.contains(&"daemon_stopped"));
    }

    struct TestSystem {
        hostname: String,
    }

    impl SystemPort for TestSystem {
        fn hostname(&self) -> String {
            self.hostname.clone()
        }
        fn state_dir(&self) -> PathBuf {
            PathBuf::from("/tmp/nod-runtime-test-state")
        }
        fn daemon_socket(&self) -> String {
            "/tmp/nod-runtime-test.sock".to_string()
        }
    }

    struct EmptyProviderSession {
        handshake: Handshake,
    }

    #[async_trait]
    impl ProviderSessionPort for EmptyProviderSession {
        fn handshake(&self) -> &Handshake {
            &self.handshake
        }
        async fn observe(
            &mut self,
            _settings: &serde_json::Value,
        ) -> Result<ObserveResponse, NodError> {
            Ok(ObserveResponse {
                resources: Vec::new(),
                conditions: Vec::new(),
            })
        }
        async fn plan(
            &mut self,
            _settings: &serde_json::Value,
            _desired: &[DesiredResource],
            _observed: &[ObservedResource],
        ) -> Result<PlanResponse, NodError> {
            Ok(PlanResponse {
                changes: Vec::new(),
                conditions: Vec::new(),
            })
        }
        async fn apply(
            &mut self,
            _settings: &serde_json::Value,
            _changes: &[Change],
        ) -> Result<ApplyResponse, NodError> {
            Ok(ApplyResponse {
                applied: Vec::<AppliedChange>::new(),
                conditions: Vec::new(),
            })
        }
        async fn invoke_operation(
            &mut self,
            _operation: &str,
            _settings: &serde_json::Value,
            _arguments: serde_json::Value,
        ) -> Result<serde_json::Value, NodError> {
            Err(NodError::provider("unsupported"))
        }
    }

    struct BlockingProviderFactory {
        gate: tokio::sync::Semaphore,
        started: AtomicUsize,
        opened: Mutex<Vec<String>>,
    }

    impl BlockingProviderFactory {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                gate: tokio::sync::Semaphore::new(0),
                started: AtomicUsize::new(0),
                opened: Mutex::new(Vec::new()),
            })
        }

        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        fn release(&self, permits: usize) {
            self.gate.add_permits(permits);
        }

        fn opened(&self) -> Vec<String> {
            self.opened.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ProviderFactoryPort for BlockingProviderFactory {
        async fn open(
            &self,
            command: &Path,
            _timeout: Duration,
            _env: &[String],
            _env_files: &[PathBuf],
        ) -> Result<Box<dyn ProviderSessionPort>, NodError> {
            let name = command
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("unknown")
                .to_string();
            self.opened.lock().unwrap().push(name);
            self.started.fetch_add(1, Ordering::SeqCst);
            let permit = self
                .gate
                .acquire()
                .await
                .map_err(|_| NodError::provider("provider gate closed"))?;
            permit.forget();
            Ok(Box::new(EmptyProviderSession {
                handshake: Handshake {
                    provider: "fake".into(),
                    version: "0.1.0".into(),
                    protocol: nod_domain::provider::PROTOCOL_VERSION,
                    kinds: Vec::new(),
                    operations: Vec::new(),
                    required_permissions: Vec::new(),
                    ownership: OwnershipMode::Marker,
                    settings_schema: serde_json::json!({}),
                },
            }))
        }
    }

    fn declaration_with_runs_on(
        name: &str,
        order: IntegrationOrder,
        runs_on: Option<&str>,
    ) -> IntegrationDeclaration {
        let mut declaration = provider_declaration(name, order);
        declaration.runs_on = runs_on.map(str::to_string);
        declaration
    }

    fn reconcile_node_config(max_parallel: u32) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.integrations.reconcile = true;
        config.integrations.max_parallel = max_parallel;
        config
    }

    #[allow(clippy::too_many_arguments)]
    fn runtime_with_factory(
        ports: &Ports,
        options: SyncOptions,
        reconcile_integrations: bool,
        node_config: NodeConfig,
        flake_path: &str,
        factory: Arc<dyn ProviderFactoryPort>,
        hostname: &str,
        evaluator: Option<Arc<dyn EvaluatorPort>>,
    ) -> (DaemonRuntime, RuntimeHandle) {
        let evaluator: Arc<dyn EvaluatorPort> = match evaluator {
            Some(evaluator) => evaluator,
            None => ports.evaluator.clone(),
        };
        let ctx = AppContext::new(evaluator, ports.deployer.clone(), ports.deployer.clone())
            .with_git_port(ports.git.clone())
            .with_sync_state(ports.sync_state.clone())
            .with_sync_lock(ports.lock.clone())
            .with_runtime_lock(ports.runtime_lock.clone())
            .with_integration_declarations(ports.declarations.clone())
            .with_integration_state(ports.integration_state.clone())
            .with_provider_factory(factory)
            .with_system(Arc::new(TestSystem {
                hostname: hostname.to_string(),
            }));
        let config = DaemonConfig::new(flake_path, options)
            .with_reconcile_integrations(reconcile_integrations)
            .with_node_config(node_config);
        let runtime = DaemonRuntime::new(ctx, config, ports.log.clone(), ports.broadcast.clone());
        let handle = runtime.handle();
        (runtime, handle)
    }

    struct VerificationEvaluator {
        hosts: Vec<HostEntity>,
        healthy: bool,
    }

    #[async_trait]
    impl EvaluatorPort for VerificationEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Ok(self.hosts.clone())
        }
        async fn build_toplevel<'a>(
            &self,
            _: &Path,
            _: &str,
            _: Option<String>,
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<PathBuf, NodError> {
            Ok(PathBuf::from("/nix/store/runtime-test"))
        }
        async fn resolve_closures(
            &self,
            _: &Path,
            requests: &[nod_domain::closure::ClosureRequest],
            _: bool,
        ) -> Result<
            Vec<nod_domain::closure::TargetResult<nod_domain::closure::DeclaredClosure>>,
            NodError,
        > {
            Ok(requests
                .iter()
                .map(|request| {
                    let result = if self.healthy {
                        Ok(nod_domain::closure::DeclaredClosure {
                            target: request.target.clone(),
                            drv_path: PathBuf::from("/nix/store/runtime-test.drv"),
                            out_path: PathBuf::from("/nix/store/runtime-test"),
                        })
                    } else {
                        Err(NodError::evaluation("declared closure failed"))
                    };
                    nod_domain::closure::TargetResult {
                        target: request.target.clone(),
                        result,
                    }
                })
                .collect())
        }
    }

    async fn wait_integration_finished(handle: &RuntimeHandle, count: usize) {
        wait_until(
            || {
                let snapshot = handle.snapshot();
                snapshot.metrics.integration_runs >= count as u64
            },
            "integration runs finished",
        )
        .await;
    }

    #[tokio::test]
    async fn concurrent_integration_workers_are_bounded_by_max_parallel() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![
            provider_declaration("alpha", IntegrationOrder::Independent),
            provider_declaration("beta", IntegrationOrder::Independent),
            provider_declaration("gamma", IntegrationOrder::Independent),
        ]));
        let factory = BlockingProviderFactory::new();
        let mut opts = options();
        opts.clear_scope();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            opts,
            false,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "",
            None,
        );
        let task = tokio::spawn(runtime.run());
        wait_until(|| factory.started() >= 2, "two workers started").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(factory.started(), 2, "max_parallel=2 must bound starts");
        assert_eq!(factory.opened().len(), 2);
        let snapshot = handle.snapshot();
        assert_eq!(snapshot.integrations.len(), 3);
        let running: Vec<&str> = snapshot
            .integrations
            .iter()
            .filter(|integration| integration.running)
            .map(|integration| integration.integration.as_str())
            .collect();
        assert_eq!(running.len(), 2);
        assert!(snapshot
            .integrations
            .iter()
            .all(|integration| integration.revision.starts_with("local:")));
        assert!(snapshot
            .integrations
            .iter()
            .filter(|integration| integration.running)
            .all(|integration| integration.running_since.is_some()));

        factory.release(1);
        wait_until(|| factory.started() >= 3, "third worker after slot free").await;
        factory.release(2);
        wait_integration_finished(&handle, 3).await;
        wait_until(
            || {
                handle
                    .snapshot()
                    .integrations
                    .iter()
                    .all(|integration| !integration.running && integration.last_outcome.is_some())
            },
            "all workers finished",
        )
        .await;
        assert_eq!(ports.integration_state.active_locks(), 0);
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pause_stops_new_integration_starts_and_resume_continues() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![
            provider_declaration("alpha", IntegrationOrder::Independent),
            provider_declaration("beta", IntegrationOrder::Independent),
            provider_declaration("gamma", IntegrationOrder::Independent),
        ]));
        let factory = BlockingProviderFactory::new();
        let mut opts = options();
        opts.clear_scope();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            opts,
            false,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "",
            None,
        );
        let task = tokio::spawn(runtime.run());
        wait_until(|| factory.started() >= 2, "two workers started").await;
        handle.pause().await.unwrap();
        factory.release(1);
        wait_integration_finished(&handle, 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(factory.started(), 2, "paused daemon must not start a third");
        let snapshot = handle.snapshot();
        assert!(snapshot.paused);
        assert_eq!(
            snapshot
                .integrations
                .iter()
                .filter(|integration| integration.running)
                .count(),
            1
        );
        handle.resume().await.unwrap();
        wait_until(|| factory.started() >= 3, "third starts after resume").await;
        factory.release(2);
        wait_integration_finished(&handle, 3).await;
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reload_runs_while_integration_worker_is_active_without_cancelling() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "alpha",
            IntegrationOrder::Independent,
        )]));
        let factory = BlockingProviderFactory::new();
        let mut opts = options();
        opts.clear_scope();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            opts,
            false,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "",
            None,
        );
        let task = tokio::spawn(runtime.run());
        wait_until(|| factory.started() >= 1, "worker started").await;
        wait_until(
            || {
                handle
                    .snapshot()
                    .integrations
                    .first()
                    .is_some_and(|entry| entry.running)
            },
            "worker snapshot running",
        )
        .await;
        assert_eq!(handle.reload().await.unwrap(), 1);
        wait_until(
            || ports.log.count("daemon_reloaded") == 1,
            "daemon reloaded",
        )
        .await;
        assert!(handle.snapshot().integrations[0].running);
        handle.pause().await.unwrap();
        factory.release(1);
        wait_integration_finished(&handle, 1).await;
        let snapshot = handle.snapshot();
        assert!(!snapshot.integrations[0].running);
        assert_eq!(
            snapshot.integrations[0].last_outcome, None,
            "an old-generation result must not update the new snapshot entry"
        );
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn sweep_runs_concurrently_with_integration_worker() {
        let mut ports = ports();
        ports.git.block_remote.store(true, Ordering::SeqCst);
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "alpha",
            IntegrationOrder::Independent,
        )]));
        let factory = BlockingProviderFactory::new();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            options(),
            false,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "",
            None,
        );
        let task = tokio::spawn(runtime.run());
        ports.git.remote_entered.notified().await;
        wait_until(|| factory.started() >= 1, "integration started").await;
        let snapshot = handle.snapshot();
        assert!(matches!(snapshot.activity, Activity::Sweep { .. }));
        assert!(snapshot.integrations.iter().any(|entry| entry.running));
        ports.git.remote_release.notify_one();
        wait_until(
            || ports.log.count("cycle_finished") >= 1,
            "sweep finished while integration remains blocked",
        )
        .await;
        assert!(handle
            .snapshot()
            .integrations
            .iter()
            .any(|entry| entry.running));
        factory.release(1);
        wait_integration_finished(&handle, 1).await;
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn drain_aborts_running_integration_and_releases_lock() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "alpha",
            IntegrationOrder::Independent,
        )]));
        let factory = BlockingProviderFactory::new();
        let mut opts = options();
        opts.clear_scope();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            opts,
            false,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "",
            None,
        );
        let task = tokio::spawn(runtime.run());
        wait_until(|| factory.started() >= 1, "integration started").await;
        wait_until(
            || ports.integration_state.active_locks() == 1,
            "integration lock held",
        )
        .await;
        handle.drain().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("drain aborts the blocked integration")
            .unwrap()
            .unwrap();
        assert_eq!(ports.integration_state.active_locks(), 0);
        assert_eq!(ports.log.count("daemon_stopped"), 1);
        assert!(ports.log.records().iter().any(|record| matches!(
            &record.event,
            Event::IntegrationFinished { detail: Some(detail), .. }
                if detail.contains("cancelled")
        )));
    }

    #[tokio::test]
    async fn shutdown_grace_aborts_running_integration_after_deadline() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "alpha",
            IntegrationOrder::Independent,
        )]));
        let factory = BlockingProviderFactory::new();
        let mut opts = options();
        opts.clear_scope();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            opts,
            false,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "",
            None,
        );
        let task = tokio::spawn(runtime.run());
        wait_until(|| factory.started() >= 1, "integration started").await;
        wait_until(
            || ports.integration_state.active_locks() == 1,
            "integration lock held",
        )
        .await;
        let started = std::time::Instant::now();
        handle.shutdown(Duration::from_millis(100)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!task.is_finished(), "shutdown waits for the grace window");
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("shutdown is bounded")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert_eq!(ports.integration_state.active_locks(), 0);
    }

    #[tokio::test]
    async fn startup_waits_for_verified_checkout_and_snapshot_loader_retries() {
        let mut ports = ports();
        ports.git = Arc::new(TestGit::new("bbb"));
        ports.sync_state = Arc::new(TestSyncState::new(Some(idle_state("aaa"))));
        ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
            "alpha",
            IntegrationOrder::Independent,
        )]));
        ports.git.block_remote.store(true, Ordering::SeqCst);
        let factory = BlockingProviderFactory::new();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            options(),
            true,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "",
            None,
        );
        let task = tokio::spawn(runtime.run());
        wait_until(
            || handle.snapshot().lifecycle == Lifecycle::Running,
            "running",
        )
        .await;
        assert_eq!(ports.declarations.calls.load(Ordering::SeqCst), 0);
        assert!(handle.snapshot().integrations.is_empty());
        ports.git.remote_release.notify_one();
        handle.shutdown(Duration::from_millis(50)).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;

        // Direct snapshot loader: checkout mismatch is a retryable failure;
        // once the checkout moves to the verified revision, loading succeeds.
        let loader_ports = self::ports();
        let (tx, mut rx) = mpsc::unbounded_channel::<IntegrationEvent>();
        let git = Arc::new(TestGit::new("bbb"));
        let ctx = Arc::new(
            AppContext::new(
                loader_ports.evaluator.clone(),
                loader_ports.deployer.clone(),
                loader_ports.deployer.clone(),
            )
            .with_git_port(git.clone())
            .with_sync_state(loader_ports.sync_state.clone())
            .with_integration_declarations(Arc::new(TestDeclarations::new(vec![
                provider_declaration("alpha", IntegrationOrder::Independent),
            ]))),
        );
        let _ = spawn_integration_snapshot_load(
            ctx.clone(),
            PathBuf::from("/flake"),
            None,
            "aaa".to_string(),
            tx.clone(),
        )
        .await;
        match rx.recv().await.expect("snapshot load event") {
            IntegrationEvent::SnapshotLoaded {
                result: Err(failure),
            } => {
                assert!(failure.retryable);
                assert!(failure.error.to_string().contains("checkout revision"));
            }
            _ => panic!("expected retryable snapshot load failure"),
        }
        git.set_local_head("aaa");
        let _ = spawn_integration_snapshot_load(
            ctx,
            PathBuf::from("/flake"),
            None,
            "aaa".to_string(),
            tx,
        )
        .await;
        match rx.recv().await.expect("snapshot load event") {
            IntegrationEvent::SnapshotLoaded { result: Ok(loaded) } => {
                assert_eq!(loaded.revision.as_deref(), Some("aaa"));
                assert_eq!(loaded.entries.len(), 1);
            }
            _ => panic!("expected snapshot load success"),
        }
    }

    #[tokio::test]
    async fn verified_sweep_installs_snapshot_and_unverified_sweep_does_not() {
        for (healthy, expected_loaded) in [(true, true), (false, false)] {
            let mut ports = ports();
            ports.sync_state = Arc::new(TestSyncState::new(Some(SyncState::new(
                "origin/main",
                "main",
            ))));
            let evaluator: Arc<dyn EvaluatorPort> = Arc::new(VerificationEvaluator {
                hosts: vec![gitops_scope_host("self", true, true, &["self"])],
                healthy,
            });
            ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
                "alpha",
                IntegrationOrder::Independent,
            )]));
            let factory = BlockingProviderFactory::new();
            let (runtime, handle) = runtime_with_factory(
                &ports,
                options(),
                false,
                reconcile_node_config(2),
                "/flake",
                factory.clone(),
                "",
                Some(evaluator),
            );
            let task = tokio::spawn(runtime.run());
            wait_until(
                || ports.log.count("cycle_finished") >= 1,
                "initial sweep finished",
            )
            .await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let snapshot = handle.snapshot();
            if expected_loaded {
                wait_until(
                    || {
                        let snapshot = handle.snapshot();
                        snapshot.integrations.len() == 1
                            && snapshot.integrations[0].revision == "aaa"
                    },
                    "verified snapshot installed",
                )
                .await;
                assert!(ports.declarations.calls.load(Ordering::SeqCst) >= 1);
                wait_until(|| factory.started() >= 1, "worker started").await;
                factory.release(1);
                wait_integration_finished(&handle, 1).await;
            } else {
                assert!(snapshot.integrations.is_empty());
                assert!(!snapshot
                    .integrations
                    .iter()
                    .any(|entry| entry.revision == "aaa"));
            }
            handle.drain().await.unwrap();
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn offline_intermittent_client_does_not_keep_verified_snapshot_from_loading() {
        for (availability, expected_loaded) in [
            (nod_domain::config::HostAvailability::Intermittent, true),
            (nod_domain::config::HostAvailability::AlwaysOn, false),
        ] {
            let mut ports = ports();
            ports.sync_state = Arc::new(TestSyncState::new(Some(SyncState::new(
                "origin/main",
                "main",
            ))));
            ports.deployer = Arc::new(IntermittentOfflineDeployer);
            let mut self_host = gitops_scope_host("self", true, true, &["self", "client"]);
            self_host.nod_config.availability = nod_domain::config::HostAvailability::AlwaysOn;
            let mut client = HostEntity::new("client", "client", false);
            client.nod_config.availability = availability;
            let evaluator: Arc<dyn EvaluatorPort> = Arc::new(VerificationEvaluator {
                hosts: vec![self_host, client],
                healthy: true,
            });
            ports.declarations = Arc::new(TestDeclarations::new(vec![provider_declaration(
                "alpha",
                IntegrationOrder::Independent,
            )]));
            let factory = BlockingProviderFactory::new();
            let mut opts = options();
            opts.targets = vec!["self".to_string(), "client".to_string()];
            let (runtime, handle) = runtime_with_factory(
                &ports,
                opts,
                false,
                reconcile_node_config(2),
                "/flake",
                factory.clone(),
                "",
                Some(evaluator),
            );
            let task = tokio::spawn(runtime.run());
            wait_until(
                || ports.log.count("cycle_finished") >= 1,
                "initial sweep finished",
            )
            .await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            if expected_loaded {
                wait_until(
                    || {
                        let snapshot = handle.snapshot();
                        snapshot.integrations.len() == 1
                            && snapshot.integrations[0].revision == "aaa"
                    },
                    "verified snapshot installed despite offline intermittent client",
                )
                .await;
                wait_until(|| factory.started() >= 1, "worker started").await;
                factory.release(1);
                wait_integration_finished(&handle, 1).await;
            } else {
                let snapshot = handle.snapshot();
                assert!(
                    snapshot.integrations.is_empty(),
                    "offline always-on host must keep the snapshot unverified"
                );
            }
            handle.drain().await.unwrap();
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn runs_on_filters_daemon_schedule_to_the_matching_host() {
        let mut ports = ports();
        ports.declarations = Arc::new(TestDeclarations::new(vec![
            declaration_with_runs_on("on-a", IntegrationOrder::Independent, Some("node-a")),
            declaration_with_runs_on("on-b", IntegrationOrder::Independent, Some("node-b")),
            declaration_with_runs_on("anywhere", IntegrationOrder::Independent, None),
        ]));
        let factory = BlockingProviderFactory::new();
        let mut opts = options();
        opts.clear_scope();
        let (runtime, handle) = runtime_with_factory(
            &ports,
            opts,
            false,
            reconcile_node_config(2),
            "/flake",
            factory.clone(),
            "node-a",
            None,
        );
        let task = tokio::spawn(runtime.run());
        wait_until(|| factory.started() >= 2, "matching workers started").await;
        let snapshot = handle.snapshot();
        let names: Vec<&str> = snapshot
            .integrations
            .iter()
            .map(|entry| entry.integration.as_str())
            .collect();
        assert_eq!(names, vec!["anywhere", "on-a"]);
        factory.release(2);
        wait_integration_finished(&handle, 2).await;
        handle.drain().await.unwrap();
        task.await.unwrap().unwrap();
    }
}

#[cfg(test)]
mod jitter_tests {
    use super::jittered;

    #[test]
    fn jitter_stays_within_the_configured_spread() {
        for _ in 0..50 {
            let value = jittered(100, 10);
            assert!((90..=110).contains(&value), "got {value}");
        }
    }

    #[test]
    fn zero_jitter_is_exact() {
        assert_eq!(jittered(60, 0), 60);
    }

    #[test]
    fn tiny_intervals_do_not_underflow() {
        let value = jittered(1, 50);
        assert!((0..=2).contains(&value));
    }
}
