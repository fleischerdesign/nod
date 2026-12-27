//! Manual/ignored release benchmark for core store-path distribution over
//! real multi-endpoint Iroh (node protocol + store-path-v1, no relay/DHT
//! unless the direct-vs-relay case explicitly starts a local self-hosted
//! relay).
//!
//! Run with:
//! `cargo test --release -p nod-infrastructure --test store_path_benchmark -- --ignored --nocapture`
//!
//! The scale cases use a deterministic filesystem/in-memory Nix store port and
//! real staging/temp disk files through `StoreDistributionService`, real
//! manifests/signing/chunking and real Iroh protocol endpoints; a separate
//! case uses real Nix CLI export/import on a 100 MiB custom store. Every case
//! prints one `STORE_PATH_BENCH <json>` line.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use iroh_relay::server::{
    CertConfig, RelayConfig as RelayServerConfig, Server as RelayServer, ServerConfig, TlsConfig,
};

use nod_application::remote_security::RemoteSecurityService;
use nod_application::store_path::{
    StoreDistributionOptions, StoreDistributionService, StorePeerGrant,
};
use nod_domain::artifact::ArtifactHash;
use nod_domain::capability::{NodeCapabilityId, NodeDescriptor};
use nod_domain::errors::NodError;
use nod_domain::identity::{IdentityState, NodeId, NodeKeypair, TrustState};
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig, NodeConfig, NodePeerConfig};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
};
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::store_path::{
    StoreClosureStream, StorePathChunkStream, StorePathGcLeasePort, StorePathListStream,
    StorePathManifestStream, StorePathNixPort, StorePathPorts, StorePathSourcePort,
};
use nod_domain::ports::transport::TransportPort;
use nod_domain::store_path::{
    ChunkingSpec, ExportedNar, NarChunk, NixSha256, StoreClosureEntry, StoreClosurePage,
    StoreClosurePageRequest, StoreClosurePullRequest, StorePathChunkData, StorePathChunkRequest,
    StorePathError, StorePathGcLease, StorePathGcLeaseEntry, StorePathImportOutcome,
    StorePathLeaseKind, StorePathLimits, StorePathManifest, StorePathManifestRequest,
    StorePathMetadata, StorePathSource, StorePathValidity, StoreStagingLimits,
};
use nod_domain::time::now;
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::node_protocol::NodeProtocolServer;
use nod_infrastructure::state::{
    PrivateApprovalStore, PrivateAuthorityStore, PrivatePlatformPolicyStore,
};
use nod_infrastructure::store_path::chunking::chunk_slice;
use nod_infrastructure::store_path::iroh_client::StorePathIrohClient;
use nod_infrastructure::store_path::locks::FileStorePathLocks;
use nod_infrastructure::store_path::nix::LocalStorePathNix;
use nod_infrastructure::store_path::staging::{
    LocalStorePathStaging, StagingClock, StagingEngineConfig,
};
use nod_infrastructure::store_path::state::FileStorePathState;
use nod_infrastructure::transport::{IrohBindOptions, IrohTransport};

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn elapsed_ms(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1000.0
}

fn throughput_mib_s(bytes: u64, elapsed: Duration) -> f64 {
    if elapsed.as_secs_f64() <= 0.0 {
        0.0
    } else {
        mib(bytes) / elapsed.as_secs_f64()
    }
}

fn emit(phase: &str, value: serde_json::Value) {
    let mut object = serde_json::Map::new();
    object.insert("phase".into(), serde_json::Value::String(phase.into()));
    if let serde_json::Value::Object(fields) = value {
        object.extend(fields);
    }
    println!("STORE_PATH_BENCH {}", serde_json::Value::Object(object));
}

fn pseudo_random_bytes(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.max(1);
    let mut out = Vec::with_capacity(length);
    while out.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(length);
    out
}

fn bench_path(id: u64, label: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut value = id + 1;
    let mut hash = Vec::with_capacity(32);
    for _ in 0..32 {
        hash.push(ALPHABET[(value % 32) as usize]);
        value /= 32;
    }
    hash.reverse();
    format!(
        "/nix/store/{}-bench-{label}",
        String::from_utf8(hash).unwrap()
    )
}

#[derive(Clone)]
struct BenchNix {
    inner: Arc<Mutex<BenchNixInner>>,
    export_calls: Arc<AtomicU64>,
    export_bytes: Arc<AtomicU64>,
    import_calls: Arc<AtomicU64>,
    import_bytes: Arc<AtomicU64>,
}

struct BenchPath {
    entry: StoreClosureEntry,
    data: Vec<u8>,
}

#[derive(Default)]
struct BenchNixInner {
    paths: BTreeMap<String, BenchPath>,
}

impl BenchNix {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BenchNixInner::default())),
            export_calls: Arc::new(AtomicU64::new(0)),
            export_bytes: Arc::new(AtomicU64::new(0)),
            import_calls: Arc::new(AtomicU64::new(0)),
            import_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    fn add_path(&self, path: String, data: Vec<u8>, references: Vec<String>) {
        let entry = StoreClosureEntry {
            path: path.clone(),
            references,
            deriver: None,
            nar_hash: NixSha256::of_bytes(&data),
            nar_size: data.len() as u64,
            sigs: Vec::new(),
            ca: None,
            content_addressed: false,
        };
        self.inner
            .lock()
            .unwrap()
            .paths
            .insert(path, BenchPath { entry, data });
    }

    fn add_metadata_only(&self, entry: StoreClosureEntry) {
        self.inner.lock().unwrap().paths.insert(
            entry.path.clone(),
            BenchPath {
                entry,
                data: Vec::new(),
            },
        );
    }

    fn closure_paths_locked(
        inner: &BenchNixInner,
        root: &str,
    ) -> Result<Vec<String>, StorePathError> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![root.to_string()];
        while let Some(current) = stack.pop() {
            if !seen.insert(current.clone()) {
                continue;
            }
            let Some(item) = inner.paths.get(&current) else {
                return Err(StorePathError::NotFound(format!("missing path {current}")));
            };
            for reference in &item.entry.references {
                stack.push(reference.clone());
            }
        }
        let mut paths: Vec<String> = seen.into_iter().collect();
        paths.sort();
        Ok(paths)
    }

    fn entries_locked(
        inner: &BenchNixInner,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Vec<StoreClosureEntry>, StorePathError> {
        let paths = Self::closure_paths_locked(inner, root)?;
        if paths.len() > limits.max_closure_paths {
            return Err(StorePathError::Limit("closure too large".into()));
        }
        let mut entries = Vec::with_capacity(paths.len());
        for path in paths {
            let entry = inner.paths.get(&path).unwrap().entry.clone();
            entry.validate(limits)?;
            entries.push(entry);
        }
        Ok(entries)
    }

    fn reset_counters(&self) {
        self.export_calls.store(0, Ordering::SeqCst);
        self.export_bytes.store(0, Ordering::SeqCst);
        self.import_calls.store(0, Ordering::SeqCst);
        self.import_bytes.store(0, Ordering::SeqCst);
    }

    fn counters(&self) -> (u64, u64, u64, u64) {
        (
            self.export_calls.load(Ordering::SeqCst),
            self.export_bytes.load(Ordering::SeqCst),
            self.import_calls.load(Ordering::SeqCst),
            self.import_bytes.load(Ordering::SeqCst),
        )
    }
}

struct BenchClosureStream {
    entries: Vec<StoreClosureEntry>,
    position: usize,
}

#[async_trait]
impl StoreClosureStream for BenchClosureStream {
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

struct BenchListStream {
    paths: Vec<String>,
    position: usize,
}

#[async_trait]
impl StorePathListStream for BenchListStream {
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
impl StorePathNixPort for BenchNix {
    async fn query_path_metadata(&self, path: &str) -> Result<StorePathMetadata, StorePathError> {
        let inner = self.inner.lock().unwrap();
        let item = inner
            .paths
            .get(path)
            .ok_or_else(|| StorePathError::NotFound(path.to_string()))?;
        Ok(StorePathMetadata {
            store_path: item.entry.path.clone(),
            nar_hash: item.entry.nar_hash,
            nar_size: item.entry.nar_size,
            references: item.entry.references.clone(),
            deriver: item.entry.deriver.clone(),
            ca: item.entry.ca.clone(),
            signatures: item.entry.sigs.clone(),
        })
    }

    async fn query_closure(
        &self,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StoreClosureStream>, StorePathError> {
        let entries = BenchNix::entries_locked(&self.inner.lock().unwrap(), root, limits)?;
        Ok(Box::new(BenchClosureStream {
            entries,
            position: 0,
        }))
    }

    async fn query_requisites(
        &self,
        root: &str,
        _limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathListStream>, StorePathError> {
        let paths = BenchNix::closure_paths_locked(&self.inner.lock().unwrap(), root)?;
        Ok(Box::new(BenchListStream { paths, position: 0 }))
    }

    async fn export_nar(
        &self,
        path: &str,
        destination: &Path,
        limits: &StorePathLimits,
    ) -> Result<ExportedNar, StorePathError> {
        let item = {
            let inner = self.inner.lock().unwrap();
            let item = inner
                .paths
                .get(path)
                .ok_or_else(|| StorePathError::NotFound(path.to_string()))?;
            if limits.max_nar_bytes > 0 && item.entry.nar_size > limits.max_nar_bytes {
                return Err(StorePathError::Limit("nar too large".into()));
            }
            (item.entry.nar_hash, item.entry.nar_size, item.data.clone())
        };
        std::fs::write(destination, &item.2)
            .map_err(|error| StorePathError::Io(format!("cannot write NAR: {error}")))?;
        self.export_calls.fetch_add(1, Ordering::SeqCst);
        self.export_bytes
            .fetch_add(item.2.len() as u64, Ordering::SeqCst);
        Ok(ExportedNar {
            nar_hash: item.0,
            nar_size: item.1,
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
        let mut inner = self.inner.lock().unwrap();
        if let Some(existing) = inner.paths.get(&manifest.store_path) {
            if existing.entry.nar_hash == manifest.nar_hash
                && existing.entry.nar_size == manifest.nar_size
            {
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
        let entry = StoreClosureEntry {
            path: manifest.store_path.clone(),
            references: manifest.references.clone(),
            deriver: manifest.deriver.clone(),
            nar_hash: manifest.nar_hash,
            nar_size: manifest.nar_size,
            sigs: manifest.sigs.clone(),
            ca: manifest.ca.clone(),
            content_addressed: manifest.ca.is_some(),
        };
        inner.paths.insert(
            manifest.store_path.clone(),
            BenchPath { entry, data: bytes },
        );
        self.import_calls.fetch_add(1, Ordering::SeqCst);
        self.import_bytes
            .fetch_add(manifest.nar_size, Ordering::SeqCst);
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
        match inner.paths.get(path) {
            Some(item)
                if item.entry.nar_hash == expected.nar_hash
                    && item.entry.nar_size == expected.nar_size =>
            {
                Ok(StorePathValidity::Valid)
            }
            Some(_) => Ok(StorePathValidity::Conflict),
            None => Ok(StorePathValidity::Missing),
        }
    }

    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), StorePathError> {
        let mut actual = BenchNix::closure_paths_locked(&self.inner.lock().unwrap(), root)?;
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
        let pieces = chunk_slice(&bytes, *chunking);
        let mut offset = 0u64;
        let mut chunks = Vec::with_capacity(pieces.len());
        for piece in pieces {
            let raw_len = u64::try_from(piece.len())
                .map_err(|_| StorePathError::Limit("chunk length overflow".into()))?;
            if raw_len > limits.normalized_chunk_bytes() {
                return Err(StorePathError::Limit("chunk exceeds limit".into()));
            }
            chunks.push(NarChunk {
                content_hash: ArtifactHash::of_bytes(&piece),
                offset,
                raw_len,
            });
            offset = offset.saturating_add(raw_len);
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
        Ok(64 * 1024 * 1024 * 1024)
    }
}

#[derive(Clone, Default)]
struct BenchGc {
    seq: Arc<AtomicU64>,
    active: Arc<Mutex<BTreeMap<String, StorePathGcLease>>>,
    roots: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl StorePathGcLeasePort for BenchGc {
    async fn register_export_lease(
        &self,
        store_path: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let id = format!("bench-export-{seq}");
        let lease = StorePathGcLease {
            lease_id: id.clone(),
            kind: StorePathLeaseKind::Export,
            entries: vec![StorePathGcLeaseEntry {
                store_path: store_path.to_string(),
                root_link: format!("/nonexistent/bench/lease-{seq}"),
            }],
        };
        self.active.lock().unwrap().insert(id, lease.clone());
        Ok(lease)
    }

    async fn register_import_lease(
        &self,
        store_paths: &[String],
        _owner: &str,
    ) -> Result<StorePathGcLease, StorePathError> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let id = format!("bench-import-{seq}");
        let lease = StorePathGcLease {
            lease_id: id.clone(),
            kind: StorePathLeaseKind::Import,
            entries: store_paths
                .iter()
                .enumerate()
                .map(|(index, store_path)| StorePathGcLeaseEntry {
                    store_path: store_path.clone(),
                    root_link: format!("/nonexistent/bench/import-{seq}-{index}"),
                })
                .collect(),
        };
        self.active.lock().unwrap().insert(id, lease.clone());
        Ok(lease)
    }

    async fn release_lease(&self, lease: &StorePathGcLease) -> Result<(), StorePathError> {
        self.active.lock().unwrap().remove(&lease.lease_id);
        Ok(())
    }

    async fn register_persistent_root(&self, root: &str) -> Result<String, StorePathError> {
        let link = format!(
            "/nonexistent/bench/roots/{}.root",
            nod_domain::store_path::path_hash_key(root)?
        );
        self.roots.lock().unwrap().push(link.clone());
        Ok(link)
    }

    async fn cleanup_stale_leases(&self) -> Result<u64, StorePathError> {
        let count = self.active.lock().unwrap().len() as u64;
        self.active.lock().unwrap().clear();
        Ok(count)
    }
}

struct BenchServer {
    transport: Arc<IrohTransport>,
    server: NodeProtocolServer,
    ticket: String,
    _state: tempfile::TempDir,
}

struct NoopExecutor {
    descriptor: NodeDescriptor,
}

#[async_trait]
impl CapabilityExecutorPort for NoopExecutor {
    async fn execute_capability(
        &self,
        _request: CapabilityRequest,
        _progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        Err(NodError::capability(
            "capability.unavailable",
            "benchmark server does not execute capabilities",
        ))
    }

    fn descriptor(&self) -> NodeDescriptor {
        self.descriptor.clone()
    }
}

#[derive(Clone)]
enum TransportMode {
    Direct,
    Relay { url: String, cert_der: Vec<u8> },
}

fn node_config(
    node_id: NodeId,
    peers: BTreeMap<String, NodePeerConfig>,
    mode: &TransportMode,
) -> NodeConfig {
    let mut config = NodeConfig::default();
    config.identity.node_id = Some(node_id.to_hex());
    config.trust.tenant = Some("bench".into());
    config.trust.trust_domain = Some("default".into());
    config.capabilities.enabled = vec![NodeCapabilityId::parse("store.serve").unwrap()];
    config.peers = peers;
    config.transport.iroh = match mode {
        TransportMode::Direct => IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            port: 0,
            ..Default::default()
        },
        TransportMode::Relay { url, .. } => IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::Configured,
            relay_urls: vec![url.clone()],
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            port: 0,
            ..Default::default()
        },
    };
    config
}

fn bind_options(mode: &TransportMode) -> IrohBindOptions {
    match mode {
        TransportMode::Direct => IrohBindOptions::default(),
        TransportMode::Relay { cert_der, .. } => IrohBindOptions {
            extra_tls_roots: vec![cert_der.clone()],
            relay_only: true,
            ..Default::default()
        },
    }
}

fn peer(node_id: NodeId) -> NodePeerConfig {
    NodePeerConfig {
        node_id: node_id.to_hex(),
        endpoint: None,
        expected_capabilities: vec![NodeCapabilityId::parse("store.serve").unwrap()],
        namespaces: Vec::new(),
        store_serve: true,
        max_concurrent_requests: Some(32),
        max_bytes_per_sec: None,
    }
}

fn staging_limits() -> StoreStagingLimits {
    StoreStagingLimits {
        max_bytes: 1024 * 1024 * 1024,
        max_disk_percent: 90,
        min_free_bytes: 0,
        ttl_secs: 3600,
        max_concurrent_transfers: 32,
        cleanup_interval_secs: 30,
    }
}

fn ports(
    nix: BenchNix,
    staging_root: &Path,
    state_root: &Path,
    locks_root: &Path,
    source: Option<Arc<dyn StorePathSourcePort>>,
) -> StorePathPorts {
    let clock: StagingClock = Arc::new(now);
    let staging = Arc::new(
        LocalStorePathStaging::open(
            staging_root,
            StagingEngineConfig::from_store_limits(&staging_limits()),
            clock,
        )
        .unwrap(),
    );
    let state = Arc::new(FileStorePathState::new(state_root).unwrap());
    let locks = Arc::new(FileStorePathLocks::new(locks_root));
    let gc = Arc::new(BenchGc::default());
    StorePathPorts {
        nix: Arc::new(nix),
        source,
        serve: None,
        staging,
        gc_leases: gc,
        state,
        locks,
    }
}

fn wire_sent(transport: &IrohTransport) -> u64 {
    let endpoint = transport.endpoint();
    let metrics = endpoint.metrics();
    let socket = &metrics.socket;
    socket.send_ipv4.get() + socket.send_ipv6.get() + socket.send_relay.get()
}

fn wire_received(transport: &IrohTransport) -> u64 {
    let endpoint = transport.endpoint();
    let metrics = endpoint.metrics();
    let socket = &metrics.socket;
    socket.recv_data_ipv4.get()
        + socket.recv_data_ipv6.get()
        + socket.recv_data_relay.get()
        + socket.recv_data_custom.get()
}

struct DropChunkStream {
    inner: Box<dyn StorePathChunkStream>,
    yielded: bool,
    armed: Arc<AtomicBool>,
}

#[async_trait]
impl StorePathChunkStream for DropChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<StorePathChunkData>, StorePathError> {
        if self.yielded {
            self.armed.store(false, Ordering::SeqCst);
            return Err(StorePathError::Unavailable(
                "benchmark simulated mid-chunk drop".into(),
            ));
        }
        self.yielded = true;
        self.inner.next_chunk().await
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        self.inner.close().await
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

struct DropSourcePort {
    inner: Arc<dyn StorePathSourcePort>,
    armed: Arc<AtomicBool>,
}

#[async_trait]
impl StorePathSourcePort for DropSourcePort {
    async fn fetch_closure_page(
        &self,
        source: &StorePathSource,
        request: &StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError> {
        self.inner.fetch_closure_page(source, request).await
    }

    async fn open_manifest_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathManifestRequest,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
        self.inner
            .open_manifest_stream(source, request, limits)
            .await
    }

    async fn open_chunk_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
        let stream = self.inner.open_chunk_stream(source, request).await?;
        if self.armed.load(Ordering::SeqCst) {
            return Ok(Box::new(DropChunkStream {
                inner: stream,
                yielded: false,
                armed: self.armed.clone(),
            }));
        }
        Ok(stream)
    }
}

struct BenchEnv {
    source_server: BenchServer,
    target_transport: Arc<IrohTransport>,
    target_service: Arc<StoreDistributionService>,
    source_id: NodeId,
    root: String,
    closure_digest: ArtifactHash,
    target_nix: BenchNix,
}

impl BenchEnv {
    fn request(&self) -> StoreClosurePullRequest {
        StoreClosurePullRequest {
            sources: vec![StorePathSource {
                node_id: self.source_id,
                ticket: self.source_server.ticket.clone(),
            }],
            root: self.root.clone(),
            closure_digest: Some(self.closure_digest),
            idempotency_key: None,
        }
    }

    async fn pull_measured(
        &self,
    ) -> (
        Result<nod_domain::store_path::StorePullReport, StorePathError>,
        Duration,
        u64,
        u64,
    ) {
        let source_tx_before = wire_sent(&self.source_server.transport);
        let target_rx_before = wire_received(&self.target_transport);
        let started = Instant::now();
        let result = self.target_service.pull_closure(self.request()).await;
        let elapsed = started.elapsed();
        let source_tx = wire_sent(&self.source_server.transport).saturating_sub(source_tx_before);
        let target_rx = wire_received(&self.target_transport).saturating_sub(target_rx_before);
        (result, elapsed, source_tx, target_rx)
    }

    async fn shutdown(self) {
        let target = self.target_transport;
        let source = self.source_server;
        let _ = target.close().await;
        source.server.shutdown().await;
        let _ = source.transport.close().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn setup_env(
    temp_root: &Path,
    name: &str,
    source_nix: BenchNix,
    target_nix: BenchNix,
    root: &str,
    source_key: Arc<NodeKeypair>,
    target_key: Arc<NodeKeypair>,
    mode: TransportMode,
    max_parallel_chunks: usize,
    max_parallel_paths: usize,
    chunk_request_entries: usize,
    drop_once: bool,
    preseed_except_root: bool,
) -> BenchEnv {
    let source_id = source_key.node_id();
    let target_id = target_key.node_id();
    let source_config = node_config(
        source_id,
        BTreeMap::from([("target".to_string(), peer(target_id))]),
        &mode,
    );
    let target_config = node_config(
        target_id,
        BTreeMap::from([("source".to_string(), peer(source_id))]),
        &mode,
    );

    let source_dir = temp_root.join(format!("{name}-source"));
    let target_dir = temp_root.join(format!("{name}-target"));
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::create_dir_all(&target_dir).unwrap();

    let source_ports = ports(
        source_nix.clone(),
        &source_dir.join("staging"),
        &source_dir.join("state"),
        &source_dir.join("locks"),
        None,
    );
    let mut source_options = StoreDistributionOptions::new(source_id)
        .with_signing_key(source_key.clone())
        .with_serving(true, Vec::new())
        .with_peer_grant(target_id, StorePeerGrant::default());
    source_options.trust.require_nix_signatures = false;
    let source_service = Arc::new(StoreDistributionService::new(source_ports, source_options));
    source_service.initialize().await.unwrap();
    let reference = source_service
        .publish_closure(root, "bench", None)
        .await
        .unwrap();

    let source_transport = IrohTransport::bind_with_options(
        &source_config.transport.iroh,
        &source_key,
        bind_options(&mode),
    )
    .await
    .unwrap();
    if matches!(mode, TransportMode::Relay { .. }) {
        source_transport
            .wait_online(Duration::from_secs(5))
            .await
            .unwrap();
    }
    let source_ticket = source_transport.ticket().unwrap().encode().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let identity_store = Arc::new(FileIdentityStateStore::for_state(state_dir.path()));
    let anchors = source_config.peer_trust_anchors().unwrap();
    identity_store
        .save(&IdentityState {
            trust: TrustState::new(Some("bench".into()), Some("default".into()), &anchors),
            ..Default::default()
        })
        .unwrap();
    let remote = Arc::new(
        RemoteSecurityService::new(
            identity_store,
            Arc::new(PrivateAuthorityStore::new(state_dir.path())),
            Arc::new(PrivateApprovalStore::new(state_dir.path())),
            Arc::new(PrivatePlatformPolicyStore::new(state_dir.path())),
            None,
            &source_config,
        )
        .unwrap(),
    );
    let security =
        RemoteSecurityService::protocol_context(remote, Arc::new(RwLock::new(None)), None, None);
    let descriptor = NodeDescriptor {
        node_id: source_id.to_hex(),
        ..Default::default()
    };
    let router = Arc::new(
        nod_infrastructure::store_path::server::StorePathServeRouter::new(
            Some(source_service.clone()),
            None,
        ),
    );
    let server = NodeProtocolServer::start_with_store_path(
        source_transport.clone(),
        source_config,
        source_key,
        descriptor.clone(),
        Arc::new(NoopExecutor {
            descriptor: descriptor.clone(),
        }),
        security,
        Some(router),
    )
    .await
    .unwrap();
    let source_server = BenchServer {
        transport: source_transport,
        server,
        ticket: source_ticket,
        _state: state_dir,
    };

    let target_transport = IrohTransport::bind_with_options(
        &target_config.transport.iroh,
        &target_key,
        bind_options(&mode),
    )
    .await
    .unwrap();
    if matches!(mode, TransportMode::Relay { .. }) {
        target_transport
            .wait_online(Duration::from_secs(5))
            .await
            .unwrap();
    }
    let client = Arc::new(StorePathIrohClient::new(
        target_config.clone(),
        target_key.clone(),
        target_transport.clone(),
        Duration::from_secs(180),
    ));
    let source_port: Arc<dyn StorePathSourcePort> = if drop_once {
        Arc::new(DropSourcePort {
            inner: client.clone(),
            armed: Arc::new(AtomicBool::new(true)),
        })
    } else {
        client as Arc<dyn StorePathSourcePort>
    };
    let target_ports = ports(
        target_nix.clone(),
        &target_dir.join("staging"),
        &target_dir.join("state"),
        &target_dir.join("locks"),
        Some(source_port),
    );
    let mut target_options = StoreDistributionOptions::new(target_id)
        .with_signing_key(target_key.clone())
        .with_serving(false, Vec::new());
    target_options.trust.trusted_nodes = vec![source_id];
    target_options.trust.require_nix_signatures = false;
    let path_limits = StorePathLimits {
        max_chunk_request_entries: chunk_request_entries,
        ..StorePathLimits::default()
    };
    let mut transfer_limits = nod_domain::store_path::StoreTransferLimits {
        max_parallel_chunks,
        max_parallel_paths,
        ..Default::default()
    };
    if drop_once {
        transfer_limits.quarantine_secs = 1;
    }
    target_options.limits = nod_domain::ports::store_path::StorePathServiceLimits {
        paths: path_limits.clone(),
        transfer: transfer_limits,
    };
    let target_service = Arc::new(StoreDistributionService::new(target_ports, target_options));
    target_service.initialize().await.unwrap();

    if preseed_except_root {
        let entries =
            BenchNix::entries_locked(&source_nix.inner.lock().unwrap(), root, &path_limits)
                .unwrap();
        for entry in entries.into_iter().filter(|entry| entry.path != root) {
            target_nix.add_metadata_only(entry);
        }
    }

    BenchEnv {
        source_server,
        target_transport,
        target_service,
        source_id,
        root: root.to_string(),
        closure_digest: reference.closure_digest,
        target_nix,
    }
}

fn build_chain(nix: &BenchNix, count: u64, bytes_per_path: usize, seed: u64) -> String {
    let mut previous: Option<String> = None;
    let mut root = String::new();
    for index in 0..count {
        let path = bench_path(index, &format!("p{index:04}"));
        let data = if bytes_per_path >= 1024 * 1024 && index == 0 {
            vec![0xABu8; bytes_per_path]
        } else {
            pseudo_random_bytes(bytes_per_path, seed + index)
        };
        let references = previous.iter().cloned().collect::<Vec<_>>();
        nix.add_path(path.clone(), data, references);
        previous = Some(path.clone());
        root = path;
    }
    root
}

fn build_fanout(nix: &BenchNix, count: u64, bytes_per_path: usize, seed: u64) -> String {
    let mut leaves = Vec::with_capacity(count as usize);
    for index in 0..count {
        let path = bench_path(index, &format!("leaf{index:03}"));
        nix.add_path(
            path.clone(),
            pseudo_random_bytes(bytes_per_path, seed + index),
            Vec::new(),
        );
        leaves.push(path);
    }
    leaves.sort();
    let root = bench_path(count, &format!("fanout-root-{seed:x}"));
    nix.add_path(root.clone(), pseudo_random_bytes(4096, seed), leaves);
    root
}

fn build_single(nix: &BenchNix, label: &str, bytes: usize, seed: u64) -> String {
    let path = bench_path(0, label);
    nix.add_path(path.clone(), pseudo_random_bytes(bytes, seed), Vec::new());
    path
}

fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if metadata.is_dir() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                make_writable(&entry.path());
            }
        }
    } else {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
    }
}

fn run_command(command: &mut Command) -> String {
    let output = command.output().expect("command launches");
    assert!(
        output.status.success(),
        "command failed: {command:?}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct LocalRelay {
    server: Option<RelayServer>,
    url: String,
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
        let url = server.https_url().expect("local relay url").to_string();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn store_path_benchmark_suite() {
    let temp = tempfile::tempdir().unwrap();

    // ---- 1000-path / ~100 MiB cold vs near-seeded delta ----
    {
        let count = 1000u64;
        let bytes_per_path = 100 * 1024usize;
        let source_nix = BenchNix::new();
        let root = build_chain(&source_nix, count, bytes_per_path, 0x1000);
        let source_key = Arc::new(NodeKeypair::from_secret_bytes([101; 32]));
        let target_key = Arc::new(NodeKeypair::from_secret_bytes([102; 32]));
        let target_nix = BenchNix::new();
        let env = setup_env(
            temp.path(),
            "chain-cold",
            source_nix.clone(),
            target_nix,
            &root,
            source_key.clone(),
            target_key.clone(),
            TransportMode::Direct,
            8,
            2,
            64,
            false,
            false,
        )
        .await;
        source_nix.reset_counters();
        let (result, elapsed, source_tx, target_rx) = env.pull_measured().await;
        let report = result.unwrap();
        let (export_calls, export_bytes, _, _) = source_nix.counters();
        let (_, _, import_calls, import_bytes) = env.target_nix.counters();
        assert_eq!(report.paths_imported, count);
        emit(
            "chain_1000_cold",
            serde_json::json!({
                "paths": count,
                "bytes_per_path": bytes_per_path,
                "total_raw_bytes": report.bytes_missing,
                "bytes_downloaded": report.bytes_downloaded,
                "chunks_downloaded": report.chunks_downloaded,
                "elapsed_ms": elapsed_ms(elapsed),
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, elapsed),
                "paths_per_s": count as f64 / elapsed.as_secs_f64(),
                "source_wire_sent_bytes": source_tx,
                "target_wire_received_bytes": target_rx,
                "wire_overhead_ratio": target_rx as f64 / report.bytes_downloaded.max(1) as f64,
                "source_export_calls": export_calls,
                "source_export_bytes": export_bytes,
                "target_import_calls": import_calls,
                "target_import_bytes": import_bytes,
            }),
        );
        env.shutdown().await;

        // Near-seeded delta: 999 of 1000 paths are already valid locally.
        let target_nix = BenchNix::new();
        let env = setup_env(
            temp.path(),
            "chain-delta",
            source_nix.clone(),
            target_nix,
            &root,
            source_key,
            target_key,
            TransportMode::Direct,
            8,
            2,
            64,
            false,
            true,
        )
        .await;
        source_nix.reset_counters();
        let (result, elapsed, source_tx, target_rx) = env.pull_measured().await;
        let report = result.unwrap();
        let (export_calls, export_bytes, _, _) = source_nix.counters();
        let (_, _, import_calls, import_bytes) = env.target_nix.counters();
        assert_eq!(report.paths_total, count);
        assert_eq!(report.paths_already_present, count - 1);
        assert_eq!(report.paths_missing, 1);
        assert_eq!(report.paths_imported, 1);
        emit(
            "chain_1000_delta_near_seeded",
            serde_json::json!({
                "paths": count,
                "paths_already_present": report.paths_already_present,
                "paths_missing": report.paths_missing,
                "bytes_missing": report.bytes_missing,
                "bytes_downloaded": report.bytes_downloaded,
                "chunks_downloaded": report.chunks_downloaded,
                "chunks_reused": report.chunks_reused,
                "elapsed_ms": elapsed_ms(elapsed),
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, elapsed),
                "source_wire_sent_bytes": source_tx,
                "target_wire_received_bytes": target_rx,
                "source_export_calls": export_calls,
                "source_export_bytes": export_bytes,
                "target_import_calls": import_calls,
                "target_import_bytes": import_bytes,
            }),
        );
        env.shutdown().await;
    }

    // ---- many small paths (1000 × 4 KiB) ----
    {
        let count = 1000u64;
        let bytes_per_path = 4 * 1024usize;
        let source_nix = BenchNix::new();
        let root = build_chain(&source_nix, count, bytes_per_path, 0x2000);
        let source_key = Arc::new(NodeKeypair::from_secret_bytes([111; 32]));
        let target_key = Arc::new(NodeKeypair::from_secret_bytes([112; 32]));
        let env = setup_env(
            temp.path(),
            "small-paths",
            source_nix.clone(),
            BenchNix::new(),
            &root,
            source_key,
            target_key,
            TransportMode::Direct,
            8,
            2,
            64,
            false,
            false,
        )
        .await;
        source_nix.reset_counters();
        let (result, elapsed, source_tx, target_rx) = env.pull_measured().await;
        let report = result.unwrap();
        assert_eq!(report.paths_imported, count);
        emit(
            "many_small_paths_1000",
            serde_json::json!({
                "paths": count,
                "bytes_per_path": bytes_per_path,
                "total_raw_bytes": report.bytes_missing,
                "bytes_downloaded": report.bytes_downloaded,
                "chunks_downloaded": report.chunks_downloaded,
                "elapsed_ms": elapsed_ms(elapsed),
                "avg_ms_per_path": elapsed_ms(elapsed) / count as f64,
                "paths_per_s": count as f64 / elapsed.as_secs_f64(),
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, elapsed),
                "source_wire_sent_bytes": source_tx,
                "target_wire_received_bytes": target_rx,
                "wire_overhead_ratio": target_rx as f64 / report.bytes_downloaded.max(1) as f64,
            }),
        );
        env.shutdown().await;
    }

    // ---- huge single path (100 MiB) ----
    {
        let bytes = 100 * 1024 * 1024usize;
        let source_nix = BenchNix::new();
        let root = build_single(&source_nix, "huge", bytes, 0x3000);
        let source_key = Arc::new(NodeKeypair::from_secret_bytes([121; 32]));
        let target_key = Arc::new(NodeKeypair::from_secret_bytes([122; 32]));
        let env = setup_env(
            temp.path(),
            "huge-single",
            source_nix.clone(),
            BenchNix::new(),
            &root,
            source_key,
            target_key,
            TransportMode::Direct,
            8,
            2,
            64,
            false,
            false,
        )
        .await;
        source_nix.reset_counters();
        let (result, elapsed, source_tx, target_rx) = env.pull_measured().await;
        let report = result.unwrap();
        let (export_calls, export_bytes, _, _) = source_nix.counters();
        let (_, _, import_calls, import_bytes) = env.target_nix.counters();
        assert_eq!(report.paths_imported, 1);
        assert_eq!(report.bytes_downloaded, bytes as u64);
        emit(
            "huge_single_path_100mib",
            serde_json::json!({
                "raw_nar_bytes": bytes,
                "bytes_downloaded": report.bytes_downloaded,
                "chunks_downloaded": report.chunks_downloaded,
                "elapsed_ms": elapsed_ms(elapsed),
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, elapsed),
                "source_wire_sent_bytes": source_tx,
                "target_wire_received_bytes": target_rx,
                "wire_overhead_ratio": target_rx as f64 / report.bytes_downloaded.max(1) as f64,
                "source_export_calls": export_calls,
                "source_export_bytes": export_bytes,
                "target_import_calls": import_calls,
                "target_import_bytes": import_bytes,
            }),
        );
        env.shutdown().await;
    }

    // ---- parallel chunk bounds and sequential path scheduling gap ----
    {
        let source_nix = BenchNix::new();
        let root = build_chain(&source_nix, 8, 4 * 1024 * 1024, 0x4000);
        let mut results = Vec::new();
        for (label, chunks) in [("chunks_1", 1usize), ("chunks_8", 8usize)] {
            let env = setup_env(
                temp.path(),
                &format!("parallel-{label}"),
                source_nix.clone(),
                BenchNix::new(),
                &root,
                Arc::new(NodeKeypair::from_secret_bytes([131; 32])),
                Arc::new(NodeKeypair::from_secret_bytes([132; 32])),
                TransportMode::Direct,
                chunks,
                2,
                2,
                false,
                false,
            )
            .await;
            let (result, elapsed, _, _) = env.pull_measured().await;
            let report = result.unwrap();
            results.push(serde_json::json!({
                "max_parallel_chunks": chunks,
                "max_parallel_paths": 2,
                "max_chunk_request_entries": 2,
                "elapsed_ms": elapsed_ms(elapsed),
                "bytes_downloaded": report.bytes_downloaded,
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, elapsed),
            }));
            env.shutdown().await;
        }
        emit(
            "parallel_chunk_bounds",
            serde_json::json!({ "runs": results }),
        );
    }
    {
        let source_nix = BenchNix::new();
        // Independent fan-out leaves (plus a small root depending on all of
        // them) so path-level parallelism can overlap real work.
        let root = build_fanout(&source_nix, 16, 1024 * 1024, 0x5000);
        let mut results = Vec::new();
        for (label, paths) in [("paths_1", 1usize), ("paths_8", 8usize)] {
            let env = setup_env(
                temp.path(),
                &format!("parallel-{label}"),
                source_nix.clone(),
                BenchNix::new(),
                &root,
                Arc::new(NodeKeypair::from_secret_bytes([141; 32])),
                Arc::new(NodeKeypair::from_secret_bytes([142; 32])),
                TransportMode::Direct,
                8,
                paths,
                64,
                false,
                false,
            )
            .await;
            let (result, elapsed, _, _) = env.pull_measured().await;
            let report = result.unwrap();
            results.push(serde_json::json!({
                "max_parallel_chunks": 8,
                "max_parallel_paths": paths,
                "paths": 17,
                "elapsed_ms": elapsed_ms(elapsed),
                "bytes_downloaded": report.bytes_downloaded,
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, elapsed),
            }));
            env.shutdown().await;
        }
        emit(
            "parallel_path_bounds",
            serde_json::json!({ "runs": results }),
        );
    }

    // ---- resume after a dropped chunk stream ----
    {
        let bytes = 16 * 1024 * 1024usize;
        let source_nix = BenchNix::new();
        let root = build_single(&source_nix, "resume", bytes, 0x6000);
        let source_key = Arc::new(NodeKeypair::from_secret_bytes([151; 32]));
        let target_key = Arc::new(NodeKeypair::from_secret_bytes([152; 32]));
        let env = setup_env(
            temp.path(),
            "resume",
            source_nix.clone(),
            BenchNix::new(),
            &root,
            source_key,
            target_key,
            TransportMode::Direct,
            8,
            2,
            64,
            true,
            false,
        )
        .await;
        source_nix.reset_counters();
        let (first, first_elapsed, _, _) = env.pull_measured().await;
        let first_error = first.unwrap_err();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let (resumed, resumed_elapsed, _, _) = env.pull_measured().await;
        let report = resumed.unwrap();
        let (export_calls, export_bytes, _, _) = source_nix.counters();
        let (_, _, import_calls, import_bytes) = env.target_nix.counters();
        emit(
            "resume_after_mid_chunk_drop",
            serde_json::json!({
                "raw_nar_bytes": bytes,
                "first_error_code": first_error.code(),
                "first_elapsed_ms": elapsed_ms(first_elapsed),
                "resume_elapsed_ms": elapsed_ms(resumed_elapsed),
                "resumed_bytes_downloaded": report.bytes_downloaded,
                "resumed_chunks_downloaded": report.chunks_downloaded,
                "resumed_chunks_reused": report.chunks_reused,
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, resumed_elapsed),
                "source_export_calls": export_calls,
                "source_export_bytes": export_bytes,
                "target_import_calls": import_calls,
                "target_import_bytes": import_bytes,
            }),
        );
        env.shutdown().await;
    }

    // ---- direct vs local loopback relay ----
    {
        let bytes = 8 * 1024 * 1024usize;
        let source_nix = BenchNix::new();
        let root = build_single(&source_nix, "relay", bytes, 0x7000);
        let mut relay = LocalRelay::spawn().await;
        let mut results = Vec::new();
        for (label, mode) in [
            ("direct", TransportMode::Direct),
            (
                "local_relay",
                TransportMode::Relay {
                    url: relay.url.clone(),
                    cert_der: relay.cert_der.clone(),
                },
            ),
        ] {
            let env = setup_env(
                temp.path(),
                &format!("relay-{label}"),
                source_nix.clone(),
                BenchNix::new(),
                &root,
                Arc::new(NodeKeypair::from_secret_bytes([161; 32])),
                Arc::new(NodeKeypair::from_secret_bytes([162; 32])),
                mode,
                8,
                2,
                64,
                false,
                false,
            )
            .await;
            let (result, elapsed, source_tx, target_rx) = env.pull_measured().await;
            let report = result.unwrap();
            results.push(serde_json::json!({
                "mode": label,
                "raw_nar_bytes": bytes,
                "bytes_downloaded": report.bytes_downloaded,
                "elapsed_ms": elapsed_ms(elapsed),
                "throughput_mib_s": throughput_mib_s(report.bytes_downloaded, elapsed),
                "source_wire_sent_bytes": source_tx,
                "target_wire_received_bytes": target_rx,
            }));
            env.shutdown().await;
        }
        emit(
            "direct_vs_loopback_relay",
            serde_json::json!({ "runs": results }),
        );
        relay.shutdown().await;
    }

    // ---- real Nix custom-store export/import CPU + disk cost ----
    {
        let temp = tempfile::tempdir().unwrap();
        let source_store = temp.path().join("source-store");
        let target_store = temp.path().join("target-store");
        std::fs::create_dir_all(&source_store).unwrap();
        std::fs::create_dir_all(&target_store).unwrap();
        let data = temp.path().join("large.bin");
        let file = std::fs::File::create(&data).unwrap();
        file.set_len(100 * 1024 * 1024).unwrap();
        drop(file);
        let path = run_command(
            Command::new("nix-store")
                .arg("--store")
                .arg(&source_store)
                .arg("--add")
                .arg(&data),
        );
        let limits = StorePathLimits::default();
        let source = LocalStorePathNix::new(
            Some(source_store.clone()),
            temp.path().join("source-leases"),
            temp.path().join("source-roots"),
            temp.path().join("source-tmp"),
        );
        let target = LocalStorePathNix::new(
            Some(target_store.clone()),
            temp.path().join("target-leases"),
            temp.path().join("target-roots"),
            temp.path().join("target-tmp"),
        );
        let metadata = source.query_path_metadata(&path).await.unwrap();
        let nar = temp.path().join("large.nar");
        let export_started = Instant::now();
        let exported = source.export_nar(&path, &nar, &limits).await.unwrap();
        let export_elapsed = export_started.elapsed();
        let import_started = Instant::now();
        let imported = target
            .import_nar_metadata(&nar, &metadata, &limits)
            .await
            .unwrap();
        let import_elapsed = import_started.elapsed();
        assert!(!imported.already_present);
        assert_eq!(exported.nar_hash, metadata.nar_hash);
        let nar_size = std::fs::metadata(&nar).unwrap().len();
        emit(
            "real_nix_100mib_export_import_cost",
            serde_json::json!({
                "store_path": path,
                "nar_bytes": nar_size,
                "export_ms": elapsed_ms(export_elapsed),
                "export_throughput_mib_s": throughput_mib_s(nar_size, export_elapsed),
                "import_ms": elapsed_ms(import_elapsed),
                "import_throughput_mib_s": throughput_mib_s(nar_size, import_elapsed),
                "total_ms": elapsed_ms(export_elapsed + import_elapsed),
            }),
        );
        make_writable(temp.path());
    }
}
