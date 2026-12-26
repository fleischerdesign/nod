//! Bounded Tier 1 ephemeral staging cache (cache wrapper over the shared
//! store-path staging engine).
//!
//! Preserves the existing `CacheStagingPort` API, namespace-scoped behavior
//! and `cache.stage.*` error codes; the reference-counting/quota/TTL/crash
//! logic lives in `nod_infrastructure::store_path::staging`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::config::CacheStageConfig;
use nod_domain::cache::model::{CacheLimits, CacheNamespace, StorePathManifest};
use nod_domain::cache::peer::{
    CacheStageChunkNeed, CacheStageCleanupReport, CacheStageLease, CacheStageRelease,
    CacheStageStats,
};
use nod_domain::errors::NodError;
use nod_domain::ports::cache::CacheClockPort;
use nod_domain::ports::cache_peer::CacheStagingPort;

use crate::store_path::staging::{
    StagingClock, StagingEngine, StagingEngineConfig, StagingError, StagingMode,
};

fn map_stage_error(error: StagingError) -> NodError {
    match error {
        StagingError::Busy(detail) => NodError::artifact("cache.stage.busy", detail),
        StagingError::Quota(detail) => NodError::artifact("cache.stage.quota", detail),
        StagingError::Corrupt(detail) => NodError::artifact("cache.stage.corrupt", detail),
        StagingError::Expired(detail) => NodError::artifact("cache.stage.expired", detail),
        StagingError::Invalid(detail) => NodError::artifact("cache.stage.invalid", detail),
        StagingError::Missing(detail) => NodError::artifact("cache.stage.missing", detail),
        StagingError::Limit(detail) => NodError::artifact("artifact.limit", detail),
        StagingError::HashMismatch { expected, actual } => {
            ArtifactError::HashMismatch { expected, actual }.into()
        }
        StagingError::Io(detail) => NodError::artifact("cache.stage", detail),
    }
}

/// Local filesystem Tier 1 staging adapter.
pub struct LocalCacheStaging {
    engine: StagingEngine,
}

impl std::fmt::Debug for LocalCacheStaging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalCacheStaging")
            .field("root", &self.root())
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
        let engine_config = StagingEngineConfig::from_cache_config(&config);
        let staging_clock: StagingClock = Arc::new(move || clock.now());
        let engine =
            StagingEngine::open(root, engine_config, staging_clock, StagingMode::Ephemeral)
                .map_err(|error| match error {
                    StagingError::Invalid(detail) => {
                        NodError::config(format!("cache.stage: {detail}"))
                    }
                    other => map_stage_error(other),
                })?;
        Ok(Self { engine })
    }

    /// Root directory for tests/diagnostics.
    pub fn root(&self) -> PathBuf {
        self.engine.root()
    }

    /// Path of a staged chunk (used by tests/diagnostics).
    pub fn chunk_file(&self, namespace: &CacheNamespace, hash: &ArtifactHash) -> PathBuf {
        self.engine.chunk_file(namespace.as_str(), hash)
    }
}

fn shared_lease(lease: &CacheStageLease) -> nod_domain::store_path::StorePathStageLease {
    nod_domain::store_path::StorePathStageLease {
        id: lease.id.to_string(),
        scope: lease.namespace.as_str().to_string(),
        expires_at: lease.expires_at,
        available_chunks: lease.available_chunks.clone(),
        reserved_bytes: lease.reserved_bytes,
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
        let pairs: Vec<(ArtifactHash, u64)> = needs
            .iter()
            .map(|need| (need.content_hash, need.raw_len))
            .collect();
        let lease = self
            .engine
            .acquire_operation(namespace.as_str(), "cache", &pairs)
            .map_err(map_stage_error)?;
        Ok(CacheStageLease {
            id: lease
                .id
                .parse::<Uuid>()
                .map_err(|_| NodError::artifact("cache.stage", "invalid lease id"))?,
            namespace: namespace.clone(),
            expires_at: lease.expires_at,
            available_chunks: lease.available_chunks,
            reserved_bytes: lease.reserved_bytes,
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
        let shared = shared_lease(lease);
        self.engine
            .put_chunk(&shared, content_hash, data, max_chunk_bytes)
            .map_err(map_stage_error)
    }

    async fn get_chunk(
        &self,
        namespace: &CacheNamespace,
        content_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError> {
        namespace.validate()?;
        self.engine
            .get_chunk(namespace.as_str(), content_hash, max_bytes)
            .map_err(map_stage_error)?
            .ok_or_else(|| NodError::artifact("cache.stage.missing", "staged chunk is not present"))
    }

    async fn assemble_chunks(
        &self,
        namespace: &CacheNamespace,
        manifest: &StorePathManifest,
        destination: &Path,
        limits: &CacheLimits,
    ) -> Result<(), NodError> {
        namespace.validate()?;
        nod_domain::cache::model::validate_cache_manifest(manifest, limits)?;
        let descriptors: Vec<(ArtifactHash, u64)> = manifest
            .chunks
            .iter()
            .map(|chunk| (chunk.content_hash, chunk.raw_len))
            .collect();
        self.engine
            .assemble_nar(
                namespace.as_str(),
                manifest.nar_hash,
                manifest.nar_size,
                &descriptors,
                destination,
                limits.max_chunk_bytes,
            )
            .map_err(map_stage_error)
    }

    async fn finish_success(
        &self,
        lease: &CacheStageLease,
        imported_hashes: &[ArtifactHash],
    ) -> Result<CacheStageRelease, NodError> {
        lease.namespace.validate()?;
        let shared = shared_lease(lease);
        let release = self
            .engine
            .finish_success(&shared, imported_hashes)
            .map_err(map_stage_error)?;
        Ok(CacheStageRelease {
            chunks_reclaimed: release.chunks_reclaimed,
            bytes_reclaimed: release.bytes_reclaimed,
            remaining_used_bytes: release.remaining_used_bytes,
        })
    }

    async fn finish_failure(&self, lease: &CacheStageLease) -> Result<(), NodError> {
        lease.namespace.validate()?;
        let shared = shared_lease(lease);
        self.engine.finish_failure(&shared).map_err(map_stage_error)
    }

    async fn cleanup_expired(&self) -> Result<CacheStageCleanupReport, NodError> {
        let report = self.engine.cleanup_expired().map_err(map_stage_error)?;
        Ok(CacheStageCleanupReport {
            chunks_removed: report.chunks_removed,
            bytes_reclaimed: report.bytes_reclaimed,
            expired_operations: report.expired_operations,
        })
    }

    async fn stats(&self) -> Result<CacheStageStats, NodError> {
        let stats = self.engine.stats();
        Ok(CacheStageStats {
            max_bytes: stats.max_bytes,
            max_disk_percent: stats.max_disk_percent,
            effective_max_bytes: stats.effective_max_bytes,
            used_bytes: stats.used_bytes,
            reserved_bytes: stats.reserved_bytes,
            chunks: stats.chunks,
            active_operations: stats.active_operations,
            max_concurrent_transfers: stats.max_concurrent_transfers,
            ttl_secs: stats.ttl_secs,
            cleanup_interval_secs: stats.cleanup_interval_secs,
            peak_bytes: stats.peak_bytes,
            cleanup_runs: stats.cleanup_runs,
            evicted_chunks: stats.evicted_chunks,
            bytes_evicted: stats.bytes_evicted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::cache::model::{CacheCompression, CacheLimits, ChunkingSpec};
    use nod_domain::cache::nix::NixSha256;
    use nod_domain::cache::peer::CacheTier;
    use nod_domain::ports::cache::SystemCacheClock;
    use nod_domain::time::Timestamp;
    use std::sync::Mutex;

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
        let manifest = nod_domain::cache::model::new_cache_manifest(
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
            None,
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
