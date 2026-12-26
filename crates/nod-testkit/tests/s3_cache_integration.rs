//! End-to-end cache integration over the optional S3-compatible backend:
//! push, verify, narinfo/variant generation, index rebuild from object store,
//! fetch/import path and opt-in HTTP serving.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use nod_application::cache::{
    CacheOperationContext as AppCacheOperationContext, CachePushRequest, CacheRebuildRequest,
    CacheService, CacheServiceOptions, CacheVerifyRequest,
};
use nod_application::cache_peer::{CacheFetchRequest, CachePeerService, CachePeerServiceOptions};
use nod_domain::cache::config::CacheStageConfig;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::store_path_hash;
use nod_domain::cache::nix::NixSha256;
use nod_domain::cache::peer::{CacheGcRootLease, CacheImportOutcome, CacheTier};
use nod_domain::cache::storage::CacheS3Config;
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::cache::{
    CacheClockPort, CacheIndexPort, CacheNixExportPort, CachePorts, CacheStoragePort,
    CacheUsageSinkPort, SystemCacheClock,
};
use nod_domain::ports::cache_peer::CacheStagingPort;
use nod_domain::time::from_unix_secs;
use nod_infrastructure::cache::{
    HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig, LocalCacheStaging,
    LocalCacheStorage, RedbCacheIndex, S3ObjectBackend,
};
use nod_testkit::s3_server::S3TestServer;
use nod_testkit::storage_conformance::nar_with_file;

struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
}

fn write_secret(path: &Path, value: &str) {
    std::fs::write(path, value).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[derive(Default)]
struct FakeNixExport {
    imported: Mutex<Vec<(String, Vec<u8>)>>,
}

#[async_trait]
impl CacheNixExportPort for FakeNixExport {
    async fn query_paths(
        &self,
        _root: &str,
        _closure: bool,
    ) -> Result<Vec<StorePathMetadata>, NodError> {
        Err(NodError::artifact(
            "cache.tier0.missing",
            "fake export has no local store paths",
        ))
    }

    async fn export_nar(
        &self,
        _metadata: &StorePathMetadata,
        _destination: &Path,
        _limits: &CacheLimits,
    ) -> Result<(), NodError> {
        Err(NodError::artifact(
            "cache.tier0.missing",
            "fake export cannot export NARs",
        ))
    }

    async fn acquire_gc_root(&self, store_path: &str) -> Result<CacheGcRootLease, NodError> {
        Err(NodError::artifact(
            "cache.tier0.missing",
            format!("fake export cannot lease {store_path}"),
        ))
    }

    async fn release_gc_root(&self, _lease: &CacheGcRootLease) -> Result<(), NodError> {
        Ok(())
    }

    async fn cleanup_stale_gc_roots(&self) -> Result<u64, NodError> {
        Ok(0)
    }

    async fn has_store_path(&self, _store_path: &str) -> Result<bool, NodError> {
        Ok(false)
    }

    async fn import_nar_manifest(
        &self,
        nar_path: &Path,
        manifest: &StorePathManifest,
        _trust: &CacheTrustPolicy,
        _limits: &CacheLimits,
    ) -> Result<CacheImportOutcome, NodError> {
        let bytes = std::fs::read(nar_path).map_err(|error| {
            NodError::artifact("cache.io", format!("cannot read staged NAR: {error}"))
        })?;
        self.imported
            .lock()
            .unwrap()
            .push((manifest.store_path.clone(), bytes));
        Ok(CacheImportOutcome {
            root: manifest.store_path.clone(),
            imported_paths: vec![manifest.store_path.clone()],
            gc_root: format!("fake-gc-root-{}", manifest.store_path),
            already_present: false,
        })
    }

    async fn verify_closure_complete(
        &self,
        _root: &str,
        _expected_paths: &[String],
    ) -> Result<(), NodError> {
        Ok(())
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        Ok(1024 * 1024 * 1024)
    }
}

async fn http_get(
    addr: std::net::SocketAddr,
    path: &str,
    extra_headers: &str,
) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{extra_headers}\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body_start = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .unwrap_or(raw.len());
    (status, text, raw[body_start..].to_vec())
}

#[tokio::test]
async fn s3_backend_supports_push_verify_rebuild_fetch_and_http_serve() {
    let temp = tempfile::tempdir().unwrap();
    let server = S3TestServer::start_default().await.unwrap();
    let access = temp.path().join("s3-access");
    let secret = temp.path().join("s3-secret");
    write_secret(&access, &server.access_key_id);
    write_secret(&secret, &server.secret_access_key);
    let config = CacheS3Config {
        endpoint: Some(server.endpoint.clone()),
        bucket: Some(server.bucket.clone()),
        prefix: "integration".into(),
        path_style: true,
        access_key_id_file: Some(access),
        secret_access_key_file: Some(secret),
        timeout_secs: 5,
        connect_timeout_secs: 2,
        max_retries: 1,
        retry_backoff_ms: 1,
        ..Default::default()
    };
    config.validate().unwrap();
    let backend = S3ObjectBackend::from_config(&config).unwrap();
    let cache_dir = temp.path().join("cache");
    let storage = Arc::new(LocalCacheStorage::open_with_backend(&cache_dir, backend).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let export = Arc::new(FakeNixExport::default());
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: Some(export.clone()),
        signer: None,
        key_state: None,
        clock: Arc::new(SystemCacheClock),
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let limits = CacheLimits {
        max_nar_bytes: 2 * 1024 * 1024,
        max_chunk_bytes: 4096,
        max_chunks: 4096,
        max_manifest_bytes: 1024 * 1024,
        max_narinfo_bytes: 1024 * 1024,
        max_closure_paths: 128,
    };
    let options = CacheServiceOptions {
        limits: limits.clone(),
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
    let keypair = Arc::new(NodeKeypair::from_secret_bytes([51; 32]));
    let service = CacheService::new(ports, options.clone()).with_node_signer(keypair.clone());
    let namespace = CacheNamespace::parse("default").unwrap();
    let record = CacheNamespaceRecord {
        namespace: namespace.clone(),
        chunk_pool: ChunkPoolMode::Isolated,
        quota: CacheQuota {
            max_bytes: 64 * 1024 * 1024,
            max_manifests: 100,
            max_chunks: 10_000,
            max_pins: 100,
        },
        trust: CacheTrustPolicy {
            require_manifest_signature: false,
            require_nix_signatures: false,
            allow_unsigned: true,
            require_closure_complete: true,
            ..Default::default()
        },
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    };
    service
        .configure_namespace(record.clone(), &AppCacheOperationContext::default())
        .await
        .unwrap();

    let store_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-s3-integration".to_string();
    let nar = nar_with_file("data.txt", &b"s3 backend payload ".repeat(128));
    let nar_file = temp.path().join("integration.nar");
    std::fs::write(&nar_file, &nar).unwrap();
    let outcome = service
        .push_nar(CachePushRequest {
            namespace: namespace.clone(),
            store_path: store_path.clone(),
            nar_path: nar_file,
            source_compression: CacheCompression::None,
            source_file_hash: None,
            source_file_size: Some(nar.len() as u64),
            expected_nar_hash: Some(NixSha256::of_bytes(&nar)),
            expected_nar_size: Some(nar.len() as u64),
            references: Vec::new(),
            deriver: None,
            ca: None,
            sigs: Vec::new(),
            provenance: StorePathProvenance::default(),
            context: AppCacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(outcome.store_path, store_path);
    let verify = service
        .verify(CacheVerifyRequest {
            namespace: namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: false,
            context: AppCacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(verify.ok, "{:?}", verify.issues);
    assert_eq!(verify.manifests_checked, 1);
    let store_hash = store_path_hash(&store_path).unwrap();
    let (narinfo, variant) = service
        .resolve_narinfo(
            &namespace,
            store_hash,
            Some(CacheCompression::Zstd),
            &AppCacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(narinfo.store_path, store_path);
    assert!(variant.file_size > 0);
    let keys = server.object_keys();
    assert!(keys
        .iter()
        .any(|key| key.starts_with("integration/chunks/")));
    assert!(keys
        .iter()
        .any(|key| key.starts_with("integration/manifests/")));
    assert!(keys
        .iter()
        .all(|key| !key.contains("chunks/ns-default") || key.contains('/')));
    assert!(!cache_dir.join("chunks").exists());

    // ---- Index rebuild from the S3 object store ----
    let rebuilt_index = Arc::new(RedbCacheIndex::open(temp.path().join("rebuilt.redb")).unwrap());
    let rebuilt_ports = CachePorts {
        index: rebuilt_index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: Some(export.clone()),
        signer: None,
        key_state: None,
        clock: Arc::new(SystemCacheClock),
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let rebuilt_service =
        CacheService::new(rebuilt_ports, options.clone()).with_node_signer(keypair.clone());
    rebuilt_service
        .configure_namespace(record.clone(), &AppCacheOperationContext::default())
        .await
        .unwrap();
    let rebuild = rebuilt_service
        .rebuild_index(CacheRebuildRequest {
            namespace: namespace.clone(),
            reset: false,
            context: AppCacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(rebuild.manifests_recovered, 1, "{rebuild:?}");
    assert!(rebuild.chunks_recovered >= 1, "{rebuild:?}");
    assert_eq!(
        rebuilt_index
            .list_manifests(&namespace)
            .await
            .unwrap()
            .len(),
        1
    );

    // ---- Fetch/import path reads manifests/chunks from S3 storage ----
    let staging = Arc::new(
        LocalCacheStaging::open(
            temp.path().join("stage"),
            CacheStageConfig::default(),
            Arc::new(SystemCacheClock) as Arc<dyn CacheClockPort>,
        )
        .unwrap(),
    );
    let peer = CachePeerService::new(
        Arc::new(rebuilt_service),
        staging.clone() as Arc<dyn CacheStagingPort>,
        None,
        None,
        CachePeerServiceOptions::default(),
    )
    .unwrap();
    let fetched = peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: store_path.clone(),
            closure: false,
            context: AppCacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(fetched.imported_paths, vec![store_path.clone()]);
    assert!(fetched
        .sources
        .iter()
        .any(|source| source.tier == CacheTier::Tier2));
    let imported = export.imported.lock().unwrap().clone();
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].0, store_path);
    assert_eq!(imported[0].1, nar);
    assert_eq!(staging.stats().await.unwrap().used_bytes, 0);

    // ---- Opt-in HTTP frontend serves narinfo and variant bytes from S3 ----
    let service = Arc::new(
        CacheService::new(
            CachePorts {
                index: rebuilt_index.clone(),
                storage: storage.clone(),
                data: storage.clone(),
                nix_export: Some(export.clone()),
                signer: None,
                key_state: None,
                clock: Arc::new(SystemCacheClock),
                usage: Arc::new(NoUsage),
                trust_source: None,
                peer_discovery: None,
            },
            options,
        )
        .with_node_signer(keypair),
    );
    service
        .configure_namespace(record, &AppCacheOperationContext::default())
        .await
        .unwrap();
    let auth = HttpAuthConfig::new(Vec::new(), false, None).unwrap();
    let server_config = HttpCacheServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        namespace: namespace.clone(),
        read_policy: nod_domain::cache::config::CacheHttpReadPolicy::Public,
        priority: 30,
        max_body_bytes: 16 * 1024 * 1024,
        rate_limit_per_sec: 0,
        max_concurrent_requests: 8,
        staging_ttl_secs: 60,
    };
    let storage_port: Arc<dyn CacheStoragePort> = storage.clone();
    let http = HttpBinaryCacheServer::start(server_config, service.clone(), storage_port, auth)
        .await
        .unwrap();
    let addr = http.local_addr();
    let (status, _, body) = http_get(addr, "/nix-cache-info", "").await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("StoreDir: /nix/store"));
    let (status, _, narinfo_body) = http_get(addr, &format!("/{store_hash}.narinfo"), "").await;
    assert_eq!(status, 200);
    let narinfo_text = String::from_utf8_lossy(&narinfo_body).to_string();
    assert!(narinfo_text.contains(&format!("StorePath: {store_path}")));
    let url = narinfo_text
        .lines()
        .find_map(|line| line.strip_prefix("URL: "))
        .expect("narinfo URL");
    let (status, _, full_variant) = http_get(addr, &format!("/{url}"), "").await;
    assert_eq!(status, 200);
    assert_eq!(full_variant.len() as u64, variant.file_size);
    let (status, _, first_bytes) =
        http_get(addr, &format!("/{url}"), "Range: bytes=0-15\r\n").await;
    assert_eq!(status, 206);
    assert_eq!(first_bytes, full_variant[..16]);
    assert!(server
        .requests()
        .iter()
        .any(|request| request.path.contains("integration/variants/")));
    assert!(!server.saw_secret_in_header());
    http.shutdown().await;
    server.shutdown().await;
}
