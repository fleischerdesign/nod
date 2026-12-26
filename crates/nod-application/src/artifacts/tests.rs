use super::*;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use nod_domain::artifact::{
    ArtifactChunk, ArtifactChunking, ArtifactFetchOutcome, ArtifactFetchReport, ArtifactProgress,
    ArtifactSource, ArtifactTrustPolicy,
};
use nod_domain::idempotency::OperationJournal;
use nod_domain::identity::NodeId;
use nod_domain::ports::artifact::{ArtifactCachePort, ArtifactSourcePort, ArtifactWorkspacePort};
use nod_domain::ports::identity::OperationJournalPort;

const PAYLOAD: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

fn limits() -> ArtifactLimits {
    ArtifactLimits {
        max_chunk_bytes: 8,
        max_parallel_pulls: 2,
        ..Default::default()
    }
}

#[derive(Default)]
struct FakeCache {
    blobs: Mutex<HashMap<ArtifactHash, Vec<u8>>>,
    allowlist: Mutex<BTreeSet<ArtifactHash>>,
    manifests: Mutex<HashMap<String, (ArtifactManifest, ArtifactHash)>>,
    temp_dir: PathBuf,
    available: Mutex<u64>,
}

impl FakeCache {
    fn new(temp_dir: PathBuf) -> Arc<Self> {
        std::fs::create_dir_all(temp_dir.join("tmp")).unwrap();
        Arc::new(Self {
            temp_dir,
            available: Mutex::new(u64::MAX),
            ..Default::default()
        })
    }

    fn temp_files(&self) -> usize {
        std::fs::read_dir(self.temp_dir.join("tmp"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }
}

#[async_trait::async_trait]
impl ArtifactCachePort for FakeCache {
    async fn put_bytes(&self, hash: &ArtifactHash, data: &[u8]) -> Result<(), NodError> {
        let actual = ArtifactHash::of_bytes(data);
        if &actual != hash {
            return Err(ArtifactError::HashMismatch {
                expected: hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        self.blobs.lock().unwrap().insert(*hash, data.to_vec());
        Ok(())
    }

    async fn get_bytes(&self, hash: &ArtifactHash, max_bytes: u64) -> Result<Vec<u8>, NodError> {
        let bytes = self
            .blobs
            .lock()
            .unwrap()
            .get(hash)
            .cloned()
            .ok_or_else(|| ArtifactError::NotFound(hash.to_hex()))?;
        if bytes.len() as u64 > max_bytes {
            return Err(ArtifactError::LimitExceeded("blob too large".into()).into());
        }
        let actual = ArtifactHash::of_bytes(&bytes);
        if &actual != hash {
            return Err(ArtifactError::HashMismatch {
                expected: hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(bytes)
    }

    async fn has(&self, hash: &ArtifactHash) -> Result<bool, NodError> {
        Ok(self.blobs.lock().unwrap().contains_key(hash))
    }

    async fn remove(&self, hash: &ArtifactHash) -> Result<(), NodError> {
        self.blobs.lock().unwrap().remove(hash);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<ArtifactHash>, NodError> {
        Ok(self.blobs.lock().unwrap().keys().copied().collect())
    }

    async fn allow_serving(&self, hash: &ArtifactHash) -> Result<(), NodError> {
        self.allowlist.lock().unwrap().insert(*hash);
        Ok(())
    }
}

#[async_trait::async_trait]
impl ArtifactWorkspacePort for FakeCache {
    async fn create_temp(&self, prefix: &str) -> Result<PathBuf, NodError> {
        let path = self
            .temp_dir
            .join("tmp")
            .join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"").unwrap();
        Ok(path)
    }

    async fn remove_temp(&self, path: &Path) -> Result<(), NodError> {
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    async fn store_file_chunked(
        &self,
        path: &Path,
        chunk_size: u64,
        _progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactChunking, NodError> {
        let data = std::fs::read(path).unwrap();
        let content_hash = ArtifactHash::of_bytes(&data);
        let mut chunks = Vec::new();
        let mut offset = 0u64;
        for (index, piece) in data.chunks(chunk_size as usize).enumerate() {
            let hash = ArtifactHash::of_bytes(piece);
            self.put_bytes(&hash, piece).await?;
            chunks.push(ArtifactChunk {
                index: index as u32,
                offset,
                length: piece.len() as u64,
                hash,
            });
            offset += piece.len() as u64;
        }
        Ok(ArtifactChunking {
            content_hash,
            size_bytes: data.len() as u64,
            chunks,
        })
    }

    async fn assemble_file(
        &self,
        chunks: &[ArtifactChunk],
        destination: &Path,
        _progress: Option<ArtifactProgressCallback>,
    ) -> Result<(u64, ArtifactHash), NodError> {
        let mut out = Vec::new();
        for chunk in chunks {
            let bytes = self.get_bytes(&chunk.hash, chunk.length).await?;
            if bytes.len() as u64 != chunk.length {
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{} bytes", chunk.length),
                    actual: format!("{} bytes", bytes.len()),
                }
                .into());
            }
            out.extend_from_slice(&bytes);
        }
        std::fs::write(destination, &out).unwrap();
        Ok((out.len() as u64, ArtifactHash::of_bytes(&out)))
    }

    async fn index_manifest(
        &self,
        manifest: &ArtifactManifest,
        manifest_hash: &ArtifactHash,
    ) -> Result<(), NodError> {
        self.manifests.lock().unwrap().insert(
            manifest.artifact_id.clone(),
            (manifest.clone(), *manifest_hash),
        );
        Ok(())
    }

    async fn load_manifest(
        &self,
        artifact_id: &str,
    ) -> Result<Option<(ArtifactManifest, ArtifactHash)>, NodError> {
        Ok(self.manifests.lock().unwrap().get(artifact_id).cloned())
    }

    async fn available_bytes(&self) -> Result<u64, NodError> {
        Ok(*self.available.lock().unwrap())
    }
}

struct FakeSource {
    node_id: NodeId,
    remote: Arc<Mutex<HashMap<ArtifactHash, Vec<u8>>>>,
    fail_hash: Mutex<Option<ArtifactHash>>,
    fetch_calls: AtomicUsize,
    fetched: Mutex<Vec<ArtifactHash>>,
}

impl FakeSource {
    fn new(node_id: NodeId, remote: Arc<Mutex<HashMap<ArtifactHash, Vec<u8>>>>) -> Arc<Self> {
        Arc::new(Self {
            node_id,
            remote,
            fail_hash: Mutex::new(None),
            fetch_calls: AtomicUsize::new(0),
            fetched: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl ArtifactSourcePort for FakeSource {
    fn transport(&self) -> &'static str {
        "iroh"
    }

    fn source_node_id(&self, _source: &ArtifactSource) -> Result<Option<NodeId>, NodError> {
        Ok(Some(self.node_id))
    }

    async fn fetch_blob(
        &self,
        _source: &ArtifactSource,
        hash: &ArtifactHash,
        _max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
    ) -> Result<ArtifactFetchOutcome, NodError> {
        self.fetch_calls.fetch_add(1, Ordering::SeqCst);
        let bytes = self
            .remote
            .lock()
            .unwrap()
            .get(hash)
            .cloned()
            .ok_or_else(|| ArtifactError::NotFound(hash.to_hex()))?;
        cache.put_bytes(hash, &bytes).await?;
        self.fetched.lock().unwrap().push(*hash);
        Ok(ArtifactFetchOutcome {
            downloaded: true,
            bytes: bytes.len() as u64,
        })
    }

    async fn fetch_blobs(
        &self,
        _source: &ArtifactSource,
        hashes: &[ArtifactHash],
        _concurrency: usize,
        _max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
        cancel: &ArtifactCancellation,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactFetchReport, NodError> {
        let mut downloaded = 0u32;
        let mut deduplicated = 0u32;
        let mut bytes = 0u64;
        for hash in hashes {
            cancel.check()?;
            if cache.has(hash).await? {
                deduplicated += 1;
                continue;
            }
            self.fetch_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_hash.lock().unwrap().as_ref() == Some(hash) {
                return Err(NodError::artifact(
                    "artifact.transfer",
                    "simulated transfer failure",
                ));
            }
            let data = self
                .remote
                .lock()
                .unwrap()
                .get(hash)
                .cloned()
                .ok_or_else(|| ArtifactError::NotFound(hash.to_hex()))?;
            cache.put_bytes(hash, &data).await?;
            self.fetched.lock().unwrap().push(*hash);
            downloaded += 1;
            bytes += data.len() as u64;
            if let Some(callback) = &progress {
                callback(ArtifactProgress {
                    phase: "fetch".into(),
                    chunk_index: None,
                    chunks_total: hashes.len() as u32,
                    bytes_done: bytes,
                    bytes_total: 0,
                    message: Some(hash.to_hex()),
                });
            }
        }
        Ok(ArtifactFetchReport {
            downloaded,
            deduplicated,
            bytes,
        })
    }
}

#[derive(Default)]
struct MemoryJournal(Mutex<OperationJournal>);

impl OperationJournalPort for MemoryJournal {
    fn load(&self) -> Result<OperationJournal, NodError> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn save(&self, journal: &OperationJournal) -> Result<(), NodError> {
        *self.0.lock().unwrap() = journal.clone();
        Ok(())
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    source_key: NodeKeypair,
    source_cache: Arc<FakeCache>,
    source_service: ArtifactService,
    served: ServedArtifact,
    remote: Arc<Mutex<HashMap<ArtifactHash, Vec<u8>>>>,
}

async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([7; 32]);
    let source_cache = FakeCache::new(temp.path().join("source"));
    let source_service = ArtifactService::new(source_cache.clone(), source_cache.clone())
        .with_signer(Arc::new(source_key.clone()))
        .with_limits(limits());
    let served = source_service
        .export_bytes("artifact-1", PAYLOAD)
        .await
        .unwrap();
    let remote = Arc::new(Mutex::new(source_cache.blobs.lock().unwrap().clone()));
    Fixture {
        _temp: temp,
        source_key,
        source_cache,
        source_service,
        served,
        remote,
    }
}

struct TargetFixture {
    _temp: tempfile::TempDir,
    service: ArtifactService,
    cache: Arc<FakeCache>,
    source: Arc<FakeSource>,
}

async fn target_fixture(fixture: &Fixture, available: u64) -> TargetFixture {
    let temp = tempfile::tempdir().unwrap();
    let cache = FakeCache::new(temp.path().join("target-cache"));
    *cache.available.lock().unwrap() = available;
    let source = FakeSource::new(fixture.source_key.node_id(), fixture.remote.clone());
    let journal = Arc::new(MemoryJournal::default());
    let service = ArtifactService::new(cache.clone(), cache.clone())
        .with_source(source.clone())
        .with_journal(journal)
        .with_limits(limits())
        .with_trust(ArtifactTrustPolicy {
            trusted_nodes: vec![fixture.source_key.node_id()],
            require_manifest_signature: true,
        });
    TargetFixture {
        _temp: temp,
        service,
        cache,
        source,
    }
}

fn request(fixture: &Fixture, key: Option<&str>) -> ArtifactPullRequest {
    ArtifactPullRequest {
        source: ArtifactSource::new("iroh", "nod-iroh:v1:test").unwrap(),
        manifest: None,
        manifest_hash: Some(fixture.served.manifest_hash),
        idempotency_key: key.map(ToOwned::to_owned),
        cancellation: ArtifactCancellation::new(),
        progress: None,
    }
}

#[tokio::test]
async fn export_manifest_is_signed_bounded_and_chunked() {
    let fixture = fixture().await;
    let manifest = &fixture.served.manifest;
    manifest.validate_with_limits(&limits()).unwrap();
    manifest.verify_signature().unwrap();
    assert_eq!(manifest.kind, ArtifactKind::generic());
    assert_eq!(manifest.chunks.len(), 5);
    assert!(manifest.chunks.iter().all(|chunk| chunk.length <= 8));
    let canonical = manifest.canonical_bytes().unwrap();
    let text = String::from_utf8_lossy(&canonical);
    assert!(!text.contains("nix"));
    assert!(!text.contains("closure"));
    assert!(fixture
        .source_cache
        .allowlist
        .lock()
        .unwrap()
        .contains(&fixture.served.manifest_hash));
    for chunk in &manifest.chunks {
        assert!(fixture
            .source_cache
            .allowlist
            .lock()
            .unwrap()
            .contains(&chunk.hash));
    }
}

#[tokio::test]
async fn pull_resumes_after_partial_failure_and_replays_idempotently() {
    let fixture = fixture().await;
    let target = target_fixture(&fixture, u64::MAX).await;
    let mut sorted_hashes: Vec<ArtifactHash> = fixture
        .served
        .chunks
        .iter()
        .map(|chunk| chunk.hash)
        .collect();
    sorted_hashes.sort();
    let first = sorted_hashes[0];
    let last = sorted_hashes[1];
    *target.source.fail_hash.lock().unwrap() = Some(last);
    let error = target
        .service
        .pull(request(&fixture, None))
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { .. }));
    assert!(target.cache.has(&first).await.unwrap());
    assert!(!target.cache.has(&last).await.unwrap());
    assert_eq!(target.cache.temp_files(), 0, "temp payload cleaned up");
    *target.source.fail_hash.lock().unwrap() = None;
    let report = target
        .service
        .pull(request(&fixture, Some("key-1")))
        .await
        .unwrap();
    assert!(report.chunks_deduplicated >= 1);
    assert_eq!(
        report.chunks_downloaded as usize + report.chunks_deduplicated as usize,
        fixture.served.chunks.len()
    );
    assert_eq!(report.content_hash, fixture.served.content_hash);
    assert_eq!(target.cache.temp_files(), 0);
    let calls = target.source.fetch_calls.load(Ordering::SeqCst);
    let replay = target
        .service
        .pull(request(&fixture, Some("key-1")))
        .await
        .unwrap();
    assert!(replay.idempotent_replay);
    assert_eq!(target.source.fetch_calls.load(Ordering::SeqCst), calls);
    // Reusing the key for a different request is a conflict.
    let mut other = request(&fixture, Some("key-1"));
    other.manifest_hash = Some(ArtifactHash::of_bytes(b"other"));
    let conflict = target.service.pull(other).await.unwrap_err();
    assert!(matches!(
        conflict,
        NodError::Artifact { ref code, .. } if code == "artifact.conflict"
    ));
}

#[tokio::test]
async fn pull_rejects_untrusted_signature_bad_hash_and_corrupt_chunk() {
    let fixture = fixture().await;
    let target = target_fixture(&fixture, u64::MAX).await;
    // Untrusted serving node.
    let untrusted = target.service.clone().with_trust(ArtifactTrustPolicy {
        trusted_nodes: vec![NodeKeypair::from_secret_bytes([9; 32]).node_id()],
        require_manifest_signature: true,
    });
    let error = untrusted.pull(request(&fixture, None)).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.trust"
    ));
    // Tampered signature.
    let mut tampered = fixture.served.manifest.clone();
    tampered.manifest_signature = None;
    let error = target
        .service
        .pull(ArtifactPullRequest {
            manifest: Some(tampered),
            manifest_hash: None,
            ..request(&fixture, None)
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.trust"
    ));
    // Content hash mismatch (re-signed manifest with wrong content hash).
    let mut wrong = fixture.served.manifest.clone();
    wrong.content_hash = ArtifactHash::of_bytes(b"different payload");
    wrong.sign(&fixture.source_key).unwrap();
    let error = target
        .service
        .pull(ArtifactPullRequest {
            manifest: Some(wrong),
            manifest_hash: None,
            ..request(&fixture, None)
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.hash_mismatch"
    ));
    assert_eq!(target.cache.temp_files(), 0);
    // Corrupted cached chunk is rejected and removed.
    let chunk = fixture.served.chunks[0].clone();
    target
        .cache
        .blobs
        .lock()
        .unwrap()
        .insert(chunk.hash, b"corrupt".to_vec());
    let error = target
        .service
        .pull(request(&fixture, None))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.hash_mismatch"
    ));
    assert!(!target.cache.has(&chunk.hash).await.unwrap());
    assert_eq!(target.cache.temp_files(), 0);
}

#[tokio::test]
async fn pull_checks_disk_space_and_cancellation_safe_points() {
    let fixture = fixture().await;
    // Disk-full preflight fails before any chunk fetch.
    let full = target_fixture(&fixture, 0).await;
    let error = full
        .service
        .pull(request(&fixture, None))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.disk_space"
    ));
    let fetched = full.source.fetched.lock().unwrap().clone();
    assert_eq!(fetched, vec![fixture.served.manifest_hash]);

    // Cancellation before work.
    let target = target_fixture(&fixture, u64::MAX).await;
    let cancelled = request(&fixture, None);
    cancelled.cancellation.cancel();
    let error = target.service.pull(cancelled).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.cancelled"
    ));
    assert_eq!(target.source.fetch_calls.load(Ordering::SeqCst), 0);

    // Cancellation requested during fetch stops before indexing; partial
    // chunks stay cached and temp files are cleaned up.
    let target = target_fixture(&fixture, u64::MAX).await;
    let cancel = ArtifactCancellation::new();
    let cancel_for_progress = cancel.clone();
    let mut req = request(&fixture, None);
    req.cancellation = cancel.clone();
    req.progress = Some(Arc::new(move |event: ArtifactProgress| {
        if event.phase == "fetch" {
            cancel_for_progress.cancel();
        }
    }));
    let error = target.service.pull(req).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Artifact { ref code, .. } if code == "artifact.cancelled"
    ));
    assert!(!target
        .service
        .has_indexed_manifest("artifact-1", &fixture.served.manifest_hash)
        .await
        .unwrap());
    assert_eq!(target.cache.temp_files(), 0);
    let resumed = target.service.pull(request(&fixture, None)).await.unwrap();
    assert!(resumed.chunks_deduplicated >= 1);
}

#[tokio::test]
async fn verified_manifest_pull_verifies_without_indexing() {
    let fixture = fixture().await;
    let target = target_fixture(&fixture, u64::MAX).await;
    assert!(!target
        .service
        .has_indexed_manifest("artifact-1", &fixture.served.manifest_hash)
        .await
        .unwrap());
    let manifest = target
        .service
        .pull_verified_manifest(request(&fixture, None))
        .await
        .unwrap();
    assert_eq!(manifest.content_hash, fixture.served.content_hash);
    assert_eq!(target.cache.temp_files(), 0);
    assert!(!target
        .service
        .has_indexed_manifest("artifact-1", &fixture.served.manifest_hash)
        .await
        .unwrap());
    let report = target
        .service
        .pull(request(&fixture, Some("verify-then-pull")))
        .await
        .unwrap();
    assert_eq!(report.content_hash, fixture.served.content_hash);
    assert!(target
        .service
        .has_indexed_manifest("artifact-1", &fixture.served.manifest_hash)
        .await
        .unwrap());
}

#[tokio::test]
async fn cache_serve_requires_explicit_targets_and_allowlists_blobs() {
    let fixture = fixture().await;
    fixture.source_cache.allowlist.lock().unwrap().clear();
    let error = fixture
        .source_service
        .serve_cached(&[], &[])
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code == "artifact.invalid"));
    let (artifacts, hashes) = fixture
        .source_service
        .serve_cached(&["artifact-1".into()], &[])
        .await
        .unwrap();
    assert_eq!(artifacts.len(), 1);
    assert!(hashes.is_empty());
    let allowlist = fixture.source_cache.allowlist.lock().unwrap().clone();
    assert!(allowlist.contains(&fixture.served.manifest_hash));
    for chunk in &fixture.served.chunks {
        assert!(allowlist.contains(&chunk.hash));
    }
    let unknown = ArtifactHash::of_bytes(b"unknown");
    let error = fixture
        .source_service
        .serve_cached(&[], &[unknown])
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Artifact { ref code, .. } if code == "artifact.not_found"));
}
