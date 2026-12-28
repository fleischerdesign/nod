//! Application-level integration tests for StoreDistributionService using
//! fake ports and real service-to-service serving logic (no cache/artifact
//! service, no Iroh transport; real Iroh is covered separately).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nod_application::context::AppContext;
use nod_application::operations::store::{
    store_pull, store_pull_with_progress, store_serve, StorePathSource as InputStorePathSource,
    StorePullInput, StoreServeInput,
};
use nod_application::operations::OperationsContext;
use nod_application::store_path::verify::verify_local_closure;
use nod_application::store_path::{
    StoreDistributionOptions, StoreDistributionService, StorePeerGrant,
};
use nod_domain::actor::Actor;
use nod_domain::artifact::ArtifactHash;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::cache::nix::NixSigningKey;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::idempotency::{JournalState, OperationJournal};
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::ports::approval_store::{
    validate_approval, Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
};
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::capability_executor::CapabilityProgressCallback;
use nod_domain::ports::deployer::DeployerPort;
use nod_domain::ports::evaluator::EvaluatorPort;
use nod_domain::ports::events::EventSink;
use nod_domain::ports::identity::OperationJournalPort;
use nod_domain::ports::store_path::{
    StoreClosureStream, StorePathChunkStream, StorePathDistributionPort, StorePathGcLeasePort,
    StorePathListStream, StorePathLockGuard, StorePathLockPort, StorePathManifestStream,
    StorePathNixPort, StorePathPorts, StorePathScratchFile, StorePathScratchPort,
    StorePathServePort, StorePathServiceLimits, StorePathSourceIdentityPort, StorePathSourcePort,
    StorePathStagingPort, StorePathStatePort,
};
use nod_domain::store_path::path::{path_hash_key, store_path_fingerprint, NixSha256};
use nod_domain::store_path::{
    derive_ca_store_path, ChunkingSpec, ExportedNar, NarChunk, PublishedRoot, StoreClosureEntry,
    StoreClosurePage, StoreClosurePageRequest, StoreClosurePullRequest, StorePathCancellation,
    StorePathChunkData, StorePathChunkRequest, StorePathError, StorePathGcLease,
    StorePathGcLeaseEntry, StorePathImportOutcome, StorePathLeaseKind, StorePathLimits,
    StorePathLockKind, StorePathManifest, StorePathManifestChunkPage, StorePathManifestHeader,
    StorePathManifestRequest, StorePathMetadata, StorePathSource, StorePathStageChunkNeed,
    StorePathStageLease, StorePathStageRelease, StorePathStageStats, StorePathValidity,
    StoreTrustPolicy,
};
use nod_domain::time::{now, Timestamp};

const NIX_KEY_RAW: &str =
    "test:+YOTfxfdqw/KxsZq47J7qwuJ+KPS9x+CcNQL7k+x478SF4jEcAtVQFOQh6LcmpsZqrSRbOlPuDl2a/suzbRkiQ==";
const ROOT_PREFIX: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-";
type ImportHook = Arc<dyn Fn(&str) + Send + Sync>;

fn keypair(seed: u8) -> Arc<NodeKeypair> {
    Arc::new(NodeKeypair::from_secret_bytes([seed; 32]))
}

fn path(name: &str) -> String {
    format!("{ROOT_PREFIX}{name}")
}

fn nix_signing_key() -> (NixSigningKey, String) {
    let key = NixSigningKey::parse(NIX_KEY_RAW).unwrap();
    let public = key.public_key();
    (key, public)
}

fn entry(path: &str) -> StoreClosureEntry {
    StoreClosureEntry {
        path: path.to_string(),
        references: Vec::new(),
        deriver: None,
        nar_hash: NixSha256::of_bytes(b"x"),
        nar_size: 1,
        sigs: Vec::new(),
        ca: None,
        content_addressed: false,
    }
}

// ---------------------------------------------------------------------------
// Fake Nix store adapter
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeNix {
    inner: Arc<Mutex<FakeNixInner>>,
    available: Arc<AtomicU64>,
}

struct FakeNixInner {
    metadata: BTreeMap<String, StorePathMetadata>,
    nars: BTreeMap<String, Vec<u8>>,
    exports: Vec<String>,
    imports: Vec<String>,
    closure_queries: usize,
    import_order: Vec<String>,
    import_hook: Option<ImportHook>,
    export_hook: Option<ImportHook>,
    fail_import_path: Option<String>,
}

impl FakeNix {
    fn new(available: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeNixInner {
                metadata: BTreeMap::new(),
                nars: BTreeMap::new(),
                exports: Vec::new(),
                imports: Vec::new(),
                closure_queries: 0,
                import_order: Vec::new(),
                import_hook: None,
                export_hook: None,
                fail_import_path: None,
            })),
            available: Arc::new(AtomicU64::new(available)),
        }
    }

    fn set_available(&self, bytes: u64) {
        self.available.store(bytes, Ordering::SeqCst);
    }

    fn add_path(
        &self,
        name: &str,
        content: &[u8],
        references: &[&str],
        ca: Option<&str>,
        signer: Option<&NixSigningKey>,
    ) -> String {
        let store_path = path(name);
        self.add_path_at(&store_path, content, references, ca, signer)
    }

    fn add_path_at(
        &self,
        store_path: &str,
        content: &[u8],
        references: &[&str],
        ca: Option<&str>,
        signer: Option<&NixSigningKey>,
    ) -> String {
        let store_path = store_path.to_string();
        let mut refs: Vec<String> = references.iter().map(|item| (*item).to_string()).collect();
        refs.sort();
        refs.dedup();
        let mut metadata = StorePathMetadata {
            store_path: store_path.clone(),
            nar_hash: NixSha256::of_bytes(content),
            nar_size: content.len() as u64,
            references: refs,
            deriver: None,
            ca: ca.map(ToOwned::to_owned),
            signatures: Vec::new(),
        };
        if let Some(signer) = signer {
            let fingerprint = store_path_fingerprint(
                &metadata.store_path,
                metadata.nar_hash,
                metadata.nar_size,
                &metadata.references,
            )
            .unwrap();
            metadata.signatures = vec![signer.sign_fingerprint(&fingerprint)];
        }
        metadata.validate().unwrap();
        let mut inner = self.inner.lock().unwrap();
        inner.metadata.insert(store_path.clone(), metadata);
        inner.nars.insert(store_path.clone(), content.to_vec());
        store_path
    }

    fn update_content(&self, store_path: &str, content: &[u8]) {
        let mut inner = self.inner.lock().unwrap();
        let metadata = inner.metadata.get_mut(store_path).unwrap();
        metadata.nar_hash = NixSha256::of_bytes(content);
        metadata.nar_size = content.len() as u64;
        inner.nars.insert(store_path.to_string(), content.to_vec());
    }

    fn edit_metadata(&self, store_path: &str, update: impl FnOnce(&mut StorePathMetadata)) {
        let mut inner = self.inner.lock().unwrap();
        let metadata = inner.metadata.get_mut(store_path).unwrap();
        update(metadata);
    }

    fn metadata(&self, store_path: &str) -> Option<StorePathMetadata> {
        self.inner.lock().unwrap().metadata.get(store_path).cloned()
    }

    fn closure_queries(&self) -> usize {
        self.inner.lock().unwrap().closure_queries
    }

    fn remove_path(&self, store_path: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.metadata.remove(store_path);
        inner.nars.remove(store_path);
    }

    fn insert_conflict(&self, metadata: StorePathMetadata, nar: Vec<u8>) {
        let path = metadata.store_path.clone();
        let mut inner = self.inner.lock().unwrap();
        inner.metadata.insert(path.clone(), metadata);
        inner.nars.insert(path, nar);
    }

    fn exports(&self) -> Vec<String> {
        self.inner.lock().unwrap().exports.clone()
    }

    fn import_order(&self) -> Vec<String> {
        self.inner.lock().unwrap().import_order.clone()
    }

    fn clear_exports(&self) {
        self.inner.lock().unwrap().exports.clear();
    }

    fn set_import_hook(&self, hook: ImportHook) {
        self.inner.lock().unwrap().import_hook = Some(hook);
    }

    fn set_export_hook(&self, hook: ImportHook) {
        self.inner.lock().unwrap().export_hook = Some(hook);
    }

    fn fail_import_for(&self, store_path: &str) {
        self.inner.lock().unwrap().fail_import_path = Some(store_path.to_string());
    }

    fn closure_paths_locked(
        inner: &FakeNixInner,
        root: &str,
    ) -> Result<Vec<String>, StorePathError> {
        if !inner.metadata.contains_key(root) {
            return Err(StorePathError::NotFound(format!("missing path {root}")));
        }
        let mut visited = BTreeSet::new();
        let mut stack = vec![root.to_string()];
        while let Some(current) = stack.pop() {
            if !visited.insert(current.clone()) {
                continue;
            }
            let Some(metadata) = inner.metadata.get(&current) else {
                return Err(StorePathError::Closure(format!(
                    "closure references missing path {current}"
                )));
            };
            for reference in &metadata.references {
                stack.push(reference.clone());
            }
        }
        let mut paths: Vec<String> = visited.into_iter().collect();
        paths.sort();
        Ok(paths)
    }

    fn closure_entries_locked(
        inner: &FakeNixInner,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Vec<StoreClosureEntry>, StorePathError> {
        let paths = Self::closure_paths_locked(inner, root)?;
        if paths.len() > limits.max_closure_paths {
            return Err(StorePathError::Limit("closure too large".into()));
        }
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            let metadata = inner.metadata.get(&path).unwrap().clone();
            let entry = metadata.to_closure_entry();
            entry.validate(limits)?;
            entries.push(entry);
        }
        Ok(entries)
    }
}

struct FakeClosureStream {
    entries: Vec<StoreClosureEntry>,
    position: usize,
}

#[async_trait]
impl StoreClosureStream for FakeClosureStream {
    async fn next_batch(
        &mut self,
        max_entries: usize,
    ) -> Result<Option<Vec<StoreClosureEntry>>, StorePathError> {
        if self.position >= self.entries.len() {
            return Ok(None);
        }
        let end = (self.position + max_entries.max(1)).min(self.entries.len());
        let batch = self.entries[self.position..end].to_vec();
        self.position = end;
        Ok(Some(batch))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        Ok(())
    }
}

struct FakePathListStream {
    paths: Vec<String>,
    position: usize,
}

#[async_trait]
impl StorePathListStream for FakePathListStream {
    async fn next_batch(
        &mut self,
        max_entries: usize,
    ) -> Result<Option<Vec<String>>, StorePathError> {
        if self.position >= self.paths.len() {
            return Ok(None);
        }
        let end = (self.position + max_entries.max(1)).min(self.paths.len());
        let batch = self.paths[self.position..end].to_vec();
        self.position = end;
        Ok(Some(batch))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        Ok(())
    }
}

#[async_trait]
impl StorePathNixPort for FakeNix {
    async fn query_path_metadata(&self, path: &str) -> Result<StorePathMetadata, StorePathError> {
        let inner = self.inner.lock().unwrap();
        inner
            .metadata
            .get(path)
            .cloned()
            .ok_or_else(|| StorePathError::NotFound(path.to_string()))
    }

    async fn query_closure(
        &self,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StoreClosureStream>, StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        inner.closure_queries += 1;
        let entries = FakeNix::closure_entries_locked(&inner, root, limits)?;
        Ok(Box::new(FakeClosureStream {
            entries,
            position: 0,
        }))
    }

    async fn query_requisites(
        &self,
        root: &str,
        _limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathListStream>, StorePathError> {
        let inner = self.inner.lock().unwrap();
        let paths = FakeNix::closure_paths_locked(&inner, root)?;
        Ok(Box::new(FakePathListStream { paths, position: 0 }))
    }

    async fn export_nar(
        &self,
        path: &str,
        destination: &Path,
        limits: &StorePathLimits,
    ) -> Result<ExportedNar, StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        let metadata = inner
            .metadata
            .get(path)
            .cloned()
            .ok_or_else(|| StorePathError::NotFound(path.to_string()))?;
        if limits.max_nar_bytes > 0 && metadata.nar_size > limits.max_nar_bytes {
            return Err(StorePathError::Limit("nar too large".into()));
        }
        let bytes = inner
            .nars
            .get(path)
            .cloned()
            .ok_or_else(|| StorePathError::NotFound(path.to_string()))?;
        let hook = inner.export_hook.clone();
        std::fs::write(destination, &bytes)
            .map_err(|error| StorePathError::Io(format!("cannot write NAR: {error}")))?;
        inner.exports.push(path.to_string());
        drop(inner);
        if let Some(hook) = hook {
            hook(path);
        }
        Ok(ExportedNar {
            nar_hash: metadata.nar_hash,
            nar_size: metadata.nar_size,
        })
    }

    async fn import_nar(
        &self,
        nar_path: &Path,
        manifest: &StorePathManifest,
        limits: &StorePathLimits,
    ) -> Result<StorePathImportOutcome, StorePathError> {
        manifest.validate(limits)?;
        let bytes = std::fs::read(nar_path)
            .map_err(|error| StorePathError::Io(format!("cannot read NAR: {error}")))?;
        let hash = NixSha256::of_bytes(&bytes);
        if hash != manifest.nar_hash || bytes.len() as u64 != manifest.nar_size {
            return Err(StorePathError::HashMismatch {
                expected: format!("{} / {} bytes", manifest.nar_hash, manifest.nar_size),
                actual: format!("{hash} / {} bytes", bytes.len()),
            });
        }
        let inner = self.inner.lock().unwrap();
        if let Some(existing) = inner.metadata.get(&manifest.store_path) {
            if existing.nar_hash == manifest.nar_hash && existing.nar_size == manifest.nar_size {
                return Ok(StorePathImportOutcome {
                    store_path: manifest.store_path.clone(),
                    already_present: true,
                    gc_root: None,
                });
            }
            return Err(StorePathError::PathConflict(format!(
                "conflicting local path {}",
                manifest.store_path
            )));
        }
        if inner
            .fail_import_path
            .as_deref()
            .is_some_and(|failed| failed == manifest.store_path)
        {
            return Err(StorePathError::Import(format!(
                "simulated import failure for {}",
                manifest.store_path
            )));
        }
        let metadata = StorePathMetadata {
            store_path: manifest.store_path.clone(),
            nar_hash: manifest.nar_hash,
            nar_size: manifest.nar_size,
            references: manifest.references.clone(),
            deriver: manifest.deriver.clone(),
            ca: manifest.ca.clone(),
            signatures: manifest.sigs.clone(),
        };
        metadata.validate_with_limits(limits)?;
        let hook = inner.import_hook.clone();
        drop(inner);
        if let Some(hook) = hook {
            hook(&manifest.store_path);
        }
        let mut inner = self.inner.lock().unwrap();
        inner.metadata.insert(metadata.store_path.clone(), metadata);
        inner.nars.insert(manifest.store_path.clone(), bytes);
        inner.imports.push(manifest.store_path.clone());
        inner.import_order.push(manifest.store_path.clone());
        Ok(StorePathImportOutcome {
            store_path: manifest.store_path.clone(),
            already_present: false,
            gc_root: None,
        })
    }

    async fn path_validity(
        &self,
        path: &str,
        expected: &StoreClosureEntry,
    ) -> Result<StorePathValidity, StorePathError> {
        let inner = self.inner.lock().unwrap();
        match inner.metadata.get(path) {
            Some(metadata) => {
                if metadata.nar_hash == expected.nar_hash && metadata.nar_size == expected.nar_size
                {
                    Ok(StorePathValidity::Valid)
                } else {
                    Ok(StorePathValidity::Conflict)
                }
            }
            None => Ok(StorePathValidity::Missing),
        }
    }

    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), StorePathError> {
        let inner = self.inner.lock().unwrap();
        let mut actual = FakeNix::closure_paths_locked(&inner, root)?;
        let mut expected = expected_paths.to_vec();
        actual.sort();
        expected.sort();
        if actual != expected {
            return Err(StorePathError::Closure("local closure mismatch".into()));
        }
        Ok(())
    }

    async fn chunk_nar_file(
        &self,
        nar_path: &Path,
        chunking: &ChunkingSpec,
        limits: &StorePathLimits,
    ) -> Result<Vec<NarChunk>, StorePathError> {
        let bytes = std::fs::read(nar_path)
            .map_err(|error| StorePathError::Io(format!("cannot read NAR: {error}")))?;
        let max = (chunking.max as usize)
            .min(limits.normalized_chunk_bytes() as usize)
            .max(1);
        let size = max.clamp(1, 4);
        let mut chunks = Vec::new();
        let mut offset = 0u64;
        for part in bytes.chunks(size) {
            chunks.push(NarChunk {
                content_hash: ArtifactHash::of_bytes(part),
                offset,
                raw_len: part.len() as u64,
            });
            offset += part.len() as u64;
        }
        if chunks.is_empty() {
            // Fake empty files cannot occur (metadata nar_size > 0), but keep
            // the chunker total by producing a zero-length? Manifest rejects;
            // callers use non-empty fixtures.
        }
        Ok(chunks)
    }

    async fn validate_nar_file(
        &self,
        nar_path: &Path,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError> {
        let metadata = std::fs::metadata(nar_path)
            .map_err(|error| StorePathError::Io(format!("cannot stat NAR file: {error}")))?;
        if limits.max_nar_bytes > 0 && metadata.len() > limits.max_nar_bytes {
            return Err(StorePathError::Limit("nar too large".into()));
        }
        Ok(())
    }

    async fn flat_nar_content_digest(
        &self,
        nar_path: &Path,
        limits: &StorePathLimits,
    ) -> Result<Option<NixSha256>, StorePathError> {
        let bytes = std::fs::read(nar_path)
            .map_err(|error| StorePathError::Io(format!("cannot read NAR: {error}")))?;
        if limits.max_nar_bytes > 0 && bytes.len() as u64 > limits.max_nar_bytes {
            return Err(StorePathError::Limit("nar too large".into()));
        }
        Ok(Some(NixSha256::of_bytes(&bytes)))
    }

    async fn available_bytes(&self) -> Result<u64, StorePathError> {
        Ok(self.available.load(Ordering::SeqCst))
    }
}

// ---------------------------------------------------------------------------
// Fake GC-root lease adapter
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeGc {
    inner: Arc<Mutex<FakeGcInner>>,
}

struct FakeGcInner {
    active: BTreeMap<String, StorePathGcLease>,
    persistent: Vec<String>,
    seq: u64,
}

impl FakeGc {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeGcInner {
                active: BTreeMap::new(),
                persistent: Vec::new(),
                seq: 0,
            })),
        }
    }

    fn active_count(&self) -> usize {
        self.inner.lock().unwrap().active.len()
    }

    fn active_paths(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .active
            .values()
            .flat_map(|lease| lease.entries.iter().map(|entry| entry.store_path.clone()))
            .collect()
    }

    fn persistent_roots(&self) -> Vec<String> {
        self.inner.lock().unwrap().persistent.clone()
    }
}

#[async_trait]
impl StorePathGcLeasePort for FakeGc {
    async fn register_export_lease(
        &self,
        store_path: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        inner.seq += 1;
        let id = format!("lease-{}", inner.seq);
        let link = format!("/fake/leases/{id}.root");
        let lease = StorePathGcLease {
            lease_id: id.clone(),
            kind: StorePathLeaseKind::Export,
            entries: vec![StorePathGcLeaseEntry {
                store_path: store_path.to_string(),
                root_link: link,
            }],
        };
        inner.active.insert(id, lease.clone());
        Ok(lease)
    }

    async fn register_import_lease(
        &self,
        store_paths: &[String],
        _owner: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        inner.seq += 1;
        let id = format!("lease-{}", inner.seq);
        let entries = store_paths
            .iter()
            .enumerate()
            .map(|(index, path)| StorePathGcLeaseEntry {
                store_path: path.clone(),
                root_link: format!("/fake/leases/{id}-{index}.root"),
            })
            .collect();
        let lease = StorePathGcLease {
            lease_id: id.clone(),
            kind: StorePathLeaseKind::Import,
            entries,
        };
        inner.active.insert(id, lease.clone());
        Ok(lease)
    }

    async fn release_lease(&self, lease: &StorePathGcLease) -> Result<(), StorePathError> {
        self.inner.lock().unwrap().active.remove(&lease.lease_id);
        Ok(())
    }

    async fn register_persistent_root(&self, root: &str) -> Result<String, StorePathError> {
        let link = format!("/fake/roots/{}.root", path_hash_key(root)?);
        self.inner.lock().unwrap().persistent.push(link.clone());
        Ok(link)
    }

    async fn cleanup_stale_leases(&self) -> Result<u64, StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        let removed = inner.active.len() as u64;
        inner.active.clear();
        Ok(removed)
    }
}

// ---------------------------------------------------------------------------
// Fake state, journal, locks
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeState {
    inner: Arc<Mutex<FakeStateInner>>,
}

struct FakeStateInner {
    roots: BTreeMap<String, PublishedRoot>,
    saves: Vec<String>,
}

impl FakeState {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeStateInner {
                roots: BTreeMap::new(),
                saves: Vec::new(),
            })),
        }
    }

    fn saves(&self) -> Vec<String> {
        self.inner.lock().unwrap().saves.clone()
    }
}

#[async_trait]
impl StorePathStatePort for FakeState {
    async fn load_published_roots(&self) -> Result<Vec<PublishedRoot>, StorePathError> {
        Ok(self.inner.lock().unwrap().roots.values().cloned().collect())
    }

    async fn save_published_roots(&self, roots: &[PublishedRoot]) -> Result<(), StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        inner.roots = roots
            .iter()
            .map(|root| (root.root.clone(), root.clone()))
            .collect();
        inner
            .saves
            .push(serde_json::to_string(roots).unwrap_or_default());
        Ok(())
    }

    async fn put_published_root(&self, root: &PublishedRoot) -> Result<(), StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        inner.roots.insert(root.root.clone(), root.clone());
        let snapshot =
            serde_json::to_string(&*inner.roots.values().collect::<Vec<_>>()).unwrap_or_default();
        inner.saves.push(snapshot);
        Ok(())
    }

    async fn remove_published_root(&self, root: &str) -> Result<(), StorePathError> {
        self.inner.lock().unwrap().roots.remove(root);
        Ok(())
    }
}

#[derive(Clone)]
struct FakeJournal {
    inner: Arc<Mutex<FakeJournalInner>>,
}

struct FakeJournalInner {
    journal: OperationJournal,
    saves: Vec<String>,
}

impl FakeJournal {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeJournalInner {
                journal: OperationJournal::default(),
                saves: Vec::new(),
            })),
        }
    }

    fn saves(&self) -> Vec<String> {
        self.inner.lock().unwrap().saves.clone()
    }
}

impl OperationJournalPort for FakeJournal {
    fn load(&self) -> Result<OperationJournal, nod_domain::errors::NodError> {
        Ok(self.inner.lock().unwrap().journal.clone())
    }

    fn save(&self, journal: &OperationJournal) -> Result<(), nod_domain::errors::NodError> {
        let mut inner = self.inner.lock().unwrap();
        inner.journal = journal.clone();
        inner
            .saves
            .push(serde_json::to_string(journal).unwrap_or_default());
        Ok(())
    }
}

#[derive(Clone, Default)]
struct FakeLocks {
    locks: Arc<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

struct FakeLockGuard {
    _guard: Arc<Mutex<Option<tokio::sync::OwnedMutexGuard<()>>>>,
}

impl StorePathLockGuard for FakeLockGuard {}

#[async_trait]
impl StorePathLockPort for FakeLocks {
    async fn lock(
        &self,
        kind: StorePathLockKind,
        key: &str,
        timeout: Duration,
    ) -> Result<Box<dyn StorePathLockGuard>, StorePathError> {
        let map_key = format!("{kind:?}:{key}");
        let mutex = {
            let mut locks = self.locks.lock().unwrap();
            locks
                .entry(map_key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let guard = tokio::time::timeout(timeout, mutex.lock_owned())
            .await
            .map_err(|_| StorePathError::Busy("lock timeout".into()))?;
        Ok(Box::new(FakeLockGuard {
            _guard: Arc::new(Mutex::new(Some(guard))),
        }))
    }
}

// ---------------------------------------------------------------------------
// Fake staging engine
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeStaging {
    inner: Arc<Mutex<FakeStagingInner>>,
    tmp_dir: PathBuf,
    max_bytes: u64,
    available: Arc<AtomicU64>,
}

struct FakeChunk {
    data: Vec<u8>,
    refs: BTreeSet<String>,
}

struct FakeOp {
    scope: String,
    expires_at: Timestamp,
    needs: BTreeMap<ArtifactHash, u64>,
    touched: BTreeSet<ArtifactHash>,
}

struct FakeStagingInner {
    chunks: BTreeMap<(String, ArtifactHash), FakeChunk>,
    operations: BTreeMap<String, FakeOp>,
    used_bytes: u64,
    cleanup_runs: u64,
    evicted_chunks: u64,
    bytes_evicted: u64,
}

impl FakeStaging {
    fn new(root: PathBuf, max_bytes: u64) -> Self {
        let tmp_dir = root.join("tmp");
        std::fs::create_dir_all(&tmp_dir).unwrap();
        Self {
            inner: Arc::new(Mutex::new(FakeStagingInner {
                chunks: BTreeMap::new(),
                operations: BTreeMap::new(),
                used_bytes: 0,
                cleanup_runs: 0,
                evicted_chunks: 0,
                bytes_evicted: 0,
            })),
            tmp_dir,
            max_bytes,
            available: Arc::new(AtomicU64::new(u64::MAX)),
        }
    }

    fn set_available(&self, bytes: u64) {
        self.available.store(bytes, Ordering::SeqCst);
    }

    fn temp_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.tmp_dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    }
}

struct FakeScratchFile(std::fs::File);

impl std::io::Read for FakeScratchFile {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

impl std::io::Write for FakeScratchFile {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl StorePathScratchFile for FakeScratchFile {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        self.0.read_at(buffer, offset)
    }

    fn write_at(&self, buffer: &[u8], offset: u64) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        self.0.write_at(buffer, offset)
    }

    fn sync_all(&self) -> std::io::Result<()> {
        self.0.sync_all()
    }
}

struct FakeScratch;

impl StorePathScratchPort for FakeScratch {
    fn create(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
        Ok(Box::new(FakeScratchFile(std::fs::File::create(path)?)))
    }

    fn open_read_write(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
        Ok(Box::new(FakeScratchFile(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?,
        )))
    }

    fn open_read(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>> {
        Ok(Box::new(FakeScratchFile(std::fs::File::open(path)?)))
    }

    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[async_trait]
impl StorePathStagingPort for FakeStaging {
    fn scratch(&self) -> Arc<dyn StorePathScratchPort> {
        Arc::new(FakeScratch)
    }

    async fn acquire_operation(
        &self,
        scope: &str,
        _owner: &str,
        needs: &[StorePathStageChunkNeed],
    ) -> Result<StorePathStageLease, StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        let op_id = uuid::Uuid::new_v4().to_string();
        let mut new_bytes = 0u64;
        let mut available = Vec::new();
        let mut need_map = BTreeMap::new();
        for need in needs {
            if need.raw_len == 0 {
                return Err(StorePathError::Invalid("chunk raw_len must be > 0".into()));
            }
            need_map.insert(need.content_hash, need.raw_len);
            let key = (scope.to_string(), need.content_hash);
            match inner.chunks.get_mut(&key) {
                Some(chunk) => {
                    if chunk.data.len() as u64 != need.raw_len {
                        return Err(StorePathError::Invalid(
                            "staged chunk length mismatch".into(),
                        ));
                    }
                    chunk.refs.insert(op_id.clone());
                    available.push(need.content_hash);
                }
                None => new_bytes = new_bytes.saturating_add(need.raw_len),
            }
        }
        if self.max_bytes > 0 && inner.used_bytes.saturating_add(new_bytes) > self.max_bytes {
            return Err(StorePathError::StagingQuota(format!(
                "staging quota exceeded: {} + {} > {}",
                inner.used_bytes, new_bytes, self.max_bytes
            )));
        }
        let expires_at = now() + chrono::Duration::seconds(3600);
        inner.operations.insert(
            op_id.clone(),
            FakeOp {
                scope: scope.to_string(),
                expires_at,
                needs: need_map,
                touched: BTreeSet::new(),
            },
        );
        Ok(StorePathStageLease {
            id: op_id,
            scope: scope.to_string(),
            expires_at,
            available_chunks: available,
            reserved_bytes: new_bytes,
        })
    }

    async fn put_chunk(
        &self,
        lease: &StorePathStageLease,
        content_hash: &ArtifactHash,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), StorePathError> {
        if data.is_empty() || data.len() as u64 > max_chunk_bytes {
            return Err(StorePathError::Limit("chunk length out of bounds".into()));
        }
        let actual = ArtifactHash::of_bytes(data);
        if actual != *content_hash {
            return Err(StorePathError::HashMismatch {
                expected: content_hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        let mut inner = self.inner.lock().unwrap();
        let op = inner
            .operations
            .get_mut(&lease.id)
            .ok_or_else(|| StorePathError::Invalid("staging operation expired".into()))?;
        if op.scope != lease.scope {
            return Err(StorePathError::Invalid("staging scope mismatch".into()));
        }
        let expected = *op
            .needs
            .get(content_hash)
            .ok_or_else(|| StorePathError::Invalid("chunk not requested".into()))?;
        if expected != data.len() as u64 {
            return Err(StorePathError::HashMismatch {
                expected: format!("{expected} bytes"),
                actual: format!("{} bytes", data.len()),
            });
        }
        let key = (lease.scope.clone(), *content_hash);
        let is_new = !inner.chunks.contains_key(&key);
        if is_new {
            if self.max_bytes > 0
                && inner.used_bytes.saturating_add(data.len() as u64) > self.max_bytes
            {
                return Err(StorePathError::StagingQuota(
                    "staging quota exceeded while writing chunk".into(),
                ));
            }
            inner.used_bytes = inner.used_bytes.saturating_add(data.len() as u64);
            inner.chunks.insert(
                key.clone(),
                FakeChunk {
                    data: data.to_vec(),
                    refs: BTreeSet::from([lease.id.clone()]),
                },
            );
        } else if let Some(chunk) = inner.chunks.get_mut(&key) {
            chunk.refs.insert(lease.id.clone());
        }
        if let Some(op) = inner.operations.get_mut(&lease.id) {
            op.touched.insert(*content_hash);
        }
        Ok(())
    }

    async fn get_chunk(
        &self,
        scope: &str,
        content_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, StorePathError> {
        let inner = self.inner.lock().unwrap();
        let Some(chunk) = inner.chunks.get(&(scope.to_string(), *content_hash)) else {
            return Ok(None);
        };
        if chunk.data.len() as u64 > max_bytes {
            return Err(StorePathError::Limit("staged chunk too large".into()));
        }
        Ok(Some(chunk.data.clone()))
    }

    async fn assemble_chunks(
        &self,
        scope: &str,
        manifest: &StorePathManifest,
        destination: &Path,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError> {
        manifest.validate(limits)?;
        let mut output = Vec::new();
        {
            let inner = self.inner.lock().unwrap();
            for descriptor in &manifest.chunks {
                let chunk = inner
                    .chunks
                    .get(&(scope.to_string(), descriptor.content_hash))
                    .ok_or_else(|| {
                        StorePathError::NotFound(format!(
                            "missing staged chunk {}",
                            descriptor.content_hash
                        ))
                    })?;
                if chunk.data.len() as u64 != descriptor.raw_len
                    || ArtifactHash::of_bytes(&chunk.data) != descriptor.content_hash
                {
                    return Err(StorePathError::HashMismatch {
                        expected: descriptor.content_hash.to_hex(),
                        actual: ArtifactHash::of_bytes(&chunk.data).to_hex(),
                    });
                }
                output.extend_from_slice(&chunk.data);
            }
        }
        let hash = NixSha256::of_bytes(&output);
        if hash != manifest.nar_hash || output.len() as u64 != manifest.nar_size {
            return Err(StorePathError::HashMismatch {
                expected: format!("{} / {} bytes", manifest.nar_hash, manifest.nar_size),
                actual: format!("{hash} / {} bytes", output.len()),
            });
        }
        std::fs::write(destination, &output)
            .map_err(|error| StorePathError::Io(format!("cannot write assembled NAR: {error}")))?;
        Ok(())
    }

    async fn finish_success(
        &self,
        lease: &StorePathStageLease,
        imported_hashes: &[ArtifactHash],
    ) -> Result<StorePathStageRelease, StorePathError> {
        let imported: BTreeSet<ArtifactHash> = imported_hashes.iter().copied().collect();
        let mut inner = self.inner.lock().unwrap();
        let Some(op) = inner.operations.remove(&lease.id) else {
            return Ok(StorePathStageRelease {
                chunks_reclaimed: 0,
                bytes_reclaimed: 0,
                remaining_used_bytes: inner.used_bytes,
            });
        };
        let mut chunks_reclaimed = 0u64;
        let mut bytes_reclaimed = 0u64;
        for hash in &op.touched {
            let key = (op.scope.clone(), *hash);
            if let Some(chunk) = inner.chunks.get_mut(&key) {
                chunk.refs.remove(&lease.id);
                if imported.contains(hash) && chunk.refs.is_empty() {
                    let size = chunk.data.len() as u64;
                    inner.chunks.remove(&key);
                    inner.used_bytes = inner.used_bytes.saturating_sub(size);
                    chunks_reclaimed += 1;
                    bytes_reclaimed += size;
                    inner.evicted_chunks += 1;
                    inner.bytes_evicted += size;
                }
            }
        }
        Ok(StorePathStageRelease {
            chunks_reclaimed,
            bytes_reclaimed,
            remaining_used_bytes: inner.used_bytes,
        })
    }

    async fn finish_failure(&self, lease: &StorePathStageLease) -> Result<(), StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        let Some(op) = inner.operations.remove(&lease.id) else {
            return Ok(());
        };
        for hash in &op.touched {
            let key = (op.scope.clone(), *hash);
            if let Some(chunk) = inner.chunks.get_mut(&key) {
                chunk.refs.remove(&lease.id);
            }
        }
        Ok(())
    }

    async fn cleanup_expired(&self) -> Result<(), StorePathError> {
        let mut inner = self.inner.lock().unwrap();
        let now_ts = now();
        let expired: Vec<String> = inner
            .operations
            .iter()
            .filter(|(_, op)| now_ts >= op.expires_at)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(op) = inner.operations.remove(&id) {
                for hash in &op.touched {
                    let key = (op.scope.clone(), *hash);
                    if let Some(chunk) = inner.chunks.get_mut(&key) {
                        chunk.refs.remove(&id);
                    }
                }
            }
        }
        inner.cleanup_runs += 1;
        Ok(())
    }

    async fn stats(&self) -> Result<StorePathStageStats, StorePathError> {
        let inner = self.inner.lock().unwrap();
        Ok(StorePathStageStats {
            max_bytes: self.max_bytes,
            max_disk_percent: None,
            effective_max_bytes: self.max_bytes,
            used_bytes: inner.used_bytes,
            reserved_bytes: 0,
            chunks: inner.chunks.len() as u64,
            active_operations: inner.operations.len() as u64,
            max_concurrent_transfers: 8,
            ttl_secs: 3600,
            cleanup_interval_secs: 30,
        })
    }

    async fn create_temp_path(&self, prefix: &str) -> Result<PathBuf, StorePathError> {
        let safe: String = prefix
            .chars()
            .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
            .collect();
        Ok(self
            .tmp_dir
            .join(format!("{safe}-{}.tmp", uuid::Uuid::new_v4())))
    }

    async fn remove_temp_path(&self, path: &Path) -> Result<(), StorePathError> {
        if path.parent() != Some(self.tmp_dir.as_path()) {
            return Err(StorePathError::Invalid("temp path outside tmp dir".into()));
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StorePathError::Io(format!("cannot remove temp: {error}"))),
        }
    }

    async fn cleanup_temp(&self) -> Result<u64, StorePathError> {
        let mut removed = 0u64;
        for entry in std::fs::read_dir(&self.tmp_dir).unwrap_or_else(|_| {
            std::fs::create_dir_all(&self.tmp_dir).unwrap();
            std::fs::read_dir(&self.tmp_dir).unwrap()
        }) {
            let path = entry.unwrap().path();
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    async fn available_bytes(&self) -> Result<u64, StorePathError> {
        Ok(self.available.load(Ordering::SeqCst))
    }
}

// ---------------------------------------------------------------------------
// Fake source port + fault injection wrappers
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Fault {
    None,
    Unavailable,
    FeatureUnavailable,
    TamperClosurePage,
    TamperManifestHeader,
    HugeManifestHeader,
    TamperChunkOnce,
    BusyAfterFirstChunk,
    DuplicateFirstChunk,
    DropLastChunk,
}

#[derive(Clone)]
struct FakeSourcePort {
    inner: Arc<Mutex<FakeSourceInner>>,
}

struct FakeSourceInner {
    client_peer: NodeId,
    servers: BTreeMap<NodeId, Arc<dyn StorePathServePort>>,
    faults: BTreeMap<NodeId, Fault>,
    calls: Vec<String>,
    cancel_after_first_chunk: Option<StorePathCancellation>,
    cancel_node: Option<NodeId>,
    active_chunk_streams: usize,
    max_active_chunk_streams: usize,
    chunk_streams_opened: usize,
    active_manifests: usize,
    max_active_manifests: usize,
    manifest_delay: Option<Duration>,
    busy_chunk_opens: BTreeMap<NodeId, u32>,
    busy_chunk_paths: BTreeMap<String, u32>,
}

impl FakeSourcePort {
    fn new(client_peer: NodeId) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeSourceInner {
                client_peer,
                servers: BTreeMap::new(),
                faults: BTreeMap::new(),
                calls: Vec::new(),
                cancel_after_first_chunk: None,
                cancel_node: None,
                active_chunk_streams: 0,
                max_active_chunk_streams: 0,
                chunk_streams_opened: 0,
                active_manifests: 0,
                max_active_manifests: 0,
                manifest_delay: None,
                busy_chunk_opens: BTreeMap::new(),
                busy_chunk_paths: BTreeMap::new(),
            })),
        }
    }

    fn add_server(&self, node_id: NodeId, server: Arc<dyn StorePathServePort>) {
        self.inner.lock().unwrap().servers.insert(node_id, server);
    }

    fn set_fault(&self, node_id: NodeId, fault: Fault) {
        self.inner.lock().unwrap().faults.insert(node_id, fault);
    }

    fn set_cancel_after_first_chunk(&self, node_id: NodeId, token: StorePathCancellation) {
        let mut inner = self.inner.lock().unwrap();
        inner.cancel_after_first_chunk = Some(token);
        inner.cancel_node = Some(node_id);
    }

    fn calls(&self) -> Vec<String> {
        self.inner.lock().unwrap().calls.clone()
    }

    fn chunk_stream_stats(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.chunk_streams_opened, inner.max_active_chunk_streams)
    }

    fn set_manifest_delay(&self, delay: Duration) {
        self.inner.lock().unwrap().manifest_delay = Some(delay);
    }

    fn set_busy_chunk_opens(&self, node_id: NodeId, count: u32) {
        self.inner
            .lock()
            .unwrap()
            .busy_chunk_opens
            .insert(node_id, count);
    }

    fn set_busy_chunk_opens_for_path(&self, store_path: &str, count: u32) {
        self.inner
            .lock()
            .unwrap()
            .busy_chunk_paths
            .insert(store_path.to_string(), count);
    }

    fn manifest_stats(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.active_manifests, inner.max_active_manifests)
    }
}

enum IndexFault {
    DuplicateFirst,
    DropLast,
}

struct IndexFaultChunkStream {
    inner: Box<dyn StorePathChunkStream>,
    fault: IndexFault,
    duplicated: bool,
    pending: Option<StorePathChunkData>,
    done: bool,
}

impl IndexFaultChunkStream {
    fn new(inner: Box<dyn StorePathChunkStream>, fault: IndexFault) -> Self {
        Self {
            inner,
            fault,
            duplicated: false,
            pending: None,
            done: false,
        }
    }
}

#[async_trait]
impl StorePathChunkStream for IndexFaultChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<StorePathChunkData>, StorePathError> {
        if self.done {
            return Ok(None);
        }
        match self.fault {
            IndexFault::DuplicateFirst => {
                if let Some(duplicate) = self.pending.take() {
                    return Ok(Some(duplicate));
                }
                let chunk = self.inner.next_chunk().await?;
                if let Some(chunk) = &chunk {
                    if !self.duplicated {
                        self.duplicated = true;
                        self.pending = Some(chunk.clone());
                    }
                }
                Ok(chunk)
            }
            IndexFault::DropLast => {
                if self.pending.is_none() {
                    let Some(first) = self.inner.next_chunk().await? else {
                        self.done = true;
                        return Ok(None);
                    };
                    self.pending = Some(first);
                }
                let current = self.pending.take().expect("pending chunk checked");
                match self.inner.next_chunk().await? {
                    Some(next) => {
                        self.pending = Some(next);
                        Ok(Some(current))
                    }
                    None => {
                        self.done = true;
                        Ok(None)
                    }
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        self.inner.close().await
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

struct TamperedChunkStream {
    inner: Box<dyn StorePathChunkStream>,
    tampered: bool,
    cancel_after_first: Option<StorePathCancellation>,
    fail_after_first: bool,
    yielded_first: bool,
    tracker: Option<Arc<Mutex<FakeSourceInner>>>,
}

impl Drop for TamperedChunkStream {
    fn drop(&mut self) {
        if let Some(tracker) = self.tracker.take() {
            let mut inner = tracker.lock().unwrap();
            inner.active_chunk_streams = inner.active_chunk_streams.saturating_sub(1);
        }
    }
}

#[async_trait]
impl StorePathChunkStream for TamperedChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<StorePathChunkData>, StorePathError> {
        if self.fail_after_first && self.yielded_first {
            self.fail_after_first = false;
            return Err(StorePathError::Busy(
                "simulated transient chunk stream busy".into(),
            ));
        }
        tokio::task::yield_now().await;
        let mut chunk = self.inner.next_chunk().await?;
        if let Some(chunk) = chunk.as_mut() {
            self.yielded_first = true;
            if !self.tampered && !chunk.data.is_empty() {
                chunk.data[0] ^= 0xff;
                self.tampered = true;
            }
            if let Some(token) = self.cancel_after_first.take() {
                token.cancel();
            }
        }
        Ok(chunk)
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if let Some(tracker) = self.tracker.take() {
            let mut inner = tracker.lock().unwrap();
            inner.active_chunk_streams = inner.active_chunk_streams.saturating_sub(1);
        }
        self.inner.close().await
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

struct HugeManifestStream {
    header: StorePathManifestHeader,
}

#[async_trait]
impl StorePathManifestStream for HugeManifestStream {
    fn header(&self) -> &StorePathManifestHeader {
        &self.header
    }

    async fn next_page(&mut self) -> Result<Option<StorePathManifestChunkPage>, StorePathError> {
        Err(StorePathError::Protocol(
            "huge malicious header must be rejected before pages".into(),
        ))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        Ok(())
    }
}

struct TamperedManifestStream {
    inner: Box<dyn StorePathManifestStream>,
    header: StorePathManifestHeader,
}

#[async_trait]
impl StorePathManifestStream for TamperedManifestStream {
    fn header(&self) -> &StorePathManifestHeader {
        &self.header
    }

    async fn next_page(&mut self) -> Result<Option<StorePathManifestChunkPage>, StorePathError> {
        self.inner.next_page().await
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        self.inner.close().await
    }
}

struct ManifestActiveGuard {
    inner: Arc<Mutex<FakeSourceInner>>,
}

impl Drop for ManifestActiveGuard {
    fn drop(&mut self) {
        let mut inner = self.inner.lock().unwrap();
        inner.active_manifests = inner.active_manifests.saturating_sub(1);
    }
}

#[async_trait]
impl StorePathSourcePort for FakeSourcePort {
    async fn fetch_closure_page(
        &self,
        source: &StorePathSource,
        request: &StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError> {
        let (server, fault, client_peer) = {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(format!("closure_page:{}", source.node_id));
            (
                inner.servers.get(&source.node_id).cloned(),
                inner
                    .faults
                    .get(&source.node_id)
                    .cloned()
                    .unwrap_or(Fault::None),
                inner.client_peer,
            )
        };
        match fault {
            Fault::Unavailable => return Err(StorePathError::Unavailable("source offline".into())),
            Fault::FeatureUnavailable => {
                return Err(StorePathError::UnavailableFeature(
                    "store-path-v1 not negotiated".into(),
                ))
            }
            Fault::TamperClosurePage => {
                let server =
                    server.ok_or_else(|| StorePathError::Unavailable("missing source".into()))?;
                let mut page = server.closure_page(client_peer, request.clone()).await?;
                if let Some(first) = page.entries.first_mut() {
                    first.nar_hash = NixSha256::of_bytes(b"tampered");
                }
                return Ok(page);
            }
            _ => {}
        }
        let server = server.ok_or_else(|| StorePathError::Unavailable("missing source".into()))?;
        server.closure_page(client_peer, request.clone()).await
    }

    async fn open_manifest_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathManifestRequest,
        _limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
        let (server, fault, client_peer, delay) = {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(format!(
                "manifest:{}:{}",
                source.node_id, request.store_path
            ));
            inner.active_manifests = inner.active_manifests.saturating_add(1);
            if inner.active_manifests > inner.max_active_manifests {
                inner.max_active_manifests = inner.active_manifests;
            }
            (
                inner.servers.get(&source.node_id).cloned(),
                inner
                    .faults
                    .get(&source.node_id)
                    .cloned()
                    .unwrap_or(Fault::None),
                inner.client_peer,
                inner.manifest_delay,
            )
        };
        let _manifest_guard = ManifestActiveGuard {
            inner: self.inner.clone(),
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        match fault {
            Fault::Unavailable => return Err(StorePathError::Unavailable("source offline".into())),
            Fault::FeatureUnavailable => {
                return Err(StorePathError::UnavailableFeature(
                    "store-path-v1 not negotiated".into(),
                ))
            }
            Fault::TamperManifestHeader => {
                let server =
                    server.ok_or_else(|| StorePathError::Unavailable("missing source".into()))?;
                let stream = server.manifest_stream(client_peer, request.clone()).await?;
                let mut header = stream.header().clone();
                header.nar_hash = NixSha256::of_bytes(b"tampered-manifest");
                return Ok(Box::new(TamperedManifestStream {
                    inner: stream,
                    header,
                }) as Box<dyn StorePathManifestStream>);
            }
            Fault::HugeManifestHeader => {
                let header = StorePathManifestHeader {
                    request_id: request.request_id.clone(),
                    scope: request.scope.clone(),
                    version: 1,
                    store_path: request.store_path.clone(),
                    nar_hash: NixSha256::of_bytes(b"malicious-nar"),
                    nar_size: 1,
                    chunking: "fastcdc-v1:64/128/512".into(),
                    references: Vec::new(),
                    deriver: None,
                    ca: None,
                    sigs: Vec::new(),
                    provenance: Default::default(),
                    serving_node_id: client_peer,
                    created_at: now(),
                    manifest_hash: ArtifactHash::of_bytes(b"malicious-manifest"),
                    signature: None,
                    chunk_count: 100_000_000,
                    tier: None,
                };
                return Ok(
                    Box::new(HugeManifestStream { header }) as Box<dyn StorePathManifestStream>
                );
            }
            _ => {}
        }
        let server = server.ok_or_else(|| StorePathError::Unavailable("missing source".into()))?;
        server.manifest_stream(client_peer, request.clone()).await
    }

    async fn open_chunk_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
        let (server, fault, client_peer, cancel, busy) = {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push(format!(
                "chunks:{}:{}",
                source.node_id,
                request.chunks.len()
            ));
            let cancel = if inner.cancel_node == Some(source.node_id) {
                inner.cancel_after_first_chunk.take()
            } else {
                None
            };
            let fault = inner
                .faults
                .get(&source.node_id)
                .cloned()
                .unwrap_or(Fault::None);
            if matches!(fault, Fault::BusyAfterFirstChunk) {
                inner.faults.insert(source.node_id, Fault::None);
            }
            let busy_node =
                inner
                    .busy_chunk_opens
                    .get_mut(&source.node_id)
                    .is_some_and(|remaining| {
                        if *remaining > 0 {
                            *remaining -= 1;
                            true
                        } else {
                            false
                        }
                    });
            let busy_path = inner
                .busy_chunk_paths
                .get_mut(&request.store_path)
                .is_some_and(|remaining| {
                    if *remaining > 0 {
                        *remaining -= 1;
                        true
                    } else {
                        false
                    }
                });
            let busy = busy_node || busy_path;
            (
                inner.servers.get(&source.node_id).cloned(),
                fault,
                inner.client_peer,
                cancel,
                busy,
            )
        };
        if busy {
            return Err(StorePathError::Busy(
                "simulated store export concurrency limit reached".into(),
            ));
        }
        match fault {
            Fault::Unavailable => return Err(StorePathError::Unavailable("source offline".into())),
            Fault::FeatureUnavailable => {
                return Err(StorePathError::UnavailableFeature(
                    "store-path-v1 not negotiated".into(),
                ))
            }
            _ => {}
        }
        let server = server.ok_or_else(|| StorePathError::Unavailable("missing source".into()))?;
        let inner = server.chunks(client_peer, request.clone()).await?;
        let tamper = matches!(fault, Fault::TamperChunkOnce);
        let fail_after_first = matches!(fault, Fault::BusyAfterFirstChunk);
        {
            let mut state = self.inner.lock().unwrap();
            state.chunk_streams_opened += 1;
            state.active_chunk_streams += 1;
            if state.active_chunk_streams > state.max_active_chunk_streams {
                state.max_active_chunk_streams = state.active_chunk_streams;
            }
        }
        let tracker = self.inner.clone();
        let base: Box<dyn StorePathChunkStream> = Box::new(TamperedChunkStream {
            inner,
            tampered: !tamper,
            cancel_after_first: cancel,
            fail_after_first,
            yielded_first: false,
            tracker: Some(tracker),
        });
        Ok(match fault {
            Fault::DuplicateFirstChunk => {
                Box::new(IndexFaultChunkStream::new(base, IndexFault::DuplicateFirst))
                    as Box<dyn StorePathChunkStream>
            }
            Fault::DropLastChunk => {
                Box::new(IndexFaultChunkStream::new(base, IndexFault::DropLast))
                    as Box<dyn StorePathChunkStream>
            }
            _ => base,
        })
    }
}

// ---------------------------------------------------------------------------
// Node kit / service builder
// ---------------------------------------------------------------------------

struct NodeKit {
    _temp: tempfile::TempDir,
    node_id: NodeId,
    keypair: Arc<NodeKeypair>,
    nix: FakeNix,
    gc: FakeGc,
    state: FakeState,
    staging: FakeStaging,
    locks: FakeLocks,
    journal: FakeJournal,
}

impl NodeKit {
    fn new(seed: u8) -> Self {
        let keypair = keypair(seed);
        let node_id = keypair.node_id();
        let temp = tempfile::tempdir().unwrap();
        let nix = FakeNix::new(64 * 1024 * 1024 * 1024);
        let staging = FakeStaging::new(temp.path().join("store-staging"), 0);
        Self {
            _temp: temp,
            node_id,
            keypair,
            nix,
            gc: FakeGc::new(),
            state: FakeState::new(),
            staging,
            locks: FakeLocks::default(),
            journal: FakeJournal::new(),
        }
    }

    fn ports(&self, source: Option<Arc<dyn StorePathSourcePort>>) -> StorePathPorts {
        StorePathPorts {
            nix: Arc::new(self.nix.clone()),
            source,
            serve: None,
            staging: Arc::new(self.staging.clone()),
            gc_leases: Arc::new(self.gc.clone()),
            state: Arc::new(self.state.clone()),
            locks: Arc::new(self.locks.clone()),
        }
    }

    fn service(
        &self,
        options: StoreDistributionOptions,
        source: Option<Arc<dyn StorePathSourcePort>>,
    ) -> Arc<StoreDistributionService> {
        let ports = self.ports(source);
        Arc::new(
            StoreDistributionService::new(ports, options)
                .with_journal(Arc::new(self.journal.clone())),
        )
    }
}

fn limited_limits(paths: StorePathLimits) -> StorePathServiceLimits {
    StorePathServiceLimits {
        paths,
        transfer: Default::default(),
    }
}

fn source_option(node_id: NodeId, ticket: &str) -> StorePathSource {
    StorePathSource {
        node_id,
        ticket: ticket.to_string(),
    }
}

fn server_options(
    kit: &NodeKit,
    trusted_peers: &[NodeId],
    serve_paths: Vec<String>,
) -> StoreDistributionOptions {
    let mut options = StoreDistributionOptions::new(kit.node_id)
        .with_signing_key(kit.keypair.clone())
        .with_serving(true, serve_paths);
    options.trust.trusted_nodes = trusted_peers.to_vec();
    options.trust.require_nix_signatures = false;
    options.local_ticket = Some(format!("fake-ticket-{}", kit.node_id));
    options
}

fn target_options(kit: &NodeKit, trusted_sources: &[NodeId]) -> StoreDistributionOptions {
    let mut options =
        StoreDistributionOptions::new(kit.node_id).with_signing_key(kit.keypair.clone());
    options.trust.trusted_nodes = trusted_sources.to_vec();
    options.trust.require_nix_signatures = false;
    options
}

fn normal_fixture(source: &NodeKit) -> (String, String) {
    let base = source.nix.add_path(
        "base",
        b"base-content-for-store-path-tests",
        &[],
        None,
        None,
    );
    let root = source.nix.add_path(
        "root",
        b"root-content-for-store-path-tests!",
        &[&base],
        None,
        None,
    );
    (base, root)
}

fn fanout_fixture(source: &NodeKit, leaf_count: usize) -> (Vec<String>, String) {
    let mut leaves = Vec::with_capacity(leaf_count);
    for index in 0..leaf_count {
        let name = format!("leaf-{index:02}");
        leaves.push(source.nix.add_path(
            &name,
            format!("leaf-{index}-content").as_bytes(),
            &[],
            None,
            None,
        ));
    }
    let references: Vec<&str> = leaves.iter().map(String::as_str).collect();
    let root = source.nix.add_path(
        "fanout-root",
        b"fanout-root-content",
        &references,
        None,
        None,
    );
    (leaves, root)
}

async fn publish_source(
    source: &NodeKit,
    target_node: NodeId,
    root: &str,
) -> Arc<StoreDistributionService> {
    let mut options = server_options(source, &[target_node], Vec::new());
    options
        .peer_grants
        .insert(target_node, StorePeerGrant::default());
    let service = source.service(options, None);
    service.publish_closure(root, "test", None).await.unwrap();
    service
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cold_pull_imports_dependency_order_and_cleans_temps_and_leases() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());
    let seen_leases = Arc::new(Mutex::new(Vec::new()));
    let seen_leases_hook = seen_leases.clone();
    let gc_for_hook = target.gc.clone();
    target.nix.set_import_hook(Arc::new(move |imported_path| {
        if imported_path.ends_with("-root") {
            seen_leases_hook
                .lock()
                .unwrap()
                .extend(gc_for_hook.active_paths());
        }
    }));
    let target_service = target.target_service_for(&source_port);

    let request = StoreClosurePullRequest {
        sources: vec![source_option(
            source.node_id,
            &format!("fake-ticket-{}", source.node_id),
        )],
        root: root.clone(),
        closure_digest: None,
        idempotency_key: None,
    };
    let report = target_service.pull_closure(request).await.unwrap();
    assert_eq!(report.root, root);
    assert_eq!(report.paths_total, 2);
    assert_eq!(report.paths_missing, 2);
    assert_eq!(report.paths_imported, 2);
    assert_eq!(report.paths_already_present, 0);
    assert_eq!(report.bytes_missing, report.bytes_downloaded);
    assert_eq!(
        report.chunks_downloaded,
        report.chunks_reused + report.chunks_downloaded
    );
    assert!(report.gc_root.is_some());
    assert!(!report.idempotent_replay);
    // Dependency order: base imported before root.
    let order = target.nix.import_order();
    assert_eq!(order, vec![base.clone(), root.clone()]);
    // Source exported only the requested paths (only missing root for
    // manifest/chunk streaming; no whole-closure export).
    let exports = source.nix.exports();
    assert!(!exports.is_empty());
    let export_set: BTreeSet<String> = exports.iter().cloned().collect();
    assert_eq!(export_set, BTreeSet::from([base.clone(), root.clone()]));
    // Only the publication GC-root anchor remains on the source; temporary
    // serving leases were released and the persistent root is on the target.
    assert_eq!(source.gc.active_count(), 1);
    assert_eq!(target.gc.active_count(), 0);
    assert_eq!(target.gc.persistent_roots().len(), 1);
    // The first imported path (base) was pinned by a temporary GC-root lease
    // when the dependent root import started.
    assert!(seen_leases.lock().unwrap().iter().any(|path| path == &base));
    // Staging temp/assembly cleaned; imported chunks purged.
    assert!(target.staging.temp_files().is_empty());
    let stats = target_service.ports().staging.stats().await.unwrap();
    assert_eq!(stats.used_bytes, 0);
}

#[tokio::test]
async fn delta_pull_skips_present_paths_and_exports_only_missing_paths() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (base, root) = normal_fixture(&source);
    // Seed target with base already present (same metadata/NAR).
    let base_meta = source.nix.metadata(&base).unwrap();
    let base_nar = source
        .nix
        .inner
        .lock()
        .unwrap()
        .nars
        .get(&base)
        .unwrap()
        .clone();
    target.nix.insert_conflict(base_meta.clone(), base_nar);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_total, 2);
    assert_eq!(report.paths_already_present, 1);
    assert_eq!(report.paths_missing, 1);
    assert_eq!(report.paths_imported, 1);
    let root_size = source.nix.metadata(&root).unwrap().nar_size;
    assert_eq!(report.bytes_missing, root_size);
    let exports = source.nix.exports();
    assert!(
        exports.iter().all(|path| path == &root),
        "exports: {exports:?}"
    );
    assert_eq!(target.nix.import_order(), vec![root.clone()]);
    // Second pull is fully delta: zero downloads/exports.
    source.nix.clear_exports();
    let report2 = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report2.paths_missing, 0);
    assert_eq!(report2.paths_imported, 0);
    assert_eq!(report2.paths_already_present, 2);
    assert_eq!(report2.bytes_downloaded, 0);
    assert!(source.nix.exports().is_empty());
}

impl NodeKit {
    fn target_service_for(
        &self,
        source_port: &Arc<FakeSourcePort>,
    ) -> Arc<StoreDistributionService> {
        let options = target_options(self, &[]);
        // Trusted sources are added per test via builder when needed; default
        // helper uses all servers registered in the fake port.
        let trusted: Vec<NodeId> = source_port
            .inner
            .lock()
            .unwrap()
            .servers
            .keys()
            .copied()
            .collect();
        let options = StoreDistributionOptions {
            trust: StoreTrustPolicy {
                trusted_nodes: trusted,
                require_nix_signatures: false,
                ..Default::default()
            },
            ..options
        };
        self.service(
            options,
            Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
        )
    }
}

#[tokio::test]
async fn pagination_bounds_and_huge_closure_arithmetic() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let mut refs: Vec<String> = Vec::new();
    for index in 0..5 {
        let name = format!("p{index}");
        let path = source.nix.add_path(
            &name,
            format!("content-{index}-padding").as_bytes(),
            &refs.iter().map(String::as_str).collect::<Vec<_>>(),
            None,
            None,
        );
        refs.push(path);
    }
    let root = refs.last().unwrap().clone();
    let mut source_opts = server_options(&source, &[target.node_id], Vec::new());
    source_opts
        .peer_grants
        .insert(target.node_id, StorePeerGrant::default());
    source_opts.limits = limited_limits(StorePathLimits {
        max_closure_page_entries: 2,
        ..Default::default()
    });
    let source_service = source.service(source_opts, None);
    source_service
        .publish_closure(&root, "test", None)
        .await
        .unwrap();
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let mut options = target_options(&target, &[source.node_id]);
    options.limits = limited_limits(StorePathLimits {
        max_closure_page_entries: 2,
        ..Default::default()
    });
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_total, 5);
    let page_calls = source_port
        .calls()
        .iter()
        .filter(|call| call.starts_with("closure_page:"))
        .count();
    assert_eq!(
        page_calls, 3,
        "5 paths at 2/page should take 3 closure pages"
    );

    // Bounds: max_closure_paths lower than closure size fails typed.
    let target2 = NodeKit::new(3);
    let target2_service = {
        let mut options = target_options(&target2, &[source.node_id]);
        options.limits = limited_limits(StorePathLimits {
            max_closure_paths: 3,
            ..Default::default()
        });
        target2.service(
            options,
            Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
        )
    };
    let err = target2_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.limit");

    // Huge closure arithmetic: >8 GiB totals and staging overhead stay 64-bit.
    let huge_entries = vec![
        entry("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base"),
        StoreClosureEntry {
            nar_size: 12 * 1024 * 1024 * 1024,
            ..entry(&path("big"))
        },
    ];
    let total = nod_application::store_path::fetch_plan::sum_missing_bytes(&huge_entries).unwrap();
    assert!(total > 8 * 1024 * 1024 * 1024);
    let overhead = nod_application::store_path::fetch_plan::staging_overhead(
        &huge_entries
            .iter()
            .map(|item| item.nar_size)
            .collect::<Vec<_>>(),
        2,
    );
    assert!(overhead > total);
}

#[tokio::test]
async fn manifest_trust_nix_signatures_and_ca_exemption_matrix() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (signer, public_key) = nix_signing_key();
    let signed = source
        .nix
        .add_path("signed", b"signed-path-content", &[], None, Some(&signer));
    let ca_digest = NixSha256::of_bytes(b"content-addressed-path");
    let ca_field = format!("fixed:r:{}", ca_digest.to_narinfo());
    let ca_store_path =
        nod_domain::store_path::derive_ca_store_path(&ca_field, "ca-path", &[], ca_digest).unwrap();
    let ca_path = source.nix.add_path_at(
        &ca_store_path,
        b"content-addressed-path",
        &[],
        Some(&ca_field),
        None,
    );
    let root = source.nix.add_path(
        "signed-root",
        b"root-content",
        &[&signed, &ca_path],
        None,
        Some(&signer),
    );
    let mut source_opts = server_options(&source, &[target.node_id], Vec::new());
    source_opts
        .peer_grants
        .insert(target.node_id, StorePeerGrant::default());
    let source_service = source.service(source_opts, None);
    source_service
        .publish_closure(&root, "test", None)
        .await
        .unwrap();
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);

    // Untrusted source is denied before any request.
    let untrusted = target.service(
        {
            let mut options = target_options(&target, &[]);
            options.trust.require_nix_signatures = true;
            options
        },
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = untrusted
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.trust.node");
    assert!(source_port.calls().is_empty());

    // Trusted node + trusted Nix key + CA exempt succeeds.
    let mut trusted_options = target_options(&target, &[source.node_id]);
    trusted_options.trust.require_nix_signatures = true;
    trusted_options.trust.trusted_nix_keys = vec![public_key.clone()];
    let trusted = target.service(
        trusted_options.clone(),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    trusted
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();

    // Untrusted Nix key fails store.trust.nix.
    let target2 = NodeKit::new(3);
    let mut bad_key_options = target_options(&target2, &[source.node_id]);
    bad_key_options.trust.require_nix_signatures = true;
    bad_key_options.trust.trusted_nix_keys = Vec::new();
    let bad_key = target2.service(
        bad_key_options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = bad_key
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.trust.nix");

    // Revoked Nix key wins even when trusted.
    let target3 = NodeKit::new(4);
    let mut revoked_options = target_options(&target3, &[source.node_id]);
    revoked_options.trust.require_nix_signatures = true;
    revoked_options.trust.trusted_nix_keys = vec![public_key.clone()];
    revoked_options.trust.revoked_nix_keys = vec!["test".into()];
    let revoked = target3.service(
        revoked_options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = revoked
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.trust.nix.revoked");

    // CA exemption disabled requires a Nix signature on CA paths.
    let target4 = NodeKit::new(5);
    let mut strict_ca_options = target_options(&target4, &[source.node_id]);
    strict_ca_options.trust.require_nix_signatures = true;
    strict_ca_options.trust.trusted_nix_keys = vec![public_key];
    strict_ca_options.trust.content_addressed_exempt = false;
    let strict_ca = target4.service(
        strict_ca_options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = strict_ca
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.trust.nix");
}

#[tokio::test]
async fn manifest_fetch_enforces_huge_headers_and_configured_chunk_bounds() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());
    source_port.set_fault(source.node_id, Fault::HugeManifestHeader);
    let target_service = target.target_service_for(&source_port);
    let err = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.limit");
    assert!(target.nix.import_order().is_empty());
    assert!(source.nix.exports().is_empty());

    // Configured low chunk/canonical limits reject a normal manifest before
    // downloading chunks or importing.
    let source_port2 = Arc::new(FakeSourcePort::new(target.node_id));
    source_port2.add_server(source.node_id, source_service);
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.paths.max_chunks = 1;
    let limited = target.service(options, Some(source_port2 as Arc<dyn StorePathSourcePort>));
    let err = limited
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root,
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.limit");
    assert!(target.nix.import_order().is_empty());
}

struct RevokedIdentity {
    revoked: BTreeSet<NodeId>,
}

impl StorePathSourceIdentityPort for RevokedIdentity {
    fn verify_source_identity(
        &self,
        source: NodeId,
        _now: Timestamp,
    ) -> Result<(), StorePathError> {
        if self.revoked.contains(&source) {
            return Err(StorePathError::TrustNode(format!(
                "source node {source} is revoked in local identity state"
            )));
        }
        Ok(())
    }
}

#[tokio::test]
async fn idempotency_key_syntax_and_length_are_enforced_consistently() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let ticket = format!("fake-ticket-{}", source.node_id);
    let long_key = "k".repeat(256);
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, &ticket)],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: Some(long_key),
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 2);
    let target2 = NodeKit::new(3);
    let target2_service = target2.target_service_for(&source_port);
    let err = target2_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, &ticket)],
            root,
            closure_digest: None,
            idempotency_key: Some("bad|key".into()),
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.invalid");
}

#[tokio::test]
async fn expired_publication_is_denied_for_path_and_binding_requests() {
    let source = NodeKit::new(1);
    let peer = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let mut options = server_options(&source, &[], Vec::new());
    options
        .peer_grants
        .insert(peer.node_id, StorePeerGrant::default());
    let service = source.service(options, None);
    let reference = service
        .publish_closure(&root, "owner", Some(0))
        .await
        .unwrap();
    assert_eq!(source.gc.active_count(), 1);
    let err = service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "expired-m".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                expected_nar_hash: None,
                closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
                    root: root.clone(),
                    closure_digest: reference.closure_digest,
                }),
                deriver_hint: None,
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.denied");
    let err = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "expired-c".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root,
                manifest_hash: ArtifactHash::of_bytes(b"any"),
                chunks: Vec::new(),
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.denied");
    assert!(service.published_roots().is_empty());
    assert_eq!(source.gc.active_count(), 0);
}

#[tokio::test]
async fn revoked_or_rotated_source_identity_is_rejected_and_falls_back() {
    let source1 = NodeKit::new(1);
    let source2 = NodeKit::new(3);
    let target = NodeKit::new(2);
    let (base, root) = normal_fixture(&source1);
    let base2 = source2.nix.add_path(
        "base",
        b"base-content-for-store-path-tests",
        &[],
        None,
        None,
    );
    let root2 = source2.nix.add_path(
        "root",
        b"root-content-for-store-path-tests!",
        &[&base2],
        None,
        None,
    );
    assert_eq!((base, root.clone()), (base2, root2));
    let service1 = publish_source(&source1, target.node_id, &root).await;
    let service2 = publish_source(&source2, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source1.node_id, service1);
    source_port.add_server(source2.node_id, service2);
    let identity = Arc::new(RevokedIdentity {
        revoked: BTreeSet::from([source1.node_id]),
    });
    let options = target_options(&target, &[source1.node_id, source2.node_id]);
    let fallback = Arc::new(
        StoreDistributionService::new(
            target.ports(Some(source_port.clone() as Arc<dyn StorePathSourcePort>)),
            options,
        )
        .with_source_identity(identity),
    );
    let report = fallback
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
            ],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.source_node_id, Some(source2.node_id));
    assert!(
        !source_port
            .calls()
            .iter()
            .any(|call| call == &format!("closure_page:{}", source1.node_id)),
        "revoked source must not receive a request"
    );
    assert!(!fallback.is_source_quarantined(source1.node_id));

    // With only the revoked source the pull fails with typed trust.node
    // before any transport request or import.
    let target2 = NodeKit::new(4);
    let single_port = Arc::new(FakeSourcePort::new(target2.node_id));
    let service3 = publish_source(&source1, target2.node_id, &root).await;
    single_port.add_server(source1.node_id, service3);
    let single = Arc::new(
        StoreDistributionService::new(
            target2.ports(Some(single_port.clone() as Arc<dyn StorePathSourcePort>)),
            target_options(&target2, &[source1.node_id]),
        )
        .with_source_identity(Arc::new(RevokedIdentity {
            revoked: BTreeSet::from([source1.node_id]),
        })),
    );
    let err = single
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source1.node_id, "fake-ticket-1")],
            root,
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.trust.node");
    assert!(single_port.calls().is_empty());
    assert!(target2.nix.import_order().is_empty());
}

struct DifferentManifestServe {
    inner: Arc<dyn StorePathServePort>,
    keypair: Arc<NodeKeypair>,
}

struct SingleManifestStream {
    header: StorePathManifestHeader,
    page: Option<StorePathManifestChunkPage>,
}

#[async_trait]
impl StorePathManifestStream for SingleManifestStream {
    fn header(&self) -> &StorePathManifestHeader {
        &self.header
    }

    async fn next_page(&mut self) -> Result<Option<StorePathManifestChunkPage>, StorePathError> {
        Ok(self.page.take())
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        Ok(())
    }
}

#[async_trait]
impl StorePathServePort for DifferentManifestServe {
    async fn closure_page(
        &self,
        peer: NodeId,
        request: StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError> {
        self.inner.closure_page(peer, request).await
    }

    async fn manifest_stream(
        &self,
        peer: NodeId,
        request: StorePathManifestRequest,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
        let mut stream = self.inner.manifest_stream(peer, request.clone()).await?;
        let header = stream.header().clone();
        let mut chunks = Vec::new();
        while let Some(page) = stream.next_page().await? {
            chunks.extend(page.chunks);
            if page.complete {
                break;
            }
        }
        stream.close().await?;
        let mut manifest = StorePathManifest {
            version: header.version,
            store_path: header.store_path.clone(),
            nar_hash: header.nar_hash,
            nar_size: header.nar_size,
            chunking: header.chunking.clone(),
            chunks,
            references: header.references.clone(),
            deriver: header.deriver.clone(),
            ca: header.ca.clone(),
            sigs: header.sigs.clone(),
            provenance: header.provenance.clone(),
            serving_node_id: header.serving_node_id,
            signature: header.signature,
            created_at: header.created_at,
        };
        if manifest.nar_size > 1 {
            let first = manifest.nar_size / 2;
            manifest.chunks = vec![
                NarChunk {
                    content_hash: ArtifactHash::of_bytes(b"alternate-chunk-1"),
                    offset: 0,
                    raw_len: first,
                },
                NarChunk {
                    content_hash: ArtifactHash::of_bytes(b"alternate-chunk-2"),
                    offset: first,
                    raw_len: manifest.nar_size - first,
                },
            ];
        } else {
            manifest.chunks = vec![NarChunk {
                content_hash: ArtifactHash::of_bytes(b"alternate-only-chunk"),
                offset: 0,
                raw_len: manifest.nar_size,
            }];
        }
        manifest.signature = None;
        manifest.sign(&self.keypair)?;
        let manifest_hash = manifest.manifest_hash()?;
        let new_header = StorePathManifestHeader {
            request_id: request.request_id.clone(),
            scope: request.scope.clone(),
            version: manifest.version,
            store_path: manifest.store_path.clone(),
            nar_hash: manifest.nar_hash,
            nar_size: manifest.nar_size,
            chunking: manifest.chunking.clone(),
            references: manifest.references.clone(),
            deriver: manifest.deriver.clone(),
            ca: manifest.ca.clone(),
            sigs: manifest.sigs.clone(),
            provenance: manifest.provenance.clone(),
            serving_node_id: manifest.serving_node_id,
            created_at: manifest.created_at,
            manifest_hash,
            signature: manifest.signature,
            chunk_count: manifest.chunks.len() as u64,
            tier: None,
        };
        let page = StorePathManifestChunkPage {
            request_id: request.request_id,
            scope: request.scope,
            store_path: request.store_path,
            manifest_hash,
            page_index: 0,
            chunks: manifest.chunks,
            complete: true,
        };
        Ok(Box::new(SingleManifestStream {
            header: new_header,
            page: Some(page),
        }))
    }

    async fn chunks(
        &self,
        peer: NodeId,
        request: StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
        self.inner.chunks(peer, request).await
    }
}

#[tokio::test]
async fn fallback_manifest_mismatch_quarantines_and_continues_to_third_source() {
    let source1 = NodeKit::new(1);
    let source2 = NodeKit::new(3);
    let source3 = NodeKit::new(5);
    let target = NodeKit::new(2);
    let single = source1
        .nix
        .add_path("single", b"single-path-content", &[], None, None);
    let single2 = source2
        .nix
        .add_path("single", b"single-path-content", &[], None, None);
    let single3 = source3
        .nix
        .add_path("single", b"single-path-content", &[], None, None);
    assert_eq!(single, single2);
    assert_eq!(single, single3);
    let service1 = publish_source(&source1, target.node_id, &single).await;
    let service2 = publish_source(&source2, target.node_id, &single).await;
    let service3 = publish_source(&source3, target.node_id, &single).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source1.node_id, service1);
    source_port.add_server(
        source2.node_id,
        Arc::new(DifferentManifestServe {
            inner: service2,
            keypair: source2.keypair.clone(),
        }),
    );
    source_port.add_server(source3.node_id, service3);
    source_port.set_fault(source1.node_id, Fault::TamperChunkOnce);
    let target_service = target.service(
        target_options(
            &target,
            &[source1.node_id, source2.node_id, source3.node_id],
        ),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
                source_option(source3.node_id, "fake-ticket-5"),
            ],
            root: single.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 1);
    assert_eq!(report.source_node_id, Some(source3.node_id));
    assert!(target_service.is_source_quarantined(source1.node_id));
    assert!(target_service.is_source_quarantined(source2.node_id));
    assert!(!target_service.is_source_quarantined(source3.node_id));
    assert_eq!(target.nix.import_order(), vec![single]);
}

#[tokio::test]
async fn corrupted_sources_fallback_quarantine_and_feature_mismatch() {
    let source1 = NodeKit::new(1);
    let source2 = NodeKit::new(3);
    let target = NodeKit::new(2);
    let (base, root) = normal_fixture(&source1);
    // Mirror the same fixture in source2.
    let base2 = source2.nix.add_path(
        "base",
        b"base-content-for-store-path-tests",
        &[],
        None,
        None,
    );
    assert_eq!(base2, base);
    let root2 = source2.nix.add_path(
        "root",
        b"root-content-for-store-path-tests!",
        &[&base2],
        None,
        None,
    );
    assert_eq!(root2, root);
    let service1 = publish_source(&source1, target.node_id, &root).await;
    let service2 = publish_source(&source2, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source1.node_id, service1);
    source_port.add_server(source2.node_id, service2);
    // Source1 returns a chunk with tampered bytes.
    source_port.set_fault(source1.node_id, Fault::TamperChunkOnce);
    let target_service = target.service(
        target_options(&target, &[source1.node_id, source2.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
            ],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 2);
    assert_eq!(report.source_node_id, Some(source2.node_id));
    assert!(target_service.is_source_quarantined(source1.node_id));
    assert!(!target_service.is_source_quarantined(source2.node_id));

    // Tampered closure page (signature failure) also falls back/quarantines.
    let target2 = NodeKit::new(4);
    source1.nix.clear_exports();
    source_port.set_fault(source1.node_id, Fault::TamperClosurePage);
    let target2_service = target2.service(
        target_options(&target2, &[source1.node_id, source2.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target2_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
            ],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.source_node_id, Some(source2.node_id));
    assert!(target2_service.is_source_quarantined(source1.node_id));

    // Tampered manifest header falls back too.
    let target3 = NodeKit::new(5);
    source_port.set_fault(source1.node_id, Fault::TamperManifestHeader);
    let target3_service = target3.service(
        target_options(&target3, &[source1.node_id, source2.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target3_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
            ],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.source_node_id, Some(source2.node_id));

    // Feature mismatch returns typed store.unavailable.feature when no source
    // can serve.
    let target4 = NodeKit::new(6);
    source_port.set_fault(source1.node_id, Fault::FeatureUnavailable);
    let target4_service = target4.service(
        target_options(&target4, &[source1.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = target4_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source1.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.unavailable.feature");

    // Offline/unavailable source falls back to the next source and is
    // quarantined; with no fallback the failure is typed unavailable.
    let target5 = NodeKit::new(7);
    source_port.set_fault(source1.node_id, Fault::Unavailable);
    let fallback_service = target5.service(
        target_options(&target5, &[source1.node_id, source2.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = fallback_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
            ],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.source_node_id, Some(source2.node_id));
    assert!(fallback_service.is_source_quarantined(source1.node_id));
    let target6 = NodeKit::new(8);
    let offline_service = target6.service(
        target_options(&target6, &[source1.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = offline_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source1.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.unavailable");
}

#[tokio::test]
async fn path_conflict_disk_space_staging_quota_and_bounds_fail_before_transfer() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());
    let target_service = target.target_service_for(&source_port);

    // Conflict: local path has a different NAR hash.
    let mut conflicting = source.nix.metadata(&root).unwrap();
    conflicting.nar_hash = NixSha256::of_bytes(b"different-local-content");
    conflicting.nar_size = 999;
    target
        .nix
        .insert_conflict(conflicting, b"different-local-content".to_vec());
    let err = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.path.conflict");
    assert!(source.nix.exports().is_empty());
    assert!(target.nix.import_order().is_empty());

    // Disk full preflight.
    let target2 = NodeKit::new(3);
    target2.nix.set_available(1);
    let target2_service = target2.service(
        target_options(&target2, &[source.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = target2_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.disk_space");
    assert!(target2.nix.import_order().is_empty());
    assert!(source.nix.exports().is_empty());

    // Staging hard quota fail-closed before download.
    let target3 = NodeKit::new(4);
    let temp = tempfile::tempdir().unwrap();
    let stage = FakeStaging::new(temp.path().join("stage"), 1);
    let ports = StorePathPorts {
        nix: Arc::new(target3.nix.clone()),
        source: Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
        serve: None,
        staging: Arc::new(stage),
        gc_leases: Arc::new(target3.gc.clone()),
        state: Arc::new(target3.state.clone()),
        locks: Arc::new(target3.locks.clone()),
    };
    let service = StoreDistributionService::new(ports, target_options(&target3, &[source.node_id]))
        .with_journal(Arc::new(target3.journal.clone()));
    let err = service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.staging.quota");
    assert!(source.nix.exports().is_empty());

    // Supply too many sources -> typed limit before network.
    let request = StoreClosurePullRequest {
        sources: (0..9)
            .map(|index| source_option(source.node_id, &format!("fake-ticket-{index}")))
            .collect(),
        root: root.clone(),
        closure_digest: None,
        idempotency_key: None,
    };
    let err = target_service.pull_closure(request).await.err().unwrap();
    assert_eq!(err.code(), "store.limit");
}

#[tokio::test]
async fn local_closure_verification_ignores_deriver_and_rejects_content_mismatches() {
    let source = NodeKit::new(11);
    let target = NodeKit::new(12);
    let base = source
        .nix
        .add_path("verify-base", b"verify-base-content", &[], None, None);
    let root = source
        .nix
        .add_path("verify-root", b"verify-root-content", &[&base], None, None);
    let mut expected_base = source.nix.metadata(&base).unwrap().to_closure_entry();
    expected_base.deriver = Some(format!("{ROOT_PREFIX}verify-base.drv"));
    let mut expected_root = source.nix.metadata(&root).unwrap().to_closure_entry();
    expected_root.deriver = Some(format!("{ROOT_PREFIX}verify-root.drv"));
    let expected = vec![expected_base, expected_root];
    let limits = StorePathLimits::default();

    target
        .nix
        .add_path("verify-base", b"verify-base-content", &[], None, None);
    target
        .nix
        .add_path("verify-root", b"verify-root-content", &[&base], None, None);
    // Local Nix store DB deriver metadata is optional provenance: an
    // unknown-deriver local path or a different recorded deriver must not
    // fail content verification when NAR hash/size, references and CA match.
    target
        .nix
        .edit_metadata(&base, |metadata| metadata.deriver = None);
    target.nix.edit_metadata(&root, |metadata| {
        metadata.deriver = Some(format!("{ROOT_PREFIX}different-verify-root.drv"));
    });
    verify_local_closure(&target.nix, &root, &expected, &limits)
        .await
        .unwrap();

    let root_hash = expected[1].nar_hash;
    let root_size = expected[1].nar_size;
    // NAR hash mismatch.
    target.nix.edit_metadata(&root, |metadata| {
        metadata.nar_hash = NixSha256::of_bytes(b"different-verify-root-content");
    });
    let err = verify_local_closure(&target.nix, &root, &expected, &limits)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.path.conflict");
    target
        .nix
        .edit_metadata(&root, |metadata| metadata.nar_hash = root_hash);

    // NAR size mismatch.
    target
        .nix
        .edit_metadata(&root, |metadata| metadata.nar_size = root_size + 1);
    let err = verify_local_closure(&target.nix, &root, &expected, &limits)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.path.conflict");
    target
        .nix
        .edit_metadata(&root, |metadata| metadata.nar_size = root_size);

    // Reference mismatch with the same requisites path set (a cycle keeps the
    // same two paths, so only metadata comparison catches it).
    target.nix.edit_metadata(&base, |metadata| {
        metadata.references = vec![root.clone()];
    });
    let err = verify_local_closure(&target.nix, &root, &expected, &limits)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.path.conflict");
    target
        .nix
        .edit_metadata(&base, |metadata| metadata.references.clear());

    // CA mismatch: a valid CA-bearing local path differs from the expected
    // closure entry which has no CA field.
    let ca_content = b"verify-ca-content";
    let ca_hash = NixSha256::of_bytes(ca_content);
    let ca = format!("fixed:r:{}", ca_hash.to_narinfo());
    let ca_path = derive_ca_store_path(&ca, "verify-ca", &[], ca_hash).unwrap();
    let ca_target = NodeKit::new(13);
    ca_target.nix.insert_conflict(
        StorePathMetadata {
            store_path: ca_path.clone(),
            nar_hash: ca_hash,
            nar_size: ca_content.len() as u64,
            references: Vec::new(),
            deriver: None,
            ca: Some(ca),
            signatures: Vec::new(),
        },
        ca_content.to_vec(),
    );
    let expected_ca = StoreClosureEntry {
        path: ca_path.clone(),
        references: Vec::new(),
        deriver: None,
        nar_hash: ca_hash,
        nar_size: ca_content.len() as u64,
        sigs: Vec::new(),
        ca: None,
        content_addressed: false,
    };
    let err = verify_local_closure(&ca_target.nix, &ca_path, &[expected_ca], &limits)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.path.conflict");
}

#[tokio::test]
async fn pull_finalize_accepts_local_deriver_provenance_difference() {
    let source = NodeKit::new(21);
    let target = NodeKit::new(22);
    let base = source.nix.add_path(
        "pull-deriver-base",
        b"pull-deriver-base-content",
        &[],
        None,
        None,
    );
    let root = source.nix.add_path(
        "pull-deriver-root",
        b"pull-deriver-root-content",
        &[&base],
        None,
        None,
    );
    source.nix.edit_metadata(&base, |metadata| {
        metadata.deriver = Some(format!("{ROOT_PREFIX}pull-deriver-base.drv"));
    });
    source.nix.edit_metadata(&root, |metadata| {
        metadata.deriver = Some(format!("{ROOT_PREFIX}pull-deriver-root.drv"));
    });
    let source_service = publish_source(&source, target.node_id, &root).await;
    // Seed the target with base already present and matching NAR/refs/CA but
    // unknown-deriver; root still transfers and is imported normally.
    let base_meta = source.nix.metadata(&base).unwrap();
    let base_nar = source
        .nix
        .inner
        .lock()
        .unwrap()
        .nars
        .get(&base)
        .unwrap()
        .clone();
    target.nix.insert_conflict(base_meta, base_nar);
    target
        .nix
        .edit_metadata(&base, |metadata| metadata.deriver = None);
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_total, 2);
    assert_eq!(report.paths_already_present, 1);
    assert_eq!(report.paths_imported, 1);
    assert_eq!(target.nix.metadata(&base).unwrap().deriver, None);
    assert_eq!(
        target.nix.metadata(&root).unwrap().deriver,
        Some(format!("{ROOT_PREFIX}pull-deriver-root.drv"))
    );
}

#[tokio::test]
async fn pull_finalize_rejects_local_reference_and_ca_conflicts() {
    // Reference mismatch: the closure path set is unchanged (base <-> root
    // cycle), so only the final metadata comparison detects it.
    let source = NodeKit::new(23);
    let target = NodeKit::new(24);
    let base = source
        .nix
        .add_path("pull-refs-base", b"pull-refs-base-content", &[], None, None);
    let root = source.nix.add_path(
        "pull-refs-root",
        b"pull-refs-root-content",
        &[&base],
        None,
        None,
    );
    let source_service = publish_source(&source, target.node_id, &root).await;
    let base_meta = source.nix.metadata(&base).unwrap();
    let base_nar = source
        .nix
        .inner
        .lock()
        .unwrap()
        .nars
        .get(&base)
        .unwrap()
        .clone();
    target.nix.insert_conflict(base_meta, base_nar);
    target.nix.edit_metadata(&base, |metadata| {
        metadata.references = vec![root.clone()];
    });
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let err = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.path.conflict");
    assert_eq!(target.nix.import_order(), vec![root]);

    // CA mismatch: the local root has the same NAR/refs and a valid CA field,
    // while the signed closure entry has no CA field.
    let ca_content = b"pull-ca-content";
    let ca_hash = NixSha256::of_bytes(ca_content);
    let ca = format!("fixed:r:{}", ca_hash.to_narinfo());
    let ca_path = derive_ca_store_path(&ca, "pull-ca", &[], ca_hash).unwrap();
    let ca_source = NodeKit::new(25);
    let ca_target = NodeKit::new(26);
    ca_source.nix.insert_conflict(
        StorePathMetadata {
            store_path: ca_path.clone(),
            nar_hash: ca_hash,
            nar_size: ca_content.len() as u64,
            references: Vec::new(),
            deriver: None,
            ca: None,
            signatures: Vec::new(),
        },
        ca_content.to_vec(),
    );
    let ca_source_service = publish_source(&ca_source, ca_target.node_id, &ca_path).await;
    ca_target.nix.insert_conflict(
        StorePathMetadata {
            store_path: ca_path.clone(),
            nar_hash: ca_hash,
            nar_size: ca_content.len() as u64,
            references: Vec::new(),
            deriver: None,
            ca: Some(ca),
            signatures: Vec::new(),
        },
        ca_content.to_vec(),
    );
    let ca_port = Arc::new(FakeSourcePort::new(ca_target.node_id));
    ca_port.add_server(ca_source.node_id, ca_source_service);
    let ca_target_service = ca_target.target_service_for(&ca_port);
    let err = ca_target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                ca_source.node_id,
                &format!("fake-ticket-{}", ca_source.node_id),
            )],
            root: ca_path,
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.path.conflict");
    assert!(ca_target.nix.import_order().is_empty());
}

#[tokio::test]
async fn cancellation_keeps_staged_chunks_and_restart_resumes() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let base = source
        .nix
        .add_path("base", b"base-content-0123456789abcdef", &[], None, None);
    let root = source.nix.add_path(
        "root",
        b"root-content-fedcba9876543210",
        &[&base],
        None,
        None,
    );
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let cancel = StorePathCancellation::new();
    source_port.set_cancel_after_first_chunk(source.node_id, cancel.clone());
    let request = StoreClosurePullRequest {
        sources: vec![source_option(
            source.node_id,
            &format!("fake-ticket-{}", source.node_id),
        )],
        root: root.clone(),
        closure_digest: None,
        idempotency_key: Some("cancel-key".into()),
    };
    let err = target_service
        .pull_closure_controlled(request.clone(), cancel, None)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.cancelled");
    assert_eq!(target.nix.import_order().len(), 0);
    // Coalesced first chunk staged and kept for TTL resume; temp cleaned.
    assert!(target_service.ports().staging.stats().await.unwrap().chunks >= 1);
    assert_eq!(target.gc.active_count(), 0);
    assert!(target.staging.temp_files().is_empty());

    // Simulate crash debris + restart service over the same state/staging.
    let orphan = target_service
        .ports()
        .staging
        .create_temp_path("orphan")
        .await
        .unwrap();
    std::fs::write(&orphan, b"crash debris").unwrap();
    let stale_lease = target
        .gc
        .register_export_lease(&path("stale"))
        .await
        .unwrap();
    assert_eq!(target.gc.active_count(), 1);
    let restarted = target.target_service_for(&source_port);
    restarted.initialize().await.unwrap();
    assert!(!orphan.exists());
    assert_eq!(target.gc.active_count(), 0);
    let _ = stale_lease;

    source.nix.clear_exports();
    let report = restarted
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: Some("resume-key".into()),
        })
        .await
        .unwrap();
    assert!(report.paths_imported >= 1);
    assert!(report.chunks_reused >= 1);
    assert!(report.chunks_downloaded < report.bytes_missing);
}

#[tokio::test]
async fn idempotency_replay_conflict_no_secrets_and_concurrent_pulls() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let ticket = format!("fake-ticket-{}", source.node_id);
    let request = StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, &ticket)],
        root: root.clone(),
        closure_digest: None,
        idempotency_key: Some("deploy-1".into()),
    };
    let first = target_service.pull_closure(request.clone()).await.unwrap();
    assert!(!first.idempotent_replay);
    source.nix.clear_exports();
    let replay = target_service.pull_closure(request).await.unwrap();
    assert!(replay.idempotent_replay);
    assert_eq!(replay.closure_digest, first.closure_digest);
    assert_eq!(replay.paths_imported, first.paths_imported);
    assert!(source.nix.exports().is_empty());

    // Same key with a different request -> conflict.
    let conflict_request = StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, &ticket)],
        root: base.clone(),
        closure_digest: None,
        idempotency_key: Some("deploy-1".into()),
    };
    let err = target_service
        .pull_closure(conflict_request)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.conflict");

    // No secrets (source tickets) in persisted state or journal snapshots.
    let ticket_marker = ticket.clone();
    for saved in target
        .state
        .saves()
        .into_iter()
        .chain(target.journal.saves())
    {
        assert!(
            !saved.contains(&ticket_marker),
            "saved state leaked ticket: {saved}"
        );
        assert!(!saved.to_ascii_lowercase().contains("private_key"));
    }

    // Concurrent pulls of the same root on a fresh target: single import.
    let target2 = NodeKit::new(4);
    let target2_service = target2.target_service_for(&source_port);
    source.nix.clear_exports();
    let req_a = StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, &ticket)],
        root: root.clone(),
        closure_digest: None,
        idempotency_key: None,
    };
    let req_b = req_a.clone();
    let (a, b) = tokio::join!(
        target2_service.pull_closure(req_a),
        target2_service.pull_closure(req_b)
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.paths_total, 2);
    assert_eq!(b.paths_total, 2);
    assert_eq!(target2.nix.import_order().len(), 2, "paths imported once");
    // Source exported only the requested store paths, never a closure export.
    let exports: BTreeSet<String> = source.nix.exports().into_iter().collect();
    assert_eq!(exports, BTreeSet::from([base.clone(), root.clone()]));
}

#[tokio::test]
async fn parallel_chunk_streams_are_bounded_and_request_batches_resume() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let content: Vec<u8> = (0..100u32).map(|index| (index % 251) as u8).collect();
    let base = source.nix.add_path("base", b"base", &[], None, None);
    let root = source
        .nix
        .add_path("parallel-root", &content, &[&base], None, None);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.paths.max_chunk_request_entries = 4;
    options.limits.transfer.max_parallel_chunks = 2;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 2);
    let (opened, peak) = source_port.chunk_stream_stats();
    assert!(
        peak <= 2,
        "peak concurrent chunk streams {peak} exceeded cap"
    );
    assert_eq!(
        peak, 2,
        "expected bounded parallel chunk streams to overlap"
    );
    // base (1 chunk) + root (25 chunks at 4 per request -> 7 streams).
    assert_eq!(opened, 8, "opened chunk streams: {opened}");
}

#[tokio::test]
async fn capacity_busy_requeues_path_with_bounded_backoff() {
    let source = NodeKit::new(41);
    let target = NodeKit::new(42);
    let content: Vec<u8> = (0..100u32).map(|index| (index % 251) as u8).collect();
    let root = source
        .nix
        .add_path("busy-retry-root", &content, &[], None, None);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    // Consume the inline retry budget (initial attempt + retry_attempts = 3
    // opens) before capacity frees, forcing bounded backoff and a path-level
    // capacity retry instead of a hard store.busy failure.
    source_port.set_busy_chunk_opens(source.node_id, 3);
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_chunks = 1;
    options.limits.transfer.retry_attempts = 2;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let started = std::time::Instant::now();
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 1);
    assert_eq!(report.paths_total, 1);
    assert_eq!(target.nix.import_order(), vec![root]);
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "capacity retries must back off instead of spinning: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn parallel_path_busy_retries_without_aborting_sibling_path() {
    let source = NodeKit::new(43);
    let target = NodeKit::new(44);
    let busy_leaf = source
        .nix
        .add_path("busy-leaf", b"busy-leaf-content", &[], None, None);
    let sibling_leaf =
        source
            .nix
            .add_path("sibling-leaf", b"sibling-leaf-content", &[], None, None);
    let root = source.nix.add_path(
        "parallel-busy-root",
        b"parallel-busy-root-content",
        &[&busy_leaf, &sibling_leaf],
        None,
        None,
    );
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_busy_chunk_opens_for_path(&busy_leaf, 3);
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_paths = 2;
    options.limits.transfer.max_parallel_chunks = 1;
    options.limits.transfer.retry_attempts = 2;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_total, 3);
    assert_eq!(report.paths_imported, 3);
    let order = target.nix.import_order();
    assert_eq!(order.len(), 3);
    assert_eq!(order.last(), Some(&root));
    assert!(order.contains(&busy_leaf));
    assert!(order.contains(&sibling_leaf));
    assert_eq!(target.gc.active_count(), 0);
    let stats = target_service.ports().staging.stats().await.unwrap();
    assert_eq!(stats.used_bytes, 0);
}

#[tokio::test]
async fn partial_wave_progress_retries_remaining_chunks_after_transient_busy() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let content: Vec<u8> = (0..100u32).map(|index| (index % 251) as u8).collect();
    let root = source
        .nix
        .add_path("partial-root", &content, &[], None, None);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_fault(source.node_id, Fault::BusyAfterFirstChunk);
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.paths.max_chunk_request_entries = 4;
    options.limits.transfer.max_parallel_chunks = 2;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 1);
    assert_eq!(target.nix.import_order(), vec![root]);
}

#[tokio::test]
async fn dropping_serving_streams_releases_leases_concurrency_and_temp_files() {
    let source = NodeKit::new(31);
    let peer = NodeKit::new(32);
    let (_base, root) = normal_fixture(&source);
    let mut options = server_options(&source, &[], Vec::new());
    options.max_concurrent_exports = 1;
    options
        .peer_grants
        .insert(peer.node_id, StorePeerGrant::default());
    let service = source.service(options, None);
    let reference = service.publish_closure(&root, "owner", None).await.unwrap();
    let publication_anchor = source.gc.active_count();
    assert_eq!(publication_anchor, 1);
    let binding = nod_domain::store_path::StoreClosureBinding {
        root: root.clone(),
        closure_digest: reference.closure_digest,
    };
    let manifest_request = StorePathManifestRequest {
        request_id: "drop-m".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        store_path: root.clone(),
        expected_nar_hash: None,
        closure_binding: Some(binding),
        deriver_hint: None,
    };
    {
        let stream = service
            .manifest_stream(peer.node_id, manifest_request)
            .await
            .unwrap();
        assert_eq!(source.gc.active_count(), publication_anchor + 1);
        drop(stream);
        for _ in 0..10 {
            if source.gc.active_count() == publication_anchor {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(source.gc.active_count(), publication_anchor);
    }
    let mut stream = service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "drop-m2".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                expected_nar_hash: None,
                closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
                    root: root.clone(),
                    closure_digest: reference.closure_digest,
                }),
                deriver_hint: None,
            },
        )
        .await
        .unwrap();
    let manifest_hash = stream.header().manifest_hash;
    stream.close().await.unwrap();
    {
        let chunks = service
            .chunks(
                peer.node_id,
                StorePathChunkRequest {
                    request_id: "drop-c".into(),
                    scope: nod_domain::store_path::StorePathScope::Core,
                    store_path: root,
                    manifest_hash,
                    chunks: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(source.gc.active_count(), publication_anchor + 1);
        assert!(!source.staging.temp_files().is_empty());
        drop(chunks);
        for _ in 0..10 {
            if source.gc.active_count() == publication_anchor {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(source.gc.active_count(), publication_anchor);
        // Drop removes temp synchronously; permit is released on drop.
        assert!(source.staging.temp_files().is_empty());
    }
    // Export concurrency permit is available again.
    let mut again = service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "drop-m3".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
                expected_nar_hash: None,
                closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
                    root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
                    closure_digest: reference.closure_digest,
                }),
                deriver_hint: None,
            },
        )
        .await
        .unwrap();
    again.close().await.unwrap();
}

#[tokio::test]
async fn serving_denial_events_and_global_rate_limits_are_bounded() {
    let source = NodeKit::new(21);
    let peer = NodeKit::new(22);
    let (_base, root) = normal_fixture(&source);
    let events = Arc::new(OpsRecordingEvents::default());
    let mut options = server_options(&source, &[], Vec::new());
    // No peer grant: each request is denied. Denial events must be bounded
    // (same/next second budget), not emitted once per request.
    let service = StoreDistributionService::new(source.ports(None), options.clone())
        .with_journal(Arc::new(source.journal.clone()))
        .with_event_sink(events.clone());
    service.publish_closure(&root, "owner", None).await.unwrap();
    for index in 0..100 {
        let err = service
            .closure_page(
                peer.node_id,
                StoreClosurePageRequest {
                    request_id: format!("deny-{index}"),
                    root: root.clone(),
                    closure_digest: None,
                    offset: 0,
                    limit: Some(1),
                },
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.code(), "store.denied");
    }
    let denied_events = events
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, Event::StorePathDenied { .. }))
        .count();
    assert!(
        (1..=2).contains(&denied_events),
        "denied event flood was not bounded: {denied_events}"
    );

    // Global rate cap is applied before denial accounting/events: after the
    // first request, additional denied requests are rate-limited without
    // emitting more denial events.
    let events2 = Arc::new(OpsRecordingEvents::default());
    options.max_requests_per_sec = 1;
    let limited = StoreDistributionService::new(source.ports(None), options)
        .with_journal(Arc::new(source.journal.clone()))
        .with_event_sink(events2.clone());
    limited.publish_closure(&root, "owner", None).await.unwrap();
    let mut saw_rate_limited = false;
    for index in 0..10 {
        let err = limited
            .closure_page(
                peer.node_id,
                StoreClosurePageRequest {
                    request_id: format!("limited-{index}"),
                    root: root.clone(),
                    closure_digest: None,
                    offset: 0,
                    limit: Some(1),
                },
            )
            .await
            .err()
            .unwrap();
        if err.code() == "store.rate_limited" {
            saw_rate_limited = true;
        } else {
            assert_eq!(err.code(), "store.denied");
        }
    }
    assert!(saw_rate_limited);
    let denied_events2 = events2
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, Event::StorePathDenied { .. }))
        .count();
    assert!(denied_events2 <= 2, "denied events: {denied_events2}");
}

#[tokio::test]
async fn serving_membership_index_avoids_repeated_closure_queries_and_fails_closed_on_stale_roots()
{
    let source = NodeKit::new(11);
    let peer = NodeKit::new(12);
    let (base, root) = normal_fixture(&source);
    let mut options = server_options(&source, &[], Vec::new());
    options
        .peer_grants
        .insert(peer.node_id, StorePeerGrant::default());
    let service = source.service(options, None);
    let reference = service.publish_closure(&root, "owner", None).await.unwrap();
    let queries_after_publish = source.nix.closure_queries();
    assert_eq!(queries_after_publish, 1);

    let binding = nod_domain::store_path::StoreClosureBinding {
        root: root.clone(),
        closure_digest: reference.closure_digest,
    };
    // Closure pages are served from the precomputed publication membership
    // snapshot with bounded page work and no full closure rescan.
    for offset in 0..2u64 {
        let page = service
            .closure_page(
                peer.node_id,
                StoreClosurePageRequest {
                    request_id: format!("page-{offset}"),
                    root: root.clone(),
                    closure_digest: Some(reference.closure_digest),
                    offset,
                    limit: Some(1),
                },
            )
            .await
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        page.verify_signature().unwrap();
    }
    assert_eq!(source.nix.closure_queries(), queries_after_publish);
    // Repeated manifest and chunk requests use the derived membership index
    // and must not re-query the full local closure.
    for request_index in 0..3 {
        let request = StorePathManifestRequest {
            request_id: format!("m-{request_index}"),
            scope: nod_domain::store_path::StorePathScope::Core,
            store_path: base.clone(),
            expected_nar_hash: None,
            closure_binding: Some(binding.clone()),
            deriver_hint: None,
        };
        let mut manifest_stream = service
            .manifest_stream(peer.node_id, request)
            .await
            .unwrap();
        let header = manifest_stream.header().clone();
        while manifest_stream.next_page().await.unwrap().is_some() {}
        manifest_stream.close().await.unwrap();
        let mut chunks = service
            .chunks(
                peer.node_id,
                StorePathChunkRequest {
                    request_id: format!("c-{request_index}"),
                    scope: nod_domain::store_path::StorePathScope::Core,
                    store_path: base.clone(),
                    manifest_hash: header.manifest_hash,
                    chunks: Vec::new(),
                },
            )
            .await
            .unwrap();
        while chunks.next_chunk().await.unwrap().is_some() {}
        chunks.close().await.unwrap();
    }
    // Chunk request without a binding also uses the bounded membership index.
    let mut bound_stream = service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "m-root".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                expected_nar_hash: None,
                closure_binding: Some(binding),
                deriver_hint: None,
            },
        )
        .await
        .unwrap();
    let root_manifest_hash = bound_stream.header().manifest_hash;
    bound_stream.close().await.unwrap();
    let mut unbounded_chunks = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "c-root".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                manifest_hash: root_manifest_hash,
                chunks: Vec::new(),
            },
        )
        .await
        .unwrap();
    while unbounded_chunks.next_chunk().await.unwrap().is_some() {}
    unbounded_chunks.close().await.unwrap();
    assert_eq!(
        source.nix.closure_queries(),
        queries_after_publish,
        "manifest/chunk authorization must not scan the full closure"
    );

    // A changed member path invalidates the published membership and fails
    // closed without falling back to a full closure scan.
    source
        .nix
        .update_content(&base, b"changed-base-content-for-stale-root");
    let err = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "c-stale".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: base.clone(),
                manifest_hash: ArtifactHash::of_bytes(b"any"),
                chunks: Vec::new(),
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.closure.stale");
    assert_eq!(source.nix.closure_queries(), queries_after_publish);
    // Invalidated membership stays fail-closed for manifest requests.
    let err = service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "m-after-stale".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                expected_nar_hash: None,
                closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
                    root: root.clone(),
                    closure_digest: reference.closure_digest,
                }),
                deriver_hint: None,
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.closure.stale");
    assert_eq!(source.nix.closure_queries(), queries_after_publish);

    // Republishing rebuilds the index once; collection of the root is again
    // detected fail-closed without a full closure scan.
    let republished = service.publish_closure(&root, "owner", None).await.unwrap();
    assert_ne!(republished.closure_digest, reference.closure_digest);
    let queries_after_republish = source.nix.closure_queries();
    assert_eq!(queries_after_republish, queries_after_publish + 1);
    source.nix.remove_path(&root);
    let err = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "c-collected".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                manifest_hash: ArtifactHash::of_bytes(b"any"),
                chunks: Vec::new(),
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.closure.stale");
    assert_eq!(source.nix.closure_queries(), queries_after_republish);
}

#[tokio::test]
async fn concurrent_chunk_streams_share_one_path_export() {
    let source = NodeKit::new(1);
    let peer = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let mut options = server_options(&source, &[], Vec::new());
    options.max_concurrent_exports = 2;
    options
        .peer_grants
        .insert(peer.node_id, StorePeerGrant::default());
    let service = source.service(options, None);
    let reference = service.publish_closure(&root, "owner", None).await.unwrap();
    let mut manifest = service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "shared-m".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                expected_nar_hash: None,
                closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
                    root: root.clone(),
                    closure_digest: reference.closure_digest,
                }),
                deriver_hint: None,
            },
        )
        .await
        .unwrap();
    let manifest_hash = manifest.header().manifest_hash;
    manifest.close().await.unwrap();
    assert!(source.staging.temp_files().is_empty());
    let exports_before = source.nix.exports().len();
    let request = StorePathChunkRequest {
        request_id: "shared-c1".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        store_path: root.clone(),
        manifest_hash,
        chunks: Vec::new(),
    };
    let mut first = service.chunks(peer.node_id, request.clone()).await.unwrap();
    let mut second = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "shared-c2".into(),
                ..request
            },
        )
        .await
        .unwrap();
    assert_eq!(
        source.nix.exports().len(),
        exports_before + 1,
        "parallel chunk streams must share one exported NAR"
    );
    assert!(!source.staging.temp_files().is_empty());
    while first.next_chunk().await.unwrap().is_some() {}
    first.close().await.unwrap();
    assert!(
        !source.staging.temp_files().is_empty(),
        "export remains while another stream uses it"
    );
    while second.next_chunk().await.unwrap().is_some() {}
    second.close().await.unwrap();
    assert!(source.staging.temp_files().is_empty());
}

#[tokio::test]
async fn serving_pages_manifests_chunks_auth_limits_cache_and_publication() {
    let source = NodeKit::new(1);
    let peer = NodeKit::new(9);
    let (base, root) = normal_fixture(&source);
    let mut options = server_options(&source, &[], Vec::new());
    options.max_concurrent_exports = 2;
    options.manifest_cache_entries = 1;
    options
        .peer_grants
        .insert(peer.node_id, StorePeerGrant::default());
    let service = source.service(options, None);
    let reference = service.publish_closure(&root, "owner", None).await.unwrap();
    assert_eq!(reference.root, root);
    assert_eq!(reference.source_node_id, source.node_id);

    // Closure pages paginate with signatures and release export leases.
    let page1 = service
        .closure_page(
            peer.node_id,
            StoreClosurePageRequest {
                request_id: "p1".into(),
                root: root.clone(),
                closure_digest: Some(reference.closure_digest),
                offset: 0,
                limit: Some(1),
            },
        )
        .await
        .unwrap();
    assert_eq!(page1.entries.len(), 1);
    assert!(!page1.complete);
    assert_eq!(page1.next_offset, Some(1));
    assert_eq!(page1.total_paths, 2);
    page1.verify_signature().unwrap();
    let page2 = service
        .closure_page(
            peer.node_id,
            StoreClosurePageRequest {
                request_id: "p1".into(),
                root: root.clone(),
                closure_digest: Some(reference.closure_digest),
                offset: 1,
                limit: Some(1),
            },
        )
        .await
        .unwrap();
    assert_eq!(page2.entries.len(), 1);
    assert!(page2.complete);
    assert_eq!(page2.entries[0].path, root);
    page2.verify_signature().unwrap();
    let publication_anchor = source.gc.active_count();
    assert_eq!(publication_anchor, 1);
    // Stale digest on closure page request fails.
    let err = service
        .closure_page(
            peer.node_id,
            StoreClosurePageRequest {
                request_id: "p1".into(),
                root: root.clone(),
                closure_digest: Some(ArtifactHash::of_bytes(b"stale")),
                offset: 0,
                limit: Some(1),
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.closure.stale");

    // Manifest stream: header + descriptor pages, exported only for the
    // requested path (cache miss) and lease released on close.
    let binding = nod_domain::store_path::StoreClosureBinding {
        root: root.clone(),
        closure_digest: reference.closure_digest,
    };
    let manifest_request = StorePathManifestRequest {
        request_id: "m1".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        store_path: root.clone(),
        expected_nar_hash: None,
        closure_binding: Some(binding.clone()),
        deriver_hint: None,
    };
    let mut stream = service
        .manifest_stream(peer.node_id, manifest_request.clone())
        .await
        .unwrap();
    // A temporary export GC-root lease is held while the manifest stream is
    // open and released on close (even on cache hit).
    assert_eq!(source.gc.active_count(), publication_anchor + 1);
    let header = stream.header().clone();
    let mut chunks = Vec::new();
    while let Some(page) = stream.next_page().await.unwrap() {
        chunks.extend(page.chunks);
        if page.complete {
            break;
        }
    }
    stream.close().await.unwrap();
    assert_eq!(chunks.len() as u64, header.chunk_count);
    let chunk_total = chunks.len();
    let manifest = header
        .reconstruct(chunks, &service.options().limits.paths)
        .unwrap();
    manifest.verify_signature().unwrap();
    let manifest_hash = manifest.manifest_hash().unwrap();
    assert_eq!(source.gc.active_count(), publication_anchor);
    // Cache hit: second manifestation does not export again.
    let export_count = source.nix.exports().len();
    let mut stream2 = service
        .manifest_stream(peer.node_id, manifest_request.clone())
        .await
        .unwrap();
    assert_eq!(source.gc.active_count(), publication_anchor + 1);
    let header2 = stream2.header().clone();
    stream2.close().await.unwrap();
    assert_eq!(source.gc.active_count(), publication_anchor);
    assert_eq!(header2.manifest_hash, manifest_hash);
    assert_eq!(source.nix.exports().len(), export_count);

    // Chunk stream subset/all: verify bytes and temp/lease cleanup on close.
    let chunk_request = StorePathChunkRequest {
        request_id: "c1".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        store_path: root.clone(),
        manifest_hash,
        chunks: Vec::new(),
    };
    let mut chunk_stream = service
        .chunks(peer.node_id, chunk_request.clone())
        .await
        .unwrap();
    assert_eq!(source.gc.active_count(), publication_anchor + 1);
    let mut chunk_count = 0usize;
    while let Some(chunk) = chunk_stream.next_chunk().await.unwrap() {
        assert_eq!(chunk.store_path, root);
        assert_eq!(chunk.request_id, "c1");
        chunk_count += 1;
    }
    chunk_stream.close().await.unwrap();
    assert_eq!(chunk_count, chunk_total);
    assert_eq!(source.gc.active_count(), publication_anchor);
    assert!(source.staging.temp_files().is_empty());
    // Invalid chunk index and mismatched manifest hash fail typed.
    let err = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "c2".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                manifest_hash,
                chunks: vec![999],
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.chunk");
    let err = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "c3".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                manifest_hash: ArtifactHash::of_bytes(b"wrong"),
                chunks: Vec::new(),
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.manifest.stale");

    // Unauthorized peer denied; expected_nar_hash mismatch stale; unpublished
    // path denied; cache scope denied.
    let stranger = keypair(33).node_id();
    assert_eq!(
        service
            .closure_page(
                stranger,
                StoreClosurePageRequest {
                    request_id: "x".into(),
                    root: root.clone(),
                    closure_digest: None,
                    offset: 0,
                    limit: Some(1),
                },
            )
            .await
            .err()
            .unwrap()
            .code(),
        "store.denied"
    );
    let mut stale_request = manifest_request.clone();
    stale_request.expected_nar_hash = Some(NixSha256::of_bytes(b"other"));
    stale_request.request_id = "m2".into();
    let err = service
        .manifest_stream(peer.node_id, stale_request)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.manifest.stale");
    let err = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "c4".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: base.clone(),
                manifest_hash,
                chunks: Vec::new(),
            },
        )
        .await
        .err()
        .unwrap();
    // base is part of published closure; this request is authorized but
    // manifest_hash does not match base manifest -> stale, not denied.
    assert_eq!(err.code(), "store.manifest.stale");

    // Rate/per-peer concurrency and export caps.
    let source2 = NodeKit::new(4);
    let peer2 = NodeKit::new(8);
    let (_, root2) = normal_fixture(&source2);
    let mut limited = server_options(&source2, &[], Vec::new());
    limited.max_concurrent_exports = 1;
    limited.peer_grants.insert(
        peer2.node_id,
        StorePeerGrant {
            max_concurrent_requests: 1,
            max_bytes_per_sec: 0,
        },
    );
    let limited_service = source2.service(limited, None);
    limited_service
        .publish_closure(&root2, "owner", None)
        .await
        .unwrap();
    let header_req = StorePathManifestRequest {
        request_id: "l1".into(),
        scope: nod_domain::store_path::StorePathScope::Core,
        store_path: root2.clone(),
        expected_nar_hash: None,
        closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
            root: root2.clone(),
            closure_digest: limited_service.published_roots()[0].closure_digest,
        }),
        deriver_hint: None,
    };
    let stream_a = limited_service
        .manifest_stream(peer2.node_id, header_req.clone())
        .await
        .unwrap();
    let err = limited_service
        .manifest_stream(peer2.node_id, header_req)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.busy");
    let mut stream_a = stream_a;
    stream_a.close().await.unwrap();

    // Rate limit: second request within the same second fails.
    let source3 = NodeKit::new(5);
    let peer3 = NodeKit::new(7);
    let (_, root3) = normal_fixture(&source3);
    let mut rate_limited = server_options(&source3, &[], Vec::new());
    rate_limited.max_requests_per_sec = 1;
    rate_limited
        .peer_grants
        .insert(peer3.node_id, StorePeerGrant::default());
    let rate_service = source3.service(rate_limited, None);
    rate_service
        .publish_closure(&root3, "owner", None)
        .await
        .unwrap();
    let req = StoreClosurePageRequest {
        request_id: "r1".into(),
        root: root3.clone(),
        closure_digest: None,
        offset: 0,
        limit: Some(0),
    };
    // limit 0 invalid; first valid request consumes the cap.
    let req = StoreClosurePageRequest {
        limit: Some(1),
        ..req
    };
    rate_service
        .closure_page(peer3.node_id, req.clone())
        .await
        .unwrap();
    let err = rate_service
        .closure_page(peer3.node_id, req)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.rate_limited");

    // Manifest cache staleness/detection: mutate local path, republish, then
    // manifest hash changes and old request fails stale.
    source
        .nix
        .update_content(&root, b"new-root-content-much-longer");
    // Re-sign? unsigned path; republish root closure digest changes.
    let new_ref = service.publish_closure(&root, "owner", None).await.unwrap();
    assert_ne!(new_ref.closure_digest, reference.closure_digest);
    let old_manifest_after = service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "c5".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: root.clone(),
                manifest_hash,
                chunks: Vec::new(),
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(old_manifest_after.code(), "store.manifest.stale");

    // Startup reload verifies published roots and drops invalid/expired ones.
    let reload_source = NodeKit::new(6);
    let reload_peer = NodeKit::new(10);
    let (_, reload_root) = normal_fixture(&reload_source);
    let reload_service = reload_source.service(
        {
            let mut options = server_options(&reload_source, &[], vec![reload_root.clone()]);
            options
                .peer_grants
                .insert(reload_peer.node_id, StorePeerGrant::default());
            options
        },
        None,
    );
    reload_service.initialize().await.unwrap();
    assert_eq!(reload_service.published_roots().len(), 1);
    let reloaded = reload_source.service(
        {
            let mut options = server_options(&reload_source, &[], Vec::new());
            options
                .peer_grants
                .insert(reload_peer.node_id, StorePeerGrant::default());
            options
        },
        None,
    );
    reloaded.initialize().await.unwrap();
    assert_eq!(reloaded.published_roots().len(), 1);
    reloaded
        .closure_page(
            reload_peer.node_id,
            StoreClosurePageRequest {
                request_id: "r".into(),
                root: reload_root.clone(),
                closure_digest: None,
                offset: 0,
                limit: Some(1),
            },
        )
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// Catalog operation mapping (policy/approval/audit/events)
// ---------------------------------------------------------------------------

struct OpsNoEvaluator;

#[async_trait]
impl EvaluatorPort for OpsNoEvaluator {
    async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
        Ok(Vec::new())
    }

    async fn build_toplevel<'a>(
        &self,
        _: &Path,
        _: &str,
        _: Option<String>,
        _: Option<&'a BuilderHost>,
        _: bool,
    ) -> Result<PathBuf, NodError> {
        Err(NodError::internal("not used"))
    }
}

struct OpsNoDeployer;

#[async_trait]
impl DeployerPort for OpsNoDeployer {
    async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
        Err(NodError::internal("not used"))
    }

    async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
        Err(NodError::internal("not used"))
    }

    async fn deploy_and_activate(
        &self,
        _: &HostEntity,
        _: &Path,
        _: &str,
        _: bool,
    ) -> Result<nod_domain::health::DeploymentReport, NodError> {
        Err(NodError::internal("not used"))
    }

    async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
        Err(NodError::internal("not used"))
    }
}

#[derive(Default)]
struct OpsRecordingAudit {
    entries: Mutex<Vec<AuditEntry>>,
}

#[async_trait]
impl AuditStorePort for OpsRecordingAudit {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.entries.lock().unwrap().push(entry);
        Ok(())
    }

    async fn entries(
        &self,
        _host: Option<String>,
        _limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        Ok(self.entries.lock().unwrap().clone())
    }
}

#[derive(Default)]
struct OpsRecordingEvents {
    events: Mutex<Vec<Event>>,
}

impl EventSink for OpsRecordingEvents {
    fn emit(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

#[derive(Default)]
struct OpsMemoryApprovals {
    approvals: Mutex<Vec<Approval>>,
}

#[async_trait]
impl ApprovalStorePort for OpsMemoryApprovals {
    async fn create(&self, approval: Approval) -> Result<(), NodError> {
        self.approvals.lock().unwrap().push(approval);
        Ok(())
    }

    async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
        let mut approvals = self.approvals.lock().unwrap();
        let approval = approvals
            .iter_mut()
            .find(|entry| entry.id == check.approval_id)
            .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
        validate_approval(approval, &check)?;
        approval.used_at = Some(check.now);
        Ok(approval.clone())
    }

    async fn list(&self) -> Result<Vec<Approval>, NodError> {
        Ok(self.approvals.lock().unwrap().clone())
    }
}

fn ops_actor(uid: u32, user: &str) -> Actor {
    Actor {
        uid,
        user: user.to_string(),
        groups: Vec::new(),
        agent: None,
    }
}

fn ops_policy(raw: &str) -> Arc<PolicySet> {
    Arc::new(PolicySet::from_document(
        PolicyDocument::from_toml_str(raw).unwrap(),
    ))
}

fn ops_app(
    service: Arc<StoreDistributionService>,
    audit: Arc<OpsRecordingAudit>,
    events: Arc<OpsRecordingEvents>,
) -> Arc<AppContext> {
    Arc::new(
        AppContext::new(
            Arc::new(OpsNoEvaluator),
            Arc::new(OpsNoDeployer),
            Arc::new(OpsNoDeployer),
        )
        .with_store_path_service(service)
        .with_audit_store(audit)
        .with_event_sink(events),
    )
}

#[tokio::test]
async fn operations_store_serve_and_pull_map_approval_audit_and_events_without_ticket_leaks() {
    let source = NodeKit::new(21);
    let target = NodeKit::new(22);
    let (_base, root) = normal_fixture(&source);

    let source_events = Arc::new(OpsRecordingEvents::default());
    let source_audit = Arc::new(OpsRecordingAudit::default());
    let source_service = {
        let mut options = server_options(&source, &[target.node_id], Vec::new());
        options
            .peer_grants
            .insert(target.node_id, StorePeerGrant::default());
        Arc::new(
            StoreDistributionService::new(source.ports(None), options)
                .with_journal(Arc::new(source.journal.clone()))
                .with_event_sink(source_events.clone()),
        )
    };

    let approver = ops_actor(1001, "approver");
    let requester = ops_actor(1000, "alice");
    let now_ts = now();
    let approval = Approval {
        id: uuid::Uuid::new_v4(),
        capability: "store_serve".into(),
        plan_hash: None,
        created_by: approver,
        created_at: now_ts,
        expires_at: now_ts + chrono::Duration::seconds(300),
        used_at: None,
    };
    let approvals = Arc::new(OpsMemoryApprovals::default());
    approvals.create(approval.clone()).await.unwrap();
    let source_ctx = OperationsContext::new(
        ops_app(source_service.clone(), source_audit.clone(), source_events.clone()),
        ".",
    )
    .with_actor(requester.clone())
    .with_policy(Some(ops_policy(
        "version = 1\ndefault = \"deny\"\napprovers = [\"user:approver\"]\n[[rules]]\nid = \"serve\"\nactors = [\"user:alice\"]\ncapabilities = [\"store_serve\"]\neffect = \"require_approval\"\n",
    )))
    .with_approvals(Some(approvals.clone()));
    let served = store_serve(
        &source_ctx,
        StoreServeInput {
            roots: vec![root.clone()],
            approval_id: Some(approval.id.to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(served.roots.len(), 1);
    assert_eq!(served.roots[0].root, root);
    assert_eq!(served.roots[0].signer_node_id, source.node_id);
    assert_eq!(
        served.source_ticket,
        Some(format!("fake-ticket-{}", source.node_id))
    );
    assert!(approvals.list().await.unwrap()[0].used_at.is_some());
    let source_entries = source_audit.entries.lock().unwrap().clone();
    let serve_detail = source_entries
        .iter()
        .find(|entry| entry.operation == AuditOperation::store() && entry.outcome == "completed")
        .and_then(|entry| entry.detail.as_deref())
        .expect("store_serve audit entry");
    assert!(
        serve_detail.contains("store_serve roots=1"),
        "{serve_detail}"
    );
    assert!(
        serve_detail.contains(&served.roots[0].closure_digest.to_hex()),
        "{serve_detail}"
    );
    assert!(!serve_detail.contains("fake-ticket"), "{serve_detail}");
    let source_events_snapshot = source_events.events.lock().unwrap().clone();
    assert!(source_events_snapshot.iter().any(|event| matches!(
        event,
        Event::StorePathPublicationChanged {
            published: true,
            ..
        }
    )));
    assert!(source_events_snapshot.iter().any(|event| matches!(
        event,
        Event::OperationFinished {
            operation,
            ok: true,
            ..
        } if operation == "store_serve"
    )));
    let source_serialized = serde_json::to_string(&source_events_snapshot).unwrap();
    assert!(
        !source_serialized.contains("fake-ticket"),
        "ticket leaked in source events: {source_serialized}"
    );

    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_events = Arc::new(OpsRecordingEvents::default());
    let target_audit = Arc::new(OpsRecordingAudit::default());
    let target_service = Arc::new(
        StoreDistributionService::new(
            target.ports(Some(source_port.clone() as Arc<dyn StorePathSourcePort>)),
            target_options(&target, &[source.node_id]),
        )
        .with_journal(Arc::new(target.journal.clone()))
        .with_event_sink(target_events.clone()),
    );
    let target_ctx = OperationsContext::new(
        ops_app(target_service, target_audit.clone(), target_events.clone()),
        ".",
    )
    .with_actor(ops_actor(1000, "bob"))
    .with_policy(Some(ops_policy("version = 1\ndefault = \"allow\"\n")));
    let pull_ticket = format!("fake-ticket-{}", source.node_id);
    let report = store_pull(
        &target_ctx,
        StorePullInput {
            sources: vec![InputStorePathSource {
                node_id: source.node_id.to_hex(),
                ticket: pull_ticket.clone(),
            }],
            root: root.clone(),
            closure_digest: Some(served.roots[0].closure_digest.to_hex()),
            idempotency_key: Some("ops-pull-1".into()),
            approval_id: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.root, root);
    assert_eq!(report.closure_digest, served.roots[0].closure_digest);
    assert_eq!(report.source_node_id, Some(source.node_id));
    assert_eq!(report.paths_total, 2);
    assert_eq!(report.paths_imported, 2);
    assert_eq!(report.paths_already_present, 0);
    let target_entries = target_audit.entries.lock().unwrap().clone();
    let pull_detail = target_entries
        .iter()
        .find(|entry| entry.operation == AuditOperation::store() && entry.outcome == "completed")
        .and_then(|entry| entry.detail.as_deref())
        .expect("store_pull audit entry");
    assert!(
        pull_detail.contains("store_pull root_hash="),
        "{pull_detail}"
    );
    assert!(
        pull_detail.contains(&report.closure_digest.to_hex()),
        "{pull_detail}"
    );
    assert!(!pull_detail.contains("fake-ticket"), "{pull_detail}");
    let target_events_snapshot = target_events.events.lock().unwrap().clone();
    assert!(target_events_snapshot
        .iter()
        .any(|event| matches!(event, Event::StorePathPullProgress { .. })));
    assert!(target_events_snapshot
        .iter()
        .any(|event| matches!(event, Event::StorePathPullCompleted { .. })));
    assert!(target_events_snapshot.iter().any(|event| matches!(
        event,
        Event::OperationFinished {
            operation,
            ok: true,
            ..
        } if operation == "store_pull"
    )));
    let target_serialized = serde_json::to_string(&target_events_snapshot).unwrap();
    assert!(
        !target_serialized.contains(&pull_ticket),
        "ticket leaked in target events: {target_serialized}"
    );
    let source_events_snapshot = source_events.events.lock().unwrap().clone();
    assert!(source_events_snapshot.iter().any(|event| matches!(
        event,
        Event::StorePathServed { bytes, .. } if *bytes > 0
    )));
}

#[tokio::test]
async fn operations_store_pull_forwards_bounded_progress_to_capability_callback() {
    let source = NodeKit::new(23);
    let target = NodeKit::new(24);
    let (_base, root) = normal_fixture(&source);
    let mut source_options = server_options(&source, &[target.node_id], Vec::new());
    source_options
        .peer_grants
        .insert(target.node_id, StorePeerGrant::default());
    let source_service = Arc::new(StoreDistributionService::new(
        source.ports(None),
        source_options,
    ));
    let source_ctx = OperationsContext::new(
        ops_app(
            source_service.clone(),
            Arc::new(OpsRecordingAudit::default()),
            Arc::new(OpsRecordingEvents::default()),
        ),
        ".",
    )
    .with_actor(ops_actor(1000, "alice"))
    .with_policy(Some(ops_policy("version = 1\ndefault = \"allow\"\n")));
    let served = store_serve(
        &source_ctx,
        StoreServeInput {
            roots: vec![root.clone()],
            approval_id: None,
        },
    )
    .await
    .unwrap();
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);

    let target_service = Arc::new(
        StoreDistributionService::new(
            target.ports(Some(source_port as Arc<dyn StorePathSourcePort>)),
            target_options(&target, &[source.node_id]),
        )
        .with_journal(Arc::new(target.journal.clone())),
    );
    let target_ctx = OperationsContext::new(
        ops_app(
            target_service,
            Arc::new(OpsRecordingAudit::default()),
            Arc::new(OpsRecordingEvents::default()),
        ),
        ".",
    )
    .with_actor(ops_actor(1000, "bob"))
    .with_policy(Some(ops_policy("version = 1\ndefault = \"allow\"\n")));

    let observed = Arc::new(Mutex::new(
        Vec::<(String, Option<String>, Option<u8>)>::new(),
    ));
    let captured = observed.clone();
    let progress: Option<CapabilityProgressCallback> = Some(Arc::new(
        move |step: &str, message: Option<&str>, percent: Option<u8>| {
            captured.lock().unwrap().push((
                step.to_string(),
                message.map(ToOwned::to_owned),
                percent,
            ));
        },
    ));
    let report = store_pull_with_progress(
        &target_ctx,
        StorePullInput {
            sources: vec![InputStorePathSource {
                node_id: source.node_id.to_hex(),
                ticket: format!("fake-ticket-{}", source.node_id),
            }],
            root: root.clone(),
            closure_digest: Some(served.roots[0].closure_digest.to_hex()),
            idempotency_key: Some("ops-pull-progress-1".into()),
            approval_id: None,
        },
        progress,
    )
    .await
    .unwrap();
    assert_eq!(report.root, root);
    let observed = observed.lock().unwrap().clone();
    assert!(
        !observed.is_empty(),
        "pull must forward progress to capabilities"
    );
    let steps: Vec<&str> = observed.iter().map(|(step, _, _)| step.as_str()).collect();
    for expected in ["discover", "plan", "manifest", "chunk", "verify", "import"] {
        assert!(
            steps.contains(&expected),
            "missing step {expected}: {steps:?}"
        );
    }
    assert!(
        observed.iter().all(|(step, message, percent)| {
            !step.is_empty()
                && step.len() <= 128
                && message
                    .as_deref()
                    .is_some_and(|message| !message.is_empty() && message.len() <= 256)
                && percent.is_none_or(|percent| percent <= 100)
        }),
        "progress fields must stay bounded: {observed:?}"
    );
    assert!(
        observed.iter().any(|(_, _, percent)| percent.is_some()),
        "derived percent must be reported when counts are known"
    );
}

#[tokio::test]
async fn distribution_port_remote_verify_does_not_import_and_materialize_is_delta() {
    use nod_domain::ports::store_path::StorePathDistributionPort;
    use nod_domain::store_path::StoreClosureRef;

    let source = NodeKit::new(31);
    let target = NodeKit::new(32);
    let root = source
        .nix
        .add_path("verified-drive", b"verified-content", &[], None, None);
    let mut source_opts = server_options(&source, &[target.node_id], Vec::new());
    source_opts
        .peer_grants
        .insert(target.node_id, StorePeerGrant::default());
    let source_service = source.service(source_opts, None);
    let published = source_service
        .publish_closure(&root, "test", None)
        .await
        .unwrap();
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let reference = StoreClosureRef {
        root: root.clone(),
        closure_digest: published.closure_digest,
        source_node_id: source.node_id,
        source_ticket: Some(format!("fake-ticket-{}", source.node_id)),
    };

    let canonical = target_service
        .verify_closure_digest(&reference)
        .await
        .unwrap();
    assert!(canonical.as_str().starts_with("sha256:"));
    assert!(
        target.nix.import_order().is_empty(),
        "remote verification must not import the closure"
    );
    assert!(
        source_port
            .calls()
            .iter()
            .any(|call| call.starts_with("closure_page:")),
        "remote verification streams signed closure pages"
    );

    let report = target_service
        .materialize_closure(&reference)
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 1);
    assert!(target.nix.import_order().contains(&root));
    assert_eq!(report.closure_digest, published.closure_digest);
    let calls_after_first = source_port.calls().len();
    let replay = target_service
        .materialize_closure(&reference)
        .await
        .unwrap();
    assert_eq!(replay.paths_missing, 0);
    assert_eq!(replay.paths_imported, 0);
    assert_eq!(replay.bytes_downloaded, 0);
    assert_eq!(
        source_port.calls().len(),
        calls_after_first,
        "delta materialization skips all remote transfer for a present closure"
    );
    let local_canonical = target_service
        .verify_closure_digest(&reference)
        .await
        .unwrap();
    assert_eq!(local_canonical, canonical);
}

#[tokio::test]
async fn remote_verify_rejects_duplicate_missing_index_and_wrong_nar_hash() {
    use nod_domain::ports::store_path::StorePathDistributionPort;
    use nod_domain::store_path::StoreClosureRef;

    let source = NodeKit::new(41);
    let target = NodeKit::new(42);
    let root = source.nix.add_path(
        "verify-fault-root",
        b"verify-fault-root-content-with-multiple-chunks",
        &[],
        None,
        None,
    );
    let source_service = publish_source(&source, target.node_id, &root).await;
    let published = source_service
        .publish_closure(&root, "test", None)
        .await
        .unwrap();
    let reference = StoreClosureRef {
        root: root.clone(),
        closure_digest: published.closure_digest,
        source_node_id: source.node_id,
        source_ticket: Some(format!("fake-ticket-{}", source.node_id)),
    };
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());
    let target_service = target.target_service_for(&source_port);

    // Duplicate chunk index.
    source_port.set_fault(source.node_id, Fault::DuplicateFirstChunk);
    let err = target_service
        .verify_closure_digest(&reference)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.chunk");
    assert!(target.nix.import_order().is_empty());

    // Missing final chunk index.
    source_port.set_fault(source.node_id, Fault::DropLastChunk);
    let err = target_service
        .verify_closure_digest(&reference)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.chunk");
    assert!(target.nix.import_order().is_empty());

    // Valid chunk bytes/descriptors but assembled NAR hash does not match the
    // signed manifest/closure entry.
    source_port.set_fault(source.node_id, Fault::None);
    let source_bad = NodeKit::new(43);
    let root_bad = source_bad.nix.add_path(
        "verify-wrong-nar-root",
        b"wrong-nar-root-content-with-multiple-chunks",
        &[],
        None,
        None,
    );
    let mut metadata = source_bad.nix.metadata(&root_bad).unwrap();
    metadata.nar_hash = NixSha256::of_bytes(b"not-the-nar-hash");
    source_bad.nix.insert_conflict(
        metadata,
        b"wrong-nar-root-content-with-multiple-chunks".to_vec(),
    );
    let target_bad = NodeKit::new(44);
    let source_bad_service = publish_source(&source_bad, target_bad.node_id, &root_bad).await;
    let published_bad = source_bad_service
        .publish_closure(&root_bad, "test", None)
        .await
        .unwrap();
    let reference_bad = StoreClosureRef {
        root: root_bad.clone(),
        closure_digest: published_bad.closure_digest,
        source_node_id: source_bad.node_id,
        source_ticket: Some(format!("fake-ticket-{}", source_bad.node_id)),
    };
    let source_port_bad = Arc::new(FakeSourcePort::new(target_bad.node_id));
    source_port_bad.add_server(source_bad.node_id, source_bad_service);
    // Note: FakeNix serves manifest chunks from the file while keeping the
    // signed metadata NAR hash; the assembled NAR hash check must reject it.
    let target_bad_service = target_bad.target_service_for(&source_port_bad);
    let err = target_bad_service
        .verify_closure_digest(&reference_bad)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "store.hash_mismatch");
    assert!(target_bad.nix.import_order().is_empty());
}

#[tokio::test]
async fn gc_leases_guard_export_import_windows_and_failures_clean_up() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());
    let exported_without_lease = Arc::new(Mutex::new(Vec::new()));
    let exported_without_lease_hook = exported_without_lease.clone();
    let source_gc = source.gc.clone();
    source.nix.set_export_hook(Arc::new(move |exported_path| {
        if !source_gc
            .active_paths()
            .iter()
            .any(|path| path == exported_path)
        {
            exported_without_lease_hook
                .lock()
                .unwrap()
                .push(exported_path.to_string());
        }
    }));
    let imported_without_lease = Arc::new(Mutex::new(Vec::new()));
    let imported_without_lease_hook = imported_without_lease.clone();
    let target_gc = target.gc.clone();
    target.nix.set_import_hook(Arc::new(move |_imported_path| {
        // Hook runs before metadata becomes visible; any path already imported
        // must already have an active temporary import pin.
        let nix_imports = target_gc.active_paths();
        if nix_imports.is_empty() {
            // The first import legitimately has no previous pins; this hook
            // records the state for later assertions instead of failing.
        }
        imported_without_lease_hook
            .lock()
            .unwrap()
            .push(nix_imports.len());
    }));
    let target_service = target.target_service_for(&source_port);
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 2);
    assert!(
        exported_without_lease.lock().unwrap().is_empty(),
        "source exported NARs without active GC-root lease: {:?}",
        exported_without_lease.lock().unwrap()
    );
    let hook_counts = imported_without_lease.lock().unwrap().clone();
    assert_eq!(hook_counts.len(), 2);
    assert_eq!(hook_counts[0], 0, "first import has no prior import pins");
    assert!(hook_counts[1] >= 1, "second import sees first path pinned");
    assert_eq!(source.gc.active_count(), 1);
    assert_eq!(target.gc.active_count(), 0);
    assert_eq!(target.gc.persistent_roots().len(), 1);

    // Import failure after the first path must release its temporary pin and
    // clean staging/temp state.
    let target2 = NodeKit::new(3);
    let target2_service = target2.target_service_for(&source_port);
    target2.nix.fail_import_for(&root);
    let error = target2_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "store.import");
    assert_eq!(target2.nix.import_order(), vec![base.clone()]);
    assert_eq!(target2.gc.active_count(), 0);
    assert!(target2.staging.temp_files().is_empty());
}

#[tokio::test]
async fn cancelled_pull_replays_and_failed_pull_retries_under_same_key() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let summary = source_service.closure_summary(&root).await.unwrap();
    let digest_hex = summary.closure_digest.to_hex();
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());
    let target_service = target.target_service_for(&source_port);
    let ticket = format!("fake-ticket-{}", source.node_id);

    // Cancel with an idempotency key: recorded cancelled outcome replays
    // without any network request.
    let cancel = StorePathCancellation::new();
    source_port.set_cancel_after_first_chunk(source.node_id, cancel.clone());
    let request = StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, &ticket)],
        root: root.clone(),
        closure_digest: None,
        idempotency_key: Some("cancel-replay".into()),
    };
    let err = target_service
        .pull_closure_controlled(request.clone(), cancel, None)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.cancelled");
    let calls_after_cancel = source_port.calls().len();
    let replay = target_service
        .pull_closure_controlled(request, StorePathCancellation::new(), None)
        .await
        .err()
        .unwrap();
    assert_eq!(replay.code(), "store.cancelled");
    assert_eq!(source_port.calls().len(), calls_after_cancel);

    // A deterministic GitOps-style key: failed disk preflight records Failed,
    // then fixing free space and retrying the same key must reopen/re-execute
    // the pull and import instead of replaying the stale error.
    let target2 = NodeKit::new(3);
    let target2_service = target2.target_service_for(&source_port);
    target2.nix.set_available(1);
    let path_token = path_hash_key(&root).unwrap();
    let deterministic_key = format!(
        "gitops-deploy:target-b:{path_token}:{}:{}",
        &digest_hex[..16],
        source.node_id.to_hex()
    );
    let fail_request = StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, &ticket)],
        root: root.clone(),
        closure_digest: Some(summary.closure_digest),
        idempotency_key: Some(deterministic_key.clone()),
    };
    let calls_before_fail = source_port.calls().len();
    let err = target2_service
        .pull_closure(fail_request.clone())
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.disk_space");
    assert_eq!(source_port.calls().len(), calls_before_fail);
    let failed_journal = target2.journal.load().unwrap();
    let failed_record = failed_journal
        .by_key(None, &deterministic_key)
        .expect("failed pull journal record");
    assert_eq!(failed_record.state, JournalState::Failed);
    let failed_operation_id = failed_record.operation_id.clone();

    target2.nix.set_available(u64::MAX);
    let retried = target2_service
        .pull_closure(fail_request.clone())
        .await
        .unwrap();
    assert!(!retried.idempotent_replay);
    assert_eq!(retried.root, root);
    assert_eq!(retried.closure_digest, summary.closure_digest);
    assert_eq!(retried.paths_imported, 2);
    assert_eq!(target2.nix.import_order().len(), 2);
    assert!(
        source_port.calls().len() > calls_before_fail,
        "failed pull retry must re-execute and fetch from the source"
    );
    let completed_journal = target2.journal.load().unwrap();
    let completed_record = completed_journal
        .by_key(None, &deterministic_key)
        .expect("completed pull journal record");
    assert_eq!(completed_record.state, JournalState::Completed);
    assert_eq!(completed_record.operation_id, failed_operation_id);
    assert_eq!(
        completed_journal.len(),
        1,
        "reopen must not duplicate entries"
    );

    // After completion the same key still replays without refetching.
    let calls_after_retry = source_port.calls().len();
    let replay = target2_service.pull_closure(fail_request).await.unwrap();
    assert!(replay.idempotent_replay);
    assert_eq!(replay.paths_imported, retried.paths_imported);
    assert_eq!(replay.closure_digest, retried.closure_digest);
    assert_eq!(source_port.calls().len(), calls_after_retry);

    // A stale InProgress record with no active in-process operation resumes
    // under the same key.
    let target3 = NodeKit::new(4);
    let target3_service = target3.target_service_for(&source_port);
    let stale_key = "gitops-pull:stale-in-progress";
    let stale_request = StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, &ticket)],
        root: root.clone(),
        closure_digest: None,
        idempotency_key: Some(stale_key.into()),
    };
    let stale_digest = stale_request.request_digest().unwrap();
    let stale_operation_id = format!(
        "store_pull:{}",
        ArtifactHash::of_bytes(format!("{stale_key}\0{}", stale_digest.to_hex()).as_bytes())
            .to_hex()
    );
    {
        let mut journal = target3.journal.load().unwrap();
        let outcome = journal
            .begin(&stale_operation_id, stale_key, None, "store.pull", now())
            .unwrap();
        assert!(matches!(
            outcome,
            nod_domain::idempotency::JournalOutcome::Accepted(_)
        ));
        target3.journal.save(&journal).unwrap();
    }
    let resumed = target3_service.pull_closure(stale_request).await.unwrap();
    assert!(!resumed.idempotent_replay);
    assert_eq!(resumed.paths_imported, 2);
    let resumed_journal = target3.journal.load().unwrap();
    assert_eq!(
        resumed_journal.by_key(None, stale_key).unwrap().state,
        JournalState::Completed
    );

    // A live in-progress pull returns store.busy for the same key and then
    // replays its completed report after finishing.
    let target4 = NodeKit::new(5);
    let live_port = Arc::new(FakeSourcePort::new(target.node_id));
    live_port.add_server(source.node_id, source_service);
    live_port.set_manifest_delay(Duration::from_millis(200));
    let target4_service = target4.target_service_for(&live_port);
    let live_key = "gitops-deploy:target-live:in-progress";
    let live_request = StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, &ticket)],
        root: root.clone(),
        closure_digest: None,
        idempotency_key: Some(live_key.into()),
    };
    let first = {
        let service = target4_service.clone();
        let request = live_request.clone();
        tokio::spawn(async move { service.pull_closure(request).await })
    };
    let mut saw_in_progress = false;
    for _ in 0..200 {
        if target4
            .journal
            .load()
            .unwrap()
            .by_key(None, live_key)
            .is_some_and(|record| record.state == JournalState::InProgress)
        {
            saw_in_progress = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(saw_in_progress, "first pull must be recorded in progress");
    let busy = target4_service
        .pull_closure(live_request.clone())
        .await
        .err()
        .unwrap();
    assert_eq!(busy.code(), "store.busy");
    let first_report = first.await.unwrap().unwrap();
    assert!(!first_report.idempotent_replay);
    assert_eq!(first_report.paths_imported, 2);
    let live_replay = target4_service.pull_closure(live_request).await.unwrap();
    assert!(live_replay.idempotent_replay);
    assert_eq!(live_replay.paths_imported, first_report.paths_imported);
}

#[tokio::test]
async fn disk_preflight_covers_store_staging_min_free_and_serving_exports() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());

    // Staging filesystem below min_free_bytes fails before any network call.
    let mut options = target_options(&target, &[source.node_id]);
    options.staging.min_free_bytes = 1024;
    target.staging.set_available(100);
    let target_service = target.service(
        options.clone(),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.disk_space");
    assert!(source_port.calls().is_empty());
    assert!(target.nix.import_order().is_empty());

    // Store filesystem still preflighted with min_free_bytes.
    target.staging.set_available(u64::MAX);
    target.nix.set_available(500);
    let err = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.disk_space");
    target.nix.set_available(64 * 1024 * 1024 * 1024);
    target.staging.set_available(u64::MAX);

    // Serving a manifest export preflights temp disk against local NAR size
    // plus min_free_bytes before creating/exporting a temp NAR.
    let serve_source = NodeKit::new(3);
    let peer = NodeKit::new(4);
    let (serve_base, serve_root) = normal_fixture(&serve_source);
    let mut serve_options = server_options(&serve_source, &[], Vec::new());
    serve_options
        .peer_grants
        .insert(peer.node_id, StorePeerGrant::default());
    serve_options.staging.min_free_bytes = 1024;
    let serve_service = serve_source.service(serve_options, None);
    let reference = serve_service
        .publish_closure(&serve_root, "owner", None)
        .await
        .unwrap();
    let base_size = serve_source.nix.metadata(&serve_base).unwrap().nar_size;
    // Enough for the NAR itself, but not for NAR + min_free_bytes.
    serve_source.staging.set_available(base_size + 10);
    let exports_before = serve_source.nix.exports().len();
    let err = serve_service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "disk-m".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: serve_base.clone(),
                expected_nar_hash: None,
                closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
                    root: serve_root.clone(),
                    closure_digest: reference.closure_digest,
                }),
                deriver_hint: None,
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.disk_space");
    assert_eq!(serve_source.nix.exports().len(), exports_before);
    let serve_anchor = serve_source.gc.active_count();
    assert_eq!(serve_anchor, 1);
    assert!(serve_source.staging.temp_files().is_empty());

    // Chunk stream export has the same preflight (uses root NAR size).
    let err = serve_service
        .chunks(
            peer.node_id,
            StorePathChunkRequest {
                request_id: "disk-c".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: serve_root.clone(),
                manifest_hash: ArtifactHash::of_bytes(b"any"),
                chunks: Vec::new(),
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.disk_space");
    assert_eq!(serve_source.nix.exports().len(), exports_before);
    assert_eq!(serve_source.gc.active_count(), serve_anchor);
    assert!(serve_source.staging.temp_files().is_empty());
    // Restore plenty of space: manifest stream succeeds and creates a lease.
    serve_source.staging.set_available(u64::MAX);
    let mut stream = serve_service
        .manifest_stream(
            peer.node_id,
            StorePathManifestRequest {
                request_id: "disk-m2".into(),
                scope: nod_domain::store_path::StorePathScope::Core,
                store_path: serve_base,
                expected_nar_hash: None,
                closure_binding: Some(nod_domain::store_path::StoreClosureBinding {
                    root: serve_root,
                    closure_digest: reference.closure_digest,
                }),
                deriver_hint: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(serve_source.gc.active_count(), serve_anchor + 1);
    stream.close().await.unwrap();
    assert_eq!(serve_source.gc.active_count(), serve_anchor);
}

#[tokio::test]
async fn closure_spool_and_plan_metadata_caps_fail_before_downloads() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (_base, root) = normal_fixture(&source);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service.clone());

    // Spool cap is enforced while streaming closure pages.
    let mut spool_options = target_options(&target, &[source.node_id]);
    spool_options.limits.paths.max_closure_spool_bytes = 1;
    let spool_service = target.service(
        spool_options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = spool_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.limit");
    assert!(target.nix.import_order().is_empty());
    assert!(target.staging.temp_files().is_empty());
    assert!(!source_port
        .calls()
        .iter()
        .any(|call| call.starts_with("manifest:") || call.starts_with("chunks:")));

    // Fixed plan index cap fails before downloading manifests/chunks.
    let source_port2 = Arc::new(FakeSourcePort::new(target.node_id));
    source_port2.add_server(source.node_id, source_service.clone());
    let mut plan_options = target_options(&target, &[source.node_id]);
    plan_options.limits.paths.max_plan_metadata_bytes = 1;
    let plan_service = target.service(
        plan_options,
        Some(source_port2.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = plan_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.limit");
    assert!(target.nix.import_order().is_empty());
    assert!(target.staging.temp_files().is_empty());
    assert!(!source_port2
        .calls()
        .iter()
        .any(|call| call.starts_with("manifest:") || call.starts_with("chunks:")));

    // Edge/index cumulative cap triggers while building dependency edges.
    let source_port3 = Arc::new(FakeSourcePort::new(target.node_id));
    source_port3.add_server(source.node_id, source_service);
    let mut edge_options = target_options(&target, &[source.node_id]);
    // Fixed index bytes for 2 paths = 11; one edge needs another 32 peak.
    edge_options.limits.paths.max_plan_metadata_bytes = 20;
    let edge_service = target.service(
        edge_options,
        Some(source_port3.clone() as Arc<dyn StorePathSourcePort>),
    );
    let err = edge_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(
                source.node_id,
                &format!("fake-ticket-{}", source.node_id),
            )],
            root,
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), "store.limit");
    assert!(target.nix.import_order().is_empty());
    assert!(target.staging.temp_files().is_empty());
    assert!(!source_port3
        .calls()
        .iter()
        .any(|call| call.starts_with("manifest:") || call.starts_with("chunks:")));
}

#[tokio::test]
async fn concurrent_roots_sharing_a_path_import_shared_path_once() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let base = source.nix.add_path("base", b"shared-base", &[], None, None);
    let root1 = source
        .nix
        .add_path("root-one", b"root-one", &[&base], None, None);
    let root2 = source
        .nix
        .add_path("root-two", b"root-two", &[&base], None, None);
    let mut options = server_options(&source, &[], Vec::new());
    options
        .peer_grants
        .insert(target.node_id, StorePeerGrant::default());
    let source_service = source.service(options, None);
    source_service
        .publish_closure(&root1, "test", None)
        .await
        .unwrap();
    source_service
        .publish_closure(&root2, "test", None)
        .await
        .unwrap();
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    let target_service = target.target_service_for(&source_port);
    let request = |root: &str| StoreClosurePullRequest {
        sources: vec![source_option(source.node_id, "fake-ticket-1")],
        root: root.to_string(),
        closure_digest: None,
        idempotency_key: None,
    };
    let (left, right) = tokio::join!(
        target_service.pull_closure(request(&root1)),
        target_service.pull_closure(request(&root2))
    );
    let left = left.unwrap();
    let right = right.unwrap();
    assert_eq!(left.paths_total, 2);
    assert_eq!(right.paths_total, 2);
    let order = target.nix.import_order();
    assert_eq!(
        order.iter().filter(|path| *path == &base).count(),
        1,
        "shared base imported once: {order:?}"
    );
    assert_eq!(order.len(), 3, "base + both roots imported once: {order:?}");
    assert_eq!(target.gc.active_count(), 0);
    let stats = target_service.ports().staging.stats().await.unwrap();
    assert_eq!(stats.used_bytes, 0);
}

#[tokio::test]
async fn published_root_lifecycle_drops_expired_and_stale_entries_on_initialize() {
    use nod_domain::store_path::PublishedRoot;
    let source = NodeKit::new(1);
    let (_base, root) = normal_fixture(&source);
    let _service = publish_source(&source, keypair(99).node_id(), &root).await;
    let valid = source
        .state
        .load_published_roots()
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.root == root)
        .unwrap();
    let expired = PublishedRoot {
        root: path("expired-root"),
        expires_at: Some(nod_domain::time::from_unix_secs(1)),
        ..valid.clone()
    };
    let stale = PublishedRoot {
        root: path("stale-root"),
        closure_digest: ArtifactHash::of_bytes(b"stale"),
        ..valid.clone()
    };
    source
        .state
        .save_published_roots(&[valid.clone(), expired.clone(), stale.clone()])
        .await
        .unwrap();
    let reloaded = source.service(server_options(&source, &[], Vec::new()), None);
    reloaded.initialize().await.unwrap();
    let published = reloaded.published_roots();
    assert_eq!(published.len(), 1, "only the still-valid root reloads");
    assert_eq!(published[0].root, valid.root);
    let persisted = source.state.load_published_roots().await.unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].root, valid.root);
    // Unpublish removes the entry and emits a publication event; second
    // unpublish is idempotent.
    reloaded.unpublish_closure(&valid.root).await.unwrap();
    reloaded.unpublish_closure(&valid.root).await.unwrap();
    assert!(reloaded.published_roots().is_empty());
    assert!(source
        .state
        .load_published_roots()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(source.gc.active_count(), 0);
}

#[tokio::test]
async fn stale_source_closure_fails_over_to_consistent_source() {
    let source1 = NodeKit::new(1);
    let source2 = NodeKit::new(3);
    let target = NodeKit::new(2);
    let (base, root) = normal_fixture(&source1);
    let base2 = source2.nix.add_path(
        "base",
        b"base-content-for-store-path-tests",
        &[],
        None,
        None,
    );
    let root2 = source2.nix.add_path(
        "root",
        b"root-content-for-store-path-tests!",
        &[&base2],
        None,
        None,
    );
    assert_eq!(base, base2);
    assert_eq!(root, root2);
    let service1 = publish_source(&source1, target.node_id, &root).await;
    let service2 = publish_source(&source2, target.node_id, &root).await;
    // Source1 changes after publication: its published closure is now stale.
    source1
        .nix
        .update_content(&base, b"changed-base-content-after-publish");
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source1.node_id, service1);
    source_port.add_server(source2.node_id, service2);
    let target_service = target.service(
        target_options(&target, &[source1.node_id, source2.node_id]),
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
            ],
            root,
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.source_node_id, Some(source2.node_id));
    assert!(target_service.is_source_quarantined(source1.node_id));
    assert!(!target_service.is_source_quarantined(source2.node_id));
}

#[tokio::test]
async fn parallel_path_pulls_bound_concurrency_deterministically_and_match_sequential_report() {
    let source = NodeKit::new(1);
    let target_seq = NodeKit::new(2);
    let target_par = NodeKit::new(3);
    let (leaves, root) = fanout_fixture(&source, 6);
    let mut source_opts = server_options(
        &source,
        &[target_seq.node_id, target_par.node_id],
        Vec::new(),
    );
    source_opts
        .peer_grants
        .insert(target_seq.node_id, StorePeerGrant::default());
    source_opts
        .peer_grants
        .insert(target_par.node_id, StorePeerGrant::default());
    let source_service = source.service(source_opts, None);
    source_service
        .publish_closure(&root, "test", None)
        .await
        .unwrap();

    let ticket = format!("fake-ticket-{}", source.node_id);
    let run = |target: &NodeKit, max_paths: usize| {
        let source_port = Arc::new(FakeSourcePort::new(target.node_id));
        source_port.add_server(source.node_id, source_service.clone());
        source_port.set_manifest_delay(Duration::from_millis(40));
        let mut options = target_options(target, &[source.node_id]);
        options.limits.transfer.max_parallel_paths = max_paths;
        let service = target.service(
            options,
            Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
        );
        let request = StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, &ticket)],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        };
        async move {
            let report = service.pull_closure(request).await.unwrap();
            (report, source_port)
        }
    };

    let (sequential, sequential_port) = run(&target_seq, 1).await;
    let (_, sequential_max) = sequential_port.manifest_stats();
    assert_eq!(sequential_max, 1, "max_parallel_paths=1 must serialize");
    let (parallel, parallel_port) = run(&target_par, 3).await;
    let (_, parallel_max) = parallel_port.manifest_stats();
    assert!(
        parallel_max > 1 && parallel_max <= 3,
        "in-flight manifest work must be bounded by max_parallel_paths: {parallel_max}"
    );
    assert_eq!(parallel_max, 3);

    // Sequential import order is strictly dependency order; parallel imports
    // keep the referrer after every independent reference.
    let sequential_order = target_seq.nix.import_order();
    let mut expected_leaves = leaves.clone();
    expected_leaves.sort();
    let mut expected_order = expected_leaves.clone();
    expected_order.push(root.clone());
    assert_eq!(sequential_order, expected_order);
    let parallel_order = target_par.nix.import_order();
    assert_eq!(parallel_order.len(), 7);
    assert_eq!(parallel_order.last(), Some(&root));
    let imported_leaves: BTreeSet<String> = parallel_order
        .iter()
        .filter(|path| *path != &root)
        .cloned()
        .collect();
    assert_eq!(imported_leaves, expected_leaves.into_iter().collect());
    // Reports are identical regardless of schedule (counts, bytes, source,
    // root and GC root), and both pull the same delta.
    assert_eq!(sequential.paths_total, parallel.paths_total);
    assert_eq!(sequential.paths_missing, parallel.paths_missing);
    assert_eq!(sequential.paths_imported, parallel.paths_imported);
    assert_eq!(
        sequential.paths_already_present,
        parallel.paths_already_present
    );
    assert_eq!(sequential.bytes_missing, parallel.bytes_missing);
    assert_eq!(sequential.bytes_downloaded, parallel.bytes_downloaded);
    assert_eq!(sequential.chunks_downloaded, parallel.chunks_downloaded);
    assert_eq!(sequential.chunks_reused, parallel.chunks_reused);
    assert_eq!(sequential.source_node_id, parallel.source_node_id);
    assert_eq!(sequential.gc_root, parallel.gc_root);
    assert_eq!(target_seq.gc.active_count(), 0);
    assert_eq!(target_par.gc.active_count(), 0);
    assert!(target_seq.staging.temp_files().is_empty());
    assert!(target_par.staging.temp_files().is_empty());
}

#[tokio::test]
async fn parallel_scheduler_preserves_deep_chain_dependency_order() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let mut chain = Vec::new();
    for index in 0..24usize {
        let name = format!("chain-{index:02}");
        let references: Vec<&str> = chain
            .last()
            .map(|previous: &String| vec![previous.as_str()])
            .unwrap_or_default();
        chain.push(source.nix.add_path(
            &name,
            format!("chain-content-{index}").as_bytes(),
            &references,
            None,
            None,
        ));
    }
    let root = chain.last().cloned().unwrap();
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_manifest_delay(Duration::from_millis(15));
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_paths = 8;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root,
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_total, 24);
    assert_eq!(report.paths_imported, 24);
    let (_, max_active) = source_port.manifest_stats();
    assert_eq!(max_active, 1, "a chain has no independent ready paths");
    assert_eq!(target.nix.import_order(), chain);
}

#[tokio::test]
async fn parallel_paths_are_clamped_to_staging_concurrent_transfer_limit() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (_, root) = fanout_fixture(&source, 2);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_manifest_delay(Duration::from_millis(20));
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_paths = 4;
    options.staging.max_concurrent_transfers = 1;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root,
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 3);
    let (_, max_active) = source_port.manifest_stats();
    assert_eq!(
        max_active, 1,
        "staging transfer limit must clamp path concurrency"
    );
}

#[tokio::test]
async fn parallel_scheduler_imports_cycles_sequentially_in_deterministic_order() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let cyc_a = path("cyc-a");
    let cyc_b = path("cyc-b");
    source
        .nix
        .add_path("cyc-a", b"cycle-a-content", &[&cyc_b], None, None);
    source
        .nix
        .add_path("cyc-b", b"cycle-b-content", &[&cyc_a], None, None);
    let root = source
        .nix
        .add_path("cycle-root", b"cycle-root-content", &[&cyc_a], None, None);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_manifest_delay(Duration::from_millis(20));
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_paths = 4;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 3);
    let (_, max_active) = source_port.manifest_stats();
    assert_eq!(
        max_active, 1,
        "cycle fallback group must import sequentially"
    );
    assert_eq!(target.nix.import_order(), vec![cyc_a, cyc_b, root.clone()]);
    assert_eq!(target.gc.active_count(), 0);
    assert!(target.staging.temp_files().is_empty());
}

#[tokio::test]
async fn cycle_scc_import_precedes_path_earlier_root_and_stays_sequential() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let cyc_a = path("zzz-a");
    let cyc_b = path("zzz-b");
    let root = path("aaa-root");
    source
        .nix
        .add_path("zzz-a", b"cycle-a", &[&cyc_b], None, None);
    source
        .nix
        .add_path("zzz-b", b"cycle-b", &[&cyc_a], None, None);
    source.nix.add_path_at(
        &root,
        b"root-before-cycle-in-path-order",
        &[&cyc_a],
        None,
        None,
    );
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_manifest_delay(Duration::from_millis(15));
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_paths = 4;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 3);
    let (_, max_active) = source_port.manifest_stats();
    assert_eq!(max_active, 1, "cycle SCC must import sequentially");
    assert_eq!(
        target.nix.import_order(),
        vec![cyc_a, cyc_b, root],
        "cycle SCC must precede a root that sorts earlier by path"
    );
}

#[tokio::test]
async fn parallel_path_failures_fallback_and_quarantine_are_isolated() {
    let source1 = NodeKit::new(1);
    let source2 = NodeKit::new(3);
    let target = NodeKit::new(2);
    let (_, root) = fanout_fixture(&source1, 2);
    let (_, root2) = fanout_fixture(&source2, 2);
    assert_eq!(root, root2);
    let service1 = publish_source(&source1, target.node_id, &root).await;
    let service2 = publish_source(&source2, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source1.node_id, service1);
    source_port.add_server(source2.node_id, service2);
    source_port.set_manifest_delay(Duration::from_millis(10));
    source_port.set_fault(source1.node_id, Fault::TamperChunkOnce);
    let mut options = target_options(&target, &[source1.node_id, source2.node_id]);
    options.limits.transfer.max_parallel_paths = 2;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                source_option(source1.node_id, "fake-ticket-1"),
                source_option(source2.node_id, "fake-ticket-3"),
            ],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.paths_imported, 3);
    assert_eq!(report.source_node_id, Some(source2.node_id));
    assert!(target_service.is_source_quarantined(source1.node_id));
    assert!(!target_service.is_source_quarantined(source2.node_id));
    assert_eq!(target.nix.import_order().len(), 3);
    assert_eq!(target.nix.import_order().last(), Some(&root));
    assert_eq!(target.gc.active_count(), 0);
    assert!(target.staging.temp_files().is_empty());
}

#[tokio::test]
async fn parallel_path_failure_keeps_completed_paths_without_partial_imports() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (leaves, root) = fanout_fixture(&source, 2);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_manifest_delay(Duration::from_millis(10));
    target.nix.fail_import_for(&leaves[1]);
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_paths = 2;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let error = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![source_option(source.node_id, "fake-ticket-1")],
            root: root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "store.import");
    assert!(target.nix.metadata(&leaves[0]).is_some());
    assert!(target.nix.metadata(&leaves[1]).is_none());
    assert!(target.nix.metadata(&root).is_none());
    assert_eq!(target.gc.active_count(), 0);
    assert!(target.gc.persistent_roots().is_empty());
    assert!(target.staging.temp_files().is_empty());
}

#[tokio::test]
async fn parallel_cancellation_stops_scheduling_and_finishes_inflight_imports_safely() {
    let source = NodeKit::new(1);
    let target = NodeKit::new(2);
    let (leaves, root) = fanout_fixture(&source, 4);
    let source_service = publish_source(&source, target.node_id, &root).await;
    let source_port = Arc::new(FakeSourcePort::new(target.node_id));
    source_port.add_server(source.node_id, source_service);
    source_port.set_manifest_delay(Duration::from_millis(15));
    let cancel = StorePathCancellation::new();
    let cancel_hook = cancel.clone();
    let seen_imports = Arc::new(AtomicU64::new(0));
    let seen_hook = seen_imports.clone();
    target.nix.set_import_hook(Arc::new(move |_| {
        seen_hook.fetch_add(1, Ordering::SeqCst);
        cancel_hook.cancel();
    }));
    let mut options = target_options(&target, &[source.node_id]);
    options.limits.transfer.max_parallel_paths = 2;
    let target_service = target.service(
        options,
        Some(source_port.clone() as Arc<dyn StorePathSourcePort>),
    );
    let error = target_service
        .pull_closure_controlled(
            StoreClosurePullRequest {
                sources: vec![source_option(source.node_id, "fake-ticket-1")],
                root: root.clone(),
                closure_digest: None,
                idempotency_key: None,
            },
            cancel,
            None,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "store.cancelled");
    let imported = seen_imports.load(Ordering::SeqCst);
    assert!((1..=2).contains(&imported), "in-flight imports: {imported}");
    assert!(target.nix.metadata(&leaves[2]).is_none());
    assert!(target.nix.metadata(&leaves[3]).is_none());
    assert!(target.nix.metadata(&root).is_none());
    assert!(target.gc.persistent_roots().is_empty());
    assert_eq!(target.gc.active_count(), 0);
    assert!(target.staging.temp_files().is_empty());
}
