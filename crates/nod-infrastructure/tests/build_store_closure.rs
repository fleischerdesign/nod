//! Distributed build flows on path-level store closures: multi-output step
//! evidence, external inputs, upstream inputs, delta materialization,
//! RebuildVerify remote digest verification and cached output inspection with
//! artifacts disabled.

mod build_support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use build_support::*;
use nod_domain::build::descriptor::{OutputName, RebuildVerifiability};
use nod_domain::build::model::BuildStepResultStatus;
use nod_domain::build::model::{
    BuildContentRef, BuildGraph, BuildInput, BuildOutputSpec, BuildPlanHash, OutputRef,
};
use nod_domain::build::plan::BuildBatchingPolicy;
use nod_domain::build::scheduler::{evaluate_cached_outputs, CacheDecision, CachedOutputPresence};
use nod_domain::build::state::{BuildCampaignPhase, BuildStepStatus};
use nod_domain::build::BuildError;
use nod_domain::build::VerificationMode;
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::ports::build::BuildContentTransferPort;
use nod_domain::store_path::StoreClosureRef;
use nod_domain::time::from_unix_secs;
use nod_infrastructure::build::LocalBuildArtifactTransfer;
use sha2::{Digest, Sha256};

fn builder_id_for(state_root: &Path) -> NodeId {
    let seed: [u8; 32] = Sha256::digest(state_root.to_string_lossy().as_bytes()).into();
    NodeKeypair::from_secret_bytes(seed).node_id()
}

fn coordinator_id() -> NodeId {
    NodeKeypair::from_secret_bytes([1; 32]).node_id()
}

fn multi_output_graph(external_root: &str) -> BuildGraph {
    let mut leaf = step_from_payload("leaf", step_payload("leaf"), &[]);
    leaf.inputs.push(BuildInput::External {
        locator: external_root.to_string(),
        digest: None,
    });
    leaf.outputs = vec![
        BuildOutputSpec {
            name: OutputName::parse("out").unwrap(),
            expected_identity: None,
            verification_hints: BTreeMap::new(),
        },
        BuildOutputSpec {
            name: OutputName::parse("dev").unwrap(),
            expected_identity: None,
            verification_hints: BTreeMap::new(),
        },
    ];
    leaf.normalize();
    let mut parent = step_from_payload("parent", step_payload("parent"), &["leaf"]);
    parent.inputs.push(BuildInput::StepOutput {
        step_id: nod_domain::build::StepId::parse("leaf").unwrap(),
        output: OutputName::parse("dev").unwrap(),
    });
    parent.outputs = vec![BuildOutputSpec {
        name: OutputName::parse("out").unwrap(),
        expected_identity: None,
        verification_hints: BTreeMap::new(),
    }];
    parent.normalize();
    BuildGraph::new(
        source_pin(),
        test_adapter_id(),
        "1",
        1,
        vec![leaf, parent],
        vec![OutputRef {
            step_id: nod_domain::build::StepId::parse("parent").unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
    .unwrap()
}

fn plain_store_graph() -> BuildGraph {
    let mut graph = build_graph();
    for step in &mut graph.steps {
        for output in &mut step.outputs {
            output.expected_identity = None;
        }
        step.normalize();
    }
    graph.normalize();
    graph.digest = graph.compute_digest().unwrap();
    graph
}

#[tokio::test]
async fn campaign_store_closures_cover_multi_output_external_and_upstream_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let network = FakeStoreNetwork::new();
    let coord_id = coordinator_id();
    let builder_state = temp.path().join("builder-a");
    let builder_id = builder_id_for(&builder_state);
    let external_root = store_locator("external-src");
    network.register_local(coord_id, &external_root);

    let controls = Arc::new(AdapterControls::default());
    controls.emit_store_closure.store(true, Ordering::SeqCst);
    let transfer_root = temp.path().join("transfer");
    let builder_transfer =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(builder_id, network.clone()));
    let coordinator_transfer =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(coord_id, network.clone()));
    let builder = make_builder_with(
        &builder_state,
        builder_transfer.clone(),
        builder_config(2),
        None,
        controls.clone(),
    )
    .await;
    assert_eq!(builder.keypair.node_id(), builder_id);
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator_with(
        &temp.path().join("state"),
        coordinator_transfer.clone(),
        transport,
        None,
        controls,
    );
    let graph = multi_output_graph(&external_root);
    let plan = build_plan(
        &graph,
        vec![candidate("builder-a", builder_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let done = harness
        .coordinator
        .run_campaign(
            &campaign_id("store-closure"),
            &plan,
            &graph,
            from_unix_secs(1_700_000_000),
        )
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    for step in done.steps.values() {
        assert_eq!(step.status, BuildStepStatus::Done);
        assert!(!step.outputs.is_empty());
    }
    let leaf = done
        .steps
        .get(&nod_domain::build::StepId::parse("leaf").unwrap())
        .unwrap();
    assert_eq!(leaf.outputs.len(), 2, "multi-output evidence per output");
    for evidence in &leaf.outputs {
        let reference = evidence
            .reference
            .as_store_closure()
            .expect("step output must be a store closure reference");
        assert_eq!(
            reference.closure_digest.to_hex(),
            fake_closure_digest(&reference.root)
        );
        assert!(network.has_local(builder_id, &reference.root));
        assert!(network.has_local(coord_id, &reference.root));
    }
    let parent = done
        .steps
        .get(&nod_domain::build::StepId::parse("parent").unwrap())
        .unwrap();
    assert!(parent.outputs[0].reference.as_store_closure().is_some());
    // External input was published by the coordinator and delta-fetched by
    // the builder; outputs were remotely verified and materialized by the
    // coordinator without any generic artifact closure export.
    assert!(network.bytes_pulled.load(Ordering::SeqCst) >= 128);
    assert!(network.verifies.load(Ordering::SeqCst) > 0);
    assert!(network.materializes.load(Ordering::SeqCst) > 0);
    assert!(network.publishes.load(Ordering::SeqCst) > 0);
    assert!(!transfer_root.join("blobs").exists());
}

#[tokio::test]
async fn store_closure_verify_is_remote_without_import_and_pull_is_delta() {
    let temp = tempfile::tempdir().unwrap();
    let network = FakeStoreNetwork::new();
    let source_id = NodeKeypair::from_secret_bytes([31; 32]).node_id();
    let target_id = NodeKeypair::from_secret_bytes([32; 32]).node_id();
    let source =
        TestTransfer::new(&temp.path().join("source")).with_fake_store(source_id, network.clone());
    let target =
        TestTransfer::new(&temp.path().join("target")).with_fake_store(target_id, network.clone());
    let root = store_locator("delta-closure");
    let reference = source.publish_fake_store_closure(&root).unwrap();
    let build_ref = BuildContentRef::StoreClosure(reference.clone());

    // Remote digest verification streams/checks the source without importing.
    let canonical = target
        .verify_reference_digest(&build_ref)
        .await
        .unwrap()
        .expect("store closure verification returns a canonical digest");
    assert_eq!(
        canonical,
        fake_store_canonical_digest(&root, &reference.closure_digest.to_hex())
    );
    assert!(!network.has_local(target_id, &root));
    assert_eq!(network.verifies.load(Ordering::SeqCst), 1);
    assert_eq!(network.materializes.load(Ordering::SeqCst), 0);

    // First materialization pulls the missing path; a second one is a local
    // delta no-op.
    let first = target.materialize_reference(&build_ref).await.unwrap();
    assert_eq!(first, 128);
    assert!(network.has_local(target_id, &root));
    assert_eq!(network.materializes.load(Ordering::SeqCst), 1);
    let second = target.materialize_reference(&build_ref).await.unwrap();
    assert_eq!(second, 0);
    assert_eq!(network.materializes.load(Ordering::SeqCst), 1);

    // A tampered pinned digest is rejected by remote verification.
    let mut tampered = reference.clone();
    tampered.closure_digest = nod_domain::artifact::ArtifactHash::of_bytes(b"tampered");
    let error = target
        .verify_reference_digest(&BuildContentRef::StoreClosure(tampered))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        nod_domain::errors::NodError::StorePath { ref code, .. }
            if code == "store.closure.mismatch"
    ));
}

#[tokio::test]
async fn rebuild_verify_store_closure_digest_mismatch_quarantines_without_import() {
    let temp = tempfile::tempdir().unwrap();
    let network = FakeStoreNetwork::new();
    let coord_id = coordinator_id();
    let controls = Arc::new(AdapterControls::default());
    controls.emit_store_closure.store(true, Ordering::SeqCst);
    controls
        .wrong_digest_steps
        .lock()
        .unwrap()
        .insert("leaf-a".into());
    controls
        .wrong_digest_steps
        .lock()
        .unwrap()
        .insert("leaf-b".into());
    let builder_a_state = temp.path().join("builder-a");
    let builder_b_state = temp.path().join("builder-b");
    let builder_a_id = builder_id_for(&builder_a_state);
    let builder_b_id = builder_id_for(&builder_b_state);
    let transfer_root = temp.path().join("transfer");
    let transfer_a =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(builder_a_id, network.clone()));
    let transfer_b =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(builder_b_id, network.clone()));
    let coordinator_transfer =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(coord_id, network.clone()));
    let builder_a = make_builder_with(
        &builder_a_state,
        transfer_a,
        builder_config(1),
        None,
        controls.clone(),
    )
    .await;
    let builder_b = make_builder_with(
        &builder_b_state,
        transfer_b,
        builder_config(1),
        None,
        controls.clone(),
    )
    .await;
    let transport = TestTransport::new();
    transport.register(builder_a_id, builder_a.worker.clone());
    transport.register(builder_b_id, builder_b.worker.clone());
    let harness = make_coordinator_with(
        &temp.path().join("state"),
        coordinator_transfer,
        transport,
        None,
        controls,
    );
    let graph = rebuild_graph();
    assert!(graph
        .steps
        .iter()
        .all(|step| step.requirements.rebuild_verifiability == RebuildVerifiability::Comparable));
    let plan = build_plan(
        &graph,
        vec![
            candidate("builder-a", builder_a_id, 1),
            candidate("builder-b", builder_b_id, 1),
        ],
        VerificationMode::RebuildVerify,
        BuildBatchingPolicy::default(),
        0,
    );
    let failed = harness
        .coordinator
        .run_campaign(
            &campaign_id("rebuild-mismatch"),
            &plan,
            &graph,
            from_unix_secs(1_700_000_000),
        )
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed, "{failed:?}");
    let failure = failed.failure.unwrap();
    assert_eq!(failure.code, "build.verification_failed");
    // The mismatched output was verified remotely and never imported into the
    // coordinator store.
    assert!(network.verifies.load(Ordering::SeqCst) > 0);
    for step in &graph.steps {
        for output in &step.outputs {
            let root = store_locator(&format!("{}-{}", step.id, output.name));
            assert!(!network.has_local(coord_id, &root));
        }
    }
    assert!(failed
        .steps
        .values()
        .all(|step| step.status != BuildStepStatus::Verified));
}

#[tokio::test]
async fn cached_outputs_for_store_closures_respects_verification_mode() {
    // Synthetic Nix-style cached presence with store closure references: a
    // trusted verified closure satisfies trusted-builder but untrusted local
    // content is rebuilt; rebuild-verify requires verified provenance.
    let mut step = step_from_payload("leaf-a", step_payload("leaf-a"), &[]);
    for output in &mut step.outputs {
        output.expected_identity = None;
    }
    step.requirements.rebuild_verifiability = RebuildVerifiability::Comparable;
    step.normalize();
    let reference = StoreClosureRef {
        root: store_locator("cached-leaf-a"),
        closure_digest: nod_domain::artifact::ArtifactHash::of_bytes(b"closure"),
        source_node_id: NodeKeypair::from_secret_bytes([4; 32]).node_id(),
        source_ticket: Some("nod-iroh:v1:cached".into()),
    };
    let canonical = nod_domain::build::model::CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap();
    let mut presence = CachedOutputPresence {
        output: OutputName::parse("out").unwrap(),
        present: true,
        canonical_digest: Some(canonical.clone()),
        reference: Some(BuildContentRef::StoreClosure(reference)),
        trusted: false,
        verification: Some(nod_domain::build::model::VerificationRecord::verified(
            VerificationMode::TrustedBuilder,
        )),
    };
    assert!(matches!(
        evaluate_cached_outputs(
            &step,
            std::slice::from_ref(&presence),
            VerificationMode::TrustedBuilder
        )
        .unwrap(),
        CacheDecision::Rebuild(_)
    ));
    presence.trusted = true;
    assert!(matches!(
        evaluate_cached_outputs(
            &step,
            std::slice::from_ref(&presence),
            VerificationMode::TrustedBuilder
        )
        .unwrap(),
        CacheDecision::UseCached(_)
    ));
    presence.verification = Some(nod_domain::build::model::VerificationRecord::pending(
        VerificationMode::RebuildVerify,
        "pending",
    ));
    assert!(matches!(
        evaluate_cached_outputs(
            &step,
            std::slice::from_ref(&presence),
            VerificationMode::RebuildVerify
        )
        .unwrap(),
        CacheDecision::Rebuild(_)
    ));
    // Cache is optional and never touches artifacts.
    let _ = (
        LocalBuildArtifactTransfer::new(Path::new("/tmp/unused")),
        BuildPlanHash::from_hex(&"b".repeat(64)).unwrap(),
        BuildError::InputUnavailable("x".into()),
    );
}

#[tokio::test]
async fn store_closure_input_fetch_failure_yields_signed_input_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let network = FakeStoreNetwork::new();
    let coord_id = coordinator_id();
    let builder_state = temp.path().join("builder-a");
    let builder_id = builder_id_for(&builder_state);
    let controls = Arc::new(AdapterControls::default());
    controls.emit_store_closure.store(true, Ordering::SeqCst);
    let transfer_root = temp.path().join("transfer");
    let builder_transfer =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(builder_id, network.clone()));
    let coordinator_transfer =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(coord_id, network.clone()));
    builder_transfer.fail_fetch.store(true, Ordering::SeqCst);
    let builder = make_builder_with(
        &builder_state,
        builder_transfer,
        builder_config(2),
        None,
        controls.clone(),
    )
    .await;
    let transport = TestTransport::new();
    transport.register(builder_id, builder.worker.clone());
    let harness = make_coordinator_with(
        &temp.path().join("state"),
        coordinator_transfer,
        transport,
        None,
        controls,
    );
    let graph = plain_store_graph();
    let plan = build_plan(
        &graph,
        vec![candidate("builder-a", builder_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let done = harness
        .coordinator
        .run_campaign(
            &campaign_id("store-closure-input-fail"),
            &plan,
            &graph,
            from_unix_secs(1_700_000_000),
        )
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Failed, "{done:?}");
    let failure = done.failure.unwrap();
    assert_eq!(failure.code, "build.input_unavailable");
    let parent = done
        .steps
        .get(&nod_domain::build::StepId::parse("parent").unwrap())
        .unwrap();
    assert_eq!(parent.status, BuildStepStatus::Failed);
    assert!(parent
        .failure
        .as_ref()
        .is_some_and(|failure| failure.code == "build.input_unavailable"));
    assert!(parent.outputs.is_empty());
}

#[tokio::test]
async fn builder_restart_revalidates_and_republishes_unacked_store_closures() {
    let temp = tempfile::tempdir().unwrap();
    let network = FakeStoreNetwork::new();
    let builder_state = temp.path().join("builder-a");
    let builder_id = builder_id_for(&builder_state);
    let builder_key = NodeKeypair::from_secret_bytes({
        let seed: [u8; 32] = Sha256::digest(builder_state.to_string_lossy().as_bytes()).into();
        seed
    });
    let coordinator_key = NodeKeypair::from_secret_bytes([1; 32]);
    let controls = Arc::new(AdapterControls::default());
    controls.emit_store_closure.store(true, Ordering::SeqCst);
    let transfer_root = temp.path().join("transfer");
    let transfer =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(builder_id, network.clone()));
    let graph = build_graph();
    let graph_ref = transfer.put_graph(&graph).await.unwrap();
    let at = from_unix_secs(1_700_000_000);
    let mut lease = signed_lease(
        &coordinator_key,
        &builder_key,
        "campaign-restart",
        "lease-restart",
        &["leaf-a"],
        1,
        1,
        1,
        3,
        at,
        from_unix_secs(1_700_000_060),
    );
    lease.graph_digest = graph.digest.clone();
    lease.steps[0].action_digest = graph
        .step(&nod_domain::build::StepId::parse("leaf-a").unwrap())
        .unwrap()
        .action
        .action_digest()
        .unwrap();
    lease.graph_ref = Some(graph_ref);
    lease.signature = None;
    lease.sign(&coordinator_key).unwrap();

    let worker = make_builder_with(
        &builder_state,
        transfer.clone(),
        builder_config(1),
        None,
        controls.clone(),
    )
    .await
    .worker;
    worker
        .handle_lease(lease.clone(), coordinator_key.node_id(), at)
        .await
        .unwrap();
    let results = worker.execute_lease(&lease.lease_id, at).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, BuildStepResultStatus::Succeeded);
    let reference = results[0].outputs[0]
        .reference
        .as_store_closure()
        .unwrap()
        .clone();
    assert!(network.has_local(builder_id, &reference.root));

    // Restart with the output still present: the unacked result is
    // revalidated and its serving publication re-registered.
    let publishes_before = network.publishes.load(Ordering::SeqCst);
    worker
        .recover_after_restart(from_unix_secs(1_700_000_010))
        .await
        .unwrap();
    assert!(network.publishes.load(Ordering::SeqCst) > publishes_before);
    let unacked = worker.unacked_results().await;
    assert_eq!(unacked.len(), 1);
    assert_eq!(unacked[0].status, BuildStepResultStatus::Succeeded);

    // Output GC'd while the result is still unacked: restart marks the
    // retained result failed/unservable and never serves a partial closure.
    network.remove_local(builder_id, &reference.root);
    worker
        .recover_after_restart(from_unix_secs(1_700_000_020))
        .await
        .unwrap();
    let unacked = worker.unacked_results().await;
    assert_eq!(unacked.len(), 1);
    assert_eq!(unacked[0].status, BuildStepResultStatus::Failed);
    assert_eq!(
        unacked[0].failure.as_ref().unwrap().code,
        "build.output_corrupt"
    );
    assert!(unacked[0].outputs.is_empty());
}

#[tokio::test]
async fn retained_rebuild_result_ack_keeps_builder_gc_root_until_final_ack() {
    let temp = tempfile::tempdir().unwrap();
    let network = FakeStoreNetwork::new();
    let builder_state = temp.path().join("builder-retain");
    let builder_id = builder_id_for(&builder_state);
    let builder_key = NodeKeypair::from_secret_bytes({
        let seed: [u8; 32] = Sha256::digest(builder_state.to_string_lossy().as_bytes()).into();
        seed
    });
    let coordinator_key = NodeKeypair::from_secret_bytes([1; 32]);
    let controls = Arc::new(AdapterControls::default());
    controls.emit_store_closure.store(true, Ordering::SeqCst);
    controls.acquire_gc_roots.store(true, Ordering::SeqCst);
    let transfer_root = temp.path().join("transfer");
    let transfer =
        Arc::new(TestTransfer::new(&transfer_root).with_fake_store(builder_id, network.clone()));
    let graph = build_graph();
    let graph_ref = transfer.put_graph(&graph).await.unwrap();
    let at = from_unix_secs(1_700_000_000);
    let mut lease = signed_lease(
        &coordinator_key,
        &builder_key,
        "campaign-retain",
        "lease-retain",
        &["leaf-a"],
        1,
        1,
        1,
        3,
        at,
        from_unix_secs(1_700_000_060),
    );
    lease.graph_digest = graph.digest.clone();
    lease.steps[0].action_digest = graph
        .step(&nod_domain::build::StepId::parse("leaf-a").unwrap())
        .unwrap()
        .action
        .action_digest()
        .unwrap();
    lease.graph_ref = Some(graph_ref);
    lease.signature = None;
    lease.sign(&coordinator_key).unwrap();
    let worker = make_builder_with(
        &builder_state,
        transfer.clone(),
        builder_config(1),
        None,
        controls.clone(),
    )
    .await
    .worker;
    worker
        .handle_lease(lease.clone(), coordinator_key.node_id(), at)
        .await
        .unwrap();
    let results = worker.execute_lease(&lease.lease_id, at).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, BuildStepResultStatus::Succeeded);
    assert_eq!(transfer.roots.lock().unwrap().len(), 1);

    let make_ack = |retain_outputs: bool| {
        let mut ack = nod_domain::build::message::BuildStepResultAck {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id: lease.campaign_id.clone(),
            step_id: lease.steps[0].step_id.clone(),
            attempt: 1,
            lease_id: Some(lease.lease_id.clone()),
            fencing_token: Some(lease.fencing_token),
            accepted: true,
            duplicate: false,
            retain_outputs,
            code: None,
            message: None,
            tenant: lease.tenant.clone(),
            trust_domain: lease.trust_domain.clone(),
            issued_at: at,
            expires_at: from_unix_secs(1_700_000_060),
            nonce: nod_domain::identity::Nonce::from_bytes([9; 32]),
            coordinator_node_id: coordinator_key.node_id(),
            signature: None,
        };
        ack.sign(&coordinator_key).unwrap();
        ack
    };

    let retain = make_ack(true);
    worker
        .handle_result_ack(&retain, coordinator_key.node_id(), at)
        .await
        .unwrap();
    assert_eq!(worker.unacked_results().await.len(), 1);
    assert_eq!(transfer.roots.lock().unwrap().len(), 1);

    let final_ack = make_ack(false);
    worker
        .handle_result_ack(&final_ack, coordinator_key.node_id(), at)
        .await
        .unwrap();
    assert!(worker.unacked_results().await.is_empty());
    assert!(transfer.roots.lock().unwrap().is_empty());
    // Accepted outputs remain published for downstream deployment pulls
    // until publication TTL; only rejected/unservable results release them.
    assert_eq!(transfer.released_references.load(Ordering::SeqCst), 0);
}
