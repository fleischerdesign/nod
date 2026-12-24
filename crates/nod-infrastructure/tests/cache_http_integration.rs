use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use nod_application::cache::{CacheOperationContext, CacheService, CacheServiceOptions};
use nod_domain::cache::config::CacheHttpReadPolicy;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::{
    parse_nix_signing_key, store_path_hash, verify_nix_fingerprint, NarInfo, NixSha256,
};
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::agent_store::AgentCredentialStorePort;
use nod_domain::ports::cache::{CachePorts, CacheUsageSinkPort, SystemCacheClock};
use nod_domain::time::from_unix_secs;
use nod_infrastructure::cache::{
    compression::{compress_bytes, decompress_bytes},
    FileCacheSigner, HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig,
    LocalCacheStorage, RedbCacheIndex,
};
use nod_infrastructure::state::FileAgentCredentialStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const STORE_HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";
const STORE_PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-http-test";
const STORE_HASH_2: &str = "1123456789abcdfghijklmnpqrsvwxyz";
const STORE_PATH_2: &str = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-http-test-2";
const NIX_SECRET: &str =
    "test:+YOTfxfdqw/KxsZq47J7qwuJ+KPS9x+CcNQL7k+x478SF4jEcAtVQFOQh6LcmpsZqrSRbOlPuDl2a/suzbRkiQ==";

fn nar_token(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    let padding = (8 - (bytes.len() % 8)) % 8;
    out.extend(std::iter::repeat_n(0u8, padding));
    out
}

fn nar_with_file(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(nar_token(b"nix-archive-1"));
    out.extend(nar_token(b"("));
    out.extend(nar_token(b"type"));
    out.extend(nar_token(b"directory"));
    out.extend(nar_token(b"entry"));
    out.extend(nar_token(b"("));
    out.extend(nar_token(b"name"));
    out.extend(nar_token(name.as_bytes()));
    out.extend(nar_token(b"node"));
    out.extend(nar_token(b"("));
    out.extend(nar_token(b"type"));
    out.extend(nar_token(b"regular"));
    out.extend(nar_token(b"executable"));
    out.extend(nar_token(b""));
    out.extend(nar_token(b"contents"));
    out.extend(nar_token(data));
    out.extend(nar_token(b")"));
    out.extend(nar_token(b")"));
    out.extend(nar_token(b")"));
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn basic_header(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64_encode(format!("{user}:{password}").as_bytes())
    )
}

struct TestRuntime {
    _temp: tempfile::TempDir,
    cache_dir: std::path::PathBuf,
    service: Arc<CacheService>,
    storage: Arc<LocalCacheStorage>,
    namespace: CacheNamespace,
    signer: Arc<FileCacheSigner>,
    auth: HttpAuthConfig,
    agent_token: String,
}

async fn runtime(read_policy: CacheHttpReadPolicy) -> TestRuntime {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let key_path = temp.path().join("cache-signing.key");
    std::fs::write(&key_path, NIX_SECRET).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let signer = FileCacheSigner::from_paths(&[key_path]).unwrap();
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: None,
        signer: Some(signer.clone() as Arc<dyn nod_domain::ports::cache::CacheNixSignerPort>),
        key_state: None,
        clock: Arc::new(SystemCacheClock),
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let options = CacheServiceOptions {
        limits: CacheLimits {
            max_nar_bytes: 1024 * 1024,
            max_chunk_bytes: 4096,
            max_chunks: 4096,
            max_manifest_bytes: 1024 * 1024,
            max_narinfo_bytes: 1024 * 1024,
            max_closure_paths: 128,
        },
        chunking: ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        },
        store_compression: CacheCompression::Zstd,
        store_level: Some(3),
        upload_txn_ttl_secs: 60,
        gc_grace_secs: 0,
    };
    let service = CacheService::new(ports, options)
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([9; 32])));
    let namespace = CacheNamespace::parse("default").unwrap();
    let record = CacheNamespaceRecord {
        namespace: namespace.clone(),
        chunk_pool: ChunkPoolMode::Isolated,
        quota: CacheQuota {
            max_bytes: 10 * 1024 * 1024,
            max_manifests: 100,
            max_chunks: 1000,
            max_pins: 100,
        },
        trust: CacheTrustPolicy {
            require_manifest_signature: true,
            require_nix_signatures: false,
            allow_unsigned: true,
            conflict_policy: ConflictPolicy::Reject,
            proof_of_possession: ProofOfPossessionPolicy::RequireOnDuplicate,
            require_closure_complete: true,
            ..Default::default()
        },
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    };
    service
        .configure_namespace(record, &CacheOperationContext::default())
        .await
        .unwrap();
    let agent_store = Arc::new(FileAgentCredentialStore::new(temp.path().join("state")));
    let issued = agent_store.add("agent-ci", None).await.unwrap();
    let auth_path = temp.path().join("auth.json");
    let auth = serde_json::json!({
        "version": 1,
        "credentials": [
            {
                "name": "ci",
                "kind": "basic",
                "secret_hash": nod_domain::agent::hash_token("secret"),
                "namespaces": ["default"],
                "permissions": ["read", "write"]
            },
            {
                "name": "reader",
                "kind": "bearer",
                "secret_hash": nod_domain::agent::hash_token("reader-token"),
                "namespaces": ["default"],
                "permissions": ["read"]
            },
            {
                "name": "other",
                "kind": "basic",
                "secret_hash": nod_domain::agent::hash_token("other-secret"),
                "namespaces": ["other"],
                "permissions": ["write"]
            }
        ]
    });
    std::fs::write(&auth_path, serde_json::to_vec_pretty(&auth).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let auth_store: Arc<dyn AgentCredentialStorePort> = agent_store.clone();
    let auth = HttpAuthConfig::load(Some(&auth_path), true, Some(auth_store)).unwrap();
    let _ = read_policy;
    TestRuntime {
        _temp: temp,
        cache_dir,
        service: Arc::new(service),
        storage,
        namespace,
        signer,
        auth,
        agent_token: issued.token,
    }
}

struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
}

#[derive(Debug, Clone)]
struct HttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

async fn raw_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let marker = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response header terminator");
    let head = String::from_utf8_lossy(&raw[..marker]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    let mut parsed_headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            parsed_headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let mut body_bytes = raw[marker + 4..].to_vec();
    if parsed_headers
        .get("transfer-encoding")
        .is_some_and(|value| value.contains("chunked"))
    {
        body_bytes = decode_chunked(&body_bytes);
    }
    HttpResponse {
        status,
        headers: parsed_headers,
        body: body_bytes,
    }
}

fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < raw.len() {
        let Some(relative) = raw[index..].windows(2).position(|window| window == b"\r\n") else {
            break;
        };
        let line_end = index + relative;
        let line = String::from_utf8_lossy(&raw[index..line_end]);
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        index = line_end + 2;
        if size == 0 {
            break;
        }
        if index + size > raw.len() {
            break;
        }
        out.extend_from_slice(&raw[index..index + size]);
        index += size + 2;
    }
    out
}

fn make_narinfo(
    store_path: &str,
    url: &str,
    file: &[u8],
    nar: &[u8],
    compression: CacheCompression,
    sigs: Vec<String>,
) -> String {
    let info = NarInfo {
        store_path: store_path.to_string(),
        url: url.to_string(),
        compression,
        file_hash: NixSha256::of_bytes(file),
        file_size: file.len() as u64,
        nar_hash: NixSha256::of_bytes(nar),
        nar_size: nar.len() as u64,
        references: Vec::new(),
        deriver: Some("0123456789abcdfghijklmnpqrsvwxyz-http-test.drv".into()),
        sigs,
        ca: None,
    };
    info.render()
}

fn server_config(
    addr: std::net::SocketAddr,
    rate_limit: u32,
    max_body: u64,
) -> HttpCacheServerConfig {
    HttpCacheServerConfig {
        listen: addr,
        namespace: CacheNamespace::parse("default").unwrap(),
        read_policy: CacheHttpReadPolicy::Authenticated,
        priority: 40,
        max_body_bytes: max_body,
        rate_limit_per_sec: rate_limit,
        max_concurrent_requests: 16,
        staging_ttl_secs: 60,
    }
}

async fn start_server(
    runtime: &TestRuntime,
    rate_limit: u32,
    max_body: u64,
) -> HttpBinaryCacheServer {
    let listen: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    HttpBinaryCacheServer::start(
        server_config(listen, rate_limit, max_body),
        runtime.service.clone(),
        runtime.storage.clone(),
        runtime.auth.clone(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn http_read_write_auth_range_idempotency_conflict_and_cleanup() {
    let runtime = runtime(CacheHttpReadPolicy::Authenticated).await;
    let server = start_server(&runtime, 0, 8 * 1024 * 1024).await;
    let addr = server.local_addr();

    // Auth requirements and scoping.
    let unauth = raw_request(addr, "GET", "/nix-cache-info", &[], &[]).await;
    assert_eq!(unauth.status, 401);
    assert!(unauth
        .headers
        .get("www-authenticate")
        .unwrap()
        .contains("Basic"));
    let info = raw_request(
        addr,
        "GET",
        "/nix-cache-info",
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(info.status, 200);
    assert_eq!(
        info.headers.get("content-type").map(String::as_str),
        Some("text/x-nix-cache-info")
    );
    assert!(info.text().contains("StoreDir: /nix/store"));
    assert!(info.text().contains("Priority: 40"));
    let wrong_password = raw_request(
        addr,
        "GET",
        "/nix-cache-info",
        &[("Authorization", &basic_header("ci", "wrong"))],
        &[],
    )
    .await;
    assert_eq!(wrong_password.status, 401);
    let wrong_namespace = raw_request(
        addr,
        "GET",
        "/nix-cache-info",
        &[("Authorization", &basic_header("other", "other-secret"))],
        &[],
    )
    .await;
    assert_eq!(wrong_namespace.status, 403);

    let nar = nar_with_file("http.txt", &b"http cache payload ".repeat(120));
    let nar_url = "nar/uploaded.nar";
    // Write auth is required even for a reader token; no auth never stages.
    let denied = raw_request(addr, "PUT", "/nar/uploaded.nar", &[], &nar).await;
    assert_eq!(denied.status, 401);
    let denied_reader = raw_request(
        addr,
        "PUT",
        "/nar/uploaded.nar",
        &[("Authorization", "Bearer reader-token")],
        &nar,
    )
    .await;
    assert_eq!(denied_reader.status, 403);
    assert_eq!(server.staged_files().await, 0);

    let basic = basic_header("ci", "secret");
    let uploaded = raw_request(
        addr,
        "PUT",
        "/nar/uploaded.nar",
        &[("Authorization", &basic)],
        &nar,
    )
    .await;
    assert_eq!(uploaded.status, 200);
    assert_eq!(server.staged_files().await, 1);

    // Narinfo before NAR for another path is rejected.
    let missing_narinfo = make_narinfo(
        STORE_PATH_2,
        "nar/missing.nar",
        &nar,
        &nar,
        CacheCompression::None,
        vec![],
    );
    let early = raw_request(
        addr,
        "PUT",
        &format!("/{STORE_HASH_2}.narinfo"),
        &[("Authorization", &basic)],
        missing_narinfo.as_bytes(),
    )
    .await;
    assert_eq!(early.status, 409);

    let narinfo_text = make_narinfo(
        STORE_PATH,
        nar_url,
        &nar,
        &nar,
        CacheCompression::None,
        vec![],
    );
    let committed = raw_request(
        addr,
        "PUT",
        &format!("/{STORE_HASH}.narinfo"),
        &[("Authorization", &basic)],
        narinfo_text.as_bytes(),
    )
    .await;
    assert_eq!(committed.status, 200, "{}", committed.text());
    assert_eq!(server.staged_files().await, 0);
    let tmp = runtime.cache_dir.join("tmp");
    let tmp_files = std::fs::read_dir(&tmp).unwrap().count();
    assert_eq!(tmp_files, 0);

    // Read narinfo with bearer read token; default variant is zstd and signed.
    let info_response = raw_request(
        addr,
        "GET",
        &format!("/{STORE_HASH}.narinfo"),
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(info_response.status, 200);
    assert_eq!(
        info_response
            .headers
            .get("content-type")
            .map(String::as_str),
        Some("text/x-nix-narinfo")
    );
    let served_info = NarInfo::parse(&info_response.text(), &CacheLimits::default()).unwrap();
    assert_eq!(served_info.compression, CacheCompression::Zstd);
    assert_eq!(served_info.nar_hash, NixSha256::of_bytes(&nar));
    assert_eq!(
        served_info.deriver.as_deref(),
        Some("0123456789abcdfghijklmnpqrsvwxyz-http-test.drv")
    );
    assert!(!served_info.sigs.is_empty());
    let public_key = runtime.signer.public_keys().remove(0);
    assert!(verify_nix_fingerprint(
        &served_info.fingerprint().unwrap(),
        &served_info.sigs,
        &[public_key]
    )
    .unwrap());

    // GET/HEAD/Range on the zstd variant.
    let variant_url = format!("/{}", served_info.url);
    let get_variant = raw_request(
        addr,
        "GET",
        &variant_url,
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(get_variant.status, 200);
    assert_eq!(get_variant.body.len() as u64, served_info.file_size);
    let decompressed = decompress_bytes(
        CacheCompression::Zstd,
        &get_variant.body,
        nar.len() as u64 + 1024,
    )
    .unwrap();
    assert_eq!(decompressed, nar);
    let head = raw_request(
        addr,
        "HEAD",
        &variant_url,
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(head.status, 200);
    assert_eq!(
        head.headers
            .get("content-length")
            .and_then(|v| v.parse::<u64>().ok()),
        Some(served_info.file_size)
    );
    assert!(head.body.is_empty());
    let range = raw_request(
        addr,
        "GET",
        &variant_url,
        &[
            ("Authorization", "Bearer reader-token"),
            ("Range", "bytes=0-9"),
        ],
        &[],
    )
    .await;
    assert_eq!(range.status, 206);
    assert_eq!(
        range.headers.get("content-range").map(String::as_str),
        Some(format!("bytes 0-9/{}", served_info.file_size).as_str())
    );
    assert_eq!(range.body, get_variant.body[..10]);
    let bad_range = raw_request(
        addr,
        "GET",
        &variant_url,
        &[
            ("Authorization", "Bearer reader-token"),
            ("Range", "bytes=99999999-"),
        ],
        &[],
    )
    .await;
    assert_eq!(bad_range.status, 416);

    // Explicit uncompressed variant.
    let none_info_response = raw_request(
        addr,
        "GET",
        &format!("/{STORE_HASH}.narinfo?compression=none"),
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(none_info_response.status, 200);
    let none_info = NarInfo::parse(&none_info_response.text(), &CacheLimits::default()).unwrap();
    assert_eq!(none_info.compression, CacheCompression::None);
    let none_bytes = raw_request(
        addr,
        "GET",
        &format!("/{}", none_info.url),
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(none_bytes.status, 200);
    assert_eq!(none_bytes.body, nar);

    // Duplicate narinfo retry without re-staging is idempotent.
    let duplicate = raw_request(
        addr,
        "PUT",
        &format!("/{STORE_HASH}.narinfo"),
        &[("Authorization", &basic)],
        narinfo_text.as_bytes(),
    )
    .await;
    assert_eq!(duplicate.status, 200);
    assert_eq!(
        runtime
            .service
            .status(&runtime.namespace, None)
            .await
            .unwrap()
            .manifests,
        1
    );

    // Conflict: same path, different NAR is rejected with 409.
    let other_nar = nar_with_file("http.txt", b"different payload");
    let conflict_upload = raw_request(
        addr,
        "PUT",
        "/nar/other.nar",
        &[("Authorization", &basic)],
        &other_nar,
    )
    .await;
    assert_eq!(conflict_upload.status, 200);
    let conflict_narinfo = make_narinfo(
        STORE_PATH,
        "nar/other.nar",
        &other_nar,
        &other_nar,
        CacheCompression::None,
        vec![],
    );
    let conflict = raw_request(
        addr,
        "PUT",
        &format!("/{STORE_HASH}.narinfo"),
        &[("Authorization", &basic)],
        conflict_narinfo.as_bytes(),
    )
    .await;
    assert_eq!(conflict.status, 409);
    let status = runtime
        .service
        .status(&runtime.namespace, None)
        .await
        .unwrap();
    assert_eq!(status.manifests, 1);
    assert_eq!(status.conflicts, 1);

    // Agent token works as bearer credentials for reads and writes.
    let agent_header = format!("Bearer {}", runtime.agent_token);
    let agent_info = raw_request(
        addr,
        "GET",
        &format!("/{STORE_HASH}.narinfo"),
        &[("Authorization", &agent_header)],
        &[],
    )
    .await;
    assert_eq!(agent_info.status, 200);
    let agent_upload = raw_request(
        addr,
        "PUT",
        "/nar/agent.nar",
        &[("Authorization", &agent_header)],
        &nar,
    )
    .await;
    assert_eq!(agent_upload.status, 200);

    // Unknown/admin paths are 404; wrong methods are 405; missing is 404.
    let admin = raw_request(
        addr,
        "GET",
        "/admin/status",
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(admin.status, 404);
    let missing = raw_request(
        addr,
        "GET",
        &format!("/{STORE_HASH_2}.narinfo"),
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(missing.status, 404);
    let wrong_method = raw_request(
        addr,
        "DELETE",
        &variant_url,
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert_eq!(wrong_method.status, 405);
    let traversal = raw_request(
        addr,
        "GET",
        "/nar/..%2f..%2fetc%2fpasswd",
        &[("Authorization", "Bearer reader-token")],
        &[],
    )
    .await;
    assert!(
        matches!(traversal.status, 400 | 404),
        "{}",
        traversal.status
    );

    server.shutdown().await;
    assert!(TcpStream::connect(addr).await.is_err());
}

#[tokio::test]
async fn http_interrupted_upload_cleans_staging_and_rate_limit_and_body_limit() {
    let runtime = runtime(CacheHttpReadPolicy::Authenticated).await;
    let server = start_server(&runtime, 0, 512).await;
    let addr = server.local_addr();
    let basic = basic_header("ci", "secret");

    // Oversized body is rejected from Content-Length without staging.
    let oversized = raw_request(
        addr,
        "PUT",
        "/nar/too-big.nar",
        &[("Authorization", &basic)],
        &vec![1u8; 2048],
    )
    .await;
    assert_eq!(oversized.status, 413);
    assert_eq!(server.staged_files().await, 0);

    // Interrupted upload: announce a larger body, send a prefix, then close.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let prefix = format!(
        "PUT /nar/partial.nar HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAuthorization: {basic}\r\nContent-Length: 100000\r\n\r\npartial-data"
    );
    stream.write_all(prefix.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    drop(stream);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(server.staged_files().await, 0);
    let tmp_files = std::fs::read_dir(runtime.cache_dir.join("tmp"))
        .unwrap()
        .count();
    assert_eq!(tmp_files, 0);
    server.shutdown().await;

    // Rate limiting returns 429 with Retry-After.
    let limited = start_server(&runtime, 1, 1024 * 1024).await;
    let limited_addr = limited.local_addr();
    let first = raw_request(
        limited_addr,
        "GET",
        "/nix-cache-info",
        &[("Authorization", &basic)],
        &[],
    )
    .await;
    assert_eq!(first.status, 200);
    let second = raw_request(
        limited_addr,
        "GET",
        "/nix-cache-info",
        &[("Authorization", &basic)],
        &[],
    )
    .await;
    assert_eq!(second.status, 429);
    assert!(second.headers.contains_key("retry-after"));
    limited.shutdown().await;
}

#[tokio::test]
async fn http_public_read_and_auth_file_permissions() {
    let runtime = runtime(CacheHttpReadPolicy::Public).await;
    // Rebuild config with public read policy via direct server config.
    let config = server_config("127.0.0.1:0".parse().unwrap(), 0, 1024 * 1024);
    let public_config = HttpCacheServerConfig {
        read_policy: CacheHttpReadPolicy::Public,
        ..config
    };
    let server = HttpBinaryCacheServer::start(
        public_config,
        runtime.service.clone(),
        runtime.storage.clone(),
        runtime.auth.clone(),
    )
    .await
    .unwrap();
    let addr = server.local_addr();
    let info = raw_request(addr, "GET", "/nix-cache-info", &[], &[]).await;
    assert_eq!(info.status, 200);
    let put = raw_request(addr, "PUT", "/nar/x.nar", &[], b"x").await;
    assert_eq!(put.status, 401);
    server.shutdown().await;

    // Auth file world-readable is rejected.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("auth.json");
    std::fs::write(&path, r#"{"version":1,"credentials":[]}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let error = HttpAuthConfig::load(Some(&path), false, None).unwrap_err();
    assert!(error.to_string().contains("0600"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    HttpAuthConfig::load(Some(&path), false, None).unwrap();

    let _ = runtime;
    let _ = temp;
    let _ = compress_bytes(CacheCompression::Zstd, Some(3), b"compress check").unwrap();
    let _ = store_path_hash(STORE_PATH);
    let _ = parse_nix_signing_key(NIX_SECRET).unwrap();
    let _ = from_unix_secs(1);
}
