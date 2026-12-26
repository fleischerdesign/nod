//! Manual/ignored release-mode benchmark suite for distributed build.
//!
//! Run with:
//! `nix develop -c cargo test --release -p nod-infrastructure --test build_benchmark -- --ignored --nocapture`
//!
//! Prints one JSON line prefixed `BUILD_BENCH` per measurement. Uses the
//! deterministic in-process non-Nix test adapter for scheduler/campaign/
//! protocol/store measurements and the real Nix CLI fixture (small checked-in
//! DAG plus generated wide shell-only DAGs) for planner/local-execution
//! measurements where Nix is available. All temp stores/processes are cleaned
//! up by dropping their temp directories.

mod build_support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use build_support::*;
use serde_json::json;

use nod_domain::artifact::ArtifactCancellation;
use nod_domain::build::descriptor::{BuildSystemId, TargetSelector, VerificationMode};
use nod_domain::build::model::{
    BuildAuthorityPolicy, BuildContentRef, BuildRequest, BuildRequestConstraints,
    BuildStepResultStatus,
};
use nod_domain::build::plan::{BuildBatchingPolicy, BuildPlan, BuildPlanLimits, BuildTrustPolicy};
use nod_domain::build::scheduler::{batch_ready_steps, ready_steps};
use nod_domain::build::state::BuildCampaignState;
use nod_domain::build::BuildGraph;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::artifact::GcRootLeasePort;
use nod_domain::ports::build::{
    BuildContentTransferPort, BuildPlannerConfig, BuildPlannerOutcome, BuildPlannerPort,
    BuildStepExecutionRequest, BuildStepExecutorPort,
};
use nod_domain::ports::store_path::StorePathDistributionPort;
use nod_domain::time::from_unix_secs;
use nod_infrastructure::artifacts::LocalNixStoreAdapter;
use nod_infrastructure::build::{
    LocalBuildArtifactTransfer, NixAdapterConfig, NixBuildExecutor, NixBuildPlanner,
};
use nod_infrastructure::store_path::runtime::RuntimeStorePath;
use nod_protocol::messages::{decode_envelope, encode_envelope, Envelope, Message};

fn print_bench(value: serde_json::Value) {
    println!("BUILD_BENCH {}", serde_json::to_string(&value).unwrap());
}

fn graph_with_steps(steps: usize) -> BuildGraph {
    if steps <= 3 {
        build_graph()
    } else {
        wide_graph(steps - 1)
    }
}

fn bench_plan(
    graph: &BuildGraph,
    ids: &[nod_domain::identity::NodeId],
    max_slots: u32,
    batching: BuildBatchingPolicy,
    max_parallel: u32,
) -> BuildPlan {
    let candidates = ids
        .iter()
        .enumerate()
        .map(|(index, node_id)| candidate(&format!("builder-{index}"), *node_id, max_slots))
        .collect();
    BuildPlan::new(
        graph.source.clone(),
        test_adapter_id(),
        "1",
        1,
        graph.digest.clone(),
        graph.targets.clone(),
        VerificationMode::TrustedBuilder,
        vec!["tag:builder".into()],
        candidates,
        BuildTrustPolicy {
            trusted_builder_node_ids: ids.to_vec(),
            ..BuildTrustPolicy::default()
        },
        BuildAuthorityPolicy {
            authority_id: nod_domain::build::descriptor::AuthorityId::parse("bench-authority")
                .unwrap(),
            scope: vec![],
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
        },
        BuildPlanLimits {
            max_parallel,
            max_retries: 0,
            step_timeout_ms: Some(60_000),
            lease_ttl_secs: 600,
            batching,
        },
        BTreeMap::new(),
    )
    .unwrap()
}

async fn run_campaign_case(
    case: &str,
    graph: BuildGraph,
    builders: usize,
    slots: u32,
    batching: BuildBatchingPolicy,
    max_parallel: u32,
    cached: bool,
) -> serde_json::Value {
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let controls = Arc::new(AdapterControls::default());
    let transport = TestTransport::new();
    let mut builder_nodes = Vec::new();
    let mut ids = Vec::new();
    for index in 0..builders {
        let builder = make_builder_with(
            temp.path().join(format!("builder-{index}")).as_path(),
            transfer.clone(),
            builder_config(slots),
            None,
            controls.clone(),
        )
        .await;
        ids.push(builder.keypair.node_id());
        transport.register(builder.keypair.node_id(), builder.worker.clone());
        // The builder worker holds its own atomic counters; keep the process
        // alive through the measured call by retaining the node.
        builder_nodes.push(builder);
    }
    let plan = bench_plan(&graph, &ids, slots, batching, max_parallel);
    if cached {
        for step in &graph.steps {
            let payload = step.action.payload.clone();
            let artifact = transfer.put_output(&payload).await;
            let presence = nod_domain::build::scheduler::CachedOutputPresence {
                output: step.outputs[0].name.clone(),
                present: true,
                canonical_digest: Some(output_digest(&payload)),
                reference: Some(BuildContentRef::Artifact(
                    nod_domain::build::model::ArtifactRef {
                        content_hash: artifact.content_hash,
                        size_bytes: artifact.size_bytes,
                        artifact_id: Some(format!("cached-{}", step.id)),
                        native_locator: None,
                        manifest_hash: None,
                        source_ticket: None,
                        signatures: Vec::new(),
                    },
                )),
                trusted: true,
                verification: Some(nod_domain::build::model::VerificationRecord::verified(
                    VerificationMode::TrustedBuilder,
                )),
            };
            transfer.set_cached(step.id.as_str(), vec![presence]);
        }
    }
    let harness = make_coordinator_with(
        &temp.path().join("state"),
        transfer.clone(),
        transport.clone(),
        None,
        controls,
    );
    let id = campaign_id("bench");
    let started = Instant::now();
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, from_unix_secs(1_700_000_000))
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(
        done.phase,
        nod_domain::build::state::BuildCampaignPhase::Completed
    );
    let calls: usize = builder_nodes
        .iter()
        .map(|builder| builder.calls.load(Ordering::SeqCst))
        .sum();
    let cache_hits: u32 = done.steps.values().map(|step| step.usage.cache_hits).sum();
    let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
    let steps = graph.steps.len();
    let value = json!({
        "case": case,
        "steps": steps,
        "builders": builders,
        "slots_per_builder": slots,
        "max_parallel": max_parallel,
        "batching_enabled": batching.enabled,
        "batching_max_steps": batching.max_steps_per_batch,
        "cached": cached,
        "elapsed_ms": elapsed_ms,
        "ms_per_step": elapsed_ms / steps as f64,
        "leases": done.leases.len(),
        "builder_executor_calls": calls,
        "cache_hits": cache_hits,
        "outputs_count": done.usage.outputs_count,
    });
    // Explicitly drop harness/builders before tempdir cleanup.
    drop(harness);
    drop(builder_nodes);
    drop(transport);
    drop(transfer);
    drop(temp);
    value
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_campaign_graph_scaling_scheduler_leases_and_cache() {
    let batching_off = BuildBatchingPolicy::default();
    for run in 0..3 {
        let value = run_campaign_case(
            &format!("small_graph_unbatched_run{run}"),
            graph_with_steps(3),
            2,
            2,
            batching_off,
            4,
            false,
        )
        .await;
        print_bench(value);
    }
    for run in 0..2 {
        let value = run_campaign_case(
            &format!("medium_graph_unbatched_run{run}"),
            graph_with_steps(65),
            2,
            4,
            batching_off,
            8,
            false,
        )
        .await;
        print_bench(value);
    }
    for run in 0..2 {
        let value = run_campaign_case(
            &format!("large_graph_unbatched_run{run}"),
            graph_with_steps(257),
            2,
            4,
            batching_off,
            8,
            false,
        )
        .await;
        print_bench(value);
    }
    for run in 0..2 {
        let value = run_campaign_case(
            &format!("large_graph_batched8_run{run}"),
            graph_with_steps(257),
            2,
            16,
            BuildBatchingPolicy {
                enabled: true,
                max_steps_per_batch: 8,
                max_total_slots: 8,
            },
            16,
            false,
        )
        .await;
        print_bench(value);
    }
    let value = run_campaign_case(
        "large_graph_cache_presence_all",
        graph_with_steps(257),
        2,
        4,
        batching_off,
        8,
        true,
    )
    .await;
    print_bench(value);
}

#[test]
#[ignore]
fn bench_pure_scheduler_graph_digest_and_plan_hash() {
    for steps in [3usize, 65, 257, 1025] {
        let graph = graph_with_steps(steps);
        let ids = vec![
            NodeKeypair::from_secret_bytes([1; 32]).node_id(),
            NodeKeypair::from_secret_bytes([2; 32]).node_id(),
        ];
        let plan = bench_plan(&graph, &ids, 16, BuildBatchingPolicy::default(), 16);
        let iterations = if steps >= 1025 { 50 } else { 200 };
        let started = Instant::now();
        let mut order_len = 0;
        for _ in 0..iterations {
            order_len = graph.deterministic_step_order().unwrap().len();
        }
        let digest_order_us = started.elapsed().as_secs_f64() * 1_000_000.0 / iterations as f64;
        assert_eq!(order_len, steps);

        let started = Instant::now();
        for _ in 0..50 {
            let digest = graph.compute_digest().unwrap();
            std::hint::black_box(digest);
        }
        let graph_digest_us = started.elapsed().as_secs_f64() * 1_000_000.0 / 50.0;

        let hash_iterations = 500;
        let started = Instant::now();
        for _ in 0..hash_iterations {
            std::hint::black_box(plan.compute_hash().unwrap());
        }
        let plan_hash_us = started.elapsed().as_secs_f64() * 1_000_000.0 / hash_iterations as f64;

        let started = Instant::now();
        for _ in 0..iterations {
            let state = BuildCampaignState::from_plan(
                campaign_id("sched-bench"),
                &plan,
                &graph,
                1,
                from_unix_secs(1_700_000_000),
            )
            .unwrap();
            std::hint::black_box(state);
        }
        let state_from_plan_us = started.elapsed().as_secs_f64() * 1_000_000.0 / iterations as f64;

        let state = BuildCampaignState::from_plan(
            campaign_id("sched-bench"),
            &plan,
            &graph,
            1,
            from_unix_secs(1_700_000_000),
        )
        .unwrap();
        let ready = ready_steps(&graph, &state).unwrap();
        assert!(!ready.is_empty());
        let started = Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(ready_steps(&graph, &state).unwrap());
        }
        let ready_steps_us = started.elapsed().as_secs_f64() * 1_000_000.0 / iterations as f64;
        let batch_policy = BuildBatchingPolicy {
            enabled: true,
            max_steps_per_batch: 8,
            max_total_slots: 8,
        };
        let started = Instant::now();
        let mut batch_count = 0;
        for _ in 0..iterations {
            let batches = batch_ready_steps(&graph, &ready, &batch_policy, |step| {
                nod_domain::build::scheduler::requirement_group_key(&test_adapter_id(), step)
            })
            .unwrap();
            batch_count = batches.len();
            std::hint::black_box(batches);
        }
        let batch_ready_us = started.elapsed().as_secs_f64() * 1_000_000.0 / iterations as f64;
        print_bench(json!({
            "case": "pure_scheduler_graph_plan",
            "steps": steps,
            "ready_steps": ready.len(),
            "batches": batch_count,
            "deterministic_order_us": digest_order_us,
            "graph_digest_us": graph_digest_us,
            "plan_hash_us": plan_hash_us,
            "state_from_plan_us": state_from_plan_us,
            "ready_steps_us": ready_steps_us,
            "batch_ready_steps_us": batch_ready_us,
        }));
    }
}

#[test]
#[ignore]
fn bench_build_graph_protocol_message_overhead() {
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let builder = NodeKeypair::from_secret_bytes([2; 32]);
    let now = from_unix_secs(1_700_000_010);
    let signed = signed_lease(
        &coord,
        &builder,
        "bench-campaign",
        "bench-lease",
        &["leaf-a"],
        1,
        1,
        1,
        90,
        from_unix_secs(1_700_000_000),
        from_unix_secs(1_700_000_060),
    );
    let mut unsigned = signed.clone();
    unsigned.signature = None;
    let sign_iterations = 2000;
    let started = Instant::now();
    for _ in 0..sign_iterations {
        let mut lease = unsigned.clone();
        lease.sign(&coord).unwrap();
        std::hint::black_box(lease);
    }
    let sign_us = started.elapsed().as_secs_f64() * 1_000_000.0 / sign_iterations as f64;
    let verify_iterations = 5000;
    let started = Instant::now();
    for _ in 0..verify_iterations {
        signed.verify(now).unwrap();
    }
    let verify_us = started.elapsed().as_secs_f64() * 1_000_000.0 / verify_iterations as f64;
    let envelope = Envelope {
        protocol_version: 1,
        message_id: "bench-lease".into(),
        correlation_id: None,
        sent_at: from_unix_secs(1_700_000_000),
        message: Message::BuildLease(Box::new(signed.clone())),
    };
    let frame = encode_envelope(&envelope).unwrap();
    let encode_iterations = 5000;
    let started = Instant::now();
    for _ in 0..encode_iterations {
        std::hint::black_box(encode_envelope(&envelope).unwrap());
    }
    let encode_us = started.elapsed().as_secs_f64() * 1_000_000.0 / encode_iterations as f64;
    let decode_iterations = 5000;
    let started = Instant::now();
    for _ in 0..decode_iterations {
        std::hint::black_box(decode_envelope(&frame).unwrap());
    }
    let decode_us = started.elapsed().as_secs_f64() * 1_000_000.0 / decode_iterations as f64;
    print_bench(json!({
        "case": "protocol_build_lease",
        "frame_bytes": frame.len(),
        "lease_sign_us": sign_us,
        "lease_verify_us": verify_us,
        "envelope_encode_us": encode_us,
        "envelope_decode_validate_us": decode_us,
    }));
}

fn deterministic_bytes(size: usize, seed: u32) -> Vec<u8> {
    let mut state = seed.max(1);
    let mut bytes = Vec::with_capacity(size);
    for _ in 0..size {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        bytes.push((state & 0xff) as u8);
    }
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_artifact_transfer_graph_blob_and_gc_root_overhead() {
    let temp = tempfile::tempdir().unwrap();
    let transfer = LocalBuildArtifactTransfer::new(temp.path().join("shared"));
    let graph = wide_graph(256);
    let started = Instant::now();
    let graph_ref = transfer.put_graph(&graph).await.unwrap();
    let graph_put_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    for _ in 0..20 {
        let fetched = transfer
            .fetch_graph(&graph.digest, Some(&graph_ref))
            .await
            .unwrap();
        assert_eq!(fetched.digest, graph.digest);
    }
    let graph_fetch_ms = started.elapsed().as_secs_f64() * 1000.0 / 20.0;
    print_bench(json!({
        "case": "artifact_graph_store_local",
        "steps": graph.steps.len(),
        "graph_bytes": graph_ref.size_bytes,
        "put_graph_ms": graph_put_ms,
        "fetch_graph_ms": graph_fetch_ms,
    }));

    for (label, size) in [("blob_64k", 64 * 1024usize), ("blob_1m", 1024 * 1024)] {
        let bytes = deterministic_bytes(size, 0x1234_5678);
        let started = Instant::now();
        let reference = transfer.put_blob(&bytes).await.unwrap();
        let put_ms = started.elapsed().as_secs_f64() * 1000.0;
        let iterations = if size >= 1024 * 1024 { 20 } else { 50 };
        let started = Instant::now();
        for _ in 0..iterations {
            let read = transfer
                .materialize_reference(&BuildContentRef::Artifact(reference.clone()))
                .await
                .unwrap();
            assert_eq!(read, size as u64);
        }
        let fetch_ms = started.elapsed().as_secs_f64() * 1000.0 / iterations as f64;
        print_bench(json!({
            "case": label,
            "bytes": size,
            "put_blob_ms": put_ms,
            "fetch_verify_ms": fetch_ms,
            "fetch_verify_mib_s": (size as f64 / (1024.0 * 1024.0)) / (fetch_ms / 1000.0),
        }));
    }

    // In-memory / synthetic GC-root lease overhead through the domain port.
    let temp_roots = tempfile::tempdir().unwrap();
    let wrapper = TestTransfer::new(temp_roots.path());
    let paths: Vec<String> = (0..8)
        .map(|index| store_locator(&format!("bench-root-{index}")))
        .collect();
    let started = Instant::now();
    for _ in 0..200 {
        let lease = wrapper
            .acquire_gc_roots("bench-inmem-lease", &paths)
            .await
            .unwrap();
        wrapper.release_gc_roots(&lease).await.unwrap();
    }
    let wrapper_cycle_us = started.elapsed().as_secs_f64() * 1_000_000.0 / 200.0;
    print_bench(json!({
        "case": "gc_root_port_synthetic_inmemory",
        "paths": paths.len(),
        "acquire_release_us": wrapper_cycle_us,
    }));

    // Real Nix GC-root lease acquire/release via the local Nix store adapter
    // (uses nix-store CLI processes; skipped if nix-store is unavailable).
    let nix_store_ok = Command::new("nix-store")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !nix_store_ok {
        print_bench(json!({
            "case": "gc_root_nix_store_cli",
            "skipped": "nix-store CLI not available",
        }));
        return;
    }
    let temp_nix = tempfile::tempdir().unwrap();
    let store_root = temp_nix.path().join("store");
    std::fs::create_dir_all(&store_root).unwrap();
    let anchor_file = temp_nix.path().join("anchor");
    std::fs::write(&anchor_file, b"nod-build-benchmark-anchor\n").unwrap();
    let output = Command::new("nix-store")
        .args(["--store", &store_root.display().to_string(), "--add"])
        .arg(&anchor_file)
        .output();
    let Ok(output) = output else {
        print_bench(json!({"case": "gc_root_nix_store_cli", "skipped": "nix-store add failed"}));
        return;
    };
    if !output.status.success() {
        print_bench(json!({
            "case": "gc_root_nix_store_cli",
            "skipped": String::from_utf8_lossy(&output.stderr).trim(),
        }));
        return;
    }
    let store_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let adapter = Arc::new(LocalNixStoreAdapter::new(
        Some(store_root),
        temp_nix.path().join("gcroots"),
    ));
    let nix_transfer =
        LocalBuildArtifactTransfer::new(temp_nix.path().join("shared")).with_nix_store(adapter);
    let cycles = 5u32;
    let started = Instant::now();
    for _ in 0..cycles {
        let lease = nix_transfer
            .acquire_gc_roots("bench-nix-lease", std::slice::from_ref(&store_path))
            .await
            .unwrap();
        nix_transfer.release_gc_roots(&lease).await.unwrap();
    }
    let cycle_ms = started.elapsed().as_secs_f64() * 1000.0 / cycles as f64;
    print_bench(json!({
        "case": "gc_root_nix_store_cli",
        "store_path": store_path,
        "cycles": cycles,
        "acquire_release_ms": cycle_ms,
    }));
}

fn store_root_config(config: &NixAdapterConfig) -> PathBuf {
    config
        .store_root
        .clone()
        .unwrap_or_else(|| PathBuf::from("/nix/store"))
}

fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("distributed-build")
}

fn write_wide_nix_fixture(dir: &Path, leaves: usize) {
    std::fs::create_dir_all(dir).unwrap();
    let template = r#"{
  description = "nod D4 distributed build benchmark fixture";
  outputs = { self }:
  let
    mkLeaf = i: builtins.derivation {
      name = "bench-leaf-${toString i}";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" "echo ${toString i} > $out" ];
    };
    leaves = builtins.genList mkLeaf __LEAVES__;
    root = builtins.derivation {
      name = "bench-root";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" ''
        cat ${builtins.concatStringsSep " " (map (drv: "${drv}") leaves)} > $out
      '' ];
    };
  in {
    packages.x86_64-linux = { inherit root; };
    inherit root;
  };
}
"#;
    std::fs::write(
        dir.join("flake.nix"),
        template.replace("__LEAVES__", &leaves.to_string()),
    )
    .unwrap();
}

async fn nix_plan_case(case: &str, source: &Path, target: &str, expected_steps: usize) {
    for run in 0..2 {
        let temp = tempfile::tempdir().unwrap();
        let store_root = temp.path().join("store");
        std::fs::create_dir_all(&store_root).unwrap();
        let config =
            NixAdapterConfig::new(temp.path().join("gcroots")).with_store_root(Some(store_root));
        let planner = NixBuildPlanner::new(Arc::new(config));
        let request = BuildRequest {
            adapter_id: BuildSystemId::parse("nix").unwrap(),
            source: nod_domain::build::model::SourcePin::pinned(
                "bench",
                None,
                Some(format!("path:{}", source.display())),
            )
            .unwrap(),
            targets: vec![TargetSelector::parse(target).unwrap()],
            verification: Some(VerificationMode::TrustedBuilder),
            constraints: BuildRequestConstraints::default(),
            authority: None,
            campaign_id: None,
            metadata: BTreeMap::new(),
        };
        let started = Instant::now();
        let outcome = planner
            .plan(&request, &BuildPlannerConfig::empty())
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let steps = match outcome {
            BuildPlannerOutcome::Distributable(graph) => graph.steps.len(),
            other => panic!("expected distributable Nix graph for {case}, got {other:?}"),
        };
        assert_eq!(steps, expected_steps, "{case} graph step count");
        print_bench(json!({
            "case": case,
            "run": run,
            "step_count": steps,
            "elapsed_ms": elapsed_ms,
        }));
        drop(planner);
        drop(temp);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_real_nix_planner_and_local_step_execution() {
    if !nix_available() {
        print_bench(json!({
            "case": "real_nix_planner_executor",
            "skipped": "nix CLI not available",
        }));
        return;
    }
    let fixture = fixture_path();
    nix_plan_case("nix_planner_fixture_graph", &fixture, "graph", 3).await;
    for leaves in [64usize, 256] {
        let temp = tempfile::tempdir().unwrap();
        let fixture_dir = temp.path().join("fixture");
        write_wide_nix_fixture(&fixture_dir, leaves);
        nix_plan_case(
            &format!("nix_planner_wide_w{leaves}"),
            &fixture_dir,
            "root",
            leaves + 1,
        )
        .await;
    }

    // Real local step execution (single small derivation) via the Nix adapter.
    let temp = tempfile::tempdir().unwrap();
    let store_root = temp.path().join("store");
    std::fs::create_dir_all(&store_root).unwrap();
    let config =
        NixAdapterConfig::new(temp.path().join("gcroots")).with_store_root(Some(store_root));
    let store = Arc::new(LocalNixStoreAdapter::new(
        config.store_root.clone(),
        config.gc_roots_dir.clone(),
    ));
    let planner = NixBuildPlanner::new(Arc::new(config.clone()));
    let request = BuildRequest {
        adapter_id: BuildSystemId::parse("nix").unwrap(),
        source: nod_domain::build::model::SourcePin::pinned(
            "bench",
            None,
            Some(format!("path:{}", fixture.display())),
        )
        .unwrap(),
        targets: vec![TargetSelector::parse("leaf").unwrap()],
        verification: Some(VerificationMode::TrustedBuilder),
        constraints: BuildRequestConstraints::default(),
        authority: None,
        campaign_id: None,
        metadata: BTreeMap::new(),
    };
    let BuildPlannerOutcome::Distributable(graph) = planner
        .plan(&request, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    else {
        panic!("expected leaf Nix graph");
    };
    let plan = BuildPlan::new(
        graph.source.clone(),
        graph.adapter_id.clone(),
        graph.adapter_version.clone(),
        graph.descriptor_schema_version,
        graph.digest.clone(),
        graph.targets.clone(),
        VerificationMode::TrustedBuilder,
        Vec::new(),
        Vec::new(),
        BuildTrustPolicy::default(),
        BuildAuthorityPolicy {
            authority_id: nod_domain::build::descriptor::AuthorityId::parse("bench-authority")
                .unwrap(),
            scope: Vec::new(),
            tenant: None,
            trust_domain: None,
        },
        BuildPlanLimits::default(),
        BTreeMap::new(),
    )
    .unwrap();
    let key = Arc::new(NodeKeypair::from_secret_bytes([7; 32]));
    let mut store_config = NodeConfig::default();
    store_config.state.root = temp.path().join("state");
    store_config.store.nix_store_root = Some(store_root_config(&config));
    store_config.store.serve.enabled = true;
    store_config.store.serve.temp_dir = Some(temp.path().join("store-tmp"));
    store_config.identity.node_id = Some(key.node_id().to_hex());
    let runtime = RuntimeStorePath::start(&store_config, Some(key.clone()), None, None)
        .await
        .unwrap();
    let distribution: Arc<dyn StorePathDistributionPort> = runtime.service();
    let executor = NixBuildExecutor::new(
        Arc::new(config),
        store.clone(),
        distribution.clone(),
        key.clone(),
    );
    let step = graph.steps[0].clone();
    let execution = BuildStepExecutionRequest {
        step: step.clone(),
        graph_digest: plan.graph_digest.clone(),
        plan_hash: Some(plan.plan_hash.clone()),
        campaign_id: None,
        source: plan.source.clone(),
        adapter_id: BuildSystemId::parse("nix").unwrap(),
        verification: VerificationMode::TrustedBuilder,
        builder_node_id: key.node_id(),
        lease: None,
        attempt: 1,
        timeout_ms: Some(120_000),
        cancellation: ArtifactCancellation::new(),
        config: BuildPlannerConfig::empty(),
        input_artifacts: Vec::new(),
    };
    let started = Instant::now();
    let result = executor.execute(&execution).await.unwrap();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(result.status, BuildStepResultStatus::Succeeded);
    let mut output_bytes = 0u64;
    for evidence in &result.outputs {
        if let Some(reference) = evidence.reference.as_store_closure() {
            output_bytes = output_bytes.saturating_add(
                distribution
                    .closure_summary(&reference.root)
                    .await
                    .unwrap()
                    .total_nar_bytes,
            );
        }
    }
    let gc_roots = result.gc_root_leases.len();
    for lease in &result.gc_root_leases {
        store.release_gc_root_lease(lease).await.unwrap();
    }
    print_bench(json!({
        "case": "nix_local_step_execution_leaf",
        "step": step.id.as_str(),
        "elapsed_ms": elapsed_ms,
        "output_bytes": output_bytes,
        "gc_root_leases": gc_roots,
    }));
    drop(plan);
    drop(graph);
    drop(store);
    drop(planner);
    drop(temp);
}
