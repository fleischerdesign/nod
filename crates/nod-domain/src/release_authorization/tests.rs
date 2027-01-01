use super::*;
use crate::time::from_unix_secs;

const NOW_SECS: u64 = 1_800_000_000;
const CLOSURE_A: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target-a";
const CLOSURE_B: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target-b";
const DIGEST_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn key(seed: u8) -> NodeKeypair {
    NodeKeypair::from_secret_bytes([seed; 32])
}

fn key_id(seed: u8) -> AuthorizationKeyId {
    AuthorizationKeyId::new(key(seed).node_id())
}

fn policy() -> AuthorizationPolicy {
    AuthorizationPolicy {
        keys: vec![key_id(1), key_id(2)],
        max_validity_days: 30,
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
    }
}

fn base_authorization(now: Timestamp) -> ReleaseAuthorization {
    ReleaseAuthorization {
        schema_version: 1,
        authorization_id: "auth-1".into(),
        nonce: Nonce::from_bytes([9; 32]),
        release: 1,
        revision: "rev-1".into(),
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        entries: vec![AuthorizationEntry {
            target_host: "target-a".into(),
            closure: CLOSURE_A.into(),
            closure_digest: DIGEST_A.into(),
        }],
        actions: vec![GitOpsPullAction::Switch],
        issued_at: now,
        expires_at: now + Duration::days(30),
        signatures: Vec::new(),
    }
}

fn signed_authorization(now: Timestamp) -> ReleaseAuthorization {
    let mut authorization = base_authorization(now);
    authorization.sign(&key(1)).unwrap();
    authorization
}

fn permit(action: GitOpsPullAction, closure: &str, digest: &str, now: Timestamp) -> GitOpsPermit {
    GitOpsPermit {
        permit_id: "permit-1".into(),
        plan_hash: "sha256:plan".into(),
        revision: "rev-1".into(),
        target_host: "target-a".into(),
        action,
        expected_closure: closure.into(),
        expected_closure_digest: digest.into(),
        store_sources: Vec::new(),
        release_authorization: None,
        authority_epoch: 1,
        sequence: 1,
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        issued_at: now,
        expires_at: now + Duration::seconds(300),
        nonce: Nonce::from_bytes([7; 32]),
        signer: NodeId::parse_hex(&"1".repeat(64)).unwrap(),
        signature: Signature::from_bytes([0; 64]),
    }
}

fn base_statement(now: Timestamp) -> BuilderReleaseStatement {
    BuilderReleaseStatement {
        schema_version: 1,
        statement_id: "statement-1".into(),
        builder: BuilderIdentity {
            node_id: key(11).node_id(),
            label: Some("builder-a".into()),
        },
        issued_at: now,
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        revision: "rev-1".into(),
        summary: "updates target-a to the new release".into(),
        prepared_by: "builder-a".into(),
        actions: vec![GitOpsPullAction::Switch],
        targets: vec![AuthorizationEntry {
            target_host: "target-a".into(),
            closure: CLOSURE_A.into(),
            closure_digest: DIGEST_A.into(),
        }],
        checks: vec![StatementCheck {
            name: "build".into(),
            status: StatementCheckStatus::Passed,
            detail: "ok".into(),
        }],
        undo: StatementUndo {
            available: true,
            description: "roll back to the previous generation".into(),
        },
        signatures: Vec::new(),
    }
}

fn signed_statement(now: Timestamp) -> BuilderReleaseStatement {
    let mut statement = base_statement(now);
    statement.sign(&key(11)).unwrap();
    statement
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn code(result: Result<impl std::fmt::Debug, AuthorizationError>) -> String {
    result.unwrap_err().code().to_string()
}

const GOLDEN_AUTH_BYTES_HEX: &str = "6e6f642e72656c656173652d617574686f72697a6174696f6e2e7631007b22616374696f6e73223a5b22737769746368225d2c22617574686f72697a6174696f6e5f6964223a22617574682d31222c22656e7472696573223a5b7b22636c6f73757265223a222f6e69782f73746f72652f3031323334353637383961626364666768696a6b6c6d6e70717273767778797a2d7461726765742d61222c22636c6f737572655f646967657374223a2261616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161222c227461726765745f686f7374223a227461726765742d61227d5d2c22657870697265735f6174223a22323032372d30322d31345430383a30303a30305a222c226973737565645f6174223a22323032372d30312d31355430383a30303a30305a222c226e6f6e6365223a2230393039303930393039303930393039303930393039303930393039303930393039303930393039303930393039303930393039303930393039303930393039222c2272656c65617365223a312c227265766973696f6e223a227265762d31222c22736368656d615f76657273696f6e223a312c2274656e616e74223a2261636d65222c2274727573745f646f6d61696e223a2264656661756c74227d";
const GOLDEN_AUTH_DIGEST: &str = "aa92f8698051ee41ef719d4db00667df5744fb077923d93410895f37036ae4f9";
const GOLDEN_AUTH_SIG: &str = "f46695c133b929463b72e0bae444b299ca1a3258754e483d1c0468557f0300f3e8732c6ba05603f7d26f50b07ebb8484a19daf8df67dec164abaf41e72bb4a0a";
const GOLDEN_STATEMENT_BYTES_HEX: &str = "6e6f642e6275696c6465722d72656c656173652d73746174656d656e742e7631007b22616374696f6e73223a5b22737769746368225d2c226275696c646572223a7b226c6162656c223a226275696c6465722d61222c226e6f64655f6964223a2236366265376533333263376134353333333262643964306137663764623035356635633565663161303661646136366439386233396662363831306334373361227d2c22636865636b73223a5b7b2264657461696c223a226f6b222c226e616d65223a226275696c64222c22737461747573223a22706173736564227d5d2c226973737565645f6174223a22323032372d30312d31355430383a30303a30305a222c2270726570617265645f6279223a226275696c6465722d61222c227265766973696f6e223a227265762d31222c22736368656d615f76657273696f6e223a312c2273746174656d656e745f6964223a2273746174656d656e742d31222c2273756d6d617279223a2275706461746573207461726765742d6120746f20746865206e65772072656c65617365222c2274617267657473223a5b7b22636c6f73757265223a222f6e69782f73746f72652f3031323334353637383961626364666768696a6b6c6d6e70717273767778797a2d7461726765742d61222c22636c6f737572655f646967657374223a2261616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161616161222c227461726765745f686f7374223a227461726765742d61227d5d2c2274656e616e74223a2261636d65222c2274727573745f646f6d61696e223a2264656661756c74222c22756e646f223a7b22617661696c61626c65223a747275652c226465736372697074696f6e223a22726f6c6c206261636b20746f207468652070726576696f75732067656e65726174696f6e227d7d";
const GOLDEN_STATEMENT_DIGEST: &str =
    "3f68c45b040c43aaa40ffd0258ee9bf6699964cfd549314295205a3c3cf2b938";

#[test]
fn golden_signing_vector_and_digest() {
    let now = from_unix_secs(NOW_SECS);
    let authorization = signed_authorization(now);
    let bytes = authorization.signing_bytes().unwrap();
    assert_eq!(hex_encode(&bytes), GOLDEN_AUTH_BYTES_HEX);
    assert_eq!(authorization.digest().unwrap(), GOLDEN_AUTH_DIGEST);
    assert_eq!(
        authorization.signatures[0].signature.to_hex(),
        GOLDEN_AUTH_SIG
    );
    assert!(bytes.starts_with(RELEASE_AUTHORIZATION_DOMAIN));
    assert!(!String::from_utf8_lossy(&bytes).contains("\"signatures\""));
    authorization.verify_document(&policy(), now).unwrap();

    let statement = signed_statement(now);
    let statement_bytes = statement.signing_bytes().unwrap();
    assert_eq!(hex_encode(&statement_bytes), GOLDEN_STATEMENT_BYTES_HEX);
    assert_eq!(statement.digest().unwrap(), GOLDEN_STATEMENT_DIGEST);
    statement.verify(&[key(11).node_id()], now).unwrap();
}

#[test]
fn negative_document_cases_map_to_stable_codes() {
    let now = from_unix_secs(NOW_SECS);
    assert_eq!(AuthorizationError::Missing.code(), "authorization.missing");

    // Parsing precedence: version check happens before strict typed parsing.
    let mut value = serde_json::to_value(signed_authorization(now)).unwrap();
    value["schema_version"] = serde_json::json!(2);
    value["unknown"] = serde_json::json!(true);
    assert_eq!(
        code(parse_authorization_value(value)),
        "authorization.unsupported_version"
    );
    let mut value = serde_json::to_value(signed_authorization(now)).unwrap();
    value["unknown"] = serde_json::json!(true);
    assert_eq!(
        code(parse_authorization_value(value)),
        "authorization.invalid"
    );
    let mut value = serde_json::to_value(signed_authorization(now)).unwrap();
    value["entries"][0]["extra"] = serde_json::json!(true);
    assert_eq!(
        code(parse_authorization_value(value)),
        "authorization.invalid"
    );
    let mut value = serde_json::to_value(signed_authorization(now)).unwrap();
    value["signatures"][0]["extra"] = serde_json::json!(true);
    assert_eq!(
        code(parse_authorization_value(value)),
        "authorization.invalid"
    );

    // Structure and bounds.
    let mut bad = base_authorization(now);
    bad.authorization_id = " bad ".into();
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.release = 0;
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.entries.clear();
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.entries.push(bad.entries[0].clone());
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.entries[0].closure = "/tmp/not-a-store-path".into();
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.entries[0].closure_digest = "A".repeat(64);
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.actions = vec![GitOpsPullAction::Rollback];
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.actions = vec![GitOpsPullAction::Switch, GitOpsPullAction::Switch];
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.actions.clear();
    assert_eq!(code(bad.validate_content()), "authorization.invalid");
    let mut bad = base_authorization(now);
    bad.issued_at = now + Duration::nanoseconds(1);
    assert_eq!(code(bad.validate_content()), "authorization.invalid");

    // Signature count and algorithm.
    let mut bad = signed_authorization(now);
    bad.signatures.clear();
    assert_eq!(code(bad.validate_fields()), "authorization.signature_count");
    let mut bad = signed_authorization(now);
    let duplicate = bad.signatures[0].clone();
    bad.signatures.push(duplicate);
    assert_eq!(code(bad.validate_fields()), "authorization.signature_count");
    let mut bad = signed_authorization(now);
    bad.signatures[0].algorithm = "p256".into();
    assert_eq!(
        code(bad.verify_document(&policy(), now)),
        "authorization.unsupported_algorithm"
    );

    // Signature and signer membership.
    let mut bad = signed_authorization(now);
    bad.signatures[0].signature = Signature::from_bytes([0; 64]);
    assert_eq!(
        code(bad.verify_document(&policy(), now)),
        "authorization.signature_invalid"
    );
    let mut tampered = signed_authorization(now);
    tampered.revision = "rev-2".into();
    assert_eq!(
        code(tampered.verify_document(&policy(), now)),
        "authorization.signature_invalid"
    );
    let mut unauthorized = base_authorization(now);
    unauthorized.sign(&key(3)).unwrap();
    assert_eq!(
        code(unauthorized.verify_document(&policy(), now)),
        "authorization.signer_unauthorized"
    );
    let removed = signed_authorization(now);
    let mut reduced = policy();
    reduced.keys = vec![key_id(2)];
    assert_eq!(
        code(removed.verify_document(&reduced, now)),
        "authorization.signer_unauthorized"
    );

    // Binding and time.
    let mut wrong_binding = base_authorization(now);
    wrong_binding.tenant = Some("other".into());
    wrong_binding.sign(&key(1)).unwrap();
    assert_eq!(
        code(wrong_binding.verify_document(&policy(), now)),
        "authorization.binding_mismatch"
    );
    let mut wrong_binding = base_authorization(now);
    wrong_binding.trust_domain = None;
    wrong_binding.sign(&key(1)).unwrap();
    assert_eq!(
        code(wrong_binding.verify_document(&policy(), now)),
        "authorization.binding_mismatch"
    );
    let expired = signed_authorization(now);
    assert_eq!(
        code(expired.verify_document(&policy(), now + Duration::days(30))),
        "authorization.expired"
    );
    let mut future = base_authorization(now);
    future.issued_at = now + Duration::seconds(MAX_CLOCK_SKEW_SECS + 1);
    future.expires_at = future.issued_at + Duration::days(1);
    future.sign(&key(1)).unwrap();
    assert_eq!(
        code(future.verify_document(&policy(), now)),
        "authorization.not_yet_valid"
    );
    let mut skew_ok = base_authorization(now);
    skew_ok.issued_at = now + Duration::seconds(MAX_CLOCK_SKEW_SECS);
    skew_ok.expires_at = skew_ok.issued_at + Duration::days(1);
    skew_ok.sign(&key(1)).unwrap();
    skew_ok.verify_document(&policy(), now).unwrap();
    let mut over_cap = base_authorization(now);
    over_cap.expires_at = now + Duration::days(31);
    over_cap.sign(&key(1)).unwrap();
    assert_eq!(
        code(over_cap.verify_document(&policy(), now)),
        "authorization.validity_exceeded"
    );
    let mut non_positive = base_authorization(now);
    non_positive.expires_at = non_positive.issued_at;
    non_positive.sign(&key(1)).unwrap();
    assert_eq!(
        code(non_positive.verify_document(&policy(), now)),
        "authorization.validity_exceeded"
    );

    // Per-permit entry checks.
    let authorization = signed_authorization(now);
    let ok = permit(GitOpsPullAction::Switch, CLOSURE_A, DIGEST_A, now);
    check_permit(&ok, "target-a", &authorization, &policy(), now).unwrap();
    assert_eq!(
        code(check_permit(
            &ok,
            "target-b",
            &authorization,
            &policy(),
            now
        )),
        "authorization.target_mismatch"
    );
    let wrong_closure = permit(GitOpsPullAction::Switch, CLOSURE_B, DIGEST_A, now);
    assert_eq!(
        code(check_permit(
            &wrong_closure,
            "target-a",
            &authorization,
            &policy(),
            now
        )),
        "authorization.closure_mismatch"
    );
    let wrong_digest = permit(GitOpsPullAction::Switch, CLOSURE_A, DIGEST_B, now);
    assert_eq!(
        code(check_permit(
            &wrong_digest,
            "target-a",
            &authorization,
            &policy(),
            now
        )),
        "authorization.digest_mismatch"
    );
    let wrong_action = permit(GitOpsPullAction::Test, CLOSURE_A, DIGEST_A, now);
    assert_eq!(
        code(check_permit(
            &wrong_action,
            "target-a",
            &authorization,
            &policy(),
            now
        )),
        "authorization.action_not_allowed"
    );

    // Typed NodError wrapping and stable code.
    let error: NodError = AuthorizationError::Expired.into();
    assert!(matches!(
        &error,
        NodError::Authorization { code, .. } if code == "authorization.expired"
    ));
}

#[test]
fn builder_statement_tamper_and_pinning_cases() {
    let now = from_unix_secs(NOW_SECS);
    let pinned = vec![key(11).node_id()];
    let statement = signed_statement(now);
    statement.verify(&pinned, now).unwrap();

    let mut tampered = statement.clone();
    tampered.summary = "something else".into();
    assert_eq!(
        code(tampered.verify(&pinned, now)),
        "authorization.signature_invalid"
    );
    let mut tampered = statement.clone();
    tampered.targets[0].closure = CLOSURE_B.into();
    assert_eq!(
        code(tampered.verify(&pinned, now)),
        "authorization.signature_invalid"
    );
    let mut tampered = statement.clone();
    tampered.targets[0].closure_digest = DIGEST_B.into();
    assert_eq!(
        code(tampered.verify(&pinned, now)),
        "authorization.signature_invalid"
    );
    let mut tampered = statement.clone();
    tampered.actions = vec![GitOpsPullAction::Test];
    assert_eq!(
        code(tampered.verify(&pinned, now)),
        "authorization.signature_invalid"
    );
    let mut tampered = statement.clone();
    tampered.checks[0].detail = "changed".into();
    assert_eq!(
        code(tampered.verify(&pinned, now)),
        "authorization.signature_invalid"
    );
    let mut tampered = statement.clone();
    tampered.undo.available = false;
    assert_eq!(
        code(tampered.verify(&pinned, now)),
        "authorization.signature_invalid"
    );
    let mut tampered = statement.clone();
    tampered.builder.label = Some("other".into());
    assert_eq!(
        code(tampered.verify(&pinned, now)),
        "authorization.signature_invalid"
    );
    let unpinned = vec![key(12).node_id()];
    assert_eq!(
        code(statement.verify(&unpinned, now)),
        "authorization.signer_unauthorized"
    );
    let mut wrong_signer = statement.clone();
    wrong_signer.signatures[0].signer = key_id(12);
    wrong_signer.signatures[0].signature = key(12).sign(b"wrong signer");
    assert_eq!(
        code(wrong_signer.verify(&pinned, now)),
        "authorization.signer_unauthorized"
    );
    let mut bad_algorithm = statement.clone();
    bad_algorithm.signatures[0].algorithm = "rsa".into();
    assert_eq!(
        code(bad_algorithm.verify(&pinned, now)),
        "authorization.unsupported_algorithm"
    );
    let mut bad_count = statement.clone();
    bad_count.signatures.clear();
    assert_eq!(
        code(bad_count.verify(&pinned, now)),
        "authorization.signature_count"
    );
    let mut bad_version = statement.clone();
    bad_version.schema_version = 2;
    assert_eq!(
        code(bad_version.verify(&pinned, now)),
        "authorization.unsupported_version"
    );

    // Unknown fields at every level fail strict parsing.
    let mut value = serde_json::to_value(&statement).unwrap();
    value["extra"] = serde_json::json!(true);
    assert_eq!(
        code(parse_builder_statement_value(value)),
        "authorization.invalid"
    );
    let mut value = serde_json::to_value(&statement).unwrap();
    value["checks"][0]["extra"] = serde_json::json!(true);
    assert_eq!(
        code(parse_builder_statement_value(value)),
        "authorization.invalid"
    );
    let mut value = serde_json::to_value(&statement).unwrap();
    value["schema_version"] = serde_json::json!(9);
    assert_eq!(
        code(parse_builder_statement_value(value)),
        "authorization.unsupported_version"
    );
    let mut bounds = base_statement(now);
    bounds.checks = vec![
        StatementCheck {
            name: "check".into(),
            status: StatementCheckStatus::Passed,
            detail: "x".into(),
        };
        MAX_STATEMENT_CHECKS + 1
    ];
    assert_eq!(code(bounds.validate_content()), "authorization.invalid");
    let mut bounds = base_statement(now);
    bounds.summary.clear();
    assert_eq!(code(bounds.validate_content()), "authorization.invalid");
}

#[test]
fn release_ordering_state_and_queued_authorization_rules() {
    let now = from_unix_secs(NOW_SECS);
    let authorization = signed_authorization(now);
    let verified = authorization.verify_document(&policy(), now).unwrap();
    let binding = authorization.binding_for("target-a").unwrap();

    let mut state = ReleaseAuthorizationState::new("target-a", now);
    assert_eq!(
        state.check_order(1, &binding).unwrap(),
        ReleaseOrder::Advance
    );
    state.record_acceptance(&authorization, &verified, binding.clone(), now);
    state.validate().unwrap();
    assert_eq!(state.highest_release, 1);
    assert_eq!(state.check_order(1, &binding).unwrap(), ReleaseOrder::Equal);

    // Equal release with same binding but different action order is accepted.
    let mut reordered = binding.clone();
    reordered.actions = vec![GitOpsPullAction::Boot, GitOpsPullAction::Switch];
    let mut stored = binding.clone();
    stored.actions = vec![GitOpsPullAction::Switch, GitOpsPullAction::Boot];
    assert!(stored.same_binding(&reordered));
    assert!(!stored.same_binding(&binding));
    assert_eq!(state.check_order(1, &binding).unwrap(), ReleaseOrder::Equal);

    // Equal release conflict and lower release downgrade.
    let mut different = binding.clone();
    different.closure = CLOSURE_B.into();
    assert_eq!(
        state.check_order(1, &different).unwrap_err(),
        AuthorizationError::ReleaseConflict(1)
    );
    assert_eq!(
        state.check_order(0, &binding).unwrap_err(),
        AuthorizationError::ReleaseDowngrade {
            provided: 0,
            highest: 1
        }
    );

    // Higher release pointing at an older closure is accepted and advances.
    let mut higher = base_authorization(now);
    higher.release = 2;
    higher.entries[0].closure = CLOSURE_B.into();
    higher.sign(&key(2)).unwrap();
    let verified = higher.verify_document(&policy(), now).unwrap();
    let binding2 = higher.binding_for("target-a").unwrap();
    assert_eq!(
        state.check_order(2, &binding2).unwrap(),
        ReleaseOrder::Advance
    );
    state.record_acceptance(&higher, &verified, binding2, now);
    state.validate().unwrap();
    assert_eq!(state.highest_release, 2);
    assert_eq!(
        state.check_order(1, &binding).unwrap_err(),
        AuthorizationError::ReleaseDowngrade {
            provided: 1,
            highest: 2
        }
    );

    // Equal reissue with a new expiry updates last metadata only.
    let mut reissued = higher.clone();
    reissued.authorization_id = "auth-2b".into();
    reissued.expires_at = now + Duration::days(20);
    reissued.sign(&key(2)).unwrap();
    let verified = reissued.verify_document(&policy(), now).unwrap();
    state.record_acceptance(
        &reissued,
        &verified,
        reissued.binding_for("target-a").unwrap(),
        now,
    );
    assert_eq!(state.highest_release, 2);
    assert_eq!(
        state.highest_release_binding.as_ref().unwrap().closure,
        CLOSURE_B
    );
    assert_eq!(
        state.last_authorization.as_ref().unwrap().authorization_id,
        "auth-2b"
    );

    // Queueing and pruning.
    state.queue_authorization("permit-1", &higher, now).unwrap();
    assert!(state.queued_for("permit-1").is_some());
    state.validate().unwrap();
    let pending = std::collections::BTreeSet::from(["permit-1".to_string()]);
    assert!(!state.prune_queued(&pending, now));
    let empty = std::collections::BTreeSet::new();
    assert!(state.prune_queued(&empty, now));
    assert!(state.queued.is_empty());

    // State incoherence fails closed.
    let mut corrupt = ReleaseAuthorizationState::new("target-a", now);
    corrupt.highest_release = 3;
    assert_eq!(code(corrupt.validate()), "authorization.state_invalid");
    let mut corrupt = state.clone();
    corrupt.target_host = "target-b".into();
    assert_eq!(code(corrupt.validate()), "authorization.state_invalid");
    let mut corrupt = state.clone();
    corrupt.last_authorization.as_mut().unwrap().release = 1;
    assert_eq!(code(corrupt.validate()), "authorization.state_invalid");
    let mut corrupt = ReleaseAuthorizationState::new("target-a", now);
    corrupt.schema_version = 2;
    assert_eq!(code(corrupt.validate()), "authorization.state_invalid");
    let mut corrupt = ReleaseAuthorizationState::new("target-a", now);
    corrupt.queue_authorization("p", &higher, now).unwrap();
    corrupt.queued[0].authorization_digest = "c".repeat(64);
    assert_eq!(code(corrupt.validate()), "authorization.state_invalid");

    // Bounded queue keeps the newest entries.
    let mut bounded = ReleaseAuthorizationState::new("target-a", now);
    for index in 0..(MAX_QUEUED_AUTHORIZATIONS + 3) {
        bounded
            .queue_authorization(&format!("permit-{index}"), &higher, now)
            .unwrap();
    }
    assert_eq!(bounded.queued.len(), MAX_QUEUED_AUTHORIZATIONS);
    assert!(bounded.queued_for("permit-0").is_none());
    bounded.validate().unwrap();
}

#[test]
fn remote_path_classification_covers_closed_list() {
    for capability in CUSTOMER_HELD_READ_ONLY_CAPABILITIES {
        assert_eq!(
            classify_customer_held(InboundPath::Operation((*capability).into())),
            PathDecision::ReadOnlyOperation
        );
    }
    for capability in [
        "exec.activate",
        "exec.rollback",
        "exec.command",
        "exec.probe.not",
        "provider.run",
        "git.sync",
        "source.import",
        "exec.build",
        "store.pull",
        "store.serve",
        "exec.store",
        "exec.logs",
        "coordinate.lease",
        "cache.status",
        "build.request",
        "unknown.future",
    ] {
        assert_eq!(
            classify_customer_held(InboundPath::Operation(capability.into())),
            PathDecision::Refuse,
            "{capability}"
        );
    }
    assert_eq!(
        classify_customer_held(InboundPath::GitOpsPermit(GitOpsPullAction::Switch)),
        PathDecision::Permit
    );
    assert_eq!(
        classify_customer_held(InboundPath::GitOpsPermit(GitOpsPullAction::Rollback)),
        PathDecision::Permit
    );
    assert_eq!(
        classify_customer_held(InboundPath::PolicyUpdate),
        PathDecision::Governance
    );
    assert_eq!(
        classify_customer_held(InboundPath::TrustUpdate),
        PathDecision::Governance
    );
    assert_eq!(
        classify_customer_held(InboundPath::KeyRevocation),
        PathDecision::Governance
    );
    assert_eq!(
        classify_customer_held(InboundPath::DesiredStateUpdate),
        PathDecision::AuthorityRecord
    );
    assert_eq!(
        classify_customer_held(InboundPath::LeaseRenew),
        PathDecision::AuthorityRecord
    );
    assert_eq!(
        classify_customer_held(InboundPath::LeaseRevoke),
        PathDecision::AuthorityRecord
    );
    assert_eq!(
        classify_customer_held(InboundPath::Build),
        PathDecision::Refuse
    );
    assert_eq!(
        classify_customer_held(InboundPath::Closed("heartbeat")),
        PathDecision::Refuse
    );
}
