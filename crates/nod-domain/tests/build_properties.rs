//! Deterministic property-style tests for build graph digests, plan hashes,
//! scheduler readiness and campaign state monotonicity.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use nod_domain::artifact::ArtifactHash;
use nod_domain::build::descriptor::{
    ActionKind, AuthorityId, BuildRequirements, BuildSystemId, CandidateId, FeatureLabel,
    IsolationPolicy, NetworkPolicy, OutputName, PlatformLabel, StepId, VerificationMode,
};
use nod_domain::build::error::BuildError;
use nod_domain::build::model::{
    ActionEnvelope, ArtifactRef, BuildAuthorityPolicy, BuildContentRef, BuildFallback, BuildGraph,
    BuildInput, BuildOutputEvidence, BuildOutputSpec, BuildProvenance, BuildStep, CanonicalDigest,
    GraphDigest, OutputRef, SourcePin, VerificationRecord,
};
use nod_domain::build::plan::{
    BuildBatchingPolicy, BuildCandidate, BuildPlan, BuildPlanLimits, BuildTrustPolicy,
};
use nod_domain::build::scheduler::ready_steps;
use nod_domain::build::state::{
    BuildCampaignState, BuildEventOutcome, BuildStateEvent, BuildStepStatus,
};
use nod_domain::identity::NodeId;
use nod_domain::time::from_unix_secs;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, max: u64) -> u64 {
        if max == 0 {
            0
        } else {
            self.next() % max
        }
    }
}

fn node_id(seed: u8) -> NodeId {
    nod_domain::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id()
}

fn adapter() -> BuildSystemId {
    BuildSystemId::parse("prop").unwrap()
}

fn output(name: &str) -> BuildOutputSpec {
    BuildOutputSpec {
        name: OutputName::parse(name).unwrap(),
        expected_identity: None,
        verification_hints: BTreeMap::new(),
    }
}

fn random_graph(rng: &mut Rng) -> BuildGraph {
    let count = (rng.range(6) + 1) as usize;
    let mut steps = Vec::new();
    for index in 0..count {
        let id = format!("step-{index}");
        let mut inputs = Vec::new();
        let mut deps = Vec::new();
        for dep in 0..index {
            if rng.range(3) == 0 {
                deps.push(StepId::parse(&format!("step-{dep}")).unwrap());
                inputs.push(BuildInput::StepOutput {
                    step_id: StepId::parse(&format!("step-{dep}")).unwrap(),
                    output: OutputName::parse("out").unwrap(),
                });
            }
        }
        let mut requirements =
            BuildRequirements::for_platform(PlatformLabel::parse("prop-linux").unwrap());
        if rng.range(2) == 0 {
            requirements
                .features
                .push(FeatureLabel::parse("feat-a").unwrap());
        }
        if rng.range(2) == 0 {
            requirements
                .features
                .push(FeatureLabel::parse("feat-b").unwrap());
        }
        requirements.slots = (rng.range(3) + 1) as u32;
        let payload = format!("{id}:{}", rng.next()).into_bytes();
        steps.push(BuildStep {
            id: StepId::parse(&id).unwrap(),
            action: ActionEnvelope::new(
                adapter(),
                ActionKind::parse("prop.action").unwrap(),
                1,
                payload,
            )
            .unwrap(),
            inputs,
            depends_on: deps,
            outputs: vec![output("out"), output("dev")],
            requirements,
            metadata: BTreeMap::new(),
        });
    }
    let root = StepId::parse(&format!("step-{}", count - 1)).unwrap();
    let mut metadata = BTreeMap::new();
    metadata.insert("k".into(), "v".into());
    BuildGraph::new(
        SourcePin::pinned("rev-prop", None, Some("/prop-source".into())).unwrap(),
        adapter(),
        "1",
        1,
        steps,
        vec![
            OutputRef {
                step_id: root.clone(),
                output: OutputName::parse("out").unwrap(),
            },
            OutputRef {
                step_id: root,
                output: OutputName::parse("dev").unwrap(),
            },
        ],
        metadata,
        Some(BuildFallback::single_builder_closure("marker")),
    )
    .unwrap()
}

fn candidate(id: &str, seed: u8) -> BuildCandidate {
    BuildCandidate {
        candidate_id: CandidateId::parse(id).unwrap(),
        node_id: Some(node_id(seed)),
        local: false,
        kind: Some("pool_host".into()),
        selector: None,
        adapters: vec![adapter()],
        platforms: vec![PlatformLabel::parse("prop-linux").unwrap()],
        features: vec![
            FeatureLabel::parse("feat-a").unwrap(),
            FeatureLabel::parse("feat-b").unwrap(),
        ],
        verification_modes: vec![VerificationMode::TrustedBuilder],
        isolation: vec![IsolationPolicy::Sandboxed],
        network_policies: vec![NetworkPolicy::None],
        max_slots: 4,
        metadata: BTreeMap::new(),
    }
}

fn plan_for(graph: &BuildGraph) -> BuildPlan {
    let trust = BuildTrustPolicy {
        trusted_builder_node_ids: vec![node_id(1), node_id(2)],
        ..BuildTrustPolicy::default()
    };
    BuildPlan::new(
        graph.source.clone(),
        adapter(),
        "1",
        1,
        graph.digest.clone(),
        graph.targets.clone(),
        VerificationMode::TrustedBuilder,
        vec!["tag:b".into(), "local".into(), "tag:b".into()],
        vec![candidate("a", 1), candidate("b", 2)],
        trust,
        BuildAuthorityPolicy {
            authority_id: AuthorityId::parse("prop-authority").unwrap(),
            scope: vec!["scope-b".into(), "scope-a".into(), "scope-a".into()],
            tenant: None,
            trust_domain: None,
        },
        BuildPlanLimits::default(),
        BTreeMap::new(),
    )
    .unwrap()
}

#[test]
fn graph_digest_is_invariant_under_all_unordered_permutations() {
    for seed in 1..=30u64 {
        let mut rng = Rng::new(seed);
        let graph = random_graph(&mut rng);
        graph.validate().unwrap();
        let digest = graph.digest.clone();
        let order = graph.deterministic_step_order().unwrap();
        assert_eq!(order.len(), graph.steps.len());

        // Reverse/permute unordered collections; digest must stay identical.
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
        if let Some(fallback) = &mut permuted.fallback {
            fallback.detail = Some("marker".into());
        }
        permuted.normalize();
        assert_eq!(permuted.compute_digest().unwrap(), digest);

        // Tampering with one action payload changes the digest and fails
        // verification against the stored digest.
        let mut tampered = graph.clone();
        if let Some(step) = tampered.steps.first_mut() {
            step.action = ActionEnvelope::new(
                adapter(),
                ActionKind::parse("prop.action").unwrap(),
                1,
                b"changed".to_vec(),
            )
            .unwrap();
        }
        tampered.normalize();
        assert_ne!(tampered.compute_digest().unwrap(), digest);
        assert!(matches!(
            tampered.verify_digest(),
            Err(BuildError::GraphInvalid(_))
        ));

        // Adding a cycle is rejected deterministically.
        if graph.steps.len() >= 2 {
            let mut cyclic = graph.clone();
            let first_id = cyclic.steps[0].id.clone();
            let last_id = cyclic.steps.last().unwrap().id.clone();
            let last = cyclic.steps.last_mut().unwrap();
            if !last.depends_on.contains(&first_id) {
                last.inputs.push(BuildInput::StepOutput {
                    step_id: first_id.clone(),
                    output: OutputName::parse("out").unwrap(),
                });
                last.depends_on.push(first_id);
            }
            last.normalize();
            let first = cyclic.steps.first_mut().unwrap();
            first.inputs.push(BuildInput::StepOutput {
                step_id: last_id.clone(),
                output: OutputName::parse("out").unwrap(),
            });
            first.depends_on.push(last_id);
            first.normalize();
            assert!(matches!(
                cyclic.validate_structure(),
                Err(BuildError::GraphInvalid(_))
            ));
        }
    }
}

#[test]
fn plan_hash_is_order_independent_and_sensitive_for_property_samples() {
    for seed in 1..=20u64 {
        let mut rng = Rng::new(seed);
        let graph = random_graph(&mut rng);
        let plan = plan_for(&graph);
        plan.validate().unwrap();
        plan.verify_against_graph(&graph).unwrap();

        let mut shuffled = plan.clone();
        shuffled.targets.reverse();
        shuffled.pool_selectors.reverse();
        shuffled.authority.scope.reverse();
        for candidate in &mut shuffled.candidates {
            candidate.features.reverse();
            candidate.platforms.reverse();
            candidate.verification_modes.reverse();
            candidate.network_policies.reverse();
        }
        shuffled.plan_hash = nod_domain::build::BuildPlanHash::from_hex(&"0".repeat(64)).unwrap();
        shuffled.plan_id.clear();
        assert_eq!(shuffled.compute_hash().unwrap(), plan.plan_hash);

        // Semantic candidate priority order affects the hash.
        let mut swapped = plan.clone();
        swapped.candidates.reverse();
        assert_ne!(swapped.compute_hash().unwrap(), plan.plan_hash);

        // Any deterministic plan field change affects the hash.
        let mut changed = plan.clone();
        match seed % 4 {
            0 => changed.verification = VerificationMode::ContentAddressed,
            1 => changed.limits.max_parallel += 1,
            2 => changed.graph_digest = GraphDigest::from_hex(&"c".repeat(64)).unwrap(),
            _ => changed.trust.require_signed_outputs = true,
        }
        assert_ne!(changed.compute_hash().unwrap(), plan.plan_hash);
        assert!(changed.verify_hash().is_err());
    }
}

fn state_for(graph: &BuildGraph, plan: &BuildPlan) -> BuildCampaignState {
    BuildCampaignState::from_plan(
        nod_domain::build::CampaignId::parse("campaign-prop").unwrap(),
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
    _cache: bool,
) -> Vec<BuildOutputEvidence> {
    step.outputs
        .iter()
        .map(|output| {
            let digest = CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap();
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
fn campaign_state_and_scheduler_remain_monotonic_under_random_event_order() {
    for seed in 1..=15u64 {
        let mut rng = Rng::new(seed);
        let graph = random_graph(&mut rng);
        let plan = plan_for(&graph);
        let mut state = state_for(&graph, &plan);
        state
            .apply_event(BuildStateEvent::CampaignStarted {
                at: from_unix_secs(1_700_000_001),
            })
            .unwrap();
        let builder = node_id(2);
        let mut lease_seq = 0u64;
        let mut fence = 0u64;
        let mut progressed = BTreeSet::new();
        let mut iterations = 0;
        while iterations < graph.steps.len() * 2 + 4 {
            iterations += 1;
            let ready = ready_steps(&graph, &state).unwrap();
            if ready.is_empty() {
                break;
            }
            let index = (rng.range(ready.len() as u64)) as usize;
            let step_id = ready[index].clone();
            let step = graph.step(&step_id).unwrap();
            let at = from_unix_secs(1_700_000_010 + iterations as u64);
            if rng.range(4) == 0 {
                // Cache skip path.
                let outputs = evidence_for(step, &graph, builder, true);
                state
                    .apply_event(BuildStateEvent::StepSkippedCached {
                        step_id: step_id.clone(),
                        outputs,
                        verification: VerificationRecord::verified(
                            VerificationMode::TrustedBuilder,
                        ),
                        detail: None,
                        at,
                    })
                    .unwrap();
                assert_eq!(state.steps[&step_id].status, BuildStepStatus::SkippedCached);
                progressed.insert(step_id);
                continue;
            }
            lease_seq += 1;
            fence += 1;
            let _ = state
                .apply_event(BuildStateEvent::StepReady {
                    step_id: step_id.clone(),
                    at,
                })
                .unwrap();
            state
                .apply_event(BuildStateEvent::LeaseIssued {
                    step_id: step_id.clone(),
                    lease_id: nod_domain::build::LeaseId::parse(&format!("lease-{lease_seq}"))
                        .unwrap(),
                    coordinator_node_id: node_id(1),
                    builder_node_id: builder,
                    authority_epoch: 1,
                    authority_sequence: lease_seq,
                    fencing_token: fence,
                    expires_at: at + chrono::Duration::seconds(60),
                    at,
                })
                .unwrap();
            let lease_id =
                nod_domain::build::LeaseId::parse(&format!("lease-{lease_seq}")).unwrap();
            state
                .apply_event(BuildStateEvent::StepRunning {
                    step_id: step_id.clone(),
                    lease_id: lease_id.clone(),
                    fencing_token: fence,
                    at,
                })
                .unwrap();
            let outputs = evidence_for(step, &graph, builder, false);
            let event = BuildStateEvent::StepOutputAvailable {
                step_id: step_id.clone(),
                lease_id: lease_id.clone(),
                fencing_token: fence,
                outputs: outputs.clone(),
                usage: Default::default(),
                at,
            };
            state.apply_event(event.clone()).unwrap();
            // Duplicate output event is idempotent.
            assert_eq!(
                state.apply_event(event).unwrap(),
                BuildEventOutcome::Duplicate
            );
            state
                .apply_event(BuildStateEvent::StepVerified {
                    step_id: step_id.clone(),
                    verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
                    at,
                })
                .unwrap();
            state
                .apply_event(BuildStateEvent::StepConsumed {
                    step_id: step_id.clone(),
                    at,
                })
                .unwrap();
            state
                .apply_event(BuildStateEvent::StepDone {
                    step_id: step_id.clone(),
                    at,
                })
                .unwrap();
            assert_eq!(state.steps[&step_id].status, BuildStepStatus::Done);
            progressed.insert(step_id);
            state.validate().unwrap();
        }
        // All terminal steps remain terminal and output-ready; validate passes.
        for step in state.steps.values() {
            if step.status.is_terminal() {
                assert!(step.status.outputs_ready());
            }
        }
        state.validate().unwrap();
        assert!(!progressed.is_empty());
        // Scheduler order is deterministic for identical state.
        assert_eq!(
            ready_steps(&graph, &state).unwrap(),
            ready_steps(&graph, &state).unwrap()
        );
        let _ = BuildBatchingPolicy::default();
    }
}
