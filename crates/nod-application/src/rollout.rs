//! Application rollout recorder and pure helpers shared by GitOps sync and
//! fleet deployment paths.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use nod_domain::closure::{ArtifactTransfer, ClosureProvenance, RealizedClosure};
use nod_domain::errors::NodError;
use nod_domain::health::HealthVerdict;
use nod_domain::node_config::GitOpsPullAction;
use nod_domain::permit::PullArtifactSource;
use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
use nod_domain::rollout::{
    GitOpsBuildProvenance, GitOpsBuildResult, GitOpsBuildResultState, GitOpsHostRolloutState,
    GitOpsPendingPermit, GitOpsRolloutPhase, GitOpsRolloutState,
};
use nod_domain::time::{now, Timestamp};

/// Polling policy for a coordinator awaiting target permit execution.
#[derive(Debug, Clone, Copy)]
pub struct PullPollPolicy {
    /// Maximum time to wait for closure+health after permit acceptance.
    pub timeout: Duration,
    /// Delay between status/health polls.
    pub interval: Duration,
}

impl Default for PullPollPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
            interval: Duration::from_millis(500),
        }
    }
}

/// Inputs for drafting one signed pull permit.
#[derive(Debug, Clone)]
pub struct PullPermitDraft {
    /// Deterministic plan hash.
    pub plan_hash: String,
    /// Git revision.
    pub revision: String,
    /// Target action.
    pub action: GitOpsPullAction,
    /// Expected closure store path (empty for rollback).
    pub expected_closure: String,
    /// Ordered artifact sources.
    pub artifact_sources: Vec<PullArtifactSource>,
    /// Rollout authority epoch.
    pub authority_epoch: u64,
    /// Monotonic per-target sequence.
    pub sequence: u64,
}

/// Coordinator-side permit execution context for one rollout.
#[derive(Clone)]
pub struct RolloutPermitContext {
    /// Deterministic plan hash.
    pub plan_hash: String,
    /// Git revision being rolled out.
    pub revision: String,
    /// Authority epoch bound to the rollout.
    pub authority_epoch: u64,
    /// Mutable persisted rollout recorder.
    pub recorder: Arc<RolloutRecorder>,
}

/// Synchronized rollout state with optional atomic persistence.
pub struct RolloutRecorder {
    store: Option<Arc<dyn GitOpsRolloutStatePort>>,
    state: Mutex<GitOpsRolloutState>,
}

impl RolloutRecorder {
    /// Builds a recorder over initial state and an optional persistence port.
    pub fn new(
        state: GitOpsRolloutState,
        store: Option<Arc<dyn GitOpsRolloutStatePort>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            state: Mutex::new(state),
        })
    }

    /// Current state snapshot.
    pub async fn snapshot(&self) -> GitOpsRolloutState {
        self.state.lock().await.clone()
    }

    /// Whether a persistence port is bound.
    pub fn has_store(&self) -> bool {
        self.store.is_some()
    }

    /// Applies `update` and atomically persists when a store is bound.
    pub async fn update<F>(&self, update: F) -> Result<(), NodError>
    where
        F: FnOnce(&mut GitOpsRolloutState) + Send,
    {
        let mut state = self.state.lock().await;
        update(&mut state);
        state.normalize();
        if let Some(store) = &self.store {
            store.save(&state).await?;
        }
        Ok(())
    }

    /// Persists the current state.
    pub async fn save(&self) -> Result<(), NodError> {
        let state = self.state.lock().await;
        if let Some(store) = &self.store {
            store.save(&state).await?;
        }
        Ok(())
    }

    /// Records a build result and persists it.
    pub async fn record_build_result(&self, result: GitOpsBuildResult) -> Result<(), NodError> {
        self.update(|state| state.set_build_result(result, now()))
            .await
    }

    /// Reads a persisted build result for `host`.
    pub async fn build_result(&self, host: &str) -> Option<GitOpsBuildResult> {
        self.state.lock().await.build_results.get(host).cloned()
    }

    /// Persists a pending permit and advances the host's last sequence.
    pub async fn record_pending_permit(
        &self,
        pending: GitOpsPendingPermit,
    ) -> Result<(), NodError> {
        self.update(|state| {
            let _ = state.set_pending_permit(pending, now());
        })
        .await
    }

    /// Clears a pending permit.
    pub async fn clear_pending_permit(&self, host: &str) -> Result<(), NodError> {
        self.update(|state| state.clear_pending_permit(host, now()))
            .await
    }

    /// Reads the persisted pending permit for `host`, if any.
    pub async fn pending_permit(&self, host: &str) -> Option<GitOpsPendingPermit> {
        self.state.lock().await.pending_permits.get(host).cloned()
    }

    /// Reserves the next monotonic permit sequence for `host`.
    pub async fn next_permit_sequence(&self, host: &str) -> Result<u64, NodError> {
        let mut state = self.state.lock().await;
        let pending_sequence = state
            .pending_permits
            .get(host)
            .map(|pending| pending.permit.sequence)
            .unwrap_or(0);
        let entry = state
            .hosts
            .entry(host.to_string())
            .or_insert_with(|| nod_domain::rollout::GitOpsHostRollout::pending(host));
        let sequence = entry
            .last_permit_sequence
            .max(pending_sequence)
            .saturating_add(1);
        entry.last_permit_sequence = sequence;
        state.updated_at = now();
        if let Some(store) = &self.store {
            store.save(&state).await?;
        }
        Ok(sequence)
    }

    /// Records per-host state and closures.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_host_state(
        &self,
        host: &str,
        host_state: GitOpsHostRolloutState,
        current_closure: Option<String>,
        target_closure: Option<String>,
        detail: Option<String>,
        health: Option<HealthVerdict>,
    ) -> Result<(), NodError> {
        self.update(|state| {
            state.set_host_state(
                host,
                host_state,
                current_closure,
                target_closure,
                detail,
                health,
                now(),
            )
        })
        .await
    }

    /// Sets the persisted rollout phase.
    pub async fn set_phase(&self, phase: GitOpsRolloutPhase) -> Result<(), NodError> {
        self.update(|state| state.set_phase(phase, now())).await
    }

    /// Sets the current wave index.
    pub async fn set_wave_index(&self, wave_index: usize) -> Result<(), NodError> {
        self.update(|state| {
            state.wave_index = wave_index;
            state.updated_at = now();
        })
        .await
    }

    /// Marks the rollout completed.
    pub async fn mark_completed(&self) -> Result<(), NodError> {
        self.update(|state| state.mark_completed(now())).await
    }

    /// Marks the rollout failed with a detail.
    pub async fn mark_failed(&self, detail: impl Into<String>) -> Result<(), NodError> {
        let detail = detail.into();
        self.update(|state| state.mark_failed(detail, now())).await
    }
}

/// Converts a persisted build result into a realized closure for resume.
pub fn realized_closure_from_build(result: &GitOpsBuildResult) -> Option<RealizedClosure> {
    if result.state != GitOpsBuildResultState::Succeeded {
        return None;
    }
    let path = result.closure_path.clone()?;
    let provenance = result.provenance.as_ref().map(provenance_from_build);
    Some(RealizedClosure {
        target: result.target.clone(),
        path: path.into(),
        provenance,
    })
}

/// Converts persisted provenance into closure provenance.
pub fn provenance_from_build(provenance: &GitOpsBuildProvenance) -> ClosureProvenance {
    let artifact = provenance
        .manifest_hash
        .as_ref()
        .map(|manifest_hash| ArtifactTransfer {
            manifest_hash: manifest_hash.clone(),
            source_ticket: provenance.source_ticket.clone(),
            serving_node_id: provenance
                .serving_node_id
                .clone()
                .or_else(|| provenance.builder_node_id.clone()),
            artifact_id: None,
        });
    ClosureProvenance {
        builder: provenance.builder.clone(),
        builder_node_id: provenance.builder_node_id.clone(),
        artifact,
    }
}

/// Converts closure provenance into persisted provenance.
pub fn provenance_to_build(provenance: &ClosureProvenance) -> GitOpsBuildProvenance {
    GitOpsBuildProvenance {
        builder: provenance.builder.clone(),
        builder_node_id: provenance.builder_node_id.clone(),
        manifest_hash: provenance
            .artifact
            .as_ref()
            .map(|artifact| artifact.manifest_hash.clone()),
        source_ticket: provenance
            .artifact
            .as_ref()
            .and_then(|artifact| artifact.source_ticket.clone()),
        serving_node_id: provenance
            .artifact
            .as_ref()
            .and_then(|artifact| artifact.serving_node_id.clone()),
    }
}

/// Builds a pending permit record.
pub fn pending_permit_record(
    host: &str,
    permit: nod_domain::permit::GitOpsPermit,
) -> GitOpsPendingPermit {
    GitOpsPendingPermit {
        host: host.to_string(),
        permit,
        ack: None,
    }
}

/// Formats a timestamp as a rollout lifecycle timestamp (identity helper).
pub fn rollout_now() -> Timestamp {
    now()
}
