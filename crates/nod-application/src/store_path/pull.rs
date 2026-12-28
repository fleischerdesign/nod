//! Client-side delta closure pull: signed closure page streaming/verification,
//! local store delta planning, disk/staging preflight, per-path manifest and
//! chunk fetch with source fallback/quarantine/resume, staging assembly,
//! single-path Nix import with preserved metadata, final closure verification,
//! GC-root registration, idempotency journal and reports.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::join_all;

use nod_domain::artifact::ArtifactHash;
use nod_domain::idempotency::{JournalError, JournalOutcome, JournalState, OperationJournal};
use nod_domain::identity::NodeId;
use nod_domain::ports::store_path::{
    StorePathChunkStream, StorePathScratchFile, StorePathScratchPort, StorePathSourcePort,
    StorePathStagingPort,
};
use nod_domain::store_path::{
    path_hash_key, validate_nix_store_path, ClosurePageValidator, StoreClosureBinding,
    StoreClosureEntry, StoreClosurePage, StoreClosurePageRequest, StoreClosurePullRequest,
    StorePathCancellation, StorePathChunkRequest, StorePathError, StorePathGcLease,
    StorePathGcLeaseEntry, StorePathLeaseKind, StorePathLimits, StorePathManifest,
    StorePathManifestRequest, StorePathProgress, StorePathProgressCallback, StorePathScope,
    StorePathSource, StorePathStageLease, StorePathValidity, StorePullReport, StoreTrustPolicy,
};
use nod_domain::time::now;

use super::fetch_plan::{chunk_batches, ordered_sources, staging_overhead};
use super::plan::{ClosurePlan, ClosureSpool, ClosureSpoolWriter};
use super::verify::{fetch_verified_manifest, verify_local_closure_spool, VerifiedManifest};
use super::StoreDistributionService;

struct PullJournalKey {
    operation_id: String,
}

enum PullBegin {
    Proceed(Option<PullJournalKey>),
    Replay(StorePullReport),
}

pub(crate) struct VerifiedClosure {
    pub(crate) spool: Arc<ClosureSpool>,
    pub(crate) digest: ArtifactHash,
    pub(crate) source_node_id: NodeId,
}

struct PullCounters {
    paths_total: u64,
    paths_missing: u64,
    paths_imported: u64,
    paths_already_present: u64,
    bytes_missing: u64,
    bytes_downloaded: u64,
    chunks_downloaded: u64,
    chunks_reused: u64,
    source_node_id: Option<NodeId>,
    gc_root: Option<String>,
}

struct PathOutcome {
    imported: bool,
    already_present: bool,
    bytes_downloaded: u64,
    chunks_downloaded: u64,
    chunks_reused: u64,
    source_node_id: NodeId,
    import_lease: Option<StorePathGcLease>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EncodedLeaseEntry {
    store_path: String,
    root_link: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EncodedLease {
    lease_id: String,
    export: bool,
    entries: Vec<EncodedLeaseEntry>,
}

/// Disk-backed log of temporary per-path import GC-root leases. Keeping the
/// log on disk bounds pull memory while every imported path stays pinned
/// until final closure verification/root registration.
struct ImportLeaseLog {
    path: PathBuf,
    scratch: Arc<dyn StorePathScratchPort>,
    writer: Option<BufWriter<Box<dyn StorePathScratchFile>>>,
    count: u64,
    bytes: u64,
    max_bytes: u64,
}

impl ImportLeaseLog {
    fn create(
        path: PathBuf,
        max_bytes: u64,
        scratch: Arc<dyn StorePathScratchPort>,
    ) -> Result<Self, StorePathError> {
        let file = scratch.create(&path).map_err(|error| {
            StorePathError::Io(format!("cannot create import lease log: {error}"))
        })?;
        Ok(Self {
            path,
            scratch,
            writer: Some(BufWriter::new(file)),
            count: 0,
            bytes: 0,
            max_bytes,
        })
    }

    fn append(&mut self, lease: &StorePathGcLease) -> Result<(), StorePathError> {
        let encoded = EncodedLease {
            lease_id: lease.lease_id.clone(),
            export: matches!(lease.kind, StorePathLeaseKind::Export),
            entries: lease
                .entries
                .iter()
                .map(|entry| EncodedLeaseEntry {
                    store_path: entry.store_path.clone(),
                    root_link: entry.root_link.clone(),
                })
                .collect(),
        };
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| StorePathError::Io("import lease log is already closed".into()))?;
        let line = serde_json::to_vec(&encoded)
            .map_err(|error| StorePathError::Invalid(error.to_string()))?;
        let next_bytes = self
            .bytes
            .checked_add(line.len() as u64)
            .and_then(|bytes| bytes.checked_add(1))
            .ok_or_else(|| StorePathError::Limit("import lease log size overflow".into()))?;
        if next_bytes > self.max_bytes {
            return Err(StorePathError::Limit(format!(
                "import lease log metadata exceeds max_plan_metadata_bytes {}",
                self.max_bytes
            )));
        }
        writer
            .write_all(&line)
            .and_then(|_| writer.write_all(b"\n"))
            .map_err(|error| {
                StorePathError::Io(format!("cannot write import lease log: {error}"))
            })?;
        self.bytes = next_bytes;
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    async fn release_all(&mut self, gc: &dyn nod_domain::ports::store_path::StorePathGcLeasePort) {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
        }
        if self.count == 0 {
            return;
        }
        self.count = 0;
        let Ok(file) = self.scratch.open_read(&self.path) else {
            return;
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let Ok(encoded) = serde_json::from_str::<EncodedLease>(&line) else {
                        continue;
                    };
                    let lease = StorePathGcLease {
                        lease_id: encoded.lease_id,
                        kind: if encoded.export {
                            StorePathLeaseKind::Export
                        } else {
                            StorePathLeaseKind::Import
                        },
                        entries: encoded
                            .entries
                            .into_iter()
                            .map(|entry| StorePathGcLeaseEntry {
                                store_path: entry.store_path,
                                root_link: entry.root_link,
                            })
                            .collect(),
                    };
                    let _ = gc.release_lease(&lease).await;
                }
            }
        }
    }
}

impl Drop for ImportLeaseLog {
    fn drop(&mut self) {
        self.writer.take();
        let _ = self.scratch.remove_file(&self.path);
    }
}

fn normalize_io(error: StorePathError) -> StorePathError {
    if let StorePathError::Io(detail) = &error {
        let lower = detail.to_ascii_lowercase();
        if lower.contains("no space left") || lower.contains("enospc") {
            return StorePathError::DiskSpace {
                required: 0,
                available: 0,
            };
        }
    }
    error
}

fn emit_progress(progress: &Option<StorePathProgressCallback>, event: StorePathProgress) {
    if let Some(callback) = progress {
        callback(event);
    }
}

fn retryable_source_error(error: &StorePathError) -> bool {
    matches!(
        error,
        StorePathError::Timeout(_)
            | StorePathError::Busy(_)
            | StorePathError::Unavailable(_)
            | StorePathError::Protocol(_)
            | StorePathError::RateLimited(_)
    )
}

fn capacity_retryable(error: &StorePathError) -> bool {
    matches!(
        error,
        StorePathError::Busy(_) | StorePathError::RateLimited(_)
    )
}

fn retry_backoff(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(4);
    Duration::from_millis(100)
        .saturating_mul(1u32 << exponent)
        .min(Duration::from_secs(1))
}

async fn retry_delay(
    delay: Duration,
    cancellation: &StorePathCancellation,
) -> Result<(), StorePathError> {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    cancellation.check()
}

impl StoreDistributionService {
    /// Pulls and verifies one pinned store closure, importing only locally
    /// missing paths.
    pub async fn pull_closure(
        &self,
        request: StoreClosurePullRequest,
    ) -> Result<StorePullReport, StorePathError> {
        self.pull_closure_controlled(request, StorePathCancellation::new(), None)
            .await
    }

    /// Pulls with cooperative cancellation and progress callbacks.
    pub async fn pull_closure_controlled(
        &self,
        request: StoreClosurePullRequest,
        cancellation: StorePathCancellation,
        progress: Option<StorePathProgressCallback>,
    ) -> Result<StorePullReport, StorePathError> {
        request.validate(&self.options.limits.transfer)?;
        validate_nix_store_path(&request.root)?;
        let normalized_sources = request.normalized_sources();
        let digest = request.request_digest()?;
        let journal_key = match self.begin_pull(&request, digest).await? {
            PullBegin::Replay(report) => return Ok(report),
            PullBegin::Proceed(key) => key,
        };
        let result = self
            .pull_inner(&request, &normalized_sources, &cancellation, &progress)
            .await;
        self.finish_pull(&journal_key, &request, &result).await;
        result
    }

    async fn begin_pull(
        &self,
        request: &StoreClosurePullRequest,
        digest: ArtifactHash,
    ) -> Result<PullBegin, StorePathError> {
        let Some(key) = request.idempotency_key.as_deref() else {
            return Ok(PullBegin::Proceed(None));
        };
        let Some(journal) = &self.journal else {
            return Ok(PullBegin::Proceed(None));
        };
        let operation_id = format!(
            "store_pull:{}",
            ArtifactHash::of_bytes(format!("{key}\0{}", digest.to_hex()).as_bytes()).to_hex()
        );
        let _guard = self.journal_lock.lock().await;
        let mut loaded = journal.load().map_err(journal_io)?;
        let now_ts = now();
        let outcome = loaded
            .begin(&operation_id, key, None, "store.pull", now_ts)
            .map_err(journal_error)?;
        match outcome {
            JournalOutcome::Accepted(_) => {
                journal.save(&loaded).map_err(journal_io)?;
                self.active_ops
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(operation_id.clone());
                Ok(PullBegin::Proceed(Some(PullJournalKey { operation_id })))
            }
            JournalOutcome::InProgress(_) => {
                if self
                    .active_ops
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains(&operation_id)
                {
                    return Err(StorePathError::Busy(format!(
                        "store pull with idempotency key `{key}` is still in progress"
                    )));
                }
                // Stale in-progress record after crash: resumable under the
                // same key while staged chunks remain.
                self.active_ops
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(operation_id.clone());
                Ok(PullBegin::Proceed(Some(PullJournalKey { operation_id })))
            }
            JournalOutcome::Duplicate(record) => match record.state {
                JournalState::Completed => {
                    let Some(value) = record.result else {
                        return Err(StorePathError::Conflict(
                            "completed idempotent pull has no recorded result".into(),
                        ));
                    };
                    let mut report: StorePullReport =
                        serde_json::from_value(value).map_err(|error| {
                            StorePathError::Io(format!(
                                "cannot decode recorded pull result: {error}"
                            ))
                        })?;
                    report.idempotent_replay = true;
                    Ok(PullBegin::Replay(report))
                }
                JournalState::Cancelled => Err(StorePathError::Cancelled),
                // A transient failure must not poison automatic retries for
                // the retention window: reopen the failed record under the
                // same idempotency key and re-execute the pull (staging
                // resume/cleanup still applies to any partial progress).
                JournalState::Failed => {
                    loaded
                        .restart_failed(&operation_id, now_ts)
                        .map_err(journal_error)?;
                    journal.save(&loaded).map_err(journal_io)?;
                    self.active_ops
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(operation_id.clone());
                    Ok(PullBegin::Proceed(Some(PullJournalKey { operation_id })))
                }
                JournalState::InProgress => Err(StorePathError::Busy(format!(
                    "store pull with idempotency key `{key}` is still in progress"
                ))),
            },
        }
    }

    async fn finish_pull(
        &self,
        key: &Option<PullJournalKey>,
        request: &StoreClosurePullRequest,
        result: &Result<StorePullReport, StorePathError>,
    ) {
        let Some(key) = key else {
            return;
        };
        self.active_ops
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key.operation_id);
        let Some(journal) = &self.journal else {
            return;
        };
        let _guard = self.journal_lock.lock().await;
        let Ok(mut loaded) = journal.load() else {
            return;
        };
        let now_ts = now();
        let update = match result {
            Ok(report) => match serde_json::to_value(report) {
                Ok(value) => loaded
                    .complete(&key.operation_id, value, now_ts)
                    .map(|_| ()),
                Err(error) => Err(JournalError::InvalidInput(error.to_string())),
            },
            Err(StorePathError::Cancelled) => loaded
                .cancel(
                    &key.operation_id,
                    serde_json::json!({
                        "root": request.root,
                        "code": "store.cancelled"
                    }),
                    now_ts,
                )
                .map(|_| ()),
            Err(error) => loaded
                .fail(
                    &key.operation_id,
                    serde_json::json!({
                        "code": error.code(),
                        "detail": error.detail()
                    }),
                    now_ts,
                )
                .map(|_| ()),
        };
        if update.is_ok() {
            let _ = journal.save(&loaded);
        }
    }

    async fn pull_inner(
        &self,
        request: &StoreClosurePullRequest,
        sources: &[StorePathSource],
        cancellation: &StorePathCancellation,
        progress: &Option<StorePathProgressCallback>,
    ) -> Result<StorePullReport, StorePathError> {
        cancellation.check()?;
        emit_progress(
            progress,
            StorePathProgress::new(nod_domain::store_path::StorePathPhase::Discover),
        );
        let root = &request.root;
        let lock_timeout =
            Duration::from_secs(self.options.limits.transfer.request_timeout_secs.max(1));
        let root_lock = super::locks::lock_root(&*self.ports.locks, root, lock_timeout).await?;
        cancellation.check()?;

        // 0) Preflight both filesystems (including min_free_bytes) before
        // creating closure metadata or downloading anything.
        self.preflight_disk(0, 0).await?;
        // 1) Fetch and verify the signed closure graph into the disk spool.
        let verified = self
            .fetch_verified_closure(
                root,
                request.closure_digest,
                sources,
                cancellation,
                progress,
            )
            .await?;
        cancellation.check()?;
        let total_paths = verified.spool.count();

        // 2) Build the disk-backed local delta and dependency plan.
        emit_progress(
            progress,
            StorePathProgress {
                phase: nod_domain::store_path::StorePathPhase::Plan,
                paths_total: total_paths,
                ..StorePathProgress::new(nod_domain::store_path::StorePathPhase::Plan)
            },
        );
        let max_parallel_paths = self
            .options
            .limits
            .transfer
            .max_parallel_paths
            .max(1)
            .min(self.options.staging.max_concurrent_transfers.max(1) as usize)
            .max(1);
        let mut plan = ClosurePlan::build(
            Arc::clone(&verified.spool),
            &*self.ports.nix,
            max_parallel_paths,
            &self.options.limits.paths,
            &*self.ports.staging,
            self.options.staging.min_free_bytes,
            cancellation,
        )
        .await?;
        let stats = plan.stats().clone();
        let mut counters = PullCounters {
            paths_total: total_paths,
            paths_missing: stats.missing,
            paths_imported: 0,
            paths_already_present: stats.present,
            bytes_missing: stats.bytes_missing,
            bytes_downloaded: 0,
            chunks_downloaded: 0,
            chunks_reused: 0,
            source_node_id: Some(verified.source_node_id),
            gc_root: None,
        };
        let mut lease_log = ImportLeaseLog::create(
            verified.spool.derive_path("import-leases"),
            self.options.limits.paths.max_plan_metadata_bytes,
            self.ports.staging.scratch(),
        )
        .map_err(normalize_io)?;
        let result: Result<StorePullReport, StorePathError> = async {
            // 3) Disk/staging preflight on both filesystems before any
            // download or assembly, including configured min_free_bytes.
            if stats.missing > 0 {
                let overhead = staging_overhead(
                    &stats.largest_missing_sizes,
                    max_parallel_paths,
                );
                let staging_required = stats.bytes_missing.saturating_add(overhead);
                self.preflight_disk(stats.bytes_missing, staging_required)
                    .await?;
                let staging = self.ports.staging.stats().await?;
                if staging.effective_max_bytes > 0 {
                    let used = staging
                        .used_bytes
                        .saturating_add(staging.reserved_bytes)
                        .saturating_add(stats.bytes_missing);
                    if used > staging.effective_max_bytes {
                        return Err(StorePathError::StagingQuota(format!(
                            "staging quota would be exceeded: used {} + reserved {} + missing {} > {}",
                            staging.used_bytes,
                            staging.reserved_bytes,
                            stats.bytes_missing,
                            staging.effective_max_bytes
                        )));
                    }
                }
            }

            // 4) Schedule independent ready paths concurrently in
            // deterministic path order, bounded by max_parallel_paths.
            // Capacity errors (busy/rate-limited server concurrency caps)
            // requeue the affected path with bounded backoff instead of
            // failing the whole pull, while sibling paths in the batch are
            // allowed to finish and release serving capacity.
            let path_timeout =
                Duration::from_secs(self.options.limits.transfer.path_timeout_secs.max(1));
            let retry_attempts = self.options.limits.transfer.retry_attempts;
            let mut retry_queue: VecDeque<(u64, StoreClosureEntry, u32, Instant)> = VecDeque::new();
            while plan.remaining() > 0 {
                cancellation.check()?;
                let mut batch: Vec<(u64, StoreClosureEntry, u32, Instant)> = Vec::new();
                while batch.len() < max_parallel_paths {
                    let Some(retrying) = retry_queue.pop_front() else {
                        break;
                    };
                    batch.push(retrying);
                }
                if batch.len() < max_parallel_paths {
                    for (index, entry) in
                        plan.take_ready_batch(max_parallel_paths - batch.len())?
                    {
                        batch.push((index, entry, 0, Instant::now() + path_timeout));
                    }
                }
                if batch.is_empty() {
                    return Err(StorePathError::Closure(
                        "store-path scheduler stalled with missing paths remaining".into(),
                    ));
                }
                let tasks = batch.into_iter().map(|(index, entry, attempt, deadline)| {
                    let sources = sources.to_vec();
                    let cancellation = cancellation.clone();
                    let progress = progress.clone();
                    let entry_path = entry.path.clone();
                    async move {
                        if attempt > 0 {
                            if let Err(error) =
                                retry_delay(retry_backoff(attempt), &cancellation).await
                            {
                                return (index, entry, attempt, deadline, Err(error));
                            }
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let outcome = if remaining.is_zero() {
                            Err(StorePathError::Timeout(format!(
                                "path `{entry_path}` exceeded {}s",
                                path_timeout.as_secs()
                            )))
                        } else {
                            match tokio::time::timeout(
                                remaining,
                                self.process_missing_path(
                                    root,
                                    verified.digest,
                                    &entry,
                                    &sources,
                                    Some(verified.source_node_id),
                                    &cancellation,
                                    &progress,
                                ),
                            )
                            .await
                            {
                                Ok(result) => result,
                                Err(_) => Err(StorePathError::Timeout(format!(
                                    "path `{entry_path}` exceeded {}s",
                                    path_timeout.as_secs()
                                ))),
                            }
                        };
                        (index, entry, attempt, deadline, outcome)
                    }
                });
                let outcomes = join_all(tasks).await;
                let mut first_error: Option<StorePathError> = None;
                let mut cancelled = false;
                for (index, entry, attempt, deadline, outcome) in outcomes {
                    match outcome {
                        Ok(path_outcome) => {
                            if let Some(lease) = &path_outcome.import_lease {
                                lease_log.append(lease)?;
                            }
                            counters.source_node_id = Some(path_outcome.source_node_id);
                            counters.bytes_downloaded = counters
                                .bytes_downloaded
                                .saturating_add(path_outcome.bytes_downloaded);
                            counters.chunks_downloaded = counters
                                .chunks_downloaded
                                .saturating_add(path_outcome.chunks_downloaded);
                            counters.chunks_reused =
                                counters.chunks_reused.saturating_add(path_outcome.chunks_reused);
                            if path_outcome.imported {
                                counters.paths_imported += 1;
                            }
                            if path_outcome.already_present {
                                counters.paths_already_present += 1;
                            }
                            plan.complete(index)?;
                        }
                        Err(StorePathError::Cancelled) => {
                            cancelled = true;
                        }
                        Err(error)
                            if capacity_retryable(&error)
                                && attempt < retry_attempts
                                && Instant::now() < deadline =>
                        {
                            retry_queue.push_back((index, entry, attempt + 1, deadline));
                        }
                        Err(error) => {
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                    }
                }
                if cancelled || cancellation.is_cancelled() {
                    return Err(StorePathError::Cancelled);
                }
                if let Some(error) = first_error {
                    return Err(error);
                }
            }

            cancellation.check()?;

            // 5) Final local closure completeness + metadata verification.
            emit_progress(progress, StorePathProgress {
                phase: nod_domain::store_path::StorePathPhase::Verify,
                paths_total: counters.paths_total,
                paths_done: counters.paths_total,
                ..StorePathProgress::new(nod_domain::store_path::StorePathPhase::Verify)
            });
            verify_local_closure_spool(
                &*self.ports.nix,
                root,
                &verified.spool,
                &self.options.limits.paths,
            )
            .await?;

            // 6) Register the persistent GC root, then release temporary pins.
            let gc_root = self.ports.gc_leases.register_persistent_root(root).await?;
            lease_log.release_all(&*self.ports.gc_leases).await;
            counters.gc_root = Some(gc_root.clone());
            drop(root_lock);

            Ok(StorePullReport {
                root: root.clone(),
                closure_digest: verified.digest,
                source_node_id: counters.source_node_id,
                paths_total: counters.paths_total,
                paths_missing: counters.paths_missing,
                paths_imported: counters.paths_imported,
                paths_already_present: counters.paths_already_present,
                bytes_missing: counters.bytes_missing,
                bytes_downloaded: counters.bytes_downloaded,
                chunks_downloaded: counters.chunks_downloaded,
                chunks_reused: counters.chunks_reused,
                gc_root: Some(gc_root),
                idempotent_replay: false,
            })
        }
        .await;
        if result.is_err() {
            lease_log.release_all(&*self.ports.gc_leases).await;
        }
        result
    }

    pub(crate) async fn fetch_verified_closure(
        &self,
        root: &str,
        expected_digest: Option<ArtifactHash>,
        sources: &[StorePathSource],
        cancellation: &StorePathCancellation,
        progress: &Option<StorePathProgressCallback>,
    ) -> Result<VerifiedClosure, StorePathError> {
        let Some(source_port) = self.ports.source.clone() else {
            return Err(StorePathError::Unavailable(
                "no store-path source transport is configured".into(),
            ));
        };
        let limits = &self.options.limits.paths;
        let page_size = limits.max_closure_page_entries.min(u16::MAX as usize) as u16;
        let now_ts = now();
        let quarantine_snapshot = self.quarantine_snapshot();
        let candidates = match ordered_sources(
            sources,
            &self.options.trust.trusted_nodes,
            &quarantine_snapshot,
            now_ts,
            None,
        ) {
            Ok(candidates) => candidates,
            Err(error) => return Err(error),
        };
        self.preflight_disk(0, 0).await?;
        let mut last_error: Option<StorePathError> = None;
        for source in candidates {
            cancellation.check()?;
            if let Err(error) = self.verify_source_identity(source.node_id, now()) {
                last_error = Some(error);
                continue;
            }
            let request_id = self.next_request_id("closure");
            let validator =
                match ClosurePageValidator::new(&request_id, root, expected_digest, limits) {
                    Ok(validator) => validator,
                    Err(error) => return Err(error),
                };
            let mut writer = match ClosureSpoolWriter::create(&*self.ports.staging, limits).await {
                Ok(writer) => writer,
                Err(error) => return Err(normalize_io(error)),
            };
            let spool_result: Result<VerifiedClosure, StorePathError> = async {
                let mut offset = 0u64;
                let mut pages = 0u64;
                let mut validator = validator;
                loop {
                    cancellation.check()?;
                    self.verify_source_identity(source.node_id, now())?;
                    let request = StoreClosurePageRequest {
                        request_id: request_id.clone(),
                        root: root.to_string(),
                        closure_digest: expected_digest,
                        offset,
                        limit: Some(page_size),
                    };
                    let retries = self.options.limits.transfer.retry_attempts;
                    let mut attempt = 0u32;
                    let page: StoreClosurePage = loop {
                        match source_port.fetch_closure_page(&source, &request).await {
                            Ok(page) => break page,
                            Err(error) if attempt < retries && retryable_source_error(&error) => {
                                attempt = attempt.saturating_add(1);
                                retry_delay(retry_backoff(attempt), cancellation).await?;
                            }
                            Err(error) => return Err(error),
                        }
                    };
                    self.verify_source_identity(source.node_id, now())?;
                    self.options.trust.verify_page(source.node_id, &page)?;
                    let accepted = validator.accept_page(&page)?;
                    pages += 1;
                    if pages > limits.max_closure_paths as u64 {
                        return Err(StorePathError::Limit(
                            "closure page count exceeds max_closure_paths".into(),
                        ));
                    }
                    self.check_staging_reserve().await?;
                    for entry in accepted {
                        writer.push(entry).map_err(normalize_io)?;
                    }
                    writer.flush().map_err(normalize_io)?;
                    self.check_staging_reserve().await?;
                    self.check_staging_quota(0).await?;
                    emit_progress(
                        progress,
                        StorePathProgress {
                            phase: nod_domain::store_path::StorePathPhase::Closure,
                            paths_total: page.total_paths,
                            paths_done: offset + page.entries.len() as u64,
                            ..StorePathProgress::new(
                                nod_domain::store_path::StorePathPhase::Closure,
                            )
                        },
                    );
                    if page.complete {
                        break;
                    }
                    offset = page.next_offset.ok_or_else(|| {
                        StorePathError::Protocol(
                            "non-final closure page missing next_offset".into(),
                        )
                    })?;
                }
                let page_digest = validator.finish()?;
                let spool = writer.finish().map_err(normalize_io)?;
                let digest = spool.validate_verified(root, limits, expected_digest, page_digest)?;
                Ok(VerifiedClosure {
                    spool: Arc::new(spool),
                    digest,
                    source_node_id: source.node_id,
                })
            }
            .await;
            match spool_result {
                Ok(verified) => return Ok(verified),
                Err(StorePathError::Cancelled) => return Err(StorePathError::Cancelled),
                Err(error) => {
                    self.record_source_failure(source.node_id, &error);
                    if matches!(
                        error,
                        StorePathError::TrustNode(_) | StorePathError::TrustSignature(_)
                    ) {
                        // try next trusted source
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            StorePathError::Unavailable("no usable store source delivered the closure".into())
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_manifest_with_fallback(
        &self,
        root: &str,
        closure_digest: ArtifactHash,
        entry: &StoreClosureEntry,
        sources: &[StorePathSource],
        preferred_source: Option<NodeId>,
        cancellation: &StorePathCancellation,
    ) -> Result<(VerifiedManifest, NodeId), StorePathError> {
        let Some(source_port) = self.ports.source.clone() else {
            return Err(StorePathError::Unavailable(
                "no store-path source transport is configured".into(),
            ));
        };
        let mut last_error: Option<StorePathError> = None;
        let now_ts = now();
        let mut preferred = preferred_source;
        let mut failed_sources: BTreeSet<NodeId> = BTreeSet::new();
        loop {
            cancellation.check()?;
            let quarantine_snapshot = self.quarantine_snapshot();
            let ordered = match ordered_sources(
                sources,
                &self.options.trust.trusted_nodes,
                &quarantine_snapshot,
                now_ts,
                preferred,
            ) {
                Ok(ordered) => ordered,
                Err(error) => {
                    if let Some(last) = last_error {
                        return Err(last);
                    }
                    return Err(error);
                }
            };
            let candidates: Vec<StorePathSource> = ordered
                .into_iter()
                .filter(|source| !failed_sources.contains(&source.node_id))
                .collect();
            if candidates.is_empty() {
                break;
            }
            let mut made_attempt = false;
            for source in candidates {
                cancellation.check()?;
                if let Err(error) = self.verify_source_identity(source.node_id, now()) {
                    failed_sources.insert(source.node_id);
                    last_error = Some(error);
                    continue;
                }
                made_attempt = true;
                let request = StorePathManifestRequest {
                    request_id: self.next_request_id("manifest"),
                    scope: StorePathScope::Core,
                    store_path: entry.path.clone(),
                    expected_nar_hash: Some(entry.nar_hash),
                    closure_binding: Some(StoreClosureBinding {
                        root: root.to_string(),
                        closure_digest,
                    }),
                    deriver_hint: None,
                };
                let retries = self.options.limits.transfer.retry_attempts;
                let mut attempt = 0u32;
                let manifest_result = loop {
                    let result = fetch_verified_manifest(
                        &*source_port,
                        &source,
                        &request,
                        entry,
                        &self.options.limits.paths,
                        &self.options.trust,
                        cancellation,
                    )
                    .await;
                    match result {
                        Err(error) if attempt < retries && retryable_source_error(&error) => {
                            attempt = attempt.saturating_add(1);
                            retry_delay(retry_backoff(attempt), cancellation).await?;
                        }
                        other => break other,
                    }
                };
                match manifest_result {
                    Ok(verified) => {
                        return Ok((verified, source.node_id));
                    }
                    Err(StorePathError::Cancelled) => return Err(StorePathError::Cancelled),
                    Err(error) => {
                        failed_sources.insert(source.node_id);
                        self.record_source_failure(source.node_id, &error);
                        last_error = Some(error);
                    }
                }
            }
            if !made_attempt {
                break;
            }
            preferred = None;
        }
        Err(last_error.unwrap_or_else(|| {
            StorePathError::Unavailable(format!(
                "no store source delivered a manifest for {}",
                entry.path
            ))
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_missing_path(
        &self,
        root: &str,
        closure_digest: ArtifactHash,
        entry: &StoreClosureEntry,
        sources: &[StorePathSource],
        preferred_source: Option<NodeId>,
        cancellation: &StorePathCancellation,
        progress: &Option<StorePathProgressCallback>,
    ) -> Result<PathOutcome, StorePathError> {
        let lock_timeout =
            Duration::from_secs(self.options.limits.transfer.request_timeout_secs.max(1));
        let path_lock =
            super::locks::lock_path(&*self.ports.locks, &entry.path, lock_timeout).await?;
        cancellation.check()?;
        match self.ports.nix.path_validity(&entry.path, entry).await? {
            StorePathValidity::Valid => {
                return Ok(PathOutcome {
                    imported: false,
                    already_present: true,
                    bytes_downloaded: 0,
                    chunks_downloaded: 0,
                    chunks_reused: 0,
                    source_node_id: preferred_source.unwrap_or(self.options.node_id),
                    import_lease: None,
                })
            }
            StorePathValidity::Conflict => {
                return Err(StorePathError::PathConflict(format!(
                    "local store path `{}` changed to a different NAR hash",
                    entry.path
                )))
            }
            StorePathValidity::Missing | StorePathValidity::Invalid => {}
        }
        let path_hash = path_hash_key(&entry.path)?;
        emit_progress(
            progress,
            StorePathProgress {
                phase: nod_domain::store_path::StorePathPhase::Manifest,
                store_path_hash: Some(path_hash.clone()),
                ..StorePathProgress::new(nod_domain::store_path::StorePathPhase::Manifest)
            },
        );
        let (verified_manifest, source_node) = self
            .fetch_manifest_with_fallback(
                root,
                closure_digest,
                entry,
                sources,
                preferred_source,
                cancellation,
            )
            .await?;
        let mut manifest = verified_manifest.manifest;
        let mut pending_ca = verified_manifest.pending_ca;
        let mut manifest_hash = manifest.manifest_hash()?;
        let mut manifest_source = source_node;
        let needs = super::fetch_plan::staged_chunk_needs(&manifest.chunks);
        let lease = self
            .ports
            .staging
            .acquire_operation("core", &format!("pull-{}", &path_hash[..16]), &needs)
            .await
            .map_err(normalize_io)?;
        let mut temp_path: Option<PathBuf> = None;
        let mut registered_import_lease: Option<StorePathGcLease> = None;
        let result: Result<PathOutcome, StorePathError> = async {
            let mut staged_hashes: BTreeSet<ArtifactHash> =
                lease.available_chunks.iter().copied().collect();
            let mut chunks_reused = 0u64;
            for chunk in &manifest.chunks {
                if staged_hashes.contains(&chunk.content_hash) {
                    // Count reused descriptors only when the hash was already
                    // staged before this path started downloading.
                    if lease.available_chunks.contains(&chunk.content_hash) {
                        chunks_reused = chunks_reused.saturating_add(1);
                    }
                }
            }
            let mut remaining: BTreeMap<u32, ArtifactHash> = BTreeMap::new();
            let mut seen_missing = BTreeSet::new();
            for (index, chunk) in manifest.chunks.iter().enumerate() {
                if !staged_hashes.contains(&chunk.content_hash)
                    && seen_missing.insert(chunk.content_hash)
                {
                    remaining.insert(index as u32, chunk.content_hash);
                }
            }
            let mut chunks_downloaded = 0u64;
            let mut bytes_downloaded = 0u64;
            let mut last_chunk_error: Option<StorePathError> = None;
            let mut preferred = Some(source_node);
            while !remaining.is_empty() {
                cancellation.check()?;
                let quarantine_snapshot = self.quarantine_snapshot();
                let candidates = match ordered_sources(
                    sources,
                    &self.options.trust.trusted_nodes,
                    &quarantine_snapshot,
                    now(),
                    preferred,
                ) {
                    Ok(candidates) => candidates,
                    Err(error) => {
                        return Err(last_chunk_error.unwrap_or(error))
                    }
                };
                let mut made_progress = false;
                for source in candidates {
                    if let Err(error) = self.verify_source_identity(source.node_id, now()) {
                        last_chunk_error = Some(error);
                        continue;
                    }
                    if source.node_id != manifest_source {
                        // Manifest signatures bind the serving node, so a
                        // fallback source needs its own signed manifest; the
                        // deterministic chunk map must remain identical.
                        let request = StorePathManifestRequest {
                            request_id: self.next_request_id("manifest"),
                            scope: StorePathScope::Core,
                            store_path: entry.path.clone(),
                            expected_nar_hash: Some(entry.nar_hash),
                            closure_binding: Some(StoreClosureBinding {
                                root: root.to_string(),
                                closure_digest,
                            }),
                            deriver_hint: None,
                        };
                        let Some(source_port) = self.ports.source.clone() else {
                            return Err(StorePathError::Unavailable(
                                "no store-path source transport is configured".into(),
                            ));
                        };
                        match super::verify::fetch_verified_manifest(
                            &*source_port,
                            &source,
                            &request,
                            entry,
                            &self.options.limits.paths,
                            &self.options.trust,
                            cancellation,
                        )
                        .await
                        {
                            Ok(verified_new) => {
                                let new_manifest = verified_new.manifest;
                                if new_manifest.chunks != manifest.chunks
                                    || new_manifest.nar_hash != manifest.nar_hash
                                    || new_manifest.nar_size != manifest.nar_size
                                {
                                    let error = StorePathError::ManifestMismatch(
                                        "fallback source manifest content differs from verified manifest"
                                            .into(),
                                    );
                                    self.record_source_failure(source.node_id, &error);
                                    last_chunk_error = Some(error);
                                    continue;
                                }
                                manifest_hash = new_manifest.manifest_hash()?;
                                manifest = new_manifest;
                                pending_ca = verified_new.pending_ca;
                                manifest_source = source.node_id;
                                preferred = Some(source.node_id);
                            }
                            Err(StorePathError::Cancelled) => {
                                return Err(StorePathError::Cancelled)
                            }
                            Err(error) => {
                                self.record_source_failure(source.node_id, &error);
                                last_chunk_error = Some(error);
                                continue;
                            }
                        }
                    }
                    while !remaining.is_empty() {
                        cancellation.check()?;
                        if let Err(error) = self.verify_source_identity(source.node_id, now()) {
                            last_chunk_error = Some(error);
                            break;
                        }
                        let waves = chunk_batches(
                            &remaining,
                            self.options.limits.paths.max_chunk_request_entries,
                        );
                        let max_parallel = self
                            .options
                            .limits
                            .transfer
                            .max_parallel_chunks
                            .max(1);
                        let wave: Vec<Vec<(u32, ArtifactHash)>> =
                            waves.into_iter().take(max_parallel).collect();
                        if wave.is_empty() {
                            break;
                        }
                        let Some(source_port) = self.ports.source.clone() else {
                            return Err(StorePathError::Unavailable(
                                "no store-path source transport is configured".into(),
                            ));
                        };
                        let staging = self.ports.staging.clone();
                        let manifest_arc = std::sync::Arc::new(manifest.clone());
                        let batch_progress: std::sync::Arc<
                            std::sync::Mutex<Vec<(u32, ArtifactHash, u64)>>,
                        > = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                        let mut join_set = tokio::task::JoinSet::new();
                        for batch in wave {
                            let request = StorePathChunkRequest {
                                request_id: self.next_request_id("chunks"),
                                scope: StorePathScope::Core,
                                store_path: entry.path.clone(),
                                manifest_hash,
                                chunks: batch.iter().map(|(index, _)| *index).collect(),
                            };
                            join_set.spawn(fetch_chunk_batch_task(
                                source_port.clone(),
                                source.clone(),
                                request,
                                manifest_arc.clone(),
                                batch,
                                lease.clone(),
                                staging.clone(),
                                self.options.limits.paths.clone(),
                                self.options.limits.transfer.retry_attempts,
                                cancellation.clone(),
                                batch_progress.clone(),
                            ));
                        }
                        let mut failures: Vec<StorePathError> = Vec::new();
                        let mut cancelled = false;
                        while let Some(joined) = join_set.join_next().await {
                            match joined {
                                Ok(Ok(())) => {}
                                Ok(Err(StorePathError::Cancelled)) => {
                                    cancelled = true;
                                }
                                Ok(Err(error)) => failures.push(error),
                                Err(error) => {
                                    failures.push(StorePathError::Io(format!(
                                        "chunk fetch task failed: {error}"
                                    )));
                                }
                            }
                        }
                        let downloaded = batch_progress
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .clone();
                        let mut wave_progress = false;
                        for (index, hash, raw_len) in downloaded {
                            if remaining.remove(&index).is_some() {
                                staged_hashes.insert(hash);
                                chunks_downloaded += 1;
                                bytes_downloaded = bytes_downloaded.saturating_add(raw_len);
                                wave_progress = true;
                            }
                        }
                        if cancelled {
                            return Err(StorePathError::Cancelled);
                        }
                        if let Some(error) = failures.into_iter().next() {
                            self.record_source_failure(source.node_id, &error);
                            last_chunk_error = Some(error);
                            // Keep verified chunks from this wave and retry the
                            // remainder on the next source/attempt instead of
                            // turning transient Busy/partial-wave failures
                            // into a whole-pull failure.
                            if wave_progress {
                                made_progress = true;
                            }
                            break;
                        }
                        made_progress = true;
                        preferred = Some(source.node_id);
                        emit_progress(progress, StorePathProgress {
                            phase: nod_domain::store_path::StorePathPhase::Chunk,
                            store_path_hash: Some(path_hash.clone()),
                            bytes_done: bytes_downloaded,
                            bytes_total: manifest.nar_size,
                            ..StorePathProgress::new(
                                nod_domain::store_path::StorePathPhase::Chunk,
                            )
                        });
                    }
                    if remaining.is_empty() {
                        break;
                    }
                }
                if !remaining.is_empty() && !made_progress {
                    return Err(last_chunk_error.unwrap_or_else(|| {
                        StorePathError::Unavailable(
                            "all store sources failed while fetching chunks".into(),
                        )
                    }));
                }
            }

            cancellation.check()?;
            // Recheck both filesystems before assembly/import in case
            // concurrent activity changed available space.
            self.preflight_disk(manifest.nar_size, manifest.nar_size)
                .await?;
            let temp = self
                .ports
                .staging
                .create_temp_path("import")
                .await
                .map_err(normalize_io)?;
            temp_path = Some(temp.clone());
            self.ports
                .staging
                .assemble_chunks(
                    "core",
                    &manifest,
                    &temp,
                    &self.options.limits.paths,
                )
                .await
                .map_err(normalize_io)?;
            if let Some(binding) = pending_ca {
                let content_digest = self
                    .ports
                    .nix
                    .flat_nar_content_digest(&temp, &self.options.limits.paths)
                    .await?
                    .ok_or_else(|| {
                        StorePathError::Invalid(
                            "flat/text content-addressed path NAR root must be a regular file"
                                .into(),
                        )
                    })?;
                self.options
                    .trust
                    .verify_pending_ca_content(binding, content_digest)?;
            }
            cancellation.check()?;
            emit_progress(progress, StorePathProgress {
                phase: nod_domain::store_path::StorePathPhase::Import,
                store_path_hash: Some(path_hash.clone()),
                ..StorePathProgress::new(nod_domain::store_path::StorePathPhase::Import)
            });
            let imported = self
                .ports
                .nix
                .import_nar(&temp, &manifest, &self.options.limits.paths)
                .await?;
            // Pin the imported path immediately after the store import so a
            // concurrent GC cannot collect it while staging/temp cleanup runs.
            let import_lease = self
                .ports
                .gc_leases
                .register_import_lease(
                    std::slice::from_ref(&entry.path),
                    &format!("pull-{}", &path_hash[..16]),
                )
                .await?;
            registered_import_lease = Some(import_lease.clone());
            if let Err(error) = self.ports.staging.remove_temp_path(&temp).await {
                return Err(normalize_io(error));
            }
            temp_path = None;
            let all_hashes: Vec<ArtifactHash> =
                manifest.chunks.iter().map(|chunk| chunk.content_hash).collect();
            self.ports
                .staging
                .finish_success(&lease, &all_hashes)
                .await
                .map_err(normalize_io)?;
            Ok(PathOutcome {
                imported: !imported.already_present,
                already_present: imported.already_present,
                bytes_downloaded,
                chunks_downloaded,
                chunks_reused,
                source_node_id: manifest_source,
                import_lease: Some(import_lease),
            })
        }
        .await;
        if result.is_err() {
            if let Some(path) = temp_path.take() {
                let _ = self.ports.staging.remove_temp_path(&path).await;
            }
            let _ = self.ports.staging.finish_failure(&lease).await;
            if let Some(lease) = registered_import_lease.take() {
                let _ = self.ports.gc_leases.release_lease(&lease).await;
            }
        }
        drop(path_lock);
        result
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_chunk_batch_task(
    source_port: std::sync::Arc<dyn StorePathSourcePort>,
    source: StorePathSource,
    request: StorePathChunkRequest,
    manifest: std::sync::Arc<StorePathManifest>,
    batch: Vec<(u32, ArtifactHash)>,
    lease: StorePathStageLease,
    staging: std::sync::Arc<dyn StorePathStagingPort>,
    limits: StorePathLimits,
    retry_attempts: u32,
    cancellation: StorePathCancellation,
    progress: std::sync::Arc<std::sync::Mutex<Vec<(u32, ArtifactHash, u64)>>>,
) -> Result<(), StorePathError> {
    let mut attempt = 0u32;
    let mut stream: Box<dyn StorePathChunkStream> = loop {
        match source_port.open_chunk_stream(&source, &request).await {
            Ok(stream) => break stream,
            Err(error) if attempt < retry_attempts && retryable_source_error(&error) => {
                attempt = attempt.saturating_add(1);
                retry_delay(retry_backoff(attempt), &cancellation).await?;
            }
            Err(error) => return Err(error),
        }
    };
    let result: Result<(), StorePathError> = async {
        let manifest_hash = manifest.manifest_hash()?;
        let expected_indices: BTreeSet<u32> = batch.iter().map(|(index, _)| *index).collect();
        let mut received: BTreeSet<u32> = BTreeSet::new();
        loop {
            cancellation.check()?;
            let Some(chunk) = stream.next_chunk().await? else {
                break;
            };
            if chunk.request_id != request.request_id
                || chunk.scope != request.scope
                || chunk.store_path != request.store_path
                || chunk.manifest_hash != manifest_hash
            {
                return Err(StorePathError::Chunk(
                    "chunk stream response binding mismatch".into(),
                ));
            }
            if !expected_indices.contains(&chunk.chunk_index) || !received.insert(chunk.chunk_index)
            {
                return Err(StorePathError::Chunk(format!(
                    "unexpected or duplicate chunk index {} in stream",
                    chunk.chunk_index
                )));
            }
            let descriptor = manifest
                .chunks
                .get(chunk.chunk_index as usize)
                .ok_or_else(|| {
                    StorePathError::Chunk("chunk index out of manifest bounds".into())
                })?;
            chunk.validate_descriptor(descriptor, chunk.chunk_index, &limits)?;
            staging
                .put_chunk(
                    &lease,
                    &descriptor.content_hash,
                    &chunk.data,
                    limits.normalized_chunk_bytes(),
                )
                .await
                .map_err(normalize_io)?;
            progress
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((chunk.chunk_index, descriptor.content_hash, chunk.raw_len));
            if received.len() == expected_indices.len() {
                break;
            }
        }
        if received.len() != expected_indices.len() {
            return Err(StorePathError::Unavailable(
                "chunk stream ended before all requested chunks were received".into(),
            ));
        }
        Ok(())
    }
    .await;
    let _ = stream.close().await;
    result
}

fn journal_error(error: JournalError) -> StorePathError {
    match error {
        JournalError::IdempotencyConflict(key) => StorePathError::Conflict(format!(
            "idempotency key `{key}` was already used for a different store pull"
        )),
        JournalError::CapacityExceeded => {
            StorePathError::Busy("operation journal capacity exceeded".into())
        }
        JournalError::InvalidInput(detail) => {
            StorePathError::Invalid(format!("operation journal: {detail}"))
        }
        other => StorePathError::Io(other.to_string()),
    }
}

fn journal_io(error: nod_domain::errors::NodError) -> StorePathError {
    StorePathError::Io(error.to_string())
}

#[allow(dead_code)]
fn _journal_state_marker(_: &OperationJournal, _: JournalState, _: &StoreTrustPolicy) {}
