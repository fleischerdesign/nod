use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use nod_application::cache::{
    CacheDeleteRequest, CacheExportRequest, CacheGcRequest, CacheMetadataPushRequest,
    CacheOperationContext, CachePinKind, CachePinRequest, CachePushRequest, CacheRebuildRequest,
    CacheRepairRequest, CacheScrubRequest, CacheService, CacheServiceOptions, CacheVerifyRequest,
};
use nod_domain::cache::model::*;
use nod_domain::cache::nix::{
    parse_nix_signing_key, store_path_fingerprint, store_path_hash, NixSha256,
};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::cache::{
    CacheClockPort, CacheIndexPort, CachePorts, CacheStoragePort, CacheUsageSinkPort,
};
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_infrastructure::cache::{
    compression::compress_bytes, index::CACHE_INDEX_SCHEMA_VERSION, LocalCacheStorage,
    RedbCacheIndex,
};

const STORE_HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";
const STORE_PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-test";
const STORE_PATH_BASE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";
const NIX_SECRET: &str =
    "test:+YOTfxfdqw/KxsZq47J7qwuJ+KPS9x+CcNQL7k+x478SF4jEcAtVQFOQh6LcmpsZqrSRbOlPuDl2a/suzbRkiQ==";

struct FakeClock(AtomicI64);

impl FakeClock {
    fn new(secs: i64) -> Self {
        Self(AtomicI64::new(secs))
    }
    fn set(&self, secs: i64) {
        self.0.store(secs, Ordering::SeqCst);
    }
}

impl CacheClockPort for FakeClock {
    fn now(&self) -> Timestamp {
        from_unix_secs(self.0.load(Ordering::SeqCst) as u64)
    }
}

#[derive(Default)]
struct RecordingUsage(Mutex<Vec<CacheUsageEvent>>);

impl CacheUsageSinkPort for RecordingUsage {
    fn record(&self, event: CacheUsageEvent) {
        self.0.lock().unwrap().push(event);
    }
}

fn token(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    let padding = (8 - (bytes.len() % 8)) % 8;
    out.extend(std::iter::repeat_n(0u8, padding));
    out
}

fn nar_with_file(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(token(b"nix-archive-1"));
    out.extend(token(b"("));
    out.extend(token(b"type"));
    out.extend(token(b"directory"));
    out.extend(token(b"entry"));
    out.extend(token(b"("));
    out.extend(token(b"name"));
    out.extend(token(name.as_bytes()));
    out.extend(token(b"node"));
    out.extend(token(b"("));
    out.extend(token(b"type"));
    out.extend(token(b"regular"));
    out.extend(token(b"executable"));
    out.extend(token(b""));
    out.extend(token(b"contents"));
    // contents payload uses the same length+bytes+padding token frame.
    out.extend(token(data));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out
}

struct Fixture {
    _temp: tempfile::TempDir,
    storage: Arc<LocalCacheStorage>,
    index: Arc<RedbCacheIndex>,
    service: CacheService,
    clock: Arc<FakeClock>,
    usage: Arc<RecordingUsage>,
    namespace: CacheNamespace,
}

async fn make_fixture(trust: CacheTrustPolicy, quota: CacheQuota) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let storage = Arc::new(LocalCacheStorage::open(temp.path().join("cache")).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let clock = Arc::new(FakeClock::new(1_700_000_000));
    let usage = Arc::new(RecordingUsage::default());
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: None,
        signer: None,
        key_state: None,
        clock: clock.clone(),
        usage: usage.clone(),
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
    let key = NodeKeypair::from_secret_bytes([7; 32]);
    let service = CacheService::new(ports, options).with_node_signer(Arc::new(key));
    let namespace = CacheNamespace::parse("default").unwrap();
    let record = CacheNamespaceRecord {
        namespace: namespace.clone(),
        chunk_pool: ChunkPoolMode::Isolated,
        quota,
        trust,
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    };
    service
        .configure_namespace(record, &CacheOperationContext::default())
        .await
        .unwrap();
    Fixture {
        _temp: temp,
        storage,
        index,
        service,
        clock,
        usage,
        namespace,
    }
}

fn open_trust() -> CacheTrustPolicy {
    CacheTrustPolicy {
        require_manifest_signature: true,
        require_nix_signatures: false,
        ..Default::default()
    }
}

fn small_quota() -> CacheQuota {
    CacheQuota {
        max_bytes: 10 * 1024 * 1024,
        max_manifests: 1000,
        max_chunks: 10_000,
        max_pins: 100,
    }
}

async fn write_nar_file(temp: &tempfile::TempDir, name: &str, nar: &[u8]) -> PathBuf {
    let path = temp.path().join(name);
    tokio::fs::write(&path, nar).await.unwrap();
    path
}

fn push_request(
    namespace: &CacheNamespace,
    store_path: &str,
    path: PathBuf,
    nar: &[u8],
    references: Vec<String>,
) -> CachePushRequest {
    CachePushRequest {
        namespace: namespace.clone(),
        store_path: store_path.to_string(),
        nar_path: path,
        source_compression: CacheCompression::None,
        source_file_hash: None,
        source_file_size: Some(nar.len() as u64),
        expected_nar_hash: Some(NixSha256::of_bytes(nar)),
        expected_nar_size: Some(nar.len() as u64),
        references,
        deriver: None,
        ca: None,
        sigs: Vec::new(),
        provenance: StorePathProvenance::default(),
        context: CacheOperationContext::default(),
    }
}

#[tokio::test]
async fn push_nar_chunks_commits_idempotently_and_resolves_narinfo() {
    let fixture = make_fixture(open_trust(), small_quota()).await;
    let nar = nar_with_file("data.txt", &b"hello cache content\n".repeat(100));
    let path = write_nar_file(&fixture._temp, "one.nar", &nar).await;
    let outcome = fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path.clone(),
            &nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(outcome.store_path, STORE_PATH);
    assert!(outcome.chunks_total >= 2, "expected multiple chunks");
    assert!(outcome.chunks_written >= 1);
    assert!(!outcome.idempotent);
    assert_eq!(outcome.nar_hash, NixSha256::of_bytes(&nar));

    let status = fixture
        .service
        .status(&fixture.namespace, None)
        .await
        .unwrap();
    assert_eq!(status.manifests, 1);
    assert!(status.chunks >= 2);
    assert!(status.used_bytes > 0);
    assert_eq!(status.active_uploads, 0);

    // Duplicate push is idempotent and does not duplicate metadata.
    let replay = fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path,
            &nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert!(replay.idempotent);
    assert_eq!(replay.chunks_written, 0);
    assert_eq!(
        fixture
            .service
            .status(&fixture.namespace, None)
            .await
            .unwrap()
            .manifests,
        1
    );

    let store_hash = store_path_hash(STORE_PATH).unwrap();
    let (zstd_info, zstd_variant) = fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            store_hash,
            None,
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(zstd_info.compression, CacheCompression::Zstd);
    assert_eq!(zstd_info.nar_hash, NixSha256::of_bytes(&nar));
    assert_eq!(zstd_info.nar_size, nar.len() as u64);
    assert!(zstd_info.url.starts_with("nar/"));
    assert!(zstd_info.render().contains("Compression: zstd\n"));
    assert!(zstd_variant
        .validate(&{
            fixture
                .index
                .get_store_path(&fixture.namespace, STORE_PATH)
                .await
                .unwrap()
                .unwrap()
                .manifest
                .clone()
        })
        .is_ok());

    let (none_info, _) = fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            store_hash,
            Some(CacheCompression::None),
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(none_info.compression, CacheCompression::None);
    assert_eq!(none_info.file_hash, none_info.nar_hash);
    assert_eq!(none_info.file_size, nar.len() as u64);

    // Verify passes before corruption.
    let report = fixture
        .service
        .verify(CacheVerifyRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(report.ok, "{:?}", report.issues);
    assert_eq!(report.manifests_checked, 1);
    assert!(report.chunks_checked >= 2);

    // Usage sink captured upload and serve events.
    let usage = fixture.usage.0.lock().unwrap().clone();
    assert!(usage
        .iter()
        .any(|event| event.operation == CacheUsageOperation::Upload));
}

#[tokio::test]
async fn conflict_guard_rejects_and_quarantines_same_path_different_nar() {
    let mut trust = open_trust();
    trust.conflict_policy = ConflictPolicy::Quarantine;
    let fixture = make_fixture(trust, small_quota()).await;
    let nar_a = nar_with_file("data.txt", b"first content");
    let nar_b = nar_with_file("data.txt", b"second different content");
    let path_a = write_nar_file(&fixture._temp, "a.nar", &nar_a).await;
    let path_b = write_nar_file(&fixture._temp, "b.nar", &nar_b).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path_a,
            &nar_a,
            Vec::new(),
        ))
        .await
        .unwrap();
    let error = fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path_b,
            &nar_b,
            Vec::new(),
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "cache.conflict"
    ));
    let conflicts = fixture
        .index
        .list_conflicts(&fixture.namespace)
        .await
        .unwrap();
    assert_eq!(conflicts.len(), 1);
    assert!(conflicts[0].quarantined);
    assert_eq!(conflicts[0].incoming_nar_hash, NixSha256::of_bytes(&nar_b));
    let active = fixture
        .index
        .get_store_path(&fixture.namespace, STORE_PATH)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.manifest.nar_hash, NixSha256::of_bytes(&nar_a));
    let status = fixture
        .service
        .status(&fixture.namespace, None)
        .await
        .unwrap();
    assert_eq!(status.conflicts, 1);
    assert_eq!(status.manifests, 1);
}

#[tokio::test]
async fn trust_and_proof_of_possession_and_closure_and_quota_rules_hold() {
    // Nix signature trust.
    let nix_key = parse_nix_signing_key(NIX_SECRET).unwrap();
    let trust = CacheTrustPolicy {
        trusted_nix_keys: vec![nix_key.public_key()],
        require_manifest_signature: true,
        require_nix_signatures: true,
        ..Default::default()
    };
    let fixture = make_fixture(trust, small_quota()).await;
    let nar = nar_with_file("signed.txt", b"signed content");
    let nar_hash = NixSha256::of_bytes(&nar);
    let fingerprint = store_path_fingerprint(
        STORE_PATH,
        nar_hash,
        nar.len() as u64,
        &Vec::<String>::new(),
    )
    .unwrap();
    let signature = nix_key.sign_fingerprint(&fingerprint);
    let path = write_nar_file(&fixture._temp, "signed.nar", &nar).await;
    let mut request = push_request(&fixture.namespace, STORE_PATH, path, &nar, Vec::new());
    request.sigs = vec![signature.clone()];
    let outcome = fixture.service.push_nar(request).await.unwrap();
    assert!(outcome.signatures.contains(&signature));

    // Tampered Nix signature is rejected.
    let bad_nar = nar_with_file("bad.txt", b"bad signature");
    let bad_path = write_nar_file(&fixture._temp, "bad.nar", &bad_nar).await;
    let mut bad = push_request(
        &fixture.namespace,
        STORE_PATH_BASE,
        bad_path,
        &bad_nar,
        Vec::new(),
    );
    bad.sigs = vec![nix_key.sign_fingerprint("wrong fingerprint")];
    let error = fixture.service.push_nar(bad).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.trust.nix"
    ));

    // Proof-of-possession required for metadata-only duplicate commit.
    let entry = fixture
        .index
        .get_store_path(&fixture.namespace, STORE_PATH)
        .await
        .unwrap()
        .unwrap();
    let error = fixture
        .service
        .push_manifest_only(CacheMetadataPushRequest {
            namespace: fixture.namespace.clone(),
            manifest: entry.manifest.clone(),
            proof: PossessionProof::default(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "cache.proof_of_possession"
    ));
    let ok = fixture
        .service
        .push_manifest_only(CacheMetadataPushRequest {
            namespace: fixture.namespace.clone(),
            manifest: entry.manifest.clone(),
            proof: PossessionProof {
                full_nar_verified: true,
                chunk_hashes: Vec::new(),
            },
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(ok.idempotent);

    // Closure completeness: referencing absent path fails.
    let root_nar = nar_with_file("root.txt", b"root content");
    let root_path = write_nar_file(&fixture._temp, "root.nar", &root_nar).await;
    let error = fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
            root_path.clone(),
            &root_nar,
            vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing".into()],
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.closure"
    ));
    // With the reference present, the closure is accepted.
    let base_nar = nar_with_file("base.txt", b"base content");
    let base_path = write_nar_file(&fixture._temp, "base.nar", &base_nar).await;
    let base_fingerprint = store_path_fingerprint(
        STORE_PATH_BASE,
        NixSha256::of_bytes(&base_nar),
        base_nar.len() as u64,
        &Vec::<String>::new(),
    )
    .unwrap();
    let mut base_req = push_request(
        &fixture.namespace,
        STORE_PATH_BASE,
        base_path,
        &base_nar,
        Vec::new(),
    );
    base_req.sigs = vec![nix_key.sign_fingerprint(&base_fingerprint)];
    fixture.service.push_nar(base_req).await.unwrap();
    let root_fingerprint = store_path_fingerprint(
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
        NixSha256::of_bytes(&root_nar),
        root_nar.len() as u64,
        &[STORE_PATH_BASE.to_string()],
    )
    .unwrap();
    let mut root_req = push_request(
        &fixture.namespace,
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root",
        root_path,
        &root_nar,
        vec![STORE_PATH_BASE.into()],
    );
    root_req.sigs = vec![nix_key.sign_fingerprint(&root_fingerprint)];
    fixture.service.push_nar(root_req).await.unwrap();

    // Quota fails closed before writing.
    let quota_fixture = make_fixture(
        CacheTrustPolicy {
            require_manifest_signature: false,
            require_nix_signatures: false,
            allow_unsigned: true,
            conflict_policy: ConflictPolicy::Reject,
            ..Default::default()
        },
        CacheQuota {
            max_bytes: 64,
            max_manifests: 10,
            max_chunks: 100,
            max_pins: 10,
        },
    )
    .await;
    let big_nar = nar_with_file("big.txt", &vec![b'x'; 512]);
    let big_path = write_nar_file(&quota_fixture._temp, "big.nar", &big_nar).await;
    let error = quota_fixture
        .service
        .push_nar(push_request(
            &quota_fixture.namespace,
            STORE_PATH,
            big_path,
            &big_nar,
            Vec::new(),
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.limit"
    ));
    assert_eq!(
        quota_fixture
            .service
            .status(&quota_fixture.namespace, None)
            .await
            .unwrap()
            .manifests,
        0
    );
}

#[tokio::test]
async fn gc_respects_closure_pins_grace_dry_run_and_commit_before_delete() {
    let fixture = make_fixture(
        CacheTrustPolicy {
            require_manifest_signature: false,
            require_nix_signatures: false,
            allow_unsigned: true,
            ..Default::default()
        },
        small_quota(),
    )
    .await;
    let base_nar = nar_with_file("base.txt", b"base payload");
    let base_path = write_nar_file(&fixture._temp, "base.nar", &base_nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH_BASE,
            base_path,
            &base_nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    let root_nar = nar_with_file("root.txt", b"root payload");
    let root_path = write_nar_file(&fixture._temp, "root.nar", &root_nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            root_path,
            &root_nar,
            vec![STORE_PATH_BASE.into()],
        ))
        .await
        .unwrap();

    // Generate a variant so GC must sweep it with lower retention priority.
    fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            STORE_HASH,
            None,
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();

    // Unpinned dry-run collects both.
    let dry = fixture
        .service
        .gc(CacheGcRequest {
            namespace: fixture.namespace.clone(),
            dry_run: true,
            grace_secs: Some(0),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(!dry.executed);
    assert_eq!(dry.plan.manifests.len(), 2);
    assert!(!dry.plan.variants.is_empty());
    assert!(dry.plan.bytes_reclaimable > 0);
    assert_eq!(
        fixture
            .service
            .status(&fixture.namespace, None)
            .await
            .unwrap()
            .manifests,
        2
    );

    // Pin root closure; both root and its reference stay.
    let pin = fixture
        .service
        .pin(CachePinRequest {
            namespace: fixture.namespace.clone(),
            store_path: STORE_PATH.into(),
            closure: true,
            owner: Some("alice".into()),
            kind: CachePinKind::Manual,
            ttl_secs: Some(600),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let dry_pinned = fixture
        .service
        .gc(CacheGcRequest {
            namespace: fixture.namespace.clone(),
            dry_run: true,
            grace_secs: Some(0),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(dry_pinned.plan.manifests.is_empty());
    assert_eq!(dry_pinned.plan.retained.len(), 2);
    assert!(dry_pinned
        .plan
        .retained
        .iter()
        .any(|entry| entry.store_path == STORE_PATH && entry.reason == "pin"));
    assert!(dry_pinned
        .plan
        .retained
        .iter()
        .any(|entry| entry.store_path == STORE_PATH_BASE && entry.reason == "closure"));

    // Expired pin (fake clock) no longer protects.
    fixture.clock.set(1_700_001_000);
    let dry_expired = fixture
        .service
        .gc(CacheGcRequest {
            namespace: fixture.namespace.clone(),
            dry_run: true,
            grace_secs: Some(0),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(dry_expired.plan.manifests.len(), 2);

    // GC grace retains fresh manifests.
    let dry_grace = fixture
        .service
        .gc(CacheGcRequest {
            namespace: fixture.namespace.clone(),
            dry_run: true,
            grace_secs: Some(3600),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(dry_grace.plan.manifests.is_empty());
    assert!(dry_grace
        .plan
        .retained
        .iter()
        .all(|entry| entry.reason == "grace"));

    // Execute GC; metadata/objects are deleted.
    let executed = fixture
        .service
        .gc(CacheGcRequest {
            namespace: fixture.namespace.clone(),
            dry_run: false,
            grace_secs: Some(0),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(executed.executed);
    assert_eq!(executed.manifests_removed, 2);
    assert!(executed.bytes_reclaimed > 0);
    let status = fixture
        .service
        .status(&fixture.namespace, None)
        .await
        .unwrap();
    assert_eq!(status.manifests, 0);
    assert_eq!(status.chunks, 0);
    assert_eq!(status.variants, 0);
    assert!(fixture
        .storage
        .list_manifest_objects(&fixture.namespace)
        .await
        .unwrap()
        .is_empty());
    let _ = pin;
}

#[tokio::test]
async fn upload_expiry_cleanup_verify_corruption_export_delete_and_rebuild() {
    let fixture = make_fixture(
        CacheTrustPolicy {
            require_manifest_signature: false,
            require_nix_signatures: false,
            allow_unsigned: true,
            ..Default::default()
        },
        small_quota(),
    )
    .await;
    let nar = nar_with_file("data.txt", &b"persistent payload ".repeat(60));
    let path = write_nar_file(&fixture._temp, "data.nar", &nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path,
            &nar,
            Vec::new(),
        ))
        .await
        .unwrap();

    // Pending upload transactions expire and are cleaned.
    let expired = UploadTransaction {
        id: uuid::Uuid::new_v4(),
        namespace: fixture.namespace.clone(),
        store_path: STORE_PATH_BASE.into(),
        nar_hash: None,
        nar_size: 10,
        reserved_bytes: 10,
        state: UploadState::Pending,
        staged_chunks: Vec::new(),
        staged_encodings: Vec::new(),
        actor: None,
        correlation_id: None,
        created_at: from_unix_secs(1_700_000_000),
        expires_at: from_unix_secs(1_700_000_010),
    };
    fixture.index.create_upload(&expired).await.unwrap();
    fixture.clock.set(1_700_000_100);
    let cleaned = fixture.service.cleanup_expired().await.unwrap();
    assert_eq!(cleaned.len(), 1);
    assert!(fixture
        .index
        .list_uploads(&fixture.namespace)
        .await
        .unwrap()
        .is_empty());

    // Export copies metadata and objects.
    let export_dir = fixture._temp.path().join("export");
    let export = fixture
        .service
        .export(CacheExportRequest {
            namespace: fixture.namespace.clone(),
            destination: export_dir.clone(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(export.manifests, 1);
    assert!(export.chunks >= 1);
    assert!(export_dir.join("export.json").is_file());
    assert_eq!(
        std::fs::read_dir(export_dir.join("manifests"))
            .unwrap()
            .count(),
        1
    );
    assert!(
        std::fs::read_dir(export_dir.join("chunks"))
            .unwrap()
            .count()
            >= 1
    );

    // Corrupt one stored chunk object and verify detects it.
    let chunk_files: Vec<PathBuf> = walk_files(&fixture._temp.path().join("cache/chunks"));
    assert!(!chunk_files.is_empty());
    std::fs::write(&chunk_files[0], b"corrupted").unwrap();
    let report = fixture
        .service
        .verify(CacheVerifyRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(!report.ok);
    assert!(!report.issues.is_empty());

    // Index rebuild recovers metadata from intact manifest/chunk objects after
    // a simulated index loss/reset.
    let fresh_nar = nar_with_file("fresh.txt", b"fresh payload for rebuild");
    let fresh_path = write_nar_file(&fixture._temp, "fresh.nar", &fresh_nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-fresh",
            fresh_path,
            &fresh_nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    fixture
        .index
        .rebuild_index(CacheIndexRebuild {
            namespace: fixture.namespace.clone(),
            reset: true,
            manifests: Vec::new(),
            chunks: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(
        fixture
            .index
            .list_manifests(&fixture.namespace)
            .await
            .unwrap()
            .len(),
        0
    );
    let rebuilt = fixture
        .service
        .rebuild_index(CacheRebuildRequest {
            namespace: fixture.namespace.clone(),
            reset: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(rebuilt.manifests_recovered >= 1);
    assert!(rebuilt.chunks_recovered >= 1);

    // Delete one path records a tombstone and removes objects.
    let delete = fixture
        .service
        .delete(CacheDeleteRequest {
            namespace: fixture.namespace.clone(),
            store_paths: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-fresh".into()],
            delete_namespace: false,
            reason: "cleanup".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(delete.manifests_removed, 1);
    assert_eq!(delete.tombstones.len(), 1);
    assert_eq!(
        fixture
            .index
            .list_tombstones(&fixture.namespace)
            .await
            .unwrap()
            .len(),
        1
    );

    // Management tables: conflicts/tombstones/namespace record versions.
    assert!(!fixture
        .service
        .status(&fixture.namespace, None)
        .await
        .unwrap()
        .namespace
        .as_str()
        .is_empty());

    // Namespace deletion removes the record but keeps tombstones.
    let deleted_ns = fixture
        .service
        .delete(CacheDeleteRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            delete_namespace: true,
            reason: "tenant_delete".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(deleted_ns.namespace_deleted);
    assert!(fixture
        .service
        .status(&fixture.namespace, None)
        .await
        .is_err());
    assert!(!fixture
        .index
        .list_tombstones(&fixture.namespace)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(CACHE_INDEX_SCHEMA_VERSION, 2);
}

fn walk_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

#[tokio::test]
async fn storage_permissions_and_index_recovery_and_default_http_off() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    let storage = LocalCacheStorage::open(&cache_dir).unwrap();
    let index_path = temp.path().join("index.redb");
    let index = RedbCacheIndex::open(&index_path).unwrap();
    assert_eq!(index.path(), index_path.as_path());
    drop(index);
    std::fs::write(&index_path, b"not a redb database").unwrap();
    assert!(RedbCacheIndex::open(&index_path).is_err());
    let recreated = RedbCacheIndex::recreate(&index_path).unwrap();
    assert_eq!(recreated.path(), index_path.as_path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let chunks = cache_dir.join("chunks");
        assert!(std::fs::metadata(&chunks).unwrap().permissions().mode() & 0o007 == 0);
        assert_eq!(
            std::fs::metadata(&index_path).unwrap().permissions().mode() & 0o777,
            0o660
        );
    }
    assert!(storage.available_bytes().await.unwrap() > 0);
    // Temporary files are removed on reopen.
    let temp_file = cache_dir.join("tmp/leak.tmp");
    std::fs::write(&temp_file, b"leak").unwrap();
    drop(storage);
    let reopened = LocalCacheStorage::open(&cache_dir).unwrap();
    assert!(!temp_file.exists());
    drop(reopened);

    let fixture = make_fixture(open_trust(), small_quota()).await;
    let nar = nar_with_file("x", &b"x".repeat(300));
    let path = write_nar_file(&fixture._temp, "x.nar", &nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path,
            &nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    let chunk_files = walk_files(&fixture._temp.path().join("cache/chunks"));
    assert!(!chunk_files.is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in &chunk_files {
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o660
            );
        }
    }
    let node_config = nod_domain::node_config::NodeConfig::default();
    assert!(!node_config.cache.enabled);
    assert!(!node_config.cache.http.enabled);
    assert!(node_config.cache.http.listen.is_none());
    assert_eq!(
        compress_bytes(CacheCompression::None, None, b"a").unwrap(),
        b"a"
    );
}

#[tokio::test]
async fn runtime_starts_without_http_listener_by_default() {
    use nod_domain::node_config::NodeConfig;
    use nod_infrastructure::cache::{HttpCacheServerConfig, RuntimeCache};

    let temp = tempfile::tempdir().unwrap();
    let raw = format!(
        "[state]\nroot = \"{}\"\n\n[cache]\nenabled = true\n\n[cache.trust]\nrequire_manifest_signature = false\nrequire_nix_signatures = false\nallow_unsigned = true\n",
        temp.path().display()
    );
    let config = NodeConfig::parse(&raw).unwrap();
    assert!(!config.cache.http.enabled);
    assert!(config.cache.http.listen.is_none());
    assert!(HttpCacheServerConfig::from_node_config(&config).is_err());
    let runtime = RuntimeCache::start(&config, None, None, None, None, None)
        .await
        .unwrap();
    assert!(runtime.http_addr().is_none());
    runtime.shutdown().await;
}

#[tokio::test]
async fn concurrent_variant_and_push_requests_preserve_consistency() {
    let fixture = make_fixture(open_trust(), small_quota()).await;
    let nar = nar_with_file("concurrent.txt", &b"concurrent payload ".repeat(80));
    let path = write_nar_file(&fixture._temp, "concurrent.nar", &nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path.clone(),
            &nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    let store_hash = store_path_hash(STORE_PATH).unwrap().to_string();
    let service = fixture.service.clone();
    let namespace = fixture.namespace.clone();
    let hash_a = store_hash.clone();
    let hash_b = store_hash;
    let ns_a = namespace.clone();
    let ns_b = namespace.clone();
    let context_a = CacheOperationContext::default();
    let context_b = CacheOperationContext::default();
    let (first, second) = tokio::join!(
        service.resolve_narinfo(&ns_a, &hash_a, None, &context_a),
        service.resolve_narinfo(&ns_b, &hash_b, None, &context_b)
    );
    let first = first.unwrap().unwrap().1;
    let second = second.unwrap().unwrap().1;
    assert_eq!(first.file_hash, second.file_hash);
    assert_eq!(first.url, second.url);
    let variants = fixture
        .index
        .list_variants(&fixture.namespace)
        .await
        .unwrap();
    assert_eq!(variants.len(), 1);

    // Two concurrent pushes of the same new path serialize: one commits and
    // one replays idempotently.
    let second_nar = nar_with_file("other.txt", b"second concurrent payload");
    let second_path = write_nar_file(&fixture._temp, "second.nar", &second_nar).await;
    let service_a = fixture.service.clone();
    let service_b = fixture.service.clone();
    let ns_a = namespace.clone();
    let ns_b = namespace;
    let req_a = push_request(
        &ns_a,
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-second",
        second_path.clone(),
        &second_nar,
        Vec::new(),
    );
    let req_b = push_request(
        &ns_b,
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-second",
        second_path,
        &second_nar,
        Vec::new(),
    );
    let (a, b) = tokio::join!(service_a.push_nar(req_a), service_b.push_nar(req_b));
    let a = a.unwrap();
    let b = b.unwrap();
    assert!(
        a.idempotent ^ b.idempotent,
        "one push must commit and one replay idempotently"
    );
    let report = fixture
        .service
        .verify(CacheVerifyRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(report.ok, "{:?}", report.issues);
}
#[tokio::test]
async fn scrub_and_repair_quarantine_corrupt_chunks_and_mark_paths_unavailable() {
    let fixture = make_fixture(
        CacheTrustPolicy {
            require_manifest_signature: false,
            require_nix_signatures: false,
            allow_unsigned: true,
            ..Default::default()
        },
        small_quota(),
    )
    .await;
    let nar = nar_with_file("data.txt", &b"scrub payload ".repeat(128));
    let path = write_nar_file(&fixture._temp, "scrub.nar", &nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path,
            &nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    let (_, variant) = fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            STORE_HASH,
            None,
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let variant_path = fixture
        .storage
        .variant_local_path(&fixture.namespace, &variant)
        .unwrap();
    assert!(variant_path.is_file());

    let clean = fixture
        .service
        .scrub(CacheScrubRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(clean.ok, "{:?}", clean.issues);
    assert_eq!(clean.manifests_checked, 1);
    assert!(clean.chunks_checked >= 1);

    // Corrupt one chunk encoding object.
    let chunk_files: Vec<PathBuf> = walk_files(&fixture._temp.path().join("cache/chunks"));
    assert!(!chunk_files.is_empty());
    std::fs::write(&chunk_files[0], b"corrupted scrub chunk").unwrap();
    let scrub = fixture
        .service
        .scrub(CacheScrubRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(!scrub.ok);
    assert!(scrub
        .issues
        .iter()
        .any(|issue| issue.store_path.as_deref() == Some(STORE_PATH)));
    assert!(scrub
        .issues
        .iter()
        .any(|issue| issue.kind == "chunk_verify" || issue.kind == "corrupt_nar"));

    // Dry-run computes the plan without mutating anything.
    let dry = fixture
        .service
        .repair(CacheRepairRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            dry_run: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.unavailable_paths, vec![STORE_PATH.to_string()]);
    assert!(dry.quarantined_objects >= 1);
    assert!(chunk_files[0].is_file());
    assert!(fixture
        .index
        .get_store_path(&fixture.namespace, STORE_PATH)
        .await
        .unwrap()
        .is_some());

    // Executed repair quarantines the corrupt object and marks the path
    // unavailable with a tombstone; subsequent scrub is clean and no stale
    // metadata is served.
    let repaired = fixture
        .service
        .repair(CacheRepairRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            dry_run: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(repaired.ok, "{:?}", repaired.issues);
    assert_eq!(repaired.unavailable_paths, vec![STORE_PATH.to_string()]);
    assert!(repaired.quarantined_objects >= 1, "{repaired:?}");
    assert!(repaired.bytes_reclaimed > 0);
    assert!(!chunk_files[0].is_file());
    assert!(fixture
        .index
        .get_store_path(&fixture.namespace, STORE_PATH)
        .await
        .unwrap()
        .is_none());
    let tombstones = fixture
        .index
        .list_tombstones(&fixture.namespace)
        .await
        .unwrap();
    assert!(tombstones.iter().any(
        |tombstone| tombstone.store_path.as_deref() == Some(STORE_PATH)
            && tombstone.reason == "scrub_repair"
    ));
    let after = fixture
        .service
        .scrub(CacheScrubRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(after.ok, "{:?}", after.issues);
    let usage = fixture.usage.0.lock().unwrap().clone();
    assert!(usage
        .iter()
        .any(|event| event.operation == CacheUsageOperation::Scrub));
    assert!(usage
        .iter()
        .any(|event| event.operation == CacheUsageOperation::Repair));
    let metrics = fixture.index.metrics(&fixture.namespace).await.unwrap();
    assert!(metrics.scrub_runs >= 3);
    assert!(metrics.scrub_issues >= 1);
    assert!(metrics.scrub_repairs >= 1);
    assert!(metrics.scrub_quarantined >= 1);
}

#[tokio::test]
async fn scrub_repair_rewrites_missing_manifest_removes_bad_variant_and_orphans() {
    let fixture = make_fixture(
        CacheTrustPolicy {
            require_manifest_signature: false,
            require_nix_signatures: false,
            allow_unsigned: true,
            ..Default::default()
        },
        small_quota(),
    )
    .await;
    let nar = nar_with_file("data.txt", &b"repair payload ".repeat(96));
    let path = write_nar_file(&fixture._temp, "repair.nar", &nar).await;
    fixture
        .service
        .push_nar(push_request(
            &fixture.namespace,
            STORE_PATH,
            path,
            &nar,
            Vec::new(),
        ))
        .await
        .unwrap();
    let (_, variant) = fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            STORE_HASH,
            None,
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();

    // Delete the manifest object while the index still knows it.
    let manifest_files: Vec<PathBuf> = walk_files(&fixture._temp.path().join("cache/manifests"));
    assert_eq!(manifest_files.len(), 1);
    std::fs::remove_file(&manifest_files[0]).unwrap();
    // Add one orphan manifest object and one orphan chunk object.
    let orphan_manifest_bytes = b"{\"orphan\":true}".to_vec();
    let orphan_hash = nod_domain::artifact::ArtifactHash::of_bytes(&orphan_manifest_bytes);
    fixture
        .storage
        .put_manifest_object(&fixture.namespace, &orphan_hash, &orphan_manifest_bytes)
        .await
        .unwrap();
    let orphan_chunk = b"orphan chunk bytes".to_vec();
    let orphan_encoding = ChunkEncoding {
        codec: CacheCompression::None,
        level: None,
        encoded_hash: nod_domain::artifact::ArtifactHash::of_bytes(&orphan_chunk),
        raw_len: orphan_chunk.len() as u64,
        encoded_len: orphan_chunk.len() as u64,
    };
    fixture
        .storage
        .put_encoded_chunk(
            &fixture.namespace,
            ChunkPoolMode::Isolated,
            &orphan_encoding,
            &orphan_chunk,
        )
        .await
        .unwrap();

    // Corrupt the cached variant object.
    let variant_path = fixture
        .storage
        .variant_local_path(&fixture.namespace, &variant)
        .unwrap();
    std::fs::write(&variant_path, b"broken variant").unwrap();

    let scrub = fixture
        .service
        .scrub(CacheScrubRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(!scrub.ok);
    assert!(scrub.orphan_manifest_objects >= 1, "{scrub:?}");
    assert!(scrub.orphan_chunk_objects >= 1, "{scrub:?}");
    assert!(scrub
        .issues
        .iter()
        .any(|issue| issue.kind == "bad_manifest_object"));
    assert!(scrub.issues.iter().any(|issue| issue.kind == "bad_variant"));

    let dry = fixture
        .service
        .repair(CacheRepairRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            dry_run: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(dry.repaired_manifests, 1, "{dry:?}");
    assert_eq!(dry.removed_variants, 1, "{dry:?}");
    assert!(dry.unavailable_paths.is_empty(), "{dry:?}");
    assert!(!manifest_files[0].is_file());
    assert!(variant_path.is_file());

    let repaired = fixture
        .service
        .repair(CacheRepairRequest {
            namespace: fixture.namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            dry_run: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(repaired.ok, "{repaired:?}");
    assert_eq!(repaired.repaired_manifests, 1, "{repaired:?}");
    assert_eq!(repaired.removed_variants, 1, "{repaired:?}");
    assert!(repaired.unavailable_paths.is_empty(), "{repaired:?}");
    assert!(repaired.deleted_objects >= 2, "{repaired:?}");
    assert!(manifest_files[0].is_file());
    assert!(!variant_path.is_file());
    assert!(!fixture
        .storage
        .has_encoded_chunk(
            &fixture.namespace,
            ChunkPoolMode::Isolated,
            &orphan_encoding,
        )
        .await
        .unwrap());
    assert!(!fixture
        .storage
        .list_manifest_objects(&fixture.namespace)
        .await
        .unwrap()
        .contains(&orphan_hash));
    // Index entry for the removed variant is gone and the variant regenerates.
    assert!(fixture
        .index
        .list_variants(&fixture.namespace)
        .await
        .unwrap()
        .is_empty());
    let (_, regenerated) = fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            STORE_HASH,
            None,
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(fixture
        .storage
        .variant_local_path(&fixture.namespace, &regenerated)
        .unwrap()
        .is_file());
    assert!(
        fixture
            .service
            .scrub(CacheScrubRequest {
                namespace: fixture.namespace.clone(),
                store_paths: Vec::new(),
                verify_variants: true,
                context: CacheOperationContext::default(),
            })
            .await
            .unwrap()
            .ok
    );
}
