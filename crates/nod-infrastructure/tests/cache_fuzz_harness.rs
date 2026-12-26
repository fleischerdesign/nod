//! Deterministic seeded fuzz harness for manifest/narinfo/index parsing and
//! HTTP request/framing edge cases. Runs in the normal gate with bounded
//! iterations; no nightly/libfuzzer dependency is required.

use std::sync::Arc;
use std::time::Duration;

use nod_application::cache::{CacheOperationContext, CacheService, CacheServiceOptions};
use nod_domain::artifact::ArtifactHash;
use nod_domain::cache::config::CacheHttpReadPolicy;
use nod_domain::cache::keys::CacheKeyState;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::{validate_relative_nar_url, NarInfo};
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::cache::{CachePorts, CacheUsageSinkPort, SystemCacheClock};
use nod_domain::time::from_unix_secs;
use nod_infrastructure::cache::{
    HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig, LocalCacheStorage, RedbCacheIndex,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
}

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

async fn raw_request(addr: std::net::SocketAddr, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    stream.write_all(bytes).await.ok()?;
    let mut response = Vec::new();
    let read = tokio::time::timeout(
        Duration::from_millis(250),
        stream.read_to_end(&mut response),
    )
    .await
    .ok()?;
    read.ok()?;
    Some(response)
}

#[tokio::test]
async fn seeded_fuzz_harness_parsers_index_and_http_framing_do_not_panic() {
    let temp = tempfile::tempdir().unwrap();
    let storage = Arc::new(LocalCacheStorage::open(temp.path().join("cache")).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: None,
        signer: None,
        key_state: None,
        clock: Arc::new(SystemCacheClock),
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let options = CacheServiceOptions::default();
    let service = Arc::new(
        CacheService::new(ports, options)
            .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([11; 32]))),
    );
    let namespace = CacheNamespace::default();
    service
        .configure_namespace(
            CacheNamespaceRecord {
                namespace: namespace.clone(),
                chunk_pool: ChunkPoolMode::Isolated,
                quota: CacheQuota::default(),
                trust: CacheTrustPolicy {
                    require_manifest_signature: false,
                    require_nix_signatures: false,
                    allow_unsigned: true,
                    ..Default::default()
                },
                default_compression: CacheCompression::Zstd,
                compression_level: Some(3),
                created_at: from_unix_secs(1_700_000_000),
            },
            &CacheOperationContext::default(),
        )
        .await
        .unwrap();

    // ---- Parser/model fuzz cases (manifest, narinfo, URLs, key state, chunks) ----
    let limits = CacheLimits::default();
    let mut rng = Rng::new(0xC0FFEE);
    for iteration in 0..500u64 {
        let len = (rng.next() % 384) as usize;
        let bytes = rng.bytes(len);
        let _ = StorePathManifest::parse_canonical(&bytes, 1024 * 1024);
        let text = String::from_utf8_lossy(&bytes);
        let _ = NarInfo::parse(&text, &limits);
        let _ = validate_relative_nar_url(&text);
        let _ = CacheKeyState::default().validate();
        let parsed_state: Result<CacheKeyState, _> = serde_json::from_slice(&bytes);
        if let Ok(state) = parsed_state {
            let _ = state.validate();
        }
        let raw_len = (rng.next() % 4096) + 1;
        let codec = if iteration % 2 == 0 {
            CacheCompression::Zstd
        } else {
            CacheCompression::None
        };
        let level = if codec == CacheCompression::Zstd {
            Some(((rng.next() % 30) as i32) - 2)
        } else {
            None
        };
        let encoding = ChunkEncoding {
            codec,
            level,
            encoded_hash: ArtifactHash::of_bytes(&bytes),
            raw_len,
            encoded_len: (rng.next() % 4096) + 1,
        };
        let _ = encoding.validate(raw_len);
        // A syntactically bad manifest command is rejected without panic.
        let manifest_like = format!("{{bad json {}", String::from_utf8_lossy(&rng.bytes(12)));
        assert!(StorePathManifest::parse_canonical(manifest_like.as_bytes(), 1024).is_err());
    }

    // ---- HTTP request/framing fuzz cases against the real listener ----
    let server_config = HttpCacheServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        namespace: namespace.clone(),
        read_policy: CacheHttpReadPolicy::Public,
        priority: 30,
        max_body_bytes: 1024 * 1024,
        rate_limit_per_sec: 0,
        max_concurrent_requests: 16,
        staging_ttl_secs: 60,
    };
    let auth = HttpAuthConfig::new(Vec::new(), false, None).unwrap();
    let storage_port: Arc<dyn nod_domain::ports::cache::CacheStoragePort> = storage.clone();
    let server = HttpBinaryCacheServer::start(server_config, service, storage_port, auth)
        .await
        .unwrap();
    let addr = server.local_addr();
    let methods = ["GET", "HEAD", "PUT", "POST", "DELETE", "BOGUS", ""];
    let paths = [
        "/nix-cache-info",
        "/nix-cache-info?x=1",
        "/0123456789abcdfghijklmnpqrsvwxyz.narinfo",
        "/nar/../../etc/passwd",
        "/nar/%2e%2e/%2e%2e/etc/passwd",
        "/%00",
        "/",
        "/ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff.narinfo",
    ];
    let mut rng = Rng::new(0x1234ABCD);
    let mut injected = Vec::new();
    for _ in 0..48 {
        let method = methods[(rng.next() as usize) % methods.len()];
        let path = paths[(rng.next() as usize) % paths.len()];
        let mode = rng.next() % 5;
        let raw = match mode {
            0 => format!("{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
            1 => format!(
                "{method} {path} HTTP/1.1\r\nHost: x\r\nRange: bytes=not-a-range\r\nConnection: close\r\n\r\n"
            ),
            2 => format!(
                "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 999999999999\r\nConnection: close\r\n\r\nshort"
            ),
            3 => {
                let junk = rng.bytes(64);
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: x\r\nX-Junk: {}\r\nConnection: close\r\n\r\n",
                    String::from_utf8_lossy(&junk)
                )
            }
            _ => {
                let body = String::from_utf8_lossy(&rng.bytes(128)).to_string();
                format!("{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n{body}")
            }
        };
        let response = raw_request(addr, raw.as_bytes()).await;
        if let Some(response) = response {
            injected.push(response.len());
        }
        // Pure garbage frames too (closed immediately without waiting).
        let garbage_len = (rng.next() % 96) as usize;
        let garbage = rng.bytes(garbage_len);
        if let Ok(mut stream) = TcpStream::connect(addr).await {
            let _ = stream.write_all(&garbage).await;
            drop(stream);
        }
    }
    assert!(!injected.is_empty());

    // Server remains healthy after all malformed traffic.
    let response = raw_request(
        addr,
        b"GET /nix-cache-info HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await
    .expect("server responds after fuzz traffic");
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.contains("StoreDir: /nix/store"), "{text}");
    server.shutdown().await;
}
