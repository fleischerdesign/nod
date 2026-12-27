//! Core-scope serving implementation: published root registry, signed closure
//! pages, streamed signed path manifests and verified chunk streams with
//! GC-root leases, temp cleanup, authorization/rate/concurrency limits and a
//! bounded manifest cache with stale detection.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use nod_domain::artifact::ArtifactHash;
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::ports::events::EventSink;
use nod_domain::ports::store_path::{
    StorePathChunkStream, StorePathGcLeasePort, StorePathManifestStream, StorePathServePort,
    StorePathStagingPort,
};
use nod_domain::store_path::{
    manifest_metadata_matches, ChunkingSpec, ClosureDigestAccumulator, StoreClosureBinding,
    StoreClosureEntry, StoreClosurePage, StoreClosurePageRequest, StorePathChunkData,
    StorePathChunkRequest, StorePathError, StorePathGcLease, StorePathManifest,
    StorePathManifestChunkPage, StorePathManifestHeader, StorePathManifestRequest,
    StorePathProvenance, StorePathScope, StorePathValidity,
};
use nod_domain::time::from_unix_secs;

use super::{metadata_cache_key, ServeGuard, StoreDistributionService};

const DETERMINISTIC_SERVED_MANIFEST_TIMESTAMP_SECS: u64 = 0;

pub(crate) struct LocalClosureScan {
    pub(crate) digest: ArtifactHash,
    pub(crate) path_count: u64,
    pub(crate) total_nar_bytes: u64,
    pub(crate) page_entries: Vec<StoreClosureEntry>,
}

impl StoreDistributionService {
    /// Scans the local closure under a temporary root GC lease, accumulating
    /// the deterministic digest/counts and optionally capturing a page slice.
    pub(crate) async fn scan_local_closure(
        &self,
        root: &str,
        page: Option<(u64, u64)>,
    ) -> Result<LocalClosureScan, StorePathError> {
        let lease = self.ports.gc_leases.register_export_lease(root).await?;
        let result = self.scan_local_closure_leased(root, page).await;
        let _ = self.ports.gc_leases.release_lease(&lease).await;
        result
    }

    async fn scan_local_closure_leased(
        &self,
        root: &str,
        page: Option<(u64, u64)>,
    ) -> Result<LocalClosureScan, StorePathError> {
        let limits = &self.options.limits.paths;
        let mut stream = self.ports.nix.query_closure(root, limits).await?;
        let mut accumulator = ClosureDigestAccumulator::new(root, limits)?;
        let mut path_count = 0u64;
        let mut total_nar_bytes = 0u64;
        let mut root_seen = false;
        let mut page_entries = Vec::new();
        let result: Result<(), StorePathError> = async {
            while let Some(batch) = stream.next_batch(256).await? {
                for entry in batch {
                    let index = path_count;
                    path_count = path_count.saturating_add(1);
                    if path_count > limits.max_closure_paths as u64 {
                        return Err(StorePathError::Limit(format!(
                            "local closure exceeds {} paths",
                            limits.max_closure_paths
                        )));
                    }
                    total_nar_bytes =
                        total_nar_bytes.checked_add(entry.nar_size).ok_or_else(|| {
                            StorePathError::Limit("closure total NAR bytes overflow".into())
                        })?;
                    if entry.path == root {
                        root_seen = true;
                    }
                    if let Some((offset, limit)) = page {
                        if index >= offset && index < offset.saturating_add(limit) {
                            page_entries.push(entry.clone());
                        }
                    }
                    accumulator.push_entry(&entry)?;
                }
            }
            Ok(())
        }
        .await;
        let _ = stream.close().await;
        result?;
        if !root_seen {
            return Err(StorePathError::Closure(format!(
                "root `{root}` is missing from local closure"
            )));
        }
        let digest = accumulator.finish()?;
        Ok(LocalClosureScan {
            digest,
            path_count,
            total_nar_bytes,
            page_entries,
        })
    }

    async fn validate_membership_entry(
        &self,
        root: &str,
        entry: &StoreClosureEntry,
    ) -> Result<(), StorePathError> {
        match self.ports.nix.path_validity(&entry.path, entry).await? {
            StorePathValidity::Valid => Ok(()),
            StorePathValidity::Missing
            | StorePathValidity::Invalid
            | StorePathValidity::Conflict => {
                self.invalidate_membership(root);
                Err(StorePathError::ClosureStale(format!(
                    "published closure root `{root}` changed or a path was collected"
                )))
            }
        }
    }

    async fn validate_membership_pair(
        &self,
        root: &str,
        root_entry: &StoreClosureEntry,
        entry: &StoreClosureEntry,
    ) -> Result<(), StorePathError> {
        self.validate_membership_entry(root, root_entry).await?;
        if entry.path != root_entry.path {
            self.validate_membership_entry(root, entry).await?;
        }
        Ok(())
    }

    /// Verifies that `path` belongs to a published core closure using the
    /// membership index derived at publication/reload (never a full closure
    /// query per request), then confirms local DB validity of the root/path.
    async fn ensure_published_membership(
        &self,
        path: &str,
        binding: Option<&StoreClosureBinding>,
    ) -> Result<nod_domain::store_path::PublishedRoot, StorePathError> {
        if let Some(binding) = binding {
            let published = self.load_published_entry(&binding.root).await?;
            if published.closure_digest != binding.closure_digest {
                return Err(StorePathError::ClosureStale(
                    "closure binding digest does not match published root".into(),
                ));
            }
            let (root_entry, entry) =
                self.membership_entry(&binding.root, path)?.ok_or_else(|| {
                    StorePathError::ClosureStale(
                        "published root membership index is unavailable; republish or reload"
                            .into(),
                    )
                })?;
            let entry = entry.ok_or_else(|| {
                StorePathError::Denied("requested path is not in the published closure".into())
            })?;
            self.validate_membership_pair(&binding.root, &root_entry, &entry)
                .await?;
            return Ok(published);
        }
        let (candidates, missing_membership) = self.membership_candidates(path);
        if candidates.is_empty() {
            if missing_membership {
                return Err(StorePathError::ClosureStale(
                    "published root membership index is unavailable; republish or reload".into(),
                ));
            }
            if self.published_roots().is_empty() {
                return Err(StorePathError::Denied(
                    "no closures are published for serving".into(),
                ));
            }
            return Err(StorePathError::Denied(
                "requested path is not part of a published closure".into(),
            ));
        }
        for candidate in candidates {
            if self
                .validate_membership_pair(
                    &candidate.published.root,
                    &candidate.root_entry,
                    &candidate.entry,
                )
                .await
                .is_ok()
            {
                return Ok(candidate.published);
            }
        }
        Err(StorePathError::ClosureStale(
            "published closure roots containing the path changed or were collected".into(),
        ))
    }

    fn manifest_header(
        &self,
        manifest: &StorePathManifest,
        request_id: &str,
        scope: StorePathScope,
    ) -> Result<StorePathManifestHeader, StorePathError> {
        Ok(StorePathManifestHeader {
            request_id: request_id.to_string(),
            scope,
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
            manifest_hash: manifest.manifest_hash()?,
            signature: manifest.signature,
            chunk_count: manifest.chunks.len() as u64,
            tier: None,
        })
    }

    /// Returns a signed manifest matching the current local metadata, using a
    /// bounded cache when valid and building/signing it from `nar_path` on a
    /// cache miss.
    async fn resolve_manifest_from_export(
        &self,
        metadata: &nod_domain::store_path::StorePathMetadata,
        nar_path: &std::path::Path,
    ) -> Result<StorePathManifest, StorePathError> {
        let limits = &self.options.limits.paths;
        let key = metadata_cache_key(metadata)?;
        if let Some(cached) = self
            .manifest_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
        {
            if cached.serving_node_id == self.options.node_id
                && manifest_metadata_matches(&cached, metadata).is_ok()
                && cached.validate(limits).is_ok()
                && cached.signature.is_some()
                && cached.verify_signature().is_ok()
            {
                return Ok(cached);
            }
            self.manifest_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .invalidate(&key);
        }
        let chunking = ChunkingSpec::default();
        let chunks = self
            .ports
            .nix
            .chunk_nar_file(nar_path, &chunking, limits)
            .await?;
        let signer = self.signer()?;
        let mut manifest = StorePathManifest::from_metadata(
            metadata,
            chunking,
            chunks,
            StorePathProvenance::default(),
            self.options.node_id,
            from_unix_secs(DETERMINISTIC_SERVED_MANIFEST_TIMESTAMP_SECS),
        );
        manifest.sign(&signer)?;
        manifest.validate(limits)?;
        self.manifest_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, manifest.clone());
        Ok(manifest)
    }

    /// Fetches metadata for a path and checks an expected NAR hash.
    async fn fetch_served_metadata(
        &self,
        path: &str,
        expected_nar_hash: Option<nod_domain::store_path::NixSha256>,
    ) -> Result<nod_domain::store_path::StorePathMetadata, StorePathError> {
        let metadata = self.ports.nix.query_path_metadata(path).await?;
        metadata.validate_with_limits(&self.options.limits.paths)?;
        if let Some(expected) = expected_nar_hash {
            if metadata.nar_hash != expected {
                return Err(StorePathError::ManifestStale(format!(
                    "local path NAR hash {} differs from expected {}",
                    metadata.nar_hash, expected
                )));
            }
        }
        Ok(metadata)
    }
}

struct CoreManifestStream {
    header: StorePathManifestHeader,
    manifest: StorePathManifest,
    page_size: usize,
    next_index: usize,
    completed_sent: bool,
    lease: Option<StorePathGcLease>,
    gc_leases: std::sync::Arc<dyn StorePathGcLeasePort>,
    guard: Option<ServeGuard>,
    closed: bool,
}

#[async_trait]
impl StorePathManifestStream for CoreManifestStream {
    fn header(&self) -> &StorePathManifestHeader {
        &self.header
    }

    async fn next_page(&mut self) -> Result<Option<StorePathManifestChunkPage>, StorePathError> {
        if self.closed || self.completed_sent {
            return Ok(None);
        }
        let total = self.manifest.chunks.len();
        let start = self.next_index;
        if start >= total {
            self.completed_sent = true;
            return Ok(None);
        }
        let end = (start + self.page_size).min(total);
        let chunks = self.manifest.chunks[start..end].to_vec();
        let complete = end == total;
        let page = StorePathManifestChunkPage {
            request_id: self.header.request_id.clone(),
            scope: self.header.scope.clone(),
            store_path: self.header.store_path.clone(),
            manifest_hash: self.header.manifest_hash,
            page_index: (start / self.page_size.max(1)) as u64,
            chunks,
            complete,
        };
        self.next_index = end;
        if complete {
            self.completed_sent = true;
        }
        Ok(Some(page))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        if let Some(lease) = self.lease.take() {
            let _ = self.gc_leases.release_lease(&lease).await;
        }
        if let Some(guard) = self.guard.take() {
            drop(guard);
        }
        Ok(())
    }
}

struct CoreChunkStream {
    manifest: StorePathManifest,
    request_id: String,
    scope: StorePathScope,
    store_path: String,
    manifest_hash: ArtifactHash,
    indices: Vec<u32>,
    position: usize,
    file: Option<File>,
    temp_path: Option<PathBuf>,
    staging: std::sync::Arc<dyn StorePathStagingPort>,
    lease: Option<StorePathGcLease>,
    gc_leases: std::sync::Arc<dyn StorePathGcLeasePort>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    guard: Option<ServeGuard>,
    chunks_sent: u32,
    bytes_sent: u64,
    closed: bool,
    events: Option<Arc<dyn EventSink>>,
    store_path_hash: String,
}

#[async_trait]
impl StorePathChunkStream for CoreChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<StorePathChunkData>, StorePathError> {
        if self.closed || self.position >= self.indices.len() {
            return Ok(None);
        }
        let index = self.indices[self.position];
        let descriptor = self
            .manifest
            .chunks
            .get(index as usize)
            .cloned()
            .ok_or_else(|| StorePathError::Chunk("chunk index out of manifest bounds".into()))?;
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| StorePathError::Chunk("chunk export file is closed".into()))?;
        let mut data = vec![0u8; descriptor.raw_len as usize];
        file.seek(SeekFrom::Start(descriptor.offset))
            .map_err(|error| StorePathError::Io(format!("cannot seek export file: {error}")))?;
        file.read_exact(&mut data)
            .map_err(|error| StorePathError::Io(format!("cannot read exported chunk: {error}")))?;
        if data.len() as u64 != descriptor.raw_len {
            if let Some(guard) = &self.guard {
                guard.record_failure();
            }
            return Err(StorePathError::HashMismatch {
                expected: format!("{} bytes", descriptor.raw_len),
                actual: format!("{} bytes", data.len()),
            });
        }
        let actual = ArtifactHash::of_bytes(&data);
        if actual != descriptor.content_hash {
            if let Some(guard) = &self.guard {
                guard.record_failure();
            }
            return Err(StorePathError::HashMismatch {
                expected: descriptor.content_hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        self.position += 1;
        self.chunks_sent = self.chunks_sent.saturating_add(1);
        self.bytes_sent = self.bytes_sent.saturating_add(descriptor.raw_len);
        Ok(Some(StorePathChunkData {
            request_id: self.request_id.clone(),
            scope: self.scope.clone(),
            store_path: self.store_path.clone(),
            manifest_hash: self.manifest_hash,
            chunk_index: index,
            content_hash: descriptor.content_hash,
            raw_len: descriptor.raw_len,
            data,
        }))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.file = None;
        if let Some(path) = self.temp_path.take() {
            let _ = self.staging.remove_temp_path(&path).await;
        }
        if let Some(lease) = self.lease.take() {
            let _ = self.gc_leases.release_lease(&lease).await;
        }
        if let Some(guard) = self.guard.take() {
            guard.record_bytes(self.bytes_sent);
            drop(guard);
        }
        self.permit = None;
        if self.chunks_sent > 0 {
            if let Some(events) = &self.events {
                events.emit(Event::StorePathServed {
                    scope: "core".into(),
                    store_path_hash: Some(self.store_path_hash.clone()),
                    chunks: u64::from(self.chunks_sent),
                    bytes: self.bytes_sent,
                });
            }
        }
        Ok(())
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.guard
            .as_ref()
            .map(ServeGuard::bandwidth_limit)
            .unwrap_or(0)
    }
}

impl Drop for CoreChunkStream {
    fn drop(&mut self) {
        if let Some(path) = self.temp_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[async_trait]
impl StorePathServePort for StoreDistributionService {
    async fn closure_page(
        &self,
        peer: NodeId,
        request: StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError> {
        let guard = self.authorize_peer(peer)?;
        request.validate(&self.options.limits.paths)?;
        let published = self.load_published_entry(&request.root).await?;
        if let Some(expected) = &request.closure_digest {
            if expected != &published.closure_digest {
                return Err(StorePathError::ClosureStale(
                    "requested closure digest does not match published root".into(),
                ));
            }
        }
        let max_entries = self.options.limits.paths.max_closure_page_entries;
        let page_size = request
            .limit
            .map(usize::from)
            .unwrap_or(max_entries)
            .clamp(1, max_entries);
        if request.offset >= published.path_count {
            return Err(StorePathError::Closure(format!(
                "closure page offset {} is outside published closure",
                request.offset
            )));
        }
        let scan = match self
            .scan_local_closure(&request.root, Some((request.offset, page_size as u64)))
            .await
        {
            Ok(scan) => scan,
            Err(StorePathError::NotFound(detail)) => return Err(StorePathError::NotFound(detail)),
            Err(error) => return Err(error),
        };
        if scan.digest != published.closure_digest
            || scan.path_count != published.path_count
            || scan.total_nar_bytes != published.total_nar_bytes
        {
            self.invalidate_membership(&request.root);
            return Err(StorePathError::ClosureStale(
                "published closure content changed or was collected".into(),
            ));
        }
        let end = request
            .offset
            .checked_add(scan.page_entries.len() as u64)
            .ok_or_else(|| StorePathError::Limit("closure page offset overflow".into()))?;
        if scan.page_entries.is_empty() && request.offset < scan.path_count {
            return Err(StorePathError::Closure(
                "closure page produced no entries".into(),
            ));
        }
        let complete = end >= scan.path_count;
        let mut page = StoreClosurePage {
            version: nod_domain::store_path::STORE_CLOSURE_VERSION,
            request_id: request.request_id,
            root: request.root,
            closure_digest: scan.digest,
            page_index: request.offset / page_size.max(1) as u64,
            offset: request.offset,
            total_paths: scan.path_count,
            entries: scan.page_entries,
            next_offset: (!complete).then_some(end),
            complete,
            serving_node_id: self.options.node_id,
            signature: None,
        };
        let signer = self.signer()?;
        page.sign(&signer)?;
        page.validate_structure(&self.options.limits.paths)?;
        guard.record_bytes(0);
        Ok(page)
    }

    async fn manifest_stream(
        &self,
        peer: NodeId,
        request: StorePathManifestRequest,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
        let guard = self.authorize_peer(peer)?;
        request.validate()?;
        if !matches!(request.scope, StorePathScope::Core) {
            return Err(StorePathError::Denied(
                "cache scope is not served by the core store-path service".into(),
            ));
        }
        let binding = request.closure_binding.clone().ok_or_else(|| {
            StorePathError::Invalid("core manifest request requires closure binding".into())
        })?;
        self.ensure_published_membership(&request.store_path, Some(&binding))
            .await?;
        let lease = self
            .ports
            .gc_leases
            .register_export_lease(&request.store_path)
            .await?;
        let result: Result<Box<dyn StorePathManifestStream>, StorePathError> = async {
            let metadata = self
                .fetch_served_metadata(&request.store_path, request.expected_nar_hash)
                .await?;
            let key = metadata_cache_key(&metadata)?;
            let cached = self
                .manifest_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&key);
            let manifest = match cached {
                Some(manifest)
                    if manifest.serving_node_id == self.options.node_id
                        && manifest_metadata_matches(&manifest, &metadata).is_ok()
                        && manifest.validate(&self.options.limits.paths).is_ok()
                        && manifest.verify_signature().is_ok() =>
                {
                    manifest
                }
                _ => {
                    self.preflight_disk(0, metadata.nar_size).await?;
                    let permit = self.try_acquire_export_permit()?;
                    let temp = self
                        .ports
                        .staging
                        .create_temp_path("serve-manifest")
                        .await?;
                    let export_result = self
                        .ports
                        .nix
                        .export_nar(&request.store_path, &temp, &self.options.limits.paths)
                        .await;
                    let manifest_result = match export_result {
                        Ok(exported)
                            if exported.nar_hash == metadata.nar_hash
                                && exported.nar_size == metadata.nar_size =>
                        {
                            self.resolve_manifest_from_export(&metadata, &temp).await
                        }
                        Ok(exported) => Err(StorePathError::ManifestStale(format!(
                            "exported NAR hash/size {} / {} differs from local metadata {} / {}",
                            exported.nar_hash,
                            exported.nar_size,
                            metadata.nar_hash,
                            metadata.nar_size
                        ))),
                        Err(error) => Err(error),
                    };
                    let _ = self.ports.staging.remove_temp_path(&temp).await;
                    drop(permit);
                    manifest_result?
                }
            };
            let header =
                self.manifest_header(&manifest, &request.request_id, request.scope.clone())?;
            let page_size = self.options.limits.paths.max_closure_page_entries;
            Ok(Box::new(CoreManifestStream {
                header,
                manifest,
                page_size,
                next_index: 0,
                completed_sent: false,
                lease: Some(lease.clone()),
                gc_leases: self.ports.gc_leases.clone(),
                guard: Some(guard),
                closed: false,
            }) as Box<dyn StorePathManifestStream>)
        }
        .await;
        if result.is_err() {
            let _ = self.ports.gc_leases.release_lease(&lease).await;
        }
        result
    }

    async fn chunks(
        &self,
        peer: NodeId,
        request: StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
        let guard = self.authorize_peer(peer)?;
        request.validate(&self.options.limits.paths)?;
        if !matches!(request.scope, StorePathScope::Core) {
            return Err(StorePathError::Denied(
                "cache scope is not served by the core store-path service".into(),
            ));
        }
        self.ensure_published_membership(&request.store_path, None)
            .await?;
        let permit = self.try_acquire_export_permit()?;
        let lease = self
            .ports
            .gc_leases
            .register_export_lease(&request.store_path)
            .await?;
        let result: Result<Box<dyn StorePathChunkStream>, StorePathError> = async {
            let metadata = self
                .ports
                .nix
                .query_path_metadata(&request.store_path)
                .await?;
            metadata.validate_with_limits(&self.options.limits.paths)?;
            self.preflight_disk(0, metadata.nar_size).await?;
            let temp = self.ports.staging.create_temp_path("serve-chunks").await?;
            let cleanup = |path: &PathBuf| {
                let staging = self.ports.staging.clone();
                let path = path.clone();
                async move {
                    let _ = staging.remove_temp_path(&path).await;
                }
            };
            let exported = match self
                .ports
                .nix
                .export_nar(&request.store_path, &temp, &self.options.limits.paths)
                .await
            {
                Ok(exported) => exported,
                Err(error) => {
                    cleanup(&temp).await;
                    return Err(error);
                }
            };
            if exported.nar_hash != metadata.nar_hash || exported.nar_size != metadata.nar_size {
                cleanup(&temp).await;
                return Err(StorePathError::ManifestStale(
                    "exported NAR metadata changed during chunk stream setup".into(),
                ));
            }
            let manifest = match self.resolve_manifest_from_export(&metadata, &temp).await {
                Ok(manifest) => manifest,
                Err(error) => {
                    cleanup(&temp).await;
                    return Err(error);
                }
            };
            let manifest_hash = match manifest.manifest_hash() {
                Ok(hash) => hash,
                Err(error) => {
                    cleanup(&temp).await;
                    return Err(error);
                }
            };
            if manifest_hash != request.manifest_hash {
                cleanup(&temp).await;
                // Invalidate stale cache entry for this metadata if present.
                if let Ok(key) = metadata_cache_key(&metadata) {
                    self.manifest_cache
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .invalidate(&key);
                }
                return Err(StorePathError::ManifestStale(
                    "requested manifest_hash does not match current path manifest".into(),
                ));
            }
            let indices: Vec<u32> = if request.chunks.is_empty() {
                (0..manifest.chunks.len() as u32).collect()
            } else {
                let mut indices = request.chunks.clone();
                indices.sort_unstable();
                for index in &indices {
                    if *index as usize >= manifest.chunks.len() {
                        cleanup(&temp).await;
                        return Err(StorePathError::Chunk(
                            "requested chunk index is out of range".into(),
                        ));
                    }
                }
                indices
            };
            let file = match File::open(&temp) {
                Ok(file) => file,
                Err(error) => {
                    cleanup(&temp).await;
                    return Err(StorePathError::Io(format!(
                        "cannot open served export file: {error}"
                    )));
                }
            };
            let store_path_hash =
                nod_domain::store_path::path_hash_key(&request.store_path).unwrap_or_default();
            Ok(Box::new(CoreChunkStream {
                manifest,
                request_id: request.request_id,
                scope: request.scope,
                store_path: request.store_path,
                manifest_hash: request.manifest_hash,
                indices,
                position: 0,
                file: Some(file),
                temp_path: Some(temp),
                staging: self.ports.staging.clone(),
                lease: Some(lease.clone()),
                gc_leases: self.ports.gc_leases.clone(),
                permit: Some(permit),
                guard: Some(guard),
                chunks_sent: 0,
                bytes_sent: 0,
                closed: false,
                events: self.events.clone(),
                store_path_hash,
            }) as Box<dyn StorePathChunkStream>)
        }
        .await;
        if result.is_err() {
            let _ = self.ports.gc_leases.release_lease(&lease).await;
        }
        result
    }
}
