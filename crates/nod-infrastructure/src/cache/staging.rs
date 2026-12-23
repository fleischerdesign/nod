//! Bounded Tier 1 ephemeral staging cache.
//!
//! Staging stores raw chunks for in-flight/resumable pulls under
//! `<cache>/stage`, enforces a hard byte quota before work starts, shares
//! chunks between concurrent operations via reference counting, purges chunks
//! referenced only by a successfully imported closure (T1-2) and cleans all
//! scratch state on startup/crash recovery.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::config::CacheStageConfig;
use nod_domain::cache::model::{CacheLimits, CacheManifest, CacheNamespace};
use nod_domain::cache::nix::NixSha256;
use nod_domain::cache::peer::{
    CacheStageChunkNeed, CacheStageCleanupReport, CacheStageLease, CacheStageRelease,
    CacheStageStats,
};
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheClockPort;
use nod_domain::ports::cache_peer::CacheStagingPort;
use nod_domain::time::Timestamp;
use uuid::Uuid;

use crate::cache::storage::{cleanup_files_recursive, write_atomic_shared_bytes};
use crate::state::shared::ensure_shared_dir;

type ChunkKey = (String, ArtifactHash);

fn stage_error(context: &str, error: impl std::fmt::Display) -> NodError {
    NodError::artifact("cache.stage", format!("{context}: {error}"))
}

fn filesystem_total_bytes(path: &Path) -> Result<u64, NodError> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| stage_error("filesystem path contains NUL", "invalid path"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if result != 0 {
        return Err(stage_error(
            "cannot stat staging filesystem",
            std::io::Error::last_os_error(),
        ));
    }
    Ok((stat.f_frsize as u64).saturating_mul(stat.f_blocks as u64))
}

#[derive(Debug, Clone)]
struct StagedChunk {
    path: PathBuf,
    size: u64,
    refs: BTreeSet<Uuid>,
    expires_at: Timestamp,
}

#[derive(Debug, Clone)]
struct StagedOperation {
    namespace: CacheNamespace,
    expires_at: Timestamp,
    needs: BTreeMap<ArtifactHash, u64>,
    touched: BTreeSet<ArtifactHash>,
}

#[derive(Debug, Clone)]
struct Reservation {
    size: u64,
    refs: BTreeSet<Uuid>,
}

struct StagingInner {
    root: PathBuf,
    chunks_dir: PathBuf,
    max_bytes: u64,
    effective_max_bytes: u64,
    max_disk_percent: Option<u8>,
    ttl_secs: u64,
    max_concurrent_transfers: u32,
    cleanup_interval_secs: u64,
    chunks: BTreeMap<ChunkKey, StagedChunk>,
    reservations: BTreeMap<ChunkKey, Reservation>,
    operations: BTreeMap<Uuid, StagedOperation>,
    used_bytes: u64,
    peak_bytes: u64,
    cleanup_runs: u64,
    evicted_chunks: u64,
    bytes_evicted: u64,
}

impl StagingInner {
    fn key(namespace: &CacheNamespace, hash: ArtifactHash) -> ChunkKey {
        (namespace.as_str().to_string(), hash)
    }

    fn reserved_bytes(&self) -> u64 {
        self.reservations
            .values()
            .map(|reservation| reservation.size)
            .fold(0u64, u64::saturating_add)
    }

    fn update_peak(&mut self) {
        let total = self.used_bytes.saturating_add(self.reserved_bytes());
        if total > self.peak_bytes {
            self.peak_bytes = total;
        }
    }

    fn remove_reservation_ref(&mut self, op_id: Uuid) {
        let keys: Vec<ChunkKey> = self
            .reservations
            .iter_mut()
            .filter_map(|(key, reservation)| {
                if reservation.refs.remove(&op_id) {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();
        for key in keys {
            if self
                .reservations
                .get(&key)
                .is_some_and(|reservation| reservation.refs.is_empty())
            {
                self.reservations.remove(&key);
            }
        }
    }

    /// Removes expired operations and chunks; returns a report.
    fn cleanup_locked(&mut self, now: Timestamp) -> CacheStageCleanupReport {
        let expired_ops: Vec<Uuid> = self
            .operations
            .iter()
            .filter_map(|(id, op)| (now >= op.expires_at).then_some(*id))
            .collect();
        let mut expired_operations = 0u64;
        for op_id in expired_ops {
            if let Some(op) = self.operations.remove(&op_id) {
                expired_operations = expired_operations.saturating_add(1);
                self.remove_reservation_ref(op_id);
                for hash in &op.touched {
                    let key = (op.namespace.as_str().to_string(), *hash);
                    if let Some(chunk) = self.chunks.get_mut(&key) {
                        chunk.refs.remove(&op_id);
                        if chunk.refs.is_empty() {
                            chunk.expires_at = chunk.expires_at.min(now);
                        }
                    }
                }
            }
        }
        let expired_chunks: Vec<ChunkKey> = self
            .chunks
            .iter()
            .filter_map(|(key, chunk)| {
                (chunk.refs.is_empty() && now >= chunk.expires_at).then_some(key.clone())
            })
            .collect();
        let mut chunks_removed = 0u64;
        let mut bytes_reclaimed = 0u64;
        for key in expired_chunks {
            let Some(chunk) = self.chunks.get(&key).cloned() else {
                continue;
            };
            match fs::remove_file(&chunk.path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => continue,
            }
            self.chunks.remove(&key);
            self.used_bytes = self.used_bytes.saturating_sub(chunk.size);
            chunks_removed = chunks_removed.saturating_add(1);
            bytes_reclaimed = bytes_reclaimed.saturating_add(chunk.size);
        }
        self.cleanup_runs = self.cleanup_runs.saturating_add(1);
        self.evicted_chunks = self.evicted_chunks.saturating_add(chunks_removed);
        self.bytes_evicted = self.bytes_evicted.saturating_add(bytes_reclaimed);
        CacheStageCleanupReport {
            chunks_removed,
            bytes_reclaimed,
            expired_operations,
        }
    }

    fn chunk_path(&self, namespace: &CacheNamespace, hash: &ArtifactHash) -> PathBuf {
        self.chunks_dir
            .join(namespace.as_str())
            .join(format!("{}.raw", hash.to_hex()))
    }
}

/// Local filesystem Tier 1 staging adapter.
pub struct LocalCacheStaging {
    clock: Arc<dyn CacheClockPort>,
    inner: Mutex<StagingInner>,
}

impl std::fmt::Debug for LocalCacheStaging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalCacheStaging")
            .field(
                "root",
                &self.inner.lock().map(|inner| inner.root.clone()).ok(),
            )
            .finish()
    }
}

impl LocalCacheStaging {
    /// Opens/creates the staging root, cleans previous crash debris and
    /// applies the hard quota configuration.
    pub fn open(
        root: impl Into<PathBuf>,
        config: CacheStageConfig,
        clock: Arc<dyn CacheClockPort>,
    ) -> Result<Self, NodError> {
        config.validate()?;
        let root = root.into();
        ensure_shared_dir(&root)
            .map_err(|error| stage_error("cannot create staging root", error))?;
        // Startup/crash recovery: staging is ephemeral and never retained
        // across restarts.
        cleanup_files_recursive(&root)
            .map_err(|error| stage_error("cannot clean staging root", error))?;
        let chunks_dir = root.join("chunks");
        let tmp_dir = root.join("tmp");
        for dir in [&root, &chunks_dir, &tmp_dir] {
            ensure_shared_dir(dir)
                .map_err(|error| stage_error("cannot create staging directory", error))?;
        }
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
                "cache.stage effective quota resolves to zero bytes",
            ));
        }
        let inner = StagingInner {
            root,
            chunks_dir,
            max_bytes: config.max_bytes,
            effective_max_bytes,
            max_disk_percent: config.max_disk_percent,
            ttl_secs: config.ttl_secs,
            max_concurrent_transfers: config.max_concurrent_transfers,
            cleanup_interval_secs: config.cleanup_interval_secs,
            chunks: BTreeMap::new(),
            reservations: BTreeMap::new(),
            operations: BTreeMap::new(),
            used_bytes: 0,
            peak_bytes: 0,
            cleanup_runs: 0,
            evicted_chunks: 0,
            bytes_evicted: 0,
        };
        Ok(Self {
            clock,
            inner: Mutex::new(inner),
        })
    }

    /// Root directory for tests/diagnostics.
    pub fn root(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .root
            .clone()
    }

    /// Path of a staged chunk (used by tests/diagnostics only).
    pub fn chunk_file(&self, namespace: &CacheNamespace, hash: &ArtifactHash) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .chunk_path(namespace, hash)
    }

    fn cleanup_expired_now(&self) -> Result<CacheStageCleanupReport, NodError> {
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(inner.cleanup_locked(now))
    }
}

#[async_trait]
impl CacheStagingPort for LocalCacheStaging {
    async fn acquire_operation(
        &self,
        namespace: &CacheNamespace,
        needs: &[CacheStageChunkNeed],
    ) -> Result<CacheStageLease, NodError> {
        namespace.validate()?;
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = inner.cleanup_locked(now);
        let active_ops = inner
            .operations
            .values()
            .filter(|op| now < op.expires_at)
            .count();
        if active_ops >= inner.max_concurrent_transfers as usize {
            return Err(NodError::artifact(
                "cache.stage.busy",
                "staging concurrent transfer limit reached",
            ));
        }
        let mut unique: BTreeMap<ArtifactHash, u64> = BTreeMap::new();
        for need in needs {
            if need.raw_len == 0 {
                return Err(ArtifactError::InvalidInput(
                    "staging chunk raw_len must be greater than zero".into(),
                )
                .into());
            }
            if let Some(existing) = unique.get(&need.content_hash) {
                if *existing != need.raw_len {
                    return Err(ArtifactError::InvalidInput(
                        "staging needs contain conflicting chunk lengths".into(),
                    )
                    .into());
                }
            } else {
                unique.insert(need.content_hash, need.raw_len);
            }
        }
        let op_id = Uuid::new_v4();
        let expires_at =
            now + chrono::Duration::seconds(i64::try_from(inner.ttl_secs).unwrap_or(i64::MAX));
        let mut new_bytes = 0u64;
        let mut available = Vec::new();
        for (hash, len) in &unique {
            let key = StagingInner::key(namespace, *hash);
            let chunk_exists = inner
                .chunks
                .get(&key)
                .is_some_and(|chunk| chunk.size == *len && chunk.path.is_file());
            if !chunk_exists && inner.chunks.contains_key(&key) {
                return Err(NodError::artifact(
                    "cache.stage.corrupt",
                    "staged chunk metadata/file mismatch",
                ));
            }
            if chunk_exists {
                available.push(*hash);
            } else if let Some(reservation) = inner.reservations.get(&key) {
                if reservation.size != *len {
                    return Err(ArtifactError::InvalidInput(
                        "staging reservation size conflict".into(),
                    )
                    .into());
                }
            } else {
                new_bytes = new_bytes.saturating_add(*len);
            }
        }
        let used_and_reserved = inner.used_bytes.saturating_add(inner.reserved_bytes());
        if used_and_reserved.saturating_add(new_bytes) > inner.effective_max_bytes {
            return Err(NodError::artifact(
                "cache.stage.quota",
                format!(
                    "staging quota exceeded: used {} + reserved {} + new {} > {}",
                    inner.used_bytes,
                    inner.reserved_bytes(),
                    new_bytes,
                    inner.effective_max_bytes
                ),
            ));
        }
        // Create the operation and claim existing chunks or reserve room for
        // missing ones.
        let mut op = StagedOperation {
            namespace: namespace.clone(),
            expires_at,
            needs: unique.clone(),
            touched: BTreeSet::new(),
        };
        let mut reserved_for_lease = 0u64;
        for (hash, len) in &unique {
            let key = StagingInner::key(namespace, *hash);
            if available.contains(hash) {
                if let Some(chunk) = inner.chunks.get_mut(&key) {
                    chunk.refs.insert(op_id);
                    if expires_at > chunk.expires_at {
                        chunk.expires_at = expires_at;
                    }
                }
                op.touched.insert(*hash);
            } else {
                reserved_for_lease = reserved_for_lease.saturating_add(*len);
                let reservation = inner
                    .reservations
                    .entry(key)
                    .or_insert_with(|| Reservation {
                        size: *len,
                        refs: BTreeSet::new(),
                    });
                reservation.refs.insert(op_id);
            }
        }
        inner.operations.insert(op_id, op);
        inner.update_peak();
        Ok(CacheStageLease {
            id: op_id,
            namespace: namespace.clone(),
            expires_at,
            available_chunks: available,
            reserved_bytes: reserved_for_lease,
        })
    }

    async fn put_chunk(
        &self,
        lease: &CacheStageLease,
        content_hash: &ArtifactHash,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), NodError> {
        lease.namespace.validate()?;
        let now = self.clock.now();
        if data.is_empty() || data.len() as u64 > max_chunk_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "staged chunk length {} is outside 1..={max_chunk_bytes}",
                data.len()
            ))
            .into());
        }
        let actual = ArtifactHash::of_bytes(data);
        if &actual != content_hash {
            return Err(ArtifactError::HashMismatch {
                expected: content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let op = inner.operations.get(&lease.id).cloned().ok_or_else(|| {
            NodError::artifact("cache.stage.expired", "staging operation is not active")
        })?;
        if now >= op.expires_at {
            return Err(NodError::artifact(
                "cache.stage.expired",
                "staging operation lease expired",
            ));
        }
        let expected_len = *op.needs.get(content_hash).ok_or_else(|| {
            NodError::artifact(
                "cache.stage.invalid",
                "chunk was not requested by this staging operation",
            )
        })?;
        if expected_len != data.len() as u64 {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{expected_len} bytes"),
                actual: format!("{} bytes", data.len()),
            }
            .into());
        }
        let key = StagingInner::key(&lease.namespace, *content_hash);
        let need_write = match inner.chunks.get(&key) {
            Some(chunk) => {
                if chunk.size != data.len() as u64 || !chunk.path.is_file() {
                    // Corrupt/missing file: remove accounting and rewrite.
                    let old_size = chunk.size;
                    if chunk.path.is_file() {
                        let _ = fs::remove_file(&chunk.path);
                    }
                    inner.used_bytes = inner.used_bytes.saturating_sub(old_size);
                    inner.chunks.remove(&key);
                    true
                } else {
                    false
                }
            }
            None => true,
        };
        if need_write {
            if inner.used_bytes.saturating_add(data.len() as u64) > inner.effective_max_bytes {
                return Err(NodError::artifact(
                    "cache.stage.quota",
                    "staging quota exceeded while writing chunk",
                ));
            }
            let path = inner.chunk_path(&lease.namespace, content_hash);
            if let Some(parent) = path.parent() {
                ensure_shared_dir(parent)
                    .map_err(|error| stage_error("cannot create chunk directory", error))?;
            }
            write_atomic_shared_bytes(&path, data)?;
            inner.chunks.insert(
                key.clone(),
                StagedChunk {
                    path,
                    size: data.len() as u64,
                    refs: BTreeSet::from([lease.id]),
                    expires_at: op.expires_at,
                },
            );
            inner.used_bytes = inner.used_bytes.saturating_add(data.len() as u64);
        } else if let Some(chunk) = inner.chunks.get_mut(&key) {
            chunk.refs.insert(lease.id);
            if op.expires_at > chunk.expires_at {
                chunk.expires_at = op.expires_at;
            }
        }
        if let Some(reservation) = inner.reservations.get(&key) {
            if reservation.size != data.len() as u64 {
                return Err(ArtifactError::InvalidInput(
                    "staging reservation length mismatch".into(),
                )
                .into());
            }
        }
        inner.reservations.remove(&key);
        if let Some(operation) = inner.operations.get_mut(&lease.id) {
            operation.touched.insert(*content_hash);
            operation.needs.remove(content_hash);
        }
        inner.update_peak();
        Ok(())
    }

    async fn get_chunk(
        &self,
        namespace: &CacheNamespace,
        content_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        namespace.validate()?;
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = StagingInner::key(namespace, *content_hash);
        let chunk = inner.chunks.get(&key).ok_or_else(|| {
            NodError::artifact("cache.stage.missing", "staged chunk is not present")
        })?;
        if chunk.size > max_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "staged chunk size {} exceeds {}",
                chunk.size, max_bytes
            ))
            .into());
        }
        let data = fs::read(&chunk.path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                NodError::artifact("cache.stage.missing", "staged chunk file is missing")
            } else {
                stage_error("cannot read staged chunk", error)
            }
        })?;
        if data.len() as u64 != chunk.size {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", chunk.size),
                actual: format!("{} bytes", data.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(&data);
        if &actual != content_hash {
            return Err(ArtifactError::HashMismatch {
                expected: content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        Ok(data)
    }

    async fn assemble_chunks(
        &self,
        namespace: &CacheNamespace,
        manifest: &CacheManifest,
        destination: &Path,
        limits: &CacheLimits,
    ) -> Result<(), NodError> {
        namespace.validate()?;
        manifest.validate(limits)?;
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut output = fs::File::create(destination).map_err(|error| {
            stage_error(
                &format!("cannot create assembled NAR {}", destination.display()),
                error,
            )
        })?;
        let result = (|| -> Result<(), NodError> {
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            for chunk in &manifest.chunks {
                if chunk.raw_len > limits.max_chunk_bytes {
                    return Err(ArtifactError::LimitExceeded(format!(
                        "manifest chunk raw_len {} exceeds limit",
                        chunk.raw_len
                    ))
                    .into());
                }
                let key = StagingInner::key(namespace, chunk.content_hash);
                let staged = inner.chunks.get(&key).ok_or_else(|| {
                    NodError::artifact(
                        "cache.stage.missing",
                        format!(
                            "chunk {} is missing from staging",
                            chunk.content_hash.to_hex()
                        ),
                    )
                })?;
                if staged.size != chunk.raw_len {
                    return Err(ArtifactError::HashMismatch {
                        expected: format!("{} bytes", chunk.raw_len),
                        actual: format!("{} bytes", staged.size),
                    }
                    .into());
                }
                let data = fs::read(&staged.path).map_err(|error| {
                    stage_error("cannot read staged chunk during assembly", error)
                })?;
                if data.len() as u64 != chunk.raw_len {
                    return Err(ArtifactError::HashMismatch {
                        expected: format!("{} bytes", chunk.raw_len),
                        actual: format!("{} bytes", data.len()),
                    }
                    .into());
                }
                let actual = ArtifactHash::of_bytes(&data);
                if actual != chunk.content_hash {
                    return Err(ArtifactError::HashMismatch {
                        expected: chunk.content_hash.to_hex(),
                        actual: actual.to_hex(),
                    }
                    .into());
                }
                hasher.update(&data);
                total = total.saturating_add(data.len() as u64);
                std::io::Write::write_all(&mut output, &data)
                    .map_err(|error| stage_error("cannot write assembled NAR", error))?;
            }
            let digest = hasher.finalize();
            let mut bytes = [0u8; 32];
            bytes.copy_from_slice(&digest);
            let actual = NixSha256::from_bytes(bytes);
            if total != manifest.nar_size || actual != manifest.nar_hash {
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{} / {} bytes", manifest.nar_hash, manifest.nar_size),
                    actual: format!("{actual} / {total} bytes"),
                }
                .into());
            }
            std::io::Write::flush(&mut output)
                .map_err(|error| stage_error("cannot flush assembled NAR", error))?;
            output
                .sync_all()
                .map_err(|error| stage_error("cannot sync assembled NAR", error))?;
            Ok(())
        })();
        drop(output);
        if result.is_err() {
            let _ = fs::remove_file(destination);
        }
        result
    }

    async fn finish_success(
        &self,
        lease: &CacheStageLease,
        imported_hashes: &[ArtifactHash],
    ) -> Result<CacheStageRelease, NodError> {
        let now = self.clock.now();
        let imported: BTreeSet<ArtifactHash> = imported_hashes.iter().copied().collect();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(op) = inner.operations.remove(&lease.id) else {
            return Ok(CacheStageRelease {
                chunks_reclaimed: 0,
                bytes_reclaimed: 0,
                remaining_used_bytes: inner.used_bytes,
            });
        };
        inner.remove_reservation_ref(lease.id);
        let mut chunks_reclaimed = 0u64;
        let mut bytes_reclaimed = 0u64;
        let mut cleanup_error: Option<NodError> = None;
        let retention_expires =
            now + chrono::Duration::seconds(i64::try_from(inner.ttl_secs).unwrap_or(i64::MAX));
        for hash in &op.touched {
            let key = StagingInner::key(&op.namespace, *hash);
            if let Some(chunk) = inner.chunks.get_mut(&key) {
                chunk.refs.remove(&lease.id);
                if imported.contains(hash) && chunk.refs.is_empty() {
                    match fs::remove_file(&chunk.path) {
                        Ok(()) => {
                            let size = chunk.size;
                            inner.chunks.remove(&key);
                            inner.used_bytes = inner.used_bytes.saturating_sub(size);
                            chunks_reclaimed = chunks_reclaimed.saturating_add(1);
                            bytes_reclaimed = bytes_reclaimed.saturating_add(size);
                            inner.evicted_chunks = inner.evicted_chunks.saturating_add(1);
                            inner.bytes_evicted = inner.bytes_evicted.saturating_add(size);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            let size = chunk.size;
                            inner.chunks.remove(&key);
                            inner.used_bytes = inner.used_bytes.saturating_sub(size);
                            chunks_reclaimed = chunks_reclaimed.saturating_add(1);
                            bytes_reclaimed = bytes_reclaimed.saturating_add(size);
                        }
                        Err(error) => {
                            chunk.expires_at = now;
                            cleanup_error.get_or_insert_with(|| {
                                NodError::artifact(
                                    "cache.stage.cleanup",
                                    format!("cannot purge staged chunk: {error}"),
                                )
                            });
                        }
                    }
                } else if chunk.refs.is_empty() {
                    chunk.expires_at = retention_expires;
                }
            }
        }
        let remaining_used_bytes = inner.used_bytes;
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        Ok(CacheStageRelease {
            chunks_reclaimed,
            bytes_reclaimed,
            remaining_used_bytes,
        })
    }

    async fn finish_failure(&self, lease: &CacheStageLease) -> Result<(), NodError> {
        let now = self.clock.now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(op) = inner.operations.remove(&lease.id) else {
            return Ok(());
        };
        inner.remove_reservation_ref(lease.id);
        let expires =
            now + chrono::Duration::seconds(i64::try_from(inner.ttl_secs).unwrap_or(i64::MAX));
        for hash in &op.touched {
            let key = StagingInner::key(&op.namespace, *hash);
            if let Some(chunk) = inner.chunks.get_mut(&key) {
                chunk.refs.remove(&lease.id);
                if chunk.refs.is_empty() {
                    chunk.expires_at = expires;
                }
            }
        }
        Ok(())
    }

    async fn cleanup_expired(&self) -> Result<CacheStageCleanupReport, NodError> {
        self.cleanup_expired_now()
    }

    async fn stats(&self) -> Result<CacheStageStats, NodError> {
        let now = self.clock.now();
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(CacheStageStats {
            max_bytes: inner.max_bytes,
            max_disk_percent: inner.max_disk_percent,
            effective_max_bytes: inner.effective_max_bytes,
            used_bytes: inner.used_bytes,
            reserved_bytes: inner.reserved_bytes(),
            chunks: inner.chunks.len() as u64,
            active_operations: inner
                .operations
                .values()
                .filter(|op| now < op.expires_at)
                .count() as u64,
            max_concurrent_transfers: inner.max_concurrent_transfers,
            ttl_secs: inner.ttl_secs,
            cleanup_interval_secs: inner.cleanup_interval_secs,
            peak_bytes: inner.peak_bytes,
            cleanup_runs: inner.cleanup_runs,
            evicted_chunks: inner.evicted_chunks,
            bytes_evicted: inner.bytes_evicted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::cache::model::{CacheCompression, CacheLimits, ChunkingSpec};
    use nod_domain::cache::peer::CacheTier;
    use nod_domain::ports::cache::SystemCacheClock;

    struct FixedClock(Mutex<Timestamp>);
    impl CacheClockPort for FixedClock {
        fn now(&self) -> Timestamp {
            *self.0.lock().unwrap()
        }
    }

    fn config(max_bytes: u64, ttl: u64) -> CacheStageConfig {
        CacheStageConfig {
            max_bytes,
            ttl_secs: ttl,
            ..Default::default()
        }
    }

    fn hash(data: &[u8]) -> ArtifactHash {
        ArtifactHash::of_bytes(data)
    }

    #[tokio::test]
    async fn quota_shared_chunks_and_cleanup_after_import() {
        let temp = tempfile::tempdir().unwrap();
        let clock = Arc::new(FixedClock(Mutex::new(nod_domain::time::from_unix_secs(
            100,
        ))));
        let stage =
            LocalCacheStaging::open(temp.path().join("stage"), config(16, 60), clock.clone())
                .unwrap();
        let a = b"aaaaaaaaaaaa"[..].to_vec(); // 12 bytes
        let b = b"bbbbbbbbbbbb"[..].to_vec(); // 12 bytes
        let ha = hash(&a);
        let hb = hash(&b);
        let namespace = CacheNamespace::default();
        // Two concurrent operations share the same reservation for chunk A.
        let lease1 = stage
            .acquire_operation(
                &namespace,
                &[CacheStageChunkNeed {
                    content_hash: ha,
                    raw_len: a.len() as u64,
                }],
            )
            .await
            .unwrap();
        let lease2 = stage
            .acquire_operation(
                &namespace,
                &[CacheStageChunkNeed {
                    content_hash: ha,
                    raw_len: a.len() as u64,
                }],
            )
            .await
            .unwrap();
        // A different chunk that does not fit in the 16-byte quota is rejected
        // before any network work.
        let too_large = stage
            .acquire_operation(
                &namespace,
                &[CacheStageChunkNeed {
                    content_hash: hb,
                    raw_len: b.len() as u64,
                }],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(too_large, NodError::Artifact { ref code, .. } if code == "cache.stage.quota")
        );
        stage.put_chunk(&lease1, &ha, &a, 1024).await.unwrap();
        // Second operation observes the shared chunk without double counting.
        stage.put_chunk(&lease2, &ha, &a, 1024).await.unwrap();
        let stats = stage.stats().await.unwrap();
        assert_eq!(stats.used_bytes, 12);
        assert_eq!(stats.chunks, 1);
        // Operation 1 succeeds; the chunk stays because operation 2 references it.
        let release1 = stage.finish_success(&lease1, &[ha]).await.unwrap();
        assert_eq!(release1.chunks_reclaimed, 0);
        assert_eq!(release1.remaining_used_bytes, 12);
        // Operation 2 fails; chunk remains resumable until TTL.
        stage.finish_failure(&lease2).await.unwrap();
        assert_eq!(stage.stats().await.unwrap().used_bytes, 12);
        // A new operation resumes the chunk without fetching and cleans it
        // after successful import.
        let lease3 = stage
            .acquire_operation(
                &namespace,
                &[CacheStageChunkNeed {
                    content_hash: ha,
                    raw_len: a.len() as u64,
                }],
            )
            .await
            .unwrap();
        assert_eq!(lease3.available_chunks, vec![ha]);
        let release3 = stage.finish_success(&lease3, &[ha]).await.unwrap();
        assert_eq!(release3.chunks_reclaimed, 1);
        assert_eq!(stage.stats().await.unwrap().used_bytes, 0);
    }

    #[tokio::test]
    async fn ttl_cleanup_and_crash_recovery_remove_staging() {
        let temp = tempfile::tempdir().unwrap();
        let clock = Arc::new(FixedClock(Mutex::new(nod_domain::time::from_unix_secs(
            100,
        ))));
        let root = temp.path().join("stage");
        let stage = LocalCacheStaging::open(&root, config(1024, 10), clock.clone()).unwrap();
        let namespace = CacheNamespace::default();
        let data = b"partial".to_vec();
        let hash = hash(&data);
        let lease = stage
            .acquire_operation(
                &namespace,
                &[CacheStageChunkNeed {
                    content_hash: hash,
                    raw_len: data.len() as u64,
                }],
            )
            .await
            .unwrap();
        stage.put_chunk(&lease, &hash, &data, 1024).await.unwrap();
        // Expire operation and chunk via TTL cleanup.
        *clock.0.lock().unwrap() = nod_domain::time::from_unix_secs(111);
        let report = stage.cleanup_expired().await.unwrap();
        assert_eq!(report.expired_operations, 1);
        assert_eq!(report.chunks_removed, 1);
        assert_eq!(report.bytes_reclaimed, data.len() as u64);
        assert_eq!(stage.stats().await.unwrap().used_bytes, 0);
        // Simulated crash leaves a scratch file; reopening removes it.
        let chunk_path = stage.chunk_file(&namespace, &hash);
        if let Some(parent) = chunk_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&chunk_path, b"stale").unwrap();
        drop(stage);
        let reopened = LocalCacheStaging::open(&root, config(1024, 10), clock).unwrap();
        assert!(!chunk_path.exists());
        assert_eq!(reopened.stats().await.unwrap().used_bytes, 0);
    }

    #[tokio::test]
    async fn assemble_verifies_chunk_and_nar_hashes() {
        let temp = tempfile::tempdir().unwrap();
        let clock = Arc::new(SystemCacheClock);
        let stage =
            LocalCacheStaging::open(temp.path().join("stage"), config(1024, 60), clock).unwrap();
        let namespace = CacheNamespace::default();
        let data = b"assemble-me".to_vec();
        let hash = hash(&data);
        let lease = stage
            .acquire_operation(
                &namespace,
                &[CacheStageChunkNeed {
                    content_hash: hash,
                    raw_len: data.len() as u64,
                }],
            )
            .await
            .unwrap();
        stage.put_chunk(&lease, &hash, &data, 1024).await.unwrap();
        let nar_hash = NixSha256::of_bytes(&data);
        let manifest = CacheManifest::new(
            namespace.clone(),
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            nar_hash,
            data.len() as u64,
            ChunkingSpec::default(),
            vec![nod_domain::cache::model::NarChunk {
                content_hash: hash,
                offset: 0,
                raw_len: data.len() as u64,
            }],
            Vec::new(),
            None,
            None,
            Vec::new(),
            Default::default(),
            nod_domain::time::from_unix_secs(100),
        );
        let dest = temp.path().join("out.nar");
        stage
            .assemble_chunks(&namespace, &manifest, &dest, &CacheLimits::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        let _ = CacheCompression::None;
        let _ = CacheTier::Tier1;
        stage.finish_success(&lease, &[hash]).await.unwrap();
    }
}
