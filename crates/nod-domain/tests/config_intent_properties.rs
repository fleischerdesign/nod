//! Deterministic property-style tests for the CFG-3 intent domain model.

use nod_domain::config_intent::{
    admit, apply_changes, attribute_closure, canonical_bytes, check_claims, derive_id,
    derive_id_v2, intent_set_digest, validate_document, AdmissibilityObservation,
    ClosureAttribution, Collection, IntentChange, IntentDocument, IntentId, IntentOp, IntentScope,
    IntentSet, IntentValue,
};
use nod_domain::config_layer::OptionPath;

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

    fn pick<'a, T>(&mut self, values: &'a [T]) -> &'a T {
        &values[(self.next() as usize) % values.len()]
    }
}

fn path(segments: &[&str]) -> OptionPath {
    OptionPath::new(segments.iter().map(|segment| segment.to_string())).unwrap()
}

fn random_value(rng: &mut Rng) -> serde_json::Value {
    let choice = rng.next() % 5;
    match choice {
        0 => serde_json::json!(rng.next().is_multiple_of(2)),
        1 => serde_json::json!((rng.next() % 1000) as i64),
        2 => serde_json::json!(format!("v{}", rng.next() % 100)),
        3 => serde_json::json!(["a", format!("b{}", rng.next() % 9)]),
        _ => serde_json::json!({"k": (rng.next() % 7) as i64, "nested": [true, null]}),
    }
}

fn random_doc(rng: &mut Rng, index: usize) -> IntentDocument {
    let ops = [IntentOp::Set, IntentOp::Add, IntentOp::Override];
    let op = *rng.pick(&ops);
    let paths = [
        path(&["a", "b"]),
        path(&["a", "c-d"]),
        path(&["x"]),
        path(&["list"]),
    ];
    let p = rng.pick(&paths).clone();
    let mut systems = vec!["alpha".to_string(), "beta".to_string()];
    if rng.next().is_multiple_of(2) {
        systems = vec!["alpha".to_string()];
    }
    let id = IntentId::parse(&format!("intent-{index}")).unwrap();
    IntentDocument {
        schema_version: 1,
        id,
        surface: "nixos".to_string(),
        scope: IntentScope::new(systems),
        path: Some(p),
        op,
        value: Some(IntentValue::literal(random_value(rng))),
        reason: format!("property test {index}"),
        actor: "user:property".to_string(),
        order: if op == IntentOp::Add {
            Some((rng.next() % 10_001) as u32)
        } else {
            None
        },
        provenance: if rng.next().is_multiple_of(3) {
            Some(nod_domain::config_intent::IntentProvenance {
                template: "device-container".to_string(),
            })
        } else {
            None
        },
        module: None,
        freeze: None,
    }
}

#[test]
fn canonical_bytes_round_trip_and_stability_across_random_docs() {
    let mut rng = Rng::new(0xC0FFEE);
    for index in 0..64 {
        let document = random_doc(&mut rng, index);
        validate_document(&document).unwrap();
        let bytes = canonical_bytes(&document).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.ends_with('\n'));
        let parsed = IntentDocument::from_json_str(text).unwrap();
        assert_eq!(parsed, document);
        assert_eq!(canonical_bytes(&parsed).unwrap(), bytes);
        let second = canonical_bytes(&document).unwrap();
        assert_eq!(bytes, second);
    }
}

#[test]
fn ids_are_deterministic_and_scope_sensitive() {
    let p = path(&["a", "b"]);
    let scope_a = IntentScope::new(vec!["alpha".into()]);
    let scope_b = IntentScope::new(vec!["alpha".into(), "beta".into()]);
    for op in [IntentOp::Set, IntentOp::Add, IntentOp::Override] {
        let first = derive_id(op, &p, &scope_a);
        let second = derive_id(op, &p, &scope_a);
        assert_eq!(first, second);
        assert_ne!(first, derive_id(op, &p, &scope_b));
        assert_ne!(first, derive_id(op, &path(&["a", "c"]), &scope_a));
        assert_eq!(first.as_str().split('-').count(), 4);
    }
}

#[test]
fn claims_and_apply_changes_never_leave_invalid_sets() {
    let mut rng = Rng::new(0xBADF00D);
    for round in 0..32 {
        let mut set = IntentSet::new();
        let mut changes = Vec::new();
        for index in 0..6 {
            let doc = random_doc(&mut rng, round * 10 + index);
            if doc.op != IntentOp::Add {
                // Avoid duplicate claims for set/override on same path/system in
                // the generated request by scoping to a unique system path.
                let mut doc = doc;
                doc.scope.systems = vec![format!("sys-{}", round * 10 + index)];
                doc.id = IntentId::parse(&format!("i-{}-{}", round, index)).unwrap();
                let derived =
                    derive_id_v2(doc.op, doc.path.as_ref(), doc.module.as_ref(), &doc.scope);
                doc.id = derived;
                changes.push(IntentChange::Upsert(doc.clone()));
                set.set_document(doc);
            }
        }
        if check_claims(&set, &[]).is_ok() {
            let applied = apply_changes(&IntentSet::new(), &changes, &[]).unwrap();
            check_claims(&applied.set, &[]).unwrap();
            assert_eq!(applied.set.len(), changes.len());
            let digest = intent_set_digest(&applied.set);
            assert_eq!(digest.len(), 64);
        }
    }
}

#[test]
fn admissibility_never_accepts_type_mismatch_or_reserved() {
    let value = serde_json::json!(true);
    let collections = [
        Collection::None,
        Collection::List,
        Collection::Attrs,
        Collection::Record,
    ];
    let ops = [IntentOp::Set, IntentOp::Add, IntentOp::Override];
    let mut rng = Rng::new(0xAD317);
    for _ in 0..128 {
        let op = *rng.pick(&ops);
        let collection = *rng.pick(&collections);
        let declared = !rng.next().is_multiple_of(5);
        let type_accepts = !rng.next().is_multiple_of(5);
        let reserved = rng.next().is_multiple_of(7);
        let priority_choice = rng.next() % 5;
        let base_priority = match priority_choice {
            0 => Some(50),
            1 => Some(80),
            2 => Some(100),
            3 => None,
            _ => Some(40),
        };
        let observation = AdmissibilityObservation {
            declared,
            collection,
            type_accepts,
            base_priority,
            blocking_files: vec!["hand.nix".into()],
            declared_in: None,
            declaration_files: Vec::new(),
        };
        let result = admit(op, &value, &observation, base_priority, reserved);
        if result.is_ok() {
            assert!(declared);
            assert!(type_accepts);
            assert!(!reserved);
            assert!(!matches!(
                (op, collection),
                (IntentOp::Set, Collection::List | Collection::Attrs)
                    | (IntentOp::Add, Collection::None | Collection::Record)
            ));
            if let Some(priority) = base_priority {
                if matches!(op, IntentOp::Set | IntentOp::Override) {
                    assert!(priority > 50);
                }
                if op == IntentOp::Set {
                    assert!(priority >= 100);
                }
            }
        }
    }
}

#[test]
fn closure_attribution_covers_every_input_shape() {
    let paths = [None, Some("b"), Some("c")];
    for base in ["a", "b", "c"] {
        for candidate in ["a", "b", "c"] {
            for control in ["a", "b", "c"] {
                for marker_empty in [true, false] {
                    let attribution =
                        attribute_closure(Some(base), Some(candidate), Some(control), marker_empty);
                    if base == candidate {
                        assert_eq!(attribution, ClosureAttribution::Unchanged);
                    } else if candidate == control {
                        assert_eq!(attribution, ClosureAttribution::SourceCoupling);
                    } else if marker_empty {
                        assert_eq!(attribution, ClosureAttribution::CrossSystemReference);
                    } else {
                        assert!(matches!(attribution, ClosureAttribution::Unevaluated(_)));
                    }
                }
            }
        }
    }
    for (base, candidate, control) in [(None, paths[1], paths[2]), (paths[1], None, paths[2])] {
        assert!(matches!(
            attribute_closure(base, candidate, control, true),
            ClosureAttribution::Unevaluated(_)
        ));
    }
}
