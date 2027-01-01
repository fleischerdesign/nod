//! Public event contract for the daemon, CLI streams and MCP observation.
//!
//! Events are adjacently tagged (`{"type": "...", "data": {...}}`). Event
//! payloads describe state and outcomes only; they never carry secrets.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::control::{IntegrationRunOutcome, TriggerKind};
use crate::deployment::{DeploymentState, HostOutcomeDto};
use crate::errors::NodError;
use crate::plan::DeploymentAction;
use crate::sync::SyncReport;
use crate::time::Timestamp;

/// Generates a fresh UUID v4 string for a daemon instance.
pub fn new_instance_id() -> String {
    Uuid::new_v4().to_string()
}

/// Identifier of one deployment run (UUID v4 string newtype).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(with = "String")]
pub struct RunId(pub String);

impl RunId {
    /// Generates a fresh run identifier.
    pub fn generate() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// The identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RunId {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().is_empty() {
            return Err(NodError::config("run id must not be empty"));
        }
        Ok(Self(value.to_string()))
    }
}

/// Identifier of one reconciliation cycle (UUID v4 string newtype).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(with = "String")]
pub struct CycleId(pub String);

impl CycleId {
    /// Generates a fresh cycle identifier.
    pub fn generate() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// The identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CycleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for CycleId {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().is_empty() {
            return Err(NodError::config("cycle id must not be empty"));
        }
        Ok(Self(value.to_string()))
    }
}

/// An event emitted by a deployment, reconciler cycle or daemon runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Event {
    /// Daemon process started.
    DaemonStarted {
        /// Process id.
        pid: u32,
        /// nod version.
        version: String,
    },
    /// Daemon configuration reloaded.
    DaemonReloaded {
        /// Number of integrations loaded.
        integrations: u32,
    },
    /// Daemon configuration reload failed.
    DaemonReloadFailed {
        /// Error message.
        message: String,
    },
    /// Daemon paused sweeps and integration runs.
    DaemonPaused {},
    /// Daemon resumed from paused state.
    DaemonResumed {},
    /// Daemon is draining before exit.
    DaemonDraining {},
    /// Daemon stopped cleanly.
    DaemonStopped {},
    /// A scheduled cycle or integration run was deferred by policy.
    CycleDeferred {
        /// Why the activity did not start.
        reason: String,
        /// When the next attempt is scheduled, when known.
        #[serde(default)]
        until: Option<Timestamp>,
    },
    /// Gate observed a new remote head.
    GateHeadChanged {
        /// Previous head, when known.
        previous: Option<String>,
        /// New head.
        head: String,
    },
    /// A gate evaluation completed.
    GateEvaluated {
        /// Run identifier.
        run_id: RunId,
        /// Gate name.
        gate: String,
        /// Whether the gate passed.
        passed: bool,
        /// Optional detail.
        detail: Option<String>,
    },
    /// A long-running operation started.
    OperationStarted {
        /// Run identifier.
        run_id: RunId,
        /// Operation name.
        operation: String,
        /// Hosts targeted by the operation.
        hosts: Vec<String>,
    },
    /// A long-running operation reported progress.
    OperationProgress {
        /// Run identifier.
        run_id: RunId,
        /// Operation name.
        operation: String,
        /// Host the step applies to, when host-scoped.
        #[serde(default)]
        host: Option<String>,
        /// Step label.
        step: String,
        /// Optional detail.
        #[serde(default)]
        message: Option<String>,
    },
    /// A long-running operation finished.
    OperationFinished {
        /// Run identifier.
        run_id: RunId,
        /// Operation name.
        operation: String,
        /// Whether the operation completed successfully.
        ok: bool,
        /// Error detail, when it failed.
        #[serde(default)]
        error: Option<String>,
    },
    /// Reconciliation cycle started.
    CycleStarted {
        /// Cycle identifier.
        cycle_id: CycleId,
        /// What triggered the cycle.
        trigger: TriggerKind,
    },
    /// Reconciliation cycle finished.
    CycleFinished {
        /// Cycle identifier.
        cycle_id: CycleId,
        /// Cycle report.
        report: SyncReport,
    },
    /// Fleet deployment started.
    DeploymentStarted {
        /// Run identifier.
        run_id: RunId,
        /// Deployment action.
        action: DeploymentAction,
        /// Whether this is a preview.
        dry_run: bool,
        /// Hosts targeted by the run.
        hosts: Vec<String>,
    },
    /// One host changed lifecycle state.
    HostStateChanged {
        /// Run identifier.
        run_id: RunId,
        /// Host name.
        host: String,
        /// New lifecycle state.
        state: DeploymentState,
    },
    /// Fleet deployment finished.
    DeploymentFinished {
        /// Run identifier.
        run_id: RunId,
        /// Whether the rollout aborted early.
        aborted: bool,
        /// Per-host outcomes.
        outcomes: Vec<HostOutcomeDto>,
        /// Wall-clock duration of the deployment run in milliseconds, when measured.
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    /// Integration run started.
    IntegrationStarted {
        /// Integration name.
        integration: String,
        /// Snapshot revision label the run is bound to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
    },
    /// Integration run finished.
    IntegrationFinished {
        /// Integration name.
        integration: String,
        /// Terminal outcome.
        outcome: IntegrationRunOutcome,
        /// Optional detail.
        detail: Option<String>,
        /// Snapshot revision label the run was bound to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
        /// Deterministic plan digest produced by the run, when any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_hash: Option<String>,
    },
    /// Cache upload committed (ids only; no paths or secrets).
    CacheUploadCommitted {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// NAR SHA-256 (narinfo form).
        nar_hash: String,
        /// Stored bytes.
        bytes_stored: u64,
    },
    /// Conflicting cache upload rejected or quarantined.
    CacheConflictRejected {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Existing NAR hash.
        existing_nar_hash: String,
        /// Incoming NAR hash.
        incoming_nar_hash: String,
    },
    /// Cache GC run finished.
    CacheGcFinished {
        /// Namespace.
        namespace: String,
        /// Whether this was a dry-run.
        dry_run: bool,
        /// Manifests removed.
        manifests_removed: u64,
        /// Chunks removed.
        chunks_removed: u64,
        /// Bytes reclaimed.
        bytes_reclaimed: u64,
    },
    /// Cache pin or unpin occurred.
    CachePinChanged {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Whether the path is now pinned.
        pinned: bool,
    },
    /// Cache path/namespace data was deleted.
    CacheDataDeleted {
        /// Namespace.
        namespace: String,
        /// Whether the whole namespace was deleted.
        namespace_deleted: bool,
        /// Manifests removed.
        manifests_removed: u64,
        /// Chunks removed.
        chunks_removed: u64,
        /// Bytes reclaimed.
        bytes_reclaimed: u64,
    },
    /// Tier 0 on-demand export/serve completed.
    CacheTier0Exported {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Chunks produced/served.
        chunks: u64,
        /// Raw bytes exported.
        bytes: u64,
    },
    /// Tier 0 on-demand export/serve failed.
    CacheTier0Failed {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Safe failure classification.
        reason: String,
    },
    /// Tier 1 staging cleanup evicted expired chunks.
    CacheStageEvicted {
        /// Chunks evicted.
        chunks: u64,
        /// Bytes reclaimed.
        bytes: u64,
    },
    /// A peer cache request was denied by authorization/policy.
    CachePeerDenied {
        /// Namespace requested.
        namespace: String,
        /// Requester node id hex.
        peer_node_id: String,
        /// Safe denial reason label.
        reason: String,
    },
    /// A client cache fetch completed.
    CacheFetchCompleted {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Chunks fetched remotely.
        chunks_fetched: u64,
        /// Bytes fetched remotely.
        bytes_fetched: u64,
        /// Paths imported.
        imported_paths: u64,
        /// Local-store paths skipped.
        local_store_skips: u64,
    },
    /// Tier 1b peer cache admitted/evicted entries.
    CachePeerCacheEvicted {
        /// Namespace.
        namespace: String,
        /// Manifests evicted.
        manifests: u64,
        /// Chunks evicted.
        chunks: u64,
        /// Bytes reclaimed.
        bytes: u64,
        /// Safe eviction reason (`ttl`, `quota`, `corrupt`, `tier0_duplicate`,
        /// `discard`, `namespace`).
        reason: String,
    },
    /// A fetch source failed and selection fell back to the next source.
    CachePeerFallback {
        /// Namespace.
        namespace: String,
        /// Safe fallback reason label.
        reason: String,
    },
    /// Explicit cache prefetch completed.
    CachePrefetchCompleted {
        /// Namespace.
        namespace: String,
        /// Prefetch target (`store` or `tier1b`).
        target: String,
        /// Requested root store paths.
        paths: u64,
        /// Manifests resolved/admitted.
        manifests: u64,
        /// Chunks fetched.
        chunks_fetched: u64,
        /// Bytes fetched.
        bytes_fetched: u64,
        /// Paths imported (store target).
        imported_paths: u64,
        /// Tier 1b evictions triggered.
        evictions: u64,
    },
    /// Policy-gated build-through completed and filled Tier 2.
    CacheBuildThroughCompleted {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Builder node id hex.
        builder_node_id: String,
        /// Manifests ingested.
        manifests: u64,
        /// Chunks ingested.
        chunks: u64,
        /// Bytes ingested.
        bytes: u64,
        /// Total latency in milliseconds.
        latency_ms: u64,
    },
    /// Build-through output was rejected by trust/policy or validation.
    CacheBuildThroughRejected {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Builder node id hex, when known.
        builder_node_id: Option<String>,
        /// Safe rejection reason label.
        reason: String,
    },
    /// Build-through failed (builder error, timeout, negative cache, bounds).
    CacheBuildThroughFailed {
        /// Namespace.
        namespace: String,
        /// Store path hash part.
        store_path_hash: String,
        /// Builder node id hex, when known.
        builder_node_id: Option<String>,
        /// Safe failure reason label.
        reason: String,
        /// Total latency in milliseconds.
        latency_ms: u64,
    },
    /// Cache signing keys rotated into overlap with a new primary.
    CacheKeysRotated {
        /// Namespace.
        namespace: String,
        /// New primary key id.
        new_key: String,
        /// Active signing key ids after the change.
        active_keys: Vec<String>,
    },
    /// A cache signing key was retired from signing.
    CacheKeysRetired {
        /// Namespace.
        namespace: String,
        /// Retired key id.
        key_name: String,
        /// Active signing key ids after the change.
        active_keys: Vec<String>,
    },
    /// A cache key id/trusted Nix key was revoked for a namespace.
    CacheKeyRevoked {
        /// Namespace.
        namespace: String,
        /// Revoked key id.
        key_name: String,
        /// Safe reason label.
        reason: String,
    },
    /// A cache scrub scan finished.
    CacheScrubCompleted {
        /// Namespace.
        namespace: String,
        /// Whether all checks passed.
        ok: bool,
        /// Manifests checked.
        manifests_checked: u64,
        /// Chunks checked.
        chunks_checked: u64,
        /// Variants checked.
        variants_checked: u64,
        /// Issues detected.
        issues: u64,
    },
    /// A cache repair run finished.
    CacheRepairCompleted {
        /// Namespace.
        namespace: String,
        /// Whether this was a dry-run.
        dry_run: bool,
        /// Findings before repair.
        issues: u64,
        /// Manifest objects rewritten.
        repaired_manifests: u64,
        /// Corrupt variants removed.
        removed_variants: u64,
        /// Objects quarantined/deleted.
        quarantined_objects: u64,
        /// Paths marked unavailable.
        unavailable_paths: u64,
        /// Bytes reclaimed.
        bytes_reclaimed: u64,
    },
    /// Store-path pull progress with safe bounded fields only.
    StorePathPullProgress {
        /// Bounded phase label.
        phase: String,
        /// SHA-256 hash key of the closure root, when known.
        #[serde(default)]
        root_hash: Option<String>,
        /// Total closure paths known so far.
        paths_total: u64,
        /// Paths processed so far.
        paths_done: u64,
        /// Total bytes known so far.
        bytes_total: u64,
        /// Bytes processed so far.
        bytes_done: u64,
    },
    /// Store-path pull completed and verified.
    StorePathPullCompleted {
        /// SHA-256 hash key of the closure root.
        root_hash: String,
        /// Verified closure digest hex.
        closure_digest: String,
        /// Last serving source node id hex.
        #[serde(default)]
        source_node_id: Option<String>,
        /// Total closure paths.
        paths_total: u64,
        /// Paths missing before the pull.
        paths_missing: u64,
        /// Paths imported during the pull.
        paths_imported: u64,
        /// Paths already present locally.
        paths_already_present: u64,
        /// Missing raw NAR bytes.
        bytes_missing: u64,
        /// Raw bytes downloaded.
        bytes_downloaded: u64,
        /// Chunks downloaded.
        chunks_downloaded: u64,
        /// Chunks reused from staging.
        chunks_reused: u64,
        /// Whether a recorded idempotent result was replayed.
        idempotent_replay: bool,
    },
    /// Store-path pull failed.
    StorePathPullFailed {
        /// SHA-256 hash key of the closure root.
        root_hash: String,
        /// Expected closure digest hex, when supplied.
        #[serde(default)]
        closure_digest: Option<String>,
        /// Stable `store.*` failure code.
        code: String,
        /// Bounded safe failure detail.
        #[serde(default)]
        reason: Option<String>,
    },
    /// Store-path chunks were served to an authorized peer.
    StorePathServed {
        /// Store-path protocol scope (`core` or `cache`).
        scope: String,
        /// SHA-256 hash key of the served store path.
        #[serde(default)]
        store_path_hash: Option<String>,
        /// Chunks sent.
        chunks: u64,
        /// Raw bytes sent.
        bytes: u64,
    },
    /// Store-path peer request was denied before serving.
    StorePathDenied {
        /// Requester node id hex.
        peer_node_id: String,
        /// Store-path protocol scope (`core` or `cache`).
        scope: String,
        /// Safe denial reason label.
        reason: String,
    },
    /// Published store closure root registration changed.
    StorePathPublicationChanged {
        /// SHA-256 hash key of the closure root.
        root_hash: String,
        /// Closure digest hex.
        closure_digest: String,
        /// Whether the root is now published.
        published: bool,
        /// Safe reason label.
        #[serde(default)]
        reason: Option<String>,
    },
    /// A store-path source was quarantined after a source-attributable failure.
    StorePathSourceQuarantined {
        /// Source node id hex.
        peer_node_id: String,
        /// Stable failure code/reason label.
        reason: String,
    },
    /// A store-path pull fell back to another source/attempt.
    StorePathFallback {
        /// Stable failure code/reason label.
        reason: String,
    },
    /// A signed pull permit was sent by the rollout coordinator.
    GitOpsPermitSent {
        /// Permit id.
        permit_id: String,
        /// Target host.
        target: String,
        /// Requested action.
        action: String,
        /// Permit sequence.
        sequence: u64,
        /// Rollout authority epoch.
        authority_epoch: u64,
        /// Plan hash the permit belongs to.
        plan_hash: String,
    },
    /// A target accepted and queued a signed pull permit.
    GitOpsPermitAccepted {
        /// Permit id.
        permit_id: String,
        /// Target host.
        target: String,
        /// Requested action.
        action: String,
        /// Permit sequence.
        sequence: u64,
        /// Rollout authority epoch.
        authority_epoch: u64,
        /// Plan hash the permit belongs to.
        plan_hash: String,
    },
    /// A target rejected a signed pull permit.
    GitOpsPermitRejected {
        /// Permit id, when parseable.
        permit_id: String,
        /// Target host, when known.
        #[serde(default)]
        target: Option<String>,
        /// Stable rejection code.
        code: String,
        /// Safe rejection detail.
        detail: String,
    },
    /// A target finished executing a pull permit (success or failure).
    GitOpsPermitExecuted {
        /// Permit id.
        permit_id: String,
        /// Target host.
        target: String,
        /// Action performed.
        action: String,
        /// Permit sequence.
        sequence: u64,
        /// Rollout authority epoch.
        authority_epoch: u64,
        /// Plan hash the permit belongs to.
        plan_hash: String,
        /// Whether execution succeeded.
        ok: bool,
        /// Safe failure detail, when failed.
        #[serde(default)]
        detail: Option<String>,
        /// Health verdict label observed, when available (ADR-098 metric
        /// source; no host or closure labels).
        #[serde(default)]
        verdict: Option<String>,
    },
    /// A customer-held target accepted a release authorization (ADR-091).
    ReleaseAuthorizationAccepted {
        /// Authorization id.
        authorization_id: String,
        /// Customer release counter.
        release: u64,
        /// Signer public key hex.
        signer: String,
        /// Canonical authorization digest hex.
        authorization_digest: String,
        /// Permit id that carried the authorization.
        permit_id: String,
        /// Target host.
        target: String,
    },
    /// A customer-held target rejected a permit or authorization (ADR-091).
    ReleaseAuthorizationRejected {
        /// Permit id.
        permit_id: String,
        /// Target host, when known.
        #[serde(default)]
        target: Option<String>,
        /// Stable rejection code.
        code: String,
        /// Safe rejection detail.
        detail: String,
    },
    /// A target assessed or performed a device-local rollback after a
    /// post-activation `Degraded` verdict (ADR-098).
    PullLocalRollback {
        /// Permit id.
        permit_id: String,
        /// Target host.
        target: String,
        /// Outcome label (`succeeded`, `failed`, `skipped`,
        /// `rollback_unhealthy`).
        outcome: String,
        /// Stable reason code, when not a plain success.
        #[serde(default)]
        reason_code: Option<String>,
    },
    /// Boot assessment fell back to an older generation (ADR-099).
    BootFallback {
        /// Profile closure that failed to boot.
        target: String,
        /// Booted fallback closure.
        booted: String,
        /// Stable reason code (`boot_fallback`), when present.
        #[serde(default)]
        reason_code: Option<String>,
    },
    /// An interrupted GitOps rollout resumed from persisted state.
    RolloutResumed {
        /// Git revision being rolled out.
        revision: String,
        /// Plan hash of the resumed rollout.
        plan_hash: String,
        /// Rollout authority epoch.
        authority_epoch: u64,
        /// Persisted phase resumed from.
        phase: String,
        /// Persisted wave index resumed from.
        wave_index: usize,
    },
    /// An interrupted GitOps rollout was reset/aborted instead of mixed.
    RolloutReset {
        /// Typed reset reason code (`gitops.plan_changed` or state-invalid).
        code: String,
        /// Previous rollout revision, when known.
        #[serde(default)]
        previous_revision: Option<String>,
        /// Previous rollout plan hash, when known.
        #[serde(default)]
        previous_plan_hash: Option<String>,
        /// New revision, when known.
        #[serde(default)]
        revision: Option<String>,
        /// New plan hash, when known.
        #[serde(default)]
        plan_hash: Option<String>,
        /// Safe detail.
        detail: String,
    },
    /// Distributed build plan preview completed.
    BuildPlanPreviewed {
        /// Plan hash.
        plan_hash: String,
        /// Graph digest.
        graph_digest: String,
        /// Adapter id.
        adapter_id: String,
    },
    /// Distributed build fell back deterministically before building.
    BuildPlanFallback {
        /// Adapter id.
        adapter_id: String,
        /// Bounded reason.
        reason: String,
    },
    /// Build campaign planned.
    BuildCampaignPlanned {
        /// Campaign id.
        campaign_id: String,
        /// Plan hash.
        plan_hash: String,
        /// Graph digest.
        graph_digest: String,
    },
    /// Build campaign started.
    BuildCampaignStarted {
        /// Campaign id.
        campaign_id: String,
        /// Plan hash.
        plan_hash: String,
    },
    /// Build campaign resumed.
    BuildCampaignResumed {
        /// Campaign id.
        campaign_id: String,
        /// Plan hash.
        plan_hash: String,
        /// Resume count.
        resume_count: u32,
    },
    /// Build campaign completed.
    BuildCampaignCompleted {
        /// Campaign id.
        campaign_id: String,
        /// Plan hash.
        plan_hash: String,
    },
    /// Build campaign failed.
    BuildCampaignFailed {
        /// Campaign id.
        campaign_id: String,
        /// Plan hash.
        plan_hash: String,
        /// Stable failure code.
        code: String,
        /// Bounded detail.
        detail: String,
    },
    /// Build campaign cancelled.
    BuildCampaignCancelled {
        /// Campaign id.
        campaign_id: String,
        /// Plan hash.
        plan_hash: String,
        /// Bounded reason.
        #[serde(default)]
        detail: Option<String>,
    },
    /// Build lease issued.
    BuildLeaseIssued {
        /// Campaign id.
        campaign_id: String,
        /// Lease id.
        lease_id: String,
        /// Covered step ids.
        step_ids: Vec<String>,
        /// Builder node id.
        builder_node_id: String,
        /// Fencing token.
        fencing_token: u64,
    },
    /// Build lease accepted.
    BuildLeaseAccepted {
        /// Campaign id.
        campaign_id: String,
        /// Lease id.
        lease_id: String,
        /// Fencing token.
        fencing_token: u64,
    },
    /// Build lease rejected.
    BuildLeaseRejected {
        /// Campaign id.
        campaign_id: String,
        /// Lease id.
        lease_id: String,
        /// Bounded detail.
        #[serde(default)]
        detail: Option<String>,
    },
    /// Build lease expired.
    BuildLeaseExpired {
        /// Campaign id.
        campaign_id: String,
        /// Lease id.
        lease_id: String,
        /// Fencing token.
        fencing_token: u64,
    },
    /// Build lease cancelled.
    BuildLeaseCancelled {
        /// Campaign id.
        campaign_id: String,
        /// Lease id.
        lease_id: String,
        /// Fencing token.
        fencing_token: u64,
    },
    /// Build step queued.
    BuildStepQueued {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
    },
    /// Build step ready.
    BuildStepReady {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
    },
    /// Build step assigned to a builder lease.
    BuildStepAssigned {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
        /// Lease id.
        lease_id: String,
        /// Builder node id.
        builder_node_id: String,
        /// Fencing token.
        fencing_token: u64,
    },
    /// Build step running.
    BuildStepRunning {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
        /// Lease id.
        lease_id: String,
        /// Fencing token.
        fencing_token: u64,
    },
    /// Build step served from verified cache.
    BuildStepCached {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
    },
    /// Build step outputs verified.
    BuildStepVerified {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
        /// Verification mode.
        mode: String,
        /// Whether verification passed.
        verified: bool,
    },
    /// Build step failed.
    BuildStepFailed {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
        /// Stable failure code.
        code: String,
        /// Bounded detail.
        detail: String,
    },
    /// Build step retry scheduled.
    BuildStepRetried {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
        /// Next attempt number.
        attempt: u32,
        /// Stable failure code.
        code: String,
        /// Bounded detail.
        detail: String,
    },
    /// Build step completed.
    BuildStepCompleted {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
    },
    /// Build output verification failed/quarantined.
    BuildVerificationFailed {
        /// Campaign id.
        campaign_id: String,
        /// Step id.
        step_id: String,
        /// Bounded detail.
        detail: String,
    },
    /// Build policy denial.
    BuildPolicyDenied {
        /// Action id.
        action: String,
        /// Bounded detail.
        detail: String,
    },
    /// Build node/authority revocation or loss.
    BuildRevoked {
        /// Campaign id, when known.
        #[serde(default)]
        campaign_id: Option<String>,
        /// Node id, when known.
        #[serde(default)]
        node_id: Option<String>,
        /// Bounded detail.
        detail: String,
    },
    /// An enrollment token was issued.
    EnrollmentTokenIssued {
        /// Token id.
        token_id: String,
        /// Token kind (`single_device` or `batch`).
        kind: String,
        /// Optional host binding.
        #[serde(default)]
        host_binding: Option<String>,
        /// Optional replaced old node id.
        #[serde(default)]
        replaces_node_id: Option<String>,
        /// Maximum uses.
        max_uses: u32,
        /// Token expiry.
        expires_at: Timestamp,
        /// Issuing operator principal display id.
        issued_by: String,
    },
    /// An enrollment token was revoked.
    EnrollmentTokenRevoked {
        /// Token id.
        token_id: String,
        /// Revoking operator principal display id.
        revoked_by: String,
        /// Optional revocation reason.
        #[serde(default)]
        reason: Option<String>,
    },
    /// A batch or re-enrollment device is pending operator acceptance.
    EnrollmentPending {
        /// Device node id.
        node_id: String,
        /// Effective hostname.
        hostname: String,
        /// Token id.
        token_id: String,
        /// Display code.
        display_code: String,
        /// Display label.
        display_label: String,
        /// First seen time.
        first_seen_at: Timestamp,
        /// Pending expiry time.
        pending_expires_at: Timestamp,
    },
    /// A device became active.
    EnrollmentActive {
        /// Device node id.
        node_id: String,
        /// Hostname.
        hostname: String,
        /// Token id.
        token_id: String,
        /// First seen time.
        first_seen_at: Timestamp,
        /// Enrollment/acceptance time.
        enrolled_at: Timestamp,
        /// Re-enrollment old node id, when a replacement.
        #[serde(default)]
        replaces_node_id: Option<String>,
    },
    /// A device enrollment was rejected.
    EnrollmentRejected {
        /// Device node id.
        node_id: String,
        /// Token id.
        token_id: String,
        /// Optional reason.
        #[serde(default)]
        reason: Option<String>,
    },
    /// A pending device expired by cleanup.
    EnrollmentExpired {
        /// Device node id.
        node_id: String,
        /// Token id.
        token_id: String,
        /// Expiry time.
        expired_at: Timestamp,
    },
    /// An old device was revoked by accepted re-enrollment.
    EnrollmentReplaced {
        /// Old device node id.
        old_node_id: String,
        /// New device node id.
        new_node_id: String,
        /// Hostname.
        hostname: String,
        /// Token id.
        token_id: String,
    },
    /// Device-local enrollment state changed (secret-free).
    EnrollmentLocalState {
        /// Local state (`pending`, `active`, `failed:<code>`, ...).
        state: String,
        /// Token id, when known.
        #[serde(default)]
        token_id: Option<String>,
        /// Device node id.
        node_id: String,
        /// Coordinator node id.
        coordinator_node_id: String,
        /// Hostname.
        hostname: String,
        /// Display code, when known.
        #[serde(default)]
        display_code: Option<String>,
        /// Display label.
        display_label: String,
        /// Coordinator first-seen time, when known.
        #[serde(default)]
        first_seen_at: Option<Timestamp>,
        /// Pending expiry, when pending.
        #[serde(default)]
        pending_expires_at: Option<Timestamp>,
        /// Last error code, when failed.
        #[serde(default)]
        last_error_code: Option<String>,
    },
}

impl Event {
    /// The snake_case event type label.
    pub fn kind(&self) -> &'static str {
        match self {
            Event::DaemonStarted { .. } => "daemon_started",
            Event::DaemonReloaded { .. } => "daemon_reloaded",
            Event::DaemonReloadFailed { .. } => "daemon_reload_failed",
            Event::DaemonPaused {} => "daemon_paused",
            Event::DaemonResumed {} => "daemon_resumed",
            Event::DaemonDraining {} => "daemon_draining",
            Event::DaemonStopped {} => "daemon_stopped",
            Event::CycleDeferred { .. } => "cycle_deferred",
            Event::GateHeadChanged { .. } => "gate_head_changed",
            Event::GateEvaluated { .. } => "gate_evaluated",
            Event::OperationStarted { .. } => "operation_started",
            Event::OperationProgress { .. } => "operation_progress",
            Event::OperationFinished { .. } => "operation_finished",
            Event::CycleStarted { .. } => "cycle_started",
            Event::CycleFinished { .. } => "cycle_finished",
            Event::DeploymentStarted { .. } => "deployment_started",
            Event::HostStateChanged { .. } => "host_state_changed",
            Event::DeploymentFinished { .. } => "deployment_finished",
            Event::IntegrationStarted { .. } => "integration_started",
            Event::IntegrationFinished { .. } => "integration_finished",
            Event::CacheUploadCommitted { .. } => "cache_upload_committed",
            Event::CacheConflictRejected { .. } => "cache_conflict_rejected",
            Event::CacheGcFinished { .. } => "cache_gc_finished",
            Event::CachePinChanged { .. } => "cache_pin_changed",
            Event::CacheDataDeleted { .. } => "cache_data_deleted",
            Event::CacheTier0Exported { .. } => "cache_tier0_exported",
            Event::CacheTier0Failed { .. } => "cache_tier0_failed",
            Event::CacheStageEvicted { .. } => "cache_stage_evicted",
            Event::CachePeerDenied { .. } => "cache_peer_denied",
            Event::CacheFetchCompleted { .. } => "cache_fetch_completed",
            Event::CachePeerCacheEvicted { .. } => "cache_peer_cache_evicted",
            Event::CachePeerFallback { .. } => "cache_peer_fallback",
            Event::CachePrefetchCompleted { .. } => "cache_prefetch_completed",
            Event::CacheBuildThroughCompleted { .. } => "cache_build_through_completed",
            Event::CacheBuildThroughRejected { .. } => "cache_build_through_rejected",
            Event::CacheBuildThroughFailed { .. } => "cache_build_through_failed",
            Event::CacheKeysRotated { .. } => "cache_keys_rotated",
            Event::CacheKeysRetired { .. } => "cache_keys_retired",
            Event::CacheKeyRevoked { .. } => "cache_key_revoked",
            Event::CacheScrubCompleted { .. } => "cache_scrub_completed",
            Event::CacheRepairCompleted { .. } => "cache_repair_completed",
            Event::StorePathPullProgress { .. } => "store_path_pull_progress",
            Event::StorePathPullCompleted { .. } => "store_path_pull_completed",
            Event::StorePathPullFailed { .. } => "store_path_pull_failed",
            Event::StorePathServed { .. } => "store_path_served",
            Event::StorePathDenied { .. } => "store_path_denied",
            Event::StorePathPublicationChanged { .. } => "store_path_publication_changed",
            Event::StorePathSourceQuarantined { .. } => "store_path_source_quarantined",
            Event::StorePathFallback { .. } => "store_path_fallback",
            Event::GitOpsPermitSent { .. } => "gitops_permit_sent",
            Event::GitOpsPermitAccepted { .. } => "gitops_permit_accepted",
            Event::GitOpsPermitRejected { .. } => "gitops_permit_rejected",
            Event::GitOpsPermitExecuted { .. } => "gitops_permit_executed",
            Event::ReleaseAuthorizationAccepted { .. } => "release_authorization_accepted",
            Event::ReleaseAuthorizationRejected { .. } => "release_authorization_rejected",
            Event::PullLocalRollback { .. } => "pull_local_rollback",
            Event::BootFallback { .. } => "boot_fallback",
            Event::RolloutResumed { .. } => "rollout_resumed",
            Event::RolloutReset { .. } => "rollout_reset",
            Event::BuildPlanPreviewed { .. } => "build_plan_previewed",
            Event::BuildPlanFallback { .. } => "build_plan_fallback",
            Event::BuildCampaignPlanned { .. } => "build_campaign_planned",
            Event::BuildCampaignStarted { .. } => "build_campaign_started",
            Event::BuildCampaignResumed { .. } => "build_campaign_resumed",
            Event::BuildCampaignCompleted { .. } => "build_campaign_completed",
            Event::BuildCampaignFailed { .. } => "build_campaign_failed",
            Event::BuildCampaignCancelled { .. } => "build_campaign_cancelled",
            Event::BuildLeaseIssued { .. } => "build_lease_issued",
            Event::BuildLeaseAccepted { .. } => "build_lease_accepted",
            Event::BuildLeaseRejected { .. } => "build_lease_rejected",
            Event::BuildLeaseExpired { .. } => "build_lease_expired",
            Event::BuildLeaseCancelled { .. } => "build_lease_cancelled",
            Event::BuildStepQueued { .. } => "build_step_queued",
            Event::BuildStepReady { .. } => "build_step_ready",
            Event::BuildStepAssigned { .. } => "build_step_assigned",
            Event::BuildStepRunning { .. } => "build_step_running",
            Event::BuildStepCached { .. } => "build_step_cached",
            Event::BuildStepVerified { .. } => "build_step_verified",
            Event::BuildStepFailed { .. } => "build_step_failed",
            Event::BuildStepRetried { .. } => "build_step_retried",
            Event::BuildStepCompleted { .. } => "build_step_completed",
            Event::BuildVerificationFailed { .. } => "build_verification_failed",
            Event::BuildPolicyDenied { .. } => "build_policy_denied",
            Event::BuildRevoked { .. } => "build_revoked",
            Event::EnrollmentTokenIssued { .. } => "enrollment_token_issued",
            Event::EnrollmentTokenRevoked { .. } => "enrollment_token_revoked",
            Event::EnrollmentPending { .. } => "enrollment_pending",
            Event::EnrollmentActive { .. } => "enrollment_active",
            Event::EnrollmentRejected { .. } => "enrollment_rejected",
            Event::EnrollmentExpired { .. } => "enrollment_expired",
            Event::EnrollmentReplaced { .. } => "enrollment_replaced",
            Event::EnrollmentLocalState { .. } => "enrollment_local_state",
        }
    }
}

/// One sequenced event in a journal or stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventRecord {
    /// Daemon instance (or one-shot stream) that produced the record.
    pub instance_id: String,
    /// Monotonic sequence number per instance, starting at 1.
    pub seq: u64,
    /// When the event was recorded.
    pub at: Timestamp,
    /// The event payload.
    pub event: Event,
}

/// Position in an event journal, serialized as `"<instance_id>:<seq>"`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventCursor {
    /// Instance the sequence belongs to.
    pub instance_id: String,
    /// Sequence number of the record the cursor points at.
    pub seq: u64,
}

impl EventCursor {
    /// Builds a cursor from its parts.
    pub fn new(instance_id: impl Into<String>, seq: u64) -> Self {
        Self {
            instance_id: instance_id.into(),
            seq,
        }
    }

    /// Parses `"<instance_id>:<seq>"`.
    pub fn parse(value: &str) -> Result<Self, NodError> {
        let Some((instance_id, seq)) = value.rsplit_once(':') else {
            return Err(NodError::config(format!(
                "invalid event cursor '{value}': expected <instance_id>:<seq>"
            )));
        };
        if instance_id.is_empty() {
            return Err(NodError::config(format!(
                "invalid event cursor '{value}': empty instance id"
            )));
        }
        let seq = seq.parse::<u64>().map_err(|_| {
            NodError::config(format!(
                "invalid event cursor '{value}': sequence is not a non-negative integer"
            ))
        })?;
        Ok(Self {
            instance_id: instance_id.to_string(),
            seq,
        })
    }
}

impl fmt::Display for EventCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.instance_id, self.seq)
    }
}

impl FromStr for EventCursor {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for EventCursor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for EventCursor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        EventCursor::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for EventCursor {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "EventCursor".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::EventCursor").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^.+:[0-9]+$",
            "description": "Event cursor formatted as <instance_id>:<seq>"
        })
    }
}

/// One page of event records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsPage {
    /// Records in journal order.
    pub records: Vec<EventRecord>,
    /// Cursor to pass as `after` for the next page, when more exist.
    #[serde(default)]
    pub next_cursor: Option<EventCursor>,
    /// Cursor of the latest record known to the journal.
    #[serde(default)]
    pub latest_cursor: Option<EventCursor>,
    /// Whether older records were omitted from this page.
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn record(event: Event) -> EventRecord {
        EventRecord {
            instance_id: "11111111-1111-4111-8111-111111111111".to_string(),
            seq: 1,
            at: from_unix_secs(1_700_000_000),
            event,
        }
    }

    #[test]
    fn events_are_adjacently_tagged_snake_case() {
        let value = serde_json::to_value(record(Event::DaemonPaused {})).unwrap();
        assert_eq!(value["event"]["type"], "daemon_paused");
        assert_eq!(value["event"]["data"], serde_json::json!({}));

        let value = serde_json::to_value(record(Event::DaemonStarted {
            pid: 42,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }))
        .unwrap();
        assert_eq!(value["event"]["type"], "daemon_started");
        assert_eq!(value["event"]["data"]["pid"], 42);
        assert_eq!(value["event"]["data"]["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn event_record_timestamps_are_rfc3339() {
        let value = serde_json::to_value(record(Event::DaemonStopped {})).unwrap();
        assert!(value["at"]
            .as_str()
            .unwrap()
            .starts_with("2023-11-14T22:13:20"));
    }

    #[test]
    fn operation_and_gate_events_serialize_with_expected_fields() {
        let run_id = RunId("run-1".to_string());
        let started = serde_json::to_value(record(Event::OperationStarted {
            run_id: run_id.clone(),
            operation: "fleet_plan".to_string(),
            hosts: vec!["atlas".to_string(), "boreas".to_string()],
        }))
        .unwrap();
        assert_eq!(started["event"]["type"], "operation_started");
        assert_eq!(started["event"]["data"]["run_id"], "run-1");
        assert_eq!(started["event"]["data"]["operation"], "fleet_plan");
        assert_eq!(
            started["event"]["data"]["hosts"],
            serde_json::json!(["atlas", "boreas"])
        );

        let progress = serde_json::to_value(record(Event::OperationProgress {
            run_id: run_id.clone(),
            operation: "fleet_plan".to_string(),
            host: Some("atlas".to_string()),
            step: "build".to_string(),
            message: Some("building".to_string()),
        }))
        .unwrap();
        assert_eq!(progress["event"]["type"], "operation_progress");
        assert_eq!(progress["event"]["data"]["host"], "atlas");
        assert_eq!(progress["event"]["data"]["step"], "build");
        assert_eq!(progress["event"]["data"]["message"], "building");

        let finished = serde_json::to_value(record(Event::OperationFinished {
            run_id: run_id.clone(),
            operation: "fleet_plan".to_string(),
            ok: false,
            error: Some("failed".to_string()),
        }))
        .unwrap();
        assert_eq!(finished["event"]["type"], "operation_finished");
        assert_eq!(finished["event"]["data"]["ok"], false);
        assert_eq!(finished["event"]["data"]["error"], "failed");

        let gate = serde_json::to_value(record(Event::GateEvaluated {
            run_id,
            gate: "canary".to_string(),
            passed: true,
            detail: None,
        }))
        .unwrap();
        assert_eq!(gate["event"]["type"], "gate_evaluated");
        assert_eq!(gate["event"]["data"]["gate"], "canary");
        assert_eq!(gate["event"]["data"]["passed"], true);
    }

    #[test]
    fn deployment_finished_carries_optional_duration() {
        let value = serde_json::to_value(record(Event::DeploymentFinished {
            run_id: RunId("run-1".to_string()),
            aborted: false,
            outcomes: vec![HostOutcomeDto {
                host: "atlas".to_string(),
                state: DeploymentState::Completed,
                ok: true,
                rolled_back: false,
                failure: None,
                health_verified: Some(true),
                health_verdict: None,
                duration_ms: Some(25),
            }],
            duration_ms: Some(30),
        }))
        .unwrap();
        assert_eq!(value["event"]["type"], "deployment_finished");
        assert_eq!(value["event"]["data"]["duration_ms"], 30);
        assert_eq!(value["event"]["data"]["outcomes"][0]["duration_ms"], 25);
    }

    #[test]
    fn cursor_round_trips_as_a_string() {
        let cursor = EventCursor::new("instance-a", 7);
        assert_eq!(cursor.to_string(), "instance-a:7");
        let json = serde_json::to_string(&cursor).unwrap();
        assert_eq!(json, "\"instance-a:7\"");
        let back: EventCursor = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cursor);
        assert_eq!("instance-a:7".parse::<EventCursor>().unwrap(), cursor);
    }

    #[test]
    fn malformed_cursors_are_rejected() {
        assert!(EventCursor::parse("no-colon").is_err());
        assert!(EventCursor::parse(":1").is_err());
        assert!(EventCursor::parse("id:not-a-number").is_err());
    }

    #[test]
    fn ids_generate_distinct_uuid_values() {
        let a = RunId::generate();
        let b = RunId::generate();
        assert_ne!(a, b);
        assert_eq!(Uuid::parse_str(a.as_str()).unwrap().get_version_num(), 4);
        let c = CycleId::generate();
        assert_eq!(Uuid::parse_str(c.as_str()).unwrap().get_version_num(), 4);
    }

    #[test]
    fn events_page_round_trips() {
        let page = EventsPage {
            records: vec![record(Event::DaemonDraining {})],
            next_cursor: Some(EventCursor::new("a", 1)),
            latest_cursor: Some(EventCursor::new("a", 1)),
            truncated: false,
        };
        let json = serde_json::to_string(&page).unwrap();
        let back: EventsPage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, page);
    }
}
