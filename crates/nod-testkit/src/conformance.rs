//! Transport-agnostic conformance suite for the node protocol and transport
//! abstraction. I3 plugs Iroh direct/relay and TLS fallback fixtures into the
//! same suite without changing these tests.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use nod_domain::capability::{NodeCapabilityId, NodeCapabilitySet, NodeLimits};
use nod_domain::idempotency::{JournalOutcome, OperationJournal};
use nod_domain::identity::{NodeKeypair, Nonce, TrustAnchors};
use nod_domain::ports::transport::{
    ConnectionPort, StreamPort, TransportEndpoint, TransportError, TransportPort,
    MAX_TRANSPORT_FRAME_BYTES,
};
use nod_domain::time::from_unix_secs;
use nod_domain::trust::Principal;
use nod_protocol::error::ProtocolErrorKind;
use nod_protocol::handshake::{
    create_ack, create_finish, create_hello, verify_handshake, HandshakeExpectation,
    SessionParameters,
};
use nod_protocol::messages::{
    decode_envelope, encode_envelope, Envelope, EventSubscribe, EventUnsubscribe, Heartbeat,
    Message, OperationAccepted, OperationCancel, OperationCancelled, OperationError,
    OperationProgress, OperationRequest, OperationResult,
};
use nod_protocol::semantics::check_deadline;
use nod_protocol::semantics::{CancelOutcome, CriticalSection, OperationCancellation};
use nod_protocol::ProtocolFailure;

/// One connected pair of transport endpoints for a conformance run.
pub struct TransportPair {
    /// Client-side transport.
    pub client: Arc<dyn TransportPort>,
    /// Server/listener-side transport.
    pub server: Arc<dyn TransportPort>,
    /// Endpoint the client dials.
    pub endpoint: TransportEndpoint,
}

/// Creates a fresh client/server pair for each conformance case.
#[async_trait]
pub trait TransportFixture: Send + Sync {
    /// Creates an isolated pair of transports and the client endpoint.
    async fn pair(&self) -> Result<TransportPair, TransportError>;
}

fn ensure(condition: bool, message: impl Into<String>) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn terr(context: &str, error: TransportError) -> String {
    format!("{context}: {error}")
}

fn perr(context: &str, error: ProtocolFailure) -> String {
    format!("{context}: {error}")
}

async fn connect_pair(
    fixture: &dyn TransportFixture,
) -> Result<
    (
        TransportPair,
        Box<dyn ConnectionPort>,
        Box<dyn ConnectionPort>,
    ),
    String,
> {
    let pair = fixture.pair().await.map_err(|e| terr("fixture pair", e))?;
    let client = pair
        .client
        .connect(&pair.endpoint)
        .await
        .map_err(|e| terr("client connect", e))?;
    let server = pair
        .server
        .accept()
        .await
        .map_err(|e| terr("server accept", e))?;
    Ok((pair, client, server))
}

async fn send_message(stream: &mut dyn StreamPort, envelope: &Envelope) -> Result<(), String> {
    let frame = encode_envelope(envelope).map_err(|e| perr("encode envelope", e))?;
    stream
        .send(&frame)
        .await
        .map_err(|e| terr("send envelope", e))
}

async fn recv_message(stream: &mut dyn StreamPort) -> Result<Envelope, String> {
    let frame = stream
        .recv()
        .await
        .map_err(|e| terr("recv frame", e))?
        .ok_or_else(|| "stream closed before message".to_string())?;
    decode_envelope(&frame).map_err(|e| perr("decode envelope", e))
}

fn envelope(message: Message, now: nod_domain::time::Timestamp) -> Envelope {
    Envelope {
        protocol_version: 1,
        message_id: format!("msg-{}", now.timestamp_micros()),
        correlation_id: None,
        sent_at: now,
        message,
    }
}

/// Runs the complete transport and protocol conformance suite against
/// `fixture`. Any transport (in-process, UDS, Iroh, TLS fallback) must pass
/// the identical checks.
pub async fn run_transport_conformance(fixture: &dyn TransportFixture) -> Result<(), String> {
    basic_stream_round_trip(fixture).await?;
    multiplexing(fixture).await?;
    streaming_backpressure_and_order(fixture).await?;
    handshake_over_transport(fixture).await?;
    operation_idempotency_cancellation_and_deadline(fixture).await?;
    oversized_malformed_and_graceful_shutdown(fixture).await?;
    Ok(())
}

async fn basic_stream_round_trip(fixture: &dyn TransportFixture) -> Result<(), String> {
    let (pair, client_conn, server_conn) = connect_pair(fixture).await?;
    let mut client_stream = client_conn
        .open_stream()
        .await
        .map_err(|e| terr("open stream", e))?;
    let mut server_stream = server_conn
        .accept_stream()
        .await
        .map_err(|e| terr("accept stream", e))?;

    client_stream
        .send(b"hello-frame")
        .await
        .map_err(|e| terr("send hello", e))?;
    let received = server_stream
        .recv()
        .await
        .map_err(|e| terr("recv hello", e))?
        .ok_or_else(|| "server stream closed early".to_string())?;
    ensure(received == b"hello-frame", "frame payload mismatch")?;

    server_stream
        .send(b"reply")
        .await
        .map_err(|e| terr("send reply", e))?;
    let reply = client_stream
        .recv()
        .await
        .map_err(|e| terr("recv reply", e))?
        .ok_or_else(|| "client stream closed early".to_string())?;
    ensure(reply == b"reply", "reply payload mismatch")?;

    client_stream
        .close()
        .await
        .map_err(|e| terr("close stream", e))?;
    let end = tokio::time::timeout(Duration::from_secs(2), server_stream.recv())
        .await
        .map_err(|_| "peer did not observe stream close".to_string())?
        .map_err(|e| terr("recv after close", e))?;
    ensure(end.is_none(), "stream close must yield no further frames")?;

    client_conn
        .close()
        .await
        .map_err(|e| terr("close connection", e))?;
    server_conn
        .close()
        .await
        .map_err(|e| terr("close server connection", e))?;
    pair.server
        .close()
        .await
        .map_err(|e| terr("close server transport", e))?;
    ensure(
        pair.client.connect(&pair.endpoint).await.is_err(),
        "closed transport must refuse new connections",
    )?;
    Ok(())
}

async fn multiplexing(fixture: &dyn TransportFixture) -> Result<(), String> {
    let (_pair, client_conn, server_conn) = connect_pair(fixture).await?;
    let mut first_client = client_conn
        .open_stream()
        .await
        .map_err(|e| terr("open first stream", e))?;
    let mut second_client = client_conn
        .open_stream()
        .await
        .map_err(|e| terr("open second stream", e))?;
    let mut first_server = server_conn
        .accept_stream()
        .await
        .map_err(|e| terr("accept first stream", e))?;
    let mut second_server = server_conn
        .accept_stream()
        .await
        .map_err(|e| terr("accept second stream", e))?;

    first_client
        .send(b"one-a")
        .await
        .map_err(|e| terr("send one-a", e))?;
    second_client
        .send(b"two-a")
        .await
        .map_err(|e| terr("send two-a", e))?;
    first_client
        .send(b"one-b")
        .await
        .map_err(|e| terr("send one-b", e))?;
    second_client
        .send(b"two-b")
        .await
        .map_err(|e| terr("send two-b", e))?;

    for (stream, expected) in [
        (&mut first_server, vec![&b"one-a"[..], &b"one-b"[..]]),
        (&mut second_server, vec![&b"two-a"[..], &b"two-b"[..]]),
    ] {
        for expected_frame in expected {
            let frame = stream
                .recv()
                .await
                .map_err(|e| terr("recv multiplexed frame", e))?
                .ok_or_else(|| "multiplexed stream closed early".to_string())?;
            ensure(
                frame == expected_frame,
                "multiplexed frame routed to wrong stream",
            )?;
        }
    }
    first_client
        .close()
        .await
        .map_err(|e| terr("close first stream", e))?;
    second_client
        .close()
        .await
        .map_err(|e| terr("close second stream", e))?;
    Ok(())
}

async fn streaming_backpressure_and_order(fixture: &dyn TransportFixture) -> Result<(), String> {
    let (_pair, client_conn, server_conn) = connect_pair(fixture).await?;
    let mut client_stream = client_conn
        .open_stream()
        .await
        .map_err(|e| terr("open stream", e))?;
    let mut server_stream = server_conn
        .accept_stream()
        .await
        .map_err(|e| terr("accept stream", e))?;

    let started = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let started_task = started.clone();
    let finished_task = finished.clone();
    const FRAMES: u32 = 256;
    const FRAME_SIZE: usize = 64 * 1024;
    let sender = tokio::spawn(async move {
        started_task.store(true, Ordering::SeqCst);
        for index in 0..FRAMES {
            let frame = vec![(index & 0xff) as u8; FRAME_SIZE];
            client_stream
                .send(&frame)
                .await
                .map_err(|e| terr("streaming send", e))?;
        }
        finished_task.store(true, Ordering::SeqCst);
        client_stream
            .close()
            .await
            .map_err(|e| terr("close streaming stream", e))?;
        Ok::<(), String>(())
    });

    // Wait for the sender to start, then observe that it is blocked by the
    // bounded queues before the receiver drains any frames.
    for _ in 0..10_000 {
        if started.load(Ordering::SeqCst) {
            break;
        }
        tokio::task::yield_now().await;
    }
    ensure(
        started.load(Ordering::SeqCst),
        "streaming sender did not start",
    )?;
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    ensure(
        !finished.load(Ordering::SeqCst),
        "bounded queues must apply backpressure to a fast sender",
    )?;

    for index in 0..FRAMES {
        let frame = tokio::time::timeout(Duration::from_secs(5), server_stream.recv())
            .await
            .map_err(|_| format!("timed out receiving stream frame {index}"))?
            .map_err(|e| terr("streaming recv", e))?
            .ok_or_else(|| format!("stream closed before frame {index}"))?;
        ensure(frame.len() == FRAME_SIZE, "stream frame length mismatch")?;
        ensure(
            frame[0] == (index & 0xff) as u8 && frame[FRAME_SIZE - 1] == (index & 0xff) as u8,
            "stream frames arrived out of order",
        )?;
    }
    let sender_result = tokio::time::timeout(Duration::from_secs(5), sender)
        .await
        .map_err(|_| "streaming sender did not finish".to_string())?
        .map_err(|error| format!("streaming sender task failed: {error}"))?;
    sender_result?;
    ensure(finished.load(Ordering::SeqCst), "sender did not finish")?;
    let end = server_stream
        .recv()
        .await
        .map_err(|e| terr("recv end", e))?;
    ensure(end.is_none(), "stream end not observed")?;
    Ok(())
}

async fn handshake_over_transport(fixture: &dyn TransportFixture) -> Result<(), String> {
    let (_pair, client_conn, server_conn) = connect_pair(fixture).await?;
    let mut client_stream = client_conn
        .open_stream()
        .await
        .map_err(|e| terr("open handshake stream", e))?;
    let mut server_stream = server_conn
        .accept_stream()
        .await
        .map_err(|e| terr("accept handshake stream", e))?;
    let now = from_unix_secs(1_700_000_000);
    let initiator = NodeKeypair::from_secret_bytes([1; 32]);
    let responder = NodeKeypair::from_secret_bytes([2; 32]);
    let descriptor = NodeCapabilitySet::builtin()
        .get(&NodeCapabilityId::parse("exec.status").unwrap())
        .cloned()
        .expect("built-in exec.status descriptor");
    let hello = create_hello(
        &initiator,
        vec![1],
        Some("acme".into()),
        Some("default".into()),
        BTreeMap::new(),
        vec![descriptor.clone()],
        vec!["capabilities-v1".into(), "events-v1".into()],
        NodeLimits::default(),
        Nonce::from_bytes([11; 32]),
        from_unix_secs(1_700_000_060),
    )
    .map_err(|e| perr("create hello", e.into()))?;
    send_message(
        &mut *client_stream,
        &envelope(Message::Hello(hello.clone()), now),
    )
    .await?;

    let received = recv_message(&mut *server_stream).await?;
    let Message::Hello(received_hello) = received.message else {
        return Err("expected NodeHello".into());
    };
    received_hello
        .verify(now)
        .map_err(|e| perr("verify hello", e.into()))?;
    let ack = create_ack(
        &responder,
        &received_hello,
        Some("acme".into()),
        Some("default".into()),
        BTreeMap::new(),
        vec![descriptor],
        vec!["capabilities-v1".into()],
        NodeLimits::default(),
        Nonce::from_bytes([12; 32]),
        SessionParameters {
            heartbeat_interval_secs: 15,
            idle_timeout_secs: 60,
            max_in_flight: 16,
        },
    )
    .map_err(|e| perr("create ack", e.into()))?;
    send_message(
        &mut *server_stream,
        &envelope(Message::HelloAck(ack.clone()), now),
    )
    .await?;

    let received = recv_message(&mut *client_stream).await?;
    let Message::HelloAck(received_ack) = received.message else {
        return Err("expected NodeHelloAck".into());
    };
    let finish = create_finish(&initiator, &hello, &received_ack)
        .map_err(|e| perr("create finish", e.into()))?;
    send_message(
        &mut *client_stream,
        &envelope(Message::HandshakeFinish(finish.clone()), now),
    )
    .await?;

    let received = recv_message(&mut *server_stream).await?;
    let Message::HandshakeFinish(received_finish) = received.message else {
        return Err("expected HandshakeFinish".into());
    };
    let expectation = HandshakeExpectation {
        anchors: TrustAnchors::new([responder.node_id()]),
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        required_features: vec!["capabilities-v1".into()],
    };
    let session = verify_handshake(&received_hello, &ack, &received_finish, &expectation, now)
        .map_err(|e| perr("verify handshake", e.into()))?;
    ensure(session.protocol_version == 1, "protocol version mismatch")?;
    ensure(
        session.features == vec!["capabilities-v1".to_string()],
        "negotiated features mismatch",
    )?;
    ensure(
        session.peer_node_id == responder.node_id(),
        "peer node id mismatch",
    )?;
    ensure(
        finish.signature == received_finish.signature,
        "finish mismatch",
    )?;
    Ok(())
}

async fn operation_idempotency_cancellation_and_deadline(
    fixture: &dyn TransportFixture,
) -> Result<(), String> {
    let (_pair, client_conn, server_conn) = connect_pair(fixture).await?;
    let mut client_stream = client_conn
        .open_stream()
        .await
        .map_err(|e| terr("open operation stream", e))?;
    let mut server_stream = server_conn
        .accept_stream()
        .await
        .map_err(|e| terr("accept operation stream", e))?;
    let now = from_unix_secs(1_700_000_000);
    let mut journal = OperationJournal::default();
    let executed = Arc::new(AtomicUsize::new(0));

    let request_message = |operation_id: &str, key: &str, deadline| {
        envelope(
            Message::OperationRequest(Box::new(OperationRequest {
                operation_id: operation_id.into(),
                idempotency_key: key.into(),
                capability: nod_domain::capability::NodeCapabilityId::parse("exec.activate")
                    .unwrap(),
                capability_version: Some("1".into()),
                target: "web-1".into(),
                arguments: serde_json::json!({"hosts": ["web-1"]}),
                actor_chain: vec![Principal::local_user("operator", Some(1000), vec![])],
                delegation_grant: None,
                plan_hash: None,
                approval_assertion: None,
                authority_epoch: Some(1),
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
                issued_at: from_unix_secs(1_699_999_900),
                nonce: nod_domain::identity::Nonce::from_bytes([9; 32]),
                signer: nod_domain::identity::NodeKeypair::from_secret_bytes([7; 32]).node_id(),
                deadline,
                signature: nod_domain::identity::Signature::from_bytes([0; 64]),
            })),
            now,
        )
    };

    // Fresh request executes once and completes.
    send_message(
        &mut *client_stream,
        &request_message("op-1", "key-1", from_unix_secs(1_700_000_060)),
    )
    .await?;
    let received = recv_message(&mut *server_stream).await?;
    let Message::OperationRequest(request) = received.message else {
        return Err("expected OperationRequest".into());
    };
    request
        .validate()
        .map_err(|e| perr("validate request", e))?;
    check_deadline(request.deadline, now).map_err(|e| perr("deadline", e))?;
    match journal
        .begin(
            &request.operation_id,
            &request.idempotency_key,
            None,
            request.capability.as_str(),
            now,
        )
        .map_err(|e| format!("journal begin: {e}"))?
    {
        JournalOutcome::Accepted(_) => {
            executed.fetch_add(1, Ordering::SeqCst);
            let result = OperationResult {
                operation_id: request.operation_id.clone(),
                idempotency_key: request.idempotency_key.clone(),
                completed_at: now,
                result: serde_json::json!({"status": "activated"}),
                duration_ms: Some(5),
            };
            journal
                .complete(&request.operation_id, result.result.clone(), now)
                .map_err(|e| format!("journal complete: {e}"))?;
            send_message(
                &mut *server_stream,
                &envelope(Message::OperationResult(result), now),
            )
            .await?;
        }
        other => return Err(format!("unexpected fresh outcome: {other:?}")),
    }
    let received = recv_message(&mut *client_stream).await?;
    let Message::OperationResult(first_result) = received.message else {
        return Err("expected OperationResult".into());
    };
    ensure(
        first_result.result == serde_json::json!({"status": "activated"}),
        "fresh result mismatch",
    )?;

    // Duplicate request returns the recorded result without re-executing.
    send_message(
        &mut *client_stream,
        &request_message("op-1", "key-1", from_unix_secs(1_700_000_060)),
    )
    .await?;
    let received = recv_message(&mut *server_stream).await?;
    let Message::OperationRequest(request) = received.message else {
        return Err("expected duplicate OperationRequest".into());
    };
    match journal
        .begin(
            &request.operation_id,
            &request.idempotency_key,
            None,
            request.capability.as_str(),
            now,
        )
        .map_err(|e| format!("journal duplicate: {e}"))?
    {
        JournalOutcome::Duplicate(record) => {
            let result = OperationResult {
                operation_id: record.operation_id.clone(),
                idempotency_key: record.idempotency_key.clone(),
                completed_at: record.recorded_at,
                result: record.result.clone().unwrap_or(serde_json::Value::Null),
                duration_ms: Some(5),
            };
            send_message(
                &mut *server_stream,
                &envelope(Message::OperationResult(result), now),
            )
            .await?;
        }
        other => return Err(format!("unexpected duplicate outcome: {other:?}")),
    }
    let received = recv_message(&mut *client_stream).await?;
    let Message::OperationResult(duplicate_result) = received.message else {
        return Err("expected duplicate OperationResult".into());
    };
    ensure(
        duplicate_result.result == first_result.result,
        "duplicate result differs",
    )?;
    ensure(
        executed.load(Ordering::SeqCst) == 1,
        "duplicate request re-executed the operation",
    )?;

    // Cancellation during a critical section is deferred, then applied at the
    // safe point with the final state reported.
    let mut cancellation = OperationCancellation::new("op-2");
    cancellation
        .begin_running()
        .map_err(|e| perr("begin running", e))?;
    cancellation
        .enter_critical(CriticalSection::Activate)
        .map_err(|e| perr("enter critical", e))?;
    send_message(
        &mut *client_stream,
        &request_message("op-2", "key-2", from_unix_secs(1_700_000_060)),
    )
    .await?;
    let received = recv_message(&mut *server_stream).await?;
    ensure(
        matches!(received.message, Message::OperationRequest(_)),
        "expected op-2 request",
    )?;
    send_message(
        &mut *server_stream,
        &envelope(
            Message::OperationAccepted(OperationAccepted {
                operation_id: "op-2".into(),
                accepted_at: now,
                deadline: from_unix_secs(1_700_000_060),
            }),
            now,
        ),
    )
    .await?;
    let received = recv_message(&mut *client_stream).await?;
    ensure(
        matches!(received.message, Message::OperationAccepted(_)),
        "expected accepted",
    )?;
    send_message(
        &mut *client_stream,
        &envelope(
            Message::OperationCancel(OperationCancel {
                operation_id: "op-2".into(),
                requested_at: now,
                reason: Some("operator".into()),
            }),
            now,
        ),
    )
    .await?;
    let received = recv_message(&mut *server_stream).await?;
    ensure(
        matches!(received.message, Message::OperationCancel(_)),
        "expected cancel",
    )?;
    ensure(
        cancellation.request_cancel() == CancelOutcome::DeferredUntilSafePoint,
        "critical section cancellation must be deferred",
    )?;
    send_message(
        &mut *server_stream,
        &envelope(
            Message::OperationProgress(OperationProgress {
                operation_id: "op-2".into(),
                sequence: 1,
                step: "cancel_deferred".into(),
                host: Some("web-1".into()),
                message: None,
                percent: Some(50),
            }),
            now,
        ),
    )
    .await?;
    let received = recv_message(&mut *client_stream).await?;
    ensure(
        matches!(received.message, Message::OperationProgress(_)),
        "expected progress",
    )?;
    ensure(
        cancellation
            .leave_critical()
            .map_err(|e| perr("leave critical", e))?
            == CancelOutcome::CancelledNow,
        "deferred cancel must apply at safe point",
    )?;
    let final_state = cancellation.final_state().unwrap_or_default().to_string();
    ensure(
        final_state.contains("activate"),
        "final state must name the safe point",
    )?;
    send_message(
        &mut *server_stream,
        &envelope(
            Message::OperationCancelled(OperationCancelled {
                operation_id: "op-2".into(),
                cancelled_at: now,
                safe_point: true,
                final_state,
            }),
            now,
        ),
    )
    .await?;
    let received = recv_message(&mut *client_stream).await?;
    let Message::OperationCancelled(cancelled) = received.message else {
        return Err("expected OperationCancelled".into());
    };
    ensure(cancelled.safe_point, "cancellation must report safe point")?;

    // Expired deadline maps to a stable timeout protocol error.
    send_message(
        &mut *client_stream,
        &request_message("op-3", "key-3", from_unix_secs(1_699_999_999)),
    )
    .await?;
    let received = recv_message(&mut *server_stream).await?;
    let Message::OperationRequest(request) = received.message else {
        return Err("expected expired request".into());
    };
    let failure = check_deadline(request.deadline, now)
        .err()
        .ok_or_else(|| "expired deadline was accepted".to_string())?;
    let body = failure.to_error_body();
    ensure(
        body.kind == ProtocolErrorKind::Timeout,
        "expired deadline must map to timeout",
    )?;
    send_message(
        &mut *server_stream,
        &envelope(
            Message::OperationError(OperationError {
                operation_id: request.operation_id,
                error: body,
            }),
            now,
        ),
    )
    .await?;
    let received = recv_message(&mut *client_stream).await?;
    let Message::OperationError(error) = received.message else {
        return Err("expected OperationError".into());
    };
    ensure(
        error.error.kind == ProtocolErrorKind::Timeout,
        "timeout error body mismatch",
    )?;

    // Event subscription messages round-trip.
    send_message(
        &mut *client_stream,
        &envelope(
            Message::EventSubscribe(EventSubscribe {
                subscription_id: "sub-1".into(),
                stream: "events".into(),
                after_cursor: None,
                kinds: vec!["daemon_started".into()],
            }),
            now,
        ),
    )
    .await?;
    let received = recv_message(&mut *server_stream).await?;
    ensure(
        matches!(received.message, Message::EventSubscribe(_)),
        "expected event subscribe",
    )?;
    send_message(
        &mut *client_stream,
        &envelope(
            Message::EventUnsubscribe(EventUnsubscribe {
                subscription_id: "sub-1".into(),
            }),
            now,
        ),
    )
    .await?;
    let received = recv_message(&mut *server_stream).await?;
    ensure(
        matches!(received.message, Message::EventUnsubscribe(_)),
        "expected event unsubscribe",
    )?;
    let _ = Heartbeat {
        node_id: NodeKeypair::from_secret_bytes([1; 32]).node_id(),
        sequence: 1,
        sent_at: now,
    };
    Ok(())
}

async fn oversized_malformed_and_graceful_shutdown(
    fixture: &dyn TransportFixture,
) -> Result<(), String> {
    let (_pair, client_conn, server_conn) = connect_pair(fixture).await?;
    let mut client_stream = client_conn
        .open_stream()
        .await
        .map_err(|e| terr("open stream", e))?;
    let mut server_stream = server_conn
        .accept_stream()
        .await
        .map_err(|e| terr("accept stream", e))?;

    let oversized = vec![0u8; MAX_TRANSPORT_FRAME_BYTES + 1];
    let error = client_stream
        .send(&oversized)
        .await
        .expect_err("oversized transport frame must be rejected");
    ensure(
        matches!(error, TransportError::FrameTooLarge { .. }),
        "expected FrameTooLarge error",
    )?;

    // Malformed protocol payload is rejected by the protocol decoder while
    // the transport still delivers the frame bytes.
    client_stream
        .send(b"not canonical json")
        .await
        .map_err(|e| terr("send malformed", e))?;
    let malformed = server_stream
        .recv()
        .await
        .map_err(|e| terr("recv malformed", e))?
        .ok_or_else(|| "malformed frame missing".to_string())?;
    ensure(
        decode_envelope(&malformed).is_err(),
        "malformed protocol frame must be rejected",
    )?;

    // Graceful connection shutdown: peer stream sees EOF/Closed and new
    // streams are refused.
    client_conn
        .close()
        .await
        .map_err(|e| terr("close client connection", e))?;
    let end = tokio::time::timeout(Duration::from_secs(2), server_stream.recv())
        .await
        .map_err(|_| "peer did not observe connection close".to_string())?
        .map_err(|e| terr("recv after connection close", e))?;
    ensure(end.is_none(), "connection close must end streams")?;
    ensure(
        client_conn.open_stream().await.is_err(),
        "closed connection must refuse new streams",
    )?;
    Ok(())
}
