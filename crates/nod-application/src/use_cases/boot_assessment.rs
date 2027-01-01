//! Boot assessment reconciliation, status and layout pre-check (ADR-099).
//!
//! On daemon start the reconciler classifies the boot state under the
//! deployment lock. A `Fallback` (the profile generation exhausted its boot
//! tries and systemd-boot booted an older generation) quarantines the failed
//! closure in the existing local rollback state, records a `boot_fallback`
//! outcome in the new private boot assessment file, emits the event, audit
//! entry and metric source, and activates the booted closure with
//! `exec.activate action=boot` so the profile moves back to the last working
//! generation.

use std::sync::Arc;

use serde_json::json;

use crate::context::AppContext;
use nod_domain::artifact::ArtifactHash;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::boot_assessment::{
    boot_assessment_status as build_status, boot_change_pending, classify_boot_snapshot,
    AwaitingReboot, BootAssessmentClassification, BootAssessmentOutcome, BootAssessmentOutcomeKind,
    BootAssessmentState, BootAssessmentStatus, BOOT_FALLBACK_REASON,
};
use nod_domain::capability::{builtin, NodeCapabilityId};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::health::HealthVerdict;
use nod_domain::host::HostEntity;
use nod_domain::local_rollback::{
    LocalRollbackInFlight, LocalRollbackOutcome, LocalRollbackStage, LocalRollbackStatus,
    REASON_ROLLBACK_UNHEALTHY,
};
use nod_domain::node_config::GitOpsPullAction;
use nod_domain::ports::capability_executor::{CapabilityExecutorPort, CapabilityRequest};
use nod_domain::time::now;
use nod_domain::trust::Principal;

/// Result of one startup boot assessment reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootAssessmentReconcileResult {
    /// Classification observed before reconciliation.
    pub classification: BootAssessmentClassification,
    /// Whether the current profile changes kernel, initrd or parameters.
    pub boot_change_pending: bool,
    /// Whether a `boot_fallback` outcome was recorded.
    pub recorded_fallback: bool,
    /// Booted closure activated to move the profile back, when a fallback
    /// was acted on.
    pub activated_closure: Option<String>,
}

/// Reads the additive `boot_assessment` status view for pull status.
pub async fn current_boot_assessment_status(
    ctx: &AppContext,
) -> Result<BootAssessmentStatus, NodError> {
    let state = match ctx.boot_assessment_state() {
        Some(store) => store.load().await?.unwrap_or_default(),
        None => BootAssessmentState::default(),
    };
    let snapshot = match ctx.boot_loader() {
        Some(loader) => loader.snapshot().await.ok(),
        None => None,
    };
    Ok(build_status(snapshot.as_ref(), &state))
}

/// Refuses a target closure whose `/etc/nod/device-layout.json` changes the
/// disk layout (labels or layout version) relative to the mounted filesystems.
pub async fn check_layout_compatibility(
    ctx: &AppContext,
    target_closure: &str,
) -> Result<(), NodError> {
    let Some(loader) = ctx.boot_loader() else {
        return Ok(());
    };
    let Some(layout) = loader.device_layout(target_closure).await? else {
        return Ok(());
    };
    let mounted = loader.mounted_layout().await?;
    layout.check_compatible(&mounted)
}

/// Reconciles boot assessment on daemon start when the closure contract is
/// enabled. Returns `None` when no boot loader port or contract is present or
/// the contract is disabled.
pub async fn reconcile_boot_assessment(
    ctx: &AppContext,
    executor: &Arc<dyn CapabilityExecutorPort>,
) -> Result<Option<BootAssessmentReconcileResult>, NodError> {
    let Some(loader) = ctx.boot_loader() else {
        return Ok(None);
    };
    let Some(contract) = loader.contract(None).await? else {
        return Ok(None);
    };
    if !contract.enabled {
        return Ok(None);
    }

    // Hold the deployment lock while classifying and recording state so a
    // concurrent activation cannot interleave with the fallback decision.
    let deployment_lock = loader.lock_deployment().await?;
    let state_port = ctx
        .boot_assessment_state()
        .ok_or_else(|| NodError::missing_binding("BootAssessmentStatePort"))?;
    let mut state = state_port.load().await?.unwrap_or_default();
    let snapshot = loader.snapshot().await?;
    let classification = classify_boot_snapshot(&snapshot);
    let change_pending = boot_change_pending(&snapshot);

    if let BootAssessmentClassification::Fallback { target, booted } = &classification {
        let target = target.clone();
        let booted = booted.clone();
        let rollback_port = ctx
            .local_rollback_state()
            .ok_or_else(|| NodError::missing_binding("LocalRollbackStatePort"))?;
        let mut rollback = rollback_port.load().await?.unwrap_or_default();
        rollback.quarantine_closure(&target);
        rollback_port.save(&rollback).await?;

        let outcome = BootAssessmentOutcome {
            outcome: BootAssessmentOutcomeKind::BootFallback,
            target_closure: Some(target.clone()),
            booted_closure: Some(booted.clone()),
            reason_code: Some(BOOT_FALLBACK_REASON.to_string()),
            detail: None,
            at: now(),
        };
        let already_recorded = state.last_outcome().is_some_and(|last| {
            last.outcome == outcome.outcome
                && last.target_closure == outcome.target_closure
                && last.booted_closure == outcome.booted_closure
        });
        if !already_recorded {
            state.push_outcome(outcome);
        }
        if state
            .awaiting_reboot
            .as_ref()
            .is_some_and(|awaiting| awaiting.target_closure == target)
        {
            state.awaiting_reboot = None;
        }
        state_port.save(&state).await?;

        if !already_recorded {
            if let Some(sink) = ctx.event_sink() {
                sink.emit(Event::BootFallback {
                    target: target.clone(),
                    booted: booted.clone(),
                    reason_code: Some(BOOT_FALLBACK_REASON.to_string()),
                });
            }
            if let Ok(store) = ctx.audit_store() {
                let host = ctx.system().hostname();
                let host = if host.is_empty() {
                    "local".to_string()
                } else {
                    host
                };
                let entry = AuditEntry::new(host, AuditOperation::rollback(), "rolled_back")
                    .with_capability("boot.assessment")
                    .with_detail(format!(
                        "boot assessment fallback reason={BOOT_FALLBACK_REASON} target={target} booted={booted}"
                    ));
                if let Err(error) = store.record(entry).await {
                    tracing::warn!(%error, "failed to record boot fallback audit entry");
                }
            }
        }

        // Activation takes the deployment lock itself; release ours first.
        drop(deployment_lock);
        activate_booted_closure(ctx, executor, &target, &booted).await?;
        return Ok(Some(BootAssessmentReconcileResult {
            classification,
            boot_change_pending: change_pending,
            recorded_fallback: !already_recorded,
            activated_closure: Some(booted),
        }));
    }

    let mut activated_closure = None;
    if let Some(awaiting) = state.awaiting_reboot.clone() {
        let booted_target = matches!(
            classification,
            BootAssessmentClassification::Consistent | BootAssessmentClassification::PendingBless
        ) && snapshot.booted_closure.as_deref()
            == Some(awaiting.target_closure.as_str());
        if booted_target {
            state.push_outcome(BootAssessmentOutcome {
                outcome: BootAssessmentOutcomeKind::BootVerified,
                target_closure: Some(awaiting.target_closure.clone()),
                booted_closure: snapshot.booted_closure.clone(),
                reason_code: None,
                detail: None,
                at: now(),
            });
            state.awaiting_reboot = None;
            state_port.save(&state).await?;
            drop(deployment_lock);
            let hostname = ctx.system().hostname();
            let host = if hostname.is_empty() {
                "localhost".to_string()
            } else {
                hostname
            };
            match observe_health_via_executor(ctx, executor, &host).await {
                Ok(verdict) if verdict.is_failure() => {
                    if rollback_after_boot_health_failure(ctx, executor, &awaiting, &host, &verdict)
                        .await?
                    {
                        activated_closure = awaiting.previous_closure.clone();
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "boot assessment health observation after reboot failed");
                }
            }
            return Ok(Some(BootAssessmentReconcileResult {
                classification,
                boot_change_pending: change_pending,
                recorded_fallback: false,
                activated_closure,
            }));
        }
    }
    drop(deployment_lock);
    Ok(Some(BootAssessmentReconcileResult {
        classification,
        boot_change_pending: change_pending,
        recorded_fallback: false,
        activated_closure: None,
    }))
}

/// Records `awaiting_reboot` and reboots through the deployer reboot port when
/// the target closure's boot assessment contract opts in
/// (`rebootAfterBootChange`) and the newly active profile changes kernel,
/// initrd or kernel parameters relative to the booted system.
pub async fn record_awaiting_reboot_and_reboot(
    ctx: &AppContext,
    permit_id: Option<&str>,
    target_closure: &str,
    previous_closure: Option<&str>,
) -> Result<bool, NodError> {
    let Some(loader) = ctx.boot_loader() else {
        return Ok(false);
    };
    let Some(contract) = loader.contract(Some(target_closure)).await? else {
        return Ok(false);
    };
    if !contract.enabled || !contract.reboot_after_boot_change {
        return Ok(false);
    }
    let snapshot = loader.snapshot().await?;
    if !boot_change_pending(&snapshot) {
        return Ok(false);
    }
    let state_port = ctx
        .boot_assessment_state()
        .ok_or_else(|| NodError::missing_binding("BootAssessmentStatePort"))?;
    let mut state = state_port.load().await?.unwrap_or_default();
    state.awaiting_reboot = Some(AwaitingReboot {
        permit_id: permit_id.map(str::to_string),
        target_closure: target_closure.to_string(),
        previous_closure: previous_closure.map(str::to_string),
        requested_at: now(),
    });
    state_port.save(&state).await?;

    let hostname = ctx.system().hostname();
    let host_name = if hostname.is_empty() {
        "localhost".to_string()
    } else {
        hostname
    };
    let host = HostEntity::new(host_name, "local", true);
    ctx.local_deployer().reboot(&host).await?;
    Ok(true)
}

async fn observe_health_via_executor(
    ctx: &AppContext,
    executor: &Arc<dyn CapabilityExecutorPort>,
    host: &str,
) -> Result<HealthVerdict, NodError> {
    let actor = ctx.actor().unwrap_or_default();
    let request = CapabilityRequest::new(
        NodeCapabilityId::parse(builtin::EXEC_HEALTH)
            .map_err(|error| NodError::config(error.to_string()))?,
        host.to_string(),
        json!({ "host": host }),
    )
    .with_actor_chain(vec![Principal::from_actor(&actor)]);
    let result = executor.execute_capability(request, None).await?;
    let health = result.result.get("health").cloned().ok_or_else(|| {
        NodError::capability(
            "capability.precondition",
            "exec.health returned no health verdict",
        )
    })?;
    serde_json::from_value(health).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("exec.health returned an invalid verdict: {error}"),
        )
    })
}

async fn rollback_after_boot_health_failure(
    ctx: &AppContext,
    executor: &Arc<dyn CapabilityExecutorPort>,
    awaiting: &AwaitingReboot,
    host: &str,
    verdict: &HealthVerdict,
) -> Result<bool, NodError> {
    let Some(previous) = awaiting.previous_closure.as_deref() else {
        return Ok(false);
    };
    let rollback_port = ctx
        .local_rollback_state()
        .ok_or_else(|| NodError::missing_binding("LocalRollbackStatePort"))?;
    let permit_id = awaiting
        .permit_id
        .clone()
        .unwrap_or_else(|| "boot-assessment".to_string());
    let mut rollback = rollback_port.load().await?.unwrap_or_default();
    rollback.quarantine_closure(&awaiting.target_closure);
    rollback.in_flight = Some(LocalRollbackInFlight {
        permit_id: permit_id.clone(),
        target_host: host.to_string(),
        action: GitOpsPullAction::Switch,
        target_closure: awaiting.target_closure.clone(),
        previous_closure: Some(previous.to_string()),
        stage: LocalRollbackStage::RollingBack,
        health: Some(verdict.clone()),
        started_at: now(),
    });
    rollback_port.save(&rollback).await?;

    let actor = ctx.actor().unwrap_or_default();
    let key = format!(
        "boot-assessment:rollback:{}:{}",
        &ArtifactHash::of_bytes(awaiting.target_closure.as_bytes()).to_hex()[..16],
        &ArtifactHash::of_bytes(previous.as_bytes()).to_hex()[..16]
    );
    let mut request = CapabilityRequest::new(
        NodeCapabilityId::parse(builtin::EXEC_ACTIVATE)
            .map_err(|error| NodError::config(error.to_string()))?,
        host.to_string(),
        json!({
            "host": host,
            "closure": previous,
            "action": "switch",
            "verbose": false,
        }),
    )
    .with_idempotency_key(key.clone())
    .with_actor_chain(vec![Principal::from_actor(&actor)]);
    request.operation_id = key;
    let activation = executor.execute_capability(request, None).await;
    let restored = activation
        .as_ref()
        .ok()
        .and_then(|result| result.result.get("health").cloned())
        .and_then(|health| serde_json::from_value::<HealthVerdict>(health).ok());
    let (status, reason_code, detail) = match (&activation, &restored) {
        (Err(error), _) => (
            LocalRollbackStatus::Failed,
            Some("gitops.local_rollback_failed".to_string()),
            Some(error.to_string()),
        ),
        (Ok(_), Some(verdict)) if verdict.is_failure() => (
            LocalRollbackStatus::RollbackUnhealthy,
            Some(REASON_ROLLBACK_UNHEALTHY.to_string()),
            Some(format!("restored closure {previous} is still degraded")),
        ),
        _ => (LocalRollbackStatus::Succeeded, None, None),
    };
    let outcome = LocalRollbackOutcome {
        permit_id: permit_id.clone(),
        status,
        previous_closure: Some(previous.to_string()),
        reason_code: reason_code.clone(),
        detail,
        finished_at: now(),
    };
    rollback.push_outcome(outcome.clone());
    if let Some(entry) = rollback.in_flight.as_mut() {
        entry.stage = LocalRollbackStage::Done;
    }
    rollback_port.save(&rollback).await?;
    if let Some(sink) = ctx.event_sink() {
        sink.emit(Event::PullLocalRollback {
            permit_id: permit_id.clone(),
            target: host.to_string(),
            outcome: status.as_str().to_string(),
            reason_code,
        });
    }
    if let Ok(store) = ctx.audit_store() {
        let entry = AuditEntry::new(host.to_string(), AuditOperation::rollback(), "rolled_back")
            .with_capability("boot.assessment")
            .with_detail(format!(
                "boot assessment reboot health rollback reason=boot_health_failed permit={permit_id} previous={previous}"
            ));
        let _ = store.record(entry).await;
    }
    Ok(true)
}

async fn activate_booted_closure(
    ctx: &AppContext,
    executor: &Arc<dyn CapabilityExecutorPort>,
    target: &str,
    booted: &str,
) -> Result<(), NodError> {
    let hostname = ctx.system().hostname();
    let host = if hostname.is_empty() {
        "localhost".to_string()
    } else {
        hostname
    };
    let key = format!(
        "boot-assessment:fallback:{}:{}",
        &ArtifactHash::of_bytes(target.as_bytes()).to_hex()[..16],
        &ArtifactHash::of_bytes(booted.as_bytes()).to_hex()[..16]
    );
    let actor = ctx.actor().unwrap_or_default();
    let mut request = CapabilityRequest::new(
        NodeCapabilityId::parse(builtin::EXEC_ACTIVATE)
            .map_err(|error| NodError::config(error.to_string()))?,
        host.clone(),
        json!({
            "host": host,
            "closure": booted,
            "action": "boot",
            "verbose": false,
        }),
    )
    .with_idempotency_key(key.clone())
    .with_actor_chain(vec![Principal::from_actor(&actor)]);
    request.operation_id = key;
    executor.execute_capability(request, None).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use nod_domain::boot_assessment::{
        BootAssessmentContract, BootAssessmentOutcomeKind, BootAssessmentState, BootLoaderSnapshot,
        BootSpec, DeviceLayoutContract, LoaderEntry, MountedLayout,
        BOOT_ASSESSMENT_CONTRACT_SCHEMA, BOOT_FALLBACK_REASON, PULL_LAYOUT_INCOMPATIBLE_CODE,
    };
    use nod_domain::capability::NodeDescriptor;
    use nod_domain::closure::{ClosureRequest, DeclaredClosure, RealizedClosure, TargetResult};
    use nod_domain::health::DeploymentReport;
    use nod_domain::host::BuilderHost;
    use nod_domain::host::HostEntity;
    use nod_domain::local_rollback::LocalRollbackState;
    use nod_domain::ports::audit_store::AuditStorePort;
    use nod_domain::ports::boot_assessment::BootAssessmentStatePort;
    use nod_domain::ports::boot_loader::{BootDeploymentLock, BootLoaderPort};
    use nod_domain::ports::capability_executor::CapabilityResult;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::events::EventSink;
    use nod_domain::ports::local_rollback::LocalRollbackStatePort;

    struct NoopEvaluator;

    #[async_trait]
    impl EvaluatorPort for NoopEvaluator {
        async fn discover_hosts(
            &self,
            _: &std::path::Path,
            _: bool,
        ) -> Result<Vec<HostEntity>, NodError> {
            Ok(Vec::new())
        }
        async fn build_toplevel<'a>(
            &self,
            _: &std::path::Path,
            _: &str,
            _: Option<String>,
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<PathBuf, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn resolve_closures(
            &self,
            _: &std::path::Path,
            _: &[ClosureRequest],
            _: bool,
        ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
            Ok(Vec::new())
        }
        async fn realize_closures<'a>(
            &self,
            _: &std::path::Path,
            _: &[ClosureRequest],
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
            Ok(Vec::new())
        }
    }

    struct NoopDeployer;

    #[async_trait]
    impl DeployerPort for NoopDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }
        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(None)
        }
        async fn deploy_and_activate(
            &self,
            _: &HostEntity,
            _: &std::path::Path,
            _: &str,
            _: bool,
        ) -> Result<DeploymentReport, NodError> {
            Ok(DeploymentReport::healthy())
        }
        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }
    }

    struct FakeBootLoader {
        snapshot: BootLoaderSnapshot,
        contract: Option<BootAssessmentContract>,
        layout: Option<DeviceLayoutContract>,
        mounted: MountedLayout,
    }

    struct FakeLock;
    impl BootDeploymentLock for FakeLock {}

    #[async_trait]
    impl BootLoaderPort for FakeBootLoader {
        async fn snapshot(&self) -> Result<BootLoaderSnapshot, NodError> {
            Ok(self.snapshot.clone())
        }
        async fn contract(
            &self,
            _closure: Option<&str>,
        ) -> Result<Option<BootAssessmentContract>, NodError> {
            Ok(self.contract.clone())
        }
        async fn device_layout(
            &self,
            _closure: &str,
        ) -> Result<Option<DeviceLayoutContract>, NodError> {
            Ok(self.layout.clone())
        }
        async fn mounted_layout(&self) -> Result<MountedLayout, NodError> {
            Ok(self.mounted.clone())
        }
        async fn lock_deployment(&self) -> Result<Option<Box<dyn BootDeploymentLock>>, NodError> {
            Ok(Some(Box::new(FakeLock)))
        }
    }

    #[derive(Default)]
    struct MemoryStateStore {
        state: Mutex<Option<BootAssessmentState>>,
    }

    #[async_trait]
    impl BootAssessmentStatePort for MemoryStateStore {
        async fn load(&self) -> Result<Option<BootAssessmentState>, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }
        async fn save(&self, state: &BootAssessmentState) -> Result<(), NodError> {
            state.validate()?;
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct MemoryRollbackStore {
        state: Mutex<Option<LocalRollbackState>>,
    }

    #[async_trait]
    impl LocalRollbackStatePort for MemoryRollbackStore {
        async fn load(&self) -> Result<Option<LocalRollbackState>, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }
        async fn save(&self, state: &LocalRollbackState) -> Result<(), NodError> {
            state.validate()?;
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingEvents {
        events: Mutex<Vec<Event>>,
    }

    impl EventSink for RecordingEvents {
        fn emit(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[derive(Default)]
    struct RecordingAudit {
        entries: Mutex<Vec<AuditEntry>>,
    }

    #[async_trait]
    impl AuditStorePort for RecordingAudit {
        async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
            self.entries.lock().unwrap().push(entry);
            Ok(())
        }
        async fn entries(
            &self,
            _host: Option<String>,
            _limit: Option<usize>,
        ) -> Result<Vec<AuditEntry>, NodError> {
            Ok(self.entries.lock().unwrap().clone())
        }
    }

    #[derive(Default)]
    struct RecordingExecutor {
        requests: Mutex<Vec<CapabilityRequest>>,
        fail: Mutex<bool>,
        health: Mutex<Option<HealthVerdict>>,
    }

    #[async_trait]
    impl CapabilityExecutorPort for RecordingExecutor {
        async fn execute_capability(
            &self,
            request: CapabilityRequest,
            _progress: Option<nod_domain::ports::capability_executor::CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            let capability = request.capability.as_str().to_string();
            self.requests.lock().unwrap().push(request);
            if *self.fail.lock().unwrap() {
                return Err(NodError::deployment("simulated activation interruption"));
            }
            let result = match capability.as_str() {
                builtin::EXEC_HEALTH => json!({
                    "health": self.health.lock().unwrap().clone().unwrap_or(HealthVerdict::Healthy),
                    "findings": [],
                }),
                builtin::EXEC_ACTIVATE => json!({
                    "health": HealthVerdict::Healthy,
                    "findings": [],
                }),
                _ => json!({}),
            };
            Ok(CapabilityResult {
                result,
                duration_ms: Some(1),
            })
        }
        fn descriptor(&self) -> NodeDescriptor {
            NodeDescriptor::default()
        }
    }

    #[derive(Default)]
    struct RecordingDeployer {
        reboots: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DeployerPort for RecordingDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }
        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(None)
        }
        async fn deploy_and_activate(
            &self,
            _: &HostEntity,
            _: &std::path::Path,
            _: &str,
            _: bool,
        ) -> Result<DeploymentReport, NodError> {
            Ok(DeploymentReport::healthy())
        }
        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }
        async fn reboot(&self, host: &HostEntity) -> Result<(), NodError> {
            self.reboots.lock().unwrap().push(host.name.clone());
            Ok(())
        }
    }

    fn build_context_with_deployer(
        loader: FakeBootLoader,
        state: Arc<MemoryStateStore>,
        rollback: Arc<MemoryRollbackStore>,
        events: Arc<RecordingEvents>,
        audit: Arc<RecordingAudit>,
        deployer: Arc<dyn DeployerPort>,
    ) -> AppContext {
        AppContext::new(Arc::new(NoopEvaluator), deployer.clone(), deployer)
            .with_actor(nod_domain::actor::Actor {
                uid: 0,
                user: "root".into(),
                groups: Vec::new(),
                agent: None,
            })
            .with_boot_loader(Arc::new(loader))
            .with_boot_assessment_state(state)
            .with_local_rollback_state(rollback)
            .with_event_sink(events)
            .with_audit_store(audit)
    }

    fn contract(enabled: bool) -> BootAssessmentContract {
        BootAssessmentContract {
            schema: BOOT_ASSESSMENT_CONTRACT_SCHEMA.into(),
            enabled,
            tries: 2,
            required_units: vec!["nod-daemon.service".into()],
            settle_secs: 30,
            reboot_after_boot_change: false,
        }
    }

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const BOOTED: &str = "/nix/store/aaaaaaaa-system";
    const PROFILE: &str = "/nix/store/bbbbbbbb-system";

    fn fallback_snapshot() -> BootLoaderSnapshot {
        BootLoaderSnapshot {
            booted_closure: Some(BOOTED.into()),
            profile_closure: Some(PROFILE.into()),
            entries: vec![
                LoaderEntry {
                    name: format!("nixos-{HASH_A}.conf"),
                    init: Some(format!("{BOOTED}/init")),
                },
                LoaderEntry {
                    name: format!("nixos-{HASH_B}-2.conf"),
                    init: Some(format!("{PROFILE}/init")),
                },
            ],
            loader_boot_count_path: None,
            booted_bootspec: Some(BootSpec {
                kernel: "/nix/store/k1".into(),
                initrd: "/nix/store/i1".into(),
                kernel_params: vec!["quiet".into()],
            }),
            current_bootspec: Some(BootSpec {
                kernel: "/nix/store/k2".into(),
                initrd: "/nix/store/i1".into(),
                kernel_params: vec!["quiet".into()],
            }),
        }
    }

    fn build_context(
        loader: FakeBootLoader,
        state: Arc<MemoryStateStore>,
        rollback: Arc<MemoryRollbackStore>,
        events: Arc<RecordingEvents>,
        audit: Arc<RecordingAudit>,
    ) -> AppContext {
        AppContext::new(
            Arc::new(NoopEvaluator),
            Arc::new(NoopDeployer),
            Arc::new(NoopDeployer),
        )
        .with_actor(nod_domain::actor::Actor {
            uid: 0,
            user: "root".into(),
            groups: Vec::new(),
            agent: None,
        })
        .with_boot_loader(Arc::new(loader))
        .with_boot_assessment_state(state)
        .with_local_rollback_state(rollback)
        .with_event_sink(events)
        .with_audit_store(audit)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn fallback_quarantines_records_emits_audits_and_activates_booted_closure() {
        runtime().block_on(async {
            let loader = FakeBootLoader {
                snapshot: fallback_snapshot(),
                contract: Some(contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let state = Arc::new(MemoryStateStore::default());
            let rollback = Arc::new(MemoryRollbackStore::default());
            let events = Arc::new(RecordingEvents::default());
            let audit = Arc::new(RecordingAudit::default());
            let executor = Arc::new(RecordingExecutor::default());
            let ctx = build_context(
                loader,
                state.clone(),
                rollback.clone(),
                events.clone(),
                audit.clone(),
            );
            let executor_port: Arc<dyn CapabilityExecutorPort> = executor.clone();
            let result = reconcile_boot_assessment(&ctx, &executor_port)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                result.classification,
                BootAssessmentClassification::Fallback {
                    target: PROFILE.into(),
                    booted: BOOTED.into(),
                }
            );
            assert!(result.recorded_fallback);
            assert!(result.boot_change_pending);
            assert_eq!(result.activated_closure.as_deref(), Some(BOOTED));

            let rollback_state = rollback.load().await.unwrap().unwrap();
            assert!(rollback_state.is_quarantined(PROFILE));
            let saved = state.load().await.unwrap().unwrap();
            assert_eq!(saved.outcomes.len(), 1);
            let outcome = &saved.outcomes[0];
            assert_eq!(outcome.outcome, BootAssessmentOutcomeKind::BootFallback);
            assert_eq!(outcome.target_closure.as_deref(), Some(PROFILE));
            assert_eq!(outcome.booted_closure.as_deref(), Some(BOOTED));
            assert_eq!(outcome.reason_code.as_deref(), Some(BOOT_FALLBACK_REASON));

            let emitted = events.events.lock().unwrap();
            assert!(emitted.iter().any(|event| matches!(
                event,
                Event::BootFallback { target, booted, .. } if target == PROFILE && booted == BOOTED
            )));
            let entries = audit.entries.lock().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].operation, AuditOperation::rollback());
            assert!(entries[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("reason=boot_fallback"));

            let requests = executor.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].capability.as_str(), builtin::EXEC_ACTIVATE);
            assert_eq!(requests[0].arguments["action"], "boot");
            assert_eq!(requests[0].arguments["closure"], BOOTED);
            assert_eq!(requests[0].arguments["host"], "localhost");
        });
    }

    #[test]
    fn reconciler_crash_resume_reuses_state_and_activation_key() {
        runtime().block_on(async {
            let loader = FakeBootLoader {
                snapshot: fallback_snapshot(),
                contract: Some(contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let state = Arc::new(MemoryStateStore::default());
            let rollback = Arc::new(MemoryRollbackStore::default());
            let events = Arc::new(RecordingEvents::default());
            let audit = Arc::new(RecordingAudit::default());
            let executor = Arc::new(RecordingExecutor::default());
            *executor.fail.lock().unwrap() = true;
            let ctx = build_context(
                loader,
                state.clone(),
                rollback.clone(),
                events.clone(),
                audit.clone(),
            );
            let executor_port: Arc<dyn CapabilityExecutorPort> = executor.clone();
            let error = reconcile_boot_assessment(&ctx, &executor_port)
                .await
                .unwrap_err();
            assert!(matches!(error, NodError::Deployment { .. }));
            // State, quarantine, event and audit were recorded before the
            // interrupted activation.
            assert_eq!(state.load().await.unwrap().unwrap().outcomes.len(), 1);
            assert!(rollback
                .load()
                .await
                .unwrap()
                .unwrap()
                .is_quarantined(PROFILE));
            assert_eq!(events.events.lock().unwrap().len(), 1);
            assert_eq!(audit.entries.lock().unwrap().len(), 1);

            *executor.fail.lock().unwrap() = false;
            let result = reconcile_boot_assessment(&ctx, &executor_port)
                .await
                .unwrap()
                .unwrap();
            assert!(!result.recorded_fallback);
            assert_eq!(result.activated_closure.as_deref(), Some(BOOTED));
            let saved = state.load().await.unwrap().unwrap();
            assert_eq!(saved.outcomes.len(), 1);
            assert_eq!(
                rollback.load().await.unwrap().unwrap().quarantine,
                vec![PROFILE.to_string()]
            );
            assert_eq!(events.events.lock().unwrap().len(), 1);
            assert_eq!(audit.entries.lock().unwrap().len(), 1);
            let requests = executor.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].idempotency_key, requests[1].idempotency_key);
            assert_eq!(requests[0].operation_id, requests[1].operation_id);
        });
    }

    #[test]
    fn fallback_activation_key_distinguishes_failed_targets_with_same_booted_closure() {
        runtime().block_on(async {
            let executor = Arc::new(RecordingExecutor::default());
            let executor_port: Arc<dyn CapabilityExecutorPort> = executor.clone();
            let first = FakeBootLoader {
                snapshot: fallback_snapshot(),
                contract: Some(contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let first_ctx = build_context(
                first,
                Arc::new(MemoryStateStore::default()),
                Arc::new(MemoryRollbackStore::default()),
                Arc::new(RecordingEvents::default()),
                Arc::new(RecordingAudit::default()),
            );
            reconcile_boot_assessment(&first_ctx, &executor_port)
                .await
                .unwrap()
                .unwrap();

            let profile_c = "/nix/store/cccccccc-system";
            let mut second_snapshot = fallback_snapshot();
            second_snapshot.profile_closure = Some(profile_c.into());
            second_snapshot.entries[1].name = format!("nixos-{}-2.conf", "c".repeat(64));
            second_snapshot.entries[1].init = Some(format!("{profile_c}/init"));
            let second = FakeBootLoader {
                snapshot: second_snapshot,
                contract: Some(contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let second_ctx = build_context(
                second,
                Arc::new(MemoryStateStore::default()),
                Arc::new(MemoryRollbackStore::default()),
                Arc::new(RecordingEvents::default()),
                Arc::new(RecordingAudit::default()),
            );
            reconcile_boot_assessment(&second_ctx, &executor_port)
                .await
                .unwrap()
                .unwrap();

            let requests = executor.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].arguments["closure"], BOOTED);
            assert_eq!(requests[1].arguments["closure"], BOOTED);
            assert_ne!(requests[0].idempotency_key, requests[1].idempotency_key);
            assert_ne!(requests[0].operation_id, requests[1].operation_id);
        });
    }

    #[test]
    fn disabled_or_missing_contract_is_a_noop_and_consistent_state_does_not_activate() {
        runtime().block_on(async {
            let executor = Arc::new(RecordingExecutor::default());
            let executor_port: Arc<dyn CapabilityExecutorPort> = executor.clone();
            for contract_value in [None, Some(contract(false))] {
                let loader = FakeBootLoader {
                    snapshot: fallback_snapshot(),
                    contract: contract_value,
                    layout: None,
                    mounted: MountedLayout::default(),
                };
                let ctx = build_context(
                    loader,
                    Arc::new(MemoryStateStore::default()),
                    Arc::new(MemoryRollbackStore::default()),
                    Arc::new(RecordingEvents::default()),
                    Arc::new(RecordingAudit::default()),
                );
                assert!(reconcile_boot_assessment(&ctx, &executor_port)
                    .await
                    .unwrap()
                    .is_none());
            }
            let consistent = BootLoaderSnapshot {
                booted_closure: Some(BOOTED.into()),
                profile_closure: Some(BOOTED.into()),
                entries: vec![LoaderEntry {
                    name: format!("nixos-{HASH_A}.conf"),
                    init: Some(format!("{BOOTED}/init")),
                }],
                ..Default::default()
            };
            let loader = FakeBootLoader {
                snapshot: consistent,
                contract: Some(contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let ctx = build_context(
                loader,
                Arc::new(MemoryStateStore::default()),
                Arc::new(MemoryRollbackStore::default()),
                Arc::new(RecordingEvents::default()),
                Arc::new(RecordingAudit::default()),
            );
            let result = reconcile_boot_assessment(&ctx, &executor_port)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                result.classification,
                BootAssessmentClassification::Consistent
            );
            assert!(!result.recorded_fallback);
            assert!(result.activated_closure.is_none());
            assert!(executor.requests.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn layout_check_refuses_mismatch_and_accepts_matching_mounts() {
        runtime().block_on(async {
            let layout = DeviceLayoutContract {
                layout_version: 1,
                esp_label: "NOD-ESP".into(),
                root_label: "nod-root".into(),
            };
            let loader = FakeBootLoader {
                snapshot: BootLoaderSnapshot::default(),
                contract: None,
                layout: Some(layout.clone()),
                mounted: MountedLayout {
                    root_label: Some("other".into()),
                    esp_label: Some("NOD-ESP".into()),
                },
            };
            let ctx = AppContext::new(
                Arc::new(NoopEvaluator),
                Arc::new(NoopDeployer),
                Arc::new(NoopDeployer),
            )
            .with_boot_loader(Arc::new(loader));
            let error = check_layout_compatibility(&ctx, PROFILE).await.unwrap_err();
            assert!(matches!(
                error,
                NodError::GitOps { ref code, .. } if code == PULL_LAYOUT_INCOMPATIBLE_CODE
            ));

            let matching = FakeBootLoader {
                snapshot: BootLoaderSnapshot::default(),
                contract: None,
                layout: Some(layout),
                mounted: MountedLayout {
                    root_label: Some("nod-root".into()),
                    esp_label: Some("NOD-ESP".into()),
                },
            };
            let ctx = AppContext::new(
                Arc::new(NoopEvaluator),
                Arc::new(NoopDeployer),
                Arc::new(NoopDeployer),
            )
            .with_boot_loader(Arc::new(matching));
            check_layout_compatibility(&ctx, PROFILE).await.unwrap();
        });
    }

    #[test]
    fn status_helper_reports_classification_change_pending_and_last_outcome() {
        runtime().block_on(async {
            let loader = FakeBootLoader {
                snapshot: fallback_snapshot(),
                contract: None,
                layout: None,
                mounted: MountedLayout::default(),
            };
            let state = Arc::new(MemoryStateStore::default());
            let mut saved = BootAssessmentState::new();
            saved.push_outcome(BootAssessmentOutcome {
                outcome: BootAssessmentOutcomeKind::BootFallback,
                target_closure: Some(PROFILE.into()),
                booted_closure: Some(BOOTED.into()),
                reason_code: Some(BOOT_FALLBACK_REASON.into()),
                detail: None,
                at: nod_domain::time::from_unix_secs(10),
            });
            state.save(&saved).await.unwrap();
            let ctx = AppContext::new(
                Arc::new(NoopEvaluator),
                Arc::new(NoopDeployer),
                Arc::new(NoopDeployer),
            )
            .with_boot_loader(Arc::new(loader))
            .with_boot_assessment_state(state);
            let status = current_boot_assessment_status(&ctx).await.unwrap();
            assert_eq!(status.state, "fallback");
            assert!(status.boot_change_pending);
            assert_eq!(
                status.last_outcome.unwrap().outcome,
                BootAssessmentOutcomeKind::BootFallback
            );
        });
    }

    fn reboot_contract(enabled_reboot: bool) -> BootAssessmentContract {
        BootAssessmentContract {
            schema: BOOT_ASSESSMENT_CONTRACT_SCHEMA.into(),
            enabled: true,
            tries: 2,
            required_units: vec!["nod-daemon.service".into()],
            settle_secs: 30,
            reboot_after_boot_change: enabled_reboot,
        }
    }

    #[test]
    fn reboot_after_boot_change_records_awaiting_and_reboots_only_when_opted_in() {
        runtime().block_on(async {
            let loader = FakeBootLoader {
                snapshot: fallback_snapshot(),
                contract: Some(reboot_contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let state = Arc::new(MemoryStateStore::default());
            let rollback = Arc::new(MemoryRollbackStore::default());
            let events = Arc::new(RecordingEvents::default());
            let audit = Arc::new(RecordingAudit::default());
            let deployer = Arc::new(RecordingDeployer::default());
            let ctx = build_context_with_deployer(
                loader,
                state.clone(),
                rollback.clone(),
                events.clone(),
                audit.clone(),
                deployer.clone(),
            );
            assert!(record_awaiting_reboot_and_reboot(
                &ctx,
                Some("permit-1"),
                PROFILE,
                Some(BOOTED),
            )
            .await
            .unwrap());
            let saved = state.load().await.unwrap().unwrap();
            let awaiting = saved.awaiting_reboot.unwrap();
            assert_eq!(awaiting.permit_id.as_deref(), Some("permit-1"));
            assert_eq!(awaiting.target_closure, PROFILE);
            assert_eq!(awaiting.previous_closure.as_deref(), Some(BOOTED));
            assert_eq!(deployer.reboots.lock().unwrap().as_slice(), ["localhost"]);

            // Opt-in false: no awaiting_reboot and no reboot.
            let state_off = Arc::new(MemoryStateStore::default());
            let deployer_off = Arc::new(RecordingDeployer::default());
            let loader_off = FakeBootLoader {
                snapshot: fallback_snapshot(),
                contract: Some(reboot_contract(false)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let ctx_off = build_context_with_deployer(
                loader_off,
                state_off.clone(),
                rollback.clone(),
                events.clone(),
                audit.clone(),
                deployer_off.clone(),
            );
            assert!(!record_awaiting_reboot_and_reboot(
                &ctx_off,
                Some("permit-1"),
                PROFILE,
                Some(BOOTED),
            )
            .await
            .unwrap());
            assert!(state_off
                .load()
                .await
                .unwrap()
                .is_none_or(|state| state.awaiting_reboot.is_none()));
            assert!(deployer_off.reboots.lock().unwrap().is_empty());

            // No boot-relevant change: no awaiting_reboot and no reboot.
            let state_same = Arc::new(MemoryStateStore::default());
            let deployer_same = Arc::new(RecordingDeployer::default());
            let mut same_snapshot = fallback_snapshot();
            same_snapshot.current_bootspec = same_snapshot.booted_bootspec.clone();
            let loader_same = FakeBootLoader {
                snapshot: same_snapshot,
                contract: Some(reboot_contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let ctx_same = build_context_with_deployer(
                loader_same,
                state_same.clone(),
                rollback,
                events,
                audit,
                deployer_same.clone(),
            );
            assert!(!record_awaiting_reboot_and_reboot(
                &ctx_same,
                Some("permit-1"),
                PROFILE,
                Some(BOOTED),
            )
            .await
            .unwrap());
            assert!(state_same
                .load()
                .await
                .unwrap()
                .is_none_or(|state| state.awaiting_reboot.is_none()));
            assert!(deployer_same.reboots.lock().unwrap().is_empty());
        });
    }

    fn booted_after_reboot_snapshot() -> BootLoaderSnapshot {
        BootLoaderSnapshot {
            booted_closure: Some(PROFILE.into()),
            profile_closure: Some(PROFILE.into()),
            entries: vec![LoaderEntry {
                name: format!("nixos-{HASH_B}+1-1.conf"),
                init: Some(format!("{PROFILE}/init")),
            }],
            loader_boot_count_path: None,
            booted_bootspec: Some(BootSpec {
                kernel: "/nix/store/k2".into(),
                initrd: "/nix/store/i1".into(),
                kernel_params: vec!["quiet".into()],
            }),
            current_bootspec: Some(BootSpec {
                kernel: "/nix/store/k2".into(),
                initrd: "/nix/store/i1".into(),
                kernel_params: vec!["quiet".into()],
            }),
        }
    }

    fn awaiting_state() -> BootAssessmentState {
        let mut state = BootAssessmentState::new();
        state.awaiting_reboot = Some(AwaitingReboot {
            permit_id: Some("permit-1".into()),
            target_closure: PROFILE.into(),
            previous_closure: Some(BOOTED.into()),
            requested_at: nod_domain::time::from_unix_secs(10),
        });
        state
    }

    #[test]
    fn reconciler_records_boot_verified_after_reboot_and_observes_health() {
        runtime().block_on(async {
            let loader = FakeBootLoader {
                snapshot: booted_after_reboot_snapshot(),
                contract: Some(contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let state = Arc::new(MemoryStateStore::default());
            state.save(&awaiting_state()).await.unwrap();
            let rollback = Arc::new(MemoryRollbackStore::default());
            let events = Arc::new(RecordingEvents::default());
            let audit = Arc::new(RecordingAudit::default());
            let executor = Arc::new(RecordingExecutor::default());
            let ctx = build_context(loader, state.clone(), rollback, events, audit);
            let executor_port: Arc<dyn CapabilityExecutorPort> = executor.clone();
            let result = reconcile_boot_assessment(&ctx, &executor_port)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                result.classification,
                BootAssessmentClassification::PendingBless
            );
            assert!(!result.recorded_fallback);
            assert!(result.activated_closure.is_none());
            let saved = state.load().await.unwrap().unwrap();
            assert!(saved.awaiting_reboot.is_none());
            let outcome = saved.last_outcome().unwrap();
            assert_eq!(outcome.outcome, BootAssessmentOutcomeKind::BootVerified);
            assert_eq!(outcome.target_closure.as_deref(), Some(PROFILE));
            let requests = executor.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].capability.as_str(), builtin::EXEC_HEALTH);
        });
    }

    #[test]
    fn reconciler_rolls_back_when_health_is_degraded_after_reboot() {
        runtime().block_on(async {
            let loader = FakeBootLoader {
                snapshot: booted_after_reboot_snapshot(),
                contract: Some(contract(true)),
                layout: None,
                mounted: MountedLayout::default(),
            };
            let state = Arc::new(MemoryStateStore::default());
            state.save(&awaiting_state()).await.unwrap();
            let rollback = Arc::new(MemoryRollbackStore::default());
            let events = Arc::new(RecordingEvents::default());
            let audit = Arc::new(RecordingAudit::default());
            let executor = Arc::new(RecordingExecutor::default());
            *executor.health.lock().unwrap() = Some(HealthVerdict::Degraded {
                problems: vec!["podman-web.service".into()],
            });
            let ctx = build_context(loader, state.clone(), rollback.clone(), events.clone(), audit.clone());
            let executor_port: Arc<dyn CapabilityExecutorPort> = executor.clone();
            let result = reconcile_boot_assessment(&ctx, &executor_port)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.activated_closure.as_deref(), Some(BOOTED));
            let rollback_state = rollback.load().await.unwrap().unwrap();
            assert!(rollback_state.is_quarantined(PROFILE));
            let outcome = rollback_state.outcomes.last().unwrap();
            assert_eq!(outcome.status, LocalRollbackStatus::Succeeded);
            assert_eq!(outcome.previous_closure.as_deref(), Some(BOOTED));
            {
                let requests = executor.requests.lock().unwrap();
                assert_eq!(requests.len(), 2);
                assert_eq!(requests[0].capability.as_str(), builtin::EXEC_HEALTH);
                assert_eq!(requests[1].capability.as_str(), builtin::EXEC_ACTIVATE);
                assert_eq!(requests[1].arguments["closure"], BOOTED);
                assert_eq!(requests[1].arguments["action"], "switch");
            }
            assert!(events
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event, Event::PullLocalRollback { outcome, .. } if outcome == "succeeded")));
            assert!(audit
                .entries
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.operation == AuditOperation::rollback()
                    && entry.detail.as_deref().unwrap_or("").contains("boot_health_failed")));
            let saved = state.load().await.unwrap().unwrap();
            assert!(saved.awaiting_reboot.is_none());
            assert_eq!(
                saved.last_outcome().unwrap().outcome,
                BootAssessmentOutcomeKind::BootVerified
            );
        });
    }
}
