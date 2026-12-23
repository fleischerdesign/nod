//! Multi-node coordinator worker integration tests over loopback Iroh and the
//! optional TLS fallback gateway. No public relays or network are used.

use std::path::Path;
use std::sync::Arc;

use nod_application::coordinator::CoordinatorControlPort;
use nod_application::execution::ExecutionRouter;
use nod_coordinator::harness::{
    allow_policy, client_config, coordinator_authority, start_tls_node, HarnessExecutor,
    TestArtifactCache, TestCoordinator, TestCoordinatorSpec, TestNode, TestNodeSpec,
    TestSecretPort,
};
use nod_coordinator::{
    CoordinatorNodeRegistration, CoordinatorPorts, CoordinatorWorker, CoordinatorWorkerConfig,
};
use nod_domain::artifact::ArtifactHash;
use nod_domain::capability::NodeCapabilityId;
use nod_domain::coordinator::CoordinatorQueueState;
use nod_domain::errors::NodError;
use nod_domain::host::{HostEntity, NodePeer};
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::capability_executor::{CapabilityRequest, RemoteNodePort};
use nod_domain::ports::transport::TransportPort;
use nod_domain::secret::RekeyOptions;
use nod_domain::time::now;
use nod_domain::trust::Principal;
use nod_infrastructure::node_protocol::IrohRemoteNodePort;
use nod_protocol::messages::{AuditForward, AuditRecord, Heartbeat};

fn node_id(seed: u8) -> nod_domain::identity::NodeId {
    NodeKeypair::from_secret_bytes([seed; 32]).node_id()
}

fn node_capabilities() -> Vec<String> {
    vec![
        "exec.probe".into(),
        "exec.status".into(),
        "exec.build".into(),
        "exec.activate".into(),
        "exec.rollback".into(),
        "exec.health".into(),
    ]
}

fn coordinator_policy(
    coordinator: nod_domain::identity::NodeId,
) -> nod_domain::governance::PolicySet {
    allow_policy(&[format!("node:{coordinator}")], &node_capabilities())
}

#[tokio::test]
async fn direct_topology_presence_desired_state_reconnect_fleet_routing_audit_and_isolation() {
    let coord_seed = 101;
    let node_a_seed = 102;
    let node_b_seed = 103;
    let coord_id = node_id(coord_seed);
    let node_a_id = node_id(node_a_seed);
    let node_b_id = node_id(node_b_seed);

    let mut coord_spec = TestCoordinatorSpec::new(coord_seed);
    coord_spec.node_anchors = vec![node_a_id, node_b_id];
    let coordinator = TestCoordinator::start(coord_spec, false).await.unwrap();
    assert_eq!(coordinator.node_id, coord_id);

    let mut node_a = TestNode::start_iroh(
        TestNodeSpec::new("atlas", node_a_seed)
            .with_trust_anchors([coord_id])
            .with_capabilities(node_capabilities())
            .with_authority(coordinator_authority(coord_id, Some("acme".into())))
            .with_policy(coordinator_policy(coord_id)),
    )
    .await
    .unwrap();
    let mut node_b = TestNode::start_iroh(
        TestNodeSpec::new("borea", node_b_seed)
            .with_trust_anchors([coord_id])
            .with_capabilities(node_capabilities())
            .with_authority(coordinator_authority(coord_id, Some("acme".into())))
            .with_policy(coordinator_policy(coord_id)),
    )
    .await
    .unwrap();

    for node in [&node_a, &node_b] {
        let record = coordinator
            .worker
            .register_node(node.registration())
            .unwrap();
        assert_eq!(record.node_id, node.node_id);
        let refreshed = coordinator
            .worker
            .refresh_node(node.node_id, now())
            .await
            .unwrap();
        assert!(refreshed.online);
        assert!(refreshed.supports_capability("exec.probe"));
        assert_eq!(refreshed.tenant.as_deref(), Some("acme"));
    }

    // Fleet operation routing through the shared capability router.
    let result = coordinator
        .worker
        .execute_capability(
            node_a_id,
            "exec.probe",
            serde_json::json!({"hello": "direct"}),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result["echo"]["hello"], "direct");
    assert!(node_a
        .calls
        .lock()
        .unwrap()
        .contains(&"exec.probe".to_string()));

    // Presence heartbeat sequence monotonicity.
    let heartbeat = |sequence| Heartbeat {
        node_id: node_a_id,
        sequence,
        sent_at: now(),
    };
    let record = coordinator
        .worker
        .record_heartbeat(&heartbeat(1), now())
        .unwrap();
    assert!(record.online);
    coordinator
        .worker
        .record_heartbeat(&heartbeat(2), now())
        .unwrap();
    let stale = coordinator
        .worker
        .record_heartbeat(&heartbeat(1), now())
        .unwrap_err();
    assert!(matches!(stale, NodError::Conflict { .. }));

    // Offline desired-state queue: stop node B, enqueue, fail delivery, restart
    // with a new endpoint, refresh presence and resume delivery.
    node_b.stop().await;
    let queued = coordinator
        .worker
        .enqueue_desired_state(
            node_b_id,
            serde_json::json!({"resources": [{"kind": "test", "id": "one"}]}),
            "rev-1",
            Some(1),
            now(),
        )
        .unwrap();
    assert_eq!(queued.version, 1);
    let failed = coordinator.worker.deliver_pending(now()).await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].state, CoordinatorQueueState::Pending);
    assert_eq!(failed[0].attempts, 1);
    assert!(failed[0].next_attempt_at.is_some());
    let snapshot = coordinator.worker.snapshot();
    assert!(
        !snapshot
            .nodes
            .iter()
            .find(|n| n.node_id == node_b_id)
            .unwrap()
            .online
    );

    let new_ticket = node_b.start().await.unwrap();
    coordinator
        .worker
        .update_node_endpoint(node_b_id, new_ticket)
        .unwrap();
    let refreshed = coordinator
        .worker
        .refresh_node(node_b_id, now())
        .await
        .unwrap();
    assert!(refreshed.online);
    let later = now() + chrono::Duration::seconds(120);
    let delivered = coordinator.worker.deliver_pending(later).await.unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].state, CoordinatorQueueState::Acked);
    let authority = node_b.authority_state().unwrap();
    let desired = authority.desired.unwrap();
    assert_eq!(desired.revision, "rev-1");
    assert_eq!(desired.version, 1);
    assert_eq!(desired.authority_epoch, 1);

    // Advance node A's authority epoch, then verify lease conflict and stale
    // epoch rejection against the new epoch.
    let epoch_two = coordinator
        .worker
        .set_desired_state(
            node_a_id,
            serde_json::json!({"resources": [{"kind": "test", "id": "epoch-two"}]}),
            "rev-2",
            Some(2),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(epoch_two.state, CoordinatorQueueState::Acked);
    let holder_a = node_id(150);
    let holder_b = node_id(151);
    let lease = coordinator
        .worker
        .renew_lease(node_a_id, "lease-a", holder_a, Some(60), Some(2), now())
        .await
        .unwrap();
    assert_eq!(
        lease.state,
        nod_domain::coordinator::CoordinatorLeaseState::Active
    );
    let conflict = coordinator
        .worker
        .renew_lease(node_a_id, "lease-b", holder_b, Some(60), Some(2), now())
        .await
        .unwrap_err();
    assert!(
        matches!(conflict, NodError::Policy { ref code, .. } if code == "authority.lease_conflict"),
        "unexpected error: {conflict:?}"
    );
    let stale = coordinator
        .worker
        .renew_lease(node_a_id, "lease-stale", holder_a, Some(60), Some(1), now())
        .await
        .unwrap_err();
    assert!(
        matches!(stale, NodError::Policy { ref code, .. } if code == "authority.stale_epoch"),
        "unexpected error: {stale:?}"
    );
    let revoked = coordinator
        .worker
        .revoke_lease(node_a_id, "lease-a", Some(2), "test revoke", now())
        .await
        .unwrap();
    assert_eq!(
        revoked.state,
        nod_domain::coordinator::CoordinatorLeaseState::Revoked
    );

    // Audit forwarding from node A to the coordinator endpoint.
    let audit_client = Arc::new(IrohRemoteNodePort::new_with_transport(
        node_a.config.clone(),
        node_a.keypair.clone(),
        node_a.transport.clone().unwrap(),
    ));
    let coordinator_peer = NodePeer {
        host: "coordinator".into(),
        node_id: Some(coord_id),
        endpoint: Some(coordinator.ticket.clone()),
        expected_capabilities: Vec::new(),
    };
    let signed_record = |sequence: u64| {
        let mut entry = nod_domain::audit::AuditEntry::at(
            now(),
            "atlas",
            nod_domain::audit::AuditOperation::deploy(),
            "completed",
        )
        .with_actor_chain(vec![Principal::platform(
            "acme",
            "operator",
            vec!["operator".into()],
        )]);
        entry.version = Some(nod_domain::audit::AUDIT_ENTRY_VERSION);
        entry.seq = Some(sequence);
        entry.prev_hash = Some(nod_domain::audit::AUDIT_GENESIS_PREV_HASH.to_string());
        entry.hash = Some("a".repeat(64));
        entry.signature = Some("b".repeat(128));
        entry.key_id = Some("c".repeat(64));
        let record =
            nod_domain::audit_forward::SignedAuditRecord::from_entry(&node_a.keypair, entry)
                .unwrap();
        AuditRecord {
            node_id: record.node_id,
            sequence: record.sequence,
            entry: serde_json::to_value(&record.entry).unwrap(),
            signature: record.signature,
        }
    };
    let forward = AuditForward {
        batch_id: "batch-1".into(),
        node_id: node_a_id,
        from_sequence: 1,
        to_sequence: 2,
        records: vec![signed_record(1), signed_record(2)],
    };
    let ack = audit_client
        .send_audit_forward(&coordinator_peer, forward)
        .await
        .unwrap();
    assert!(ack.accepted);
    assert_eq!(ack.through_sequence, 2);
    let snapshot = coordinator.worker.snapshot();
    assert_eq!(snapshot.audit.collected_batches, 1);
    assert_eq!(snapshot.audit.collected_records, 2);
    assert_eq!(
        snapshot
            .audit
            .last_sequence_by_node
            .get(&node_a_id.to_hex()),
        Some(&2)
    );
    assert_eq!(
        coordinator
            .worker
            .audit_collector()
            .collected_entries()
            .len(),
        2
    );

    // Revocation and default-deny policy enforcement still hold.
    node_a.revoke_key(coord_id).unwrap();
    let error = coordinator
        .worker
        .execute_capability(
            node_a_id,
            "exec.probe",
            serde_json::json!({}),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("revoked"), "got: {error:?}");

    let default_deny_id = node_id(104);
    let mut default_deny = TestNode::start_iroh(
        TestNodeSpec::new("deny", 104)
            .with_trust_anchors([coord_id])
            .with_capabilities(vec!["exec.probe".into()])
            .with_authority(coordinator_authority(coord_id, Some("acme".into()))),
    )
    .await
    .unwrap();
    coordinator
        .worker
        .register_node(default_deny.registration())
        .unwrap();
    coordinator
        .worker
        .refresh_node(default_deny_id, now())
        .await
        .unwrap();
    let denied = coordinator
        .worker
        .execute_capability(
            default_deny_id,
            "exec.probe",
            serde_json::json!({}),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(denied, NodError::Policy { ref code, .. } if code == "policy.denied"),
        "got: {denied:?}"
    );

    // Tenant mismatch is rejected at registration.
    let registration = CoordinatorNodeRegistration::new(
        node_id(105),
        "foreign",
        "nod-iroh:v1:ticket",
        Some("beta".into()),
        Some("default".into()),
    );
    let error = coordinator.worker.register_node(registration).unwrap_err();
    assert!(matches!(error, NodError::Refused { .. }), "got: {error:?}");
    let mut foreign_spec = TestNodeSpec::new("foreign", 105);
    foreign_spec.tenant = Some("beta".into());
    let mut foreign_node = TestNode::start_iroh(
        foreign_spec
            .with_trust_anchors([coord_id])
            .with_capabilities(vec!["exec.probe".into()]),
    )
    .await
    .unwrap();
    let cross_tenant = coordinator
        .client
        .descriptor(&foreign_node.peer())
        .await
        .unwrap_err();
    assert!(
        cross_tenant.to_string().contains("tenant mismatch")
            || matches!(
                cross_tenant,
                NodError::Unauthorized { .. } | NodError::Refused { .. }
            ),
        "got: {cross_tenant:?}"
    );
    foreign_node.stop().await;

    node_a.stop().await;
    default_deny.stop().await;
    coordinator.stop().await;
}

#[tokio::test]
async fn customer_gateway_topology_routes_platform_intent_to_target_node() {
    let gateway_seed = 201;
    let target_seed = 202;
    let platform_seed = 203;
    let gateway_id = node_id(gateway_seed);
    let target_id = node_id(target_seed);
    let platform_id = node_id(platform_seed);

    let mut target = TestNode::start_iroh(
        TestNodeSpec::new("edge-target", target_seed)
            .with_trust_anchors([gateway_id])
            .with_capabilities(node_capabilities())
            .with_authority(coordinator_authority(gateway_id, Some("acme".into())))
            .with_policy(allow_policy(
                &[format!("node:{gateway_id}")],
                &node_capabilities(),
            )),
    )
    .await
    .unwrap();

    let mut gateway_spec = TestCoordinatorSpec::new(gateway_seed);
    gateway_spec.node_anchors = vec![platform_id, target_id];
    gateway_spec.policy = Some(allow_policy(
        &["platform:acme/*".into()],
        &["coordinate.apply".into()],
    ));
    gateway_spec.capabilities = vec!["coordinate.apply".into()];
    let gateway = TestCoordinator::start(gateway_spec, true).await.unwrap();
    gateway.worker.register_node(target.registration()).unwrap();
    gateway.worker.refresh_node(target_id, now()).await.unwrap();

    let platform_key = Arc::new(NodeKeypair::from_secret_bytes([platform_seed; 32]));
    let platform_client = IrohRemoteNodePort::new(
        client_config(Some("acme".into()), Some("default".into()), &[gateway_id]),
        platform_key,
    );
    let gateway_peer = NodePeer {
        host: "gateway".into(),
        node_id: Some(gateway_id),
        endpoint: Some(gateway.ticket.clone()),
        expected_capabilities: vec![NodeCapabilityId::parse("coordinate.apply").unwrap()],
    };
    let request = CapabilityRequest::new(
        NodeCapabilityId::parse("coordinate.apply").unwrap(),
        "gateway",
        serde_json::json!({
            "targets": [target_id],
            "desired_state": {"resources": [{"kind": "gateway", "id": "edge"}]},
            "revision": "gateway-rev-1",
            "authority_epoch": 1
        }),
    )
    .with_actor_chain(vec![Principal::platform(
        "acme",
        "operator",
        vec!["operator".into()],
    )]);
    let result = platform_client
        .execute_capability(&gateway_peer, request, None)
        .await
        .unwrap();
    assert!(
        result.result.is_array(),
        "unexpected gateway result: {}",
        result.result
    );
    let authority = target.authority_state().unwrap();
    assert_eq!(authority.desired.unwrap().revision, "gateway-rev-1");

    target.stop().await;
    gateway.stop().await;
}

#[tokio::test]
async fn tls_fallback_path_runs_node_protocol_and_coordinator_worker() {
    let client_seed = 211;
    let node_seed = 212;
    let client_key = Arc::new(NodeKeypair::from_secret_bytes([client_seed; 32]));
    let client_id = client_key.node_id();
    let node_id = node_id(node_seed);
    let spec = TestNodeSpec::new("tls-node", node_seed)
        .with_trust_anchors([client_id])
        .with_capabilities(vec!["exec.probe".into()])
        .with_authority(coordinator_authority(client_id, Some("acme".into())))
        .with_policy(allow_policy(
            &[format!("node:{client_id}")],
            &["exec.probe".into()],
        ));
    let (gateway, server, client, _, _holder) =
        start_tls_node(spec, client_key.clone(), &[node_id])
            .await
            .unwrap();
    let local_executor = Arc::new(HarnessExecutor::new(
        nod_coordinator::harness::node_descriptor(
            &client_config(Some("acme".into()), Some("default".into()), &[node_id]),
            &client_key,
        ),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    ));
    let client = Arc::new(client);
    let remote_tls: Arc<dyn RemoteNodePort> = client.clone();
    let control_tls: Arc<dyn CoordinatorControlPort> = client.clone();
    let router = Arc::new(ExecutionRouter::new(local_executor, remote_tls.clone()));
    let worker = CoordinatorWorker::new(
        CoordinatorWorkerConfig::new(
            client_key.clone(),
            Some("acme".into()),
            Some("default".into()),
        ),
        remote_tls,
        control_tls,
        router,
    );
    worker
        .register_node(CoordinatorNodeRegistration::new(
            node_id,
            "tls-node",
            gateway.url(),
            Some("acme".into()),
            Some("default".into()),
        ))
        .unwrap();
    let refreshed = worker.refresh_node(node_id, now()).await.unwrap();
    assert!(refreshed.online);
    let result = worker
        .execute_capability(
            node_id,
            "exec.probe",
            serde_json::json!({"tls": true}),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result["echo"]["tls"], true);
    let delivered = worker
        .set_desired_state(
            node_id,
            serde_json::json!({"resources": []}),
            "tls-rev-1",
            Some(1),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(delivered.state, CoordinatorQueueState::Acked);
    server.shutdown().await;
    let _ = gateway.close().await;
}

#[tokio::test]
async fn coordinator_artifact_and_secret_test_ports_are_exercised() {
    let artifacts = Arc::new(TestArtifactCache::default());
    let secrets = Arc::new(TestSecretPort::default());
    let mut spec = TestCoordinatorSpec::new(221);
    spec.ports = CoordinatorPorts {
        artifacts: Some(artifacts.clone()),
        secrets: Some(secrets.clone()),
    };
    let coordinator = TestCoordinator::start(spec, false).await.unwrap();
    let data = b"coordinator artifact bytes";
    let hash = ArtifactHash::of_bytes(data);
    coordinator
        .worker
        .store_artifact(&hash, data)
        .await
        .unwrap();
    let loaded = coordinator.worker.load_artifact(&hash, 1024).await.unwrap();
    assert_eq!(loaded, data);
    let host = HostEntity::new("atlas", "local", false);
    let report = coordinator
        .worker
        .check_secrets(&host, Path::new("/flake"))
        .await
        .unwrap();
    assert!(report.valid);
    let rekey = coordinator
        .worker
        .rekey_secrets(&host, Path::new("/flake"), &RekeyOptions::default())
        .await
        .unwrap();
    assert!(rekey.ok);
    assert_eq!(secrets.check_calls(), 1);
    assert_eq!(secrets.rekey_calls(), 1);
    coordinator.stop().await;
}
