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
    BootAssessmentClassification, BootAssessmentOutcome, BootAssessmentOutcomeKind,
    BootAssessmentState, BootAssessmentStatus, BOOT_FALLBACK_REASON,
};
use nod_domain::capability::{builtin, NodeCapabilityId};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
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
        activate_booted_closure(ctx, executor, &booted).await?;
        return Ok(Some(BootAssessmentReconcileResult {
            classification,
            boot_change_pending: change_pending,
            recorded_fallback: !already_recorded,
            activated_closure: Some(booted),
        }));
    }

    drop(deployment_lock);
    Ok(Some(BootAssessmentReconcileResult {
        classification,
        boot_change_pending: change_pending,
        recorded_fallback: false,
        activated_closure: None,
    }))
}

async fn activate_booted_closure(
    ctx: &AppContext,
    executor: &Arc<dyn CapabilityExecutorPort>,
    booted: &str,
) -> Result<(), NodError> {
    let hostname = ctx.system().hostname();
    let host = if hostname.is_empty() {
        "localhost".to_string()
    } else {
        hostname
    };
    let key = format!(
        "boot-assessment:fallback:{}",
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
    }

    #[async_trait]
    impl CapabilityExecutorPort for RecordingExecutor {
        async fn execute_capability(
            &self,
            request: CapabilityRequest,
            _progress: Option<nod_domain::ports::capability_executor::CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.requests.lock().unwrap().push(request);
            if *self.fail.lock().unwrap() {
                return Err(NodError::deployment("simulated activation interruption"));
            }
            Ok(CapabilityResult {
                result: json!({}),
                duration_ms: Some(1),
            })
        }
        fn descriptor(&self) -> NodeDescriptor {
            NodeDescriptor::default()
        }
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
}
