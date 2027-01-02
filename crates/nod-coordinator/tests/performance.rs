//! Ignored reproducible performance baseline for Iroh transport, coordinator
//! operations, streams, audit and policy overhead. Run with:
//! `cargo test -p nod-coordinator --test performance -- --ignored --nocapture`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nod_application::remote_security::AuditForwardService;
use nod_coordinator::harness::{
    allow_policy, coordinator_authority, TestCoordinator, TestCoordinatorSpec, TestNode,
    TestNodeSpec,
};
use nod_domain::audit::{AuditEntry, AuditOperation, AUDIT_ENTRY_VERSION, AUDIT_GENESIS_PREV_HASH};
use nod_domain::audit_forward::SignedAuditRecord;
use nod_domain::governance::{
    PolicyDecision, PolicyDocument, PolicyEffect, PolicyRequest, PolicyRule, PolicySet,
};
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::IrohTransportConfig;
use nod_domain::ports::transport::TransportPort;
use nod_domain::time::{from_unix_secs, now};
use nod_infrastructure::transport::{IrohBindOptions, IrohTransport};
use nod_protocol::messages::{AuditForward, AuditRecord};

fn direct_config() -> IrohTransportConfig {
    IrohTransportConfig {
        enabled: true,
        bind_addr: Some("127.0.0.1".into()),
        ipv4: true,
        ipv6: false,
        port: 0,
        ..Default::default()
    }
}

async fn bind_direct(seed: u8) -> Arc<IrohTransport> {
    let keypair = NodeKeypair::from_secret_bytes([seed; 32]);
    IrohTransport::bind_with_options(
        &direct_config(),
        &keypair,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
    )
    .await
    .expect("bind direct loopback Iroh endpoint")
}

fn rss_kib() -> u64 {
    let raw = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    raw.lines()
        .find_map(|line| {
            line.strip_prefix("VmRSS:")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

fn percentile(sorted: &[Duration], pct: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let index = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn signed_audit_records(keypair: &NodeKeypair, count: u64) -> Vec<AuditRecord> {
    (1..=count)
        .map(|sequence| {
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
            let record = SignedAuditRecord::from_entry(keypair, entry).unwrap();
            AuditRecord {
                node_id: record.node_id,
                sequence: record.sequence,
                entry: serde_json::to_value(&record.entry).unwrap(),
                signature: record.signature,
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn iroh_transport_and_coordinator_baseline() {
    let rss_start = rss_kib();

    // Raw transport: 200 sequential request/response round trips.
    let server = bind_direct(241).await;
    let client = bind_direct(242).await;
    let endpoint = server.transport_endpoint().unwrap();
    let client_conn = client.connect(&endpoint).await.unwrap();
    let server_conn = server.accept().await.unwrap();
    let mut client_stream = client_conn.open_stream().await.unwrap();
    let mut server_stream = server_conn.accept_stream().await.unwrap();
    let mut latencies = Vec::with_capacity(200);
    let payload = vec![7u8; 1024];
    for _ in 0..200 {
        let started = Instant::now();
        client_stream.send(&payload).await.unwrap();
        let received = server_stream.recv().await.unwrap().unwrap();
        assert_eq!(received.len(), payload.len());
        server_stream.send(b"ok").await.unwrap();
        let ack = client_stream.recv().await.unwrap().unwrap();
        assert_eq!(ack, b"ok");
        latencies.push(started.elapsed());
    }
    latencies.sort();
    let latency_mean_us = latencies
        .iter()
        .map(|value| value.as_micros())
        .sum::<u128>() as f64
        / latencies.len() as f64;

    // One-way throughput over a fresh stream (64 MiB in 64 KiB sends).
    let mut tx = client_conn.open_stream().await.unwrap();
    let mut rx = server_conn.accept_stream().await.unwrap();
    let total_bytes = 64 * 1024 * 1024usize;
    let chunk = vec![3u8; 64 * 1024];
    let reader = tokio::spawn(async move {
        let mut received = 0usize;
        while received < total_bytes {
            let frame = rx.recv().await.unwrap().unwrap();
            received += frame.len();
        }
        received
    });
    let started = Instant::now();
    let mut sent = 0usize;
    while sent < total_bytes {
        tx.send(&chunk).await.unwrap();
        sent += chunk.len();
    }
    let received = reader.await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(received, total_bytes);
    let throughput_mib_s = total_bytes as f64 / (1024.0 * 1024.0) / elapsed.as_secs_f64();

    // Concurrent streams: 16 streams x 16 small round trips.
    let mut client_streams = Vec::new();
    let mut server_streams = Vec::new();
    for _ in 0..16 {
        client_streams.push(client_conn.open_stream().await.unwrap());
        server_streams.push(server_conn.accept_stream().await.unwrap());
    }
    let started = Instant::now();
    let mut tasks = Vec::new();
    for (mut c, mut s) in client_streams.into_iter().zip(server_streams.into_iter()) {
        tasks.push(tokio::spawn(async move {
            for _ in 0..16 {
                c.send(b"stream").await.unwrap();
                let _ = s.recv().await.unwrap().unwrap();
                s.send(b"ok").await.unwrap();
                let _ = c.recv().await.unwrap().unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let streams_elapsed = started.elapsed();

    // Coordinator worker operations over Iroh direct.
    let coordinator = TestCoordinator::start(TestCoordinatorSpec::new(251), false)
        .await
        .unwrap();
    let coord_id = coordinator.node_id;
    let mut node = TestNode::start_iroh(
        TestNodeSpec::new("perf-node", 252)
            .with_trust_anchors([coord_id])
            .with_capabilities(vec!["exec.probe".into()])
            .with_authority(coordinator_authority(coord_id, Some("acme".into())))
            .with_policy(allow_policy(
                &[format!("node:{coord_id}")],
                &["exec.probe".into()],
            )),
    )
    .await
    .unwrap();
    coordinator
        .worker
        .register_node(node.registration())
        .unwrap();
    coordinator
        .worker
        .refresh_node(node.node_id, now())
        .await
        .unwrap();
    let mut op_latencies = Vec::with_capacity(100);
    for index in 0..100 {
        let started = Instant::now();
        coordinator
            .worker
            .execute_capability(
                node.node_id,
                "exec.probe",
                serde_json::json!({"n": index}),
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        op_latencies.push(started.elapsed());
    }
    op_latencies.sort();
    let op_mean_us = op_latencies
        .iter()
        .map(|value| value.as_micros())
        .sum::<u128>() as f64
        / op_latencies.len() as f64;

    // 32 concurrent operations against the same node connection.
    let started = Instant::now();
    let mut concurrent = tokio::task::JoinSet::new();
    for index in 0..32 {
        let worker = coordinator.worker.clone();
        let node_id = node.node_id;
        concurrent.spawn(async move {
            worker
                .execute_capability(
                    node_id,
                    "exec.probe",
                    serde_json::json!({"concurrent": index}),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
        });
    }
    while let Some(result) = concurrent.join_next().await {
        result.unwrap();
    }
    let concurrent_elapsed = started.elapsed();

    // Audit forwarding acceptance overhead (1024 signed records in one batch).
    let audit_key = NodeKeypair::from_secret_bytes([253; 32]);
    let records = signed_audit_records(&audit_key, 1024);
    let forward = AuditForward {
        batch_id: "perf-batch".into(),
        node_id: audit_key.node_id(),
        from_sequence: 1,
        to_sequence: 1024,
        records,
    };
    let collector =
        AuditForwardService::new(Arc::new(NodeKeypair::from_secret_bytes([254; 32])), 4096);
    let started = Instant::now();
    collector
        .accept_forward(&forward, audit_key.node_id(), now())
        .unwrap();
    let audit_batch_ms = started.elapsed().as_secs_f64() * 1000.0;

    // Policy evaluation overhead (10,000 evaluations).
    let policy = PolicySet::from_document(PolicyDocument {
        version: 1,
        default: PolicyEffect::Allow,
        approvers: Vec::new(),
        rules: vec![PolicyRule {
            id: "perf".into(),
            actors: vec!["*".into()],
            capabilities: vec!["exec.*".into()],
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
    });
    let request = PolicyRequest {
        actor: nod_domain::actor::Actor {
            user: "perf".into(),
            uid: 1000,
            groups: Vec::new(),
            agent: None,
        },
        capability: "exec.probe".into(),
        hosts: Vec::new(),
        now: now(),

        config: None,
    };
    let started = Instant::now();
    for _ in 0..10_000 {
        assert!(matches!(
            policy.evaluate(&request),
            PolicyDecision::Deny { .. }
        ));
    }
    let policy_eval_ns = started.elapsed().as_nanos() as f64 / 10_000.0;

    let rss_end = rss_kib();
    let report = serde_json::json!({
        "transport_roundtrip_us": {
            "mean": latency_mean_us,
            "p50": percentile(&latencies, 0.50).as_micros() as f64,
            "p95": percentile(&latencies, 0.95).as_micros() as f64,
            "max": percentile(&latencies, 1.0).as_micros() as f64,
        },
        "stream_throughput_mib_s": throughput_mib_s,
        "stream_throughput_ms": elapsed.as_secs_f64() * 1000.0,
        "concurrent_streams": {
            "streams": 16,
            "roundtrips_per_stream": 16,
            "elapsed_ms": streams_elapsed.as_secs_f64() * 1000.0,
        },
        "coordinator_capability_latency_us": {
            "mean": op_mean_us,
            "p50": percentile(&op_latencies, 0.50).as_micros() as f64,
            "p95": percentile(&op_latencies, 0.95).as_micros() as f64,
            "max": percentile(&op_latencies, 1.0).as_micros() as f64,
        },
        "coordinator_concurrent_32_ops_ms": concurrent_elapsed.as_secs_f64() * 1000.0,
        "audit_1024_records_accept_ms": audit_batch_ms,
        "policy_eval_ns_per_call": policy_eval_ns,
        "rss_delta_kib": rss_end.saturating_sub(rss_start),
        "rss_end_kib": rss_end,
    });
    println!("PERF_BASELINE {}", serde_json::to_string(&report).unwrap());

    node.stop().await;
    coordinator.stop().await;
    let _ = client_conn.close().await;
    let _ = server_conn.close().await;
    client.close().await.unwrap();
    server.close().await.unwrap();
}
