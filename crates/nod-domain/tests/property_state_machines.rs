//! Deterministic property-style invariant tests for domain state machines:
//! operation journal, audit outbox, replay/consumed sets, artifact manifests,
//! signed requests/grants/approvals and policy evaluation.

use std::collections::BTreeMap;

use nod_domain::artifact::{
    manifest_from_chunks, ArtifactChunk, ArtifactHash, ArtifactKind, ArtifactLimits,
    ArtifactManifest,
};
use nod_domain::audit::{AuditEntry, AuditOperation, AUDIT_ENTRY_VERSION, AUDIT_GENESIS_PREV_HASH};
use nod_domain::audit_forward::{AuditForwardError, AuditOutbox, SignedAuditRecord};
use nod_domain::governance::{
    PolicyDecision, PolicyDocument, PolicyEffect, PolicyHost, PolicyRequest, PolicyRule, PolicySet,
};
use nod_domain::idempotency::{JournalError, JournalOutcome, JournalState, OperationJournal};
use nod_domain::identity::{
    NodeId, NodeKeypair, Nonce, RevocationEntry, RevocationList, TrustAnchors,
};
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_domain::trust::{
    ApprovalAssertion, ConsumedGrantSet, DelegationGrant, Principal, ReplayGuard, RequestScope,
    SignedRequest, TrustError,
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

    fn range(&mut self, max: u64) -> u64 {
        if max == 0 {
            0
        } else {
            self.next() % max
        }
    }
}

fn now() -> Timestamp {
    from_unix_secs(1_700_000_000)
}

fn key(seed: u8) -> NodeKeypair {
    NodeKeypair::from_secret_bytes([seed; 32])
}

fn nonce(seed: u64) -> Nonce {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    Nonce::from_bytes(bytes)
}

#[test]
fn operation_journal_preserves_idempotency_and_bounded_retention() {
    for seed in 1..=60u64 {
        let mut rng = Rng::new(seed);
        let capacity = (rng.range(6) + 1) as usize;
        let mut journal = OperationJournal::new(capacity, 3600);
        let mut active: Vec<(String, String)> = Vec::new();
        let mut finished: Vec<String> = Vec::new();
        for step in 0..30u64 {
            let at = from_unix_secs(1_700_000_000 + step * 10);
            let choice = rng.range(5);
            if choice <= 2 || active.is_empty() {
                let op = format!("op-{step}");
                let idem = format!("key-{step}");
                match journal.begin(&op, &idem, None, "exec.status", at) {
                    Ok(JournalOutcome::Accepted(record)) => {
                        assert_eq!(record.state, JournalState::InProgress);
                        active.push((op, idem));
                    }
                    Ok(_) => {}
                    Err(JournalError::CapacityExceeded) => {
                        assert!(journal.len() <= capacity);
                    }
                    Err(other) => panic!("unexpected begin error: {other}"),
                }
                // Duplicate begin for the same key/op is idempotent.
                if let Some((op, idem)) = active.last() {
                    let duplicate = journal.begin(op, idem, None, "exec.status", at).unwrap();
                    assert!(matches!(
                        duplicate,
                        JournalOutcome::InProgress(_) | JournalOutcome::Duplicate(_)
                    ));
                }
            } else if rng.range(2) == 0 {
                let index = rng.range(active.len() as u64) as usize;
                let (op, _idem) = active.remove(index);
                let result = serde_json::json!({"step": step});
                journal.complete(&op, result.clone(), at).unwrap();
                let duplicate = journal.begin(&op, &format!("key-{step}"), None, "exec.status", at);
                // Same operation id with a different key is a conflict.
                assert!(matches!(
                    duplicate,
                    Err(JournalError::IdempotencyConflict(_))
                ));
                finished.push(op);
            } else if let Some((op, _idem)) = active.pop() {
                let error = serde_json::json!({"step": step});
                journal.fail(&op, error, at).unwrap();
                finished.push(op);
            }
            assert!(journal.len() <= capacity);
        }
        let bytes = serde_json::to_vec(&journal).unwrap();
        let decoded: OperationJournal = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, journal);
        // Retention pruning removes entries once the window passes.
        let mut pruned = journal.clone();
        pruned.prune(from_unix_secs(1_700_100_000));
        assert!(pruned.is_empty());
        // Finished operations remain queryable by operation id until pruned.
        for op in finished.iter().take(3) {
            if journal.by_operation_id(op).is_some() {
                assert!(journal
                    .begin(op, &format!("other-{op}"), None, "exec.status", now())
                    .is_err());
            }
        }
    }
}

fn signed_record(sequence: u64, keypair: &NodeKeypair) -> SignedAuditRecord {
    let mut entry = AuditEntry::at(
        from_unix_secs(1_700_000_000 + sequence),
        "atlas",
        AuditOperation::deploy(),
        "completed",
    );
    entry.version = Some(AUDIT_ENTRY_VERSION);
    entry.seq = Some(sequence);
    entry.prev_hash = Some(AUDIT_GENESIS_PREV_HASH.to_string());
    entry.hash = Some("a".repeat(64));
    entry.signature = Some("b".repeat(128));
    entry.key_id = Some("c".repeat(64));
    SignedAuditRecord::from_entry(keypair, entry).unwrap()
}

#[test]
fn audit_outbox_buffers_batches_and_advances_only_on_valid_acks() {
    let keypair = key(5);
    for seed in 1..=50u64 {
        let mut rng = Rng::new(seed);
        let capacity = (rng.range(8) + 2) as usize;
        let mut outbox = AuditOutbox::new(capacity);
        let mut next_sequence = 1u64;
        let mut acknowledged = 0u64;
        for _ in 0..rng.range(6) + 1 {
            let max = (rng.range(5) + 1) as usize;
            let Some(batch) = outbox.next_batch(max) else {
                break;
            };
            assert!(!batch.records.is_empty());
            assert_eq!(batch.from_sequence, next_sequence);
            assert!(batch.to_sequence >= batch.from_sequence);
            let expected_len = batch.records.len();
            assert_eq!(
                expected_len,
                (batch.to_sequence - batch.from_sequence + 1) as usize
            );
            // Ack either the whole batch or a prefix.
            let through = if rng.range(2) == 0 {
                batch.to_sequence
            } else {
                batch.from_sequence + rng.range(batch.to_sequence - batch.from_sequence + 1)
            };
            let removed = outbox.acknowledge(&batch.batch_id, through).unwrap();
            assert_eq!(removed, (through - acknowledged) as usize);
            acknowledged = through;
            next_sequence = through + 1;
            if through < batch.to_sequence {
                assert_eq!(outbox.len(), (batch.to_sequence - through) as usize);
            }
            // Unknown batch and out-of-range acks are rejected.
            assert!(matches!(
                outbox.acknowledge("missing", through),
                Err(AuditForwardError::UnknownBatch(_))
            ));
        }
        // Refill and verify backpressure, sequence monotonicity and tamper rejection.
        outbox = AuditOutbox::new(3);
        for sequence in 1..=3 {
            outbox.enqueue(signed_record(sequence, &keypair)).unwrap();
        }
        assert!(matches!(
            outbox.enqueue(signed_record(4, &keypair)),
            Err(AuditForwardError::OutboxFull)
        ));
        let mut tampered = signed_record(4, &keypair);
        tampered.sequence = 2;
        assert!(matches!(
            outbox.enqueue(tampered),
            Err(AuditForwardError::InvalidSequence(_))
        ));
        let mut tampered = signed_record(4, &keypair);
        tampered.entry.hash = Some("d".repeat(64));
        assert!(matches!(
            outbox.enqueue(tampered),
            Err(AuditForwardError::InvalidSignature)
        ));
        let batch = outbox.next_batch(2).unwrap();
        assert_eq!(batch.records.len(), 2);
        assert!(matches!(
            outbox.acknowledge(&batch.batch_id, 99),
            Err(AuditForwardError::InvalidAck(_))
        ));
        assert_eq!(outbox.len(), 3);
        assert_eq!(outbox.acknowledge(&batch.batch_id, 2).unwrap(), 2);
        assert_eq!(outbox.len(), 1);
    }
}

#[test]
fn replay_guards_and_consumed_grants_enforce_bounds_and_expiry() {
    for seed in 1..=40u64 {
        let mut rng = Rng::new(seed);
        let capacity = (rng.range(4) + 1) as usize;
        let mut guard = ReplayGuard::new(capacity);
        let mut grants = ConsumedGrantSet::new(capacity);
        let mut recorded: Vec<u64> = Vec::new();
        for step in 0..20u64 {
            let at = from_unix_secs(1_700_000_000 + step * 10);
            let value = rng.range(20) + 1;
            let expires = from_unix_secs(1_700_000_000 + (step * 10) + 50);
            match guard.check_and_record(nonce(value), expires, at) {
                Ok(()) => {
                    recorded.push(value);
                    assert!(matches!(
                        guard.check_and_record(nonce(value), expires, at),
                        Err(TrustError::Replay)
                    ));
                }
                Err(TrustError::Replay) => assert!(recorded.contains(&value)),
                Err(TrustError::ReplayCacheFull) => assert_eq!(guard.len(), capacity),
                Err(other) => panic!("unexpected replay error: {other}"),
            }
            let grant_id = format!("grant-{value}");
            match grants.consume(&grant_id, expires, at) {
                Ok(()) => assert!(matches!(
                    grants.consume(&grant_id, expires, at),
                    Err(TrustError::DuplicateGrant)
                )),
                Err(TrustError::DuplicateGrant) => {}
                Err(TrustError::ReplayCacheFull) => assert_eq!(grants.len(), capacity),
                Err(other) => panic!("unexpected grant error: {other}"),
            }
            assert!(guard.len() <= capacity);
            assert!(grants.len() <= capacity);
            guard.prune(from_unix_secs(1_700_000_000 + step * 10 + 100));
            grants.prune(from_unix_secs(1_700_000_000 + step * 10 + 100));
        }
    }
}

#[test]
fn artifact_manifests_chunk_round_trip_and_reject_tampering() {
    let signer = key(7);
    for seed in 1..=80u64 {
        let mut rng = Rng::new(seed);
        let len = (rng.range(1500) + 1) as usize;
        let chunk_size = (rng.range(64) + 1) as usize;
        let bytes: Vec<u8> = (0..len).map(|_| (rng.next() & 0xff) as u8).collect();
        let mut chunks = Vec::new();
        let mut offset = 0u64;
        for (index, part) in bytes.chunks(chunk_size).enumerate() {
            chunks.push(ArtifactChunk {
                index: index as u32,
                offset,
                length: part.len() as u64,
                hash: ArtifactHash::of_bytes(part),
            });
            offset += part.len() as u64;
        }
        let mut manifest = manifest_from_chunks(
            format!("artifact-{seed}"),
            ArtifactKind::generic(),
            ArtifactHash::of_bytes(&bytes),
            bytes.len() as u64,
            chunks,
            signer.node_id(),
        );
        let limits = ArtifactLimits {
            max_chunk_bytes: chunk_size as u64,
            ..Default::default()
        };
        manifest.validate_with_limits(&limits).unwrap();
        manifest.sign(&signer).unwrap();
        manifest.verify_signature().unwrap();
        let canonical = manifest.canonical_bytes().unwrap();
        let parsed = ArtifactManifest::parse_canonical(&canonical, canonical.len()).unwrap();
        assert_eq!(parsed, manifest);

        // Tampering a chunk hash, offset or the content hash is rejected.
        let mut bad_chunk = manifest.clone();
        bad_chunk.chunks[0].hash = ArtifactHash::of_bytes(b"other");
        assert!(bad_chunk.verify_signature().is_err());
        let mut bad_offset = manifest.clone();
        bad_offset.chunks[0].offset += 1;
        assert!(bad_offset.validate_with_limits(&limits).is_err());
        let mut bad_size = manifest.clone();
        bad_size.size_bytes += 1;
        assert!(bad_size.validate_with_limits(&limits).is_err());
        let mut bad_signature = manifest.clone();
        bad_signature.content_hash = ArtifactHash::of_bytes(b"tampered");
        assert!(bad_signature.verify_signature().is_err());
    }
}

#[test]
fn signed_requests_grants_and_approvals_verify_and_reject_tampering() {
    let anchor = key(11);
    let approver = key(12);
    let anchors = TrustAnchors::new([anchor.node_id(), approver.node_id()]);
    for seed in 1..=40u64 {
        let mut rng = Rng::new(seed);
        let capability = nod_domain::capability::NodeCapabilityId::parse("exec.activate").unwrap();
        let target = format!("host-{}", rng.range(10));
        let plan_hash = format!("sha256:{:064x}", rng.next());
        let at = now();
        let mut grant = DelegationGrant {
            grant_id: format!("grant-{seed}"),
            issuer: Principal::node(anchor.node_id(), Some("acme".into())),
            issuer_node_id: anchor.node_id(),
            subject: Principal::platform("acme", "alice", vec!["operator".into()]),
            capability: capability.clone(),
            target: target.clone(),
            operation: Some("deploy".into()),
            plan_hash: Some(plan_hash.clone()),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            authority_epoch: None,
            issued_at: at,
            expires_at: from_unix_secs(1_700_000_600),
            nonce: nonce(seed),
            single_use: true,
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        grant.sign(&anchor).unwrap();
        let scope = RequestScope {
            capability: Some(capability.clone()),
            target: Some(target.clone()),
            operation: Some("deploy".into()),
            plan_hash: Some(plan_hash.clone()),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            authority_epoch: None,
        };
        grant.verify(&anchors, &scope, at).unwrap();
        let mut tampered_grant = grant.clone();
        tampered_grant.target = "other".into();
        assert!(tampered_grant.verify(&anchors, &scope, at).is_err());

        let mut approval = ApprovalAssertion {
            approval_id: format!("approval-{seed}"),
            requester: Some(Principal::platform(
                "acme",
                "alice",
                vec!["operator".into()],
            )),
            approver: Principal::node(approver.node_id(), Some("acme".into())),
            capability: capability.clone(),
            plan_hash: plan_hash.clone(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: at,
            expires_at: from_unix_secs(1_700_000_600),
            nonce: nonce(seed + 1000),
            signer: approver.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        approval.sign(&approver).unwrap();
        approval.verify(&anchors, &scope, at).unwrap();
        let mut tampered_approval = approval.clone();
        tampered_approval.plan_hash = "sha256:other".into();
        assert!(tampered_approval.verify(&anchors, &scope, at).is_err());

        let mut request = SignedRequest {
            request_id: format!("request-{seed}"),
            operation: "deploy".into(),
            capability: capability.clone(),
            target: target.clone(),
            plan_hash: Some(plan_hash.clone()),
            authority_epoch: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            actor_chain: vec![
                Principal::platform("acme", "alice", vec!["operator".into()]),
                Principal::node(anchor.node_id(), Some("acme".into())),
            ],
            delegation_grant: Some(grant),
            approval_assertion: Some(approval),
            issued_at: at,
            deadline: from_unix_secs(1_700_000_300),
            nonce: nonce(seed + 2000),
            signer: anchor.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        request.sign(&anchor).unwrap();
        let verified = request.verify(&anchors, &scope, at).unwrap();
        assert_eq!(verified.signer, anchor.node_id());
        let mut tampered_request = request.clone();
        tampered_request.target = "other".into();
        assert!(tampered_request.verify(&anchors, &scope, at).is_err());
        let mut expired_request = request.clone();
        expired_request.deadline = at;
        assert!(expired_request.verify(&anchors, &scope, at).is_err());
    }
}

#[test]
fn revocation_lists_and_policy_conjunction_are_deterministic() {
    let issuer = key(21);
    let revoked = key(22);
    let anchors = TrustAnchors::new([issuer.node_id()]);
    for seed in 1..=30u64 {
        let mut list = RevocationList {
            version: seed,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issuer: issuer.node_id(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            entries: vec![RevocationEntry {
                node_id: revoked.node_id(),
                revoked_at: now(),
                grace_until: None,
                reason: format!("test revoke {seed}"),
            }],
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        list.sign(&issuer).unwrap();
        list.verify(&anchors, Some("acme"), Some("default"), now())
            .unwrap();
        let mut tampered = list.clone();
        tampered.entries[0].reason = "tampered".into();
        assert!(tampered
            .verify(&anchors, Some("acme"), Some("default"), now())
            .is_err());

        let deny_all = PolicyDocument {
            version: 1,
            default: PolicyEffect::Allow,
            approvers: Vec::new(),
            rules: vec![PolicyRule {
                id: "deny-deploy".into(),
                actors: vec!["*".into()],
                capabilities: vec!["deploy_apply".into()],
                scope: None,
                effect: PolicyEffect::Deny,
                require_plan: false,
                max_hosts: None,
                windows: Vec::new(),
                canary_hold_secs: None,
                require_canary_healthy: false,

                surfaces: Vec::new(),
                option_paths: Vec::new(),
            }],
        };
        let allow_all = PolicyDocument {
            version: 1,
            default: PolicyEffect::Allow,
            approvers: Vec::new(),
            rules: Vec::new(),
        };
        let actor = nod_domain::actor::Actor {
            user: "alice".into(),
            uid: 1000,
            groups: vec!["ops".into()],
            agent: None,
        };
        let request = PolicyRequest {
            actor,
            capability: "deploy_apply".into(),
            hosts: vec![PolicyHost {
                name: "atlas".into(),
                tags: vec!["prod".into()],
                roles: vec!["server".into()],
            }],
            now: now(),

            config: None,
        };
        let strict = PolicySet::new(Some(deny_all), Some(allow_all.clone()));
        assert!(matches!(
            strict.evaluate(&request),
            PolicyDecision::Deny { .. }
        ));
        let local_only = PolicySet::from_document(allow_all);
        assert!(matches!(
            local_only.evaluate(&request),
            PolicyDecision::Allow { .. }
        ));
        // Unknown fields in policy documents are rejected by strict parsing.
        assert!(
            PolicyDocument::from_toml_str("version = 1\ndefault = \"allow\"\nbogus = true\n")
                .is_err()
        );
    }
}

// Keep BTreeMap imported for future metadata checks without warnings.
#[test]
fn artifact_manifest_metadata_is_canonical() {
    let manifest = manifest_from_chunks(
        "meta",
        ArtifactKind::generic(),
        ArtifactHash::of_bytes(b"x"),
        1,
        vec![ArtifactChunk {
            index: 0,
            offset: 0,
            length: 1,
            hash: ArtifactHash::of_bytes(b"x"),
        }],
        NodeId::parse_hex("8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c")
            .unwrap(),
    );
    let mut manifest = manifest;
    manifest.metadata = BTreeMap::from([("b".into(), "2".into()), ("a".into(), "1".into())]);
    let bytes = manifest.canonical_bytes().unwrap();
    let parsed = ArtifactManifest::parse_canonical(&bytes, bytes.len()).unwrap();
    assert_eq!(parsed.metadata, manifest.metadata);
}
