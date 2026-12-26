//! Deterministic hardening/model/property tests for the distributed build
//! domain: scheduler invariants, batching, candidate selection/retry budgets,
//! plan/graph digest normalization and tamper sensitivity, lease/state-machine
//! fencing and crash-boundary round trips, builder private-state replay state
//! and RebuildVerify quarantine semantics. Bounded seeds, no I/O.

use std::collections::{BTreeMap, BTreeSet};

use nod_domain::artifact::ArtifactHash;
use nod_domain::build::builder_state::{
    BuildBuilderState, BuilderLeaseStatus, LeaseAcceptOutcome, MAX_BUILDER_LEASE_HISTORY,
};
use nod_domain::build::descriptor::{
    ActionKind, AuthorityId, BuildRequirements, BuildSystemId, CampaignId, CandidateId,
    FeatureLabel, IsolationPolicy, LeaseId, NetworkPolicy, OutputName, PlatformLabel,
    RebuildVerifiability, StepId, VerificationMode,
};
use nod_domain::build::error::{BuildError, BuildFailure};
use nod_domain::build::lease::{BuildLease, BuildLeaseStep, BUILD_LEASE_SCHEMA_VERSION};
use nod_domain::build::model::{
    canonical_build_json, ActionEnvelope, ArtifactRef, BuildAuthorityPolicy, BuildContentRef,
    BuildFallback, BuildGraph, BuildInput, BuildOutputEvidence, BuildOutputSpec, BuildPlanHash,
    BuildProvenance, BuildStep, BuildStepResult, BuildUsage, CanonicalDigest, GraphDigest,
    OutputRef, SourcePin, VerificationRecord,
};
use nod_domain::build::plan::{
    BuildBatchingPolicy, BuildCandidate, BuildPlan, BuildPlanLimits, BuildTrustPolicy,
    DistributedBuildMode,
};
use nod_domain::build::scheduler::{
    batch_ready_steps, blocked_steps, dependency_state, evaluate_cached_outputs,
    next_retry_attempt, ready_steps, requirement_group_key, retry_allowed,
    select_attempt_candidate, stable_seed, CacheDecision, CachedOutputPresence, DependencyState,
};
use nod_domain::build::state::{
    BuildAttemptRecord, BuildAttemptStatus, BuildCampaignPhase, BuildCampaignState,
    BuildEventOutcome, BuildLeaseRecordStatus, BuildStateEvent, BuildStepStatus,
    RebuildVerifyPhase,
};
use nod_domain::build::verify::{
    compare_rebuild_digests, digests_from_evidence, normalize_output_digests, CanonicalOutputDigest,
};
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::store_path::StoreClosureRef;
use nod_domain::time::from_unix_secs;

type PlanMutation<'a> = (&'a str, Box<dyn Fn(&mut BuildPlan)>);
type GraphMutation<'a> = (&'a str, Box<dyn Fn(&mut BuildGraph)>);
type ResultMutation = Box<dyn Fn(&mut BuildStepResult)>;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn range(&mut self, max: u64) -> u64 {
        if max == 0 {
            0
        } else {
            self.next() % max
        }
    }
}

fn node(seed: u8) -> NodeId {
    NodeKeypair::from_secret_bytes([seed; 32]).node_id()
}

fn key(seed: u8) -> NodeKeypair {
    NodeKeypair::from_secret_bytes([seed; 32])
}

fn adapter() -> BuildSystemId {
    BuildSystemId::parse("prop").unwrap()
}

fn output_spec(name: &str) -> BuildOutputSpec {
    BuildOutputSpec {
        name: OutputName::parse(name).unwrap(),
        expected_identity: None,
        verification_hints: BTreeMap::new(),
    }
}

fn base_step(id: &str) -> BuildStep {
    BuildStep {
        id: StepId::parse(id).unwrap(),
        action: ActionEnvelope::new(
            adapter(),
            ActionKind::parse("prop.action").unwrap(),
            1,
            format!("payload:{id}").into_bytes(),
        )
        .unwrap(),
        inputs: Vec::new(),
        depends_on: Vec::new(),
        outputs: vec![output_spec("out")],
        requirements: BuildRequirements::for_platform(PlatformLabel::parse("prop-linux").unwrap()),
        metadata: BTreeMap::new(),
    }
}

fn make_graph(steps: Vec<BuildStep>) -> BuildGraph {
    let root = steps.last().unwrap().id.clone();
    BuildGraph::new(
        SourcePin::pinned("rev-prop", None, Some("/prop-source".into())).unwrap(),
        adapter(),
        "1",
        1,
        steps,
        vec![OutputRef {
            step_id: root,
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        Some(BuildFallback::single_builder_closure("marker")),
    )
    .unwrap()
}

fn random_graph(rng: &mut Rng, max_steps: usize) -> BuildGraph {
    let count = (rng.range(max_steps as u64) + 1) as usize;
    let mut steps = Vec::new();
    for index in 0..count {
        let id = format!("step-{index}");
        let mut step = base_step(&id);
        for dep in 0..index {
            if rng.range(3) == 0 {
                let dep_id = StepId::parse(&format!("step-{dep}")).unwrap();
                step.depends_on.push(dep_id.clone());
                step.inputs.push(BuildInput::StepOutput {
                    step_id: dep_id,
                    output: OutputName::parse("out").unwrap(),
                });
            }
        }
        if rng.range(2) == 0 {
            step.requirements
                .features
                .push(FeatureLabel::parse("feat-a").unwrap());
        }
        if rng.range(2) == 0 {
            step.requirements
                .features
                .push(FeatureLabel::parse("feat-b").unwrap());
        }
        step.requirements.slots = (rng.range(3) + 1) as u32;
        step.outputs = vec![output_spec("out"), output_spec("dev")];
        step.normalize();
        steps.push(step);
    }
    make_graph(steps)
}

fn candidate(id: &str, seed: u8, features: &[&str]) -> BuildCandidate {
    BuildCandidate {
        candidate_id: CandidateId::parse(id).unwrap(),
        node_id: Some(node(seed)),
        local: false,
        kind: Some("pool_host".into()),
        selector: Some("tag:builder".into()),
        adapters: vec![adapter()],
        platforms: vec![PlatformLabel::parse("prop-linux").unwrap()],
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
        max_slots: 4,
        metadata: BTreeMap::new(),
    }
}

fn plan_for(graph: &BuildGraph) -> BuildPlan {
    BuildPlan::new(
        graph.source.clone(),
        adapter(),
        "1",
        1,
        graph.digest.clone(),
        graph.targets.clone(),
        VerificationMode::TrustedBuilder,
        vec!["tag:builder".into(), "local".into()],
        vec![
            candidate("builder-a", 1, &["feat-a", "feat-b"]),
            candidate("builder-b", 2, &["feat-a", "feat-b"]),
        ],
        BuildTrustPolicy {
            trusted_builder_node_ids: vec![node(1), node(2)],
            require_signed_outputs: false,
            ..BuildTrustPolicy::default()
        },
        BuildAuthorityPolicy {
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            scope: vec!["scope-a".into(), "scope-b".into()],
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
        },
        BuildPlanLimits {
            max_parallel: 2,
            max_retries: 2,
            step_timeout_ms: Some(5_000),
            lease_ttl_secs: 60,
            batching: BuildBatchingPolicy::default(),
        },
        BTreeMap::from([("k".into(), "v".into())]),
    )
    .unwrap()
}

fn state_for(graph: &BuildGraph, plan: &BuildPlan) -> BuildCampaignState {
    BuildCampaignState::from_plan(
        CampaignId::parse("campaign-prop").unwrap(),
        plan,
        graph,
        1,
        from_unix_secs(1_700_000_000),
    )
    .unwrap()
}

fn evidence_for(
    step: &BuildStep,
    graph: &BuildGraph,
    builder: NodeId,
    digest_byte: char,
) -> Vec<BuildOutputEvidence> {
    step.outputs
        .iter()
        .map(|output| {
            let digest = CanonicalDigest::sha256_hex(&digest_byte.to_string().repeat(64)).unwrap();
            BuildOutputEvidence {
                output: output.name.clone(),
                reference: BuildContentRef::Artifact(ArtifactRef {
                    content_hash: ArtifactHash::of_bytes(output.name.as_str().as_bytes()),
                    size_bytes: output.name.as_str().len() as u64,
                    artifact_id: Some(format!(
                        "{}-{}",
                        step.id.as_str().replace(':', "_"),
                        output.name
                    )),
                    native_locator: None,
                    manifest_hash: None,
                    source_ticket: None,
                    signatures: Vec::new(),
                }),
                canonical_digest: digest,
                provenance: BuildProvenance {
                    step_id: step.id.clone(),
                    graph_digest: graph.digest.clone(),
                    builder_node_id: builder,
                    adapter_id: adapter(),
                    action_digest: step.action.action_digest().unwrap(),
                    input_digests: Vec::new(),
                    lease_id: None,
                    fencing_token: None,
                },
                verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
                builder_signature: None,
            }
        })
        .collect()
}

#[test]
fn scheduler_dependency_blocking_and_batching_invariants_hold_for_random_graphs() {
    let statuses = [
        BuildStepStatus::Pending,
        BuildStepStatus::Ready,
        BuildStepStatus::Leased,
        BuildStepStatus::Running,
        BuildStepStatus::OutputAvailable,
        BuildStepStatus::Verified,
        BuildStepStatus::Consumed,
        BuildStepStatus::Done,
        BuildStepStatus::SkippedCached,
        BuildStepStatus::Retrying,
        BuildStepStatus::Blocked,
        BuildStepStatus::Failed,
        BuildStepStatus::Cancelled,
    ];
    for seed in 1..=25u64 {
        let mut rng = Rng::new(seed);
        let graph = random_graph(&mut rng, 8);
        let plan = plan_for(&graph);
        let mut state = state_for(&graph, &plan);
        let order = graph.deterministic_step_order().unwrap();
        for id in &order {
            let status = statuses[(rng.range(statuses.len() as u64)) as usize];
            state.steps.get_mut(id).unwrap().status = status;
        }

        let mut expected_ready = Vec::new();
        let mut expected_blocked = Vec::new();
        for id in &order {
            let step = graph.step(id).unwrap();
            let step_state = &state.steps[id];
            let mut waiting = Vec::new();
            let mut blocked = Vec::new();
            for dep in &step.depends_on {
                let status = state.steps[dep].status;
                if status.outputs_ready() {
                } else if matches!(status, BuildStepStatus::Failed | BuildStepStatus::Cancelled) {
                    blocked.push(dep.clone());
                } else {
                    waiting.push(dep.clone());
                }
            }
            let expected = if !blocked.is_empty() {
                DependencyState::Blocked(blocked)
            } else if !waiting.is_empty() {
                DependencyState::Waiting(waiting)
            } else {
                DependencyState::Ready
            };
            assert_eq!(dependency_state(step, &state), expected);
            if matches!(
                step_state.status,
                BuildStepStatus::Pending | BuildStepStatus::Ready | BuildStepStatus::Retrying
            ) && expected == DependencyState::Ready
            {
                expected_ready.push(id.clone());
            }
            if !step_state.status.is_terminal()
                && step_state.status != BuildStepStatus::Blocked
                && matches!(expected, DependencyState::Blocked(_))
            {
                expected_blocked.push(id.clone());
            }
        }
        let ready = ready_steps(&graph, &state).unwrap();
        assert_eq!(ready, expected_ready, "seed {seed}");
        assert_eq!(ready, ready_steps(&graph, &state).unwrap());
        assert_eq!(blocked_steps(&graph, &state).unwrap(), expected_blocked);
        assert!(ready.iter().all(|id| !expected_blocked.contains(id)));

        // Batching preserves exactly the ready order, groups, slot sums and
        // never exceeds policy except for a single oversized step.
        let ready_subset: Vec<StepId> = order
            .iter()
            .filter(|_| rng.range(2) == 0)
            .cloned()
            .collect();
        for policy in [
            BuildBatchingPolicy::default(),
            BuildBatchingPolicy {
                enabled: true,
                max_steps_per_batch: 1 + (rng.range(5) as u32),
                max_total_slots: 1 + (rng.range(10) as u32),
            },
        ] {
            let batches = batch_ready_steps(&graph, &ready_subset, &policy, |step| {
                requirement_group_key(&adapter(), step)
            })
            .unwrap();
            assert_eq!(
                batches,
                batch_ready_steps(&graph, &ready_subset, &policy, |step| {
                    requirement_group_key(&adapter(), step)
                })
                .unwrap()
            );
            let flattened: Vec<StepId> = batches
                .iter()
                .flat_map(|batch| batch.steps.iter().cloned())
                .collect();
            assert_eq!(flattened, ready_subset, "batching reorders/drops steps");
            if !policy.enabled {
                assert!(batches.iter().all(|batch| batch.steps.len() == 1));
            }
            for batch in &batches {
                assert!(!batch.steps.is_empty());
                let first_group = &batch.group;
                let mut slots = 0u32;
                for id in &batch.steps {
                    let step = graph.step(id).unwrap();
                    assert_eq!(
                        &requirement_group_key(&adapter(), step),
                        first_group,
                        "batch mixes requirement groups"
                    );
                    slots = slots.saturating_add(step.requirements.slots);
                }
                assert_eq!(batch.total_slots, slots);
                if batch.steps.len() > 1 {
                    assert!(batch.steps.len() as u32 <= policy.max_steps_per_batch);
                    assert!(batch.total_slots <= policy.max_total_slots);
                }
            }
        }
    }
}

#[test]
fn candidate_selection_retry_budget_fairness_and_fallback_invariants() {
    let graph = {
        let mut step = base_step("leaf");
        step.requirements
            .features
            .push(FeatureLabel::parse("feat-a").unwrap());
        step.requirements.slots = 2;
        step.normalize();
        make_graph(vec![step])
    };
    let step = &graph.steps[0];
    let campaign = CampaignId::parse("campaign-prop").unwrap();

    for seed in 1..=30u64 {
        let mut rng = Rng::new(seed);
        let mut candidates = Vec::new();
        let count = 1 + rng.range(5) as usize;
        for index in 0..count {
            let mut candidate = candidate(
                &format!("c{index}"),
                (index + 1) as u8,
                if rng.range(3) == 0 {
                    &["feat-b"]
                } else {
                    &["feat-a"]
                },
            );
            candidate.max_slots = 1 + rng.range(4) as u32;
            candidate.normalize();
            candidates.push(candidate);
        }
        let trusted: Vec<NodeId> = candidates
            .iter()
            .filter(|_| rng.range(2) == 0)
            .filter_map(|candidate| candidate.node_id)
            .collect();
        let trust = BuildTrustPolicy {
            trusted_builder_node_ids: trusted,
            trust_local: false,
            allow_untrusted_verified_builders: rng.range(2) == 0,
            ..BuildTrustPolicy::default()
        };
        let verification = if rng.range(2) == 0 {
            VerificationMode::TrustedBuilder
        } else {
            VerificationMode::ContentAddressed
        };
        let excluded: BTreeSet<String> = candidates
            .iter()
            .filter(|_| rng.range(4) == 0)
            .map(|candidate| candidate.candidate_id.as_str().to_string())
            .collect();
        let expected: Vec<String> = candidates
            .iter()
            .filter(|candidate| {
                candidate.supports_step(&adapter(), step, verification)
                    && trust.authorize_builder(candidate, verification).is_ok()
                    && !excluded.contains(candidate.candidate_id.as_str())
            })
            .map(|candidate| candidate.candidate_id.as_str().to_string())
            .collect();
        let attempt = 1 + rng.range(3) as u32;
        match select_attempt_candidate(
            &campaign,
            &step.id,
            attempt,
            &candidates,
            &adapter(),
            step,
            verification,
            &trust,
            &excluded,
        ) {
            Ok(selected) => {
                assert!(expected.contains(&selected.candidate_id.as_str().to_string()));
                assert_eq!(
                    selected.candidate_id.as_str(),
                    select_attempt_candidate(
                        &campaign,
                        &step.id,
                        attempt,
                        &candidates,
                        &adapter(),
                        step,
                        verification,
                        &trust,
                        &excluded,
                    )
                    .unwrap()
                    .candidate_id
                    .as_str()
                );
            }
            Err(BuildError::NoEligibleBuilder(_)) => assert!(expected.is_empty()),
            Err(other) => panic!("unexpected selection error: {other:?}"),
        }
    }

    // Stable seed length-prefixing avoids concatenation collisions.
    assert_ne!(stable_seed(&["ab", "c"]), stable_seed(&["a", "bc"]));
    assert_eq!(stable_seed(&["a", "b"]), stable_seed(&["a", "b"]));

    // Retry budget: max_retries is retries after the initial attempt.
    for max_retries in 0..=3u32 {
        for attempts_used in 0..=6u32 {
            assert_eq!(
                retry_allowed(attempts_used, max_retries),
                attempts_used <= max_retries
            );
        }
        for failed_executions in 0..=5usize {
            let plan = plan_for(&graph);
            let mut state = state_for(&graph, &plan);
            let step_state = state.steps.get_mut(&step.id).unwrap();
            step_state.status = BuildStepStatus::Retrying;
            step_state.attempt = failed_executions as u32 + 1;
            step_state.attempts = (1..=failed_executions)
                .map(|index| BuildAttemptRecord {
                    attempt: index as u32,
                    lease_id: None,
                    fencing_token: None,
                    builder_node_id: None,
                    status: if index % 2 == 0 {
                        BuildAttemptStatus::TimedOut
                    } else {
                        BuildAttemptStatus::Failed
                    },
                    started_at: None,
                    finished_at: None,
                    failure: Some(BuildFailure::from_error(&BuildError::Timeout(
                        "injected".into(),
                    ))),
                })
                .collect();
            // Non-failed attempts do not consume the retry budget.
            step_state.attempts.push(BuildAttemptRecord {
                attempt: 100,
                lease_id: None,
                fencing_token: None,
                builder_node_id: None,
                status: BuildAttemptStatus::Rejected,
                started_at: None,
                finished_at: None,
                failure: Some(BuildFailure::from_error(&BuildError::SlotExhausted(
                    "injected".into(),
                ))),
            });
            let expected = if retry_allowed(failed_executions as u32, max_retries) {
                Some(step_state.attempt.saturating_add(1))
            } else {
                None
            };
            let limits = BuildPlanLimits {
                max_retries,
                ..BuildPlanLimits::default()
            };
            assert_eq!(
                next_retry_attempt(&state, &step.id, &limits).unwrap(),
                expected
            );
        }
    }
    // Non-retrying steps never get a retry attempt.
    let plan = plan_for(&graph);
    let state = state_for(&graph, &plan);
    assert_eq!(
        next_retry_attempt(&state, &step.id, &BuildPlanLimits::default()).unwrap(),
        None
    );

    // Fallback eligibility is a closed truth table (never for graph/policy
    // corruption or verification failures).
    for error in [
        BuildError::AdapterUnsupported("x".into()),
        BuildError::NotDistributable("x".into()),
        BuildError::VerificationUnsupported("x".into()),
        BuildError::FeatureUnsupported("x".into()),
        BuildError::NoEligibleBuilder("x".into()),
    ] {
        assert!(error.allows_auto_fallback(), "{error:?}");
    }
    for error in [
        BuildError::GraphInvalid("x".into()),
        BuildError::PlanMismatch("x".into()),
        BuildError::VerificationFailed("x".into()),
        BuildError::PolicyDenied("x".into()),
        BuildError::InputUnavailable("x".into()),
    ] {
        assert!(!error.allows_auto_fallback(), "{error:?}");
    }
    let _ = DistributedBuildMode::Auto;
}

#[test]
fn plan_hash_and_graph_digest_are_normalized_and_tamper_sensitive() {
    let mut rng = Rng::new(77);
    let graph = random_graph(&mut rng, 6);
    graph.validate().unwrap();
    let plan = plan_for(&graph);
    plan.validate().unwrap();
    assert_eq!(plan.compute_hash().unwrap(), plan.plan_hash);
    plan.verify_plan_hash(plan.plan_hash.as_str()).unwrap();
    assert!(matches!(
        plan.verify_plan_hash(&format!("sha256:{}", "0".repeat(64))),
        Err(BuildError::PlanMismatch(_))
    ));

    // Non-semantic plan fields and unordered collection order are ignored.
    let mut same = plan.clone();
    same.plan_id = "different-plan-id".into();
    same.targets.reverse();
    same.pool_selectors.reverse();
    same.authority.scope.reverse();
    for candidate in &mut same.candidates {
        candidate.features.reverse();
        candidate.platforms.reverse();
        candidate.verification_modes.reverse();
        candidate.network_policies.reverse();
    }
    assert_eq!(same.compute_hash().unwrap(), plan.plan_hash);

    // Every deterministic semantic field changes the hash and invalidates the
    // previously stored hash.
    let mut mutations: Vec<PlanMutation<'_>> = Vec::new();
    mutations.push((
        "source.revision",
        Box::new(|p| p.source.revision = "rev-2".into()),
    ));
    mutations.push((
        "source.locator",
        Box::new(|p| p.source.locator = Some("/other-source".into())),
    ));
    mutations.push((
        "source.digest",
        Box::new(|p| p.source.digest = Some(CanonicalDigest::sha256_hex(&"1".repeat(64)).unwrap())),
    ));
    mutations.push((
        "adapter_id",
        Box::new(|p| p.adapter_id = BuildSystemId::parse("other").unwrap()),
    ));
    mutations.push((
        "adapter_version",
        Box::new(|p| p.adapter_version = "2".into()),
    ));
    mutations.push((
        "descriptor_schema_version",
        Box::new(|p| p.descriptor_schema_version = 2),
    ));
    mutations.push((
        "graph_digest",
        Box::new(|p| p.graph_digest = GraphDigest::from_hex(&"c".repeat(64)).unwrap()),
    ));
    mutations.push((
        "targets",
        Box::new(|p| {
            p.targets.push(OutputRef {
                step_id: StepId::parse("step-0").unwrap(),
                output: OutputName::parse("dev").unwrap(),
            })
        }),
    ));
    mutations.push((
        "verification",
        Box::new(|p| p.verification = VerificationMode::ContentAddressed),
    ));
    mutations.push((
        "pool_selectors",
        Box::new(|p| p.pool_selectors.push("tag:other".into())),
    ));
    mutations.push(("candidate_order", Box::new(|p| p.candidates.reverse())));
    mutations.push((
        "candidate_capability",
        Box::new(|p| {
            p.candidates[0]
                .features
                .push(FeatureLabel::parse("extra").unwrap())
        }),
    ));
    mutations.push((
        "candidate_slots",
        Box::new(|p| p.candidates[0].max_slots += 1),
    ));
    mutations.push((
        "candidate_node",
        Box::new(|p| p.candidates[0].node_id = Some(node(9))),
    ));
    mutations.push(("trust", Box::new(|p| p.trust.require_signed_outputs = true)));
    mutations.push((
        "trust_untrusted_mode",
        Box::new(|p| p.trust.allow_untrusted_verified_builders = true),
    ));
    mutations.push((
        "authority_id",
        Box::new(|p| p.authority.authority_id = AuthorityId::parse("authority-2").unwrap()),
    ));
    mutations.push((
        "authority_scope",
        Box::new(|p| p.authority.scope.push("scope-c".into())),
    ));
    mutations.push((
        "authority_tenant",
        Box::new(|p| p.authority.tenant = Some("other".into())),
    ));
    mutations.push((
        "authority_trust_domain",
        Box::new(|p| p.authority.trust_domain = Some("other".into())),
    ));
    mutations.push(("limits_parallel", Box::new(|p| p.limits.max_parallel += 1)));
    mutations.push(("limits_retries", Box::new(|p| p.limits.max_retries += 1)));
    mutations.push((
        "limits_timeout",
        Box::new(|p| p.limits.step_timeout_ms = Some(9_999)),
    ));
    mutations.push(("limits_ttl", Box::new(|p| p.limits.lease_ttl_secs += 1)));
    mutations.push((
        "limits_batching",
        Box::new(|p| p.limits.batching.enabled = true),
    ));
    mutations.push((
        "metadata",
        Box::new(|p| {
            p.metadata.insert("k2".into(), "v2".into());
        }),
    ));
    for (label, mutate) in mutations {
        let mut changed = plan.clone();
        mutate(&mut changed);
        let hash = changed.compute_hash().unwrap();
        assert_ne!(
            hash, plan.plan_hash,
            "plan mutation `{label}` did not change hash"
        );
        assert!(
            changed.verify_hash().is_err(),
            "stale stored hash accepted after `{label}`"
        );
    }

    // Graph digest ignores unordered permutations but changes for every
    // semantic payload/requirement/dependency/metadata change.
    let mut permuted = graph.clone();
    permuted.steps.reverse();
    for step in &mut permuted.steps {
        step.inputs.reverse();
        step.depends_on.reverse();
        step.outputs.reverse();
        step.requirements.systems.reverse();
        step.requirements.features.reverse();
    }
    permuted.targets.reverse();
    permuted.normalize();
    assert_eq!(permuted.compute_digest().unwrap(), graph.digest);
    permuted.verify_digest().unwrap();

    let mut graph_mutations: Vec<GraphMutation<'_>> = Vec::new();
    graph_mutations.push((
        "action_payload",
        Box::new(|g| {
            g.steps[0].action = ActionEnvelope::new(
                adapter(),
                ActionKind::parse("prop.action").unwrap(),
                1,
                b"tampered".to_vec(),
            )
            .unwrap()
        }),
    ));
    graph_mutations.push((
        "action_schema",
        Box::new(|g| g.steps[0].action.schema_version = 2),
    ));
    graph_mutations.push((
        "step_metadata",
        Box::new(|g| {
            g.steps[0].metadata.insert("k".into(), "v".into());
        }),
    ));
    graph_mutations.push((
        "requirements_slots",
        Box::new(|g| g.steps[0].requirements.slots += 1),
    ));
    graph_mutations.push((
        "requirements_feature",
        Box::new(|g| {
            g.steps[0]
                .requirements
                .features
                .push(FeatureLabel::parse("extra").unwrap())
        }),
    ));
    graph_mutations.push((
        "requirements_network",
        Box::new(|g| g.steps[0].requirements.network = NetworkPolicy::FixedOutput),
    ));
    graph_mutations.push((
        "requirements_isolation",
        Box::new(|g| g.steps[0].requirements.isolation = IsolationPolicy::Unsandboxed),
    ));
    graph_mutations.push((
        "requirements_timeout",
        Box::new(|g| g.steps[0].requirements.timeout_ms = Some(1000)),
    ));
    graph_mutations.push((
        "output_identity",
        Box::new(|g| {
            g.steps[0].outputs[0].expected_identity =
                Some(CanonicalDigest::sha256_hex(&"2".repeat(64)).unwrap())
        }),
    ));
    graph_mutations.push((
        "source",
        Box::new(|g| g.source.revision = "rev-other".into()),
    ));
    for (label, mutate) in graph_mutations {
        let mut changed = graph.clone();
        mutate(&mut changed);
        changed.normalize();
        let digest = changed.compute_digest().unwrap();
        assert_ne!(
            digest, graph.digest,
            "graph mutation `{label}` did not change digest"
        );
        assert!(matches!(
            changed.verify_digest(),
            Err(BuildError::GraphInvalid(_))
        ));
    }

    // Structural corruption is typed and deterministic.
    let mut duplicate_step = graph.clone();
    let duplicate = duplicate_step.steps[0].clone();
    duplicate_step.steps.push(duplicate);
    assert!(matches!(
        duplicate_step.validate_structure(),
        Err(BuildError::GraphInvalid(_))
    ));
    let mut unknown_dep = graph.clone();
    unknown_dep.steps[0]
        .depends_on
        .push(StepId::parse("missing").unwrap());
    assert!(unknown_dep.validate_structure().is_err());
    let two_steps = {
        let mut leaf = base_step("a");
        leaf.outputs = vec![output_spec("out")];
        let mut parent = base_step("b");
        parent.depends_on.push(StepId::parse("a").unwrap());
        parent.inputs.push(BuildInput::StepOutput {
            step_id: StepId::parse("a").unwrap(),
            output: OutputName::parse("out").unwrap(),
        });
        make_graph(vec![leaf, parent])
    };
    let mut cyclic = two_steps.clone();
    cyclic.steps[0].depends_on.push(StepId::parse("b").unwrap());
    cyclic.steps[0].inputs.push(BuildInput::StepOutput {
        step_id: StepId::parse("b").unwrap(),
        output: OutputName::parse("out").unwrap(),
    });
    assert!(matches!(
        cyclic.validate_structure(),
        Err(BuildError::GraphInvalid(_))
    ));
}

#[test]
fn campaign_state_crash_boundaries_and_lease_fencing_invariants() {
    let graph = make_graph(vec![base_step("leaf")]);
    let plan = plan_for(&graph);
    let at = from_unix_secs(1_700_000_001);
    let coord = node(1);
    let builder = node(2);

    // Crash boundaries: every persisted transition round-trips and validates.
    let mut state = state_for(&graph, &plan);
    let mut stages = vec![state.clone()];
    state
        .apply_event(BuildStateEvent::CampaignStarted { at })
        .unwrap();
    stages.push(state.clone());
    state
        .apply_event(BuildStateEvent::StepReady {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        })
        .unwrap();
    stages.push(state.clone());
    state
        .apply_event(BuildStateEvent::LeaseIssued {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-1").unwrap(),
            coordinator_node_id: coord,
            builder_node_id: builder,
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            expires_at: at + chrono::Duration::seconds(60),
            at,
        })
        .unwrap();
    stages.push(state.clone());
    state
        .apply_event(BuildStateEvent::LeaseAccepted {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-1").unwrap(),
            fencing_token: 1,
            at,
        })
        .unwrap();
    stages.push(state.clone());
    state
        .apply_event(BuildStateEvent::StepRunning {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-1").unwrap(),
            fencing_token: 1,
            at,
        })
        .unwrap();
    stages.push(state.clone());
    let outputs = evidence_for(&graph.steps[0], &graph, builder, 'a');
    state
        .apply_event(BuildStateEvent::StepOutputAvailable {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-1").unwrap(),
            fencing_token: 1,
            outputs: outputs.clone(),
            usage: BuildUsage {
                outputs_count: 1,
                ..BuildUsage::default()
            },
            at,
        })
        .unwrap();
    stages.push(state.clone());
    state
        .apply_event(BuildStateEvent::StepVerified {
            step_id: StepId::parse("leaf").unwrap(),
            verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
            at,
        })
        .unwrap();
    stages.push(state.clone());
    state
        .apply_event(BuildStateEvent::StepConsumed {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        })
        .unwrap();
    state
        .apply_event(BuildStateEvent::StepDone {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        })
        .unwrap();
    state
        .apply_event(BuildStateEvent::CampaignCompleted { at })
        .unwrap();
    stages.push(state.clone());

    for (index, stage) in stages.iter().enumerate() {
        stage.validate().unwrap();
        let json = serde_json::to_vec(stage).unwrap();
        let decoded: BuildCampaignState = serde_json::from_slice(&json).unwrap();
        assert_eq!(&decoded, stage, "crash boundary {index} round-trip");
        decoded.verify_resume(&plan, &graph).unwrap();
        // Truncations and unknown fields are rejected by strict serde.
        assert!(serde_json::from_slice::<BuildCampaignState>(&json[..json.len() / 2]).is_err());
        let mut value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("unknown_state_field".into(), serde_json::json!(true));
        assert!(serde_json::from_value::<BuildCampaignState>(value).is_err());
    }

    // Corrupt/inconsistent state is rejected by validate/verify_resume.
    let mut bad_schema = stages[1].clone();
    bad_schema.schema_version = 1;
    assert!(matches!(
        bad_schema.validate(),
        Err(BuildError::StateInconsistent(_))
    ));
    let mut bad_lease = stages[3].clone();
    bad_lease.leases.clear();
    assert!(matches!(
        bad_lease.validate(),
        Err(BuildError::StateInconsistent(_))
    ));
    let mut bad_failure = stages[1].clone();
    bad_failure.phase = BuildCampaignPhase::Failed;
    assert!(bad_failure.validate().is_err());
    let mut bad_plan = plan.clone();
    bad_plan.plan_hash = BuildPlanHash::from_hex(&"f".repeat(64)).unwrap();
    assert!(matches!(
        stages[1].verify_resume(&bad_plan, &graph),
        Err(BuildError::PlanMismatch(_)) | Err(BuildError::ResumeMismatch(_))
    ));

    // Duplicate result idempotency, conflicting output rejection, stale
    // authority/fencing/peer rejection, and no mutation on rejected events.
    let running = stages[4].clone();
    let result = {
        let mut output = outputs.clone();
        for evidence in &mut output {
            evidence.provenance.lease_id = Some(LeaseId::parse("lease-1").unwrap());
            evidence.provenance.fencing_token = Some(1);
        }
        let mut result = BuildStepResult::succeeded(
            graph.digest.clone(),
            StepId::parse("leaf").unwrap(),
            1,
            builder,
            output,
            BuildUsage::default(),
        );
        result.campaign_id = Some(CampaignId::parse("campaign-prop").unwrap());
        result.plan_hash = Some(plan.plan_hash.clone());
        result.lease_id = Some(LeaseId::parse("lease-1").unwrap());
        result.fencing_token = Some(1);
        result.authority_id = Some(AuthorityId::parse("authority-1").unwrap());
        result.authority_epoch = Some(1);
        result.authority_sequence = Some(1);
        result.tenant = Some("acme".into());
        result.trust_domain = Some("default".into());
        result.completed_at = at;
        result.sign(&key(2)).unwrap();
        result
    };
    let mut applied = running.clone();
    assert_eq!(
        applied.apply_step_result(&result, at).unwrap(),
        BuildEventOutcome::Applied
    );
    assert_eq!(
        applied.apply_step_result(&result, at).unwrap(),
        BuildEventOutcome::Duplicate
    );
    let mut conflict = result.clone();
    conflict.outputs[0].canonical_digest = CanonicalDigest::sha256_hex(&"e".repeat(64)).unwrap();
    conflict.builder_signature = None;
    conflict.sign(&key(2)).unwrap();
    let before = applied.clone();
    assert!(applied.apply_step_result(&conflict, at).is_err());
    assert_eq!(applied, before, "rejected result mutated campaign state");

    let stale_mutations: Vec<ResultMutation> = vec![
        Box::new(|r| r.graph_digest = GraphDigest::from_hex(&"9".repeat(64)).unwrap()),
        Box::new(|r| r.builder_node_id = node(9)),
        Box::new(|r| r.fencing_token = Some(99)),
        Box::new(|r| r.authority_epoch = Some(0)),
        Box::new(|r| r.authority_epoch = Some(2)),
        Box::new(|r| r.authority_sequence = Some(9)),
        Box::new(|r| r.authority_id = Some(AuthorityId::parse("other-authority").unwrap())),
    ];
    for mutate in &stale_mutations {
        let mut stale = result.clone();
        mutate(&mut stale);
        stale.builder_signature = None;
        if stale.builder_node_id == node(9) {
            stale.sign(&key(9)).unwrap();
        } else {
            stale.sign(&key(2)).unwrap();
        }
        let mut model = running.clone();
        let snapshot = model.clone();
        assert!(model.apply_step_result(&stale, at).is_err());
        assert_eq!(model, snapshot, "rejected stale result mutated state");
    }

    // Lease expiry: expired lease moves step to Retrying; late old result is
    // rejected; new lease must advance sequence/fencing; old token cannot be
    // reused.
    let mut expiring = stages[3].clone();
    let expired = expiring
        .expire_leases(at + chrono::Duration::seconds(200), 60)
        .unwrap();
    assert_eq!(expired, vec![LeaseId::parse("lease-1").unwrap()]);
    let leaf = &expiring.steps[&StepId::parse("leaf").unwrap()];
    assert_eq!(leaf.status, BuildStepStatus::Retrying);
    assert!(leaf.active_lease.is_none());
    assert_eq!(expiring.leases[0].status, BuildLeaseRecordStatus::Expired);
    let late = {
        let mut late = result.clone();
        late.lease_id = Some(LeaseId::parse("lease-1").unwrap());
        late.fencing_token = Some(1);
        late.builder_signature = None;
        late.sign(&key(2)).unwrap();
        late
    };
    let snapshot = expiring.clone();
    assert!(expiring.apply_step_result(&late, at).is_err());
    assert_eq!(expiring, snapshot);
    assert!(matches!(
        expiring.apply_event(BuildStateEvent::LeaseIssued {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-reuse").unwrap(),
            coordinator_node_id: coord,
            builder_node_id: builder,
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            expires_at: at + chrono::Duration::seconds(60),
            at,
        }),
        Err(BuildError::StaleFencing(_))
    ));
    expiring
        .apply_event(BuildStateEvent::LeaseIssued {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-2").unwrap(),
            coordinator_node_id: coord,
            builder_node_id: builder,
            authority_epoch: 1,
            authority_sequence: 2,
            fencing_token: 2,
            expires_at: at + chrono::Duration::seconds(60),
            at,
        })
        .unwrap();
    // Renewal extends within maximum TTL; invalid/fencing-wrong extensions fail.
    let extended = expiring
        .extend_lease(
            &LeaseId::parse("lease-2").unwrap(),
            2,
            at + chrono::Duration::seconds(120),
            3600,
            at,
        )
        .unwrap();
    assert_eq!(extended, at + chrono::Duration::seconds(120));
    assert!(expiring
        .extend_lease(
            &LeaseId::parse("lease-2").unwrap(),
            99,
            at + chrono::Duration::seconds(180),
            3600,
            at,
        )
        .is_err());
    assert!(expiring
        .extend_lease(
            &LeaseId::parse("lease-2").unwrap(),
            2,
            at + chrono::Duration::seconds(30),
            3600,
            at,
        )
        .is_err());
    assert!(expiring
        .extend_lease(
            &LeaseId::parse("lease-2").unwrap(),
            2,
            at + chrono::Duration::seconds(20_000),
            3600,
            at,
        )
        .is_err());
    assert!(expiring
        .expire_leases(at + chrono::Duration::seconds(90), 0)
        .unwrap()
        .is_empty());
    expiring.validate().unwrap();

    // Cancel vs completion races.
    let mut cancelled = stages[3].clone();
    assert_eq!(
        cancelled
            .apply_event(BuildStateEvent::CampaignCancelled {
                detail: Some("operator".into()),
                at,
            })
            .unwrap(),
        BuildEventOutcome::Applied
    );
    assert_eq!(cancelled.phase, BuildCampaignPhase::Cancelled);
    assert_eq!(
        cancelled.steps[&StepId::parse("leaf").unwrap()].status,
        BuildStepStatus::Cancelled
    );
    assert_eq!(
        cancelled.leases[0].status,
        BuildLeaseRecordStatus::Cancelled
    );
    assert_eq!(
        cancelled
            .apply_event(BuildStateEvent::CampaignCancelled { detail: None, at })
            .unwrap(),
        BuildEventOutcome::Duplicate
    );
    assert!(cancelled
        .apply_event(BuildStateEvent::CampaignCompleted { at })
        .is_err());
    assert!(cancelled.apply_step_result(&result, at).is_err());
    let mut completed = stages.last().unwrap().clone();
    assert_eq!(
        completed
            .apply_event(BuildStateEvent::CampaignCompleted { at })
            .unwrap(),
        BuildEventOutcome::Duplicate
    );
    assert!(completed
        .apply_event(BuildStateEvent::CampaignCancelled { detail: None, at })
        .is_err());

    // Epoch takeover simulation: bump epoch, cancel old leases, new lease at
    // epoch 2; old fencing result is rejected, old epoch leases are refused.
    let mut takeover = stages[3].clone();
    takeover.authority_epoch = 2;
    takeover.authority_sequence = 0;
    for record in &mut takeover.leases {
        if record.status.is_active() {
            record.status = BuildLeaseRecordStatus::Cancelled;
        }
    }
    for step in takeover.steps.values_mut() {
        if step.status.has_active_lease() {
            step.status = BuildStepStatus::Retrying;
            step.active_lease = None;
        }
    }
    takeover
        .apply_event(BuildStateEvent::LeaseIssued {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-epoch-2").unwrap(),
            coordinator_node_id: coord,
            builder_node_id: builder,
            authority_epoch: 2,
            authority_sequence: 1,
            fencing_token: 2,
            expires_at: at + chrono::Duration::seconds(60),
            at,
        })
        .unwrap();
    assert!(matches!(
        takeover.apply_event(BuildStateEvent::LeaseIssued {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-old-epoch").unwrap(),
            coordinator_node_id: coord,
            builder_node_id: builder,
            authority_epoch: 1,
            authority_sequence: 9,
            fencing_token: 9,
            expires_at: at + chrono::Duration::seconds(60),
            at,
        }),
        Err(BuildError::AuthorityLost(_))
    ));
    assert!(takeover.apply_step_result(&result, at).is_err());
    takeover.validate().unwrap();
}

#[test]
fn builder_private_state_replay_fencing_progress_and_history_invariants() {
    let coord = key(1);
    let builder = key(2);
    let issued = from_unix_secs(1_700_000_000);
    let now = from_unix_secs(1_700_000_010);
    let lease = |id: &str, epoch: u64, sequence: u64, token: u64, nonce: u8| -> BuildLease {
        let mut lease = BuildLease {
            schema_version: BUILD_LEASE_SCHEMA_VERSION,
            lease_id: LeaseId::parse(id).unwrap(),
            campaign_id: CampaignId::parse("campaign-1").unwrap(),
            plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
            graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
            steps: vec![BuildLeaseStep {
                step_id: StepId::parse("leaf").unwrap(),
                attempt: 1,
                action_digest: ArtifactHash::of_bytes(b"action"),
                input_digests: Vec::new(),
                requirements: BuildRequirements::default(),
            }],
            input_refs: Vec::new(),
            verification: VerificationMode::TrustedBuilder,
            coordinator_node_id: coord.node_id(),
            builder_node_id: builder.node_id(),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: epoch,
            authority_sequence: sequence,
            fencing_token: token,
            nonce: Nonce::from_bytes([nonce; 32]),
            issued_at: issued,
            expires_at: issued + chrono::Duration::seconds(60),
            policy_constraints: BTreeMap::new(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            graph_ref: None,
            signature: None,
        };
        lease.sign(&coord).unwrap();
        lease
    };
    let result = |lease: &BuildLease| -> BuildStepResult {
        let digest = CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap();
        let mut evidence = BuildOutputEvidence {
            output: OutputName::parse("out").unwrap(),
            reference: BuildContentRef::Artifact(ArtifactRef {
                content_hash: ArtifactHash::of_bytes(b"out"),
                size_bytes: 3,
                artifact_id: Some("artifact-out".into()),
                native_locator: None,
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            canonical_digest: digest,
            provenance: BuildProvenance {
                step_id: StepId::parse("leaf").unwrap(),
                graph_digest: lease.graph_digest.clone(),
                builder_node_id: builder.node_id(),
                adapter_id: adapter(),
                action_digest: lease.steps[0].action_digest,
                input_digests: Vec::new(),
                lease_id: Some(lease.lease_id.clone()),
                fencing_token: Some(lease.fencing_token),
            },
            verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
            builder_signature: None,
        };
        evidence.sign(&builder).unwrap();
        let mut result = BuildStepResult::succeeded(
            lease.graph_digest.clone(),
            StepId::parse("leaf").unwrap(),
            1,
            builder.node_id(),
            vec![evidence],
            BuildUsage::default(),
        );
        result.campaign_id = Some(lease.campaign_id.clone());
        result.plan_hash = Some(lease.plan_hash.clone());
        result.lease_id = Some(lease.lease_id.clone());
        result.fencing_token = Some(lease.fencing_token);
        result.authority_id = Some(lease.authority_id.clone());
        result.authority_epoch = Some(lease.authority_epoch);
        result.authority_sequence = Some(lease.authority_sequence);
        result.completed_at = now;
        result.sign(&builder).unwrap();
        result
    };

    let mut state = BuildBuilderState::new(builder.node_id());
    // Wrong builder target is rejected before mutation.
    let wrong = {
        let mut wrong = lease("lease-wrong", 1, 1, 1, 1);
        wrong.builder_node_id = node(9);
        wrong.signature = None;
        wrong.sign(&coord).unwrap();
        wrong
    };
    assert!(state.accept_lease(wrong, now).is_err());
    assert_eq!(state.active_slots(), 0);

    let l1 = lease("lease-1", 1, 1, 1, 1);
    assert_eq!(
        state.accept_lease(l1.clone(), now).unwrap(),
        LeaseAcceptOutcome::Applied
    );
    assert_eq!(
        state.accept_lease(l1.clone(), now).unwrap(),
        LeaseAcceptOutcome::Duplicate
    );
    // Nonce replay with another lease id, stale sequence/fencing, and expired
    // lease are all rejected without changing state.
    let snapshot = state.clone();
    assert!(state
        .accept_lease(lease("lease-replay", 1, 2, 2, 1), now)
        .is_err());
    assert!(state
        .accept_lease(lease("lease-stale-seq", 1, 1, 2, 2), now)
        .is_err());
    assert!(state
        .accept_lease(lease("lease-stale-token", 1, 2, 1, 3), now)
        .is_err());
    let expired = lease("lease-expired", 1, 5, 5, 4);
    assert!(state
        .accept_lease(expired, issued + chrono::Duration::seconds(200))
        .is_err());
    let mut wrong_id = lease("lease-conflict", 1, 2, 2, 5);
    wrong_id.builder_node_id = node(8);
    wrong_id.signature = None;
    wrong_id.sign(&coord).unwrap();
    assert!(state.accept_lease(wrong_id, now).is_err());
    assert_eq!(state, snapshot);

    state.mark_running(&l1.lease_id, now).unwrap();
    assert!(state.mark_running(&l1.lease_id, now).is_ok());
    // Progress/renewal is monotonic and fenced.
    assert!(state
        .record_progress(&l1.lease_id, 99, 1, None, now)
        .is_err());
    state
        .record_progress(
            &l1.lease_id,
            1,
            1,
            Some(issued + chrono::Duration::seconds(120)),
            now,
        )
        .unwrap();
    assert!(state
        .record_progress(&l1.lease_id, 1, 1, None, now)
        .is_err());
    state
        .record_progress(
            &l1.lease_id,
            1,
            2,
            Some(issued + chrono::Duration::seconds(90)),
            now,
        )
        .unwrap();
    assert_eq!(
        state.lease(&l1.lease_id).unwrap().lease.expires_at,
        issued + chrono::Duration::seconds(120),
        "renewal must not shorten the lease"
    );

    let r1 = result(&l1);
    let completed = state.clone();
    let mut wrong_result = r1.clone();
    wrong_result.fencing_token = Some(9);
    wrong_result.builder_signature = None;
    wrong_result.sign(&builder).unwrap();
    assert!(state.complete_result(wrong_result, now).is_err());
    assert_eq!(state, completed);
    state.complete_result(r1.clone(), now).unwrap();
    assert_eq!(state.unacked_results(), vec![r1.clone()]);
    assert!(state
        .mark_result_acked(&l1.lease_id, &l1.steps[0].step_id, 1, 99, now)
        .is_err());
    state
        .mark_result_acked(&l1.lease_id, &l1.steps[0].step_id, 1, 1, now)
        .unwrap();
    assert!(state.unacked_results().is_empty());
    assert_eq!(
        state.lease(&l1.lease_id).unwrap().status,
        BuilderLeaseStatus::Completed
    );
    state.validate().unwrap();

    // Higher after cancellation/result completion must still advance
    // epoch/sequence/fencing; duplicate result for a completed lease conflicts
    // when different.
    let l2 = lease("lease-2", 1, 2, 2, 6);
    state.accept_lease(l2.clone(), now).unwrap();
    state.mark_running(&l2.lease_id, now).unwrap();
    let r2 = result(&l2);
    state.complete_result(r2.clone(), now).unwrap();
    let mut conflicting = r2.clone();
    conflicting.outputs[0].canonical_digest = CanonicalDigest::sha256_hex(&"c".repeat(64)).unwrap();
    conflicting.outputs[0].builder_signature = None;
    conflicting.outputs[0].sign(&builder).unwrap();
    conflicting.builder_signature = None;
    conflicting.sign(&builder).unwrap();
    assert!(state.complete_result(conflicting, now).is_err());
    assert_eq!(state.complete_result(r2.clone(), now).unwrap(), ());
    let l3 = lease("lease-3", 2, 1, 1, 7);
    state.accept_lease(l3.clone(), now).unwrap();
    state.mark_running(&l3.lease_id, now).unwrap();
    // Stale epoch lease after epoch 2 is rejected; cancellation fencing must match.
    assert!(state
        .accept_lease(lease("lease-old-epoch", 1, 9, 9, 8), now)
        .is_err());
    assert!(state.cancel_lease(&l3.lease_id, 99, now, None).is_err());
    state
        .cancel_lease(&l3.lease_id, l3.fencing_token, now, Some("stop".into()))
        .unwrap();
    assert_eq!(state.active_slots(), 0);
    state.validate().unwrap();

    // History bounds: repeated completed/acked leases are pruned while
    // unacknowledged results are retained.
    let mut bounded = BuildBuilderState::new(builder.node_id());
    let mut sequence = 0u64;
    let mut token = 0u64;
    for index in 0..(MAX_BUILDER_LEASE_HISTORY + 8) {
        sequence += 1;
        token += 1;
        let mut l = lease(&format!("lease-bound-{index}"), 1, sequence, token, 0);
        let mut nonce_bytes = [0u8; 32];
        nonce_bytes[..8].copy_from_slice(&(index as u64 + 1).to_le_bytes());
        nonce_bytes[8] = ((index % 250) + 1) as u8;
        l.nonce = Nonce::from_bytes(nonce_bytes);
        l.signature = None;
        l.sign(&coord).unwrap();
        bounded.accept_lease(l.clone(), now).unwrap();
        if index == MAX_BUILDER_LEASE_HISTORY + 7 {
            break;
        }
        bounded.mark_running(&l.lease_id, now).unwrap();
        let r = result(&l);
        bounded.complete_result(r, now).unwrap();
        bounded
            .mark_result_acked(&l.lease_id, &l.steps[0].step_id, 1, l.fencing_token, now)
            .unwrap();
    }
    assert!(bounded.leases.len() <= MAX_BUILDER_LEASE_HISTORY);
    bounded.validate().unwrap();

    // Corrupt builder state invariants are rejected.
    let mut duplicate = bounded.clone();
    let dup = duplicate.leases[0].clone();
    duplicate.leases.push(dup);
    assert!(duplicate.validate().is_err());
    let mut bad_schema = bounded.clone();
    bad_schema.schema_version = 99;
    assert!(bad_schema.validate().is_err());
}

fn evidence_with_digest(
    step_id: &str,
    builder: NodeId,
    nibble: char,
    verification: VerificationRecord,
) -> BuildOutputEvidence {
    BuildOutputEvidence {
        output: OutputName::parse("out").unwrap(),
        reference: BuildContentRef::Artifact(ArtifactRef {
            content_hash: ArtifactHash::of_bytes(b"out"),
            size_bytes: 3,
            artifact_id: Some("artifact-out".into()),
            native_locator: None,
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        }),
        canonical_digest: CanonicalDigest::sha256_hex(&nibble.to_string().repeat(64)).unwrap(),
        provenance: BuildProvenance {
            step_id: StepId::parse(step_id).unwrap(),
            graph_digest: GraphDigest::from_hex(&"a".repeat(64)).unwrap(),
            builder_node_id: builder,
            adapter_id: adapter(),
            action_digest: ArtifactHash::of_bytes(b"action"),
            input_digests: Vec::new(),
            lease_id: None,
            fencing_token: None,
        },
        verification,
        builder_signature: None,
    }
}

#[test]
fn rebuild_verify_comparison_and_quarantine_never_activate_on_mismatch() {
    let digest = |output: &str, nibble: char| CanonicalOutputDigest {
        output: OutputName::parse(output).unwrap(),
        digest: CanonicalDigest::sha256_hex(&nibble.to_string().repeat(64)).unwrap(),
    };
    // Comparison requires identical output sets and every digest; ordering and
    // duplicates are normalized, conflicting duplicates are typed failures.
    compare_rebuild_digests(
        &[digest("out", 'a'), digest("dev", 'b')],
        &[digest("dev", 'b'), digest("out", 'a')],
    )
    .unwrap();
    compare_rebuild_digests(
        &[digest("out", 'a'), digest("out", 'a')],
        &[digest("out", 'a')],
    )
    .unwrap();
    for (first, second) in [
        (vec![digest("out", 'a')], vec![digest("out", 'b')]),
        (
            vec![digest("out", 'a')],
            vec![digest("out", 'a'), digest("dev", 'b')],
        ),
        (
            vec![digest("out", 'a'), digest("dev", 'b')],
            vec![digest("out", 'a')],
        ),
        (vec![digest("out", 'a')], vec![digest("dev", 'a')]),
    ] {
        assert!(matches!(
            compare_rebuild_digests(&first, &second),
            Err(BuildError::VerificationFailed(_))
        ));
    }
    assert!(matches!(
        normalize_output_digests(&[digest("out", 'a'), digest("out", 'b')]),
        Err(BuildError::VerificationFailed(_))
    ));
    assert!(matches!(
        digests_from_evidence(&[]),
        Err(BuildError::VerificationFailed(_))
    ));
    let evidence_digests = digests_from_evidence(&[evidence_with_digest(
        "leaf",
        node(1),
        'a',
        VerificationRecord::verified(VerificationMode::RebuildVerify),
    )])
    .unwrap();
    assert_eq!(evidence_digests.len(), 1);

    // Rebuild-verify state machine: first result pending, independent second
    // builder required, mismatch fails/quarantines with no Done/Verified.
    let graph = make_graph(vec![base_step("leaf")]);
    let plan = plan_for(&graph);
    let at = from_unix_secs(1_700_000_001);
    let coord = node(1);
    let first_builder = node(2);
    let second_builder = node(3);
    let mut state = state_for(&graph, &plan);
    state
        .apply_event(BuildStateEvent::CampaignStarted { at })
        .unwrap();
    state
        .apply_event(BuildStateEvent::StepReady {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        })
        .unwrap();
    let issue = |state: &mut BuildCampaignState,
                 lease_id: &str,
                 builder: NodeId,
                 sequence: u64,
                 token: u64| {
        state
            .apply_event(BuildStateEvent::LeaseIssued {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse(lease_id).unwrap(),
                coordinator_node_id: coord,
                builder_node_id: builder,
                authority_epoch: 1,
                authority_sequence: sequence,
                fencing_token: token,
                expires_at: at + chrono::Duration::seconds(60),
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::LeaseAccepted {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse(lease_id).unwrap(),
                fencing_token: token,
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::StepRunning {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse(lease_id).unwrap(),
                fencing_token: token,
                at,
            })
            .unwrap();
    };
    issue(&mut state, "lease-1", first_builder, 1, 1);
    let first_outputs = vec![evidence_with_digest(
        "leaf",
        first_builder,
        'a',
        VerificationRecord::pending(VerificationMode::RebuildVerify, "awaiting"),
    )];
    state
        .apply_event(BuildStateEvent::StepOutputAvailable {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-1").unwrap(),
            fencing_token: 1,
            outputs: first_outputs.clone(),
            usage: BuildUsage::default(),
            at,
        })
        .unwrap();
    let first_digests = vec![digest("out", 'a')];
    state
        .apply_event(BuildStateEvent::StepRebuildPending {
            step_id: StepId::parse("leaf").unwrap(),
            first_builder_node_id: first_builder,
            first_attempt: 1,
            first_lease_id: Some(LeaseId::parse("lease-1").unwrap()),
            first_fencing_token: Some(1),
            outputs: first_outputs.clone(),
            digests: first_digests.clone(),
            at,
        })
        .unwrap();
    let step = &state.steps[&StepId::parse("leaf").unwrap()];
    assert_eq!(step.status, BuildStepStatus::Ready);
    assert!(step.outputs.is_empty());
    assert_eq!(
        step.rebuild_verify.as_ref().unwrap().phase,
        RebuildVerifyPhase::AwaitingSecond
    );
    // Duplicate pending is idempotent; conflicting pending fails.
    assert_eq!(
        state
            .apply_event(BuildStateEvent::StepRebuildPending {
                step_id: StepId::parse("leaf").unwrap(),
                first_builder_node_id: first_builder,
                first_attempt: 1,
                first_lease_id: Some(LeaseId::parse("lease-1").unwrap()),
                first_fencing_token: Some(1),
                outputs: first_outputs.clone(),
                digests: first_digests.clone(),
                at,
            })
            .unwrap(),
        BuildEventOutcome::Duplicate
    );
    assert!(state
        .apply_event(BuildStateEvent::StepRebuildPending {
            step_id: StepId::parse("leaf").unwrap(),
            first_builder_node_id: first_builder,
            first_attempt: 2,
            first_lease_id: None,
            first_fencing_token: None,
            outputs: first_outputs.clone(),
            digests: first_digests.clone(),
            at,
        })
        .is_err());

    // Second builder produces a mismatching canonical digest: comparison fails
    // and the step is quarantined as Failed (never Verified/Done/Consumed).
    issue(&mut state, "lease-2", second_builder, 2, 2);
    let second_outputs = vec![evidence_with_digest(
        "leaf",
        second_builder,
        'b',
        VerificationRecord::pending(VerificationMode::RebuildVerify, "awaiting"),
    )];
    state
        .apply_event(BuildStateEvent::StepOutputAvailable {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-2").unwrap(),
            fencing_token: 2,
            outputs: second_outputs.clone(),
            usage: BuildUsage::default(),
            at,
        })
        .unwrap();
    let mismatch = compare_rebuild_digests(&first_digests, &[digest("out", 'b')]);
    assert!(matches!(&mismatch, Err(BuildError::VerificationFailed(_))));
    let failure = BuildFailure::from_error(&mismatch.unwrap_err());
    state
        .apply_event(BuildStateEvent::StepFailed {
            step_id: StepId::parse("leaf").unwrap(),
            failure: failure.clone(),
            at,
        })
        .unwrap();
    let step = &state.steps[&StepId::parse("leaf").unwrap()];
    assert_eq!(step.status, BuildStepStatus::Failed);
    assert!(step.verification.is_none());
    state
        .apply_event(BuildStateEvent::CampaignFailed { failure, at })
        .unwrap();
    assert_eq!(state.phase, BuildCampaignPhase::Failed);
    state.validate().unwrap();

    // Matching independent rebuild verifies and preserves first outputs; same
    // second builder is rejected; duplicates are idempotent.
    let mut matched = state_for(&graph, &plan);
    matched
        .apply_event(BuildStateEvent::CampaignStarted { at })
        .unwrap();
    matched
        .apply_event(BuildStateEvent::StepReady {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        })
        .unwrap();
    issue(&mut matched, "lease-1", first_builder, 1, 1);
    matched
        .apply_event(BuildStateEvent::StepOutputAvailable {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-1").unwrap(),
            fencing_token: 1,
            outputs: first_outputs.clone(),
            usage: BuildUsage::default(),
            at,
        })
        .unwrap();
    matched
        .apply_event(BuildStateEvent::StepRebuildPending {
            step_id: StepId::parse("leaf").unwrap(),
            first_builder_node_id: first_builder,
            first_attempt: 1,
            first_lease_id: Some(LeaseId::parse("lease-1").unwrap()),
            first_fencing_token: Some(1),
            outputs: first_outputs.clone(),
            digests: first_digests.clone(),
            at,
        })
        .unwrap();
    // A pending record cannot be verified directly; second result needed.
    assert!(matches!(
        matched.apply_event(BuildStateEvent::StepVerified {
            step_id: StepId::parse("leaf").unwrap(),
            verification: VerificationRecord::verified(VerificationMode::RebuildVerify),
            at,
        }),
        Err(BuildError::StateInconsistent(_))
    ));
    issue(&mut matched, "lease-2", second_builder, 2, 2);
    matched
        .apply_event(BuildStateEvent::StepOutputAvailable {
            step_id: StepId::parse("leaf").unwrap(),
            lease_id: LeaseId::parse("lease-2").unwrap(),
            fencing_token: 2,
            outputs: second_outputs.clone(),
            usage: BuildUsage::default(),
            at,
        })
        .unwrap();
    let verification = VerificationRecord::verified(VerificationMode::RebuildVerify);
    let snapshot = matched.clone();
    assert!(matches!(
        matched.apply_event(BuildStateEvent::StepRebuildVerified {
            step_id: StepId::parse("leaf").unwrap(),
            outputs: first_outputs.clone(),
            second_builder_node_id: first_builder,
            verification: verification.clone(),
            at,
        }),
        Err(BuildError::VerificationFailed(_))
    ));
    assert_eq!(
        matched, snapshot,
        "rejected same-builder verification mutated state"
    );
    matched
        .apply_event(BuildStateEvent::StepRebuildVerified {
            step_id: StepId::parse("leaf").unwrap(),
            outputs: first_outputs.clone(),
            second_builder_node_id: second_builder,
            verification: verification.clone(),
            at,
        })
        .unwrap();
    assert_eq!(
        matched
            .apply_event(BuildStateEvent::StepRebuildVerified {
                step_id: StepId::parse("leaf").unwrap(),
                outputs: first_outputs.clone(),
                second_builder_node_id: second_builder,
                verification,
                at,
            })
            .unwrap(),
        BuildEventOutcome::Duplicate
    );
    let step = &matched.steps[&StepId::parse("leaf").unwrap()];
    assert_eq!(step.status, BuildStepStatus::Verified);
    assert_eq!(step.outputs.len(), 1);
    assert_eq!(step.outputs[0].provenance.builder_node_id, first_builder);
    let record = step.rebuild_verify.as_ref().unwrap();
    assert_eq!(record.phase, RebuildVerifyPhase::Matched);
    assert_eq!(record.second_builder_node_id, Some(second_builder));
    matched
        .apply_event(BuildStateEvent::StepConsumed {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        })
        .unwrap();
    matched
        .apply_event(BuildStateEvent::StepDone {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        })
        .unwrap();
    matched
        .apply_event(BuildStateEvent::CampaignCompleted { at })
        .unwrap();
    matched.validate().unwrap();

    // Cache evaluation never trusts untrusted/unverifiable rebuild presence.
    let mut step = base_step("leaf");
    step.requirements.rebuild_verifiability = RebuildVerifiability::NotSupported;
    let presence = vec![CachedOutputPresence {
        output: OutputName::parse("out").unwrap(),
        present: true,
        canonical_digest: Some(CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap()),
        reference: Some(BuildContentRef::Artifact(ArtifactRef {
            content_hash: ArtifactHash::of_bytes(b"out"),
            size_bytes: 3,
            artifact_id: Some("a".into()),
            native_locator: None,
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        })),
        trusted: true,
        verification: Some(VerificationRecord::verified(
            VerificationMode::RebuildVerify,
        )),
    }];
    assert!(matches!(
        evaluate_cached_outputs(&step, &presence, VerificationMode::RebuildVerify),
        Err(BuildError::VerificationUnsupported(_))
    ));
    step.requirements.rebuild_verifiability = RebuildVerifiability::Comparable;
    assert!(matches!(
        evaluate_cached_outputs(&step, &presence, VerificationMode::RebuildVerify),
        Ok(CacheDecision::UseCached(_))
    ));
    let mut untrusted = presence.clone();
    untrusted[0].trusted = false;
    assert!(matches!(
        evaluate_cached_outputs(&step, &untrusted, VerificationMode::RebuildVerify),
        Ok(CacheDecision::Rebuild(_))
    ));
}

#[test]
fn build_content_ref_store_closure_encoding_and_cached_outputs_are_distinct() {
    let builder = node(7);
    let closure = StoreClosureRef {
        root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
        closure_digest: ArtifactHash::of_bytes(b"closure-digest"),
        source_node_id: builder,
        source_ticket: Some("nod-iroh:v1:source".into()),
    };
    let artifact = ArtifactRef {
        content_hash: ArtifactHash::of_bytes(b"artifact"),
        size_bytes: 8,
        artifact_id: Some("artifact-1".into()),
        native_locator: None,
        manifest_hash: None,
        source_ticket: Some("nod-iroh:v1:source".into()),
        signatures: Vec::new(),
    };
    let store_ref = BuildContentRef::StoreClosure(closure.clone());
    let artifact_ref = BuildContentRef::Artifact(artifact.clone());
    store_ref.validate().unwrap();
    artifact_ref.validate().unwrap();
    assert!(store_ref.as_store_closure().is_some());
    assert!(store_ref.as_artifact().is_none());
    assert_eq!(store_ref.native_locator(), Some(closure.root.as_str()));
    assert_eq!(artifact_ref.native_locator(), None);
    assert_eq!(
        store_ref.input_digest(),
        CanonicalDigest::blake3_content(&closure.closure_digest)
    );
    assert_eq!(
        artifact_ref.input_digest(),
        CanonicalDigest::blake3_content(&artifact.content_hash)
    );
    let store_json = canonical_build_json(&store_ref).unwrap();
    let artifact_json = canonical_build_json(&artifact_ref).unwrap();
    assert!(String::from_utf8_lossy(&store_json).contains("\"kind\":\"store_closure\""));
    assert!(String::from_utf8_lossy(&artifact_json).contains("\"kind\":\"artifact\""));
    assert_ne!(store_json, artifact_json);
    // Round-trip through strict JSON preserves variant and fields.
    let decoded: BuildContentRef = serde_json::from_slice(&store_json).unwrap();
    assert_eq!(decoded, store_ref);
    // Invalid closure references fail validation fail-closed.
    let mut bad = closure.clone();
    bad.root = "/etc/passwd".into();
    assert!(BuildContentRef::StoreClosure(bad).validate().is_err());

    // Evidence signing binds the exact StoreClosure reference.
    let graph = make_graph(vec![base_step("leaf")]);
    let step = graph.steps[0].clone();
    let mut evidence = BuildOutputEvidence {
        output: step.outputs[0].name.clone(),
        reference: store_ref.clone(),
        canonical_digest: CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap(),
        provenance: BuildProvenance {
            step_id: step.id.clone(),
            graph_digest: graph.digest.clone(),
            builder_node_id: builder,
            adapter_id: adapter(),
            action_digest: step.action.action_digest().unwrap(),
            input_digests: vec![store_ref.input_digest()],
            lease_id: None,
            fencing_token: None,
        },
        verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
        builder_signature: None,
    };
    evidence.sign(&key(7)).unwrap();
    evidence.verify_signature().unwrap();
    let mut tampered = evidence.clone();
    if let BuildContentRef::StoreClosure(reference) = &mut tampered.reference {
        reference.closure_digest = ArtifactHash::of_bytes(b"tampered");
    }
    assert!(tampered.verify_signature().is_err());

    // Cached-output decisions accept trusted StoreClosure presence with
    // verified provenance and require rebuild when trust/verification is
    // absent.
    let mut cached_step = step;
    cached_step.requirements.rebuild_verifiability = RebuildVerifiability::Comparable;
    let presence = vec![CachedOutputPresence {
        output: cached_step.outputs[0].name.clone(),
        present: true,
        canonical_digest: Some(evidence.canonical_digest.clone()),
        reference: Some(store_ref),
        trusted: true,
        verification: Some(VerificationRecord::verified(
            VerificationMode::RebuildVerify,
        )),
    }];
    assert!(matches!(
        evaluate_cached_outputs(&cached_step, &presence, VerificationMode::RebuildVerify),
        Ok(CacheDecision::UseCached(_))
    ));
    assert!(matches!(
        evaluate_cached_outputs(&cached_step, &presence, VerificationMode::ContentAddressed),
        Err(BuildError::VerificationUnsupported(_))
    ));
    let mut untrusted = presence.clone();
    untrusted[0].trusted = false;
    assert!(matches!(
        evaluate_cached_outputs(&cached_step, &untrusted, VerificationMode::TrustedBuilder),
        Ok(CacheDecision::Rebuild(_))
    ));
    let mut missing_ref = presence;
    missing_ref[0].reference = None;
    assert!(matches!(
        evaluate_cached_outputs(&cached_step, &missing_ref, VerificationMode::TrustedBuilder),
        Ok(CacheDecision::Rebuild(_))
    ));
}
