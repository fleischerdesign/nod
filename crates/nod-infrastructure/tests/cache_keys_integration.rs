//! Integration tests for cache signing-key lifecycle rotation overlap,
//! retirement, revocation fail-closed behavior, persistence and non-leakage.

use std::path::PathBuf;
use std::sync::Arc;

use nod_application::cache::{
    CacheKeyRetireRequest, CacheKeyRevokeRequest, CacheKeyRotateRequest, CacheOperationContext,
    CachePushRequest, CacheService, CacheServiceOptions,
};
use nod_domain::cache::config::CacheSigningConfig;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::{
    parse_nix_signing_key, store_path_fingerprint, verify_nix_fingerprint, NixSha256,
};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::cache::{
    CacheKeyStatePort, CacheNixSignerPort, CachePorts, CacheUsageSinkPort, SystemCacheClock,
};
use nod_domain::time::from_unix_secs;
use nod_infrastructure::cache::{
    FileCacheKeyStateStore, FileCacheSigner, LocalCacheStorage, RedbCacheIndex,
};

const OLD_SECRET: &str = "key-old-1:FvZFoiQPxyKjyA5U9gTDgosHmvEIo31Okz9uhkLlTUKdSARj9O324secsoI0M1JWSEZfwQit/NC635O7ICSU7g==";
const NEW_SECRET: &str = "key-new-2:9qQychXZlPVzBAOc8lfCVSF+FoLOZeISWDmWpH5Wv5dIxgq2Ij86jqTdtaom3rtpG7SiySZ9xPkdqL91go8l5g==";
const EXTERNAL_SECRET: &str = "key-external-3:SZvAYJXLAISh6IIB9BNDTMRpdsZ32QQ1Jr+f18S9u/Cw65uzVEIWIljIsBaOmp01KyebKVPJTawSG6TLR32WWA==";

struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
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
    out.extend(token(data));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out
}

fn write_key(path: &PathBuf, raw: &str) {
    std::fs::write(path, raw).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

struct KeyFixture {
    _temp: tempfile::TempDir,
    store: Arc<FileCacheKeyStateStore>,
    service: CacheService,
    namespace: CacheNamespace,
}

async fn fixture(signing_config: CacheSigningConfig, trust: CacheTrustPolicy) -> KeyFixture {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let old_path = temp.path().join("old.key");
    let new_path = temp.path().join("new.key");
    write_key(&old_path, OLD_SECRET);
    write_key(&new_path, NEW_SECRET);
    let signer = FileCacheSigner::from_paths(&[old_path, new_path]).unwrap();
    let store = Arc::new(FileCacheKeyStateStore::new(cache_dir.join("keys")));
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage,
        nix_export: None,
        signer: Some(signer.clone() as Arc<dyn CacheNixSignerPort>),
        key_state: Some(store.clone() as Arc<dyn CacheKeyStatePort>),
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
        .with_signing_config(signing_config)
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([7; 32])));
    let namespace = CacheNamespace::default();
    let record = CacheNamespaceRecord {
        namespace: namespace.clone(),
        chunk_pool: ChunkPoolMode::Isolated,
        quota: CacheQuota {
            max_bytes: 10 * 1024 * 1024,
            max_manifests: 1000,
            max_chunks: 10_000,
            max_pins: 100,
        },
        trust,
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    };
    service
        .configure_namespace(record, &CacheOperationContext::default())
        .await
        .unwrap();
    service.initialize_key_state(&namespace).await.unwrap();
    KeyFixture {
        _temp: temp,
        store,
        service,
        namespace,
    }
}

fn open_trust() -> CacheTrustPolicy {
    CacheTrustPolicy {
        require_manifest_signature: true,
        require_nix_signatures: false,
        allow_unsigned: true,
        ..Default::default()
    }
}

async fn push_fixture(
    service: &CacheService,
    namespace: &CacheNamespace,
    temp: &tempfile::TempDir,
    store_path: &str,
    content: &[u8],
    sigs: Vec<String>,
) {
    let nar = nar_with_file("data.txt", content);
    let path = temp
        .path()
        .join(format!("{}.nar", store_path.rsplit('-').next().unwrap()));
    tokio::fs::write(&path, &nar).await.unwrap();
    let request = CachePushRequest {
        namespace: namespace.clone(),
        store_path: store_path.to_string(),
        nar_path: path,
        source_compression: CacheCompression::None,
        source_file_hash: None,
        source_file_size: Some(nar.len() as u64),
        expected_nar_hash: Some(NixSha256::of_bytes(&nar)),
        expected_nar_size: Some(nar.len() as u64),
        references: Vec::new(),
        deriver: None,
        ca: None,
        sigs,
        provenance: StorePathProvenance::default(),
        context: CacheOperationContext::default(),
    };
    service.push_nar(request).await.unwrap();
}

fn sig_names(sigs: &[String]) -> Vec<String> {
    let mut names: Vec<String> = sigs
        .iter()
        .filter_map(|sig| sig.split_once(':').map(|(name, _)| name.to_string()))
        .collect();
    names.sort();
    names.dedup();
    names
}

fn public_names(signer: &FileCacheSigner) -> Vec<String> {
    let mut names: Vec<String> = signer
        .public_keys()
        .into_iter()
        .filter_map(|key| key.split_once(':').map(|(name, _)| name.to_string()))
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn rotation_overlap_retire_and_persistent_reload() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let old_path = temp.path().join("old.key");
    let new_path = temp.path().join("new.key");
    write_key(&old_path, OLD_SECRET);
    write_key(&new_path, NEW_SECRET);
    let signer = FileCacheSigner::from_paths(&[old_path, new_path]).unwrap();
    let store = Arc::new(FileCacheKeyStateStore::new(cache_dir.join("keys")));
    let make_service = |signing: CacheSigningConfig| -> CacheService {
        let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
        let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
        let ports = CachePorts {
            index,
            storage: storage.clone(),
            data: storage,
            nix_export: None,
            signer: Some(signer.clone() as Arc<dyn CacheNixSignerPort>),
            key_state: Some(store.clone() as Arc<dyn CacheKeyStatePort>),
            clock: Arc::new(SystemCacheClock),
            usage: Arc::new(NoUsage),
            trust_source: None,
            peer_discovery: None,
        };
        CacheService::new(
            ports,
            CacheServiceOptions {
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
            },
        )
        .with_signing_config(signing)
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([7; 32])))
    };
    let namespace = CacheNamespace::default();
    let signing = CacheSigningConfig {
        primary_key: Some("key-old-1".into()),
        overlap_keys: Vec::new(),
    };
    let service = make_service(signing.clone());
    service
        .configure_namespace(
            CacheNamespaceRecord {
                namespace: namespace.clone(),
                chunk_pool: ChunkPoolMode::Isolated,
                quota: CacheQuota {
                    max_bytes: 10 * 1024 * 1024,
                    max_manifests: 1000,
                    max_chunks: 10_000,
                    max_pins: 100,
                },
                trust: open_trust(),
                default_compression: CacheCompression::Zstd,
                compression_level: Some(3),
                created_at: from_unix_secs(1_700_000_000),
            },
            &CacheOperationContext::default(),
        )
        .await
        .unwrap();
    let initial = service.initialize_key_state(&namespace).await.unwrap();
    assert_eq!(initial.primary_key.as_deref(), Some("key-old-1"));
    assert_eq!(initial.active_keys, vec!["key-old-1"]);
    assert_eq!(initial.keys.len(), 2);
    assert!(!format!("{initial:?}").contains("FvZFoi"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let state_path = cache_dir.join("keys/default.json");
        assert_eq!(
            std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
            0o660
        );
    }
    let path_a = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-old";
    push_fixture(
        &service,
        &namespace,
        &temp,
        path_a,
        b"old-key payload",
        Vec::new(),
    )
    .await;
    let hash = nod_domain::cache::nix::store_path_hash(path_a).unwrap();
    let (info, _) = service
        .resolve_narinfo(&namespace, hash, None, &CacheOperationContext::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sig_names(&info.sigs), vec!["key-old-1"]);
    let fingerprint = info.fingerprint().unwrap();
    assert!(verify_nix_fingerprint(&fingerprint, &info.sigs, &signer.public_keys()).unwrap());

    // Rotation waits/overlaps: both old and new sign, new primary first.
    let rotated = service
        .rotate_key(CacheKeyRotateRequest {
            namespace: namespace.clone(),
            new_key: "key-new-2".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(rotated.primary_key.as_deref(), Some("key-new-2"));
    assert_eq!(rotated.active_keys, vec!["key-new-2", "key-old-1"]);
    let (info, _) = service
        .resolve_narinfo(&namespace, hash, None, &CacheOperationContext::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sig_names(&info.sigs), vec!["key-new-2", "key-old-1"]);
    let old_public = signer
        .public_keys()
        .into_iter()
        .find(|key| key.starts_with("key-old-1:"))
        .unwrap();
    let new_public = signer
        .public_keys()
        .into_iter()
        .find(|key| key.starts_with("key-new-2:"))
        .unwrap();
    assert!(
        verify_nix_fingerprint(&fingerprint, &info.sigs, std::slice::from_ref(&old_public))
            .unwrap()
    );
    assert!(
        verify_nix_fingerprint(&fingerprint, &info.sigs, std::slice::from_ref(&new_public))
            .unwrap()
    );

    // Simulated process restart reloads persisted lifecycle state.
    drop(service);
    let restarted = make_service(signing);
    restarted.initialize_key_state(&namespace).await.unwrap();
    let (info, _) = restarted
        .resolve_narinfo(&namespace, hash, None, &CacheOperationContext::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sig_names(&info.sigs), vec!["key-new-2", "key-old-1"]);

    let retired = restarted
        .retire_key(CacheKeyRetireRequest {
            namespace: namespace.clone(),
            key: "key-old-1".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(retired.primary_key.as_deref(), Some("key-new-2"));
    assert_eq!(retired.active_keys, vec!["key-new-2"]);
    assert_eq!(retired.retired_keys, vec!["key-old-1"]);
    let (info, _) = restarted
        .resolve_narinfo(&namespace, hash, None, &CacheOperationContext::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sig_names(&info.sigs), vec!["key-new-2"]);
    let fingerprint = info.fingerprint().unwrap();
    assert!(
        !verify_nix_fingerprint(&fingerprint, &info.sigs, std::slice::from_ref(&old_public))
            .unwrap()
    );
    assert!(
        verify_nix_fingerprint(&fingerprint, &info.sigs, std::slice::from_ref(&new_public))
            .unwrap()
    );

    // Retiring the primary and rotating to unknown/revoked keys are typed errors.
    let error = restarted
        .retire_key(CacheKeyRetireRequest {
            namespace: namespace.clone(),
            key: "key-new-2".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code == "cache.keys.primary"));
    let error = restarted
        .rotate_key(CacheKeyRotateRequest {
            namespace: namespace.clone(),
            new_key: "missing".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code == "cache.keys.unknown"));
    let error = restarted
        .rotate_key(CacheKeyRotateRequest {
            namespace: namespace.clone(),
            new_key: "key-old-1".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code == "cache.keys.retired"));
    let _ = public_names(&signer);
}

#[tokio::test]
async fn revocation_rejects_stored_and_incoming_signatures_fail_closed() {
    let external = parse_nix_signing_key(EXTERNAL_SECRET).unwrap();
    let trust = CacheTrustPolicy {
        trusted_nix_keys: vec![external.public_key()],
        trusted_builders: Vec::new(),
        require_manifest_signature: true,
        require_nix_signatures: true,
        allow_unsigned: false,
        conflict_policy: ConflictPolicy::Reject,
        proof_of_possession: ProofOfPossessionPolicy::RequireOnDuplicate,
        require_closure_complete: true,
    };
    let fixture = fixture(
        CacheSigningConfig {
            primary_key: Some("key-old-1".into()),
            overlap_keys: Vec::new(),
        },
        trust,
    )
    .await;
    let path = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-signed";
    let nar = nar_with_file("data.txt", b"externally signed");
    let nar_hash = NixSha256::of_bytes(&nar);
    let fingerprint = store_path_fingerprint(path, nar_hash, nar.len() as u64, &[]).unwrap();
    let signature = external.sign_fingerprint(&fingerprint);
    push_fixture(
        &fixture.service,
        &fixture.namespace,
        &fixture._temp,
        path,
        b"externally signed",
        vec![signature.clone()],
    )
    .await;
    let hash = nod_domain::cache::nix::store_path_hash(path).unwrap();
    fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            hash,
            None,
            &CacheOperationContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let revoked = fixture
        .service
        .revoke_key(CacheKeyRevokeRequest {
            namespace: fixture.namespace.clone(),
            key_name: "key-external-3".into(),
            public_key: Some(external.public_key()),
            reason: "compromised".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(revoked.revoked_keys.len(), 1);
    assert_eq!(revoked.revoked_keys[0].key_name, "key-external-3");
    assert!(!format!("{revoked:?}").contains("SZvAYJ"));
    // Stored path is now rejected at serve/read time.
    let error = fixture
        .service
        .resolve_narinfo(
            &fixture.namespace,
            hash,
            None,
            &CacheOperationContext::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code.contains("trust")));
    let error = fixture
        .service
        .lookup_manifest(&fixture.namespace, path)
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code.contains("trust")));
    // New incoming signed content is rejected fail-closed.
    let path2 = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-signed2";
    let nar2 = nar_with_file("data.txt", b"externally signed second");
    let nar2_hash = NixSha256::of_bytes(&nar2);
    let fingerprint2 = store_path_fingerprint(path2, nar2_hash, nar2.len() as u64, &[]).unwrap();
    let nar_path = fixture._temp.path().join("second.nar");
    tokio::fs::write(&nar_path, &nar2).await.unwrap();
    let error = fixture
        .service
        .push_nar(CachePushRequest {
            namespace: fixture.namespace.clone(),
            store_path: path2.to_string(),
            nar_path,
            source_compression: CacheCompression::None,
            source_file_hash: None,
            source_file_size: Some(nar2.len() as u64),
            expected_nar_hash: Some(nar2_hash),
            expected_nar_size: Some(nar2.len() as u64),
            references: Vec::new(),
            deriver: None,
            ca: None,
            sigs: vec![external.sign_fingerprint(&fingerprint2)],
            provenance: StorePathProvenance::default(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code.contains("trust")));
    // Corrupt key-state file fails closed.
    std::fs::write(
        fixture._temp.path().join("cache/keys/default.json"),
        b"not json",
    )
    .unwrap();
    assert!(fixture.store.load(&fixture.namespace).is_err());
}
