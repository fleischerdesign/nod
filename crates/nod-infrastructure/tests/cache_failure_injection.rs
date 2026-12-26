//! Deterministic failure-injection and crash-consistency tests for the cache
//! storage transaction boundaries: chunk/manifest writes, abort cleanup,
//! quota/disk preflight, commit-before-delete GC with object deletion failure,
//! pending upload crash recovery, corrupt/truncated inputs and key-state save
//! failure. No real process kills or external services are required.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use nod_application::cache::{
    CacheGcRequest, CacheKeyRotateRequest, CacheOperationContext, CachePushRequest,
    CacheRepairRequest, CacheScrubRequest, CacheService, CacheServiceOptions,
};
use nod_domain::artifact::ArtifactHash;
use nod_domain::cache::config::CacheSigningConfig;
use nod_domain::cache::keys::CacheKeyState;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::NixSha256;
use nod_domain::cache::scrub::CacheRepairReport;
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::cache::{
    CacheClockPort, CacheDataPort, CacheIndexPort, CacheKeyStatePort, CacheNixSignerPort,
    CachePorts, CacheStoragePort, CacheUsageSinkPort,
};
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_infrastructure::cache::object_backend::{
    CacheObjectBackend, LocalObjectBackend, ObjectMeta, ObjectPutOutcome,
};
use nod_infrastructure::cache::{
    FileCacheKeyStateStore, FileCacheSigner, LocalCacheStorage, RedbCacheIndex,
};

const STORE_PATH: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-failure";
const OLD_SECRET: &str = "key-old-1:FvZFoiQPxyKjyA5U9gTDgosHmvEIo31Okz9uhkLlTUKdSARj9O324secsoI0M1JWSEZfwQit/NC635O7ICSU7g==";
const NEW_SECRET: &str = "key-new-2:9qQychXZlPVzBAOc8lfCVSF+FoLOZeISWDmWpH5Wv5dIxgq2Ij86jqTdtaom3rtpG7SiySZ9xPkdqL91go8l5g==";

struct FakeClock(AtomicI64);

impl FakeClock {
    fn new(secs: i64) -> Self {
        Self(AtomicI64::new(secs))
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
    out.extend(token(data));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out.extend(token(b")"));
    out
}

fn open_trust() -> CacheTrustPolicy {
    CacheTrustPolicy {
        require_manifest_signature: false,
        require_nix_signatures: false,
        allow_unsigned: true,
        require_closure_complete: true,
        ..Default::default()
    }
}

fn options() -> CacheServiceOptions {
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
    }
}

fn namespace_record(namespace: CacheNamespace) -> CacheNamespaceRecord {
    CacheNamespaceRecord {
        namespace,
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
    }
}

#[derive(Debug, Default)]
struct FaultControl {
    fail_put_prefix: Mutex<Option<(String, usize)>>,
    fail_delete_prefix: Mutex<Option<String>>,
    put_calls: AtomicUsize,
    delete_calls: AtomicUsize,
}

#[derive(Debug)]
struct FaultyBackend {
    inner: LocalObjectBackend,
    control: Arc<FaultControl>,
}

impl FaultyBackend {
    fn new(root: &Path) -> (Self, Arc<FaultControl>) {
        let control = Arc::new(FaultControl::default());
        (
            Self {
                inner: LocalObjectBackend::new(root),
                control: control.clone(),
            },
            control,
        )
    }

    fn maybe_fail_put(&self, key: &str) -> Result<(), NodError> {
        let mut guard = self.control.fail_put_prefix.lock().unwrap();
        let Some((prefix, skip)) = guard.as_mut() else {
            return Ok(());
        };
        if !key.starts_with(prefix.as_str()) {
            return Ok(());
        }
        if *skip > 0 {
            *skip -= 1;
            return Ok(());
        }
        Err(NodError::artifact(
            "injected.put_failed",
            format!("injected object write failure for key class {prefix}"),
        ))
    }
}

#[async_trait]
impl CacheObjectBackend for FaultyBackend {
    async fn put_bytes(&self, key: &str, bytes: &[u8]) -> Result<ObjectPutOutcome, NodError> {
        self.control.put_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail_put(key)?;
        self.inner.put_bytes(key, bytes).await
    }

    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        size: u64,
    ) -> Result<ObjectPutOutcome, NodError> {
        self.control.put_calls.fetch_add(1, Ordering::SeqCst);
        self.maybe_fail_put(key)?;
        self.inner.put_file(key, path, size).await
    }

    async fn get_bytes(&self, key: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, NodError> {
        self.inner.get_bytes(key, max_bytes).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, NodError> {
        self.inner.get_range(key, offset, len).await
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>, NodError> {
        self.inner.head(key).await
    }

    async fn hash_object(&self, key: &str) -> Result<Option<(NixSha256, u64)>, NodError> {
        self.inner.hash_object(key).await
    }

    async fn delete(&self, key: &str) -> Result<bool, NodError> {
        self.control.delete_calls.fetch_add(1, Ordering::SeqCst);
        let fail = self
            .control
            .fail_delete_prefix
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|prefix| key.starts_with(prefix.as_str()));
        if fail {
            return Err(NodError::artifact(
                "injected.delete_failed",
                "injected object delete failure",
            ));
        }
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, NodError> {
        self.inner.list(prefix).await
    }

    fn local_path(&self, key: &str) -> Option<PathBuf> {
        self.inner.local_path(key)
    }
}

struct LowDiskStorage {
    inner: Arc<LocalCacheStorage>,
    free: u64,
}

#[async_trait]
impl CacheStoragePort for LowDiskStorage {
    async fn put_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        data: &[u8],
    ) -> Result<bool, NodError> {
        self.inner
            .put_encoded_chunk(namespace, pool, encoding, data)
            .await
    }

    async fn get_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        self.inner
            .get_encoded_chunk(namespace, pool, encoding, max_bytes)
            .await
    }

    async fn has_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
    ) -> Result<bool, NodError> {
        self.inner
            .has_encoded_chunk(namespace, pool, encoding)
            .await
    }

    async fn remove_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
    ) -> Result<bool, NodError> {
        self.inner
            .remove_encoded_chunk(namespace, pool, encoding)
            .await
    }

    async fn put_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        bytes: &[u8],
    ) -> Result<(), NodError> {
        self.inner
            .put_manifest_object(namespace, manifest_hash, bytes)
            .await
    }

    async fn get_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        self.inner
            .get_manifest_object(namespace, manifest_hash, max_bytes)
            .await
    }

    async fn remove_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
    ) -> Result<bool, NodError> {
        self.inner
            .remove_manifest_object(namespace, manifest_hash)
            .await
    }

    fn variant_local_path(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
    ) -> Option<PathBuf> {
        self.inner.variant_local_path(namespace, variant)
    }

    async fn variant_size(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
    ) -> Result<Option<u64>, NodError> {
        self.inner.variant_size(namespace, variant).await
    }

    async fn read_variant_range(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, NodError> {
        self.inner
            .read_variant_range(namespace, variant, offset, len)
            .await
    }

    async fn list_manifest_objects(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<ArtifactHash>, NodError> {
        self.inner.list_manifest_objects(namespace).await
    }

    async fn scan_chunks(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        limits: &CacheLimits,
    ) -> Result<Vec<ChunkRecord>, NodError> {
        self.inner.scan_chunks(namespace, pool, limits).await
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        Ok(self.free)
    }

    async fn read_temp_range(
        &self,
        path: &Path,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, NodError> {
        self.inner.read_temp_range(path, offset, len).await
    }

    async fn write_temp_range(
        &self,
        path: &Path,
        offset: u64,
        data: &[u8],
    ) -> Result<(), NodError> {
        self.inner.write_temp_range(path, offset, data).await
    }

    async fn cleanup_tmp(&self) -> Result<(), NodError> {
        self.inner.cleanup_tmp().await
    }

    async fn create_temp_file(&self, prefix: &str) -> Result<PathBuf, NodError> {
        self.inner.create_temp_file(prefix).await
    }

    async fn remove_temp_file(&self, path: &Path) -> Result<(), NodError> {
        self.inner.remove_temp_file(path).await
    }
}

struct FailSaveKeyState {
    inner: FileCacheKeyStateStore,
    fail_save: Arc<AtomicBool>,
}

impl CacheKeyStatePort for FailSaveKeyState {
    fn load(&self, namespace: &CacheNamespace) -> Result<Option<CacheKeyState>, NodError> {
        self.inner.load(namespace)
    }

    fn save(&self, namespace: &CacheNamespace, state: &CacheKeyState) -> Result<(), NodError> {
        if self.fail_save.load(Ordering::SeqCst) {
            return Err(NodError::artifact(
                "injected.key_state_save",
                "injected key lifecycle state save failure",
            ));
        }
        self.inner.save(namespace, state)
    }
}

fn push_request(
    namespace: &CacheNamespace,
    path: &str,
    nar_path: PathBuf,
    nar: &[u8],
) -> CachePushRequest {
    CachePushRequest {
        namespace: namespace.clone(),
        store_path: path.to_string(),
        nar_path,
        source_compression: CacheCompression::None,
        source_file_hash: None,
        source_file_size: Some(nar.len() as u64),
        expected_nar_hash: Some(NixSha256::of_bytes(nar)),
        expected_nar_size: Some(nar.len() as u64),
        references: Vec::new(),
        deriver: None,
        ca: None,
        sigs: Vec::new(),
        provenance: StorePathProvenance::default(),
        context: CacheOperationContext::default(),
    }
}

async fn make_service(
    storage: Arc<LocalCacheStorage>,
    index: Arc<RedbCacheIndex>,
    clock: Arc<FakeClock>,
    namespace: &CacheNamespace,
    override_storage: Option<Arc<dyn CacheStoragePort>>,
) -> CacheService {
    let storage_port: Arc<dyn CacheStoragePort> =
        override_storage.unwrap_or_else(|| storage.clone());
    let ports = CachePorts {
        index: index.clone(),
        storage: storage_port,
        data: storage,
        nix_export: None,
        signer: None,
        key_state: None,
        clock,
        usage: Arc::new(RecordingUsage::default()),
        trust_source: None,
        peer_discovery: None,
    };
    let service = CacheService::new(ports, options())
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([41; 32])));
    service
        .configure_namespace(
            namespace_record(namespace.clone()),
            &CacheOperationContext::default(),
        )
        .await
        .unwrap();
    service
}

#[tokio::test]
async fn object_write_failures_abort_uploads_and_leave_no_orphan_metadata_or_chunks() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let (backend, control) = FaultyBackend::new(&cache_dir);
    let storage =
        Arc::new(LocalCacheStorage::open_with_backend(&cache_dir, Arc::new(backend)).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let clock = Arc::new(FakeClock::new(1_700_000_000));
    let namespace = CacheNamespace::default();
    let service = make_service(storage.clone(), index.clone(), clock, &namespace, None).await;
    let nar = nar_with_file("data.txt", &b"failure injection payload ".repeat(80));
    let nar_path = temp.path().join("failure.nar");
    std::fs::write(&nar_path, &nar).unwrap();

    // Fail the first chunk write: ingest fails before manifest/upload commit
    // and no partial chunk remains.
    *control.fail_put_prefix.lock().unwrap() = Some(("chunks/".into(), 0));
    let error = service
        .push_nar(push_request(&namespace, STORE_PATH, nar_path.clone(), &nar))
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "injected.put_failed");
    assert_index_empty(&index, &namespace).await;
    assert!(storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .list_manifest_objects(&namespace)
        .await
        .unwrap()
        .is_empty());

    // Fail the second chunk write after one chunk was created: cleanup removes
    // the already-written chunk.
    *control.fail_put_prefix.lock().unwrap() = Some(("chunks/".into(), 1));
    let error = service
        .push_nar(push_request(&namespace, STORE_PATH, nar_path.clone(), &nar))
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "injected.put_failed");
    assert!(storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());
    assert_index_empty(&index, &namespace).await;

    // Fail manifest object write after all chunks were created: abort removes
    // the chunks and the upload transaction.
    *control.fail_put_prefix.lock().unwrap() = Some(("manifests/".into(), 0));
    let error = service
        .push_nar(push_request(&namespace, STORE_PATH, nar_path.clone(), &nar))
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "injected.put_failed");
    assert_index_empty(&index, &namespace).await;
    assert!(storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .list_manifest_objects(&namespace)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(storage.cleanup_tmp().await.unwrap(), ());

    // Clear the fault: the same push succeeds idempotently.
    *control.fail_put_prefix.lock().unwrap() = None;
    let outcome = service
        .push_nar(push_request(&namespace, STORE_PATH, nar_path.clone(), &nar))
        .await
        .unwrap();
    assert_eq!(outcome.store_path, STORE_PATH);
    assert!(
        service
            .scrub(CacheScrubRequest {
                namespace: namespace.clone(),
                store_paths: Vec::new(),
                verify_variants: true,
                context: CacheOperationContext::default(),
            })
            .await
            .unwrap()
            .ok
    );
}

fn error_code(error: &NodError) -> &str {
    match error {
        NodError::Artifact { code, .. } => code.as_str(),
        _ => "",
    }
}

async fn assert_index_empty(index: &RedbCacheIndex, namespace: &CacheNamespace) {
    assert!(index.list_manifests(namespace).await.unwrap().is_empty());
    assert!(index.list_chunks(namespace).await.unwrap().is_empty());
    assert!(index.list_uploads(namespace).await.unwrap().is_empty());
    assert!(index
        .get_store_path(namespace, STORE_PATH)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn gc_commit_before_delete_failure_keeps_metadata_committed_and_repair_cleans_orphans() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let (backend, control) = FaultyBackend::new(&cache_dir);
    let storage =
        Arc::new(LocalCacheStorage::open_with_backend(&cache_dir, Arc::new(backend)).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let clock = Arc::new(FakeClock::new(1_700_000_000));
    let namespace = CacheNamespace::default();
    let service = make_service(storage.clone(), index.clone(), clock, &namespace, None).await;
    let nar = nar_with_file("gc.txt", &b"gc commit before delete payload ".repeat(40));
    let nar_path = temp.path().join("gc.nar");
    std::fs::write(&nar_path, &nar).unwrap();
    service
        .push_nar(push_request(&namespace, STORE_PATH, nar_path, &nar))
        .await
        .unwrap();

    // Deletion fails after metadata is committed inside commit_gc.
    *control.fail_delete_prefix.lock().unwrap() = Some(String::new());
    let error = service
        .gc(CacheGcRequest {
            namespace: namespace.clone(),
            dry_run: false,
            grace_secs: Some(0),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "cache.gc_cleanup");
    assert!(index.list_manifests(&namespace).await.unwrap().is_empty());
    assert!(index.list_chunks(&namespace).await.unwrap().is_empty());
    // Physical objects remain until repair/retry, proving commit-before-delete
    // (metadata never resurrects lost state; orphans are safe to delete).
    assert!(!storage
        .list_manifest_objects(&namespace)
        .await
        .unwrap()
        .is_empty());
    assert!(!storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());

    *control.fail_delete_prefix.lock().unwrap() = None;
    let scrub = service
        .scrub(CacheScrubRequest {
            namespace: namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(scrub.ok);
    assert!(scrub.orphan_manifest_objects >= 1);
    assert!(scrub.orphan_chunk_objects >= 1);
    let repair: CacheRepairReport = service
        .repair(CacheRepairRequest {
            namespace: namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: false,
            dry_run: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(repair.ok, "{repair:?}");
    assert!(repair.deleted_objects >= 2, "{repair:?}");
    assert!(storage
        .list_manifest_objects(&namespace)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn crash_after_chunks_and_manifest_before_commit_recovers_via_ttl_cleanup_and_repair() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    let index_path = temp.path().join("metadata.redb");
    let namespace = CacheNamespace::default();
    let nar = nar_with_file("crash.txt", &b"crash boundary payload ".repeat(30));
    let nar_path = temp.path().join("crash.nar");
    std::fs::write(&nar_path, &nar).unwrap();

    // Simulate a process crash after NAR ingest and manifest-object write but
    // before index commit: write objects directly and leave an expired upload.
    {
        let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
        let index = Arc::new(RedbCacheIndex::open(&index_path).unwrap());
        let clock = Arc::new(FakeClock::new(1_700_000_000));
        let service = make_service(
            storage.clone(),
            index.clone(),
            clock.clone(),
            &namespace,
            None,
        )
        .await;
        // Use the data port directly to stage chunks + manifest object.
        let ingest = storage
            .ingest_nar(nod_domain::ports::cache::CacheNarIngestRequest {
                namespace: namespace.clone(),
                pool: ChunkPoolMode::Isolated,
                source_path: nar_path.clone(),
                source_compression: CacheCompression::None,
                source_file_hash: None,
                source_file_size: Some(nar.len() as u64),
                expected_nar_hash: Some(NixSha256::of_bytes(&nar)),
                expected_nar_size: Some(nar.len() as u64),
                chunking: options().chunking,
                store_compression: CacheCompression::Zstd,
                store_level: Some(3),
                limits: options().limits.clone(),
                transaction_id: uuid::Uuid::new_v4(),
            })
            .await
            .unwrap();
        let manifest = nod_domain::cache::model::new_cache_manifest(
            STORE_PATH.to_string(),
            ingest.nar_hash,
            ingest.nar_size,
            options().chunking,
            ingest.chunks.clone(),
            Vec::new(),
            None,
            None,
            Vec::new(),
            StorePathProvenance::default(),
            None,
            clock.now(),
        );
        let bytes = manifest.canonical_bytes().unwrap();
        let hash = ArtifactHash::of_bytes(&bytes);
        storage
            .put_manifest_object(&namespace, &hash, &bytes)
            .await
            .unwrap();
        let txn = UploadTransaction {
            id: uuid::Uuid::new_v4(),
            namespace: namespace.clone(),
            store_path: STORE_PATH.to_string(),
            nar_hash: Some(ingest.nar_hash),
            nar_size: ingest.nar_size,
            reserved_bytes: ingest.nar_size,
            state: UploadState::Staged,
            staged_chunks: ingest
                .chunks
                .iter()
                .map(|chunk| chunk.content_hash)
                .collect(),
            staged_encodings: ingest.new_encodings.clone(),
            actor: None,
            correlation_id: None,
            created_at: clock.now(),
            expires_at: from_unix_secs(1_700_000_010),
        };
        index.create_upload(&txn).await.unwrap();
        // Drop everything without commit (simulated crash).
        let _ = service;
    }

    // Restart with expired clock: cleanup removes the pending upload; repair
    // removes orphan manifest/chunk objects; no corrupt or half-committed
    // manifest is ever served.
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(&index_path).unwrap());
    let clock = Arc::new(FakeClock::new(1_700_000_100));
    let service = make_service(storage.clone(), index.clone(), clock, &namespace, None).await;
    let expired = service.cleanup_expired().await.unwrap();
    assert_eq!(expired.len(), 1);
    assert!(index.list_uploads(&namespace).await.unwrap().is_empty());
    assert!(index.list_manifests(&namespace).await.unwrap().is_empty());
    let repaired = service
        .repair(CacheRepairRequest {
            namespace: namespace.clone(),
            store_paths: Vec::new(),
            verify_variants: true,
            dry_run: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(repaired.ok, "{repaired:?}");
    assert!(repaired.deleted_objects >= 2, "{repaired:?}");
    assert!(storage
        .list_manifest_objects(&namespace)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());
    // A fresh push after recovery succeeds cleanly.
    service
        .push_nar(push_request(&namespace, STORE_PATH, nar_path, &nar))
        .await
        .unwrap();
    assert!(
        service
            .scrub(CacheScrubRequest {
                namespace: namespace.clone(),
                store_paths: Vec::new(),
                verify_variants: true,
                context: CacheOperationContext::default(),
            })
            .await
            .unwrap()
            .ok
    );
}

#[tokio::test]
async fn disk_full_preflight_and_truncated_nar_fail_closed_before_writing() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let clock = Arc::new(FakeClock::new(1_700_000_000));
    let namespace = CacheNamespace::default();
    let low_disk: Arc<dyn CacheStoragePort> = Arc::new(LowDiskStorage {
        inner: storage.clone(),
        free: 0,
    });
    let service = make_service(
        storage.clone(),
        index.clone(),
        clock,
        &namespace,
        Some(low_disk),
    )
    .await;
    let nar = nar_with_file("disk.txt", &b"disk full payload ".repeat(30));
    let nar_path = temp.path().join("disk.nar");
    std::fs::write(&nar_path, &nar).unwrap();
    let error = service
        .push_nar(push_request(&namespace, STORE_PATH, nar_path.clone(), &nar))
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "artifact.disk_space");
    assert_index_empty(&index, &namespace).await;
    assert!(storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());

    // Truncated/corrupt NAR input fails before committing metadata or chunks.
    let normal_service = make_service(
        storage.clone(),
        index.clone(),
        Arc::new(FakeClock::new(1_700_000_000)),
        &namespace,
        None,
    )
    .await;
    let truncated = temp.path().join("truncated.nar");
    std::fs::write(&truncated, &nar[..nar.len() / 2]).unwrap();
    let mut bad_request = push_request(&namespace, STORE_PATH, truncated, &nar);
    bad_request.expected_nar_hash = None;
    bad_request.expected_nar_size = None;
    bad_request.source_file_size = None;
    let error = normal_service.push_nar(bad_request).await.unwrap_err();
    assert_eq!(error_code(&error), "cache.invalid_nar");
    assert_index_empty(&index, &namespace).await;
    assert!(storage
        .scan_chunks(&namespace, ChunkPoolMode::Isolated, &options().limits)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .list_manifest_objects(&namespace)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(storage.cleanup_tmp().await.unwrap(), ());
}

#[tokio::test]
async fn key_rotation_state_save_failure_leaves_previous_state_intact_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let old_path = temp.path().join("old.key");
    let new_path = temp.path().join("new.key");
    for (path, raw) in [(&old_path, OLD_SECRET), (&new_path, NEW_SECRET)] {
        std::fs::write(path, raw).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let signer = FileCacheSigner::from_paths(&[old_path.clone(), new_path.clone()]).unwrap();
    let key_dir = cache_dir.join("keys");
    let store = Arc::new(FileCacheKeyStateStore::new(&key_dir));
    let fail_save = Arc::new(AtomicBool::new(false));
    let failing_store: Arc<dyn CacheKeyStatePort> = Arc::new(FailSaveKeyState {
        inner: FileCacheKeyStateStore::new(&key_dir),
        fail_save: fail_save.clone(),
    });
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(temp.path().join("metadata.redb")).unwrap());
    let namespace = CacheNamespace::default();
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: None,
        signer: Some(signer.clone() as Arc<dyn CacheNixSignerPort>),
        key_state: Some(failing_store),
        clock: Arc::new(FakeClock::new(1_700_000_000)),
        usage: Arc::new(RecordingUsage::default()),
        trust_source: None,
        peer_discovery: None,
    };
    let service = CacheService::new(ports, options())
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([41; 32])))
        .with_signing_config(CacheSigningConfig {
            primary_key: Some("key-old-1".into()),
            overlap_keys: Vec::new(),
        });
    service
        .configure_namespace(
            namespace_record(namespace.clone()),
            &CacheOperationContext::default(),
        )
        .await
        .unwrap();
    let initial = service.initialize_key_state(&namespace).await.unwrap();
    assert_eq!(initial.primary_key.as_deref(), Some("key-old-1"));
    assert_eq!(initial.active_keys, vec!["key-old-1"]);

    fail_save.store(true, Ordering::SeqCst);
    let error = service
        .rotate_key(CacheKeyRotateRequest {
            namespace: namespace.clone(),
            new_key: "key-new-2".into(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "injected.key_state_save");

    // Restarted service loads the prior atomic state (rotation did not
    // partially apply).
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage,
        nix_export: None,
        signer: Some(signer as Arc<dyn CacheNixSignerPort>),
        key_state: Some(store.clone() as Arc<dyn CacheKeyStatePort>),
        clock: Arc::new(FakeClock::new(1_700_000_001)),
        usage: Arc::new(RecordingUsage::default()),
        trust_source: None,
        peer_discovery: None,
    };
    let restarted = CacheService::new(ports, options())
        .with_node_signer(Arc::new(NodeKeypair::from_secret_bytes([41; 32])))
        .with_signing_config(CacheSigningConfig {
            primary_key: Some("key-old-1".into()),
            overlap_keys: Vec::new(),
        });
    let state = restarted.initialize_key_state(&namespace).await.unwrap();
    assert_eq!(state.primary_key.as_deref(), Some("key-old-1"));
    assert_eq!(state.active_keys, vec!["key-old-1"]);
    assert!(state.retired_keys.is_empty());
}
