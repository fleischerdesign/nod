//! Deterministic hardening/fuzz tests for `build-graph-v1` protocol messages:
//! malformed/truncated/oversized frames, unknown fields, invalid/expired/stale
//! signatures and bounds, feature negotiation, and seeded codec mutation fuzz.
//! Runs offline in the normal gate with bounded iterations and no external
//! services.

use std::collections::BTreeMap;

use nod_domain::artifact::ArtifactHash;
use nod_domain::build::descriptor::{
    AuthorityId, BuildRequirements, CampaignId, LeaseId, OutputName, StepId, VerificationMode,
};
use nod_domain::build::lease::{BuildLease, BuildLeaseStep};
use nod_domain::build::message::{
    BuildCancel, BuildClaim, BuildLeaseAck, BuildProgress, BuildProgressPhase, BuildStepResultAck,
    BUILD_MESSAGE_SCHEMA_VERSION, MAX_CANCEL_STEPS, MAX_CLAIM_LABELS,
};
use nod_domain::build::model::{
    ArtifactRef, BuildOutputEvidence, BuildPlanHash, BuildProvenance, BuildStepResult, BuildUsage,
    CanonicalDigest, GraphDigest, VerificationRecord,
};
use nod_domain::canonical::canonicalize_value;
use nod_domain::identity::{NodeKeypair, Nonce};
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_protocol::codec::{
    decode_frame, decode_payload, decode_single_frame, encode_payload, MAX_FRAME_BYTES,
};
use nod_protocol::messages::{decode_envelope, encode_envelope, Envelope, Message};
use nod_protocol::semantics::negotiate_features;
use nod_protocol::{ProtocolFailure, BUILD_GRAPH_FEATURE};

const BASE_SECS: i64 = 1_700_000_000;

fn key(seed: u8) -> NodeKeypair {
    NodeKeypair::from_secret_bytes([seed; 32])
}

fn at(offset_secs: i64) -> Timestamp {
    from_unix_secs((BASE_SECS + offset_secs) as u64)
}

fn plan_hash() -> BuildPlanHash {
    BuildPlanHash::from_hex(&"a".repeat(64)).unwrap()
}

fn graph_digest() -> GraphDigest {
    GraphDigest::from_hex(&"b".repeat(64)).unwrap()
}

fn campaign_id() -> CampaignId {
    CampaignId::parse("campaign-1").unwrap()
}

fn lease_id() -> LeaseId {
    LeaseId::parse("lease-1").unwrap()
}

fn step_id() -> StepId {
    StepId::parse("leaf").unwrap()
}

fn authority_id() -> AuthorityId {
    AuthorityId::parse("authority-1").unwrap()
}

fn sample_lease(coordinator: &NodeKeypair, builder: &NodeKeypair) -> BuildLease {
    let mut lease = BuildLease {
        schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
        lease_id: lease_id(),
        campaign_id: campaign_id(),
        plan_hash: plan_hash(),
        graph_digest: graph_digest(),
        steps: vec![BuildLeaseStep {
            step_id: step_id(),
            attempt: 1,
            action_digest: ArtifactHash::of_bytes(b"leaf-payload"),
            input_digests: Vec::new(),
            requirements: BuildRequirements::default(),
        }],
        input_refs: Vec::new(),
        verification: VerificationMode::TrustedBuilder,
        coordinator_node_id: coordinator.node_id(),
        builder_node_id: builder.node_id(),
        authority_id: authority_id(),
        authority_epoch: 1,
        authority_sequence: 1,
        fencing_token: 1,
        nonce: Nonce::from_bytes([1; 32]),
        issued_at: at(0),
        expires_at: at(120),
        policy_constraints: BTreeMap::new(),
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        graph_ref: None,
        signature: None,
    };
    lease.sign(coordinator).unwrap();
    lease
}

fn sample_lease_ack(lease: &BuildLease, builder: &NodeKeypair) -> BuildLeaseAck {
    let mut ack = BuildLeaseAck {
        schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
        campaign_id: lease.campaign_id.clone(),
        lease_id: lease.lease_id.clone(),
        builder_node_id: builder.node_id(),
        fencing_token: lease.fencing_token,
        authority_id: lease.authority_id.clone(),
        authority_epoch: lease.authority_epoch,
        authority_sequence: lease.authority_sequence,
        accepted: true,
        queued: true,
        reason_code: None,
        reason: None,
        renewed_expires_at: None,
        tenant: lease.tenant.clone(),
        trust_domain: lease.trust_domain.clone(),
        issued_at: at(5),
        expires_at: at(120),
        nonce: Nonce::from_bytes([2; 32]),
        signature: None,
    };
    ack.sign(builder).unwrap();
    ack
}

fn sample_claim(builder: &NodeKeypair) -> BuildClaim {
    let mut claim = BuildClaim {
        schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
        claim_id: "claim-1".into(),
        builder_node_id: builder.node_id(),
        available_slots: 2,
        adapters: vec![nod_domain::build::BuildSystemId::parse("test").unwrap()],
        platforms: Vec::new(),
        features: Vec::new(),
        verification_modes: vec![VerificationMode::TrustedBuilder],
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        issued_at: at(0),
        expires_at: at(60),
        nonce: Nonce::from_bytes([3; 32]),
        signature: None,
    };
    claim.sign(builder).unwrap();
    claim
}

fn sample_progress(lease: &BuildLease, builder: &NodeKeypair) -> BuildProgress {
    let mut progress = BuildProgress {
        schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
        lease_id: lease.lease_id.clone(),
        campaign_id: lease.campaign_id.clone(),
        builder_node_id: builder.node_id(),
        authority_id: lease.authority_id.clone(),
        authority_epoch: lease.authority_epoch,
        authority_sequence: lease.authority_sequence,
        fencing_token: lease.fencing_token,
        progress_seq: 1,
        phase: BuildProgressPhase::Heartbeat,
        percent: Some(50),
        renew_requested: false,
        requested_expires_at: None,
        detail: None,
        tenant: lease.tenant.clone(),
        trust_domain: lease.trust_domain.clone(),
        issued_at: at(10),
        expires_at: at(120),
        nonce: Nonce::from_bytes([4; 32]),
        signature: None,
    };
    progress.sign(builder).unwrap();
    progress
}

fn sample_cancel(lease: &BuildLease, coordinator: &NodeKeypair) -> BuildCancel {
    let mut cancel = BuildCancel {
        schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
        lease_id: lease.lease_id.clone(),
        campaign_id: lease.campaign_id.clone(),
        step_ids: vec![lease.steps[0].step_id.clone()],
        coordinator_node_id: coordinator.node_id(),
        authority_id: lease.authority_id.clone(),
        authority_epoch: lease.authority_epoch,
        authority_sequence: lease.authority_sequence,
        fencing_token: lease.fencing_token,
        reason: "operator cancel".into(),
        tenant: lease.tenant.clone(),
        trust_domain: lease.trust_domain.clone(),
        issued_at: at(10),
        expires_at: at(120),
        nonce: Nonce::from_bytes([5; 32]),
        signature: None,
    };
    cancel.sign(coordinator).unwrap();
    cancel
}

fn sample_result(lease: &BuildLease, builder: &NodeKeypair) -> BuildStepResult {
    let payload = b"leaf-payload";
    let digest = CanonicalDigest::blake3_content(&ArtifactHash::of_bytes(payload));
    let mut evidence = BuildOutputEvidence {
        output: OutputName::parse("out").unwrap(),
        artifact: ArtifactRef {
            content_hash: ArtifactHash::of_bytes(payload),
            size_bytes: payload.len() as u64,
            artifact_id: Some("artifact-leaf".into()),
            native_locator: Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-leaf".into()),
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        },
        canonical_digest: digest,
        provenance: BuildProvenance {
            step_id: step_id(),
            graph_digest: graph_digest(),
            builder_node_id: builder.node_id(),
            adapter_id: nod_domain::build::BuildSystemId::parse("test").unwrap(),
            action_digest: ArtifactHash::of_bytes(b"leaf-payload"),
            input_digests: Vec::new(),
            lease_id: Some(lease.lease_id.clone()),
            fencing_token: Some(lease.fencing_token),
        },
        verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
        builder_signature: None,
    };
    evidence.sign(builder).unwrap();
    let mut result = BuildStepResult::succeeded(
        graph_digest(),
        step_id(),
        1,
        builder.node_id(),
        vec![evidence],
        BuildUsage {
            outputs_count: 1,
            outputs_size_bytes: payload.len() as u64,
            ..BuildUsage::default()
        },
    );
    result.campaign_id = Some(lease.campaign_id.clone());
    result.plan_hash = Some(lease.plan_hash.clone());
    result.lease_id = Some(lease.lease_id.clone());
    result.fencing_token = Some(lease.fencing_token);
    result.authority_id = Some(lease.authority_id.clone());
    result.authority_epoch = Some(lease.authority_epoch);
    result.authority_sequence = Some(lease.authority_sequence);
    result.tenant = lease.tenant.clone();
    result.trust_domain = lease.trust_domain.clone();
    result.completed_at = at(20);
    result.nonce = Some(Nonce::from_bytes([6; 32]));
    result.expires_at = Some(at(120));
    result.sign(builder).unwrap();
    result
}

fn sample_result_ack(lease: &BuildLease, coordinator: &NodeKeypair) -> BuildStepResultAck {
    let mut ack = BuildStepResultAck {
        schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
        campaign_id: lease.campaign_id.clone(),
        step_id: step_id(),
        attempt: 1,
        lease_id: Some(lease.lease_id.clone()),
        fencing_token: Some(lease.fencing_token),
        accepted: true,
        duplicate: false,
        code: None,
        message: None,
        tenant: lease.tenant.clone(),
        trust_domain: lease.trust_domain.clone(),
        issued_at: at(25),
        expires_at: at(120),
        nonce: Nonce::from_bytes([7; 32]),
        coordinator_node_id: coordinator.node_id(),
        signature: None,
    };
    ack.sign(coordinator).unwrap();
    ack
}

fn envelope(message: Message, index: usize) -> Envelope {
    Envelope {
        protocol_version: 1,
        message_id: format!("msg-{index}"),
        correlation_id: None,
        sent_at: at(0),
        message,
    }
}

fn build_messages(coordinator: &NodeKeypair, builder: &NodeKeypair) -> Vec<Message> {
    let lease = sample_lease(coordinator, builder);
    vec![
        Message::BuildLease(Box::new(lease.clone())),
        Message::BuildLeaseAck(sample_lease_ack(&lease, builder)),
        Message::BuildClaim(Box::new(sample_claim(builder))),
        Message::BuildProgress(Box::new(sample_progress(&lease, builder))),
        Message::BuildCancel(Box::new(sample_cancel(&lease, coordinator))),
        Message::BuildStepResult(Box::new(sample_result(&lease, builder))),
        Message::BuildStepResultAck(sample_result_ack(&lease, coordinator)),
    ]
}

fn verify_message(message: &Message, now: Timestamp) -> Result<(), String> {
    match message {
        Message::BuildLease(value) => value.verify(now).map_err(|error| format!("{error:?}")),
        Message::BuildLeaseAck(value) => value.verify(now).map_err(|error| format!("{error:?}")),
        Message::BuildClaim(value) => value.verify(now).map_err(|error| format!("{error:?}")),
        Message::BuildProgress(value) => value.verify(now).map_err(|error| format!("{error:?}")),
        Message::BuildCancel(value) => value.verify(now).map_err(|error| format!("{error:?}")),
        Message::BuildStepResult(value) => {
            value
                .verify_signature()
                .map_err(|error| format!("{error:?}"))?;
            value
                .verify_expiry(now)
                .map_err(|error| format!("{error:?}"))
        }
        Message::BuildStepResultAck(value) => {
            value.verify(now).map_err(|error| format!("{error:?}"))
        }
        _ => unreachable!("only build messages"),
    }
}

#[test]
fn signed_build_messages_round_trip_and_reject_tampering_expiry_and_unknown_fields() {
    let coordinator = key(1);
    let builder = key(2);
    let other = key(3);
    let now = at(30);
    let messages = build_messages(&coordinator, &builder);
    assert_eq!(messages.len(), 7);
    for (index, message) in messages.iter().enumerate() {
        message.validate().unwrap();
        verify_message(message, now).unwrap();
        let env = envelope(message.clone(), index);
        let frame = encode_envelope(&env).unwrap();
        assert_eq!(encode_envelope(&env).unwrap(), frame, "deterministic frame");
        assert_eq!(decode_envelope(&frame).unwrap(), env, "round-trip");
        let payload = encode_payload(&env).unwrap();
        let decoded: Envelope = decode_payload(&payload).unwrap();
        assert_eq!(decoded, env);

        // Every truncation point fails cleanly.
        for cut in 0..frame.len() {
            assert!(
                decode_envelope(&frame[..cut]).is_err(),
                "truncated build frame must fail (variant {index}, cut {cut})"
            );
        }
        // Trailing bytes are rejected.
        let mut trailing = frame.clone();
        trailing.push(0);
        assert!(decode_envelope(&trailing).is_err());

        // Unknown fields are rejected at envelope and message payload level.
        let mut value = serde_json::to_value(message).unwrap();
        let object = value
            .get_mut("data")
            .and_then(|data| data.as_object_mut())
            .expect("adjacently tagged build message has an object payload");
        object.insert("unexpected_field".into(), serde_json::json!(true));
        let bytes = canonicalize_value(&value).unwrap();
        assert!(
            decode_payload::<Message>(&bytes).is_err(),
            "unknown build message field must fail (variant {index})"
        );
        let mut envelope_value = serde_json::to_value(&env).unwrap();
        envelope_value
            .as_object_mut()
            .unwrap()
            .insert("unexpected_envelope_field".into(), serde_json::json!(1));
        let bytes = canonicalize_value(&envelope_value).unwrap();
        assert!(
            decode_payload::<Envelope>(&bytes).is_err(),
            "unknown envelope field must fail (variant {index})"
        );

        // A message with its signature removed is rejected.
        let mut unsigned = serde_json::to_value(message).unwrap();
        let signature_field = if index == 5 {
            "builder_signature"
        } else {
            "signature"
        };
        unsigned
            .get_mut("data")
            .and_then(|data| data.as_object_mut())
            .expect("build message data is an object")
            .remove(signature_field);
        let bytes = canonicalize_value(&unsigned).unwrap();
        let unsigned_message: Message = decode_payload(&bytes).unwrap();
        assert!(
            verify_message(&unsigned_message, now).is_err(),
            "variant {index} without {signature_field} must not verify"
        );

        // Replacing the signature with a foreign-key signature fails.
        let mut foreign = message.clone();
        let other_signature = other.sign(b"not-the-message");
        match &mut foreign {
            Message::BuildLease(value) => value.signature = Some(other_signature.clone()),
            Message::BuildLeaseAck(value) => value.signature = Some(other_signature.clone()),
            Message::BuildClaim(value) => value.signature = Some(other_signature.clone()),
            Message::BuildProgress(value) => value.signature = Some(other_signature.clone()),
            Message::BuildCancel(value) => value.signature = Some(other_signature.clone()),
            Message::BuildStepResult(value) => {
                value.builder_signature = Some(other_signature.clone())
            }
            Message::BuildStepResultAck(value) => value.signature = Some(other_signature.clone()),
            _ => unreachable!(),
        }
        assert!(verify_message(&foreign, now).is_err());
    }

    // Expired / not-yet-valid windows fail at the message verification layer.
    let mut lease = sample_lease(&coordinator, &builder);
    let valid = lease.clone();
    let expired = at(120 + nod_domain::trust::MAX_CLOCK_SKEW_SECS + 1);
    assert!(matches!(
        valid.verify(expired),
        Err(nod_domain::build::BuildError::LeaseExpired(_))
    ));
    let before = at(-nod_domain::trust::MAX_CLOCK_SKEW_SECS - 1);
    assert!(matches!(
        valid.verify(before),
        Err(nod_domain::build::BuildError::LeaseConflict(_))
    ));
    // Signed content tamper is caught by the signature check.
    lease.lease_id = LeaseId::parse("lease-tampered").unwrap();
    assert!(lease.verify(now).is_err());

    // Schema version and zero fencing/epoch/sequence are rejected.
    let mut bad_schema = sample_lease(&coordinator, &builder);
    bad_schema.schema_version = 2;
    bad_schema.signature = None;
    assert!(bad_schema.validate_fields().is_err());
    let mut bad_epoch = sample_lease(&coordinator, &builder);
    bad_epoch.authority_epoch = 0;
    bad_epoch.signature = None;
    assert!(bad_epoch.validate_fields().is_err());
    let mut bad_token = sample_lease(&coordinator, &builder);
    bad_token.fencing_token = 0;
    bad_token.signature = None;
    assert!(bad_token.validate_fields().is_err());

    // Per-message semantic bounds.
    let lease = sample_lease(&coordinator, &builder);
    let mut ack = sample_lease_ack(&lease, &builder);
    ack.queued = true;
    ack.accepted = false;
    ack.signature = None;
    assert!(ack.validate_fields().is_err());

    let mut claim = sample_claim(&builder);
    claim.available_slots = 0;
    claim.signature = None;
    assert!(claim.validate_fields().is_err());
    let mut claim = sample_claim(&builder);
    claim.adapters = vec![
        nod_domain::build::BuildSystemId::parse("test").unwrap(),
        nod_domain::build::BuildSystemId::parse("test").unwrap(),
    ];
    claim.signature = None;
    assert!(claim.validate_fields().is_err());
    let mut claim = sample_claim(&builder);
    claim.adapters = (0..=MAX_CLAIM_LABELS)
        .map(|index| nod_domain::build::BuildSystemId::parse(&format!("a{index}")).unwrap())
        .collect();
    claim.signature = None;
    assert!(claim.validate_fields().is_err());

    let mut progress = sample_progress(&lease, &builder);
    progress.percent = Some(101);
    progress.signature = None;
    assert!(progress.validate_fields().is_err());
    let mut progress = sample_progress(&lease, &builder);
    progress.renew_requested = true;
    progress.requested_expires_at = None;
    progress.signature = None;
    assert!(progress.validate_fields().is_err());
    let mut progress = sample_progress(&lease, &builder);
    progress.progress_seq = 0;
    progress.signature = None;
    assert!(progress.validate_fields().is_err());

    let mut cancel = sample_cancel(&lease, &coordinator);
    cancel.step_ids.clear();
    cancel.signature = None;
    assert!(cancel.validate_fields().is_err());
    let mut cancel = sample_cancel(&lease, &coordinator);
    cancel.step_ids = (0..=MAX_CANCEL_STEPS)
        .map(|index| StepId::parse(&format!("s{index}")).unwrap())
        .collect();
    cancel.signature = None;
    assert!(cancel.validate_fields().is_err());
    let mut cancel = sample_cancel(&lease, &coordinator);
    cancel.reason = "bad\u{0}reason".into();
    cancel.signature = None;
    assert!(cancel.validate_fields().is_err());

    let mut result = sample_result(&lease, &builder);
    result.outputs.clear();
    result.builder_signature = None;
    assert!(result.validate().is_err());
    let mut result = sample_result(&lease, &builder);
    result.failure = Some(nod_domain::build::BuildFailure {
        code: "build.execution_failed".into(),
        detail: "bad".into(),
    });
    result.builder_signature = None;
    assert!(result.validate().is_err());
    let mut result = sample_result(&lease, &builder);
    result.nonce = None;
    result.builder_signature = None;
    assert!(result.validate().is_err());
    let mut result = sample_result(&lease, &builder);
    result.expires_at = Some(result.completed_at);
    result.builder_signature = None;
    assert!(result.validate().is_err());

    let mut result_ack = sample_result_ack(&lease, &coordinator);
    result_ack.attempt = 0;
    result_ack.signature = None;
    assert!(result_ack.validate_fields().is_err());
    let mut result_ack = sample_result_ack(&lease, &coordinator);
    result_ack.duplicate = true;
    result_ack.accepted = false;
    result_ack.signature = None;
    assert!(result_ack.validate_fields().is_err());
}

#[test]
fn malformed_truncated_oversized_and_unknown_frames_are_rejected() {
    let coordinator = key(1);
    let builder = key(2);
    let lease = sample_lease(&coordinator, &builder);
    let env = envelope(Message::BuildLease(Box::new(lease)), 1);
    let frame = encode_envelope(&env).unwrap();

    // Length-prefix edge cases.
    assert!(decode_single_frame::<Envelope>(&[]).is_err());
    assert!(decode_single_frame::<Envelope>(&[0, 0, 0]).is_err());
    let mut empty = frame.clone();
    empty[..4].copy_from_slice(&0u32.to_be_bytes());
    assert!(decode_single_frame::<Envelope>(&empty).is_err());
    let mut short = frame.clone();
    let short_len = (frame.len() - 5) as u32;
    short[..4].copy_from_slice(&short_len.to_be_bytes());
    assert!(decode_single_frame::<Envelope>(&short).is_err());
    let mut oversized = frame.clone();
    oversized[..4].copy_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes());
    assert!(matches!(
        decode_single_frame::<Envelope>(&oversized),
        Err(ProtocolFailure::FrameTooLarge { .. })
    ));
    assert!(decode_frame::<Envelope>(&oversized).is_err());
    // decode_payload checks length before parsing; no 8 MiB+ JSON allocation.
    let oversized_payload = vec![b'{'; MAX_FRAME_BYTES + 1];
    assert!(matches!(
        decode_payload::<Envelope>(&oversized_payload),
        Err(ProtocolFailure::FrameTooLarge { .. })
    ));

    // Malformed JSON and noncanonical encodings.
    let malformed = [
        b"".as_slice(),
        b"{",
        b"null",
        b"[]",
        b"{ \"protocol_version\": 1 }",
        b"{\"protocol_version\":1,\"protocol_version\":1}",
        b"{\"protocol_version\":1.5}",
        b"{\"protocol_version\":\"1\"}",
        b"{\"protocol_version\":1,\"message_id\":\"m\",\"sent_at\":\"2023-11-14T22:13:20Z\",\"message\":{\"type\":\"build_lease\",\"data\":{}}}",
        b"{\"message\":{\"type\":\"unknown_build_message\",\"data\":{}},\"message_id\":\"m\",\"protocol_version\":1,\"sent_at\":\"2023-11-14T22:13:20Z\"}",
    ];
    for bytes in malformed {
        assert!(
            decode_payload::<Envelope>(bytes).is_err(),
            "malformed payload accepted: {:?}",
            String::from_utf8_lossy(bytes)
        );
        assert!(decode_envelope(bytes).is_err());
    }
}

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

    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next() as usize) % max
        }
    }
}

#[test]
fn seeded_fuzz_harness_build_message_codec_never_panics_and_rejects_mutations() {
    let coordinator = key(1);
    let builder = key(2);
    let templates = build_messages(&coordinator, &builder);
    let template_frames: Vec<(Message, Vec<u8>)> = templates
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let frame = encode_envelope(&envelope(message.clone(), index)).unwrap();
            (message.clone(), frame)
        })
        .collect();
    let now = at(30);
    let mut rng = Rng::new(0xB01D_5EED);

    for iteration in 0..240u64 {
        let (template, frame) = &template_frames[(iteration as usize) % template_frames.len()];
        let mut mutated = frame.clone();
        let mutations = 1 + rng.range(8);
        for _ in 0..mutations {
            let index = rng.range(mutated.len());
            mutated[index] ^= (rng.next() as u8).max(1);
        }
        if mutated != *frame {
            match decode_envelope(&mutated) {
                Err(_) => {}
                Ok(decoded) => {
                    // Unsigned envelope metadata may change while the signed
                    // message payload stays identical; any decoded payload that
                    // differs from the template must fail message verification.
                    if &decoded.message != template {
                        assert!(
                            verify_message(&decoded.message, now).is_err(),
                            "mutated build message verified (iteration {iteration})"
                        );
                    }
                }
            }
        }

        // Random/truncated bytes.
        let garbage_len = rng.range(2048);
        let mut garbage = Vec::with_capacity(garbage_len);
        while garbage.len() < garbage_len {
            garbage.extend_from_slice(&rng.next().to_le_bytes());
        }
        let _ = decode_envelope(&garbage);
        let _ = decode_single_frame::<Envelope>(&garbage);
        let _ = decode_payload::<Message>(&garbage);
        let cut = rng.range(frame.len());
        assert!(decode_envelope(&frame[..cut]).is_err());

        // Random JSON type/unknown-field mutation of a template message.
        let original_value = serde_json::to_value(template).unwrap();
        let original_bytes = canonicalize_value(&original_value).unwrap();
        let mut value = original_value;
        match rng.range(4) {
            0 => {
                if let Some(object) = value.get_mut("data").and_then(|data| data.as_object_mut()) {
                    object.insert(
                        format!("fuzz_{}", rng.range(100)),
                        serde_json::json!(rng.next() % 1000),
                    );
                }
            }
            1 => {
                if let Some(object) = value.get_mut("data").and_then(|data| data.as_object_mut()) {
                    if let Some(key) = object.keys().next().cloned() {
                        object.insert(key, serde_json::Value::Null);
                    }
                }
            }
            2 => {
                if let Some(object) = value.get_mut("data").and_then(|data| data.as_object_mut()) {
                    object.remove("schema_version");
                }
            }
            _ => {
                value = serde_json::Value::String("not-an-object".into());
            }
        }
        if let Ok(bytes) = canonicalize_value(&value) {
            if bytes == original_bytes {
                continue;
            }
            let decoded = decode_payload::<Message>(&bytes);
            if let Ok(decoded) = decoded {
                assert!(
                    decoded.validate().is_err() || verify_message(&decoded, now).is_err(),
                    "fuzzed message unexpectedly accepted (iteration {iteration})"
                );
            }
        }
    }
}

#[test]
fn build_graph_feature_requires_explicit_negotiation_without_silent_downgrade() {
    let capabilities = vec!["capabilities-v1".to_string()];
    let available = vec![
        "capabilities-v1".to_string(),
        BUILD_GRAPH_FEATURE.to_string(),
    ];
    let old_peer = negotiate_features(&capabilities, &capabilities, &available).unwrap();
    assert_eq!(old_peer, vec!["capabilities-v1".to_string()]);
    assert!(!old_peer
        .iter()
        .any(|feature| feature == BUILD_GRAPH_FEATURE));

    let new_offered = vec![
        "capabilities-v1".to_string(),
        BUILD_GRAPH_FEATURE.to_string(),
    ];
    let negotiated = negotiate_features(&new_offered, &capabilities, &available).unwrap();
    assert!(negotiated
        .iter()
        .any(|feature| feature == BUILD_GRAPH_FEATURE));

    let required = vec![
        "capabilities-v1".to_string(),
        BUILD_GRAPH_FEATURE.to_string(),
    ];
    assert!(matches!(
        negotiate_features(&capabilities, &required, &available),
        Err(ProtocolFailure::MissingFeature(_))
    ));
    // Feature names are exact; malformed lookalikes are not negotiated.
    let lookalike = negotiate_features(
        &[
            "capabilities-v1".to_string(),
            "build-graph-v1-preview".to_string(),
        ],
        &capabilities,
        &available,
    )
    .unwrap();
    assert!(!lookalike
        .iter()
        .any(|feature| feature == BUILD_GRAPH_FEATURE));
}
