//! Core-scope serving implementation: published root registry, signed closure
//! pages, streamed signed path manifests and verified chunk streams with
//! GC-root leases, temp cleanup, authorization/rate/concurrency limits and a
//! bounded manifest cache with stale detection.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use async_trait::async_trait;
use nod_domain::artifact::ArtifactHash;
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::ports::events::EventSink;
use nod_domain::ports::store_path::{
    StorePathChunkStream, StorePathGcLeasePort, StorePathManifestStream, StorePathServePort,
};
use nod_domain::store_path::{
    manifest_metadata_matches, ChunkingSpec, StoreClosureBinding, StoreClosureEntry,
    StoreClosurePage, StoreClosurePageRequest, StorePathChunkData, StorePathChunkRequest,
    StorePathError, StorePathGcLease, StorePathManifest, StorePathManifestChunkPage,
    StorePathManifestHeader, StorePathManifestRequest, StorePathProvenance, StorePathScope,
    StorePathValidity,
};
use nod_domain::time::from_unix_secs;

use super::{metadata_cache_key, ExportKey, ServeGuard, SharedExport, StoreDistributionService};

const DETERMINISTIC_SERVED_MANIFEST_TIMESTAMP_SECS: u64 = 0;

async fn cleanup_shared_export(export: &Arc<SharedExport>) {
    if Arc::strong_count(export) == 1 {
        export.cleanup().await;
    }
}

impl StoreDistributionService {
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
        self.purge_expired_publications().await;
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

    /// Returns a shared exported NAR temp file for `(path, nar_hash, nar_size)`
    /// or exports it once while concurrent requests wait on the same key.
    async fn shared_export(
        &self,
        path: &str,
        metadata: &nod_domain::store_path::StorePathMetadata,
    ) -> Result<Arc<SharedExport>, StorePathError> {
        let key: ExportKey = (path.to_string(), metadata.nar_hash, metadata.nar_size);
        if let Some(existing) = self
            .export_active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .and_then(std::sync::Weak::upgrade)
        {
            return Ok(existing);
        }
        let lock = {
            let mut locks = self
                .export_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if locks.len() > 1024 {
                locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            }
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        if let Some(existing) = self
            .export_active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .and_then(std::sync::Weak::upgrade)
        {
            return Ok(existing);
        }
        self.preflight_disk(0, metadata.nar_size).await?;
        let temp = self.ports.staging.create_temp_path("serve-export").await?;
        let exported = match self
            .ports
            .nix
            .export_nar(path, &temp, &self.options.limits.paths)
            .await
        {
            Ok(exported) => exported,
            Err(error) => {
                let _ = self.ports.staging.remove_temp_path(&temp).await;
                return Err(error);
            }
        };
        if exported.nar_hash != metadata.nar_hash || exported.nar_size != metadata.nar_size {
            let _ = self.ports.staging.remove_temp_path(&temp).await;
            return Err(StorePathError::ManifestStale(format!(
                "exported NAR hash/size {} / {} differs from local metadata {} / {}",
                exported.nar_hash, exported.nar_size, metadata.nar_hash, metadata.nar_size
            )));
        }
        let shared = Arc::new(SharedExport::new(
            temp,
            self.ports.staging.clone(),
            self.export_active.clone(),
            key.clone(),
        ));
        self.export_active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, Arc::downgrade(&shared));
        Ok(shared)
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
    export: Option<Arc<SharedExport>>,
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
        if let Some(export) = self.export.take() {
            if Arc::strong_count(&export) == 1 {
                export.cleanup().await;
            }
        }
        if let Some(lease) = self.lease.take() {
            let _ = self.gc_leases.release_lease(&lease).await;
        }
        if let Some(guard) = self.guard.take() {
            drop(guard);
        }
        Ok(())
    }
}

impl Drop for CoreManifestStream {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let gc_leases = self.gc_leases.clone();
                handle.spawn(async move {
                    let _ = gc_leases.release_lease(&lease).await;
                });
            }
        }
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
    export: Option<Arc<SharedExport>>,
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
        if let Some(export) = self.export.take() {
            if Arc::strong_count(&export) == 1 {
                export.cleanup().await;
            }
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
        // Dropping the last SharedExport handle spawns temp-file cleanup.
        self.export.take();
        if let Some(lease) = self.lease.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let gc_leases = self.gc_leases.clone();
                handle.spawn(async move {
                    let _ = gc_leases.release_lease(&lease).await;
                });
            }
        }
        self.permit.take();
        if let Some(guard) = self.guard.take() {
            drop(guard);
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
        // Serve pages from the precomputed publication membership snapshot
        // with bounded work; no full closure rescan per page request. Confirm
        // the published root is still locally valid so collected/changed
        // closures fail closed.
        let (root_entry, page_entries) =
            self.membership_page(&request.root, request.offset, page_size)?;
        self.validate_membership_pair(&request.root, &root_entry, &root_entry)
            .await?;
        let end = request
            .offset
            .checked_add(page_entries.len() as u64)
            .ok_or_else(|| StorePathError::Limit("closure page offset overflow".into()))?;
        if page_entries.is_empty() && request.offset < published.path_count {
            return Err(StorePathError::Closure(
                "closure page produced no entries".into(),
            ));
        }
        // Derive total paths from the bounded membership snapshot, which was
        // verified at publication/reload and matches published.path_count.
        let total_paths = published.path_count;
        let complete = end >= total_paths;
        let mut page = StoreClosurePage {
            version: nod_domain::store_path::STORE_CLOSURE_VERSION,
            request_id: request.request_id,
            root: request.root,
            closure_digest: published.closure_digest,
            page_index: request.offset / page_size.max(1) as u64,
            offset: request.offset,
            total_paths,
            entries: page_entries,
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
            let mut export = None;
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
                    let permit = self.try_acquire_export_permit()?;
                    let shared = self.shared_export(&request.store_path, &metadata).await?;
                    let manifest_result = self
                        .resolve_manifest_from_export(&metadata, &shared.path)
                        .await;
                    drop(permit);
                    match manifest_result {
                        Ok(manifest) => {
                            export = Some(shared);
                            manifest
                        }
                        Err(error) => {
                            cleanup_shared_export(&shared).await;
                            return Err(error);
                        }
                    }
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
                export,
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
            let shared = self.shared_export(&request.store_path, &metadata).await?;
            let manifest = match self
                .resolve_manifest_from_export(&metadata, &shared.path)
                .await
            {
                Ok(manifest) => manifest,
                Err(error) => {
                    cleanup_shared_export(&shared).await;
                    return Err(error);
                }
            };
            let manifest_hash = match manifest.manifest_hash() {
                Ok(hash) => hash,
                Err(error) => {
                    cleanup_shared_export(&shared).await;
                    return Err(error);
                }
            };
            if manifest_hash != request.manifest_hash {
                cleanup_shared_export(&shared).await;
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
                        cleanup_shared_export(&shared).await;
                        return Err(StorePathError::Chunk(
                            "requested chunk index is out of range".into(),
                        ));
                    }
                }
                indices
            };
            let file = match File::open(&shared.path) {
                Ok(file) => file,
                Err(error) => {
                    cleanup_shared_export(&shared).await;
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
                export: Some(shared),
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
