//! Deterministic property-style invariant tests for protocol framing,
//! negotiation and safe-cancellation state machines.

use nod_domain::identity::NodeKeypair;
use nod_domain::time::from_unix_secs;
use nod_protocol::codec::{decode_frame, decode_single_frame, MAX_FRAME_BYTES};
use nod_protocol::messages::{
    decode_envelope, encode_envelope, AuditAck, DesiredStateAck, Envelope, Heartbeat, LeaseAck,
    Message, Presence,
};
use nod_protocol::semantics::{
    negotiate_features, negotiate_versions, CancelOutcome, CriticalSection, InFlightLimiter,
    OperationCancellation, OperationPhase,
};
use nod_protocol::ProtocolFailure;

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

fn envelope(message: Message, seed: u64) -> Envelope {
    Envelope {
        protocol_version: 1,
        message_id: format!("msg-{seed}"),
        correlation_id: seed.is_multiple_of(2).then(|| format!("corr-{seed}")),
        sent_at: from_unix_secs(1_700_000_000 + seed),
        message,
    }
}

#[test]
fn generated_envelopes_round_trip_and_reject_corruption() {
    let key = NodeKeypair::from_secret_bytes([9; 32]).node_id();
    for seed in 1..=160u64 {
        let mut rng = Rng::new(seed);
        let message = match seed % 5 {
            0 => Message::Heartbeat(Heartbeat {
                node_id: key,
                sequence: rng.range(1000) + 1,
                sent_at: from_unix_secs(1_700_000_000 + seed),
            }),
            1 => Message::Presence(Presence {
                node_id: key,
                online: rng.range(2) == 0,
                tenant: (rng.range(2) == 0).then(|| format!("tenant-{}", rng.range(8))),
                sent_at: from_unix_secs(1_700_000_000 + seed),
            }),
            2 => Message::AuditAck(AuditAck {
                batch_id: format!("batch-{}", rng.range(100)),
                through_sequence: rng.range(10_000),
                accepted: rng.range(2) == 0,
                error: None,
            }),
            3 => Message::DesiredStateAck(DesiredStateAck {
                version: rng.range(1000) + 1,
                authority_epoch: rng.range(100) + 1,
                revision: format!("rev-{}", rng.range(100)),
                accepted: true,
                error: None,
            }),
            _ => Message::LeaseAck(LeaseAck {
                lease_id: format!("lease-{}", rng.range(100)),
                authority_epoch: rng.range(100) + 1,
                accepted: rng.range(2) == 0,
                error: None,
            }),
        };
        let env = envelope(message, seed);
        let frame = encode_envelope(&env).unwrap();
        let encoded_again = encode_envelope(&env).unwrap();
        assert_eq!(frame, encoded_again, "deterministic encoding seed {seed}");
        let decoded = decode_envelope(&frame).unwrap();
        assert_eq!(decoded, env, "round-trip seed {seed}");

        // Truncation at any earlier point must fail cleanly.
        let cut = rng.range(frame.len() as u64 - 1) as usize;
        assert!(
            decode_envelope(&frame[..cut]).is_err(),
            "truncated frame must fail seed {seed} cut {cut}"
        );
        // Trailing bytes are rejected by the single-frame decoder.
        let mut trailing = frame.clone();
        trailing.push(0);
        assert!(decode_envelope(&trailing).is_err());
        // Wrong protocol version is rejected on encode and decode.
        let mut wrong_version = env.clone();
        wrong_version.protocol_version = 2;
        assert!(matches!(
            encode_envelope(&wrong_version),
            Err(ProtocolFailure::UnsupportedVersion(2))
        ));
        // Oversized length prefix is rejected without allocation.
        let mut oversized = vec![0u8; 4];
        oversized.copy_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes());
        assert!(matches!(
            decode_frame::<Envelope>(&oversized),
            Err(ProtocolFailure::FrameTooLarge { .. })
        ));
        // Unknown message tag is rejected.
        let bad = br#"{"message":{"type":"unknown","data":{}},"message_id":"m","protocol_version":1,"sent_at":"2023-11-14T22:13:20Z"}"#;
        let mut bad_frame = Vec::new();
        bad_frame.extend_from_slice(&(bad.len() as u32).to_be_bytes());
        bad_frame.extend_from_slice(bad);
        assert!(decode_single_frame::<Envelope>(&bad_frame).is_err());
    }
}

#[test]
fn version_and_feature_negotiation_are_monotone_and_bounded() {
    for seed in 1..=200u64 {
        let mut rng = Rng::new(seed);
        let offered: Vec<u32> = (0..=rng.range(6)).map(|_| rng.range(8) as u32).collect();
        let supported: Vec<u32> = (0..=rng.range(6)).map(|_| rng.range(8) as u32).collect();
        let intersection: Vec<u32> = offered
            .iter()
            .copied()
            .filter(|version| supported.contains(version))
            .collect();
        match negotiate_versions(&offered, &supported) {
            Ok(selected) => {
                assert!(offered.contains(&selected));
                assert!(supported.contains(&selected));
                assert_eq!(selected, *intersection.iter().max().unwrap());
            }
            Err(_) => assert!(intersection.is_empty()),
        }

        let offered_features: Vec<String> = (0..=rng.range(5))
            .map(|_| format!("f{}", rng.range(8)))
            .collect();
        let available: Vec<String> = (0..=rng.range(5))
            .map(|_| format!("f{}", rng.range(8)))
            .collect();
        let required: Vec<String> = (0..=rng.range(2))
            .map(|_| format!("f{}", rng.range(8)))
            .collect();
        let negotiated = negotiate_features(&offered_features, &required, &available);
        let required_ok = required
            .iter()
            .all(|feature| offered_features.contains(feature) && available.contains(feature));
        if required_ok {
            let values = negotiated.unwrap();
            let sorted = {
                let mut copy = values.clone();
                copy.sort();
                copy.dedup();
                copy
            };
            assert_eq!(values, sorted);
            assert!(values.iter().all(|feature| {
                offered_features.contains(feature) && available.contains(feature)
            }));
        } else {
            assert!(matches!(
                negotiated,
                Err(ProtocolFailure::MissingFeature(_))
            ));
        }
    }
}

#[test]
fn cancellation_state_machine_keeps_terminal_states_and_defers_in_critical_sections() {
    for seed in 1..=200u64 {
        let mut rng = Rng::new(seed);
        let mut operation = OperationCancellation::new(format!("op-{seed}"));
        let mut in_critical = false;
        for _ in 0..rng.range(12) + 1 {
            let terminal = matches!(
                operation.phase(),
                OperationPhase::Completed(_)
                    | OperationPhase::Failed(_)
                    | OperationPhase::Cancelled(_)
            );
            match rng.range(6) {
                0 => {
                    let result = operation.begin_running();
                    if terminal {
                        assert!(result.is_err());
                    }
                }
                1 => {
                    let section = match rng.range(5) {
                        0 => CriticalSection::Activate,
                        1 => CriticalSection::Rollback,
                        2 => CriticalSection::Import,
                        3 => CriticalSection::ArtifactVerify,
                        _ => CriticalSection::Build,
                    };
                    let result = operation.enter_critical(section);
                    if result.is_ok() {
                        assert!(!in_critical);
                        in_critical = true;
                    }
                }
                2 => {
                    let result = operation.leave_critical();
                    if let Ok(outcome) = result {
                        assert!(in_critical);
                        in_critical = false;
                        if outcome == CancelOutcome::CancelledNow {
                            assert!(!terminal);
                        }
                    }
                }
                3 => {
                    let outcome = operation.request_cancel();
                    match outcome {
                        CancelOutcome::AlreadyFinished => assert!(terminal),
                        CancelOutcome::DeferredUntilSafePoint => {
                            assert!(in_critical && !terminal);
                            assert!(operation.cancel_requested());
                        }
                        CancelOutcome::CancelledNow => {
                            assert!(!in_critical && !terminal);
                        }
                    }
                }
                4 => {
                    let result = operation.complete("done");
                    if result.is_ok() {
                        assert!(!terminal);
                    } else {
                        assert!(terminal);
                    }
                }
                _ => {
                    let result = operation.fail("failed");
                    if result.is_ok() {
                        assert!(!terminal);
                    } else {
                        assert!(terminal);
                    }
                }
            }
            if matches!(
                operation.phase(),
                OperationPhase::Completed(_)
                    | OperationPhase::Failed(_)
                    | OperationPhase::Cancelled(_)
            ) {
                assert!(operation.final_state().is_some());
            }
        }
    }
}

#[test]
fn in_flight_limiter_never_oversubscribes_or_underflows() {
    let peers = [
        None,
        Some(NodeKeypair::from_secret_bytes([1; 32]).node_id()),
        Some(NodeKeypair::from_secret_bytes([2; 32]).node_id()),
    ];
    for seed in 1..=80u64 {
        let mut rng = Rng::new(seed);
        let mut limiter = InFlightLimiter::new();
        let max_peer = rng.range(4) as usize + 1;
        let max_cap = rng.range(4) as usize + 1;
        let mut held: Vec<(Option<nod_domain::identity::NodeId>, &'static str)> = Vec::new();
        for _ in 0..40 {
            let peer = peers[rng.range(3) as usize];
            let capability = if rng.range(2) == 0 {
                "exec.build"
            } else {
                "exec.probe"
            };
            if rng.range(2) == 0 {
                if limiter.acquire(peer, capability, max_peer, max_cap).is_ok() {
                    held.push((peer, capability));
                }
            } else if let Some((peer, capability)) = held.pop() {
                limiter.release(peer, capability);
            }
            assert!(limiter.peer_in_flight(peer) <= max_peer);
            assert!(limiter.capability_in_flight(capability) <= max_cap);
        }
        for (peer, capability) in held {
            limiter.release(peer, capability);
        }
        for peer in peers {
            assert_eq!(limiter.peer_in_flight(peer), 0);
        }
        assert_eq!(limiter.capability_in_flight("exec.build"), 0);
        assert_eq!(limiter.capability_in_flight("exec.probe"), 0);
    }
}
