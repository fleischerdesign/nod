//! Coordinator registry/presence-backed cache availability hints: TTL
//! fail-closed, clock-skew clamping, offline/revocation purge and bounded
//! namespace-scoped listing. Uses the real I7 coordinator worker/harness.

use std::collections::BTreeMap;

use nod_coordinator::harness::{TestCoordinator, TestCoordinatorSpec};
use nod_coordinator::worker::CoordinatorNodeRegistration;
use nod_domain::artifact::ArtifactHash;
use nod_domain::cache::model::CacheNamespace;
use nod_domain::cache::peer::{CacheAvailabilityRecord, CacheTier};
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::ports::cache_peer::CacheAvailabilityHintPort;
use nod_domain::time::{from_unix_secs, now, Timestamp};
use nod_protocol::messages::{Heartbeat, Presence};

fn node_id(seed: u8) -> NodeId {
    NodeKeypair::from_secret_bytes([seed; 32]).node_id()
}

fn hint(
    node: NodeId,
    namespace: &str,
    tier: CacheTier,
    expires: u64,
    wave: Option<u32>,
) -> CacheAvailabilityRecord {
    CacheAvailabilityRecord {
        node_id: node,
        namespace: CacheNamespace::parse(namespace).unwrap(),
        store_path: Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()),
        manifest_hash: ArtifactHash::of_bytes(b"manifest"),
        tier,
        expires_at: from_unix_secs(expires),
        capacity_hint: Some(4096),
        authoritative: false,
        rollout_wave: wave,
        previous_generation: false,
    }
}

#[tokio::test]
async fn availability_hints_are_ttl_bound_clamped_and_purged_on_offline_presence() {
    let coordinator = TestCoordinator::start(TestCoordinatorSpec::new(91), false)
        .await
        .expect("coordinator starts");
    let node = node_id(92);
    coordinator
        .worker
        .register_node(CoordinatorNodeRegistration::new(
            node,
            "cache-canary",
            "nod-iroh:v1:test-ticket",
            Some("acme".into()),
            Some("default".into()),
        ))
        .unwrap();
    coordinator
        .worker
        .record_heartbeat(
            &Heartbeat {
                node_id: node,
                sequence: 1,
                sent_at: from_unix_secs(1000),
            },
            from_unix_secs(1000),
        )
        .unwrap();
    let worker = &coordinator.worker;
    let now_ts = from_unix_secs(1000);

    // Valid Tier 1b + Tier 0 hints persist with wave/previous-generation fields.
    let mut valid = hint(node, "default", CacheTier::Tier0, 1120, Some(1));
    valid.previous_generation = true;
    let recorded = worker
        .record_cache_availability(valid.clone(), now_ts)
        .unwrap();
    assert_eq!(recorded.rollout_wave, Some(1));
    assert!(recorded.previous_generation);
    let tier1b = hint(node, "default", CacheTier::Tier1b, 999_999, Some(2));
    let recorded = worker.record_cache_availability(tier1b, now_ts).unwrap();
    // Far-future expiry is clamped fail-closed to the coordinator max TTL.
    assert_eq!(recorded.expires_at, from_unix_secs(1000 + 3600));

    // Already expired and unknown-node hints are rejected.
    assert!(worker
        .record_cache_availability(hint(node, "default", CacheTier::Tier0, 999, None), now_ts)
        .is_err());
    let unknown = node_id(93);
    assert!(worker
        .record_cache_availability(
            hint(unknown, "default", CacheTier::Tier0, 1200, None),
            now_ts
        )
        .is_err());

    // Namespace scoping and TTL expiry filtering.
    let namespace = CacheNamespace::default();
    let other = CacheNamespace::parse("other").unwrap();
    let listed = worker.cache_availability(Some(&namespace), from_unix_secs(1100));
    assert_eq!(listed.len(), 2);
    assert!(worker.cache_availability(Some(&other), now_ts).is_empty());
    assert_eq!(
        worker
            .cache_availability(Some(&namespace), from_unix_secs(1120))
            .len(),
        1
    );
    assert_eq!(
        worker
            .expire_cache_availability(from_unix_secs(5000))
            .unwrap(),
        2
    );

    // Availability hint port reuse.
    let port: &dyn CacheAvailabilityHintPort = worker.as_ref();
    let fresh = hint(node, "default", CacheTier::Tier0, 1200, Some(1));
    worker
        .record_cache_availability(fresh, from_unix_secs(1000))
        .unwrap();
    let hints = port.hints(&namespace, from_unix_secs(1000)).await.unwrap();
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].rollout_wave, Some(1));
    let publish_record = hint(node, "default", CacheTier::Tier0, 1000 + 300, Some(2));
    let now_secs = now().timestamp();
    let mut publish_record = publish_record;
    publish_record.expires_at = from_unix_secs((now_secs + 120) as u64);
    port.publish(&publish_record).await.unwrap();
    assert!(port
        .hints(&namespace, now())
        .await
        .unwrap()
        .iter()
        .any(|record| record.rollout_wave == Some(2)));

    // Offline presence/revocation purges hints and rejects new advertisements.
    worker
        .record_presence(
            &Presence {
                node_id: node,
                online: false,
                tenant: Some("acme".into()),
                sent_at: now(),
            },
            now(),
        )
        .unwrap();
    assert!(worker
        .cache_availability(Some(&namespace), now())
        .is_empty());
    assert!(worker
        .record_cache_availability(hint(node, "default", CacheTier::Tier0, 9_999, None), now())
        .is_err());

    // Re-online, record, then mark_offline also purges.
    worker
        .record_presence(
            &Presence {
                node_id: node,
                online: true,
                tenant: Some("acme".into()),
                sent_at: now(),
            },
            now(),
        )
        .unwrap();
    let re_record = hint(node, "default", CacheTier::Tier2, 9_999, Some(3));
    let expires = now() + chrono::Duration::seconds(120);
    let mut re_record = re_record;
    re_record.expires_at = expires;
    worker.record_cache_availability(re_record, now()).unwrap();
    assert_eq!(worker.cache_availability(Some(&namespace), now()).len(), 1);
    worker
        .mark_offline(node, Some("revoked".into()), now())
        .unwrap();
    assert!(worker
        .cache_availability(Some(&namespace), now())
        .is_empty());

    // Snapshot round-trip carries hints for status/CLI surfaces.
    worker
        .record_presence(
            &Presence {
                node_id: node,
                online: true,
                tenant: Some("acme".into()),
                sent_at: now(),
            },
            now(),
        )
        .unwrap();
    let mut snap_hint = hint(node, "default", CacheTier::Tier0, 9_999, Some(1));
    snap_hint.expires_at = now() + chrono::Duration::seconds(300);
    worker.record_cache_availability(snap_hint, now()).unwrap();
    let snapshot = worker.snapshot();
    assert_eq!(snapshot.cache_availability.len(), 1);
    let json = serde_json::to_string(&snapshot).unwrap();
    let back: nod_domain::coordinator::CoordinatorSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(back.cache_availability.len(), 1);

    // Unused fields for type coverage.
    let _ = BTreeMap::<String, u8>::new();
    let _ = Timestamp::default();
    coordinator.stop().await;
}
