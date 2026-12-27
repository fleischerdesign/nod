//! D4 failure-injection, crash-consistency and state-hardening tests for
//! distributed build. Deterministic, in-process, bounded temp dirs; no Nix
//! commands or external services.

mod build_support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use build_support::*;

use nod_application::build::InMemoryBuildAdapterRegistry;
use nod_application::build_worker::{
    BuildBuilderWorker, BuildBuilderWorkerConfig, BuildNodeBinding,
};
use nod_domain::artifact::ArtifactHash;
use nod_domain::build::builder_state::{BuildBuilderState, BuilderLeaseStatus};
use nod_domain::build::descriptor::{StepId, VerificationMode};
use nod_domain::build::error::BuildError;
use nod_domain::build::message::{BuildStepResultAck, BUILD_MESSAGE_SCHEMA_VERSION};
use nod_domain::build::model::{
    ArtifactRef, BuildOutputEvidence, BuildProvenance, CanonicalDigest, VerificationRecord,
};
use nod_domain::build::plan::BuildBatchingPolicy;
use nod_domain::build::state::{BuildCampaignPhase, BuildLeaseRecordStatus, BuildStepStatus};
use nod_domain::build::BuildConfig;
use nod_domain::errors::NodError;
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::ports::artifact::GcRootLease;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::build::{
    build_action, BuildBuilderStatePort, BuildCampaignStatePort, BuildContentTransferPort,
    BuildEventSinkPort, BuildUsagePort,
};
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_infrastructure::build::{
    JsonBuildCampaignStore, LocalBuildArtifactTransfer, PrivateBuildBuilderStateStore,
    RemoteBuildArtifactTransfer,
};
use std::os::unix::fs::PermissionsExt;

const AT_SECS: i64 = 1_700_000_000;

fn at(offset: i64) -> Timestamp {
    from_unix_secs((AT_SECS + offset) as u64)
}

fn one_node_plan(
    graph: &nod_domain::build::BuildGraph,
    node_id: NodeId,
) -> nod_domain::build::BuildPlan {
    build_plan(
        graph,
        vec![candidate("builder-a", node_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    )
}

fn print_events(events: &RecordingEvents, label: &str) {
    let events = events.0.lock().unwrap();
    eprintln!("{label}: {} events", events.len());
}

/// State store wrapper that fails the next save and then heals.
struct FlakyStateStore {
    inner: Arc<PrivateBuildBuilderStateStore>,
    fail_next_save: AtomicBool,
}

impl FlakyStateStore {
    fn new(inner: Arc<PrivateBuildBuilderStateStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_next_save: AtomicBool::new(false),
        })
    }

    fn fail_next(&self) {
        self.fail_next_save.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl BuildBuilderStatePort for FlakyStateStore {
    async fn load(&self) -> Result<Option<BuildBuilderState>, NodError> {
        self.inner.load().await
    }

    async fn save(&self, state: &BuildBuilderState) -> Result<(), NodError> {
        if self.fail_next_save.swap(false, Ordering::SeqCst) {
            return Err(NodError::build(BuildError::StateInconsistent(
                "injected builder state save failure".into(),
            )));
        }
        self.inner.save(state).await
    }
}

async fn worker_with_store(
    store: Arc<dyn BuildBuilderStatePort>,
    keypair: Arc<NodeKeypair>,
    transfer: Arc<TestTransfer>,
    controls: Arc<AdapterControls>,
    config: BuildConfig,
) -> Arc<BuildBuilderWorker> {
    let executed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let adapter = TestAdapter::builder_with_executor(
        keypair.clone(),
        transfer.clone(),
        controls,
        executed,
        calls,
    );
    let registry = Arc::new(InMemoryBuildAdapterRegistry::with_adapters([adapter]).unwrap());
    let events = Arc::new(RecordingEvents::default());
    let usage = Arc::new(RecordingUsage::default());
    let audit = Arc::new(RecordingAudit::default());
    Arc::new(
        BuildBuilderWorker::new(BuildBuilderWorkerConfig {
            keypair,
            config,
            binding: BuildNodeBinding {
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
            },
            coordinator_allowlist: Vec::new(),
            registry,
            artifacts: transfer,
            state_store: store,
            policy: None,
            events: Some(events as Arc<dyn BuildEventSinkPort>),
            usage: Some(usage as Arc<dyn BuildUsagePort>),
            audit: Some(audit as Arc<dyn AuditStorePort>),
        })
        .await
        .unwrap(),
    )
}

#[tokio::test]
async fn campaign_and_builder_state_stores_reject_corrupt_truncated_wrong_schema_and_unknown_fields(
) {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let transport = TestTransport::new();
    let harness = make_coordinator(&state_root, transfer.clone(), transport.clone());
    let graph = build_graph();
    let builder_id = NodeKeypair::from_secret_bytes([2; 32]).node_id();
    let plan = one_node_plan(&graph, builder_id);
    let id = campaign_id("store-hardening");
    harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at(0))
        .await
        .unwrap();

    let store = JsonBuildCampaignStore::new(&state_root);
    let path = store.document_path(&id).unwrap();
    let original = std::fs::read(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o660
    );
    assert_eq!(store.load(&id).await.unwrap().unwrap().campaign_id, id);

    // Truncated, malformed, wrong schema, unknown field and wrong campaign id.
    std::fs::write(&path, &original[..original.len() / 2]).unwrap();
    assert!(matches!(
        store.load(&id).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    std::fs::write(&path, b"{ not json").unwrap();
    assert!(matches!(
        store.load(&id).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    let valid: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let mut wrong_schema = valid.clone();
    wrong_schema["schema_version"] = serde_json::json!(99);
    std::fs::write(&path, serde_json::to_vec(&wrong_schema).unwrap()).unwrap();
    assert!(matches!(
        store.load(&id).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    let mut unknown = valid.clone();
    unknown
        .as_object_mut()
        .unwrap()
        .insert("unknown_field".into(), serde_json::json!(true));
    std::fs::write(&path, serde_json::to_vec(&unknown).unwrap()).unwrap();
    assert!(matches!(
        store.load(&id).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    let mut wrong_id = valid.clone();
    wrong_id["campaign_id"] = serde_json::json!("other-campaign");
    std::fs::write(&path, serde_json::to_vec(&wrong_id).unwrap()).unwrap();
    assert!(matches!(
        store.load(&id).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    // Invalid persisted state (empty steps, wrong phase/failure) is rejected.
    let mut empty_steps = valid.clone();
    empty_steps["steps"] = serde_json::json!({});
    std::fs::write(&path, serde_json::to_vec(&empty_steps).unwrap()).unwrap();
    assert!(matches!(
        store.load(&id).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    std::fs::write(&path, &original).unwrap();
    assert!(store.load(&id).await.unwrap().is_some());

    // Invalid state cannot be saved either.
    let mut bad_state = store.load(&id).await.unwrap().unwrap();
    bad_state.schema_version = 99;
    assert!(matches!(
        store.save(&bad_state).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    // Listing ignores hidden/temporary files and rejects invalid campaign names.
    std::fs::write(store.directory().join(".hidden.json"), b"{}").unwrap();
    std::fs::write(store.directory().join("temp.tmp"), b"{}").unwrap();
    assert_eq!(store.list().await.unwrap(), vec![id.clone()]);
    std::fs::write(store.directory().join("bad name.json"), b"{}").unwrap();
    assert!(matches!(
        store.list().await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    std::fs::remove_file(store.directory().join("bad name.json")).unwrap();

    // Builder private state store hardening.
    let builder_root = temp.path().join("builder");
    let builder_store = PrivateBuildBuilderStateStore::new(&builder_root);
    let node_id = NodeKeypair::from_secret_bytes([7; 32]).node_id();
    let state = BuildBuilderState::new(node_id);
    builder_store.save(&state).await.unwrap();
    assert_eq!(
        std::fs::metadata(builder_store.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(builder_store.path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(builder_store.load().await.unwrap().unwrap(), state);
    let original = std::fs::read(builder_store.path()).unwrap();
    std::fs::write(builder_store.path(), &original[..original.len() / 2]).unwrap();
    assert!(matches!(
        builder_store.load().await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    std::fs::write(builder_store.path(), b"{ broken").unwrap();
    assert!(matches!(
        builder_store.load().await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    let valid: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let mut wrong_schema = valid.clone();
    wrong_schema["schema_version"] = serde_json::json!(42);
    std::fs::write(
        builder_store.path(),
        serde_json::to_vec(&wrong_schema).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        builder_store.load().await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    let mut unknown = valid.clone();
    unknown
        .as_object_mut()
        .unwrap()
        .insert("unknown".into(), serde_json::json!(1));
    std::fs::write(builder_store.path(), serde_json::to_vec(&unknown).unwrap()).unwrap();
    assert!(matches!(
        builder_store.load().await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    let mut bad_state = state.clone();
    bad_state.schema_version = 42;
    assert!(matches!(
        builder_store.save(&bad_state).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
}

#[tokio::test]
async fn coordinator_crash_restart_resume_and_builder_restart_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    transport.hold_results(true);
    let harness1 = make_coordinator(&state_root, transfer.clone(), transport.clone());
    let graph = build_graph();
    let plan = one_node_plan(&graph, builder_id);
    let id = campaign_id("crash-resume");
    harness1
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at(0))
        .await
        .unwrap();
    let ticked = harness1
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(1))
        .await
        .unwrap();
    assert_eq!(ticked.phase, BuildCampaignPhase::Running);
    assert!(ticked
        .steps
        .values()
        .any(|step| step.status == BuildStepStatus::Leased));
    assert!(!transport.held.lock().unwrap().is_empty());
    // Worker holds unacknowledged results until the coordinator acknowledges.
    assert!(!builder.worker.unacked_results().await.is_empty());
    drop(harness1);

    // Coordinator restart with the same state root/plan resumes the persisted
    // campaign, then drains the held results after reconnect.
    let harness2 = make_coordinator(&state_root, transfer.clone(), transport.clone());
    let resumed = harness2
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, true, at(2))
        .await
        .unwrap();
    assert_eq!(resumed.resume.resume_count, 1);
    assert!(harness2
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::CampaignResumed { .. }
        )));
    transport.hold_results(false);
    let released = transport.release_held();
    assert!(released > 0);
    let done = harness2
        .coordinator
        .run_campaign(&id, &plan, &graph, at(3))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    for step in done.steps.values() {
        assert_eq!(step.status, BuildStepStatus::Done);
        assert!(!step.outputs.is_empty());
    }
    assert_eq!(done.resume.resume_count, 1);
    assert!(builder.worker.unacked_results().await.is_empty());
    assert_eq!(harness2.usage.0.lock().unwrap().len(), 3);
    // State is reloadable from disk after completion.
    let reloaded = JsonBuildCampaignStore::new(&state_root)
        .load(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded, done);

    // Corrupt campaign state between restarts is rejected typed.
    let corrupt_id = campaign_id("crash-corrupt");
    harness2
        .coordinator
        .start_campaign(Some(&corrupt_id), &plan, &graph, false, at(4))
        .await
        .unwrap();
    let store = JsonBuildCampaignStore::new(&state_root);
    let corrupt_path = store.document_path(&corrupt_id).unwrap();
    std::fs::write(&corrupt_path, b"corrupted").unwrap();
    let fresh = make_coordinator(&state_root, transfer.clone(), transport.clone());
    assert!(matches!(
        fresh.coordinator.campaign_status(&corrupt_id).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    assert!(matches!(
        fresh
            .coordinator
            .start_campaign(Some(&corrupt_id), &plan, &graph, true, at(5))
            .await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));

    // Builder restart during an accepted lease: persisted state is reloaded,
    // interrupted lease becomes a signed unacknowledged failure, and an ack
    // clears it.
    let builder_root = temp.path().join("builder-restart");
    let builder_transfer = Arc::new(TestTransfer::new(temp.path()));
    let first = make_builder(&builder_root, builder_transfer.clone(), builder_config(1)).await;
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let issued = at(10);
    let expires = at(70);
    let lease = signed_lease(
        &coord,
        &first.keypair,
        "campaign-builder-restart",
        "lease-restart",
        &["leaf-a"],
        1,
        1,
        1,
        31,
        issued,
        expires,
    );
    let ack = first
        .worker
        .handle_lease(lease.clone(), coord.node_id(), at(15))
        .await
        .unwrap();
    assert!(ack.accepted && ack.queued);
    assert_eq!(first.worker.active_slots().await, 1);
    drop(first);
    let restarted = make_builder(&builder_root, builder_transfer, builder_config(1)).await;
    let interrupted = restarted
        .worker
        .recover_after_restart(at(20))
        .await
        .unwrap();
    assert_eq!(interrupted, vec![lease.lease_id.clone()]);
    let unacked = restarted.worker.unacked_results().await;
    assert_eq!(unacked.len(), 1);
    assert_eq!(
        unacked[0].status,
        nod_domain::build::BuildStepResultStatus::Failed
    );
    unacked[0].verify_signature().unwrap();
    unacked[0].validate().unwrap();
    assert_eq!(unacked[0].failure.as_ref().unwrap().code, "build.cancelled");
    assert_eq!(restarted.worker.active_slots().await, 0);
    let snapshot = restarted.worker.state_snapshot().await;
    assert_eq!(
        snapshot.lease(&lease.lease_id).unwrap().status,
        BuilderLeaseStatus::Failed
    );
    let mut result_ack = BuildStepResultAck {
        schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
        campaign_id: lease.campaign_id.clone(),
        step_id: lease.steps[0].step_id.clone(),
        attempt: 1,
        lease_id: Some(lease.lease_id.clone()),
        fencing_token: Some(lease.fencing_token),
        accepted: true,
        duplicate: false,
        retain_outputs: false,
        code: None,
        message: None,
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        issued_at: at(21),
        expires_at: at(80),
        nonce: Nonce::from_bytes([32; 32]),
        coordinator_node_id: coord.node_id(),
        signature: None,
    };
    result_ack.sign(&coord).unwrap();
    restarted
        .worker
        .handle_result_ack(&result_ack, coord.node_id(), at(21))
        .await
        .unwrap();
    assert!(restarted.worker.unacked_results().await.is_empty());
}

#[tokio::test]
async fn builder_write_ahead_save_failure_rolls_back_in_memory_state() {
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let store_inner = Arc::new(PrivateBuildBuilderStateStore::new(
        temp.path().join("state"),
    ));
    let flaky = FlakyStateStore::new(store_inner.clone());
    let keypair = Arc::new(NodeKeypair::from_secret_bytes([5; 32]));
    let controls = Arc::new(AdapterControls::default());
    let worker = worker_with_store(
        flaky.clone(),
        keypair.clone(),
        transfer,
        controls,
        builder_config(1),
    )
    .await;
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let lease = signed_lease(
        &coord,
        &keypair,
        "campaign-write-ahead",
        "lease-write-ahead",
        &["leaf-a"],
        1,
        1,
        1,
        41,
        at(0),
        at(60),
    );
    // Wrong authenticated peer and wrong targeted builder are rejected before
    // any state mutation.
    let wrong_peer = NodeKeypair::from_secret_bytes([9; 32]);
    let error = worker
        .handle_lease(lease.clone(), wrong_peer.node_id(), at(10))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::LeaseConflict(_))
    ));
    let other_builder = NodeKeypair::from_secret_bytes([8; 32]);
    let wrong_target = signed_lease(
        &coord,
        &other_builder,
        "campaign-write-ahead",
        "lease-wrong-target",
        &["leaf-a"],
        1,
        1,
        1,
        42,
        at(0),
        at(60),
    );
    let error = worker
        .handle_lease(wrong_target, coord.node_id(), at(10))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::LeaseConflict(_))
    ));
    assert_eq!(worker.active_slots().await, 0);
    flaky.fail_next();
    let error = worker
        .handle_lease(lease.clone(), coord.node_id(), at(10))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::StateInconsistent(_))
    ));
    // Rolled back: no in-memory lease/slot consumption or persisted state.
    assert_eq!(worker.active_slots().await, 0);
    assert!(worker
        .state_snapshot()
        .await
        .lease(&lease.lease_id)
        .is_none());
    assert!(store_inner.load().await.unwrap().is_none());

    // Retry after the transient save failure succeeds and persists write-ahead.
    let ack = worker
        .handle_lease(lease.clone(), coord.node_id(), at(10))
        .await
        .unwrap();
    assert!(ack.accepted);
    assert_eq!(worker.active_slots().await, 1);
    assert!(store_inner.load().await.unwrap().is_some());

    // A save failure while marking running also rolls back; a later recovery
    // save failure rolls back the in-memory transition too.
    flaky.fail_next();
    let error = worker
        .execute_lease(&lease.lease_id, at(11))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::StateInconsistent(_))
    ));
    assert_eq!(
        worker
            .state_snapshot()
            .await
            .lease(&lease.lease_id)
            .unwrap()
            .status,
        BuilderLeaseStatus::Queued
    );
    flaky.fail_next();
    let error = worker.recover_after_restart(at(12)).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::StateInconsistent(_))
    ));
    assert_eq!(worker.active_slots().await, 1);
    let interrupted = worker.recover_after_restart(at(13)).await.unwrap();
    assert_eq!(interrupted, vec![lease.lease_id.clone()]);
    assert_eq!(worker.active_slots().await, 0);
    assert_eq!(worker.unacked_results().await.len(), 1);
}

#[tokio::test]
async fn duplicate_lost_results_cancel_and_epoch_takeover_races() {
    // Duplicate result delivery is idempotent: one verification/usage record.
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    transport.duplicate_next_result();
    let harness = make_coordinator(&state_root, transfer.clone(), transport);
    let graph = build_graph();
    let plan = one_node_plan(&graph, builder_id);
    let id = campaign_id("duplicate-results");
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    assert_eq!(done.usage.outputs_count, 3);
    let verified_events = harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                event,
                nod_domain::ports::build::BuildLifecycleEvent::StepVerified { .. }
            )
        })
        .count();
    assert_eq!(verified_events, 3);
    assert_eq!(harness.usage.0.lock().unwrap().len(), 3);
    assert_eq!(builder.calls.load(Ordering::SeqCst), 3);

    // Lost result message: hold results, then reconnect/resume on a new
    // coordinator without re-executing the completed steps.
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    transport.hold_results(true);
    let graph = build_graph();
    let plan = one_node_plan(&graph, builder_id);
    let harness1 = make_coordinator(&state_root, transfer.clone(), transport.clone());
    let id = campaign_id("lost-results");
    harness1
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at(0))
        .await
        .unwrap();
    let partial = harness1
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(1))
        .await
        .unwrap();
    assert_ne!(partial.phase, BuildCampaignPhase::Completed);
    let calls_before = builder.calls.load(Ordering::SeqCst);
    assert!(calls_before >= 1);
    drop(harness1);
    let harness2 = make_coordinator(&state_root, transfer.clone(), transport.clone());
    let resumed = harness2
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, true, at(2))
        .await
        .unwrap();
    assert_eq!(resumed.resume.resume_count, 1);
    transport.hold_results(false);
    assert!(transport.release_held() >= 2);
    let done = harness2
        .coordinator
        .run_campaign(&id, &plan, &graph, at(3))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed);
    assert_eq!(
        builder.calls.load(Ordering::SeqCst),
        calls_before + 1,
        "completed held steps must not be re-executed after resume"
    );

    // Cancel vs completion: cancellation broadcasts, late results are
    // rejected and never activate/complete steps.
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    transport.hold_results(true);
    let graph = build_graph();
    let plan = one_node_plan(&graph, builder_id);
    let harness = make_coordinator(&state_root, transfer.clone(), transport.clone());
    let id = campaign_id("cancel-race");
    harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at(0))
        .await
        .unwrap();
    harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(1))
        .await
        .unwrap();
    let held_results = transport.held.lock().unwrap().clone();
    assert!(!held_results.is_empty());
    let cancelled = harness
        .coordinator
        .cancel_campaign(&id, Some("operator cancel".into()), at(2))
        .await
        .unwrap();
    assert_eq!(cancelled.phase, BuildCampaignPhase::Cancelled);
    assert_eq!(transport.cancel_count(), held_results.len());
    // Worker processed the cancels and refuses execution of cancelled leases.
    let snapshot = builder.worker.state_snapshot().await;
    for result in &held_results {
        let lease_id = result.lease_id.as_ref().unwrap();
        assert_eq!(
            snapshot.lease(lease_id).unwrap().status,
            BuilderLeaseStatus::Cancelled
        );
    }
    for result in &held_results {
        let mut state = cancelled.clone();
        let before = state.clone();
        let applied = harness
            .coordinator
            .apply_result_with_state(
                &mut state,
                &id,
                &plan,
                &graph,
                result,
                Some(builder_id),
                at(3),
            )
            .await;
        match applied {
            Ok(applied) => {
                assert!(!applied.ack.accepted);
                assert_eq!(state, before);
            }
            Err(_) => assert_eq!(state, before),
        }
    }
    assert!(cancelled.steps.values().all(|step| !matches!(
        step.status,
        BuildStepStatus::Verified | BuildStepStatus::Consumed | BuildStepStatus::Done
    )));
    // Completion cannot be cancelled after the fact.
    transport.hold_results(false);
    transport.held.lock().unwrap().clear();
    let completed_id = campaign_id("complete-then-cancel");
    let completed = harness
        .coordinator
        .run_campaign(&completed_id, &plan, &graph, at(4))
        .await
        .unwrap();
    assert_eq!(completed.phase, BuildCampaignPhase::Completed);
    assert!(matches!(
        harness
            .coordinator
            .cancel_campaign(&completed_id, None, at(5))
            .await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));

    // Authority epoch takeover invalidates active leases/fencing; stale old
    // results are rejected and the new epoch completes the campaign.
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    transport.hold_results(true);
    let graph = build_graph();
    let plan = one_node_plan(&graph, builder_id);
    let harness = make_coordinator(&state_root, transfer.clone(), transport.clone());
    let id = campaign_id("epoch-takeover");
    harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at(0))
        .await
        .unwrap();
    harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(1))
        .await
        .unwrap();
    let taken = harness
        .coordinator
        .takeover_campaign(&id, &plan, &graph, at(2))
        .await
        .unwrap();
    assert_eq!(taken.authority_epoch, 2);
    assert!(taken.leases.iter().all(|lease| !lease.status.is_active()));
    assert!(taken
        .steps
        .values()
        .all(|step| step.status != BuildStepStatus::Done));
    transport.hold_results(false);
    assert!(transport.release_held() > 0);
    // Tick rejects the stale-epoch held results and dispatches new epoch leases.
    let mid = harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(3))
        .await
        .unwrap();
    assert_ne!(mid.phase, BuildCampaignPhase::Failed, "{mid:?}");
    assert_eq!(mid.authority_epoch, 2);
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at(4))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    assert_eq!(done.authority_epoch, 2);
    assert!(done.leases.iter().any(
        |lease| lease.authority_epoch == 2 && lease.status == BuildLeaseRecordStatus::Completed
    ));
    assert!(done.leases.iter().any(
        |lease| lease.authority_epoch == 1 && lease.status == BuildLeaseRecordStatus::Cancelled
    ));
    assert!(done
        .steps
        .values()
        .all(|step| step.status == BuildStepStatus::Done));
    for step_id in ["leaf-a", "leaf-b"] {
        let step = &done.steps[&StepId::parse(step_id).unwrap()];
        assert!(step.attempts.len() >= 2, "{step_id}: {:?}", step.attempts);
        assert_eq!(
            step.attempts[0].status,
            nod_domain::build::BuildAttemptStatus::Cancelled
        );
    }
    print_events(&harness.events, "epoch-takeover");
}

#[tokio::test]
async fn policy_reload_denial_and_builder_policy_failures_are_typed() {
    // Coordinator policy denial on new leases mid-campaign: completed steps
    // remain done, the pending lease is refused without state mutation, and
    // allowing again resumes completion.
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    transport.hold_results(true);
    let policy = TestPolicy::new();
    let harness = make_coordinator_with(
        &state_root,
        transfer.clone(),
        transport.clone(),
        Some(policy.clone() as Arc<dyn nod_domain::ports::build::BuildPolicyPort>),
        Arc::new(AdapterControls::default()),
    );
    let graph = build_graph();
    let plan = one_node_plan(&graph, builder_id);
    let id = campaign_id("policy-reload");
    harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at(0))
        .await
        .unwrap();
    harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(1))
        .await
        .unwrap();
    policy.deny(build_action::LEASE);
    transport.hold_results(false);
    transport.release_held();
    let drained = harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(2))
        .await
        .unwrap();
    assert_eq!(
        drained.steps[&StepId::parse("leaf-a").unwrap()].status,
        BuildStepStatus::Done
    );
    let denied = harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(3))
        .await
        .unwrap_err();
    assert!(matches!(
        denied,
        NodError::Build(BuildError::PolicyDenied(_))
    ));
    let stalled = harness
        .coordinator
        .campaign_status(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stalled.steps[&StepId::parse("leaf-a").unwrap()].status,
        BuildStepStatus::Done
    );
    assert!(!stalled
        .leases
        .iter()
        .any(|lease| lease.covers(&StepId::parse("parent").unwrap())));
    assert!(harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::PolicyDenied { .. }
        )));
    policy.allow(build_action::LEASE);
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at(4))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");

    // Coordinator approval requirement fails typed before persisting a state.
    let approval_root = temp.path().join("approval-state");
    let approval_policy = TestPolicy::new();
    approval_policy.require_approval(build_action::PLAN);
    let approval_transport = TestTransport::new();
    let approval = make_coordinator_with(
        &approval_root,
        transfer.clone(),
        approval_transport,
        Some(approval_policy as Arc<dyn nod_domain::ports::build::BuildPolicyPort>),
        Arc::new(AdapterControls::default()),
    );
    let error = approval
        .coordinator
        .start_campaign(
            Some(&campaign_id("policy-approval")),
            &plan,
            &graph,
            false,
            at(4),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::ApprovalRequired(_))
    ));
    assert!(JsonBuildCampaignStore::new(&approval_root)
        .list()
        .await
        .unwrap()
        .is_empty());

    // Builder-side policy denial rejects admission without executing/accepting.
    let builder_root = temp.path().join("builder-policy-state");
    let builder_transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_policy = TestPolicy::new();
    builder_policy.deny(build_action::LEASE);
    let denied_builder = make_builder_with(
        &builder_root,
        builder_transfer.clone(),
        builder_config(2),
        Some(builder_policy as Arc<dyn nod_domain::ports::build::BuildPolicyPort>),
        Arc::new(AdapterControls::default()),
    )
    .await;
    let denied_id = denied_builder.keypair.node_id();
    let denied_transport = TestTransport::new();
    denied_transport.register(denied_id, denied_builder.worker.clone());
    let denied_harness = make_coordinator(
        &temp.path().join("denied-state"),
        builder_transfer,
        denied_transport,
    );
    let denied_plan = one_node_plan(&graph, denied_id);
    // Direct builder admission returns the typed policy error.
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let direct_lease = signed_lease(
        &coord,
        &denied_builder.keypair,
        "campaign-builder-policy",
        "lease-builder-policy",
        &["leaf-a"],
        1,
        1,
        1,
        61,
        at(0),
        at(60),
    );
    let error = denied_builder
        .worker
        .handle_lease(direct_lease, coord.node_id(), at(10))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::PolicyDenied(_))
    ));
    let denied = denied_harness
        .coordinator
        .run_campaign(
            &campaign_id("builder-policy-denied"),
            &denied_plan,
            &graph,
            at(5),
        )
        .await
        .unwrap();
    assert_eq!(denied.phase, BuildCampaignPhase::Failed);
    assert!(matches!(
        denied.failure.as_ref().unwrap().code.as_str(),
        "build.policy_denied" | "build.no_eligible_builder"
    ));
    assert_eq!(denied_builder.calls.load(Ordering::SeqCst), 0);
    assert!(denied_builder
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::PolicyDenied { .. }
        )));
    assert!(denied_harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::LeaseRejected { .. }
        )));
}

#[tokio::test]
async fn artifact_input_output_corruption_publish_and_verifier_failures_are_typed() {
    // Direct content-addressed store corruption is detected on read/publish.
    let temp = tempfile::tempdir().unwrap();
    let local = LocalBuildArtifactTransfer::new(temp.path().join("local-store"));
    let good = local.put_blob(b"good-input").await.unwrap();
    let blob_path = temp
        .path()
        .join("local-store")
        .join("blobs")
        .join(good.content_hash.to_hex());
    std::fs::write(&blob_path, b"corrupted").unwrap();
    let error = local
        .materialize_reference(&nod_domain::build::model::BuildContentRef::Artifact(
            good.clone(),
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::OutputCorrupt(_))
    ));
    let missing = ArtifactRef {
        content_hash: ArtifactHash::of_bytes(b"missing"),
        size_bytes: 7,
        artifact_id: Some("missing".into()),
        native_locator: None,
        manifest_hash: None,
        source_ticket: None,
        signatures: Vec::new(),
    };
    let error = local
        .materialize_reference(&nod_domain::build::model::BuildContentRef::Artifact(
            missing.clone(),
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::InputUnavailable(_))
    ));
    let key = NodeKeypair::from_secret_bytes([1; 32]);
    let mut evidence = BuildOutputEvidence {
        output: nod_domain::build::descriptor::OutputName::parse("out").unwrap(),
        reference: nod_domain::build::model::BuildContentRef::Artifact(missing.clone()),
        canonical_digest: CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap(),
        provenance: BuildProvenance {
            step_id: StepId::parse("x").unwrap(),
            graph_digest: nod_domain::build::GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
            builder_node_id: NodeKeypair::from_secret_bytes([1; 32]).node_id(),
            adapter_id: test_adapter_id(),
            action_digest: ArtifactHash::of_bytes(b"x"),
            input_digests: Vec::new(),
            lease_id: None,
            fencing_token: None,
        },
        verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
        builder_signature: None,
    };
    evidence.sign(&key).unwrap();
    let error = local.publish_output(&evidence).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::OutputCorrupt(_))
    ));
    let graph = build_graph();
    let reference = local.put_graph(&graph).await.unwrap();
    assert_eq!(
        local
            .fetch_graph(&graph.digest, Some(&reference))
            .await
            .unwrap()
            .digest,
        graph.digest
    );
    assert!(local
        .fetch_graph(
            &nod_domain::build::GraphDigest::from_hex(&"c".repeat(64)).unwrap(),
            None
        )
        .await
        .is_err());

    // Output publish failure: typed failure, no outputs/verification/activation.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator(&temp.path().join("state"), transfer.clone(), transport);
    transfer.fail_publish.store(true, Ordering::SeqCst);
    let plan = one_node_plan(&graph, builder_id);
    let failed = harness
        .coordinator
        .run_campaign(&campaign_id("publish-failure"), &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed, "{failed:?}");
    assert!(transfer.publish_failures.load(Ordering::SeqCst) > 0);
    assert!(failed.steps.values().all(|step| {
        step.status != BuildStepStatus::Done
            && step.status != BuildStepStatus::Verified
            && step.outputs.is_empty()
    }));
    assert!(failed
        .steps
        .values()
        .filter_map(|step| step.attempts.first())
        .all(
            |attempt| attempt.status == nod_domain::build::BuildAttemptStatus::Rejected
                || attempt.failure.is_some()
        ));
    assert!(!harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::StepVerified { .. }
                | nod_domain::ports::build::BuildLifecycleEvent::CampaignCompleted { .. }
        )));

    // Input fetch/trust failure: fails before executor side effects.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let blob = transfer.put_output(b"input-data").await;
    let input_ref = ArtifactRef {
        content_hash: blob.content_hash,
        size_bytes: blob.size_bytes,
        artifact_id: Some("input-artifact".into()),
        native_locator: None,
        manifest_hash: None,
        source_ticket: None,
        signatures: Vec::new(),
    };
    let input_graph = graph_with_artifact_input(input_ref);
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator(&temp.path().join("state"), transfer.clone(), transport);
    transfer.fail_fetch.store(true, Ordering::SeqCst);
    let plan = one_node_plan(&input_graph, builder_id);
    let failed = harness
        .coordinator
        .run_campaign(&campaign_id("input-failure"), &plan, &input_graph, at(0))
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed, "{failed:?}");
    assert!(transfer.fetch_failures.load(Ordering::SeqCst) > 0);
    assert_eq!(builder.calls.load(Ordering::SeqCst), 0);
    let failure = failed.failure.as_ref().unwrap();
    assert_eq!(failure.code, "build.input_unavailable");
    assert!(failed
        .steps
        .values()
        .all(|step| step.status == BuildStepStatus::Failed));

    // Wrong output digest (content-addressed verification) is rejected.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let controls = Arc::new(AdapterControls::default());
    controls
        .wrong_digest_steps
        .lock()
        .unwrap()
        .insert("leaf-a".into());
    let builder = make_builder_with(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
        None,
        controls.clone(),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator_with(
        &temp.path().join("state"),
        transfer.clone(),
        transport,
        None,
        controls.clone(),
    );
    let plan = build_plan(
        &build_graph(),
        vec![candidate("builder-a", builder_id, 2)],
        VerificationMode::ContentAddressed,
        BuildBatchingPolicy::default(),
        0,
    );
    let failed = harness
        .coordinator
        .run_campaign(&campaign_id("digest-mismatch"), &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed);
    assert!(failed.steps.values().any(|step| {
        step.status == BuildStepStatus::Failed
            && step.failure.as_ref().is_some_and(|failure| {
                failure.code == "build.output_mismatch"
                    || failure.code == "build.verification_failed"
            })
    }));
    assert_ne!(
        failed.steps[&StepId::parse("leaf-a").unwrap()].status,
        BuildStepStatus::Done
    );
    assert!(matches!(
        failed.steps[&StepId::parse("parent").unwrap()].status,
        BuildStepStatus::Pending
            | BuildStepStatus::Blocked
            | BuildStepStatus::Cancelled
            | BuildStepStatus::Failed
    ));
    assert!(!harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::CampaignCompleted { .. }
        )));

    // Tampered output evidence signature is rejected as verification failure.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let controls = Arc::new(AdapterControls::default());
    controls
        .bad_signature_steps
        .lock()
        .unwrap()
        .insert("leaf-a".into());
    let builder = make_builder_with(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
        None,
        controls.clone(),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator_with(
        &temp.path().join("state"),
        transfer.clone(),
        transport,
        None,
        controls,
    );
    let plan = one_node_plan(&graph, builder_id);
    let failed = harness
        .coordinator
        .run_campaign(&campaign_id("bad-signature"), &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed, "{failed:?}");
    assert_eq!(
        failed.failure.as_ref().unwrap().code,
        "build.verification_failed"
    );
    assert!(harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::StepFailed { failure, .. }
                if failure.code == "build.verification_failed"
        )));
    assert_ne!(
        failed.steps[&StepId::parse("leaf-a").unwrap()].status,
        BuildStepStatus::Done
    );
    assert_ne!(
        failed.steps[&StepId::parse("parent").unwrap()].status,
        BuildStepStatus::Done
    );
    assert!(!harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::CampaignCompleted { .. }
        )));

    // Adapter verifier failure is typed and never activates outputs.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let controls = Arc::new(AdapterControls::default());
    controls.verifier_fail.store(true, Ordering::SeqCst);
    let builder = make_builder_with(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
        None,
        controls.clone(),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator_with(
        &temp.path().join("state"),
        transfer.clone(),
        transport,
        None,
        controls,
    );
    let plan = one_node_plan(&graph, builder_id);
    let failed = harness
        .coordinator
        .run_campaign(&campaign_id("verifier-failure"), &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed);
    assert_eq!(
        failed.failure.as_ref().unwrap().code,
        "build.verification_failed"
    );
    assert_ne!(
        failed.steps[&StepId::parse("leaf-a").unwrap()].status,
        BuildStepStatus::Done
    );
    assert!(!harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::CampaignCompleted { .. }
        )));
}

#[tokio::test]
async fn disk_full_quota_gc_root_and_transport_failures_are_typed_and_recoverable() {
    // Disk preflight rejection is typed; restoring space lets a new campaign run.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    transfer.available.store(100, Ordering::SeqCst);
    let mut config = builder_config(2);
    config.min_free_bytes = 4096;
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        config,
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator(&temp.path().join("state"), transfer.clone(), transport);
    let graph = build_graph();
    let plan = one_node_plan(&graph, builder_id);
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let disk_lease = signed_lease(
        &coord,
        &builder.keypair,
        "campaign-disk-full",
        "lease-disk-full",
        &["leaf-a"],
        1,
        1,
        1,
        71,
        at(0),
        at(60),
    );
    let ack = builder
        .worker
        .handle_lease(disk_lease, coord.node_id(), at(10))
        .await
        .unwrap();
    assert!(!ack.accepted);
    assert_eq!(ack.reason_code.as_deref(), Some("build.disk_full"));
    let failed = harness
        .coordinator
        .run_campaign(&campaign_id("disk-full"), &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed, "{failed:?}");
    assert_eq!(builder.calls.load(Ordering::SeqCst), 0);
    assert!(builder
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            nod_domain::ports::build::BuildLifecycleEvent::LeaseRejected { .. }
        )));
    transfer.available.store(u64::MAX, Ordering::SeqCst);
    let done = harness
        .coordinator
        .run_campaign(&campaign_id("disk-full-recovered"), &plan, &graph, at(1))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");

    // Missing explicit coordinator quota grant rejects admission typed.
    let quota_transfer = Arc::new(TestTransfer::new(temp.path()));
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let mut quota_config = builder_config(2);
    quota_config.coordinator_quotas = BTreeMap::from([(
        format!(
            "node:{}",
            NodeKeypair::from_secret_bytes([9; 32]).node_id().to_hex()
        ),
        2,
    )]);
    let quota_builder = make_builder(
        temp.path().join("quota-builder").as_path(),
        quota_transfer.clone(),
        quota_config,
    )
    .await;
    let lease = signed_lease(
        &coord,
        &quota_builder.keypair,
        "campaign-quota",
        "lease-quota",
        &["leaf-a"],
        1,
        1,
        1,
        51,
        at(0),
        at(60),
    );
    let ack = quota_builder
        .worker
        .handle_lease(lease, coord.node_id(), at(10))
        .await
        .unwrap();
    assert!(!ack.accepted);
    assert_eq!(ack.reason_code.as_deref(), Some("build.quota_exceeded"));
    assert_eq!(quota_builder.worker.active_slots().await, 0);

    // GC-root acquisition failure fails typed before a lease is issued; after
    // healing, resume completes and roots are released.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let blob = transfer.put_output(b"rooted-input").await;
    let input_ref = ArtifactRef {
        content_hash: blob.content_hash,
        size_bytes: blob.size_bytes,
        artifact_id: Some("rooted-input".into()),
        native_locator: Some(store_locator("rooted-input")),
        manifest_hash: None,
        source_ticket: None,
        signatures: Vec::new(),
    };
    let rooted_graph = graph_with_artifact_input(input_ref);
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let state_root = temp.path().join("state");
    let harness = make_coordinator(&state_root, transfer.clone(), transport);
    let rooted_plan = one_node_plan(&rooted_graph, builder_id);
    transfer.fail_acquire.store(true, Ordering::SeqCst);
    let error = harness
        .coordinator
        .run_campaign(
            &campaign_id("gc-acquire-fail"),
            &rooted_plan,
            &rooted_graph,
            at(0),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.gc_root"
    ));
    assert!(transfer.acquire_failures.load(Ordering::SeqCst) > 0);
    let stalled = harness
        .coordinator
        .campaign_status(&campaign_id("gc-acquire-fail"))
        .await
        .unwrap()
        .unwrap();
    assert!(stalled.leases.is_empty());
    let stalled_step = &stalled.steps[&StepId::parse("input-user").unwrap()];
    assert!(!stalled_step.status.has_active_lease());
    assert!(matches!(
        stalled_step.status,
        BuildStepStatus::Pending | BuildStepStatus::Ready
    ));
    transfer.fail_acquire.store(false, Ordering::SeqCst);
    let done = harness
        .coordinator
        .run_campaign(
            &campaign_id("gc-acquire-fail"),
            &rooted_plan,
            &rooted_graph,
            at(1),
        )
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    assert_eq!(
        transfer.acquired.load(Ordering::SeqCst),
        transfer.released.load(Ordering::SeqCst)
    );
    assert!(transfer.roots.lock().unwrap().is_empty());

    // GC-root release failure is best-effort at cleanup: campaign completes,
    // release was attempted, and remaining root leases can still be released.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let blob = transfer.put_output(b"rooted-input2").await;
    let input_ref = ArtifactRef {
        content_hash: blob.content_hash,
        size_bytes: blob.size_bytes,
        artifact_id: Some("rooted-input2".into()),
        native_locator: Some(store_locator("rooted-input2")),
        manifest_hash: None,
        source_ticket: None,
        signatures: Vec::new(),
    };
    let rooted_graph = graph_with_artifact_input(input_ref);
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator(&temp.path().join("state"), transfer.clone(), transport);
    let rooted_plan = one_node_plan(&rooted_graph, builder_id);
    transfer.fail_release.store(true, Ordering::SeqCst);
    let done = harness
        .coordinator
        .run_campaign(
            &campaign_id("gc-release-fail"),
            &rooted_plan,
            &rooted_graph,
            at(0),
        )
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    assert!(transfer.release_failures.load(Ordering::SeqCst) > 0);
    let leftovers: Vec<GcRootLease> = transfer.roots.lock().unwrap().values().cloned().collect();
    assert!(!leftovers.is_empty());
    transfer.fail_release.store(false, Ordering::SeqCst);
    for lease in leftovers {
        transfer.release_gc_roots(&lease).await.unwrap();
    }
    assert!(transfer.roots.lock().unwrap().is_empty());

    // Offline builder failover and later reconnect.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_a = make_builder(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_b = make_builder(
        temp.path().join("builder-b").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let a_id = builder_a.keypair.node_id();
    let b_id = builder_b.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(a_id, builder_a.worker.clone());
    transport.register(b_id, builder_b.worker.clone());
    let harness = make_coordinator(
        &temp.path().join("state"),
        transfer.clone(),
        transport.clone(),
    );
    let candidates = vec![
        candidate("builder-a", a_id, 2),
        candidate("builder-b", b_id, 2),
    ];
    let plan = build_plan(
        &graph,
        candidates.clone(),
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        1,
    );
    let id = campaign_id("offline-reconnect");
    let chosen = nod_domain::build::select_attempt_candidate(
        &id,
        &StepId::parse("leaf-a").unwrap(),
        1,
        &candidates,
        &test_adapter_id(),
        graph.step(&StepId::parse("leaf-a").unwrap()).unwrap(),
        VerificationMode::TrustedBuilder,
        &plan.trust,
        &std::collections::BTreeSet::new(),
    )
    .unwrap()
    .node_id
    .unwrap();
    transport.set_offline(chosen);
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    assert!(done.steps[&StepId::parse("leaf-a").unwrap()]
        .attempts
        .iter()
        .any(
            |attempt| attempt.status == nod_domain::build::BuildAttemptStatus::Rejected
                && attempt
                    .failure
                    .as_ref()
                    .is_some_and(|failure| failure.code == "build.builder_offline")
        ));
    // Bring the offline builder back and run a campaign on it alone.
    transport.set_online(chosen);
    let single_plan = build_plan(
        &graph,
        vec![candidate("single", chosen, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let done2 = harness
        .coordinator
        .run_campaign(&campaign_id("reconnected"), &single_plan, &graph, at(1))
        .await
        .unwrap();
    assert_eq!(done2.phase, BuildCampaignPhase::Completed, "{done2:?}");

    // Cancel delivery failure is tolerated/typed; campaign still cancels.
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    transport.hold_results(true);
    let harness = make_coordinator(
        &temp.path().join("state"),
        transfer.clone(),
        transport.clone(),
    );
    let plan = one_node_plan(&graph, builder_id);
    let id = campaign_id("cancel-failure");
    harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at(0))
        .await
        .unwrap();
    harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at(1))
        .await
        .unwrap();
    transport.fail_cancel.store(true, Ordering::SeqCst);
    let cancelled = harness
        .coordinator
        .cancel_campaign(&id, Some("transport down".into()), at(2))
        .await
        .unwrap();
    assert_eq!(cancelled.phase, BuildCampaignPhase::Cancelled);
    assert_eq!(transport.cancel_count(), 0);

    // Remote transfer failures are typed (bad manifest hash / unreachable ticket).
    let remote = RemoteBuildArtifactTransfer::new(LocalBuildArtifactTransfer::new(
        temp.path().join("remote-local"),
    ));
    let bad_manifest = ArtifactRef {
        content_hash: ArtifactHash::of_bytes(b"bytes"),
        size_bytes: 5,
        artifact_id: Some("artifact".into()),
        native_locator: None,
        manifest_hash: Some("not-a-hex-digest".into()),
        source_ticket: Some("ticket".into()),
        signatures: Vec::new(),
    };
    let bad_reference = nod_domain::build::model::BuildContentRef::Artifact(bad_manifest.clone());
    assert!(remote.materialize_reference(&bad_reference).await.is_err());
    let bad_ticket = ArtifactRef {
        manifest_hash: Some("a".repeat(64)),
        source_ticket: Some("not-a-valid-ticket".into()),
        ..bad_manifest
    };
    let bad_ticket_reference =
        nod_domain::build::model::BuildContentRef::Artifact(bad_ticket.clone());
    assert!(remote
        .materialize_reference(&bad_ticket_reference)
        .await
        .is_err());
    assert!(matches!(
        remote
            .fetch_graph(
                &nod_domain::build::GraphDigest::from_hex(&"d".repeat(64)).unwrap(),
                Some(&bad_ticket),
            )
            .await,
        Err(NodError::Artifact { ref code, .. }) if code == "artifact.unavailable"
    ));
}
