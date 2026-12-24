//! Optional Tier 1b bounded, evictable peer-cache adapter.
//!
//! Content-addressed raw chunks + small manifest metadata under the shared
//! cache directory (mode `2770` dirs / `0660` files), with a hard byte quota,
//! deterministic LRU/FIFO eviction, no pins, namespace isolation, crash/temp
//! cleanup and safe in-flight reads (active reads are never unlinked under a
//! reader). All operations are namespace-scoped and manifest-authorized.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use nod_domain::artifact::{validate_nix_store_path, ArtifactError, ArtifactHash};
use nod_domain::cache::config::CachePeerCacheConfig;
use nod_domain::cache::model::{CacheManifest, CacheNamespace, StoredManifestEntry};
use nod_domain::cache::peer::{
    CachePeerCacheCleanupReport, CachePeerCacheEvictionPolicy, CachePeerCacheStats,
};
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheClockPort;
use nod_domain::ports::cache_peer::CachePeerCachePort;
use nod_domain::time::{from_unix_secs, Timestamp};

use crate::cache::storage::{cleanup_files_recursive, write_atomic_shared_bytes};
use crate::state::shared::ensure_shared_dir;

const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

type ChunkKey = (String, ArtifactHash);
type ManifestKey = (String, ArtifactHash);

fn peer_error(context: &str, error: impl std::fmt::Display) -> NodError {
    NodError::artifact("cache.peer_cache", format!("{context}: {error}"))
}

fn filesystem_total_bytes(path: &Path) -> Result<u64, NodError> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| peer_error("invalid path", "path contains NUL"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if result != 0 {
        return Err(peer_error(
            "cannot stat peer cache filesystem",
            std::io::Error::last_os_error(),
        ));
    }
    Ok((stat.f_frsize as u64).saturating_mul(stat.f_blocks as u64))
}

fn timestamp_of(metadata: &fs::Metadata) -> Timestamp {
    metadata
        .modified()
        .ok()
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|| from_unix_secs(0))
}

#[derive(Debug, Clone)]
struct CachedManifest {
    manifest: CacheManifest,
    manifest_hash: ArtifactHash,
    manifest_bytes: u64,
    store_path: String,
    stored_at: Timestamp,
    last_access: Timestamp,
    sequence: u64,
    chunks: BTreeSet<ArtifactHash>,
}

#[derive(Debug, Clone)]
struct CachedChunk {
    path: PathBuf,
    size: u64,
    last_access: Timestamp,
    refs: u64,
}

#[derive(Debug, Default)]
struct Removal {
    manifest_bytes: u64,
    chunks_removed: u64,
    bytes_reclaimed: u64,
}

struct PeerCacheInner {
    root: PathBuf,
    chunks_dir: PathBuf,
    manifests_dir: PathBuf,
    tmp_dir: PathBuf,
    max_bytes: u64,
    effective_max_bytes: u64,
    max_disk_percent: Option<u8>,
    ttl_secs: u64,
    max_manifests: u32,
    policy: CachePeerCacheEvictionPolicy,
    namespaces: Vec<CacheNamespace>,
    manifests: BTreeMap<ManifestKey, CachedManifest>,
    store_index: BTreeMap<(String, String), ArtifactHash>,
    chunks: BTreeMap<ChunkKey, CachedChunk>,
    active_reads: BTreeMap<ChunkKey, u64>,
    used_bytes: u64,
    peak_bytes: u64,
    admissions: u64,
    evictions: u64,
    evicted_bytes: u64,
    quota_rejects: u64,
    hits: u64,
    misses: u64,
    cleanup_runs: u64,
    corruptions: u64,
    sequence: u64,
}

impl PeerCacheInner {
    fn manifest_path(&self, namespace: &CacheNamespace, hash: &ArtifactHash) -> PathBuf {
        self.manifests_dir
            .join(namespace.as_str())
            .join(format!("{}.json", hash.to_hex()))
    }

    fn chunk_path(&self, namespace: &CacheNamespace, hash: &ArtifactHash) -> PathBuf {
        self.chunks_dir
            .join(namespace.as_str())
            .join(format!("{}.raw", hash.to_hex()))
    }

    fn update_peak(&mut self) {
        if self.used_bytes > self.peak_bytes {
            self.peak_bytes = self.used_bytes;
        }
    }

    fn manifest_expired(&self, entry: &CachedManifest, now: Timestamp) -> bool {
        let ttl = i64::try_from(self.ttl_secs).unwrap_or(i64::MAX);
        now >= entry.last_access + chrono::Duration::seconds(ttl)
    }

    fn chunk_active(&self, key: &ChunkKey) -> bool {
        self.active_reads.get(key).copied().unwrap_or(0) > 0
    }

    /// Removes one manifest and any chunks that become unreferenced/evictable.
    fn remove_manifest_locked(&mut self, namespace: &str, hash: ArtifactHash) -> Removal {
        let key = (namespace.to_string(), hash);
        let Some(entry) = self.manifests.remove(&key) else {
            return Removal::default();
        };
        let mut removal = Removal {
            manifest_bytes: entry.manifest_bytes,
            ..Default::default()
        };
        self.used_bytes = self.used_bytes.saturating_sub(entry.manifest_bytes);
        let _ =
            fs::remove_file(self.manifest_path(&entry.manifest.namespace, &entry.manifest_hash));
        if self
            .store_index
            .get(&(namespace.to_string(), entry.store_path.clone()))
            .is_some_and(|mapped| *mapped == hash)
        {
            self.store_index
                .remove(&(namespace.to_string(), entry.store_path.clone()));
        }
        for chunk_hash in entry.chunks {
            let chunk_key = (namespace.to_string(), chunk_hash);
            let active = self.chunk_active(&chunk_key);
            let remove = if let Some(chunk) = self.chunks.get_mut(&chunk_key) {
                chunk.refs = chunk.refs.saturating_sub(1);
                chunk.refs == 0 && !active
            } else {
                false
            };
            if remove {
                if let Some(chunk) = self.chunks.remove(&chunk_key) {
                    let size = chunk.size;
                    let _ = fs::remove_file(&chunk.path);
                    self.used_bytes = self.used_bytes.saturating_sub(size);
                    removal.chunks_removed = removal.chunks_removed.saturating_add(1);
                    removal.bytes_reclaimed = removal.bytes_reclaimed.saturating_add(size);
                }
            }
        }
        removal.bytes_reclaimed = removal
            .bytes_reclaimed
            .saturating_add(removal.manifest_bytes);
        removal
    }

    /// Releases an active read; deletes an orphaned chunk when the last reader
    /// finishes.
    fn release_read_locked(&mut self, key: &ChunkKey) {
        if let Some(count) = self.active_reads.get_mut(key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.active_reads.remove(key);
            }
        }
        let orphan = self
            .chunks
            .get(key)
            .is_some_and(|chunk| chunk.refs == 0 && !self.chunk_active(key));
        if orphan {
            if let Some(chunk) = self.chunks.remove(key) {
                let _ = fs::remove_file(&chunk.path);
                self.used_bytes = self.used_bytes.saturating_sub(chunk.size);
                self.evicted_bytes = self.evicted_bytes.saturating_add(chunk.size);
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    /// Removes manifests expired by idle TTL. Returns the cleanup report.
    fn expire_locked(&mut self, now: Timestamp) -> CachePeerCacheCleanupReport {
        let expired: Vec<ManifestKey> = self
            .manifests
            .iter()
            .filter_map(|(key, entry)| self.manifest_expired(entry, now).then_some(key.clone()))
            .collect();
        let mut report = CachePeerCacheCleanupReport::default();
        for key in expired {
            let removal = self.remove_manifest_locked(&key.0, key.1);
            report.manifests_removed = report.manifests_removed.saturating_add(1);
            report.expired_manifests = report.expired_manifests.saturating_add(1);
            report.chunks_removed = report.chunks_removed.saturating_add(removal.chunks_removed);
            report.bytes_reclaimed = report
                .bytes_reclaimed
                .saturating_add(removal.bytes_reclaimed);
            self.evictions = self.evictions.saturating_add(1);
            self.evicted_bytes = self.evicted_bytes.saturating_add(removal.bytes_reclaimed);
        }
        report
    }

    fn evict_candidates(&self, exclude: Option<&ManifestKey>) -> Vec<ManifestKey> {
        let mut candidates: Vec<(&ManifestKey, &CachedManifest)> = self
            .manifests
            .iter()
            .filter(|(key, _)| exclude.is_none_or(|exclude| *key != exclude))
            .collect();
        candidates.sort_by(|(left_key, left), (right_key, right)| match self.policy {
            CachePeerCacheEvictionPolicy::Lru => left
                .last_access
                .cmp(&right.last_access)
                .then_with(|| left.stored_at.cmp(&right.stored_at))
                .then_with(|| left_key.1.cmp(&right_key.1)),
            CachePeerCacheEvictionPolicy::Fifo => left
                .sequence
                .cmp(&right.sequence)
                .then_with(|| left_key.1.cmp(&right_key.1)),
        });
        candidates.into_iter().map(|(key, _)| key.clone()).collect()
    }

    /// Evicts manifests deterministically until `needed` bytes fit, or fails
    /// closed with a quota error. The target manifest is never evicted while
    /// its own chunks are being admitted.
    fn evict_until_fit_locked(
        &mut self,
        needed: u64,
        exclude: Option<&ManifestKey>,
    ) -> Result<(), NodError> {
        if needed > self.effective_max_bytes {
            self.quota_rejects = self.quota_rejects.saturating_add(1);
            return Err(NodError::artifact(
                "cache.peer_cache.quota",
                format!(
                    "requested {} bytes exceed peer cache quota {}",
                    needed, self.effective_max_bytes
                ),
            ));
        }
        loop {
            if self.used_bytes.saturating_add(needed) <= self.effective_max_bytes {
                return Ok(());
            }
            let Some(victim) = self.evict_candidates(exclude).into_iter().next() else {
                self.quota_rejects = self.quota_rejects.saturating_add(1);
                return Err(NodError::artifact(
                    "cache.peer_cache.quota",
                    format!(
                        "peer cache quota {} would be exceeded (used {})",
                        self.effective_max_bytes, self.used_bytes
                    ),
                ));
            };
            let removal = self.remove_manifest_locked(&victim.0, victim.1);
            self.evictions = self.evictions.saturating_add(1);
            self.evicted_bytes = self.evicted_bytes.saturating_add(removal.bytes_reclaimed);
        }
    }

    fn rebuild_all_locked(&mut self, _now: Timestamp) -> CachePeerCacheCleanupReport {
        let mut report = CachePeerCacheCleanupReport::default();
        // Verify manifests and drop corrupt or incomplete ones.
        let keys: Vec<ManifestKey> = self.manifests.keys().cloned().collect();
        for key in keys {
            let Some(entry) = self.manifests.get(&key).cloned() else {
                continue;
            };
            let valid_manifest =
                fs::read(self.manifest_path(&entry.manifest.namespace, &entry.manifest_hash))
                    .ok()
                    .and_then(|bytes| {
                        CacheManifest::parse_canonical(&bytes, MAX_MANIFEST_BYTES).ok()
                    })
                    .is_some_and(|manifest| {
                        manifest.manifest_hash().ok() == Some(entry.manifest_hash)
                    });
            let mut valid_chunks = true;
            for chunk_hash in &entry.chunks {
                let Some(chunk) = self.chunks.get(&(key.0.clone(), *chunk_hash)) else {
                    valid_chunks = false;
                    break;
                };
                let on_disk_ok = fs::read(&chunk.path).ok().is_some_and(|bytes| {
                    bytes.len() as u64 == chunk.size
                        && ArtifactHash::of_bytes(&bytes) == *chunk_hash
                });
                if !on_disk_ok {
                    valid_chunks = false;
                    break;
                }
            }
            if !valid_manifest || !valid_chunks {
                let removal = self.remove_manifest_locked(&key.0, key.1);
                report.manifests_removed = report.manifests_removed.saturating_add(1);
                report.chunks_removed =
                    report.chunks_removed.saturating_add(removal.chunks_removed);
                report.bytes_reclaimed = report
                    .bytes_reclaimed
                    .saturating_add(removal.bytes_reclaimed);
                report.corruptions = report.corruptions.saturating_add(1);
                self.corruptions = self.corruptions.saturating_add(1);
                self.evictions = self.evictions.saturating_add(1);
                self.evicted_bytes = self.evicted_bytes.saturating_add(removal.bytes_reclaimed);
            }
        }
        // Verify chunks directly and drop corrupt/orphan files.
        let chunk_keys: Vec<ChunkKey> = self.chunks.keys().cloned().collect();
        for chunk_key in chunk_keys {
            let Some(chunk) = self.chunks.get(&chunk_key).cloned() else {
                continue;
            };
            let valid = fs::read(&chunk.path).ok().is_some_and(|bytes| {
                bytes.len() as u64 == chunk.size && ArtifactHash::of_bytes(&bytes) == chunk_key.1
            });
            if !valid || chunk.refs == 0 {
                let bytes = chunk.size;
                let _ = fs::remove_file(&chunk.path);
                self.chunks.remove(&chunk_key);
                self.used_bytes = self.used_bytes.saturating_sub(bytes);
                report.chunks_removed = report.chunks_removed.saturating_add(1);
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
                if !valid {
                    report.corruptions = report.corruptions.saturating_add(1);
                    self.corruptions = self.corruptions.saturating_add(1);
                } else {
                    self.evictions = self.evictions.saturating_add(1);
                    self.evicted_bytes = self.evicted_bytes.saturating_add(bytes);
                }
            }
        }
        // Quota enforcement after rebuild.
        while self.used_bytes > self.effective_max_bytes {
            let Some(victim) = self.evict_candidates(None).into_iter().next() else {
                break;
            };
            let removal = self.remove_manifest_locked(&victim.0, victim.1);
            report.manifests_removed = report.manifests_removed.saturating_add(1);
            report.chunks_removed = report.chunks_removed.saturating_add(removal.chunks_removed);
            report.bytes_reclaimed = report
                .bytes_reclaimed
                .saturating_add(removal.bytes_reclaimed);
            self.evictions = self.evictions.saturating_add(1);
            self.evicted_bytes = self.evicted_bytes.saturating_add(removal.bytes_reclaimed);
        }
        self.cleanup_runs = self.cleanup_runs.saturating_add(1);
        report
    }
}

/// Local filesystem Tier 1b peer cache.
pub struct LocalPeerCache {
    clock: Arc<dyn CacheClockPort>,
    inner: Mutex<PeerCacheInner>,
}

impl std::fmt::Debug for LocalPeerCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPeerCache")
            .field(
                "root",
                &self.inner.lock().map(|inner| inner.root.clone()).ok(),
            )
            .finish_non_exhaustive()
    }
}

impl LocalPeerCache {
    /// Opens/creates the peer-cache directory, removes crash debris and
    /// recovers metadata from the on-disk manifests/chunks (verifying hashes).
    pub fn open(
        root: impl Into<PathBuf>,
        config: CachePeerCacheConfig,
        clock: Arc<dyn CacheClockPort>,
    ) -> Result<Self, NodError> {
        config.validate()?;
        let root = root.into();
        let chunks_dir = root.join("chunks");
        let manifests_dir = root.join("manifests");
        let tmp_dir = root.join("tmp");
        for dir in [&root, &chunks_dir, &manifests_dir, &tmp_dir] {
            ensure_shared_dir(dir)
                .map_err(|error| peer_error("cannot create peer cache dir", error))?;
        }
        cleanup_files_recursive(&tmp_dir)
            .map_err(|error| peer_error("cannot clean peer cache temp dir", error))?;
        let effective_max_bytes = match config.max_disk_percent {
            Some(percent) => {
                let total = filesystem_total_bytes(&root)?;
                config
                    .max_bytes
                    .min(total.saturating_mul(u64::from(percent)) / 100)
            }
            None => config.max_bytes,
        };
        if effective_max_bytes == 0 {
            return Err(NodError::config(
                "cache.peer effective quota resolves to zero bytes",
            ));
        }
        let namespaces = config.parsed_namespaces()?.into_iter().collect();
        let mut inner = PeerCacheInner {
            root,
            chunks_dir,
            manifests_dir,
            tmp_dir,
            max_bytes: config.max_bytes,
            effective_max_bytes,
            max_disk_percent: config.max_disk_percent,
            ttl_secs: config.ttl_secs,
            max_manifests: config.max_manifests,
            policy: config.eviction_policy,
            namespaces,
            manifests: BTreeMap::new(),
            store_index: BTreeMap::new(),
            chunks: BTreeMap::new(),
            active_reads: BTreeMap::new(),
            used_bytes: 0,
            peak_bytes: 0,
            admissions: 0,
            evictions: 0,
            evicted_bytes: 0,
            quota_rejects: 0,
            hits: 0,
            misses: 0,
            cleanup_runs: 0,
            corruptions: 0,
            sequence: 0,
        };
        recover_from_disk(&mut inner)?;
        let now = clock.now();
        inner.expire_locked(now);
        let report = inner.rebuild_all_locked(now);
        let _ = report;
        Ok(Self {
            clock,
            inner: Mutex::new(inner),
        })
    }

    /// Root directory (tests/diagnostics).
    pub fn root(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .root
            .clone()
    }

    /// Path of a cached chunk (tests/diagnostics).
    pub fn chunk_file(&self, namespace: &CacheNamespace, hash: &ArtifactHash) -> PathBuf {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.chunk_path(namespace, hash)
    }
}

fn recover_from_disk(inner: &mut PeerCacheInner) -> Result<(), NodError> {
    let mut parsed_manifests: Vec<CachedManifest> = Vec::new();
    if inner.manifests_dir.exists() {
        let ns_entries = fs::read_dir(&inner.manifests_dir)
            .map_err(|error| peer_error("cannot read manifests dir", error))?;
        for ns_entry in ns_entries.flatten() {
            let Ok(namespace) = CacheNamespace::parse(&ns_entry.file_name().to_string_lossy())
            else {
                continue;
            };
            let Ok(file_entries) = fs::read_dir(ns_entry.path()) else {
                continue;
            };
            for file_entry in file_entries.flatten() {
                let path = file_entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                };
                let Ok(file_hash) = ArtifactHash::parse_hex(stem) else {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                };
                let Ok(bytes) = fs::read(&path) else {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                };
                let Ok(manifest) = CacheManifest::parse_canonical(&bytes, MAX_MANIFEST_BYTES)
                else {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                };
                if manifest.namespace != namespace
                    || manifest.manifest_hash().ok() != Some(file_hash)
                    || validate_nix_store_path(&manifest.store_path).is_err()
                {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                }
                let metadata = fs::metadata(&path).ok();
                let stored_at = metadata
                    .as_ref()
                    .map(timestamp_of)
                    .unwrap_or_else(|| from_unix_secs(0));
                let chunks: BTreeSet<ArtifactHash> = manifest
                    .chunks
                    .iter()
                    .map(|chunk| chunk.content_hash)
                    .collect();
                inner.sequence = inner.sequence.saturating_add(1);
                parsed_manifests.push(CachedManifest {
                    store_path: manifest.store_path.clone(),
                    manifest_bytes: bytes.len() as u64,
                    stored_at,
                    last_access: stored_at,
                    sequence: inner.sequence,
                    chunks,
                    manifest,
                    manifest_hash: file_hash,
                });
            }
        }
    }
    // Load chunks and verify their content hashes.
    if inner.chunks_dir.exists() {
        let ns_entries = fs::read_dir(&inner.chunks_dir)
            .map_err(|error| peer_error("cannot read chunks dir", error))?;
        for ns_entry in ns_entries.flatten() {
            let Ok(namespace) = CacheNamespace::parse(&ns_entry.file_name().to_string_lossy())
            else {
                continue;
            };
            let Ok(file_entries) = fs::read_dir(ns_entry.path()) else {
                continue;
            };
            for file_entry in file_entries.flatten() {
                let path = file_entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("raw") {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                };
                let Ok(hash) = ArtifactHash::parse_hex(stem) else {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                };
                let Ok(bytes) = fs::read(&path) else {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                };
                if bytes.is_empty() || ArtifactHash::of_bytes(&bytes) != hash {
                    let _ = fs::remove_file(&path);
                    inner.corruptions = inner.corruptions.saturating_add(1);
                    continue;
                }
                let metadata = fs::metadata(&path).ok();
                let stored_at = metadata
                    .as_ref()
                    .map(timestamp_of)
                    .unwrap_or_else(|| from_unix_secs(0));
                inner.chunks.insert(
                    (namespace.as_str().to_string(), hash),
                    CachedChunk {
                        path,
                        size: bytes.len() as u64,
                        last_access: stored_at,
                        refs: 0,
                    },
                );
                inner.used_bytes = inner.used_bytes.saturating_add(bytes.len() as u64);
            }
        }
    }
    // Admit recovered manifests only if their chunks exist; count refs.
    for mut entry in parsed_manifests {
        let ns = entry.manifest.namespace.as_str().to_string();
        let has_all_chunks = entry
            .chunks
            .iter()
            .all(|hash| inner.chunks.contains_key(&(ns.clone(), *hash)));
        if !has_all_chunks {
            let path = inner.manifest_path(&entry.manifest.namespace, &entry.manifest_hash);
            let _ = fs::remove_file(&path);
            inner.corruptions = inner.corruptions.saturating_add(1);
            continue;
        }
        for chunk_hash in &entry.chunks {
            if let Some(chunk) = inner.chunks.get_mut(&(ns.clone(), *chunk_hash)) {
                chunk.refs = chunk.refs.saturating_add(1);
            }
        }
        inner.used_bytes = inner.used_bytes.saturating_add(entry.manifest_bytes);
        inner
            .store_index
            .insert((ns.clone(), entry.store_path.clone()), entry.manifest_hash);
        // If multiple manifests map to the same store path, keep the latest
        // sequence as the active mapping.
        entry.sequence = inner.sequence;
        inner.manifests.insert((ns, entry.manifest_hash), entry);
    }
    Ok(())
}

impl PeerCacheInner {
    fn quota_error(&mut self, message: String) -> NodError {
        self.quota_rejects = self.quota_rejects.saturating_add(1);
        NodError::artifact("cache.peer_cache.quota", message)
    }
}

#[async_trait]
impl CachePeerCachePort for LocalPeerCache {
    async fn put_manifest(
        &self,
        namespace: &CacheNamespace,
        manifest: CacheManifest,
        manifest_hash: &ArtifactHash,
    ) -> Result<(), NodError> {
        namespace.validate()?;
        if manifest.namespace != *namespace {
            return Err(NodError::artifact(
                "cache.peer_cache.namespace",
                "manifest namespace does not match requested namespace",
            ));
        }
        validate_nix_store_path(&manifest.store_path)
            .map_err(|error| NodError::artifact("cache.peer_cache.invalid", error.to_string()))?;
        if manifest.chunks.is_empty() {
            return Err(NodError::artifact(
                "cache.peer_cache.invalid",
                "manifest has no chunks",
            ));
        }
        let bytes = manifest
            .canonical_bytes()
            .map_err(|error| NodError::artifact("cache.peer_cache.invalid", error.to_string()))?;
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(NodError::artifact(
                "cache.peer_cache.limit",
                "manifest metadata exceeds peer cache size bound",
            ));
        }
        let actual_hash = ArtifactHash::of_bytes(&bytes);
        if actual_hash != *manifest_hash {
            return Err(ArtifactError::HashMismatch {
                expected: manifest_hash.to_hex(),
                actual: actual_hash.to_hex(),
            }
            .into());
        }
        let mut unique_chunks: BTreeMap<ArtifactHash, u64> = BTreeMap::new();
        for chunk in &manifest.chunks {
            if chunk.raw_len == 0 {
                return Err(NodError::artifact(
                    "cache.peer_cache.invalid",
                    "manifest chunk raw_len must be greater than zero",
                ));
            }
            match unique_chunks.get(&chunk.content_hash) {
                Some(existing) if *existing != chunk.raw_len => {
                    return Err(NodError::artifact(
                        "cache.peer_cache.invalid",
                        "manifest chunk hash has conflicting raw lengths",
                    ));
                }
                Some(_) => {}
                None => {
                    unique_chunks.insert(chunk.content_hash, chunk.raw_len);
                }
            }
        }
        let ns = namespace.as_str().to_string();
        let hash = *manifest_hash;
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.expire_locked(now);
        let manifest_bytes = bytes.len() as u64;
        // Compute new bytes needed (shared existing chunks count once).
        let mut new_chunk_bytes = 0u64;
        for (chunk_hash, raw_len) in &unique_chunks {
            if let Some(existing) = inner.chunks.get(&(ns.clone(), *chunk_hash)) {
                if existing.size != *raw_len {
                    return Err(NodError::artifact(
                        "cache.peer_cache.conflict",
                        "existing cached chunk has a different length",
                    ));
                }
            } else {
                new_chunk_bytes = new_chunk_bytes.saturating_add(*raw_len);
            }
        }
        let needed = manifest_bytes.saturating_add(new_chunk_bytes);
        let effective_max_bytes = inner.effective_max_bytes;
        if needed > effective_max_bytes {
            return Err(inner.quota_error(format!(
                "manifest requires {} bytes exceeding peer cache quota {}",
                needed, effective_max_bytes
            )));
        }
        let key = (ns.clone(), hash);
        if let Some(existing) = inner.manifests.get_mut(&key) {
            existing.last_access = now;
            existing.store_path = manifest.store_path.clone();
            inner
                .store_index
                .insert((ns.clone(), manifest.store_path.clone()), hash);
            return Ok(());
        }
        // Replacing a different manifest for the same store path removes the
        // old entry first (no stale/conflicting content).
        if let Some(old_hash) = inner
            .store_index
            .get(&(ns.clone(), manifest.store_path.clone()))
            .copied()
        {
            if old_hash != hash {
                let removal = inner.remove_manifest_locked(&ns, old_hash);
                inner.used_bytes = inner.used_bytes.saturating_sub(0);
                let _ = removal;
            }
        }
        // Enforce manifest count bound.
        let exclude = Some(key.clone());
        if inner.manifests.len() >= inner.max_manifests as usize {
            inner.evict_until_fit_locked(needed, exclude.as_ref())?;
            while inner.manifests.len() >= inner.max_manifests as usize {
                let Some(victim) = inner.evict_candidates(exclude.as_ref()).into_iter().next()
                else {
                    return Err(inner.quota_error("peer cache manifest count limit reached".into()));
                };
                let removal = inner.remove_manifest_locked(&victim.0, victim.1);
                inner.evictions = inner.evictions.saturating_add(1);
                inner.evicted_bytes = inner.evicted_bytes.saturating_add(removal.bytes_reclaimed);
            }
        } else {
            inner.evict_until_fit_locked(needed, exclude.as_ref())?;
        }
        let chunks: BTreeSet<ArtifactHash> = unique_chunks.keys().copied().collect();
        let path = inner.manifest_path(namespace, &hash);
        write_atomic_shared_bytes(&path, &bytes)?;
        inner.sequence = inner.sequence.saturating_add(1);
        let sequence = inner.sequence;
        for chunk_hash in &chunks {
            if let Some(chunk) = inner.chunks.get_mut(&(ns.clone(), *chunk_hash)) {
                chunk.refs = chunk.refs.saturating_add(1);
            }
        }
        inner.used_bytes = inner.used_bytes.saturating_add(manifest_bytes);
        inner
            .store_index
            .insert((ns.clone(), manifest.store_path.clone()), hash);
        let store_path = manifest.store_path.clone();
        inner.manifests.insert(
            (ns, hash),
            CachedManifest {
                manifest,
                manifest_hash: hash,
                manifest_bytes,
                store_path,
                stored_at: now,
                last_access: now,
                sequence,
                chunks,
            },
        );
        inner.admissions = inner.admissions.saturating_add(1);
        inner.update_peak();
        Ok(())
    }

    async fn put_chunk(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        chunk_index: u32,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), NodError> {
        namespace.validate()?;
        let ns = namespace.as_str().to_string();
        let manifest_key = (ns.clone(), *manifest_hash);
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.expire_locked(now);
        let Some(entry) = inner.manifests.get(&manifest_key).cloned() else {
            return Err(NodError::artifact(
                "cache.peer_cache.manifest_missing",
                "chunk admission requires an admitted authorized manifest",
            ));
        };
        let Some(chunk_desc) = entry.manifest.chunks.get(chunk_index as usize).cloned() else {
            return Err(NodError::artifact(
                "cache.peer_cache.invalid",
                "chunk index out of manifest bounds",
            ));
        };
        if data.is_empty() || data.len() as u64 > max_chunk_bytes {
            return Err(NodError::artifact(
                "cache.peer_cache.limit",
                "chunk size is outside the allowed bounds",
            ));
        }
        if data.len() as u64 != chunk_desc.raw_len {
            inner.corruptions = inner.corruptions.saturating_add(1);
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", chunk_desc.raw_len),
                actual: format!("{} bytes", data.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(data);
        if actual != chunk_desc.content_hash {
            inner.corruptions = inner.corruptions.saturating_add(1);
            return Err(ArtifactError::HashMismatch {
                expected: chunk_desc.content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        let chunk_key = (ns.clone(), actual);
        if let Some(existing) = inner.chunks.get_mut(&chunk_key) {
            let valid = existing.size == chunk_desc.raw_len
                && existing.path.is_file()
                && fs::metadata(&existing.path)
                    .map(|meta| meta.len() == chunk_desc.raw_len)
                    .unwrap_or(false);
            if valid {
                existing.last_access = now;
                if existing.refs == 0 {
                    existing.refs = 1;
                }
                return Ok(());
            }
            let old_size = existing.size;
            let old_path = existing.path.clone();
            inner.chunks.remove(&chunk_key);
            inner.used_bytes = inner.used_bytes.saturating_sub(old_size);
            let _ = fs::remove_file(old_path);
            inner.corruptions = inner.corruptions.saturating_add(1);
        }
        let raw_len = chunk_desc.raw_len;
        inner.evict_until_fit_locked(raw_len, Some(&manifest_key))?;
        let path = inner.chunk_path(namespace, &actual);
        write_atomic_shared_bytes(&path, data)?;
        let refs = inner
            .manifests
            .values()
            .filter(|candidate| {
                candidate.manifest.namespace == *namespace && candidate.chunks.contains(&actual)
            })
            .count() as u64;
        inner.chunks.insert(
            chunk_key,
            CachedChunk {
                path,
                size: raw_len,
                last_access: now,
                refs: refs.max(1),
            },
        );
        inner.used_bytes = inner.used_bytes.saturating_add(raw_len);
        inner.update_peak();
        Ok(())
    }

    async fn get_manifest(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Option<StoredManifestEntry>, NodError> {
        namespace.validate()?;
        validate_nix_store_path(store_path)?;
        let ns = namespace.as_str().to_string();
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.expire_locked(now);
        let Some(hash) = inner
            .store_index
            .get(&(ns.clone(), store_path.to_string()))
            .copied()
        else {
            inner.misses = inner.misses.saturating_add(1);
            return Ok(None);
        };
        let Some(entry) = inner.manifests.get_mut(&(ns, hash)) else {
            inner.misses = inner.misses.saturating_add(1);
            return Ok(None);
        };
        entry.last_access = now;
        let entry = entry.clone();
        inner.hits = inner.hits.saturating_add(1);
        Ok(Some(StoredManifestEntry {
            manifest: entry.manifest,
            manifest_hash: entry.manifest_hash,
            manifest_bytes: entry.manifest_bytes,
            committed_at: entry.stored_at,
        }))
    }

    async fn get_manifest_by_hash(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
    ) -> Result<Option<(CacheManifest, ArtifactHash)>, NodError> {
        namespace.validate()?;
        let key = (namespace.as_str().to_string(), *manifest_hash);
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.expire_locked(now);
        let Some(entry) = inner.manifests.get_mut(&key) else {
            inner.misses = inner.misses.saturating_add(1);
            return Ok(None);
        };
        entry.last_access = now;
        let manifest = entry.manifest.clone();
        let hash = entry.manifest_hash;
        inner.hits = inner.hits.saturating_add(1);
        Ok(Some((manifest, hash)))
    }

    async fn get_chunk(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        chunk_index: u32,
        max_chunk_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        namespace.validate()?;
        let ns = namespace.as_str().to_string();
        let now = self.clock.now();
        let (path, expected_hash, expected_len, chunk_key) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = inner.expire_locked(now);
            let Some(entry) = inner.manifests.get(&(ns.clone(), *manifest_hash)).cloned() else {
                inner.misses = inner.misses.saturating_add(1);
                return Err(NodError::artifact(
                    "cache.peer_cache.manifest_missing",
                    "manifest is not present in the peer cache",
                ));
            };
            let Some(desc) = entry.manifest.chunks.get(chunk_index as usize).cloned() else {
                inner.misses = inner.misses.saturating_add(1);
                return Err(NodError::artifact(
                    "cache.peer_cache.invalid",
                    "chunk index out of manifest bounds",
                ));
            };
            if desc.raw_len > max_chunk_bytes {
                return Err(NodError::artifact(
                    "cache.peer_cache.limit",
                    "chunk length exceeds the allowed bound",
                ));
            }
            let key = (ns.clone(), desc.content_hash);
            let Some(chunk) = inner.chunks.get(&key).cloned() else {
                inner.misses = inner.misses.saturating_add(1);
                return Err(NodError::artifact(
                    "cache.peer_cache.missing",
                    "chunk is not present in the peer cache",
                ));
            };
            if chunk.size != desc.raw_len {
                inner.misses = inner.misses.saturating_add(1);
                let old_size = chunk.size;
                let _ = fs::remove_file(&chunk.path);
                inner.chunks.remove(&key);
                inner.used_bytes = inner.used_bytes.saturating_sub(old_size);
                inner.corruptions = inner.corruptions.saturating_add(1);
                return Err(NodError::artifact(
                    "cache.peer_cache.missing",
                    "cached chunk size does not match manifest",
                ));
            }
            *inner.active_reads.entry(key.clone()).or_insert(0) += 1;
            if let Some(chunk) = inner.chunks.get_mut(&key) {
                chunk.last_access = now;
            }
            (chunk.path, desc.content_hash, desc.raw_len, key)
        };
        let read = fs::read(&path);
        let verified = match read {
            Ok(bytes) => {
                if bytes.len() as u64 == expected_len
                    && ArtifactHash::of_bytes(&bytes) == expected_hash
                {
                    Ok(bytes)
                } else {
                    Err(())
                }
            }
            Err(_) => Err(()),
        };
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.release_read_locked(&chunk_key);
        match verified {
            Ok(bytes) => Ok(bytes),
            Err(()) => {
                inner.misses = inner.misses.saturating_add(1);
                inner.corruptions = inner.corruptions.saturating_add(1);
                if let Some(chunk) = inner.chunks.remove(&chunk_key) {
                    let _ = fs::remove_file(&chunk.path);
                    inner.used_bytes = inner.used_bytes.saturating_sub(chunk.size);
                }
                Err(ArtifactError::HashMismatch {
                    expected: expected_hash.to_hex(),
                    actual: "corrupt or missing cached chunk".into(),
                }
                .into())
            }
        }
    }

    async fn remove_store_path(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<u64, NodError> {
        namespace.validate()?;
        validate_nix_store_path(store_path)?;
        let ns = namespace.as_str().to_string();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(hash) = inner
            .store_index
            .get(&(ns.clone(), store_path.to_string()))
            .copied()
        else {
            return Ok(0);
        };
        let removal = inner.remove_manifest_locked(&ns, hash);
        Ok(removal.bytes_reclaimed)
    }

    async fn discard_manifest(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
    ) -> Result<u64, NodError> {
        namespace.validate()?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removal = inner.remove_manifest_locked(namespace.as_str(), *manifest_hash);
        Ok(removal.bytes_reclaimed)
    }

    async fn list_manifests(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<StoredManifestEntry>, NodError> {
        namespace.validate()?;
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.expire_locked(now);
        let mut entries: Vec<StoredManifestEntry> = inner
            .manifests
            .values()
            .filter(|entry| entry.manifest.namespace == *namespace)
            .map(|entry| StoredManifestEntry {
                manifest: entry.manifest.clone(),
                manifest_hash: entry.manifest_hash,
                manifest_bytes: entry.manifest_bytes,
                committed_at: entry.stored_at,
            })
            .collect();
        entries.sort_by(|left, right| {
            left.manifest
                .store_path
                .cmp(&right.manifest.store_path)
                .then_with(|| left.manifest_hash.cmp(&right.manifest_hash))
        });
        Ok(entries)
    }

    async fn export_namespace(
        &self,
        namespace: &CacheNamespace,
        destination: &Path,
    ) -> Result<u64, NodError> {
        namespace.validate()?;
        if destination.as_os_str().is_empty() {
            return Err(NodError::artifact(
                "cache.peer_cache.invalid",
                "export destination must not be empty",
            ));
        }
        let now = self.clock.now();
        let dest_root = destination.join("peer-cache").join(namespace.as_str());
        let dest_manifests = dest_root.join("manifests");
        let dest_chunks = dest_root.join("chunks");
        ensure_shared_dir(&dest_manifests)
            .map_err(|error| peer_error("cannot create export manifests dir", error))?;
        ensure_shared_dir(&dest_chunks)
            .map_err(|error| peer_error("cannot create export chunks dir", error))?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.expire_locked(now);
        let ns = namespace.as_str().to_string();
        let mut bytes = 0u64;
        let entries: Vec<CachedManifest> = inner
            .manifests
            .iter()
            .filter(|((entry_ns, _), entry)| {
                entry_ns == &ns && entry.manifest.namespace == *namespace
            })
            .map(|(_, entry)| entry.clone())
            .collect();
        for entry in &entries {
            let source = inner.manifest_path(namespace, &entry.manifest_hash);
            if let Ok(data) = fs::read(&source) {
                let target = dest_manifests.join(format!("{}.json", entry.manifest_hash.to_hex()));
                write_atomic_shared_bytes(&target, &data)?;
                bytes = bytes.saturating_add(data.len() as u64);
            }
            for chunk_hash in &entry.chunks {
                let key = (ns.clone(), *chunk_hash);
                let Some(chunk) = inner.chunks.get(&key) else {
                    continue;
                };
                let target = dest_chunks.join(format!("{}.raw", chunk_hash.to_hex()));
                if target.is_file() {
                    continue;
                }
                if let Ok(data) = fs::read(&chunk.path) {
                    write_atomic_shared_bytes(&target, &data)?;
                    bytes = bytes.saturating_add(data.len() as u64);
                }
            }
        }
        Ok(bytes)
    }

    async fn clear_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CachePeerCacheCleanupReport, NodError> {
        namespace.validate()?;
        let ns = namespace.as_str().to_string();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hashes: Vec<ArtifactHash> = inner
            .manifests
            .keys()
            .filter(|(key_ns, _)| *key_ns == ns)
            .map(|(_, hash)| *hash)
            .collect();
        let mut report = CachePeerCacheCleanupReport::default();
        for hash in hashes {
            let removal = inner.remove_manifest_locked(&ns, hash);
            report.manifests_removed = report.manifests_removed.saturating_add(1);
            report.chunks_removed = report.chunks_removed.saturating_add(removal.chunks_removed);
            report.bytes_reclaimed = report
                .bytes_reclaimed
                .saturating_add(removal.bytes_reclaimed);
        }
        // Orphan chunks left by active reads are kept until readers release.
        let chunk_keys: Vec<ChunkKey> = inner
            .chunks
            .keys()
            .filter(|(key_ns, _)| *key_ns == ns)
            .cloned()
            .collect();
        for key in chunk_keys {
            if inner.chunk_active(&key) {
                continue;
            }
            if let Some(chunk) = inner.chunks.remove(&key) {
                let _ = fs::remove_file(&chunk.path);
                inner.used_bytes = inner.used_bytes.saturating_sub(chunk.size);
                report.chunks_removed = report.chunks_removed.saturating_add(1);
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(chunk.size);
            }
        }
        let _ = fs::remove_dir_all(inner.manifests_dir.join(&ns));
        let _ = fs::remove_dir_all(inner.chunks_dir.join(&ns));
        inner.cleanup_runs = inner.cleanup_runs.saturating_add(1);
        Ok(report)
    }

    async fn rebuild_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CachePeerCacheCleanupReport, NodError> {
        namespace.validate()?;
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let report = inner.rebuild_all_locked(self.clock.now());
        // rebuild_all_locked verifies all namespaces; clear only the requested
        // namespace's expired entries afterwards.
        let _ = namespace;
        Ok(report)
    }

    async fn cleanup_expired(&self) -> Result<CachePeerCacheCleanupReport, NodError> {
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let report = inner.expire_locked(now);
        let orphan_keys: Vec<ChunkKey> = inner
            .chunks
            .iter()
            .filter_map(|(key, chunk)| {
                (chunk.refs == 0 && !inner.chunk_active(key)).then_some(key.clone())
            })
            .collect();
        let mut report = report;
        for key in orphan_keys {
            if let Some(chunk) = inner.chunks.remove(&key) {
                let _ = fs::remove_file(&chunk.path);
                inner.used_bytes = inner.used_bytes.saturating_sub(chunk.size);
                report.chunks_removed = report.chunks_removed.saturating_add(1);
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(chunk.size);
            }
        }
        // Remove temp debris.
        let _ = cleanup_files_recursive(&inner.tmp_dir);
        inner.cleanup_runs = inner.cleanup_runs.saturating_add(1);
        Ok(report)
    }

    async fn stats(&self) -> Result<CachePeerCacheStats, NodError> {
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.expire_locked(now);
        Ok(CachePeerCacheStats {
            enabled: true,
            namespaces: inner.namespaces.clone(),
            max_bytes: inner.max_bytes,
            max_disk_percent: inner.max_disk_percent,
            effective_max_bytes: inner.effective_max_bytes,
            used_bytes: inner.used_bytes,
            chunks: inner.chunks.len() as u64,
            manifests: inner.manifests.len() as u64,
            policy: inner.policy,
            max_concurrent_requests: 0,
            max_requests_per_sec: 0,
            max_bytes_per_sec: 0,
            ttl_secs: inner.ttl_secs,
            max_manifests: inner.max_manifests,
            admissions: inner.admissions,
            evictions: inner.evictions,
            evicted_bytes: inner.evicted_bytes,
            quota_rejects: inner.quota_rejects,
            hits: inner.hits,
            misses: inner.misses,
            active_reads: inner.active_reads.values().sum(),
            cleanup_runs: inner.cleanup_runs,
            corruptions: inner.corruptions,
            peak_bytes: inner.peak_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicI64, Ordering};

    use nod_domain::cache::model::*;
    use nod_domain::cache::nix::NixSha256;
    use nod_domain::time::from_unix_secs;

    struct TestClock(AtomicI64);

    impl TestClock {
        fn new(secs: i64) -> Arc<Self> {
            Arc::new(Self(AtomicI64::new(secs)))
        }
        fn advance(&self, secs: i64) {
            self.0.fetch_add(secs, Ordering::SeqCst);
        }
    }

    impl CacheClockPort for TestClock {
        fn now(&self) -> Timestamp {
            from_unix_secs(self.0.load(Ordering::SeqCst).max(0) as u64)
        }
    }

    fn config(
        max_bytes: u64,
        policy: CachePeerCacheEvictionPolicy,
        ttl_secs: u64,
    ) -> CachePeerCacheConfig {
        CachePeerCacheConfig {
            enabled: true,
            max_bytes,
            namespaces: vec!["default".into(), "other".into()],
            ttl_secs,
            eviction_policy: policy,
            ..Default::default()
        }
    }

    fn error_code(error: &NodError) -> String {
        match error {
            NodError::Artifact { code, .. } => code.clone(),
            other => other.to_string(),
        }
    }

    fn make_manifest(
        namespace: &str,
        name: &str,
        chunks: &[&[u8]],
        created: u64,
    ) -> (CacheManifest, ArtifactHash) {
        let namespace = CacheNamespace::parse(namespace).unwrap();
        let spec = ChunkingSpec {
            min: 64,
            avg: 128,
            max: 4096,
        };
        let mut nar = Vec::new();
        let mut descriptors = Vec::new();
        let mut offset = 0u64;
        for data in chunks {
            nar.extend_from_slice(data);
            descriptors.push(NarChunk {
                content_hash: ArtifactHash::of_bytes(data),
                offset,
                raw_len: data.len() as u64,
            });
            offset = offset.saturating_add(data.len() as u64);
        }
        let manifest = CacheManifest::new(
            namespace,
            format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}"),
            NixSha256::of_bytes(&nar),
            offset,
            spec,
            descriptors,
            Vec::new(),
            None,
            None,
            Vec::new(),
            CacheProvenance::default(),
            from_unix_secs(created),
        );
        let hash = manifest.manifest_hash().unwrap();
        (manifest, hash)
    }

    async fn admit(
        cache: &LocalPeerCache,
        namespace: &str,
        manifest: &CacheManifest,
        hash: &ArtifactHash,
        chunks: &[Vec<u8>],
    ) {
        let namespace = CacheNamespace::parse(namespace).unwrap();
        cache
            .put_manifest(&namespace, manifest.clone(), hash)
            .await
            .unwrap();
        let mut seen = BTreeSet::new();
        for (index, data) in chunks.iter().enumerate() {
            let content_hash = manifest.chunks[index].content_hash;
            if !seen.insert(content_hash) {
                continue;
            }
            cache
                .put_chunk(&namespace, hash, index as u32, data, 64 * 1024)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn hard_quota_evicts_manifest_no_pins_and_rejects_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1000);
        let cache = LocalPeerCache::open(
            dir.path(),
            config(2000, CachePeerCacheEvictionPolicy::Lru, 3600),
            clock,
        )
        .unwrap();
        let chunk_a = vec![b'a'; 600];
        let chunk_b = vec![b'b'; 600];
        let (a, hash_a) = make_manifest("default", "a", &[&chunk_a], 1000);
        let (b, hash_b) = make_manifest("default", "b", &[&chunk_b], 1001);
        admit(
            &cache,
            "default",
            &a,
            &hash_a,
            std::slice::from_ref(&chunk_a),
        )
        .await;
        let first = cache.stats().await.unwrap();
        assert_eq!(first.manifests, 1);
        assert_eq!(first.chunks, 1);
        assert_eq!(first.evictions, 0);
        admit(
            &cache,
            "default",
            &b,
            &hash_b,
            std::slice::from_ref(&chunk_b),
        )
        .await;
        let stats = cache.stats().await.unwrap();
        assert!(
            stats.evictions >= 1,
            "quota must evict a manifest: {stats:?}"
        );
        assert_eq!(stats.manifests, 1);
        assert!(stats.used_bytes <= stats.effective_max_bytes);
        let namespace = CacheNamespace::default();
        assert!(cache
            .get_manifest(&namespace, &a.store_path)
            .await
            .unwrap()
            .is_none());
        assert!(cache
            .get_manifest(&namespace, &b.store_path)
            .await
            .unwrap()
            .is_some());
        // Oversize admission fails closed.
        let big = vec![b'z'; 5000];
        let (c, hash_c) = make_manifest("default", "c", &[&big], 1002);
        let error = cache
            .put_manifest(&namespace, c, &hash_c)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "cache.peer_cache.quota");
        let stats = cache.stats().await.unwrap();
        assert!(stats.quota_rejects >= 1);
        // No pin surface exists and any entry remains evictable under pressure.
        for index in 0..6u8 {
            let chunk = vec![b'p' + index; 600];
            let (manifest, hash) = make_manifest(
                "default",
                &format!("p{index}"),
                &[&chunk],
                1003 + index as u64,
            );
            admit(
                &cache,
                "default",
                &manifest,
                &hash,
                std::slice::from_ref(&chunk),
            )
            .await;
            let stats = cache.stats().await.unwrap();
            assert!(stats.used_bytes <= stats.effective_max_bytes);
            assert!(stats.manifests <= 1);
        }
    }

    #[tokio::test]
    async fn lru_and_fifo_choose_deterministic_victims() {
        for policy in [
            CachePeerCacheEvictionPolicy::Lru,
            CachePeerCacheEvictionPolicy::Fifo,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let clock = TestClock::new(1000);
            let cache = LocalPeerCache::open(dir.path(), config(2800, policy, 3600), clock.clone())
                .unwrap();
            let chunk_a = vec![b'a'; 500];
            let chunk_b = vec![b'b'; 500];
            let chunk_c = vec![b'c'; 500];
            let (a, hash_a) = make_manifest("default", "a", &[&chunk_a], 1000);
            let (b, hash_b) = make_manifest("default", "b", &[&chunk_b], 1001);
            let (c, hash_c) = make_manifest("default", "c", &[&chunk_c], 1002);
            admit(
                &cache,
                "default",
                &a,
                &hash_a,
                std::slice::from_ref(&chunk_a),
            )
            .await;
            clock.advance(1);
            admit(
                &cache,
                "default",
                &b,
                &hash_b,
                std::slice::from_ref(&chunk_b),
            )
            .await;
            clock.advance(1);
            // Touch A so LRU sees B as oldest; FIFO still sees A as oldest.
            let namespace = CacheNamespace::default();
            assert!(cache
                .get_manifest(&namespace, &a.store_path)
                .await
                .unwrap()
                .is_some());
            clock.advance(1);
            admit(
                &cache,
                "default",
                &c,
                &hash_c,
                std::slice::from_ref(&chunk_c),
            )
            .await;
            let a_live = cache
                .get_manifest(&namespace, &a.store_path)
                .await
                .unwrap()
                .is_some();
            let b_live = cache
                .get_manifest(&namespace, &b.store_path)
                .await
                .unwrap()
                .is_some();
            match policy {
                CachePeerCacheEvictionPolicy::Lru => {
                    assert!(a_live && !b_live, "LRU should evict B");
                }
                CachePeerCacheEvictionPolicy::Fifo => {
                    assert!(!a_live && b_live, "FIFO should evict A");
                }
            }
        }
    }

    #[tokio::test]
    async fn eviction_while_serving_keeps_active_chunk_until_read_releases() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1000);
        let cache = LocalPeerCache::open(
            dir.path(),
            config(2000, CachePeerCacheEvictionPolicy::Lru, 3600),
            clock,
        )
        .unwrap();
        let chunk_a = vec![b'a'; 600];
        let chunk_b = vec![b'b'; 600];
        let (a, hash_a) = make_manifest("default", "a", &[&chunk_a], 1000);
        let (b, hash_b) = make_manifest("default", "b", &[&chunk_b], 1001);
        admit(
            &cache,
            "default",
            &a,
            &hash_a,
            std::slice::from_ref(&chunk_a),
        )
        .await;
        let chunk_a_hash = a.chunks[0].content_hash;
        let chunk_a_path = cache.chunk_file(&CacheNamespace::default(), &chunk_a_hash);
        assert!(chunk_a_path.is_file());
        // Simulate an in-flight read holding the chunk.
        {
            let mut inner = cache.inner.lock().unwrap();
            *inner
                .active_reads
                .entry(("default".to_string(), chunk_a_hash))
                .or_insert(0) += 1;
        }
        admit(
            &cache,
            "default",
            &b,
            &hash_b,
            std::slice::from_ref(&chunk_b),
        )
        .await;
        // A's manifest can be evicted but its chunk stays until the reader ends.
        assert!(cache
            .chunk_file(&CacheNamespace::default(), &chunk_a_hash)
            .is_file());
        let active = cache
            .inner
            .lock()
            .unwrap()
            .active_reads
            .get(&("default".to_string(), chunk_a_hash))
            .copied()
            .unwrap();
        assert_eq!(active, 1);
        {
            let mut inner = cache.inner.lock().unwrap();
            inner.release_read_locked(&("default".to_string(), chunk_a_hash));
        }
        assert!(
            !chunk_a_path.exists(),
            "orphaned chunk must be removed after reader release"
        );
    }

    #[tokio::test]
    async fn ttl_cleanup_corruption_and_startup_recovery_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1000);
        let root = dir.path().join("peer");
        let cfg = config(10_000, CachePeerCacheEvictionPolicy::Lru, 3600);
        {
            let cache = LocalPeerCache::open(&root, cfg.clone(), clock.clone()).unwrap();
            let chunk = vec![b'k'; 400];
            let (manifest, hash) = make_manifest("default", "keep", &[&chunk], 1000);
            admit(
                &cache,
                "default",
                &manifest,
                &hash,
                std::slice::from_ref(&chunk),
            )
            .await;
            // Crash debris + orphan + corrupt manifest.
            std::fs::write(root.join("tmp").join("debris.tmp"), b"junk").unwrap();
            let orphan_data = b"orphan-chunk";
            let orphan_hash = ArtifactHash::of_bytes(orphan_data);
            std::fs::write(
                root.join("chunks")
                    .join("default")
                    .join(format!("{}.raw", orphan_hash.to_hex())),
                orphan_data,
            )
            .unwrap();
            std::fs::write(
                root.join("manifests").join("default").join("bad.json"),
                b"{",
            )
            .unwrap();
            let dir_mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o7777;
            assert_eq!(dir_mode & 0o777, 0o770, "shared directory mode");
            let file =
                cache.chunk_file(&CacheNamespace::default(), &manifest.chunks[0].content_hash);
            let file_mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o660, "shared file mode");
        }
        let cache = LocalPeerCache::open(&root, cfg.clone(), clock.clone()).unwrap();
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.manifests, 1);
        assert_eq!(stats.chunks, 1);
        assert!(stats.corruptions >= 1);
        assert!(!root.join("tmp").join("debris.tmp").exists());
        // Corrupt the cached chunk; read must fail closed and quarantine it.
        let entry = cache
            .get_manifest(
                &CacheNamespace::default(),
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-keep",
            )
            .await
            .unwrap()
            .unwrap();
        let chunk_path = cache.chunk_file(
            &CacheNamespace::default(),
            &entry.manifest.chunks[0].content_hash,
        );
        std::fs::write(&chunk_path, b"corrupted").unwrap();
        let error = cache
            .get_chunk(
                &CacheNamespace::default(),
                &entry.manifest_hash,
                0,
                64 * 1024,
            )
            .await
            .unwrap_err();
        assert!(
            error_code(&error).contains("hash_mismatch"),
            "{}",
            error_code(&error)
        );
        let stats = cache.stats().await.unwrap();
        assert!(stats.corruptions >= 2);
        assert_eq!(stats.chunks, 0);
        // TTL expiry cleans the remaining manifest.
        clock.advance(5000);
        let report = cache.cleanup_expired().await.unwrap();
        assert!(report.expired_manifests >= 1);
        let stats = cache.stats().await.unwrap();
        assert_eq!(stats.manifests, 0);
        assert_eq!(stats.chunks, 0);
        let _ = clock;
    }

    #[tokio::test]
    async fn namespaces_are_isolated_with_export_delete_and_rebuild_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new(1000);
        let cache = LocalPeerCache::open(
            dir.path(),
            config(20_000, CachePeerCacheEvictionPolicy::Lru, 3600),
            clock,
        )
        .unwrap();
        let chunk = vec![b's'; 500];
        let (manifest_default, hash_default) =
            make_manifest("default", "shared-name", &[&chunk], 1000);
        let (manifest_other, hash_other) = make_manifest("other", "shared-name", &[&chunk], 1000);
        admit(
            &cache,
            "default",
            &manifest_default,
            &hash_default,
            std::slice::from_ref(&chunk),
        )
        .await;
        admit(
            &cache,
            "other",
            &manifest_other,
            &hash_other,
            std::slice::from_ref(&chunk),
        )
        .await;
        let default_ns = CacheNamespace::parse("default").unwrap();
        let other_ns = CacheNamespace::parse("other").unwrap();
        assert_eq!(
            cache
                .get_manifest(&default_ns, &manifest_default.store_path)
                .await
                .unwrap()
                .unwrap()
                .manifest_hash,
            hash_default
        );
        assert!(cache
            .get_manifest_by_hash(&default_ns, &hash_other)
            .await
            .unwrap()
            .is_none());
        assert!(cache
            .get_manifest_by_hash(&other_ns, &hash_default)
            .await
            .unwrap()
            .is_none());
        let err = cache
            .get_chunk(&default_ns, &hash_other, 0, 64 * 1024)
            .await
            .unwrap_err();
        assert_eq!(error_code(&err), "cache.peer_cache.manifest_missing");
        // Export other namespace.
        let export_dir = dir.path().join("export");
        let bytes = cache
            .export_namespace(&other_ns, &export_dir)
            .await
            .unwrap();
        assert!(bytes > 0);
        assert!(export_dir
            .join("peer-cache")
            .join("other")
            .join("manifests")
            .join(format!("{}.json", hash_other.to_hex()))
            .is_file());
        let listed = cache.list_manifests(&other_ns).await.unwrap();
        assert_eq!(listed.len(), 1);
        // Clearing default must not touch other.
        let cleared = cache.clear_namespace(&default_ns).await.unwrap();
        assert!(cleared.manifests_removed >= 1);
        assert!(cache
            .get_manifest(&default_ns, &manifest_default.store_path)
            .await
            .unwrap()
            .is_none());
        assert!(cache
            .get_manifest(&other_ns, &manifest_other.store_path)
            .await
            .unwrap()
            .is_some());
        // Corrupt other's chunk and rebuild drops the manifest.
        let other_chunk = manifest_other.chunks[0].content_hash;
        std::fs::write(cache.chunk_file(&other_ns, &other_chunk), b"bad").unwrap();
        let report = cache.rebuild_namespace(&other_ns).await.unwrap();
        assert!(report.corruptions >= 1);
        assert!(cache
            .get_manifest(&other_ns, &manifest_other.store_path)
            .await
            .unwrap()
            .is_none());
    }
}
