//! Iroh transport behavior tests: reconnect, identity reuse, limits, error
//! mapping and local relay outage/failover. All tests use loopback/local
//! self-hosted relay servers only.

use std::net::Ipv4Addr;
use std::time::Duration;

use iroh::{EndpointAddr, RelayUrl, TransportAddr};
use iroh_relay::server::{
    CertConfig, RelayConfig as RelayServerConfig, Server as RelayServer, ServerConfig, TlsConfig,
};
use tokio::sync::broadcast;

use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig};
use nod_domain::ports::transport::{TransportEndpoint, TransportError, TransportPort};
use nod_infrastructure::transport::{
    endpoint_id_from_node_keypair, IrohBindOptions, IrohEndpointTicket, IrohTransport,
    IrohTransportEvent,
};

fn direct_config() -> IrohTransportConfig {
    IrohTransportConfig {
        enabled: true,
        relay_mode: IrohRelayMode::DirectOnly,
        bind_addr: Some("127.0.0.1".into()),
        ipv4: true,
        ipv6: false,
        port: 0,
        ..Default::default()
    }
}

async fn bind_direct(seed: u8, config: IrohTransportConfig) -> std::sync::Arc<IrohTransport> {
    bind_direct_with_timeout(seed, config, Duration::from_secs(3)).await
}

async fn bind_direct_with_timeout(
    seed: u8,
    config: IrohTransportConfig,
    connect_timeout: Duration,
) -> std::sync::Arc<IrohTransport> {
    let keypair = NodeKeypair::from_secret_bytes([seed; 32]);
    IrohTransport::bind_with_options(
        &config,
        &keypair,
        IrohBindOptions {
            connect_timeout: Some(connect_timeout),
            ..Default::default()
        },
    )
    .await
    .expect("bind direct Iroh endpoint")
}

async fn roundtrip(
    client_conn: &dyn nod_domain::ports::transport::ConnectionPort,
    server_conn: &dyn nod_domain::ports::transport::ConnectionPort,
    payload: &[u8],
) {
    let mut client_stream = client_conn.open_stream().await.expect("open stream");
    let mut server_stream = server_conn.accept_stream().await.expect("accept stream");
    client_stream.send(payload).await.expect("send frame");
    let received = server_stream
        .recv()
        .await
        .expect("recv frame")
        .expect("frame present");
    assert_eq!(received, payload);
    server_stream.send(b"ok").await.expect("send reply");
    let reply = client_stream
        .recv()
        .await
        .expect("recv reply")
        .expect("reply present");
    assert_eq!(reply, b"ok");
    client_stream.close().await.expect("close client stream");
    server_stream.close().await.expect("close server stream");
}

#[tokio::test]
async fn iroh_reuses_one_connection_per_peer_and_reconnects_after_close() {
    let server = bind_direct(81, direct_config()).await;
    let client = bind_direct(82, direct_config()).await;
    let endpoint = server.transport_endpoint().unwrap();

    let first = client.connect(&endpoint).await.unwrap();
    let server_first = server.accept().await.unwrap();
    assert_eq!(first.peer_identity(), Some(server.node_id()));
    assert_eq!(server_first.peer_identity(), Some(client.node_id()));
    assert_eq!(client.status().active_connections, 1);

    let second = client.connect(&endpoint).await.unwrap();
    assert_eq!(
        client.status().active_connections,
        1,
        "second connect must reuse the live peer connection"
    );
    roundtrip(second.as_ref(), server_first.as_ref(), b"reuse").await;

    first.close().await.unwrap();
    server_first.close().await.unwrap();
    let third = client.connect(&endpoint).await.unwrap();
    let server_third = server.accept().await.unwrap();
    roundtrip(third.as_ref(), server_third.as_ref(), b"reconnect").await;

    third.close().await.unwrap();
    server_third.close().await.unwrap();
    client.close().await.unwrap();
    server.close().await.unwrap();
}

#[tokio::test]
async fn iroh_idle_connection_remains_acceptable_for_later_streams() {
    // Regression: waiting for the next peer-initiated stream on an idle
    // connection must not time out and tear down the accept loop.
    let server = bind_direct(98, direct_config()).await;
    let client = bind_direct(99, direct_config()).await;
    let endpoint = server.transport_endpoint().unwrap();
    let client_conn = client.connect(&endpoint).await.unwrap();
    let server_conn = server.accept().await.unwrap();
    let accept_task = tokio::spawn(async move { server_conn.accept_stream().await });
    tokio::time::sleep(Duration::from_secs(11)).await;
    let mut client_stream = client_conn.open_stream().await.unwrap();
    let mut server_stream = accept_task
        .await
        .unwrap()
        .expect("idle connection accept stream must not time out");
    client_stream.send(b"idle-reuse").await.unwrap();
    let received = server_stream.recv().await.unwrap().expect("frame present");
    assert_eq!(received, b"idle-reuse");
    client_stream.close().await.unwrap();
    server_stream.close().await.unwrap();
    client_conn.close().await.unwrap();
    client.close().await.unwrap();
    server.close().await.unwrap();
}

#[tokio::test]
async fn iroh_enforces_connection_and_stream_limits() {
    let server_a = bind_direct(83, direct_config()).await;
    let server_b = bind_direct(84, direct_config()).await;
    let mut limited = direct_config();
    limited.max_connections = Some(1);
    let client = bind_direct(85, limited).await;

    let endpoint_a = server_a.transport_endpoint().unwrap();
    let endpoint_b = server_b.transport_endpoint().unwrap();
    let conn_a = client.connect(&endpoint_a).await.unwrap();
    let accepted_a = server_a.accept().await.unwrap();
    let error = match client.connect(&endpoint_b).await {
        Ok(_) => panic!("second peer must hit the connection limit"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::Rejected(_)),
        "unexpected error: {error}"
    );
    conn_a.close().await.unwrap();
    accepted_a.close().await.unwrap();
    let conn_b = client.connect(&endpoint_b).await.unwrap();
    let accepted_b = server_b.accept().await.unwrap();
    roundtrip(conn_b.as_ref(), accepted_b.as_ref(), b"after-limit").await;

    let mut stream_limited = direct_config();
    stream_limited.max_streams = Some(1);
    let server = bind_direct(86, stream_limited.clone()).await;
    let client = bind_direct(87, stream_limited).await;
    let endpoint = server.transport_endpoint().unwrap();
    let client_conn = client.connect(&endpoint).await.unwrap();
    let server_conn = server.accept().await.unwrap();
    let first = client_conn.open_stream().await.unwrap();
    let server_first = server_conn.accept_stream().await.unwrap();
    let error = match client_conn.open_stream().await {
        Ok(_) => panic!("second stream must hit the stream limit"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::Rejected(_)),
        "unexpected error: {error}"
    );
    drop(first);
    drop(server_first);
    let _second = client_conn
        .open_stream()
        .await
        .expect("stream permit released after drop");
    client_conn.close().await.unwrap();
    server_conn.close().await.unwrap();
    client.close().await.unwrap();
    server.close().await.unwrap();
    client.close().await.unwrap();
    server_a.close().await.unwrap();
    server_b.close().await.unwrap();
}

#[tokio::test]
async fn iroh_maps_invalid_ticket_closed_and_unreachable_errors() {
    let server = bind_direct(88, direct_config()).await;
    // Use a short connect timeout so the unreachable and wrong-ALPN cases
    // still exercise timeout/error mapping without waiting 3s each.
    let client = bind_direct_with_timeout(89, direct_config(), Duration::from_secs(1)).await;

    let error = match client
        .connect(&TransportEndpoint::new("not-a-ticket"))
        .await
    {
        Ok(_) => panic!("invalid ticket must fail"),
        Err(error) => error,
    };
    assert!(
        matches!(error, TransportError::Rejected(_)),
        "unexpected error: {error}"
    );

    let unknown = NodeKeypair::from_secret_bytes([90; 32]);
    let unknown_id = endpoint_id_from_node_keypair(&unknown).unwrap();
    let unreachable = EndpointAddr::from_parts(
        unknown_id,
        [TransportAddr::Ip("127.0.0.1:1".parse().unwrap())],
    );
    let unreachable =
        TransportEndpoint::new(IrohEndpointTicket::new(unreachable).encode().unwrap());
    let started = std::time::Instant::now();
    let error = match tokio::time::timeout(Duration::from_secs(5), client.connect(&unreachable))
        .await
        .expect("connect must not hang")
    {
        Ok(_) => panic!("unreachable peer must fail"),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            TransportError::Timeout
                | TransportError::Unavailable(_)
                | TransportError::Io(_)
                | TransportError::Closed
        ),
        "unexpected error: {error}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));

    let wrong_alpn = IrohTransportConfig {
        alpn: Some("wrong-alpn/1".into()),
        ..direct_config()
    };
    let wrong_client = bind_direct_with_timeout(91, wrong_alpn, Duration::from_secs(1)).await;
    let endpoint = server.transport_endpoint().unwrap();
    let error = match tokio::time::timeout(Duration::from_secs(5), wrong_client.connect(&endpoint))
        .await
        .expect("wrong ALPN must not hang")
    {
        Ok(_) => panic!("wrong ALPN must fail"),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            TransportError::Unavailable(_)
                | TransportError::Timeout
                | TransportError::Closed
                | TransportError::Io(_)
        ),
        "unexpected error: {error}"
    );

    client.close().await.unwrap();
    assert!(matches!(
        client.connect(&endpoint).await,
        Err(TransportError::Closed)
    ));
    assert!(matches!(client.accept().await, Err(TransportError::Closed)));
    server.close().await.unwrap();
    wrong_client.close().await.unwrap();
}

#[tokio::test]
async fn iroh_idle_timeout_closes_idle_connection_with_explicit_keepalive_override() {
    let mut config = direct_config();
    config.idle_timeout_secs = Some(1);
    // Explicit override wins over the derived default: keepalive 60s does not
    // keep the connection alive past the 1s idle timeout.
    config.keepalive_interval_secs = Some(60);
    let server = bind_direct(96, config.clone()).await;
    let client = bind_direct(97, config).await;
    let endpoint = server.transport_endpoint().unwrap();
    let client_conn = client.connect(&endpoint).await.unwrap();
    let server_conn = server.accept().await.unwrap();
    roundtrip(client_conn.as_ref(), server_conn.as_ref(), b"idle").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline
        && !client_conn.is_closed()
        && !server_conn.is_closed()
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        client_conn.is_closed() || server_conn.is_closed(),
        "idle connection must be closed by the configured timeout"
    );
    client.close().await.unwrap();
    server.close().await.unwrap();
}

#[tokio::test]
async fn iroh_default_keepalive_prevents_idle_timeout_closure() {
    let mut config = direct_config();
    config.idle_timeout_secs = Some(2);
    // No keepalive override: the transport derives 1s from the 2s idle
    // timeout, so a quiet connection stays open past the idle timeout.
    config.keepalive_interval_secs = None;
    let server = bind_direct(98, config.clone()).await;
    let client = bind_direct(99, config).await;
    let endpoint = server.transport_endpoint().unwrap();
    let client_conn = client.connect(&endpoint).await.unwrap();
    let server_conn = server.accept().await.unwrap();
    roundtrip(client_conn.as_ref(), server_conn.as_ref(), b"kept").await;
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert!(
        !client_conn.is_closed() && !server_conn.is_closed(),
        "default keepalive must keep a quiet connection alive past the idle timeout"
    );
    client.close().await.unwrap();
    server.close().await.unwrap();
}

struct LocalRelay {
    server: Option<RelayServer>,
    url: RelayUrl,
    cert_der: Vec<u8>,
}

impl LocalRelay {
    async fn spawn() -> Self {
        let (certs, server_config) =
            iroh_relay::server::testing::self_signed_tls_certs_and_config();
        let cert_der = certs.first().expect("relay certificate").to_vec();
        let tls = TlsConfig::new(
            (Ipv4Addr::LOCALHOST, 0),
            CertConfig::Manual { server_config },
        );
        let mut relay = RelayServerConfig::new((Ipv4Addr::LOCALHOST, 0));
        relay.tls = Some(tls);
        relay.key_cache_capacity = Some(1024);
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        config.quic = None;
        let server = RelayServer::spawn(config).await.expect("spawn local relay");
        let url = server.https_url().expect("local relay https url");
        Self {
            server: Some(server),
            url,
            cert_der,
        }
    }

    async fn shutdown(&mut self) {
        if let Some(server) = self.server.take() {
            let _ = server.shutdown().await;
        }
    }
}

fn relay_config(urls: &[RelayUrl]) -> IrohTransportConfig {
    IrohTransportConfig {
        enabled: true,
        relay_mode: IrohRelayMode::Configured,
        relay_urls: urls.iter().map(ToString::to_string).collect(),
        bind_addr: Some("127.0.0.1".into()),
        ipv4: true,
        ipv6: false,
        port: 0,
        ..Default::default()
    }
}

async fn bind_relay_with_direct(
    seed: u8,
    config: &IrohTransportConfig,
    roots: Vec<Vec<u8>>,
) -> std::sync::Arc<IrohTransport> {
    let keypair = NodeKeypair::from_secret_bytes([seed; 32]);
    IrohTransport::bind_with_options(
        config,
        &keypair,
        IrohBindOptions {
            extra_tls_roots: roots,
            relay_only: false,
            connect_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
    )
    .await
    .expect("bind relay + direct Iroh endpoint")
}

async fn bind_relay(
    seed: u8,
    config: &IrohTransportConfig,
    roots: Vec<Vec<u8>>,
) -> std::sync::Arc<IrohTransport> {
    let keypair = NodeKeypair::from_secret_bytes([seed; 32]);
    IrohTransport::bind_with_options(
        config,
        &keypair,
        IrohBindOptions {
            extra_tls_roots: roots,
            relay_only: true,
            connect_timeout: Some(Duration::from_secs(1)),
            additional_alpns: Vec::new(),
            ..Default::default()
        },
    )
    .await
    .expect("bind relay-only Iroh endpoint")
}

#[tokio::test]
async fn iroh_local_relay_outage_emits_events_and_fails_closed() {
    let mut relay = LocalRelay::spawn().await;
    let config = relay_config(&[relay.url.clone()]);
    let server = bind_relay(92, &config, vec![relay.cert_der.clone()]).await;
    let client = bind_relay(93, &config, vec![relay.cert_der.clone()]).await;
    server.wait_online(Duration::from_secs(5)).await.unwrap();
    client.wait_online(Duration::from_secs(5)).await.unwrap();
    let endpoint = server.transport_endpoint().unwrap();
    let client_conn = client.connect(&endpoint).await.unwrap();
    let server_conn = server.accept().await.unwrap();
    roundtrip(client_conn.as_ref(), server_conn.as_ref(), b"relay").await;
    let mut events = server.subscribe_events();

    relay.shutdown().await;
    let mut degraded = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Ok(IrohTransportEvent::RelayDegraded { .. }))
            | Ok(Ok(IrohTransportEvent::FallbackSuggested { .. })) => {
                degraded = true;
                break;
            }
            Ok(Ok(_)) => continue,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => break,
        }
    }
    assert!(degraded, "relay outage must emit a degraded/fallback event");

    client_conn.close().await.unwrap();
    server_conn.close().await.unwrap();
    // Drop the cached connection state and retry with the dead relay.
    let error = match tokio::time::timeout(Duration::from_secs(5), client.connect(&endpoint))
        .await
        .expect("dead relay connect must not hang")
    {
        Ok(_) => panic!("dead relay must not connect"),
        Err(error) => error,
    };
    assert!(
        matches!(
            error,
            TransportError::Timeout
                | TransportError::Unavailable(_)
                | TransportError::Closed
                | TransportError::Io(_)
        ),
        "unexpected error: {error}"
    );
    client.close().await.unwrap();
    server.close().await.unwrap();
}

#[tokio::test]
async fn iroh_relay_failover_uses_surviving_local_relay() {
    let mut relay_a = LocalRelay::spawn().await;
    let mut relay_b = LocalRelay::spawn().await;
    let config = relay_config(&[relay_a.url.clone(), relay_b.url.clone()]);
    let roots = vec![relay_a.cert_der.clone(), relay_b.cert_der.clone()];
    let server = bind_relay(94, &config, roots.clone()).await;
    let client = bind_relay(95, &config, roots).await;
    server.wait_online(Duration::from_secs(5)).await.unwrap();
    client.wait_online(Duration::from_secs(5)).await.unwrap();
    let endpoint = server.transport_endpoint().unwrap();
    let first = client.connect(&endpoint).await.unwrap();
    let server_first = server.accept().await.unwrap();
    roundtrip(first.as_ref(), server_first.as_ref(), b"before-failover").await;

    // Determine which relay the server selected and stop it, leaving the
    // other configured relay as the failover target.
    let selected = server
        .status()
        .relays
        .iter()
        .find(|relay| relay.connected)
        .map(|relay| relay.url.clone());
    let selected_is_a = selected.as_deref() == Some(relay_a.url.as_str());
    let surviving_url = if selected_is_a {
        relay_a.shutdown().await;
        relay_b.url.clone()
    } else {
        relay_b.shutdown().await;
        relay_a.url.clone()
    };
    let surviving = surviving_url.clone();
    // Allow the watcher's failover removal and fresh report to move the home
    // relay to the surviving server before dialing its ticket.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if server
            .status()
            .relays
            .iter()
            .any(|relay| relay.connected && relay.url == surviving.as_str())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    first.close().await.unwrap();
    server_first.close().await.unwrap();

    let server_id =
        endpoint_id_from_node_keypair(&NodeKeypair::from_secret_bytes([94; 32])).unwrap();
    let surviving_addr =
        EndpointAddr::from_parts(server_id, [TransportAddr::Relay(surviving.clone())]);
    let ticket = TransportEndpoint::new(IrohEndpointTicket::new(surviving_addr).encode().unwrap());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut connected = None;
    while tokio::time::Instant::now() < deadline {
        match client.connect(&ticket).await {
            Ok(conn) => {
                connected = Some(conn);
                break;
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    let conn = connected.expect("failover relay must accept a new connection");
    let server_conn = tokio::time::timeout(Duration::from_secs(5), server.accept())
        .await
        .expect("failover accept timeout")
        .expect("failover accept");
    roundtrip(conn.as_ref(), server_conn.as_ref(), b"after-failover").await;
    conn.close().await.unwrap();
    server_conn.close().await.unwrap();
    client.close().await.unwrap();
    server.close().await.unwrap();
    if selected_is_a {
        relay_b.shutdown().await;
    } else {
        relay_a.shutdown().await;
    }
}

#[tokio::test]
async fn iroh_auxiliary_direct_target_never_demotes_primary_relay_endpoint() {
    let mut relay = LocalRelay::spawn().await;
    let config = relay_config(&[relay.url.clone()]);
    let roots = vec![relay.cert_der.clone()];
    let shared_seed = 120u8;
    let client_seed = 121u8;
    let observer_seed = 122u8;
    let shared_key = NodeKeypair::from_secret_bytes([shared_seed; 32]);
    let shared_id = endpoint_id_from_node_keypair(&shared_key).unwrap();
    let client_id =
        endpoint_id_from_node_keypair(&NodeKeypair::from_secret_bytes([client_seed; 32])).unwrap();

    let server_primary = bind_relay_with_direct(shared_seed, &config, roots.clone()).await;
    let server_secondary = bind_direct(shared_seed, direct_config()).await;
    let client = bind_relay_with_direct(client_seed, &config, roots.clone()).await;
    let observer = bind_relay(observer_seed, &config, roots).await;
    server_primary
        .wait_online(Duration::from_secs(5))
        .await
        .unwrap();
    client.wait_online(Duration::from_secs(5)).await.unwrap();
    observer.wait_online(Duration::from_secs(5)).await.unwrap();

    let secondary_ticket = server_secondary.transport_endpoint().unwrap();
    let primary_socket = server_primary
        .endpoint()
        .bound_sockets()
        .into_iter()
        .next()
        .expect("primary server bound socket");
    let primary_direct_ticket = TransportEndpoint::new(
        IrohEndpointTicket::new(EndpointAddr::from_parts(
            shared_id,
            [TransportAddr::Ip(primary_socket)],
        ))
        .encode()
        .unwrap(),
    );
    let shared_relay_addr =
        EndpointAddr::from_parts(shared_id, [TransportAddr::Relay(relay.url.clone())]);
    let shared_relay_ticket =
        TransportEndpoint::new(IrohEndpointTicket::new(shared_relay_addr).encode().unwrap());
    let client_relay_ticket = TransportEndpoint::new(
        IrohEndpointTicket::new(EndpointAddr::from_parts(
            client_id,
            [TransportAddr::Relay(relay.url.clone())],
        ))
        .encode()
        .unwrap(),
    );

    // 1. Client primary endpoint dials the direct-only same-identity endpoint.
    let accept_secondary = tokio::spawn({
        let server = server_secondary.clone();
        async move { server.accept().await }
    });
    let conn_secondary = client.connect(&secondary_ticket).await.unwrap();
    let peer_secondary = tokio::time::timeout(Duration::from_secs(5), accept_secondary)
        .await
        .expect("secondary accept timeout")
        .unwrap()
        .unwrap();
    roundtrip(
        conn_secondary.as_ref(),
        peer_secondary.as_ref(),
        b"secondary",
    )
    .await;

    // 2. A conflicting relay-only target for the same identity is rejected
    // typed and never creates an auxiliary endpoint.
    let error = client
        .connect(&shared_relay_ticket)
        .await
        .err()
        .expect("relay-only conflicting same-node-id target must fail typed");
    assert!(
        matches!(error, TransportError::Unavailable(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("direct address"),
        "unexpected error: {error}"
    );
    roundtrip(
        conn_secondary.as_ref(),
        peer_secondary.as_ref(),
        b"secondary-after-reject",
    )
    .await;

    // 3. A second direct target for the same identity uses an auxiliary
    // direct-only endpoint. It must not register the client identity on the
    // relay or demote the client primary endpoint.
    let accept_primary = tokio::spawn({
        let server = server_primary.clone();
        async move { server.accept().await }
    });
    let conn_primary = client.connect(&primary_direct_ticket).await.unwrap();
    let peer_primary = tokio::time::timeout(Duration::from_secs(5), accept_primary)
        .await
        .expect("primary direct accept timeout")
        .unwrap()
        .unwrap();
    roundtrip(
        conn_primary.as_ref(),
        peer_primary.as_ref(),
        b"primary-direct",
    )
    .await;
    assert_eq!(client.status().active_connections, 2);

    // 4. The client primary endpoint remains relay-reachable and serving.
    let accept_client_relay = tokio::spawn({
        let transport = client.clone();
        async move { transport.accept().await }
    });
    let observer_to_client = tokio::time::timeout(
        Duration::from_secs(10),
        observer.connect(&client_relay_ticket),
    )
    .await
    .expect("observer relay connect timeout")
    .expect("observer must reach the client primary endpoint over the relay");
    let client_peer_relay = tokio::time::timeout(Duration::from_secs(10), accept_client_relay)
        .await
        .expect("client primary relay accept timeout")
        .unwrap()
        .unwrap();
    roundtrip(
        observer_to_client.as_ref(),
        client_peer_relay.as_ref(),
        b"client-via-relay",
    )
    .await;

    // 5. The server primary endpoint also remains relay-reachable/serving.
    let accept_server_relay = tokio::spawn({
        let transport = server_primary.clone();
        async move { transport.accept().await }
    });
    let observer_to_server = tokio::time::timeout(
        Duration::from_secs(10),
        observer.connect(&shared_relay_ticket),
    )
    .await
    .expect("observer to server relay connect timeout")
    .expect("observer must reach the server primary endpoint over the relay");
    let server_peer_relay = tokio::time::timeout(Duration::from_secs(10), accept_server_relay)
        .await
        .expect("server primary relay accept timeout")
        .unwrap()
        .unwrap();
    roundtrip(
        observer_to_server.as_ref(),
        server_peer_relay.as_ref(),
        b"server-via-relay",
    )
    .await;

    // 6. A relay-only transport rejects a conflicting direct target instead
    // of binding a direct auxiliary endpoint.
    let error = observer
        .connect(&primary_direct_ticket)
        .await
        .err()
        .expect("relay_only transport must reject a conflicting direct target");
    assert!(
        matches!(error, TransportError::Unavailable(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("relay_only"),
        "unexpected error: {error}"
    );
    roundtrip(
        observer_to_server.as_ref(),
        server_peer_relay.as_ref(),
        b"server-via-relay-after-reject",
    )
    .await;

    conn_secondary.close().await.unwrap();
    peer_secondary.close().await.unwrap();
    conn_primary.close().await.unwrap();
    peer_primary.close().await.unwrap();
    observer_to_client.close().await.unwrap();
    client_peer_relay.close().await.unwrap();
    observer_to_server.close().await.unwrap();
    server_peer_relay.close().await.unwrap();
    client.close().await.unwrap();
    observer.close().await.unwrap();
    server_secondary.close().await.unwrap();
    server_primary.close().await.unwrap();
    relay.shutdown().await;
}

#[tokio::test]
async fn iroh_configured_relay_ticket_includes_relay_before_online() {
    let mut relay = LocalRelay::spawn().await;
    let config = relay_config(&[relay.url.clone()]);
    let roots = vec![relay.cert_der.clone()];
    let transport = bind_relay_with_direct(150, &config, roots).await;
    let immediate = transport.ticket().unwrap();
    assert!(
        immediate
            .endpoint_addr()
            .relay_urls()
            .any(|url| url == &relay.url),
        "configured relay ticket must include the relay before online: {:?}",
        immediate.endpoint_addr()
    );
    assert!(immediate.endpoint_addr().ip_addrs().next().is_some());
    transport.wait_online(Duration::from_secs(5)).await.unwrap();
    let online = transport.ticket().unwrap();
    assert!(online
        .endpoint_addr()
        .relay_urls()
        .any(|url| url == &relay.url));
    transport.close().await.unwrap();
    relay.shutdown().await;
}
