//! D4 second-adapter agnosticism proof: a complete non-Nix test adapter
//! executes a multi-step distributed campaign end-to-end through plan preview,
//! scheduler, signed leases/transport, content-addressed artifact transfer,
//! verification, status and coordinator restart/resume without any vendor
//! types or commands in `nod-domain`/`nod-application`.
//!
//! Also guards the architecture: the core build modules and manifests must
//! not contain vendor-specific code paths or depend on infrastructure.

mod build_support;

use std::path::PathBuf;
use std::sync::Arc;

use build_support::*;

use nod_application::build::{
    BuildPlanSelection, DistributedBuildPlanner, InMemoryBuildAdapterRegistry,
};
use nod_application::build_campaign::campaign_summary;
use nod_domain::build::state::{BuildCampaignPhase, BuildStepStatus};
use nod_domain::ports::build::{BuildContentTransferPort, BuildEventSinkPort};
use nod_domain::time::from_unix_secs;

fn at(offset: i64) -> nod_domain::time::Timestamp {
    from_unix_secs((1_700_000_000 + offset) as u64)
}

#[tokio::test]
async fn second_non_nix_adapter_executes_distributed_plan_transfer_status_and_resume() {
    let temp = tempfile::tempdir().unwrap();
    let controls = Arc::new(AdapterControls::default());
    controls
        .emit_native_locator
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_a = make_builder_with(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(1),
        None,
        controls.clone(),
    )
    .await;
    let builder_b = make_builder_with(
        temp.path().join("builder-b").as_path(),
        transfer.clone(),
        builder_config(1),
        None,
        controls.clone(),
    )
    .await;
    let a_id = builder_a.keypair.node_id();
    let b_id = builder_b.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(a_id, builder_a.worker.clone());
    transport.register(b_id, builder_b.worker.clone());

    // 1. Plan preview through the generic adapter SPI (no Nix planner).
    let registry = Arc::new(
        InMemoryBuildAdapterRegistry::with_adapters([adapter_with_planner(controls.clone())])
            .unwrap(),
    );
    let planner = DistributedBuildPlanner::new(registry);
    let mut request = plan_request(
        "graph",
        vec![
            candidate("builder-a", a_id, 1),
            candidate("builder-b", b_id, 1),
        ],
    );
    request.trust.trusted_builder_node_ids = vec![a_id, b_id];
    let selection = planner.preview(&request).await.unwrap();
    let (plan, graph) = match selection {
        BuildPlanSelection::Distributed { plan, graph } => (*plan, *graph),
        other => panic!("expected distributed plan, got {other:?}"),
    };
    assert_eq!(plan.adapter_id, test_adapter_id());
    assert_eq!(graph.adapter_id, test_adapter_id());
    assert_eq!(graph.steps.len(), 3);
    assert_eq!(plan.targets.len(), 1);
    assert_eq!(plan.plan_hash, plan.compute_hash().unwrap());
    let repeated = planner.preview(&request).await.unwrap();
    let BuildPlanSelection::Distributed {
        plan: repeated_plan,
        ..
    } = repeated
    else {
        panic!("expected repeated distributed plan");
    };
    assert_eq!(repeated_plan.plan_hash, plan.plan_hash);

    // 2. Execute across two builders with signed leases, artifact transfer,
    // artifact presence verification and per-step outputs.
    let state_root = temp.path().join("state");
    let harness = make_coordinator_with(
        &state_root,
        transfer.clone(),
        transport.clone(),
        None,
        controls.clone(),
    );
    let id = campaign_id("agnostic-run");
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at(0))
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "{done:?}");
    assert_eq!(done.steps.len(), 3);
    for step in done.steps.values() {
        assert_eq!(step.status, BuildStepStatus::Done);
        assert_eq!(step.outputs.len(), 1);
        let evidence = &step.outputs[0];
        assert!(evidence.reference.native_locator().is_none());
        assert!(
            transfer.has_reference(&evidence.reference).await.unwrap(),
            "output content reference must be present/verifiable through the transfer port"
        );
    }
    // Both builders ran at least one step; the parent step ran on one of them
    // after its leaves, so total executed steps across both is three.
    assert!(!builder_a.executed.lock().unwrap().is_empty());
    assert!(!builder_b.executed.lock().unwrap().is_empty());
    assert_eq!(
        builder_a.executed.lock().unwrap().len() + builder_b.executed.lock().unwrap().len(),
        3
    );
    // The graph document was stored/fetched content-addressed through the
    // transfer port and the campaign state is vendor-free.
    let stored_graph = transfer
        .inner
        .fetch_graph(&graph.digest, None)
        .await
        .unwrap();
    assert_eq!(stored_graph.digest, graph.digest);
    let serialized = serde_json::to_string(&done).unwrap();
    assert!(!serialized.contains("/nix/store"));
    assert!(!serialized.contains("nix derivation"));
    let plan_json = serde_json::to_string(&plan).unwrap();
    assert!(!plan_json.contains("/nix/store"));
    assert!(!plan_json.contains("nix derivation"));
    let events = harness.events.0.lock().unwrap().clone();
    assert!(events.iter().any(|event| matches!(
        event,
        nod_domain::ports::build::BuildLifecycleEvent::CampaignCompleted { .. }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        nod_domain::ports::build::BuildLifecycleEvent::StepVerified { .. }
    )));
    let _: Arc<dyn BuildEventSinkPort> = harness.events.clone();

    // 3. Status inspection reads the persisted campaign and summary DTO.
    let status = harness
        .coordinator
        .campaign_status(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, done);
    let summary = campaign_summary(&status);
    assert_eq!(summary.campaign_id, id);
    assert_eq!(summary.phase, BuildCampaignPhase::Completed);
    assert_eq!(summary.steps_total, 3);
    assert_eq!(summary.status_counts.get("done"), Some(&3));
    assert_eq!(summary.resume_count, 0);
    assert!(summary.failure.is_none());

    // 4. Resume after a coordinator crash mid-campaign, using the same generic
    // adapter, transport and artifact transfer (no vendor hooks).
    let resume_root = temp.path().join("state-resume");
    let resume_transport = TestTransport::new();
    resume_transport.register(a_id, builder_a.worker.clone());
    resume_transport.register(b_id, builder_b.worker.clone());
    resume_transport.hold_results(true);
    let first = make_coordinator_with(
        &resume_root,
        transfer.clone(),
        resume_transport.clone(),
        None,
        controls.clone(),
    );
    let resume_id = campaign_id("agnostic-resume");
    first
        .coordinator
        .start_campaign(Some(&resume_id), &plan, &graph, false, at(10))
        .await
        .unwrap();
    let partial = first
        .coordinator
        .tick_campaign(&resume_id, &plan, &graph, at(11))
        .await
        .unwrap();
    assert_ne!(partial.phase, BuildCampaignPhase::Completed);
    assert!(partial
        .steps
        .values()
        .any(|step| step.status == BuildStepStatus::Leased));
    drop(first);
    let second = make_coordinator_with(
        &resume_root,
        transfer.clone(),
        resume_transport.clone(),
        None,
        controls.clone(),
    );
    let resumed = second
        .coordinator
        .start_campaign(Some(&resume_id), &plan, &graph, true, at(12))
        .await
        .unwrap();
    assert_eq!(resumed.resume.resume_count, 1);
    resume_transport.hold_results(false);
    assert!(resume_transport.release_held() > 0);
    let resumed_done = second
        .coordinator
        .run_campaign(&resume_id, &plan, &graph, at(13))
        .await
        .unwrap();
    assert_eq!(
        resumed_done.phase,
        BuildCampaignPhase::Completed,
        "{resumed_done:?}"
    );
    assert_eq!(resumed_done.resume.resume_count, 1);
    assert_eq!(campaign_summary(&resumed_done).resume_count, 1);
    assert!(resumed_done
        .steps
        .values()
        .all(|step| step.status == BuildStepStatus::Done));
}

#[test]
fn build_core_modules_and_manifests_contain_no_vendor_specific_logic() {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    let build_dir = workspace.join("crates/nod-domain/src/build");
    let mut entries: Vec<_> = std::fs::read_dir(&build_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    entries.sort();
    files.extend(entries);
    files.push(workspace.join("crates/nod-domain/src/ports/build.rs"));
    for name in [
        "build.rs",
        "build_campaign.rs",
        "build_placement.rs",
        "build_protocol.rs",
        "build_worker.rs",
        "gitops_build.rs",
    ] {
        files.push(workspace.join("crates/nod-application/src").join(name));
    }
    files.push(workspace.join("crates/nod-application/src/operations/build.rs"));

    let forbidden = ["nix", "std::process", "command::new", "nod_infrastructure"];
    for file in &files {
        let source = std::fs::read_to_string(file)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", file.display()));
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("split always yields a first part");
        for (line_number, line) in production.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            let lower = code.to_ascii_lowercase();
            for needle in forbidden {
                // `nix` must not match ordinary words such as `unix`
                // (for example `to_unix_secs`), but still catches Nix paths,
                // `nixos`, `nix_store_path`, etc.
                let matched = if needle == "nix" {
                    lower.match_indices(needle).any(|(index, _)| {
                        index == 0
                            || !lower[..index]
                                .chars()
                                .next_back()
                                .is_some_and(|character| character.is_ascii_alphanumeric())
                    })
                } else {
                    lower.contains(needle)
                };
                assert!(
                    !matched,
                    "{}:{} contains forbidden core/vendor reference `{needle}`: {line}",
                    file.display(),
                    line_number + 1
                );
            }
        }
        assert!(
            !source.contains("use nod_infrastructure"),
            "{} references infrastructure",
            file.display()
        );
    }
    for manifest in [
        "crates/nod-domain/Cargo.toml",
        "crates/nod-application/Cargo.toml",
    ] {
        let text = std::fs::read_to_string(workspace.join(manifest)).unwrap();
        assert!(
            !text.contains("nod-infrastructure"),
            "{manifest} must not depend on nod-infrastructure"
        );
    }
    // The test adapter identifiers and payload schema are generic, not vendor
    // names.
    let descriptor = descriptor();
    assert_eq!(descriptor.adapter_id.as_str(), "test");
    assert_eq!(
        descriptor.action_schemas[0].action_kind.as_str(),
        "test.action"
    );
    assert!(!descriptor
        .metadata
        .values()
        .any(|value| value.to_ascii_lowercase().contains("nix")));
    let graph = build_graph();
    let serialized = serde_json::to_string(&graph).unwrap();
    assert!(!serialized.contains("/nix/store"));
    assert_eq!(graph.adapter_id.as_str(), "test");
}
