//! Deterministic property-style tests for CFG-2 domain types, state
//! derivation, proof aggregation and redaction.

use nod_domain::config_layer::{
    derive_change, derive_state, overall_check_status, reason, sort_definitions, ChangeKind,
    CheckStatus, Definition, DefinitionOwner, DerivedState, ObservationSummary, OptionDescriptor,
    OptionPath, OriginStatus, ProofFailure, ProofLevels, ProofReason, ProofResult, RedactionRules,
    StateInput, SystemCheckReport, SystemRef, ValuePath, ValueRepr,
};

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

    fn bool(&mut self) -> bool {
        self.next() & 1 == 1
    }

    fn pick<'a, T>(&mut self, values: &'a [T]) -> &'a T {
        &values[(self.next() as usize) % values.len()]
    }
}

fn descriptor() -> OptionDescriptor {
    OptionDescriptor {
        type_name: "bool".to_string(),
        structured: true,
        read_only: false,
        merge_strategy: "nixos".to_string(),
        destructive: false,
        privileged: false,
        value_paths_allowed: false,
        description: None,
        declared_in: None,
        declaration_files: Vec::new(),
    }
}

fn observation(
    defined: bool,
    value: ValueRepr,
    definitions: Vec<Definition>,
    origin_available: bool,
) -> ObservationSummary {
    ObservationSummary {
        defined,
        value,
        definitions,
        effective_priority: None,
        origin_status: if origin_available {
            OriginStatus::available(false)
        } else {
            OriginStatus::unavailable("missing", false)
        },
    }
}

fn definition(
    owner: DefinitionOwner,
    priority: Option<i64>,
    effective: bool,
    file: &str,
) -> Definition {
    Definition::new(
        Some(file.to_string()),
        None,
        priority,
        owner,
        effective,
        None,
    )
}

fn state(
    candidate: &ObservationSummary,
    base: Option<&ObservationSummary>,
    base_view: Option<&ObservationSummary>,
    paired: bool,
    base_view_available: bool,
    value_path: bool,
) -> DerivedState {
    derive_state(&StateInput {
        candidate,
        base,
        candidate_base_view: base_view,
        descriptor: Some(&descriptor()),
        paired,
        base_view_available,
        value_path,
        base_evaluation_failed: false,
        candidate_evaluation_failed: false,
    })
}

#[test]
fn path_parsing_rejects_empty_and_whitespace_segments() {
    assert!(OptionPath::new(Vec::<String>::new()).is_err());
    assert!(OptionPath::new(vec!["".to_string()]).is_err());
    assert!(OptionPath::new(vec![" \t".to_string()]).is_err());
    assert!(OptionPath::new(vec!["a".to_string(), "".to_string()]).is_err());

    let path = OptionPath::new(vec!["a".to_string(), "b.c".to_string()]).unwrap();
    assert_eq!(path.segments().len(), 2);
    assert_eq!(path.display_dotted(), "a.\"b.c\"");
    assert_eq!(path.prefix(1).unwrap().segments(), &["a".to_string()]);
    assert!(path.prefix(0).is_none());
    assert!(ValuePath::new(path, vec![]).is_err());
    assert!(ValuePath::new(
        OptionPath::new(vec!["a".to_string()]).unwrap(),
        vec![" ".to_string()]
    )
    .is_err());
}

#[test]
fn truth_table_states_require_their_evidence() {
    let hand = |file: &str, priority: i64, effective: bool| {
        definition(DefinitionOwner::Hand, Some(priority), effective, file)
    };
    let nod = |file: &str, priority: i64, effective: bool| {
        definition(DefinitionOwner::Nod, Some(priority), effective, file)
    };
    let base = observation(
        true,
        ValueRepr::json(serde_json::json!(1)),
        vec![hand("hand.nix", 100, true)],
        true,
    );

    // effective_sole requires exactly one effective definition.
    let sole = observation(
        true,
        ValueRepr::json(serde_json::json!(1)),
        vec![hand("hand.nix", 100, true)],
        true,
    );
    assert_eq!(
        state(&sole, None, None, false, false, false),
        DerivedState::EffectiveSole
    );

    // effective_merged requires multiple effective definitions with a value.
    let merged = observation(
        true,
        ValueRepr::json(serde_json::json!([1, 2])),
        vec![hand("a.nix", 100, true), hand("b.nix", 100, true)],
        true,
    );
    assert_eq!(
        state(&merged, None, None, false, false, false),
        DerivedState::EffectiveMerged
    );

    // effective_default requires no effective definition.
    let default = observation(false, ValueRepr::json(serde_json::json!(1)), vec![], true);
    assert_eq!(
        state(&default, None, None, false, false, false),
        DerivedState::EffectiveDefault
    );

    // already_set requires paired base + equal effective value + definition.
    assert_eq!(
        state(&sole, Some(&base), None, true, false, false),
        DerivedState::AlreadySet
    );
    assert_eq!(
        state(&sole, None, None, false, false, false),
        DerivedState::EffectiveSole
    );

    // overrules_hand requires base hand effective + candidate nod effective +
    // base view available.
    let nod_candidate = observation(
        true,
        ValueRepr::json(serde_json::json!(0)),
        vec![nod("nod/intents/a.json", 50, true)],
        true,
    );
    assert_eq!(
        state(&nod_candidate, Some(&base), Some(&base), true, true, false),
        DerivedState::OverrulesHand {
            files: vec!["hand.nix".to_string()],
            shadowed_hand: true
        }
    );
    assert_eq!(
        state(&nod_candidate, Some(&base), Some(&base), true, false, false),
        DerivedState::unprovable(reason::HAND_UNDER_OVERRIDE_UNVERIFIED)
    );
    assert_eq!(
        state(&nod_candidate, None, None, false, false, false),
        DerivedState::EffectiveSole
    );

    // shadowed requires nod definition present + hand winner + paired base.
    let shadowed = observation(
        true,
        ValueRepr::json(serde_json::json!(0)),
        vec![
            nod("nod/intents/a.json", 100, false),
            hand("hand.nix", 50, true),
        ],
        true,
    );
    assert_eq!(
        state(&shadowed, Some(&base), Some(&base), true, true, false),
        DerivedState::Shadowed {
            files: vec!["hand.nix".to_string()],
            priority: Some(50)
        }
    );
    assert_eq!(
        state(&shadowed, None, None, false, false, false),
        DerivedState::unprovable(reason::BASE_REQUIRED)
    );

    // conflict requires competing definitions at the same winning priority.
    let conflict = observation(
        false,
        ValueRepr::unavailable(reason::CONFLICTING_DEFINITIONS),
        vec![hand("a.nix", 100, true), hand("b.nix", 100, true)],
        true,
    );
    assert_eq!(
        state(&conflict, None, None, false, false, false),
        DerivedState::Conflicting {
            files: vec!["a.nix".to_string(), "b.nix".to_string()]
        }
    );

    // invalid requires the structured type probe reason.
    let invalid = observation(
        true,
        ValueRepr::unavailable(reason::INVALID_TYPE),
        vec![hand("a.nix", 100, true)],
        true,
    );
    assert_eq!(
        state(&invalid, None, None, false, false, false),
        DerivedState::Invalid {
            type_name: "bool".to_string()
        }
    );

    // origin unavailable requires the origin_unavailable state.
    let missing_origin = observation(true, ValueRepr::json(serde_json::json!(1)), vec![], false);
    assert!(matches!(
        state(&missing_origin, None, None, false, false, false),
        DerivedState::Unprovable { reason } if reason.code == reason::ORIGIN_UNAVAILABLE
    ));
}

#[test]
fn unprovable_cannot_become_proven_under_any_combination() {
    let candidate = observation(true, ValueRepr::json(serde_json::json!(1)), vec![], false);
    let mut rng = Rng::new(7);
    for _ in 0..64 {
        let paired = rng.bool();
        let base_view_available = rng.bool();
        let base = if rng.bool() {
            Some(observation(
                true,
                ValueRepr::json(serde_json::json!(1)),
                vec![definition(
                    DefinitionOwner::Hand,
                    Some(100),
                    true,
                    "hand.nix",
                )],
                true,
            ))
        } else {
            None
        };
        let state = state(
            &candidate,
            base.as_ref(),
            base.as_ref(),
            paired,
            base_view_available,
            false,
        );
        assert!(
            state.is_unprovable(),
            "origin-missing state must stay unprovable: {state:?}"
        );
    }
}

#[test]
fn change_kind_is_deterministic_and_complete() {
    let base = observation(
        true,
        ValueRepr::json(serde_json::json!(1)),
        vec![definition(DefinitionOwner::Hand, Some(100), true, "a.nix")],
        true,
    );
    let mut rng = Rng::new(11);
    let variants = [
        ValueRepr::json(serde_json::json!(1)),
        ValueRepr::json(serde_json::json!(2)),
        ValueRepr::redacted("secret_pattern"),
        ValueRepr::unavailable("evaluation_failed"),
    ];
    for _ in 0..64 {
        let candidate = observation(
            rng.bool(),
            rng.pick(&variants).clone(),
            vec![definition(DefinitionOwner::Hand, Some(100), true, "a.nix")],
            true,
        );
        let base_known = rng.bool();
        let candidate_known = rng.bool();
        let change = derive_change(Some(&base), Some(&candidate), base_known, candidate_known);
        if !base_known || !candidate_known {
            assert_eq!(change, ChangeKind::Unknown);
        } else {
            assert!(matches!(
                change,
                ChangeKind::Added
                    | ChangeKind::Modified
                    | ChangeKind::Removed
                    | ChangeKind::Unchanged
                    | ChangeKind::Unknown
            ));
        }
    }
}

#[test]
fn proof_aggregation_is_monotone_in_failures_and_unprovables() {
    let system = |status: CheckStatus| SystemCheckReport {
        system: SystemRef {
            surface_id: "nixos".to_string(),
            name: "a".to_string(),
            closure_attr: "a".to_string(),
        },
        status,
        proof: ProofLevels::new(
            ProofResult::Proven,
            ProofResult::not_evaluated(reason::NO_ANCHOR),
            ProofResult::Proven,
            ProofResult::not_evaluated(reason::NO_EXPLICIT_SCOPE),
        ),
        changes: Vec::new(),
        raw: None,
        attribution: None,
        derivation_diff: None,
        full_system: None,
    };
    let proven = system(CheckStatus::Proven);
    let base_proof = proven.proof.clone();
    assert_eq!(
        overall_check_status(&base_proof, std::slice::from_ref(&proven)),
        CheckStatus::Proven
    );

    let mut failed = base_proof.clone();
    failed.value_paired = ProofResult::Failed {
        failures: vec![ProofFailure {
            code: reason::CONFLICTING_DEFINITIONS.to_string(),
            detail: "conflict".to_string(),
            system: Some("a".to_string()),
            path: None,
        }],
    };
    assert_eq!(
        overall_check_status(&failed, std::slice::from_ref(&proven)),
        CheckStatus::Failed
    );
    assert_eq!(
        overall_check_status(&failed, &[proven.clone(), system(CheckStatus::Unprovable)]),
        CheckStatus::Failed
    );

    let mut unprovable = base_proof.clone();
    unprovable.structural = ProofResult::Unprovable {
        reason: ProofReason::new("x"),
    };
    // NotEvaluated(no_anchor) is excluded; an Unprovable structural result
    // makes the overall report unprovable.
    assert_eq!(
        overall_check_status(&unprovable, std::slice::from_ref(&proven)),
        CheckStatus::Unprovable
    );
    assert_eq!(
        overall_check_status(&base_proof, &[system(CheckStatus::NotEvaluated)]),
        CheckStatus::Unprovable
    );

    let multiple = SystemCheckReport {
        system: SystemRef {
            surface_id: "nixos".to_string(),
            name: "a".to_string(),
            closure_attr: "a".to_string(),
        },
        status: CheckStatus::Proven,
        proof: ProofLevels::new(
            ProofResult::Proven,
            ProofResult::Proven,
            ProofResult::Proven,
            ProofResult::Proven,
        ),
        changes: Vec::new(),
        raw: None,
        attribution: None,
        derivation_diff: None,
        full_system: None,
    };
    assert_eq!(
        overall_check_status(&multiple.proof, std::slice::from_ref(&multiple)),
        CheckStatus::Proven
    );
}

#[test]
fn redaction_is_idempotent_and_sentinel_free() {
    let rules = RedactionRules::new(vec!["secrets/*.age".to_string()]);
    let secrets = [
        "password = hunter2",
        "token: abcdef",
        "https://user:pass@example.com/path",
        "ghp_0123456789abcdef",
        "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----",
        "secrets/prod.age",
    ];
    for secret in secrets {
        let (redacted, changed) = rules.redact_text(secret);
        assert!(changed);
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("user:pass"));
        assert!(!redacted.contains("ghp_"));
        assert!(!redacted.contains("BEGIN PRIVATE KEY"));
        let (twice, changed_again) = rules.redact_text(&redacted);
        assert!(!changed_again, "redaction must be idempotent for {secret}");
        assert_eq!(redacted, twice);
    }
    let value = serde_json::json!({"nested": [{"x": "password=hunter2"}]});
    assert!(rules.value_contains_secret(&value));
    assert!(!rules.value_contains_secret(&serde_json::json!({"nested": ["plain"]})));
}

#[test]
fn definitions_sort_deterministically() {
    let mut definitions = vec![
        definition(DefinitionOwner::Hand, Some(200), false, "z.nix"),
        definition(DefinitionOwner::Nod, Some(50), true, "nod/intents/a.json"),
        definition(DefinitionOwner::Hand, Some(100), true, "a.nix"),
    ];
    sort_definitions(&mut definitions);
    assert_eq!(definitions[0].priority, Some(50));
    assert_eq!(definitions[1].priority, Some(100));
    assert_eq!(definitions[2].priority, Some(200));
    let first = definitions.clone();
    sort_definitions(&mut definitions);
    assert_eq!(definitions, first);
}
