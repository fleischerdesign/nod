//! D1 integration tests: real Nix graph extraction/classification, local
//! step execution, artifact/GC-root lifecycle, verifier modes and the
//! second/custom adapter SPI proof.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nod_application::build::{
    BuildPlanSelection, DistributedBuildPlanRequest, DistributedBuildPlanner,
    InMemoryBuildAdapterRegistry,
};
use nod_application::store_path::StoreDistributionService;
use nod_domain::artifact::{ArtifactCancellation, ArtifactHash};
use nod_domain::build::descriptor::{
    ActionKind, ActionSchema, AuthorityId, BuildRebuildSupport, BuildRequirements, BuildSystemId,
    CandidateId, FeatureLabel, IsolationPolicy, NetworkPolicy, OutputName, PlatformLabel,
    RebuildVerifiability, VerificationMode,
};
use nod_domain::build::model::{
    ActionEnvelope, ArtifactRef, BuildAuthorityPolicy, BuildContentRef, BuildGraph,
    BuildOutputEvidence, BuildOutputSpec, BuildProvenance, BuildStep, BuildStepResult,
    BuildStepResultStatus, BuildUsage, CanonicalDigest, OutputRef, SourcePin, VerificationRecord,
};
use nod_domain::build::plan::{BuildPlanLimits, BuildTrustPolicy};
use nod_domain::build::scheduler::{evaluate_cached_outputs, CacheDecision};
use nod_domain::build::verify::CanonicalOutputDigest;
use nod_domain::build::{BuildError, BuildSystemDescriptor};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::artifact::GcRootLeasePort;
use nod_domain::ports::build::{
    BuildAdapterRegistryPort, BuildCanonicalDigestRequest, BuildContentTransferPort,
    BuildInputArtifactMaterialization, BuildPlannerConfig, BuildPlannerOutcome, BuildPlannerPort,
    BuildStepExecutionRequest, BuildStepExecutorPort, BuildStepVerifierPort, BuildSystemAdapter,
    BuildVerificationOutcome, BuildVerificationRequest,
};
use nod_domain::ports::store_path::StorePathDistributionPort;
use nod_infrastructure::build::LocalNixStoreAdapter;
use nod_infrastructure::build::{
    parse_nix_action_payload, LocalBuildArtifactTransfer, NixAdapterConfig, NixBuildAdapter,
    NixBuildExecutor, NixBuildPlanner, NixBuildVerifier, NIX_REBUILD_OPT_IN_SETTING,
};
use nod_infrastructure::store_path::runtime::RuntimeStorePath;

fn fixture_path() -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("distributed-build")
        .to_string_lossy()
        .to_string()
}

fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn temp_store_config(temp: &tempfile::TempDir) -> NixAdapterConfig {
    let store_root = temp.path().join("store");
    std::fs::create_dir_all(&store_root).unwrap();
    NixAdapterConfig::new(temp.path().join("gcroots")).with_store_root(Some(store_root))
}

fn build_request(target: &str) -> nod_domain::build::BuildRequest {
    nod_domain::build::BuildRequest {
        adapter_id: BuildSystemId::parse("nix").unwrap(),
        source: SourcePin::pinned("fixture", None, Some(format!("path:{}", fixture_path())))
            .unwrap(),
        targets: vec![nod_domain::build::TargetSelector::parse(target).unwrap()],
        verification: None,
        constraints: nod_domain::build::BuildRequestConstraints::default(),
        authority: None,
        campaign_id: None,
        metadata: BTreeMap::new(),
    }
}

fn candidate(id: &str, features: &[&str]) -> nod_domain::build::BuildCandidate {
    nod_domain::build::BuildCandidate {
        candidate_id: CandidateId::parse(id).unwrap(),
        node_id: None,
        local: true,
        kind: Some("local".into()),
        selector: Some("local".into()),
        adapters: vec![BuildSystemId::parse("nix").unwrap()],
        platforms: vec![PlatformLabel::parse("x86_64-linux").unwrap()],
        features: features
            .iter()
            .map(|feature| FeatureLabel::parse(feature).unwrap())
            .collect(),
        verification_modes: vec![
            VerificationMode::TrustedBuilder,
            VerificationMode::ContentAddressed,
            VerificationMode::RebuildVerify,
        ],
        isolation: vec![IsolationPolicy::Sandboxed],
        network_policies: vec![NetworkPolicy::None, NetworkPolicy::FixedOutput],
        max_slots: 1,
        metadata: BTreeMap::new(),
    }
}

fn plan_request(
    target: &str,
    mode: nod_domain::build::DistributedBuildMode,
) -> DistributedBuildPlanRequest {
    DistributedBuildPlanRequest {
        request: build_request(target),
        mode,
        verification: VerificationMode::TrustedBuilder,
        planner_config: BuildPlannerConfig::empty(),
        pool_selectors: vec!["local".into()],
        candidates: vec![candidate("local", &["big-parallel", "kvm"])],
        trust: BuildTrustPolicy::default(),
        authority: BuildAuthorityPolicy {
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            scope: Vec::new(),
            tenant: None,
            trust_domain: None,
        },
        limits: BuildPlanLimits::default(),
        metadata: BTreeMap::new(),
    }
}

fn all_output_paths(graph: &BuildGraph) -> Vec<String> {
    let mut paths = Vec::new();
    for step in &graph.steps {
        let payload = parse_nix_action_payload(step).unwrap();
        for output in payload.outputs {
            paths.push(output.path);
        }
    }
    paths
}

#[tokio::test]
async fn nix_planner_extracts_graph_multi_output_fod_features_and_never_builds() {
    if !nix_available() {
        // Match the existing artifact integration pattern: skip when this
        // environment has no nix CLI on PATH. The default Nix package builds
        // only the release binary (doCheck=false); host/CI runs execute these
        // tests.
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let config = temp_store_config(&temp);
    let planner = NixBuildPlanner::new(Arc::new(config.clone()));
    let store = LocalNixStoreAdapter::new(config.store_root.clone(), config.gc_roots_dir.clone());

    // Normal DAG: graph -> parent -> leaf, no output builds during planning.
    let request = build_request("graph");
    let outcome = planner
        .plan(&request, &BuildPlannerConfig::empty())
        .await
        .unwrap();
    let graph = match outcome {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected distributable graph, got {other:?}"),
    };
    graph.validate().unwrap();
    assert_eq!(graph.steps.len(), 3);
    assert_eq!(graph.adapter_id.as_str(), "nix");
    assert!(graph.digest.as_str().starts_with("sha256:"));
    assert_eq!(
        graph
            .deterministic_step_order()
            .unwrap()
            .iter()
            .map(nod_domain::build::StepId::as_str)
            .count(),
        3
    );
    // Parent depends on leaf and graph depends on parent.
    let parent = graph
        .steps
        .iter()
        .find(|step| {
            parse_nix_action_payload(step)
                .map(|payload| payload.derivation_name == "d1-parent")
                .unwrap_or(false)
        })
        .unwrap();
    let leaf = graph
        .steps
        .iter()
        .find(|step| {
            parse_nix_action_payload(step)
                .map(|payload| payload.derivation_name == "d1-leaf")
                .unwrap_or(false)
        })
        .unwrap();
    assert_eq!(parent.depends_on, vec![leaf.id.clone()]);
    assert_eq!(parent.requirements.features.len(), 0);
    assert_eq!(parent.outputs.len(), 1);
    // .drv metadata was instantiated, but none of the outputs were built.
    for step in &graph.steps {
        let payload = parse_nix_action_payload(step).unwrap();
        assert!(
            store.has_store_path(&payload.drv_path).await.unwrap(),
            "planner must materialize derivation metadata without building"
        );
    }
    for path in all_output_paths(&graph) {
        assert!(
            !store.has_store_path(&path).await.unwrap(),
            "planning must not build output {path}"
        );
    }
    // Determinism: planning again yields the same graph digest.
    let again = planner
        .plan(&request, &BuildPlannerConfig::empty())
        .await
        .unwrap();
    let BuildPlannerOutcome::Distributable(again) = again else {
        panic!("expected distributable")
    };
    assert_eq!(again.digest, graph.digest);

    // Multi-output derivation exposes both outputs and dependent dev edge.
    let multi_request = build_request("multi");
    let multi_graph = match planner
        .plan(&multi_request, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected multi distributable, got {other:?}"),
    };
    assert_eq!(multi_graph.steps.len(), 1);
    let outputs: Vec<&str> = multi_graph.steps[0]
        .outputs
        .iter()
        .map(|output| output.name.as_str())
        .collect();
    assert_eq!(outputs, vec!["dev", "out"]);
    assert_eq!(multi_graph.targets.len(), 2);
    let dev_request = build_request("multiDevParent");
    let dev_graph = match planner
        .plan(&dev_request, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected multi dev graph, got {other:?}"),
    };
    assert_eq!(dev_graph.steps.len(), 2);
    let dev_parent = dev_graph
        .steps
        .iter()
        .find(|step| {
            parse_nix_action_payload(step)
                .map(|payload| payload.derivation_name == "d1-multi-dev-parent")
                .unwrap_or(false)
        })
        .unwrap();
    assert!(dev_parent.inputs.iter().any(|input| matches!(
        input,
        nod_domain::build::BuildInput::StepOutput { output, .. } if output.as_str() == "dev"
    )));

    // Required features become open feature requirements.
    let feat_request = build_request("feat");
    let feat_graph = match planner
        .plan(&feat_request, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected feat graph, got {other:?}"),
    };
    assert_eq!(
        feat_graph.steps[0]
            .requirements
            .features
            .iter()
            .map(FeatureLabel::as_str)
            .collect::<Vec<_>>(),
        vec!["big-parallel", "kvm"]
    );

    // Fixed-output derivation requires explicit policy and has content identity.
    let mut fod_request = build_request("fod");
    assert!(matches!(
        planner
            .plan(&fod_request, &BuildPlannerConfig::empty())
            .await
            .unwrap(),
        BuildPlannerOutcome::NotDistributable { .. }
    ));
    fod_request.constraints.allow_fixed_output = true;
    let fod_graph = match planner
        .plan(&fod_request, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected FOD graph, got {other:?}"),
    };
    assert_eq!(
        fod_graph.steps[0].requirements.network,
        NetworkPolicy::FixedOutput
    );
    assert_eq!(
        fod_graph.steps[0].requirements.rebuild_verifiability,
        RebuildVerifiability::ContentAddressed
    );
    let expected = fod_graph.steps[0].outputs[0]
        .expected_identity
        .as_ref()
        .unwrap();
    assert_eq!(expected.algorithm(), "sha256");
    assert_eq!(expected.value().len(), 64);
    assert_eq!(
        fod_graph.steps[0].outputs[0]
            .verification_hints
            .get("content_mode")
            .map(String::as_str),
        Some("flat")
    );

    // Explicit opt-in metadata marks a normal step rebuild-comparable; default
    // never infers determinism from derivation JSON.
    let leaf_request = build_request("leaf");
    let leaf_default = match planner
        .plan(&leaf_request, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected leaf graph, got {other:?}"),
    };
    assert_eq!(
        leaf_default.steps[0].requirements.rebuild_verifiability,
        RebuildVerifiability::NotSupported
    );
    let opt_in = BuildPlannerConfig::empty().with_setting(NIX_REBUILD_OPT_IN_SETTING, "d1-leaf");
    let leaf_opt_in = match planner.plan(&leaf_request, &opt_in).await.unwrap() {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected leaf opt-in graph, got {other:?}"),
    };
    assert_eq!(
        leaf_opt_in.steps[0].requirements.rebuild_verifiability,
        RebuildVerifiability::Comparable
    );

    // IFD, impure derivations, CA derivations and explicit impure requests are
    // classified before any output build.
    let ifd_request = build_request("ifd");
    let outcome = planner
        .plan(&ifd_request, &BuildPlannerConfig::empty())
        .await
        .unwrap();
    match outcome {
        BuildPlannerOutcome::NotDistributable { reason, .. } => {
            assert!(reason.contains("import-from-derivation"), "got {reason}")
        }
        other => panic!("expected IFD not distributable, got {other:?}"),
    }
    // A prior default evaluation can populate the Nix eval cache; the planner
    // still detects IFD because eval-cache=false is always passed.
    let fixture = fixture_path();
    let store_root = config.store_root.as_ref().unwrap().display().to_string();
    let warm = Command::new("nix")
        .args([
            "derivation",
            "show",
            "-r",
            "--store",
            &store_root,
            &format!("path:{fixture}#ifd"),
        ])
        .output()
        .unwrap();
    assert!(
        warm.status.success(),
        "default IFD-capable evaluation should succeed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let outcome = planner
        .plan(&ifd_request, &BuildPlannerConfig::empty())
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        BuildPlannerOutcome::NotDistributable { .. }
    ));

    let impure_request = build_request("impureDrv");
    let outcome = planner
        .plan(&impure_request, &BuildPlannerConfig::empty())
        .await
        .unwrap();
    match outcome {
        BuildPlannerOutcome::NotDistributable { reason, .. } => {
            assert!(reason.contains("impure"), "got {reason}")
        }
        other => panic!("expected impure not distributable, got {other:?}"),
    }

    let ca_request = build_request("ca");
    let error = planner
        .plan(&ca_request, &BuildPlannerConfig::empty())
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Build(BuildError::AdapterUnsupported(_))),
        "expected typed CA rejection, got {error:?}"
    );

    let mut explicit_impure = build_request("leaf");
    explicit_impure.constraints.allow_impure_evaluation = true;
    let outcome = planner
        .plan(&explicit_impure, &BuildPlannerConfig::empty())
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        BuildPlannerOutcome::NotDistributable { .. }
    ));

    // `getEnv` under pure evaluation yields an empty value and no error; the
    // graph is deterministic for that pure value (documented limitation).
    let impure_env = build_request("impureEnv");
    let graph = match planner
        .plan(&impure_env, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    {
        BuildPlannerOutcome::Distributable(graph) => *graph,
        other => panic!("expected pure getEnv graph, got {other:?}"),
    };
    assert_eq!(graph.steps.len(), 1);
    assert_eq!(
        parse_nix_action_payload(&graph.steps[0])
            .unwrap()
            .derivation_name,
        "d1-impure-env"
    );
}

async fn build_store_distribution(
    temp: &tempfile::TempDir,
    key: &Arc<NodeKeypair>,
) -> Arc<StoreDistributionService> {
    std::fs::create_dir_all(temp.path().join("store")).unwrap();
    let mut config = NodeConfig::default();
    config.state.root = temp.path().join("state");
    config.store.nix_store_root = Some(temp.path().join("store"));
    config.store.serve.enabled = true;
    config.store.serve.temp_dir = Some(temp.path().join("store-tmp"));
    config.capabilities.enabled = vec![
        nod_domain::capability::NodeCapabilityId::parse("store.serve").unwrap(),
        nod_domain::capability::NodeCapabilityId::parse("store.pull").unwrap(),
    ];
    config.identity.node_id = Some(key.node_id().to_hex());
    config.transport.iroh.enabled = true;
    let runtime = RuntimeStorePath::start(&config, Some(key.clone()), None, None)
        .await
        .unwrap();
    runtime.service()
}

fn execution_request(
    plan: &nod_domain::build::BuildPlan,
    step: &BuildStep,
    key: &NodeKeypair,
    verification: VerificationMode,
) -> BuildStepExecutionRequest {
    BuildStepExecutionRequest {
        step: step.clone(),
        graph_digest: plan.graph_digest.clone(),
        plan_hash: Some(plan.plan_hash.clone()),
        campaign_id: None,
        source: plan.source.clone(),
        adapter_id: BuildSystemId::parse("nix").unwrap(),
        verification,
        builder_node_id: key.node_id(),
        lease: None,
        attempt: 1,
        timeout_ms: Some(120_000),
        cancellation: ArtifactCancellation::new(),
        config: BuildPlannerConfig::empty(),
        input_artifacts: Vec::new(),
    }
}

#[tokio::test]
async fn nix_local_executor_builds_exports_verifies_and_releases_gc_roots() {
    if !nix_available() {
        // Match the existing artifact integration pattern: skip when this
        // environment has no nix CLI on PATH. The default Nix package builds
        // only the release binary (doCheck=false); host/CI runs execute these
        // tests.
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let config = temp_store_config(&temp);
    let key = Arc::new(NodeKeypair::from_secret_bytes([7; 32]));
    let distribution_service = build_store_distribution(&temp, &key).await;
    let distribution: Arc<dyn StorePathDistributionPort> = distribution_service.clone();
    let store = Arc::new(LocalNixStoreAdapter::new(
        config.store_root.clone(),
        config.gc_roots_dir.clone(),
    ));
    let adapter =
        NixBuildAdapter::new(config.clone()).with_execution(distribution.clone(), key.clone());
    let registry = Arc::new(
        InMemoryBuildAdapterRegistry::with_adapters([
            Arc::new(adapter) as Arc<dyn BuildSystemAdapter>
        ])
        .unwrap(),
    );
    let planner = DistributedBuildPlanner::new(registry);
    let request = plan_request("graph", nod_domain::build::DistributedBuildMode::Required);
    let selection = planner.plan(&request).await.unwrap();
    let BuildPlanSelection::Distributed { plan, graph } = selection else {
        panic!("expected distributed plan");
    };
    let order = graph.deterministic_step_order().unwrap();
    let executor = NixBuildExecutor::new(
        Arc::new(config.clone()),
        store.clone(),
        distribution.clone(),
        key.clone(),
    );
    let verifier = NixBuildVerifier::new(store.clone());
    let mut results = Vec::new();
    let mut leases = Vec::new();
    for id in &order {
        let step = graph.step(id).unwrap();
        let result = executor
            .execute(&execution_request(
                &plan,
                step,
                &key,
                VerificationMode::TrustedBuilder,
            ))
            .await
            .unwrap();
        assert_eq!(result.status, BuildStepResultStatus::Succeeded);
        result.validate().unwrap();
        result.verify_signature().unwrap();
        assert_eq!(result.outputs.len(), step.outputs.len());
        for evidence in &result.outputs {
            evidence.validate().unwrap();
            evidence.verify_signature().unwrap();
            let reference = evidence
                .reference
                .as_store_closure()
                .expect("store closure output");
            assert!(store.has_store_path(&reference.root).await.unwrap());
            let summary = distribution.closure_summary(&reference.root).await.unwrap();
            assert_eq!(summary.closure_digest, reference.closure_digest);
        }
        assert_eq!(result.gc_root_leases.len(), 1);
        let lease = result.gc_root_leases[0].clone();
        assert!(store.has_gc_root_lease(&lease).await.unwrap());
        leases.push(lease);
        results.push(result);
    }
    // Outputs prove dependency ordering: graph read parent which read leaf.
    let leaf_result = results
        .iter()
        .find(|result| {
            graph
                .step(&result.step_id)
                .and_then(|step| parse_nix_action_payload(step).ok())
                .is_some_and(|payload| payload.derivation_name == "d1-leaf")
        })
        .unwrap();
    let graph_result = results
        .iter()
        .find(|result| {
            graph
                .step(&result.step_id)
                .and_then(|step| parse_nix_action_payload(step).ok())
                .is_some_and(|payload| payload.derivation_name == "d1-graph")
        })
        .unwrap();
    let graph_path = graph_result.outputs[0].reference.native_locator().unwrap();
    let graph_actual = config
        .store_root
        .as_ref()
        .unwrap()
        .join(graph_path.trim_start_matches('/'));
    let content = std::fs::read_to_string(graph_actual).unwrap();
    assert_eq!(content.trim_end(), "leaf-payload|parent|graph");

    // TrustedBuilder verifier checks signatures/provenance/paths/digests.
    let graph_step = graph.step(&graph_result.step_id).unwrap().clone();
    let outcome = verifier
        .verify(&BuildVerificationRequest {
            step: graph_step.clone(),
            graph_digest: plan.graph_digest.clone(),
            verification: VerificationMode::TrustedBuilder,
            result: graph_result.clone(),
            config: BuildPlannerConfig::empty(),
        })
        .await
        .unwrap();
    assert!(outcome.verified);
    assert_eq!(outcome.digests.len(), 1);
    assert_eq!(
        outcome.digests[0].digest,
        graph_result.outputs[0].canonical_digest
    );

    // Tampered evidence digest (re-signed) is rejected as output corruption.
    let mut tampered = graph_result.clone();
    tampered.outputs[0].canonical_digest = CanonicalDigest::sha256_hex(&"f".repeat(64)).unwrap();
    tampered.outputs[0].sign(&key).unwrap();
    tampered.sign(&key).unwrap();
    let error = verifier
        .verify(&BuildVerificationRequest {
            step: graph_step.clone(),
            graph_digest: plan.graph_digest.clone(),
            verification: VerificationMode::TrustedBuilder,
            result: tampered,
            config: BuildPlannerConfig::empty(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::OutputCorrupt(_))
            | NodError::Build(BuildError::VerificationFailed(_))
    ));

    // Missing input path fails typed before any build side effect.
    let mut missing_input_step = graph.step(&leaf_result.step_id).unwrap().clone();
    let mut payload = parse_nix_action_payload(&missing_input_step).unwrap();
    payload.input_output_paths = vec!["/nix/store/00000000000000000000000000000000-missing".into()];
    missing_input_step.action = ActionEnvelope::new(
        BuildSystemId::parse("nix").unwrap(),
        ActionKind::parse("nix.derivation").unwrap(),
        1,
        nod_domain::build::model::canonical_build_json(&payload).unwrap(),
    )
    .unwrap();
    let error = executor
        .execute(&execution_request(
            &plan,
            &missing_input_step,
            &key,
            VerificationMode::TrustedBuilder,
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::InputUnavailable(_))
    ));

    // Missing artifact materialization without a source fails typed pre-build.
    let mut missing_artifact_request = execution_request(
        &plan,
        leaf_result_step(&graph, leaf_result),
        &key,
        VerificationMode::TrustedBuilder,
    );
    missing_artifact_request.input_artifacts = vec![BuildInputArtifactMaterialization {
        reference: BuildContentRef::Artifact(ArtifactRef {
            content_hash: ArtifactHash::of_bytes(b"absent-artifact"),
            size_bytes: 14,
            artifact_id: Some("absent-artifact".into()),
            native_locator: Some("/nix/store/00000000000000000000000000000000-absent".into()),
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        }),
        manifest: None,
        manifest_hash: None,
        source: None,
    }];
    let error = executor
        .execute(&missing_artifact_request)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::InputUnavailable(_))
    ));

    // Unsupported action schema is refused before side effects.
    let mut bad_schema = leaf_result_step(&graph, leaf_result).clone();
    bad_schema.action.schema_version = 2;
    let error = executor
        .execute(&execution_request(
            &plan,
            &bad_schema,
            &key,
            VerificationMode::TrustedBuilder,
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::AdapterUnsupported(_))
    ));

    // Release all GC roots; release is idempotent and roots disappear.
    for lease in &leases {
        assert!(store.has_gc_root_lease(lease).await.unwrap());
        store.release_gc_root_lease(lease).await.unwrap();
        assert!(!store.has_gc_root_lease(lease).await.unwrap());
        store.release_gc_root_lease(lease).await.unwrap();
    }
}

fn leaf_result_step<'a>(graph: &'a BuildGraph, result: &BuildStepResult) -> &'a BuildStep {
    graph.step(&result.step_id).unwrap()
}

#[tokio::test]
async fn nix_verifier_content_addressed_rebuild_and_metadata_driven_eligibility() {
    if !nix_available() {
        // Match the existing artifact integration pattern: skip when this
        // environment has no nix CLI on PATH. The default Nix package builds
        // only the release binary (doCheck=false); host/CI runs execute these
        // tests.
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let config = temp_store_config(&temp);
    let key = Arc::new(NodeKeypair::from_secret_bytes([8; 32]));
    let distribution_service = build_store_distribution(&temp, &key).await;
    let distribution: Arc<dyn StorePathDistributionPort> = distribution_service.clone();
    let store = Arc::new(LocalNixStoreAdapter::new(
        config.store_root.clone(),
        config.gc_roots_dir.clone(),
    ));
    let adapter =
        NixBuildAdapter::new(config.clone()).with_execution(distribution.clone(), key.clone());
    let registry = Arc::new(
        InMemoryBuildAdapterRegistry::with_adapters([
            Arc::new(adapter) as Arc<dyn BuildSystemAdapter>
        ])
        .unwrap(),
    );
    let planner = DistributedBuildPlanner::new(registry);
    let executor = NixBuildExecutor::new(
        Arc::new(config.clone()),
        store.clone(),
        distribution.clone(),
        key.clone(),
    );
    let verifier = NixBuildVerifier::new(store.clone());

    // ContentAddressed FOD: expected identity verified locally and by verifier.
    let mut fod_request = plan_request("fod", nod_domain::build::DistributedBuildMode::Required);
    fod_request.request.constraints.allow_fixed_output = true;
    fod_request.verification = VerificationMode::ContentAddressed;
    let selection = planner.plan(&fod_request).await.unwrap();
    let BuildPlanSelection::Distributed { plan, graph } = selection else {
        panic!("expected FOD distributed plan");
    };
    let step = graph.steps[0].clone();
    let result = executor
        .execute(&execution_request(
            &plan,
            &step,
            &key,
            VerificationMode::ContentAddressed,
        ))
        .await
        .unwrap();
    assert_eq!(result.status, BuildStepResultStatus::Succeeded);
    assert_eq!(result.outputs.len(), 1);
    let outcome = verifier
        .verify(&BuildVerificationRequest {
            step: step.clone(),
            graph_digest: plan.graph_digest.clone(),
            verification: VerificationMode::ContentAddressed,
            result: result.clone(),
            config: BuildPlannerConfig::empty(),
        })
        .await
        .unwrap();
    assert!(outcome.verified);
    let lease = result.gc_root_leases[0].clone();
    store.release_gc_root_lease(&lease).await.unwrap();

    // Non-content normal derivation rejects ContentAddressed pre-side-effect.
    let mut leaf_request = plan_request("leaf", nod_domain::build::DistributedBuildMode::Required);
    leaf_request.verification = VerificationMode::TrustedBuilder;
    let selection = planner.plan(&leaf_request).await.unwrap();
    let BuildPlanSelection::Distributed { plan, graph } = selection else {
        panic!("expected leaf plan")
    };
    let leaf_step = graph.steps[0].clone();
    let error = executor
        .execute(&execution_request(
            &plan,
            &leaf_step,
            &key,
            VerificationMode::ContentAddressed,
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::VerificationUnsupported(_))
    ));

    // RebuildVerify requires explicit opt-in metadata; without it planner fails typed.
    let mut rebuild_request =
        plan_request("leaf", nod_domain::build::DistributedBuildMode::Required);
    rebuild_request.verification = VerificationMode::RebuildVerify;
    assert!(matches!(
        planner.plan(&rebuild_request).await,
        Err(NodError::Build(BuildError::VerificationUnsupported(_)))
    ));
    rebuild_request.planner_config =
        BuildPlannerConfig::empty().with_setting(NIX_REBUILD_OPT_IN_SETTING, "d1-leaf");
    let selection = planner.plan(&rebuild_request).await.unwrap();
    let BuildPlanSelection::Distributed { plan, graph } = selection else {
        panic!("expected rebuild plan")
    };
    let step = graph.steps[0].clone();
    assert_eq!(
        step.requirements.rebuild_verifiability,
        RebuildVerifiability::Comparable
    );
    let result = executor
        .execute(&execution_request(
            &plan,
            &step,
            &key,
            VerificationMode::RebuildVerify,
        ))
        .await
        .unwrap();
    assert_eq!(result.status, BuildStepResultStatus::Succeeded);
    assert_eq!(
        result.outputs[0].verification.mode,
        VerificationMode::RebuildVerify
    );
    assert!(!result.outputs[0].verification.verified);
    let outcome = verifier
        .verify(&BuildVerificationRequest {
            step: step.clone(),
            graph_digest: plan.graph_digest.clone(),
            verification: VerificationMode::RebuildVerify,
            result: result.clone(),
            config: BuildPlannerConfig::empty(),
        })
        .await
        .unwrap();
    assert!(outcome.verified);
    let digests = verifier
        .canonical_digests(&BuildCanonicalDigestRequest {
            step: step.clone(),
            result: result.clone(),
            config: BuildPlannerConfig::empty(),
        })
        .await
        .unwrap();
    assert_eq!(outcome.digests, digests);
    verifier
        .compare_rebuild_outputs(&outcome.digests, &digests)
        .unwrap();
    let mut mismatched = digests.clone();
    mismatched[0].digest = CanonicalDigest::sha256_hex(&"0".repeat(64)).unwrap();
    assert!(matches!(
        verifier.compare_rebuild_outputs(&outcome.digests, &mismatched),
        Err(NodError::Build(BuildError::VerificationFailed(_)))
    ));
    store
        .release_gc_root_lease(&result.gc_root_leases[0])
        .await
        .unwrap();
}

#[tokio::test]
async fn nix_cached_outputs_report_store_closures_and_require_verified_provenance() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let config = temp_store_config(&temp);
    let key = Arc::new(NodeKeypair::from_secret_bytes([18; 32]));
    let distribution_service = build_store_distribution(&temp, &key).await;
    let distribution: Arc<dyn StorePathDistributionPort> = distribution_service.clone();
    let store = Arc::new(LocalNixStoreAdapter::new(
        config.store_root.clone(),
        config.gc_roots_dir.clone(),
    ));
    let executor = NixBuildExecutor::new(
        Arc::new(config.clone()),
        store.clone(),
        distribution.clone(),
        key.clone(),
    );
    let planner = NixBuildPlanner::new(Arc::new(config.clone()));
    let request = build_request("leaf");
    let BuildPlannerOutcome::Distributable(graph) = planner
        .plan(&request, &BuildPlannerConfig::empty())
        .await
        .unwrap()
    else {
        panic!("expected leaf graph")
    };
    let graph = *graph;
    let step = graph.steps[0].clone();
    let plan = nod_domain::build::BuildPlan::new(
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
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            scope: Vec::new(),
            tenant: None,
            trust_domain: None,
        },
        BuildPlanLimits::default(),
        BTreeMap::new(),
    )
    .unwrap();
    let transfer = LocalBuildArtifactTransfer::new(temp.path().join("transfer"))
        .with_nix_store(store.clone())
        .with_store_distribution(distribution_service.clone());
    let result = executor
        .execute(&execution_request(
            &plan,
            &step,
            &key,
            VerificationMode::TrustedBuilder,
        ))
        .await
        .unwrap();
    assert_eq!(result.status, BuildStepResultStatus::Succeeded);
    let evidence = &result.outputs[0];
    assert!(evidence.reference.as_store_closure().is_some());

    // Before the verified-output record is persisted, local content is not
    // trusted for trusted-builder cache reuse.
    let presence = transfer
        .cached_outputs(&step, VerificationMode::TrustedBuilder)
        .await
        .unwrap();
    assert_eq!(presence.len(), 1);
    assert!(presence[0].reference.is_some());
    assert!(!presence[0].trusted);
    assert!(matches!(
        evaluate_cached_outputs(&step, &presence, VerificationMode::TrustedBuilder).unwrap(),
        CacheDecision::Rebuild(_)
    ));

    transfer.publish_output(evidence).await.unwrap();
    let presence = transfer
        .cached_outputs(&step, VerificationMode::TrustedBuilder)
        .await
        .unwrap();
    assert!(presence[0].trusted);
    assert!(presence[0].verification.is_some());
    assert!(matches!(
        evaluate_cached_outputs(&step, &presence, VerificationMode::TrustedBuilder).unwrap(),
        CacheDecision::UseCached(_)
    ));
    // A builder outside the plan's trust policy is not trusted even when the
    // local record carries a valid signature.
    let other_builder = NodeKeypair::from_secret_bytes([99; 32]).node_id();
    let untrusted = transfer
        .cached_outputs_with_trust(
            &step,
            VerificationMode::TrustedBuilder,
            &BuildTrustPolicy {
                trust_local: false,
                ..Default::default()
            },
            other_builder,
        )
        .await
        .unwrap();
    assert!(!untrusted[0].trusted);

    // Unsigned/forged local record metadata fails closed even though the
    // closure content is locally present.
    let verified_dir = temp.path().join("transfer").join("verified");
    let record_path = std::fs::read_dir(&verified_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .expect("verified record file");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    record["evidence"]["builder_signature"] = serde_json::Value::Null;
    std::fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    let forged = transfer
        .cached_outputs(&step, VerificationMode::TrustedBuilder)
        .await
        .unwrap();
    assert!(!forged[0].trusted);
    assert!(matches!(
        evaluate_cached_outputs(&step, &forged, VerificationMode::TrustedBuilder).unwrap(),
        CacheDecision::Rebuild(_)
    ));
    transfer.publish_output(evidence).await.unwrap();
    for lease in &result.gc_root_leases {
        store.release_gc_root_lease(lease).await.unwrap();
    }

    // RebuildVerify requires a recorded verified rebuild-verify provenance;
    // pending/incomplete verification never satisfies cache skip.
    let opt_in = BuildPlannerConfig::empty().with_setting(NIX_REBUILD_OPT_IN_SETTING, "d1-leaf");
    let BuildPlannerOutcome::Distributable(rebuild_graph) =
        planner.plan(&request, &opt_in).await.unwrap()
    else {
        panic!("expected rebuild leaf graph")
    };
    let rebuild_step = rebuild_graph.steps[0].clone();
    let presence = transfer
        .cached_outputs(&rebuild_step, VerificationMode::RebuildVerify)
        .await
        .unwrap();
    assert!(matches!(
        evaluate_cached_outputs(&rebuild_step, &presence, VerificationMode::RebuildVerify).unwrap(),
        CacheDecision::Rebuild(_)
    ));
    let _ = &evidence.canonical_digest;
}

#[tokio::test]
async fn nix_plan_preview_fallback_selection_never_builds_or_activates() {
    if !nix_available() {
        // Match the existing artifact integration pattern: skip when this
        // environment has no nix CLI on PATH. The default Nix package builds
        // only the release binary (doCheck=false); host/CI runs execute these
        // tests.
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let config = temp_store_config(&temp);
    let store = LocalNixStoreAdapter::new(config.store_root.clone(), config.gc_roots_dir.clone());
    let adapter = NixBuildAdapter::new(config.clone());
    let registry = Arc::new(
        InMemoryBuildAdapterRegistry::with_adapters([
            Arc::new(adapter) as Arc<dyn BuildSystemAdapter>
        ])
        .unwrap(),
    );
    let planner = DistributedBuildPlanner::new(registry);

    // Preview returns deterministic plan hash without building outputs.
    let request = plan_request("graph", nod_domain::build::DistributedBuildMode::Required);
    let first = planner.preview(&request).await.unwrap();
    let second = planner.plan(&request).await.unwrap();
    assert_eq!(first, second);
    let BuildPlanSelection::Distributed { plan, graph } = first else {
        panic!("expected distributed plan");
    };
    plan.validate().unwrap();
    plan.verify_against_graph(&graph).unwrap();
    for path in all_output_paths(&graph) {
        assert!(!store.has_store_path(&path).await.unwrap());
    }

    // IFD: auto falls back deterministically before build; required fails typed.
    let mut ifd = plan_request("ifd", nod_domain::build::DistributedBuildMode::Auto);
    match planner.preview(&ifd).await.unwrap() {
        BuildPlanSelection::Fallback { reason, fallback } => {
            assert!(reason.contains("import-from-derivation"), "got {reason}");
            assert_eq!(fallback.kind, "single-builder-closure");
        }
        other => panic!("expected fallback, got {other:?}"),
    }
    ifd.mode = nod_domain::build::DistributedBuildMode::Required;
    let error = planner.plan(&ifd).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::NotDistributable(_))
    ));

    // CA rejection follows the same typed rules.
    let mut ca = plan_request("ca", nod_domain::build::DistributedBuildMode::Auto);
    assert!(matches!(
        planner.plan(&ca).await.unwrap(),
        BuildPlanSelection::Fallback { .. }
    ));
    ca.mode = nod_domain::build::DistributedBuildMode::Required;
    assert!(matches!(
        planner.plan(&ca).await,
        Err(NodError::Build(BuildError::AdapterUnsupported(_)))
    ));

    // Missing feature candidate: auto fallback / required no eligible builder.
    let mut feat = plan_request("feat", nod_domain::build::DistributedBuildMode::Auto);
    feat.candidates = vec![candidate("local", &[])];
    assert!(matches!(
        planner.plan(&feat).await.unwrap(),
        BuildPlanSelection::Fallback { .. }
    ));
    feat.mode = nod_domain::build::DistributedBuildMode::Required;
    assert!(matches!(
        planner.plan(&feat).await,
        Err(NodError::Build(BuildError::NoEligibleBuilder(_)))
    ));

    // Off mode leaves the existing path untouched without planning.
    let off = plan_request("graph", nod_domain::build::DistributedBuildMode::Off);
    assert_eq!(
        planner.plan(&off).await.unwrap(),
        BuildPlanSelection::Disabled
    );
}

// --- Second/custom adapter proof (non-Nix, in-memory execution) -----------

#[derive(Clone)]
struct EchoAdapterState {
    key: Arc<NodeKeypair>,
    executed: Arc<Mutex<Vec<nod_domain::build::StepId>>>,
    execute_calls: Arc<AtomicUsize>,
}

fn echo_descriptor() -> BuildSystemDescriptor {
    BuildSystemDescriptor {
        adapter_id: BuildSystemId::parse("echo").unwrap(),
        adapter_version: "1".into(),
        descriptor_schema_version: 1,
        action_schemas: vec![ActionSchema {
            action_kind: ActionKind::parse("echo.build").unwrap(),
            schema_version: 1,
        }],
        verification_modes: vec![VerificationMode::TrustedBuilder],
        platforms: vec![PlatformLabel::parse("echo-linux").unwrap()],
        features: vec![FeatureLabel::parse("echo").unwrap()],
        isolation: vec![IsolationPolicy::Sandboxed],
        network_policies: vec![NetworkPolicy::None],
        supports_distributed_graph: true,
        rebuild_support: BuildRebuildSupport::default(),
        metadata: BTreeMap::new(),
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EchoPayload {
    text: String,
    child: bool,
}

fn echo_step(id: &str, text: &str, child: bool, depends_on: Option<&str>) -> BuildStep {
    let payload = EchoPayload {
        text: text.to_string(),
        child,
    };
    let action = ActionEnvelope::new(
        BuildSystemId::parse("echo").unwrap(),
        ActionKind::parse("echo.build").unwrap(),
        1,
        nod_domain::build::model::canonical_build_json(&payload).unwrap(),
    )
    .unwrap();
    let (inputs, deps) = match depends_on {
        Some(dep) => (
            vec![nod_domain::build::BuildInput::StepOutput {
                step_id: nod_domain::build::StepId::parse(dep).unwrap(),
                output: OutputName::parse("out").unwrap(),
            }],
            vec![nod_domain::build::StepId::parse(dep).unwrap()],
        ),
        None => (Vec::new(), Vec::new()),
    };
    BuildStep {
        id: nod_domain::build::StepId::parse(id).unwrap(),
        action,
        inputs,
        depends_on: deps,
        outputs: vec![BuildOutputSpec {
            name: OutputName::parse("out").unwrap(),
            expected_identity: None,
            verification_hints: BTreeMap::new(),
        }],
        requirements: BuildRequirements {
            systems: vec![PlatformLabel::parse("echo-linux").unwrap()],
            features: vec![FeatureLabel::parse("echo").unwrap()],
            ..BuildRequirements::default()
        },
        metadata: BTreeMap::new(),
    }
}

fn echo_graph(target: &str) -> Result<BuildGraph, BuildError> {
    let (steps, target_step) = match target {
        "one" => (
            vec![echo_step("echo-one", "hello", false, None)],
            "echo-one",
        ),
        "two" => (
            vec![
                echo_step("echo-leaf", "leaf", false, None),
                echo_step("echo-child", "child", true, Some("echo-leaf")),
            ],
            "echo-child",
        ),
        other => {
            return Err(BuildError::NotDistributable(format!(
                "unknown echo target `{other}`"
            )))
        }
    };
    BuildGraph::new(
        SourcePin::pinned("echo-rev", None, Some("echo://source".into())).unwrap(),
        BuildSystemId::parse("echo").unwrap(),
        "1",
        1,
        steps,
        vec![OutputRef {
            step_id: nod_domain::build::StepId::parse(target_step).unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
}

struct EchoPlanner;

#[async_trait]
impl BuildPlannerPort for EchoPlanner {
    async fn plan(
        &self,
        request: &nod_domain::build::BuildRequest,
        _config: &BuildPlannerConfig,
    ) -> Result<BuildPlannerOutcome, NodError> {
        if request.adapter_id.as_str() != "echo" {
            return Err(NodError::build(BuildError::AdapterUnsupported(
                "echo planner only handles echo requests".into(),
            )));
        }
        let target = request
            .targets
            .first()
            .ok_or_else(|| NodError::build(BuildError::GraphInvalid("missing target".into())))?;
        echo_graph(target.as_str())
            .map(BuildPlannerOutcome::distributable)
            .map_err(NodError::from)
    }
}

fn echo_bytes(step: &BuildStep) -> Result<(Vec<u8>, EchoPayload), BuildError> {
    let payload: EchoPayload = serde_json::from_slice(&step.action.payload)
        .map_err(|error| BuildError::GraphInvalid(format!("invalid echo payload: {error}")))?;
    let text = if payload.child {
        format!("{}-child", payload.text)
    } else {
        payload.text.clone()
    };
    Ok((text.into_bytes(), payload))
}

struct EchoExecutor {
    state: EchoAdapterState,
}

#[async_trait]
impl BuildStepExecutorPort for EchoExecutor {
    async fn execute(
        &self,
        request: &BuildStepExecutionRequest,
    ) -> Result<BuildStepResult, NodError> {
        request.validate().map_err(NodError::from)?;
        if request.builder_node_id != self.state.key.node_id() {
            return Err(NodError::build(BuildError::StateInconsistent(
                "echo builder id mismatch".into(),
            )));
        }
        self.state.execute_calls.fetch_add(1, Ordering::SeqCst);
        let (bytes, _) = echo_bytes(&request.step).map_err(NodError::from)?;
        let digest = ArtifactHash::of_bytes(&bytes);
        let canonical = CanonicalDigest::sha256_hex(&sha256_hex(&bytes)).map_err(NodError::from)?;
        let action_digest = request
            .step
            .action
            .action_digest()
            .map_err(NodError::from)?;
        let mut evidence = BuildOutputEvidence {
            output: OutputName::parse("out").unwrap(),
            reference: BuildContentRef::Artifact(ArtifactRef {
                content_hash: digest,
                size_bytes: bytes.len() as u64,
                artifact_id: Some(format!("echo-{}", request.step.id)),
                native_locator: Some(format!("echo://{}", request.step.id)),
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            canonical_digest: canonical,
            provenance: BuildProvenance {
                step_id: request.step.id.clone(),
                graph_digest: request.graph_digest.clone(),
                builder_node_id: request.builder_node_id,
                adapter_id: BuildSystemId::parse("echo").unwrap(),
                action_digest,
                input_digests: Vec::new(),
                lease_id: None,
                fencing_token: None,
            },
            verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
            builder_signature: None,
        };
        evidence.sign(&self.state.key).map_err(NodError::from)?;
        let mut result = BuildStepResult::succeeded(
            request.graph_digest.clone(),
            request.step.id.clone(),
            request.attempt,
            request.builder_node_id,
            vec![evidence],
            BuildUsage {
                outputs_count: 1,
                outputs_size_bytes: bytes.len() as u64,
                attempts: 1,
                ..BuildUsage::default()
            },
        );
        result.sign(&self.state.key).map_err(NodError::from)?;
        self.state
            .executed
            .lock()
            .unwrap()
            .push(request.step.id.clone());
        Ok(result)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

struct EchoVerifier;

#[async_trait]
impl BuildStepVerifierPort for EchoVerifier {
    async fn verify(
        &self,
        request: &BuildVerificationRequest,
    ) -> Result<BuildVerificationOutcome, NodError> {
        request.validate().map_err(NodError::from)?;
        request.result.verify_signature().map_err(NodError::from)?;
        let (bytes, _) = echo_bytes(&request.step).map_err(NodError::from)?;
        let expected = CanonicalDigest::sha256_hex(&sha256_hex(&bytes)).map_err(NodError::from)?;
        let evidence = request
            .result
            .outputs
            .iter()
            .find(|output| output.output.as_str() == "out")
            .ok_or_else(|| {
                NodError::build(BuildError::VerificationFailed(
                    "echo result missing output evidence".into(),
                ))
            })?;
        evidence.verify_signature().map_err(NodError::from)?;
        if evidence.canonical_digest != expected {
            return Err(NodError::build(BuildError::VerificationFailed(
                "echo output digest mismatch".into(),
            )));
        }
        Ok(BuildVerificationOutcome {
            mode: VerificationMode::TrustedBuilder,
            verified: true,
            digests: vec![CanonicalOutputDigest {
                output: OutputName::parse("out").unwrap(),
                digest: expected,
            }],
            detail: None,
        })
    }

    async fn canonical_digests(
        &self,
        request: &BuildCanonicalDigestRequest,
    ) -> Result<Vec<CanonicalOutputDigest>, NodError> {
        let (bytes, _) = echo_bytes(&request.step).map_err(NodError::from)?;
        Ok(vec![CanonicalOutputDigest {
            output: OutputName::parse("out").unwrap(),
            digest: CanonicalDigest::sha256_hex(&sha256_hex(&bytes)).map_err(NodError::from)?,
        }])
    }
}

struct EchoAdapter {
    state: EchoAdapterState,
}

impl BuildSystemAdapter for EchoAdapter {
    fn descriptor(&self) -> BuildSystemDescriptor {
        echo_descriptor()
    }
    fn planner(&self) -> Option<Arc<dyn BuildPlannerPort>> {
        Some(Arc::new(EchoPlanner))
    }
    fn executor(&self) -> Option<Arc<dyn BuildStepExecutorPort>> {
        Some(Arc::new(EchoExecutor {
            state: self.state.clone(),
        }))
    }
    fn verifier(&self) -> Option<Arc<dyn BuildStepVerifierPort>> {
        Some(Arc::new(EchoVerifier))
    }
}

#[tokio::test]
async fn second_custom_adapter_proves_spi_and_non_nix_graph_execution() {
    let key = Arc::new(NodeKeypair::from_secret_bytes([9; 32]));
    let state = EchoAdapterState {
        key: key.clone(),
        executed: Arc::new(Mutex::new(Vec::new())),
        execute_calls: Arc::new(AtomicUsize::new(0)),
    };
    let registry = Arc::new(
        InMemoryBuildAdapterRegistry::with_adapters([Arc::new(EchoAdapter {
            state: state.clone(),
        }) as Arc<dyn BuildSystemAdapter>])
        .unwrap(),
    );
    let planner = DistributedBuildPlanner::new(registry.clone());
    let request = DistributedBuildPlanRequest {
        request: nod_domain::build::BuildRequest {
            adapter_id: BuildSystemId::parse("echo").unwrap(),
            source: SourcePin::pinned("echo-rev", None, Some("echo://source".into())).unwrap(),
            targets: vec![nod_domain::build::TargetSelector::parse("two").unwrap()],
            verification: None,
            constraints: nod_domain::build::BuildRequestConstraints::default(),
            authority: None,
            campaign_id: None,
            metadata: BTreeMap::new(),
        },
        mode: nod_domain::build::DistributedBuildMode::Required,
        verification: VerificationMode::TrustedBuilder,
        planner_config: BuildPlannerConfig::empty(),
        pool_selectors: vec!["local".into()],
        candidates: vec![nod_domain::build::BuildCandidate {
            candidate_id: CandidateId::parse("echo-local").unwrap(),
            node_id: Some(key.node_id()),
            local: true,
            kind: Some("local".into()),
            selector: Some("local".into()),
            adapters: vec![BuildSystemId::parse("echo").unwrap()],
            platforms: vec![PlatformLabel::parse("echo-linux").unwrap()],
            features: vec![FeatureLabel::parse("echo").unwrap()],
            verification_modes: vec![VerificationMode::TrustedBuilder],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![NetworkPolicy::None],
            max_slots: 1,
            metadata: BTreeMap::new(),
        }],
        trust: BuildTrustPolicy {
            trusted_builder_node_ids: vec![key.node_id()],
            ..BuildTrustPolicy::default()
        },
        authority: BuildAuthorityPolicy {
            authority_id: AuthorityId::parse("echo-authority").unwrap(),
            scope: Vec::new(),
            tenant: None,
            trust_domain: None,
        },
        limits: BuildPlanLimits::default(),
        metadata: BTreeMap::new(),
    };
    let selection = planner.preview(&request).await.unwrap();
    let BuildPlanSelection::Distributed { plan, graph } = selection else {
        panic!("expected echo distributed plan");
    };
    assert_eq!(graph.steps.len(), 2);
    let executor = registry
        .executor(&BuildSystemId::parse("echo").unwrap())
        .unwrap();
    let verifier = registry
        .verifier(&BuildSystemId::parse("echo").unwrap())
        .unwrap();
    let mut results = Vec::new();
    for id in graph.deterministic_step_order().unwrap() {
        let step = graph.step(&id).unwrap().clone();
        let result = executor
            .execute(&BuildStepExecutionRequest {
                step: step.clone(),
                graph_digest: plan.graph_digest.clone(),
                plan_hash: Some(plan.plan_hash.clone()),
                campaign_id: None,
                source: plan.source.clone(),
                adapter_id: BuildSystemId::parse("echo").unwrap(),
                verification: VerificationMode::TrustedBuilder,
                builder_node_id: key.node_id(),
                lease: None,
                attempt: 1,
                timeout_ms: Some(1000),
                cancellation: ArtifactCancellation::new(),
                config: BuildPlannerConfig::empty(),
                input_artifacts: Vec::new(),
            })
            .await
            .unwrap();
        result.validate().unwrap();
        result.verify_signature().unwrap();
        let outcome = verifier
            .verify(&BuildVerificationRequest {
                step: step.clone(),
                graph_digest: plan.graph_digest.clone(),
                verification: VerificationMode::TrustedBuilder,
                result: result.clone(),
                config: BuildPlannerConfig::empty(),
            })
            .await
            .unwrap();
        assert!(outcome.verified);
        results.push(result);
    }
    assert_eq!(state.execute_calls.load(Ordering::SeqCst), 2);
    {
        let executed = state.executed.lock().unwrap();
        assert_eq!(
            executed
                .iter()
                .map(nod_domain::build::StepId::as_str)
                .collect::<Vec<_>>(),
            vec!["echo-leaf", "echo-child"]
        );
    }
    assert_ne!(
        results[0].outputs[0].canonical_digest,
        results[1].outputs[0].canonical_digest
    );
    assert!(results[0].outputs[0].reference.native_locator().is_some());
    assert!(matches!(
        echo_verifier_rejects(&registry, &graph, &plan).await,
        Err(NodError::Build(BuildError::VerificationFailed(_)))
    ));
}

async fn echo_verifier_rejects(
    registry: &InMemoryBuildAdapterRegistry,
    graph: &BuildGraph,
    plan: &nod_domain::build::BuildPlan,
) -> Result<(), NodError> {
    let step = graph.steps[0].clone();
    let verifier = registry.verifier(&BuildSystemId::parse("echo").unwrap())?;
    let mut fake = BuildStepResult::succeeded(
        plan.graph_digest.clone(),
        step.id.clone(),
        1,
        NodeKeypair::from_secret_bytes([9; 32]).node_id(),
        vec![BuildOutputEvidence {
            output: OutputName::parse("out").unwrap(),
            reference: BuildContentRef::Artifact(ArtifactRef {
                content_hash: ArtifactHash::of_bytes(b"wrong"),
                size_bytes: 5,
                artifact_id: Some("wrong".into()),
                native_locator: Some("echo://wrong".into()),
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            canonical_digest: CanonicalDigest::sha256_hex(&"0".repeat(64)).unwrap(),
            provenance: BuildProvenance {
                step_id: step.id.clone(),
                graph_digest: plan.graph_digest.clone(),
                builder_node_id: NodeKeypair::from_secret_bytes([9; 32]).node_id(),
                adapter_id: BuildSystemId::parse("echo").unwrap(),
                action_digest: step.action.action_digest().unwrap(),
                input_digests: Vec::new(),
                lease_id: None,
                fencing_token: None,
            },
            verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
            builder_signature: None,
        }],
        BuildUsage::default(),
    );
    fake.outputs[0]
        .sign(&NodeKeypair::from_secret_bytes([9; 32]))
        .unwrap();
    fake.sign(&NodeKeypair::from_secret_bytes([9; 32])).unwrap();
    verifier
        .verify(&BuildVerificationRequest {
            step,
            graph_digest: plan.graph_digest.clone(),
            verification: VerificationMode::TrustedBuilder,
            result: fake,
            config: BuildPlannerConfig::empty(),
        })
        .await
        .map(|_| ())
}
