//! Outbound cache peer client built on the shared `store-path-v1` Iroh client
//! with `StorePathScope::Cache` authorization scope.
//!
//! The cache layer adapts its namespace-scoped peer API onto the shared
//! `StorePathIrohClient`; there is no cache-specific wire protocol or framing.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use nod_domain::cache::model::{
    cache_error_from_store_path, cache_store_path_limits, CacheNamespace,
};
use nod_domain::cache::peer::{CachePeerChunkData, CachePeerChunkQuery, CachePeerManifestData};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::cache::CachePeerCandidate;
use nod_domain::ports::cache_peer::{CachePeerChunkStream, CachePeerClientPort};
use nod_domain::ports::store_path::{StorePathChunkStream, StorePathSourcePort};
use nod_domain::store_path::{
    ManifestChunkCollector, StorePathChunkData, StorePathChunkRequest, StorePathError,
    StorePathLimits, StorePathManifest, StorePathManifestRequest, StorePathScope, StorePathSource,
};

use crate::store_path::iroh_client::StorePathIrohClient;
use crate::transport::IrohTransport;

/// Iroh cache peer client delegating every request to the shared
/// `store-path-v1` client in cache scope.
pub struct IrohStorePathCacheClient {
    shared: StorePathIrohClient,
    timeout: Duration,
    limits: StorePathLimits,
}

impl std::fmt::Debug for IrohStorePathCacheClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohStorePathCacheClient")
            .field("timeout", &self.timeout)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// Derives effective `store-path-v1` validation limits from the validated
/// `[cache.limits]` configuration.
pub fn cache_peer_store_path_limits(config: &NodeConfig) -> Result<StorePathLimits, NodError> {
    config
        .cache
        .limits()
        .map(|cache_limits| cache_store_path_limits(&cache_limits))
}

impl IrohStorePathCacheClient {
    /// Builds the client over an existing Iroh endpoint, deriving effective
    /// validation limits from `[cache.limits]`.
    pub fn new(
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        transport: Arc<IrohTransport>,
        timeout: Duration,
    ) -> Self {
        let limits = cache_peer_store_path_limits(&config).unwrap_or_default();
        Self {
            shared: StorePathIrohClient::new(config, keypair, transport, timeout),
            timeout,
            limits,
        }
    }

    /// Overrides the effective store-path validation limits (runtime wires
    /// the validated `[cache.limits]` values explicitly).
    pub fn with_limits(mut self, limits: StorePathLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Effective validation limits used for manifest streams.
    pub fn limits(&self) -> &StorePathLimits {
        &self.limits
    }

    fn source(candidate: &CachePeerCandidate) -> StorePathSource {
        StorePathSource {
            node_id: candidate.node_id,
            ticket: candidate.endpoint.clone(),
        }
    }

    async fn fetch_manifest_inner(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
        deriver: Option<&str>,
    ) -> Result<CachePeerManifestData, NodError> {
        let source = Self::source(candidate);
        let request_id = uuid::Uuid::new_v4().to_string();
        let request = StorePathManifestRequest {
            request_id: request_id.clone(),
            scope: StorePathScope::Cache {
                namespace: namespace.clone(),
            },
            store_path: store_path.to_string(),
            expected_nar_hash: None,
            closure_binding: None,
            deriver_hint: deriver.map(ToOwned::to_owned),
        };
        let limits = self.limits.clone();
        let mut stream = self
            .shared
            .open_manifest_stream(&source, &request, &limits)
            .await
            .map_err(map_store_error)?;
        let header = stream.header().clone();
        let result: Result<CachePeerManifestData, NodError> = async {
            if header.request_id != request.request_id
                || header.scope != request.scope
                || header.store_path != request.store_path
            {
                return Err(NodError::artifact(
                    "cache.peer.invalid",
                    "manifest header does not match request",
                ));
            }
            let mut collector =
                ManifestChunkCollector::new(header.clone(), &limits).map_err(map_store_error)?;
            loop {
                let Some(page) = stream.next_page().await.map_err(map_store_error)? else {
                    return Err(NodError::artifact(
                        "cache.peer.invalid",
                        "manifest descriptor stream ended before complete page",
                    ));
                };
                collector.push_page(&page).map_err(map_store_error)?;
                if page.complete {
                    break;
                }
            }
            let manifest = collector.finish().map_err(map_store_error)?;
            let manifest_hash = manifest.manifest_hash().map_err(map_store_error)?;
            if manifest_hash != header.manifest_hash {
                return Err(NodError::artifact(
                    "cache.peer.invalid",
                    "manifest hash does not match streamed header",
                ));
            }
            let tier = header.tier.unwrap_or(candidate.tier);
            Ok(CachePeerManifestData {
                request_id: header.request_id.clone(),
                namespace: namespace.clone(),
                store_path: manifest.store_path.clone(),
                manifest,
                manifest_hash,
                tier,
            })
        }
        .await;
        let _ = stream.close().await;
        result
    }
}

#[async_trait]
impl CachePeerClientPort for IrohStorePathCacheClient {
    async fn fetch_manifest(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<CachePeerManifestData, NodError> {
        self.fetch_manifest_with_hint(candidate, namespace, store_path, None)
            .await
    }

    async fn fetch_manifest_with_hint(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
        deriver: Option<&str>,
    ) -> Result<CachePeerManifestData, NodError> {
        tokio::time::timeout(
            self.timeout,
            self.fetch_manifest_inner(candidate, namespace, store_path, deriver),
        )
        .await
        .map_err(|_| NodError::timeout("cache peer manifest request timed out"))?
    }

    async fn open_chunk_stream(
        &self,
        candidate: &CachePeerCandidate,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let source = Self::source(candidate);
        let scope = StorePathScope::Cache {
            namespace: query.namespace.clone(),
        };
        let request = StorePathChunkRequest {
            request_id: query.request_id.clone(),
            scope: scope.clone(),
            store_path: query.store_path.clone(),
            manifest_hash: query.manifest_hash,
            chunks: query.chunks.clone(),
        };
        let stream = tokio::time::timeout(
            self.timeout,
            self.shared.open_chunk_stream(&source, &request),
        )
        .await
        .map_err(|_| NodError::timeout("cache peer chunk stream request timed out"))?
        .map_err(map_store_error)?;
        Ok(Box::new(SharedCachePeerChunkStream {
            stream,
            scope,
            timeout: self.timeout,
            done: false,
            closed: false,
        }) as Box<dyn CachePeerChunkStream>)
    }
}

fn map_store_error(error: StorePathError) -> NodError {
    match error {
        StorePathError::Denied(detail) => NodError::unauthorized(detail),
        StorePathError::Timeout(detail) => NodError::timeout(detail),
        StorePathError::Busy(detail) => NodError::busy(detail),
        StorePathError::RateLimited(detail) => NodError::rate_limited(detail, Some(1)),
        StorePathError::Unavailable(detail) | StorePathError::UnavailableFeature(detail) => {
            NodError::artifact("cache.peer.unavailable", detail)
        }
        StorePathError::Protocol(detail) => NodError::artifact("cache.peer.invalid", detail),
        other => cache_error_from_store_path(other).into(),
    }
}

struct SharedCachePeerChunkStream {
    stream: Box<dyn StorePathChunkStream>,
    scope: StorePathScope,
    timeout: Duration,
    done: bool,
    closed: bool,
}

#[async_trait]
impl CachePeerChunkStream for SharedCachePeerChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        if self.done || self.closed {
            return Ok(None);
        }
        let next = tokio::time::timeout(self.timeout, self.stream.next_chunk())
            .await
            .map_err(|_| NodError::timeout("cache peer chunk receive timed out"))?;
        match next {
            Ok(Some(chunk)) => Ok(Some(CachePeerChunkData {
                request_id: chunk.request_id,
                namespace: match (&chunk.scope, &self.scope) {
                    (StorePathScope::Cache { namespace }, _) => namespace.clone(),
                    _ => {
                        self.done = true;
                        return Err(NodError::transport(
                            "transport.protocol",
                            "cache peer chunk response scope mismatch",
                        ));
                    }
                },
                store_path: chunk.store_path,
                manifest_hash: chunk.manifest_hash,
                chunk_index: chunk.chunk_index,
                content_hash: chunk.content_hash,
                raw_len: chunk.raw_len,
                data: chunk.data,
            })),
            Ok(None) => {
                self.done = true;
                Ok(None)
            }
            Err(error) => {
                self.done = true;
                Err(map_store_error(error))
            }
        }
    }

    async fn close(&mut self) -> Result<(), NodError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.stream.close().await.map_err(map_store_error)
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.stream.bandwidth_limit_bytes_per_sec()
    }
}

/// Keep `StorePathChunkData`/`StorePathManifest` referenced for type
/// documentation and future direct adapters.
#[allow(dead_code)]
fn _shared_types(_: &StorePathChunkData, _: &StorePathManifest) {}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::artifact::ArtifactHash;
    use nod_domain::store_path::StorePathManifestHeader;

    #[test]
    fn configured_cache_limits_drive_manifest_collector_bounds() {
        let mut config = NodeConfig::default();
        config.cache.limits.max_manifest_bytes = 512;
        config.cache.limits.max_chunks = 4;
        let limits = cache_peer_store_path_limits(&config).unwrap();
        assert_eq!(limits.max_manifest_bytes, 512);
        assert_eq!(limits.max_chunks, 4);
        assert_eq!(limits.effective_max_chunks(), 4);

        let header = StorePathManifestHeader {
            request_id: "req".into(),
            scope: StorePathScope::Core,
            version: 1,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            nar_hash: nod_domain::store_path::NixSha256::of_bytes(b"nar"),
            nar_size: 1,
            chunking: "fastcdc-v1:64/128/512".into(),
            references: Vec::new(),
            deriver: None,
            ca: None,
            sigs: Vec::new(),
            provenance: Default::default(),
            serving_node_id: NodeKeypair::from_secret_bytes([1; 32]).node_id(),
            created_at: nod_domain::time::from_unix_secs(1),
            manifest_hash: ArtifactHash::of_bytes(b"hash"),
            signature: None,
            chunk_count: 5,
            tier: None,
        };
        let err = ManifestChunkCollector::new(header, &limits).unwrap_err();
        assert_eq!(err.code(), "store.limit");
    }
}
