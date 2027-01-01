//! Daemon runtime snapshot and control-plane value objects.
//!
//! These types are the public observation contract served by `daemon_status`
//! and `daemon_events`. They are pure domain values: no socket, runtime or
//! scheduling implementation lives here.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::capability::NodeDescriptor;
use crate::deployment::DeploymentState;
use crate::enrollment::EnrollmentRuntimeMetrics;
use crate::event::{CycleId, EventRecord};
use crate::provider::IntegrationOrder;
use crate::sync::SyncReport;
use crate::time::Timestamp;

/// Default local daemon socket path.
pub const DEFAULT_DAEMON_SOCKET: &str = "/run/nod/daemon.sock";

/// Schema version of the runtime snapshot document.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Which daemon instance an operation targets.
///
/// An empty target means the local default socket. `host` selects a remote
/// fleet host; `socket` overrides the socket path on that host (or locally).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonTarget {
    /// Fleet host name; `None`/`local` means this machine. Remote daemon control is not tunnelled through a shell transport.
    #[serde(default)]
    pub host: Option<String>,
    /// Socket path override.
    #[serde(default)]
    pub socket: Option<String>,
}

impl DaemonTarget {
    /// Whether this target addresses the local machine.
    pub fn is_local(&self) -> bool {
        matches!(self.host.as_deref(), None | Some("local"))
    }

    /// The socket path to use, defaulting to [`DEFAULT_DAEMON_SOCKET`].
    pub fn socket_path(&self) -> String {
        self.socket
            .clone()
            .unwrap_or_else(|| DEFAULT_DAEMON_SOCKET.to_string())
    }
}

/// A daemon target resolved to a concrete local Unix socket.
///
/// Internal transport value; the public machine contract uses [`DaemonTarget`].
/// Remote node operations use the node protocol capability router instead of
/// tunnelling the local control socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedDaemonTarget {
    /// Local Unix domain socket.
    Local {
        /// Socket path on this machine.
        socket: String,
    },
}

impl ResolvedDaemonTarget {
    /// The socket path this target addresses.
    pub fn socket(&self) -> &str {
        match self {
            ResolvedDaemonTarget::Local { socket } => socket,
        }
    }

    /// Whether this target is local.
    pub fn is_local(&self) -> bool {
        matches!(self, ResolvedDaemonTarget::Local { .. })
    }
}

/// Daemon lifecycle phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    /// Starting up: validating options, binding, self-checking.
    Starting,
    /// Serving normally.
    Running,
    /// Draining: finishing the active activity before exit.
    Draining,
}

/// What triggered a cycle or pending sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    /// The periodic sweep cadence.
    Schedule,
    /// A remote-head change observed by the gate.
    Gate,
    /// An explicit control trigger.
    Manual,
}

/// Result of a manual trigger request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TriggerOutcome {
    /// A sweep started immediately.
    Started,
    /// A sweep was queued until the current activity finishes.
    Queued,
}

/// Outcome of one integration run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationRunOutcome {
    /// No changes were planned.
    Unchanged,
    /// A plan was produced without applying it.
    Planned,
    /// Changes were applied.
    Applied,
    /// The policy refused the plan.
    Refused,
    /// The integration, its adapter or a change failed.
    Failed,
    /// The run was deferred (for example lock contention).
    Deferred,
}

/// Per-host progress during a sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostProgress {
    /// Host name.
    pub host: String,
    /// Current lifecycle state.
    pub state: DeploymentState,
    /// Optional detail.
    #[serde(default)]
    pub detail: Option<String>,
}

/// The single activity a runtime may be executing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Activity {
    /// Nothing is running.
    #[default]
    Idle,
    /// A reconciliation sweep is running.
    Sweep {
        /// When the sweep started.
        started_at: Timestamp,
        /// What triggered it.
        trigger: TriggerKind,
        /// Cycle identifier, once assigned.
        #[serde(default)]
        cycle_id: Option<CycleId>,
        /// Per-host progress.
        #[serde(default)]
        hosts: Vec<HostProgress>,
    },
    /// An integration run is in progress.
    Integration {
        /// Integration name.
        integration: String,
        /// Integration ordering group.
        order: IntegrationOrder,
        /// When the run started.
        started_at: Timestamp,
    },
    /// A remote-head gate check is running.
    Gate {
        /// When the check started.
        started_at: Timestamp,
    },
    /// A configuration reload is running.
    Reload {
        /// When the reload started.
        started_at: Timestamp,
    },
}

/// Snapshot of the last completed cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CycleSnapshot {
    /// Cycle identifier.
    pub cycle_id: CycleId,
    /// What triggered the cycle.
    pub trigger: TriggerKind,
    /// When the cycle started.
    pub started_at: Timestamp,
    /// When the cycle finished.
    pub finished_at: Timestamp,
    /// Cycle report.
    pub report: SyncReport,
}

/// Schedule deadlines and cadence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleSnapshot {
    /// Next sweep deadline, when scheduled.
    #[serde(default)]
    pub next_sweep_at: Option<Timestamp>,
    /// Next gate deadline, when the gate is enabled.
    #[serde(default)]
    pub next_gate_at: Option<Timestamp>,
    /// Configured sweep interval in seconds.
    pub interval_secs: u64,
    /// Configured gate interval in seconds (0 disables the gate).
    pub gate_interval_secs: u64,
    /// Backoff deadline after a failed cycle.
    #[serde(default)]
    pub backoff_until: Option<Timestamp>,
    /// Revision the backoff belongs to.
    #[serde(default)]
    pub backoff_rev: Option<String>,
}

/// Runtime view of one declared integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationRuntimeSnapshot {
    /// Integration name.
    pub integration: String,
    /// Ordering group.
    pub order: IntegrationOrder,
    /// Whether the daemon applies this integration.
    pub apply: bool,
    /// Cadence in seconds.
    pub interval_secs: u64,
    /// Next scheduled run.
    pub next_run_at: Timestamp,
    /// Consecutive failures.
    pub failures: u32,
    /// Current failure condition, when any.
    #[serde(default)]
    pub condition: Option<String>,
    /// When the integration last ran.
    #[serde(default)]
    pub last_run_at: Option<Timestamp>,
    /// Outcome of the last run.
    #[serde(default)]
    pub last_outcome: Option<IntegrationRunOutcome>,
    /// Revision label of the declaration snapshot.
    #[serde(default)]
    pub revision: String,
    /// Whether a worker is currently running this integration.
    #[serde(default)]
    pub running: bool,
    /// When the running worker started.
    #[serde(default)]
    pub running_since: Option<Timestamp>,
    /// Plan digest produced by the last completed run, when any.
    #[serde(default)]
    pub plan_hash: Option<String>,
}

/// The scope a daemon owns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScopeSummary {
    /// Explicit target names/globs.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Whether every discovered host is targeted.
    pub all: bool,
    /// Tag filter, when any.
    #[serde(default)]
    pub tag: Option<String>,
    /// Role filter, when any.
    #[serde(default)]
    pub role: Option<String>,
}

/// Last gate observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateSnapshot {
    /// When the head was observed.
    pub observed_at: Timestamp,
    /// Observed remote head.
    pub head: String,
}

/// Core store-path distribution counters and gauges (bounded labels only).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoreDistributionMetrics {
    /// Completed store-path pulls.
    #[serde(default)]
    pub pulls_completed: u64,
    /// Failed store-path pulls.
    #[serde(default)]
    pub pulls_failed: u64,
    /// Total closure paths observed in completed pulls.
    #[serde(default)]
    pub paths_total: u64,
    /// Paths imported by pulls.
    #[serde(default)]
    pub paths_imported: u64,
    /// Paths already present locally during pulls.
    #[serde(default)]
    pub paths_already_present: u64,
    /// Missing raw NAR bytes in completed pulls.
    #[serde(default)]
    pub bytes_missing: u64,
    /// Raw NAR/chunk bytes downloaded by pulls.
    #[serde(default)]
    pub bytes_downloaded: u64,
    /// Chunks downloaded by pulls.
    #[serde(default)]
    pub chunks_downloaded: u64,
    /// Chunks reused from staging by pulls.
    #[serde(default)]
    pub chunks_reused: u64,
    /// Store-path serving requests/streams completed.
    #[serde(default)]
    pub served_requests: u64,
    /// Raw bytes served to peers.
    #[serde(default)]
    pub served_bytes: u64,
    /// Store-path peer requests denied by authorization.
    #[serde(default)]
    pub denied: u64,
    /// Published closure root registrations.
    #[serde(default)]
    pub publications: u64,
    /// Sources quarantined after failures.
    #[serde(default)]
    pub quarantines: u64,
    /// Source/attempt fallbacks after failures.
    #[serde(default)]
    pub fallbacks: u64,
    /// Current staging bytes used + reserved gauge.
    #[serde(default)]
    pub staging_bytes: u64,
    /// Current active store-path exports gauge.
    #[serde(default)]
    pub active_exports: u64,
}

/// Device-local rollback outcomes counted without host/closure labels.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullLocalRollbackMetrics {
    /// Successful rollbacks.
    #[serde(default)]
    pub succeeded: u64,
    /// Failed rollbacks.
    #[serde(default)]
    pub failed: u64,
    /// Skipped rollbacks (for example no previous closure).
    #[serde(default)]
    pub skipped: u64,
    /// Restored system was still degraded.
    #[serde(default)]
    pub rollback_unhealthy: u64,
}

impl PullLocalRollbackMetrics {
    /// Counts one outcome label.
    pub fn record(&mut self, outcome: &str) {
        match outcome {
            "succeeded" => self.succeeded = self.succeeded.saturating_add(1),
            "failed" => self.failed = self.failed.saturating_add(1),
            "skipped" => self.skipped = self.skipped.saturating_add(1),
            "rollback_unhealthy" => {
                self.rollback_unhealthy = self.rollback_unhealthy.saturating_add(1)
            }
            _ => {}
        }
    }
}

/// Post-activation health verdicts counted without host/closure labels.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullHealthVerdictMetrics {
    /// Healthy verdicts.
    #[serde(default)]
    pub healthy: u64,
    /// Degraded verdicts.
    #[serde(default)]
    pub degraded: u64,
    /// Degraded but pre-existing verdicts.
    #[serde(default)]
    pub degraded_pre_existing: u64,
    /// Pending-reboot verdicts.
    #[serde(default)]
    pub pending_reboot: u64,
    /// Unverified verdicts.
    #[serde(default)]
    pub unverified: u64,
}

impl PullHealthVerdictMetrics {
    /// Counts one kebab-case verdict label.
    pub fn record(&mut self, verdict: &str) {
        match verdict {
            "healthy" => self.healthy = self.healthy.saturating_add(1),
            "degraded" => self.degraded = self.degraded.saturating_add(1),
            "degraded-pre-existing" => {
                self.degraded_pre_existing = self.degraded_pre_existing.saturating_add(1)
            }
            "pending-reboot" => self.pending_reboot = self.pending_reboot.saturating_add(1),
            "unverified" => self.unverified = self.unverified.saturating_add(1),
            _ => {}
        }
    }
}

/// Runtime counters updated from daemon events and activities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeMetrics {
    /// Reconciliation cycles started.
    #[serde(default)]
    pub cycles_started: u64,
    /// Reconciliation cycles finished (successfully or not).
    #[serde(default)]
    pub cycles_finished: u64,
    /// Reconciliation cycles that finished with an error or failed host.
    #[serde(default)]
    pub cycles_failed: u64,
    /// Hosts deployed by reconciliation cycles.
    #[serde(default)]
    pub hosts_deployed: u64,
    /// Hosts rolled back during reconciliation cycles.
    #[serde(default)]
    pub hosts_rolled_back: u64,
    /// Hosts that failed during reconciliation cycles.
    #[serde(default)]
    pub hosts_failed: u64,
    /// Hosts that were unreachable during reconciliation cycles.
    #[serde(default)]
    pub hosts_unreachable: u64,
    /// Integration runs finished.
    #[serde(default)]
    pub integration_runs: u64,
    /// Integration runs that failed.
    #[serde(default)]
    pub integration_failures: u64,
    /// Gate checks completed.
    #[serde(default)]
    pub gate_checks: u64,
    /// Gate checks that failed.
    #[serde(default)]
    pub gate_failures: u64,
    /// Events emitted by this daemon instance.
    #[serde(default)]
    pub events_emitted: u64,
    /// Duration of the last completed reconciliation cycle, when measured.
    #[serde(default)]
    pub last_cycle_duration_ms: Option<u64>,
    /// Pull permits sent by this daemon's GitOps worker.
    #[serde(default)]
    pub permits_sent: u64,
    /// Pull permits accepted by this daemon as a target.
    #[serde(default)]
    pub permits_accepted: u64,
    /// Pull permits rejected by this daemon as a target.
    #[serde(default)]
    pub permits_rejected: u64,
    /// Pull permits executed successfully by this daemon as a target.
    #[serde(default)]
    pub permits_executed: u64,
    /// Pull permits that failed execution on this daemon as a target.
    #[serde(default)]
    pub permits_failed: u64,
    /// Customer release authorizations accepted (ADR-091).
    #[serde(default)]
    pub release_authorizations_accepted: u64,
    /// Customer release authorizations rejected (ADR-091).
    #[serde(default)]
    pub release_authorizations_rejected: u64,
    /// Highest customer release accepted on this target (0 when none).
    #[serde(default)]
    pub release_authorization_highest_release: u64,
    /// Device-local rollback outcomes by label (ADR-098).
    #[serde(default)]
    pub pull_local_rollbacks: PullLocalRollbackMetrics,
    /// Post-activation health verdicts by label (ADR-098).
    #[serde(default)]
    pub pull_health_verdicts: PullHealthVerdictMetrics,
    /// Boot assessment fallbacks to an older generation (ADR-099).
    #[serde(default)]
    pub boot_fallbacks: u64,
    /// Interrupted rollouts resumed from persisted state.
    #[serde(default)]
    pub rollout_resumes: u64,
    /// Interrupted rollouts reset/aborted because state or plan changed.
    #[serde(default)]
    pub rollout_resets: u64,
    /// Distributed build campaigns planned.
    #[serde(default)]
    pub build_campaigns_planned: u64,
    /// Distributed build campaigns started/running.
    #[serde(default)]
    pub build_campaigns_started: u64,
    /// Distributed build campaigns resumed.
    #[serde(default)]
    pub build_campaigns_resumed: u64,
    /// Distributed build campaigns completed.
    #[serde(default)]
    pub build_campaigns_completed: u64,
    /// Distributed build campaigns failed.
    #[serde(default)]
    pub build_campaigns_failed: u64,
    /// Distributed build campaigns cancelled.
    #[serde(default)]
    pub build_campaigns_cancelled: u64,
    /// Build leases issued.
    #[serde(default)]
    pub build_leases_issued: u64,
    /// Build leases accepted by builders.
    #[serde(default)]
    pub build_leases_accepted: u64,
    /// Build leases rejected by builders/coordinators.
    #[serde(default)]
    pub build_leases_rejected: u64,
    /// Build leases expired.
    #[serde(default)]
    pub build_leases_expired: u64,
    /// Build leases cancelled.
    #[serde(default)]
    pub build_leases_cancelled: u64,
    /// Build steps completed.
    #[serde(default)]
    pub build_steps_completed: u64,
    /// Build steps failed.
    #[serde(default)]
    pub build_steps_failed: u64,
    /// Build steps served from verified cache/presence.
    #[serde(default)]
    pub build_steps_cached: u64,
    /// Build step results verified.
    #[serde(default)]
    pub build_steps_verified: u64,
    /// Build step retries scheduled.
    #[serde(default)]
    pub build_retries: u64,
    /// Build fallbacks to single-builder closure path.
    #[serde(default)]
    pub build_fallbacks: u64,
    /// Build verification failures.
    #[serde(default)]
    pub build_verification_failures: u64,
    /// Bytes transferred into build steps.
    #[serde(default)]
    pub build_bytes_in: u64,
    /// Bytes transferred out of build steps.
    #[serde(default)]
    pub build_bytes_out: u64,
    /// Active build leases gauge.
    #[serde(default)]
    pub build_active_leases: u64,
    /// Active build steps gauge.
    #[serde(default)]
    pub build_active_steps: u64,
    /// Build queue depth gauge.
    #[serde(default)]
    pub build_queue_depth: u64,
    /// Active builder slots gauge.
    #[serde(default)]
    pub build_active_slots: u64,
    /// Configured builder slots gauge.
    #[serde(default)]
    pub build_total_slots: u64,
    /// Core store-path distribution counters and gauges.
    #[serde(default)]
    pub store_distribution: StoreDistributionMetrics,
    /// Coordinator enrollment request-path counters.
    #[serde(default)]
    pub enrollment: EnrollmentRuntimeMetrics,
    /// Daemon uptime in seconds, computed when the snapshot is read.
    #[serde(default)]
    pub uptime_secs: u64,
}

/// Which optional workers are configured on this runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeWorkersSnapshot {
    /// Whether the GitOps reconciliation worker is enabled.
    #[serde(default)]
    pub gitops: bool,
    /// Whether the integration reconciliation loop is enabled.
    #[serde(default)]
    pub integrations: bool,
    /// Whether the pull permit executor is enabled.
    #[serde(default)]
    pub pull: bool,
    /// Whether the distributed build worker/coordinator is enabled.
    #[serde(default)]
    pub build: bool,
}

/// Builder worker status in the daemon snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BuildWorkerStatus {
    /// Configured global slots.
    #[serde(default)]
    pub slots: u32,
    /// Currently reserved/active slots.
    #[serde(default)]
    pub active_slots: u32,
    /// Active builder leases.
    #[serde(default)]
    pub active_leases: u32,
    /// Unacknowledged retained results awaiting resend.
    #[serde(default)]
    pub unacked_results: u32,
}

/// Distributed build runtime status in the daemon snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BuildRuntimeSnapshot {
    /// Builder worker view, when this node is a builder.
    #[serde(default)]
    pub worker: Option<BuildWorkerStatus>,
    /// Active campaign documents.
    #[serde(default)]
    pub active_campaigns: u32,
    /// Active leases across campaigns/builders.
    #[serde(default)]
    pub active_leases: u64,
    /// Active steps across campaigns.
    #[serde(default)]
    pub active_steps: u64,
    /// Queue depth (pending/ready/retrying steps).
    #[serde(default)]
    pub queue_depth: u64,
    /// Active builder slots.
    #[serde(default)]
    pub active_slots: u64,
    /// Configured builder slots.
    #[serde(default)]
    pub total_slots: u64,
    /// Latest distributed build campaign identifier, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_id: Option<String>,
    /// Latest distributed build plan hash, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_hash: Option<String>,
    /// Latest distributed build graph digest, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_digest: Option<String>,
    /// Latest distributed build verification policy, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    /// Latest distributed build campaign phase, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_phase: Option<String>,
}

/// Summary of the latest GitOps rollout cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RolloutSummary {
    /// Revision of the latest cycle.
    pub revision: String,
    /// Deterministic plan hash of the latest cycle, when computed.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Whether every selected host applied.
    pub applied: bool,
    /// Whether every selected host was verified healthy.
    #[serde(default)]
    pub verified: bool,
    /// Total selected hosts.
    pub hosts_total: u32,
    /// Hosts deployed by the latest cycle.
    pub hosts_deployed: u32,
    /// Hosts that failed in the latest cycle.
    pub hosts_failed: u32,
    /// Persisted rollout phase, when rollout state exists.
    #[serde(default)]
    pub phase: Option<String>,
    /// Persisted rollout wave index, when rollout state exists.
    #[serde(default)]
    pub wave_index: Option<usize>,
    /// Persisted rollout authority epoch, when rollout state exists.
    #[serde(default)]
    pub authority_epoch: Option<u64>,
    /// Pending pull permits recorded in rollout state.
    #[serde(default)]
    pub pending_permits: u32,
    /// When the latest cycle finished.
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
    /// Rollout-coupled integration nodes from persisted rollout state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integrations: Vec<crate::rollout::GitOpsIntegrationRollout>,
}

/// Snapshot of the target-side pull permit executor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullWorkerSnapshot {
    /// Status view of the private permit queue and last result.
    #[serde(default)]
    pub status: crate::permit::PullPermitStatus,
    /// Number of permits processed since process start.
    #[serde(default)]
    pub processed_this_run: u64,
}

/// Complete runtime snapshot served by `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeSnapshot {
    /// Snapshot schema version.
    pub schema_version: u32,
    /// Daemon instance id (UUID v4).
    pub instance_id: String,
    /// Daemon process id.
    pub pid: u32,
    /// nod version.
    pub version: String,
    /// When the daemon started.
    pub started_at: Timestamp,
    /// Lifecycle phase.
    pub lifecycle: Lifecycle,
    /// Whether sweeps and integration runs are paused.
    pub paused: bool,
    /// Current activity.
    pub activity: Activity,
    /// Schedule deadlines and cadence (absent on runtime-only nodes).
    #[serde(default)]
    pub schedule: Option<ScheduleSnapshot>,
    /// Declared integrations.
    #[serde(default)]
    pub integrations: Vec<IntegrationRuntimeSnapshot>,
    /// Last completed cycle.
    #[serde(default)]
    pub last_cycle: Option<CycleSnapshot>,
    /// Pending trigger kind, when a trigger is queued.
    #[serde(default)]
    pub pending_trigger: Option<TriggerKind>,
    /// Last gate observation.
    #[serde(default)]
    pub last_gate: Option<GateSnapshot>,
    /// Runtime counters updated from events and activities.
    #[serde(default)]
    pub metrics: RuntimeMetrics,
    /// Scope the GitOps worker owns (absent on runtime-only nodes).
    #[serde(default)]
    pub scope: Option<ScopeSummary>,
    /// Repository identity (`remote/branch`), when a GitOps worker is enabled.
    #[serde(default)]
    pub repo: Option<String>,
    /// Branch being reconciled, when a GitOps worker is enabled.
    #[serde(default)]
    pub branch: Option<String>,
    /// Flake root path, when configured.
    #[serde(default)]
    pub flake_path: Option<String>,
    /// State directory path.
    pub state_dir: String,
    /// Which optional workers are configured.
    #[serde(default)]
    pub workers: RuntimeWorkersSnapshot,
    /// Summary of the latest rollout cycle, when one ran.
    #[serde(default)]
    pub rollout: Option<RolloutSummary>,
    /// Target-side pull executor status, when configured.
    #[serde(default)]
    pub pull: Option<PullWorkerSnapshot>,
    /// Distributed build worker/coordinator status, when configured.
    #[serde(default)]
    pub build: Option<BuildRuntimeSnapshot>,
    /// Secret-free node descriptor with effective capabilities.
    #[serde(default)]
    pub node_descriptor: NodeDescriptor,
}

/// Domain-shaped error carried inside per-host daemon status results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonErrorBody {
    /// Error kind label.
    pub kind: String,
    /// Stable error code.
    pub code: String,
    /// Human-readable message.
    pub message: String,
    /// Whether retrying may succeed.
    pub retryable: bool,
    /// Optional remediation hint.
    #[serde(default)]
    pub hint: Option<String>,
    /// Optional structured details.
    #[serde(default)]
    pub details: Option<serde_json::Value>,
}

/// One endpoint's daemon status result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStatusResult {
    /// Snapshot on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<RuntimeSnapshot>,
    /// Error on failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<DaemonErrorBody>,
}

impl DaemonStatusResult {
    /// Builds a successful result.
    pub fn ok(snapshot: RuntimeSnapshot) -> Self {
        Self {
            snapshot: Some(snapshot),
            error: None,
        }
    }

    /// Builds a failed result.
    pub fn err(error: DaemonErrorBody) -> Self {
        Self {
            snapshot: None,
            error: Some(error),
        }
    }

    /// Whether the endpoint answered with a snapshot.
    pub fn is_ok(&self) -> bool {
        self.snapshot.is_some()
    }
}

/// One queried daemon endpoint in `daemon_fleet_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonEndpointStatus {
    /// Host name (or `local`).
    pub host: String,
    /// Socket path queried.
    pub socket: String,
    /// Per-endpoint result.
    pub result: DaemonStatusResult,
}

/// Why a follow subscription closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowCloseReason {
    /// The subscriber fell behind the broadcast buffer.
    Lagged,
    /// The daemon shut down.
    Shutdown,
}

/// One item delivered to a follow subscriber.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum FollowItem {
    /// A sequenced event record.
    Event(EventRecord),
    /// The subscription ended and will deliver no more items.
    Closed(FollowCloseReason),
}

/// A live event subscription returned by the runtime or a control client.
pub struct EventSubscription {
    /// Stable subscription identifier for transport notifications.
    pub subscription_id: String,
    /// Receiver of replay records followed by live records, ending in one
    /// [`FollowItem::Closed`] item when the subscription ends.
    pub receiver: mpsc::Receiver<FollowItem>,
}

impl EventSubscription {
    /// Receives the next item, or `None` if the subscription task ended.
    pub async fn recv(&mut self) -> Option<FollowItem> {
        self.receiver.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    #[test]
    fn activity_serializes_with_a_kind_tag() {
        let idle = serde_json::to_value(Activity::Idle).unwrap();
        assert_eq!(idle, serde_json::json!({ "kind": "idle" }));

        let gate = serde_json::to_value(Activity::Gate {
            started_at: from_unix_secs(10),
        })
        .unwrap();
        assert_eq!(gate["kind"], "gate");
        assert!(gate["started_at"].as_str().unwrap().contains('T'));
    }

    #[test]
    fn integration_run_outcome_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&IntegrationRunOutcome::Deferred).unwrap(),
            "\"deferred\""
        );
        assert_eq!(
            serde_json::to_string(&TriggerOutcome::Queued).unwrap(),
            "\"queued\""
        );
    }

    #[test]
    fn daemon_target_defaults_to_local_socket() {
        let target = DaemonTarget::default();
        assert!(target.is_local());
        assert_eq!(target.socket_path(), DEFAULT_DAEMON_SOCKET);
    }

    #[test]
    fn runtime_metrics_default_when_absent_from_snapshot_json() {
        let snapshot: RuntimeSnapshot = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "instance_id": "i",
            "pid": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "started_at": "2023-11-14T22:13:20Z",
            "lifecycle": "running",
            "paused": false,
            "activity": { "kind": "idle" },
            "schedule": {
                "next_sweep_at": null,
                "next_gate_at": null,
                "interval_secs": 60,
                "gate_interval_secs": 0,
                "backoff_until": null,
                "backoff_rev": null
            },
            "scope": { "targets": [], "all": false, "tag": null, "role": null },
            "repo": "origin/main",
            "branch": "main",
            "flake_path": "/flake",
            "state_dir": "/var/lib/nod"
        }))
        .unwrap();
        assert_eq!(snapshot.metrics, RuntimeMetrics::default());
    }
}
