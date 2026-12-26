//! Policy-gated build-through on cache misses.
//!
//! A missing store path with a request metadata derivation hint is built on an
//! explicitly configured trusted builder through the existing Iroh `exec.build`
//! capability contract, its outputs are fetched from the builder's authorized
//! Tier 0 store view, verified zero-trust (manifest signature/provenance,
//! trust policy, closure completeness, chunk hashes, NAR hash/size) and then
//! ingested through the namespace Tier 2 cache engine. Failures are bounded,
//! negative-cached, audited and observable through metrics/events/status.
#![allow(clippy::result_large_err)]

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::cache::CachePushRequest;
use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::build_through::*;
use nod_domain::cache::keys::validate_derivation_path;
use nod_domain::cache::model::*;
use nod_domain::cache::nix::store_path_hash;
use nod_domain::cache::peer::*;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::ports::cache::CachePeerCandidate;
use nod_domain::store_path::validate_nix_store_path;

use super::{error_code, CacheOperationContext, PeerDeps};

const DEFAULT_BUILDER_CONCURRENCY: u32 = 2;

#[derive(Debug, Clone)]
struct BuildFailure {
    error: NodError,
    kind: BuildFailureKind,
    safe_reason: &'static str,
    negative_cache: bool,
    builder: Option<NodeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildFailureKind {
    NegativeHit,
    RateLimited,
    Busy,
    Disk,
    Policy,
    Timeout,
    Untrusted,
    Malformed,
    Failed,
}

impl BuildFailure {
    fn new(
        error: NodError,
        kind: BuildFailureKind,
        safe_reason: &'static str,
        negative_cache: bool,
    ) -> Self {
        Self {
            error,
            kind,
            safe_reason,
            negative_cache,
            builder: None,
        }
    }

    fn with_builder(mut self, builder: NodeId) -> Self {
        self.builder = Some(builder);
        self
    }
}

#[derive(Debug, Clone, Default)]
struct BuildStats {
    manifests: u64,
    chunks: u64,
    bytes: u64,
}

struct InflightGuard {
    key: (String, String),
    state: std::sync::Arc<std::sync::Mutex<super::PeerState>>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.build_in_flight.remove(&self.key);
    }
}

pub(super) fn build_through_allowed(deps: &PeerDeps, namespace: &CacheNamespace) -> bool {
    deps.options.build_through_enabled && deps.options.build_through_namespaces.contains(namespace)
}

pub(super) fn build_through_status(
    deps: &PeerDeps,
    metrics: &CacheBuildThroughMetrics,
) -> CacheBuildThroughStatus {
    let config = &deps.options.build_through;
    let now = deps.cache.now();
    let negative_entries = {
        let mut state = deps
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.build_negative.retain(|_, (until, _)| now < *until);
        state.build_negative.len() as u32
    };
    let mut builders = Vec::new();
    for builder in &config.builders {
        if let Ok(node_id) = NodeId::parse_hex(&builder.node_id) {
            let mut namespaces = Vec::new();
            for namespace in &builder.namespaces {
                if let Ok(parsed) = CacheNamespace::parse(namespace) {
                    namespaces.push(parsed);
                }
            }
            builders.push(CacheBuildThroughBuilderStatus {
                node_id,
                capabilities: builder.capabilities.clone(),
                namespaces,
                max_concurrent_builds: builder
                    .max_concurrent_builds
                    .unwrap_or(config.max_concurrent_builds),
                max_requests_per_sec: builder.max_requests_per_sec.unwrap_or(0),
                timeout_secs: builder.timeout_secs,
            });
        }
    }
    let active_builds = deps
        .options
        .build_through
        .max_concurrent_builds
        .saturating_sub(deps.build_semaphore.available_permits() as u32);
    CacheBuildThroughStatus {
        enabled: deps.options.build_through_enabled,
        namespaces: deps
            .options
            .build_through_namespaces
            .iter()
            .cloned()
            .collect(),
        builders,
        max_concurrent_builds: config.max_concurrent_builds,
        active_builds,
        max_requests_per_sec: config.max_requests_per_sec,
        timeout_secs: config.timeout_secs,
        negative_cache_ttl_secs: config.negative_cache_ttl_secs,
        negative_cache_max_entries: config.negative_cache_max_entries,
        negative_cache_entries: negative_entries,
        recursion_budget: config.recursion_budget,
        allowed_derivers: config.allowed_derivers.clone(),
        allowed_store_paths: config.allowed_store_paths.clone(),
        min_free_bytes: config.min_free_bytes,
        sign_outputs: config.sign_outputs,
        metrics: metrics.clone(),
    }
}

fn remaining(deadline: tokio::time::Instant) -> Result<Duration, BuildFailure> {
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return Err(BuildFailure::new(
            NodError::timeout("build-through exceeded its time budget"),
            BuildFailureKind::Timeout,
            "timeout",
            true,
        ));
    }
    Ok(deadline.saturating_duration_since(now))
}

fn classify_dispatch_error(error: NodError) -> BuildFailure {
    match &error {
        NodError::Timeout { .. } => {
            BuildFailure::new(error, BuildFailureKind::Timeout, "timeout", true)
        }
        NodError::Unauthorized { .. } | NodError::Auth { .. } => BuildFailure::new(
            error,
            BuildFailureKind::Untrusted,
            "untrusted_builder",
            true,
        ),
        NodError::Capability { code, .. } if code == "capability.unavailable" => BuildFailure::new(
            error,
            BuildFailureKind::Untrusted,
            "untrusted_builder",
            true,
        ),
        NodError::Artifact { code, .. } if code == "build_through.malformed" => {
            BuildFailure::new(error, BuildFailureKind::Malformed, "malformed_output", true)
        }
        NodError::Artifact { code, .. } if code.contains("build") => {
            BuildFailure::new(error, BuildFailureKind::Failed, "build_failed", true)
        }
        _ => BuildFailure::new(error, BuildFailureKind::Failed, "build_failed", true),
    }
}

fn classify_fetch_error(error: NodError, timeout_error: bool) -> BuildFailure {
    if timeout_error || matches!(error, NodError::Timeout { .. }) {
        return BuildFailure::new(error, BuildFailureKind::Timeout, "timeout", true);
    }
    match &error {
        NodError::Unauthorized { .. } | NodError::Auth { .. } => BuildFailure::new(
            error,
            BuildFailureKind::Untrusted,
            "untrusted_builder",
            true,
        ),
        NodError::Capability { .. } => BuildFailure::new(
            error,
            BuildFailureKind::Untrusted,
            "untrusted_builder",
            true,
        ),
        NodError::Artifact { code, .. }
            if code.contains("trust")
                || code.contains("signature")
                || code.contains("conflict") =>
        {
            BuildFailure::new(error, BuildFailureKind::Untrusted, "untrusted_output", true)
        }
        _ => BuildFailure::new(error, BuildFailureKind::Malformed, "malformed_output", true),
    }
}

/// Executes a policy-gated build-through on a cache miss, returning the
/// ingested Tier 2 manifest entry or `None` when the request does not carry a
/// derivation hint (no unrequested local/remote builds).
pub(super) async fn execute_build_through(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    store_path: &str,
    deriver_hint: Option<&str>,
    context: &CacheOperationContext,
    capability: &str,
) -> Result<Option<StoredManifestEntry>, NodError> {
    if !build_through_allowed(deps, namespace) {
        return Ok(None);
    }
    let Some(deriver) = deriver_hint else {
        return Ok(None);
    };
    let started = Instant::now();
    let path_hash = store_path_hash(store_path).unwrap_or("unknown").to_string();
    let result =
        attempt_build_through(deps, namespace, store_path, deriver, context, started).await;
    match result {
        Ok((entry, stats, builder, latency_ms)) => {
            let _ = deps
                .cache
                .add_metrics_checked(
                    namespace,
                    &CacheMetrics {
                        build_through: CacheBuildThroughMetrics {
                            builds: 1,
                            successes: 1,
                            manifests_admitted: stats.manifests,
                            chunks_admitted: stats.chunks,
                            bytes_admitted: stats.bytes,
                            latency_ms_total: latency_ms,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await;
            deps.cache.publish_event(Event::CacheBuildThroughCompleted {
                namespace: namespace.to_string(),
                store_path_hash: path_hash.clone(),
                builder_node_id: builder.to_hex(),
                manifests: stats.manifests,
                chunks: stats.chunks,
                bytes: stats.bytes,
                latency_ms,
            });
            deps.cache.publish_usage(CacheUsageEvent {
                namespace: namespace.clone(),
                operation: CacheUsageOperation::BuildThrough,
                bytes_in: stats.bytes,
                bytes_out: 0,
                bytes_deduplicated: 0,
                bytes_reclaimed: 0,
                requests: 1,
                manifests: stats.manifests,
                chunks: stats.chunks,
                chunks_written: stats.chunks,
                chunks_deduplicated: 0,
                correlation_id: context.correlation_id.clone(),
                actor: context.label(),
                at: deps.cache.now(),
            });
            let _ = deps
                .cache
                .audit_cache_operation(
                    context,
                    capability,
                    "build_through",
                    "completed",
                    format!(
                        "namespace={} path_hash={} builder={} manifests={} chunks={} bytes={} latency_ms={}",
                        namespace,
                        path_hash,
                        builder.fingerprint(),
                        stats.manifests,
                        stats.chunks,
                        stats.bytes,
                        latency_ms
                    ),
                    started,
                )
                .await;
            Ok(Some(entry))
        }
        Err(failure) => {
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let builder = failure.builder;
            if failure.negative_cache {
                let until = deps.cache.now()
                    + chrono::Duration::seconds(
                        i64::try_from(deps.options.build_through.negative_cache_ttl_secs)
                            .unwrap_or(i64::MAX),
                    );
                let max_entries =
                    deps.options.build_through.negative_cache_max_entries.max(1) as usize;
                let mut state = deps
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let now = deps.cache.now();
                state.build_negative.retain(|_, (until, _)| now < *until);
                state.build_negative.insert(
                    (namespace.as_str().to_string(), store_path.to_string()),
                    (until, failure.safe_reason.to_string()),
                );
                while state.build_negative.len() > max_entries {
                    let victim = state
                        .build_negative
                        .iter()
                        .min_by_key(|(_, (until, _))| *until)
                        .map(|(key, _)| key.clone());
                    if let Some(victim) = victim {
                        state.build_negative.remove(&victim);
                    } else {
                        break;
                    }
                }
            }
            let mut metrics = CacheBuildThroughMetrics {
                builds: 1,
                failures: 1,
                latency_ms_total: latency_ms,
                ..Default::default()
            };
            match failure.kind {
                BuildFailureKind::NegativeHit => metrics.negative_hits = 1,
                BuildFailureKind::RateLimited => metrics.rate_limited = 1,
                BuildFailureKind::Busy => metrics.busy = 1,
                BuildFailureKind::Disk => metrics.disk_rejections = 1,
                BuildFailureKind::Policy => metrics.policy_rejections = 1,
                BuildFailureKind::Timeout => metrics.timeouts = 1,
                BuildFailureKind::Untrusted => metrics.rejected_untrusted = 1,
                BuildFailureKind::Malformed => metrics.rejected_malformed = 1,
                BuildFailureKind::Failed => {}
            }
            if failure.kind == BuildFailureKind::NegativeHit {
                metrics.builds = 0;
                metrics.failures = 0;
            }
            let _ = deps
                .cache
                .add_metrics_checked(
                    namespace,
                    &CacheMetrics {
                        build_through: metrics,
                        ..Default::default()
                    },
                )
                .await;
            let rejected = matches!(
                failure.kind,
                BuildFailureKind::Untrusted
                    | BuildFailureKind::Malformed
                    | BuildFailureKind::Policy
                    | BuildFailureKind::Disk
            );
            if rejected {
                deps.cache.publish_event(Event::CacheBuildThroughRejected {
                    namespace: namespace.to_string(),
                    store_path_hash: path_hash.clone(),
                    builder_node_id: builder.map(|id| id.to_hex()),
                    reason: failure.safe_reason.to_string(),
                });
            } else {
                deps.cache.publish_event(Event::CacheBuildThroughFailed {
                    namespace: namespace.to_string(),
                    store_path_hash: path_hash.clone(),
                    builder_node_id: builder.map(|id| id.to_hex()),
                    reason: failure.safe_reason.to_string(),
                    latency_ms,
                });
            }
            let _ = deps
                .cache
                .audit_cache_operation(
                    context,
                    capability,
                    "build_through",
                    if rejected { "rejected" } else { "failed" },
                    format!(
                        "namespace={} path_hash={} builder={} reason={} error={} latency_ms={}",
                        namespace,
                        path_hash,
                        builder
                            .map(|id| id.fingerprint().to_string())
                            .unwrap_or_else(|| "none".to_string()),
                        failure.safe_reason,
                        error_code(&failure.error),
                        latency_ms
                    ),
                    started,
                )
                .await;
            Err(failure.error)
        }
    }
}

async fn attempt_build_through(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    store_path: &str,
    deriver: &str,
    context: &CacheOperationContext,
    started: Instant,
) -> Result<(StoredManifestEntry, BuildStats, NodeId, u64), BuildFailure> {
    let config = &deps.options.build_through;
    validate_nix_store_path(store_path).map_err(|error| {
        BuildFailure::new(
            error.into(),
            BuildFailureKind::Malformed,
            "invalid_store_path",
            false,
        )
    })?;
    validate_derivation_path(deriver).map_err(|error| {
        BuildFailure::new(
            error.into(),
            BuildFailureKind::Malformed,
            "invalid_deriver",
            false,
        )
    })?;
    let _ = context;
    let record = deps
        .cache
        .namespace_record_checked(namespace)
        .await
        .map_err(|error| BuildFailure::new(error, BuildFailureKind::Failed, "namespace", false))?;
    if !config.allowed_store_paths.is_empty()
        && !config
            .allowed_store_paths
            .iter()
            .any(|path| path == store_path)
    {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.build_through.policy",
                "requested store path is not in cache.build_through.allowed_store_paths",
            ),
            BuildFailureKind::Policy,
            "policy_rejected",
            false,
        ));
    }
    if !config.allowed_derivers.is_empty()
        && !config.allowed_derivers.iter().any(|path| path == deriver)
    {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.build_through.policy",
                "derivation is not in cache.build_through.allowed_derivers",
            ),
            BuildFailureKind::Policy,
            "policy_rejected",
            false,
        ));
    }
    if deps.build_executor.is_none() {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.build_through.unavailable",
                "no trusted builder executor is configured",
            ),
            BuildFailureKind::Failed,
            "builder_unavailable",
            false,
        ));
    }
    let Some(client) = deps.client.clone() else {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.peer.unavailable",
                "no outbound cache peer client is bound for build-through outputs",
            ),
            BuildFailureKind::Failed,
            "peer_unavailable",
            false,
        ));
    };
    let now = deps.cache.now();
    let key = (namespace.as_str().to_string(), store_path.to_string());
    // Negative cache + in-flight recursion guard + global call rate check.
    {
        let mut state = deps
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.build_negative.retain(|_, (until, _)| now < *until);
        if let Some((_, reason)) = state.build_negative.get(&key) {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.negative_cache",
                    format!("recent build-through failure is negative-cached: {reason}"),
                ),
                BuildFailureKind::NegativeHit,
                "negative_cache",
                false,
            ));
        }
        if state.build_in_flight.contains(&key) {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.recursion",
                    "a build-through for this store path is already in flight",
                ),
                BuildFailureKind::Failed,
                "recursion",
                false,
            ));
        }
    }
    // Select the first explicitly configured builder that may serve the namespace.
    let builder = config
        .builders
        .iter()
        .filter_map(|builder| {
            let node_id = NodeId::parse_hex(&builder.node_id).ok()?;
            if builder.namespaces.is_empty()
                || builder
                    .namespaces
                    .iter()
                    .any(|value| value == namespace.as_str())
            {
                Some((builder, node_id))
            } else {
                None
            }
        })
        .next()
        .ok_or_else(|| {
            BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.no_builder",
                    "no configured builder may build for this namespace",
                ),
                BuildFailureKind::Policy,
                "no_builder",
                false,
            )
        })?;
    let (builder_config, builder_id) = builder;
    if !record.trust.trusted_builders.is_empty()
        && !record.trust.trusted_builders.contains(&builder_id)
    {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.build_through.untrusted_builder",
                "builder node is not in the namespace trusted_builders policy",
            ),
            BuildFailureKind::Untrusted,
            "untrusted_builder",
            false,
        )
        .with_builder(builder_id));
    }
    let timeout_secs = builder_config
        .timeout_secs
        .unwrap_or(config.timeout_secs)
        .max(1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    // Rate limits and concurrency bounds fail closed without queuing storms.
    {
        let now_secs = deps.cache.now().timestamp();
        let mut state = deps
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let global_limit = config.max_requests_per_sec;
        if global_limit > 0 {
            let entry = state
                .build_rates
                .entry("global".to_string())
                .or_insert((now_secs, 0));
            if entry.0 != now_secs {
                *entry = (now_secs, 0);
            }
            if entry.1 >= global_limit {
                return Err(BuildFailure::new(
                    NodError::rate_limited("cache build-through rate limit exceeded", Some(1)),
                    BuildFailureKind::RateLimited,
                    "rate_limited",
                    false,
                )
                .with_builder(builder_id));
            }
            entry.1 = entry.1.saturating_add(1);
        }
        let builder_limit = builder_config.max_requests_per_sec.unwrap_or(0);
        if builder_limit > 0 {
            let key = format!("builder:{}", builder_id.to_hex());
            let entry = state.build_rates.entry(key).or_insert((now_secs, 0));
            if entry.0 != now_secs {
                *entry = (now_secs, 0);
            }
            if entry.1 >= builder_limit {
                return Err(BuildFailure::new(
                    NodError::rate_limited("builder rate limit exceeded", Some(1)),
                    BuildFailureKind::RateLimited,
                    "rate_limited",
                    false,
                )
                .with_builder(builder_id));
            }
            entry.1 = entry.1.saturating_add(1);
        }
        state.build_in_flight.insert(key.clone());
    }
    let _inflight = InflightGuard {
        key: key.clone(),
        state: deps.state.clone(),
    };
    let _global_permit: OwnedSemaphorePermit = deps
        .build_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            BuildFailure::new(
                NodError::busy("build-through concurrency limit reached"),
                BuildFailureKind::Busy,
                "busy",
                false,
            )
            .with_builder(builder_id)
        })?;
    let builder_semaphore = deps
        .builder_semaphores
        .get(&builder_id)
        .cloned()
        .unwrap_or_else(|| {
            std::sync::Arc::new(Semaphore::new(
                builder_config
                    .max_concurrent_builds
                    .unwrap_or(DEFAULT_BUILDER_CONCURRENCY)
                    .max(1) as usize,
            ))
        });
    let _builder_permit: OwnedSemaphorePermit =
        builder_semaphore.try_acquire_owned().map_err(|_| {
            BuildFailure::new(
                NodError::busy("builder concurrency limit reached"),
                BuildFailureKind::Busy,
                "busy",
                false,
            )
            .with_builder(builder_id)
        })?;
    // Disk preflight before any remote build or output fetch.
    let available_bytes = deps
        .cache
        .ports()
        .storage
        .available_bytes()
        .await
        .map_err(|error| {
            BuildFailure::new(error, BuildFailureKind::Disk, "disk_preflight", false)
                .with_builder(builder_id)
        })?;
    if available_bytes < config.min_free_bytes {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.build_through.disk_space",
                format!(
                    "cache storage has {available_bytes} free bytes, requires at least {}",
                    config.min_free_bytes
                ),
            ),
            BuildFailureKind::Disk,
            "disk_preflight",
            false,
        )
        .with_builder(builder_id));
    }
    let executor = deps.build_executor.clone().expect("checked above");
    let dispatch = CacheBuildDispatchRequest {
        builder_node_id: builder_id,
        endpoint: builder_config.endpoint.clone(),
        capabilities: builder_config.capabilities.clone(),
        store_path: store_path.to_string(),
        deriver: deriver.to_string(),
        target: "cache-build-through".to_string(),
        timeout_secs,
    };
    let budget = remaining(deadline)?;
    let result = tokio::time::timeout(budget, executor.execute_build(&dispatch))
        .await
        .map_err(|_| {
            BuildFailure::new(
                NodError::timeout("build-through exec.build timed out"),
                BuildFailureKind::Timeout,
                "timeout",
                true,
            )
            .with_builder(builder_id)
        })?
        .map_err(|error| classify_dispatch_error(error).with_builder(builder_id))?;
    if result.builder_node_id != builder_id
        || result.closure_paths.len() != 1
        || result.closure_paths.first().map(String::as_str) != Some(store_path)
    {
        return Err(BuildFailure::new(
            NodError::artifact(
                "build_through.malformed",
                "builder returned an unexpected closure path",
            ),
            BuildFailureKind::Malformed,
            "malformed_output",
            true,
        )
        .with_builder(builder_id));
    }
    let candidate = CachePeerCandidate {
        name: format!("build-builder-{}", builder_id.fingerprint()),
        node_id: builder_id,
        endpoint: builder_config.endpoint.clone(),
        tier: CacheTier::Tier0,
        expires_at: None,
        max_concurrent_requests: 4,
        max_bytes_per_sec: 0,
        rollout_wave: None,
        previous_generation: false,
    };
    let limits = deps.cache.options().limits.clone();
    // Resolve the complete builder closure from its authorized Tier 0 view and
    // verify every manifest (builder signature/provenance/trust policy).
    let mut resolved: BTreeMap<String, (StorePathManifest, ArtifactHash)> = BTreeMap::new();
    let mut scheduled: BTreeSet<String> = BTreeSet::from([store_path.to_string()]);
    let mut stack: Vec<(String, u32)> = vec![(store_path.to_string(), 0)];
    while let Some((path, depth)) = stack.pop() {
        if resolved.contains_key(&path) {
            continue;
        }
        if depth > config.recursion_budget {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.malformed",
                    "builder closure exceeds the configured recursion budget",
                ),
                BuildFailureKind::Malformed,
                "malformed_output",
                true,
            )
            .with_builder(builder_id));
        }
        if resolved.len() >= limits.max_closure_paths {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.malformed",
                    "builder closure exceeds the closure path limit",
                ),
                BuildFailureKind::Malformed,
                "malformed_output",
                true,
            )
            .with_builder(builder_id));
        }
        let budget = remaining(deadline)?;
        let data =
            tokio::time::timeout(budget, client.fetch_manifest(&candidate, namespace, &path))
                .await
                .map_err(|_| {
                    BuildFailure::new(
                        NodError::timeout("builder manifest fetch timed out"),
                        BuildFailureKind::Timeout,
                        "timeout",
                        true,
                    )
                    .with_builder(builder_id)
                })?
                .map_err(|error| classify_fetch_error(error, false).with_builder(builder_id))?;
        if data.namespace != *namespace || data.store_path != path || data.tier != CacheTier::Tier0
        {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.malformed",
                    "builder manifest response metadata mismatch",
                ),
                BuildFailureKind::Malformed,
                "malformed_output",
                true,
            )
            .with_builder(builder_id));
        }
        let actual_hash = data.manifest.manifest_hash().map_err(|error| {
            BuildFailure::new(
                error.into(),
                BuildFailureKind::Malformed,
                "malformed_output",
                true,
            )
            .with_builder(builder_id)
        })?;
        if actual_hash != data.manifest_hash {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.malformed",
                    "builder manifest hash mismatch",
                ),
                BuildFailureKind::Malformed,
                "malformed_output",
                true,
            )
            .with_builder(builder_id));
        }
        deps.cache
            .verify_incoming_manifest(namespace, &data.manifest)
            .await
            .map_err(|error| classify_fetch_error(error, false).with_builder(builder_id))?;
        if data.manifest.serving_node_id != builder_id
            || data.manifest.provenance.builder_node_id != Some(builder_id)
        {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.untrusted",
                    "builder manifest signer/provenance does not match the trusted builder",
                ),
                BuildFailureKind::Untrusted,
                "untrusted_output",
                true,
            )
            .with_builder(builder_id));
        }
        if path == store_path && data.manifest.deriver.as_deref() != Some(deriver) {
            return Err(BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.malformed",
                    "builder output deriver does not match the requested derivation",
                ),
                BuildFailureKind::Malformed,
                "malformed_output",
                true,
            )
            .with_builder(builder_id));
        }
        for reference in data.manifest.references.iter().rev() {
            if reference == &path {
                continue;
            }
            if scheduled.insert(reference.clone()) {
                stack.push((reference.clone(), depth + 1));
            }
        }
        resolved.insert(path, (data.manifest, data.manifest_hash));
    }
    // Verify every reference is resolved and build a deterministic topological
    // order (references before dependents, rejecting cycles).
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (path, (manifest, _)) in &resolved {
        let mut count = 0usize;
        for reference in &manifest.references {
            if reference == path {
                continue;
            }
            if !resolved.contains_key(reference) {
                return Err(BuildFailure::new(
                    NodError::artifact(
                        "cache.build_through.malformed",
                        "builder output closure is incomplete",
                    ),
                    BuildFailureKind::Malformed,
                    "malformed_output",
                    true,
                )
                .with_builder(builder_id));
            }
            count += 1;
            dependents
                .entry(reference.clone())
                .or_default()
                .push(path.clone());
        }
        indegree.insert(path.clone(), count);
    }
    let mut ready: BTreeSet<String> = indegree
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(path, _)| path.clone())
        .collect();
    let mut order = Vec::with_capacity(resolved.len());
    while let Some(path) = ready.iter().next().cloned() {
        ready.remove(&path);
        order.push(path.clone());
        if let Some(children) = dependents.get(&path) {
            for child in children {
                if let Some(count) = indegree.get_mut(child) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }
    if order.len() != resolved.len() {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.build_through.malformed",
                "builder closure contains a reference cycle",
            ),
            BuildFailureKind::Malformed,
            "malformed_output",
            true,
        )
        .with_builder(builder_id));
    }
    // Conflict guard for paths already present in the namespace + total disk preflight.
    let mut existing: BTreeSet<String> = BTreeSet::new();
    let mut total_nar_bytes = 0u64;
    for path in &order {
        let (manifest, _) = resolved.get(path).expect("order covers resolved manifests");
        if let Some(stored) =
            deps.cache
                .lookup_manifest(namespace, path)
                .await
                .map_err(|error| {
                    BuildFailure::new(
                        error,
                        BuildFailureKind::Untrusted,
                        "untrusted_output",
                        false,
                    )
                    .with_builder(builder_id)
                })?
        {
            if stored.manifest.nar_hash != manifest.nar_hash
                || stored.manifest.nar_size != manifest.nar_size
            {
                return Err(BuildFailure::new(
                    NodError::artifact(
                        "cache.conflict",
                        "builder output conflicts with an existing namespace manifest",
                    ),
                    BuildFailureKind::Untrusted,
                    "conflict",
                    false,
                )
                .with_builder(builder_id));
            }
            existing.insert(path.clone());
            continue;
        }
        total_nar_bytes = total_nar_bytes.saturating_add(manifest.nar_size);
    }
    let required = total_nar_bytes
        .saturating_add(total_nar_bytes / 2)
        .saturating_add(config.min_free_bytes);
    if available_bytes < required {
        return Err(BuildFailure::new(
            NodError::artifact(
                "cache.build_through.disk_space",
                format!(
                    "cache storage has {available_bytes} free bytes, requires {required} for built closure"
                ),
            ),
            BuildFailureKind::Disk,
            "disk_preflight",
            false,
        )
        .with_builder(builder_id));
    }
    let storage = deps.cache.ports().storage.clone();
    let mut stats = BuildStats::default();
    let deriver_hash = ArtifactHash::of_bytes(deriver.as_bytes());
    for path in &order {
        if existing.contains(path) {
            continue;
        }
        let (manifest, manifest_hash) = resolved
            .get(path)
            .cloned()
            .expect("order covers resolved manifests");
        let _ = remaining(deadline)?;
        let temp = storage
            .create_temp_file("build-through")
            .await
            .map_err(|error| {
                BuildFailure::new(error, BuildFailureKind::Failed, "io", false)
                    .with_builder(builder_id)
            })?;
        let fetch_result: Result<(), BuildFailure> = async {
            let query = CachePeerChunkQuery {
                request_id: uuid::Uuid::new_v4().to_string(),
                namespace: namespace.clone(),
                store_path: path.clone(),
                manifest_hash,
                chunks: Vec::new(),
            };
            let budget = remaining(deadline)?;
            let mut stream =
                tokio::time::timeout(budget, client.open_chunk_stream(&candidate, query.clone()))
                    .await
                    .map_err(|_| {
                        BuildFailure::new(
                            NodError::timeout("builder chunk stream timed out"),
                            BuildFailureKind::Timeout,
                            "timeout",
                            true,
                        )
                        .with_builder(builder_id)
                    })?
                    .map_err(|error| classify_fetch_error(error, false).with_builder(builder_id))?;
            let mut seen: BTreeSet<u32> = BTreeSet::new();
            let stream_result: Result<(), BuildFailure> = async {
                loop {
                    let budget = remaining(deadline)?;
                    let next = tokio::time::timeout(budget, stream.next_chunk())
                        .await
                        .map_err(|_| {
                            BuildFailure::new(
                                NodError::timeout("builder chunk stream timed out"),
                                BuildFailureKind::Timeout,
                                "timeout",
                                true,
                            )
                            .with_builder(builder_id)
                        })?
                        .map_err(|error| {
                            classify_fetch_error(error, false).with_builder(builder_id)
                        })?;
                    let Some(chunk) = next else {
                        break;
                    };
                    let index = chunk.chunk_index;
                    let Some(descriptor) = manifest.chunks.get(index as usize) else {
                        return Err(BuildFailure::new(
                            NodError::artifact(
                                "cache.build_through.malformed",
                                "builder returned an out-of-range chunk index",
                            ),
                            BuildFailureKind::Malformed,
                            "malformed_output",
                            true,
                        )
                        .with_builder(builder_id));
                    };
                    if !seen.insert(index) {
                        return Err(BuildFailure::new(
                            NodError::artifact(
                                "cache.build_through.malformed",
                                "builder returned a duplicate chunk index",
                            ),
                            BuildFailureKind::Malformed,
                            "malformed_output",
                            true,
                        )
                        .with_builder(builder_id));
                    }
                    if chunk.request_id != query.request_id
                        || chunk.namespace != query.namespace
                        || chunk.store_path != query.store_path
                        || chunk.manifest_hash != query.manifest_hash
                    {
                        return Err(BuildFailure::new(
                            NodError::artifact(
                                "cache.build_through.malformed",
                                "builder chunk metadata does not match the request",
                            ),
                            BuildFailureKind::Malformed,
                            "malformed_output",
                            true,
                        )
                        .with_builder(builder_id));
                    }
                    verify_chunk_against_manifest(
                        descriptor,
                        index,
                        &chunk,
                        limits.max_chunk_bytes,
                    )
                    .map_err(|error| {
                        let kind = match error {
                            ArtifactError::HashMismatch { .. }
                            | ArtifactError::LimitExceeded(_)
                            | ArtifactError::InvalidInput(_) => BuildFailureKind::Malformed,
                            _ => BuildFailureKind::Malformed,
                        };
                        BuildFailure::new(error.into(), kind, "malformed_output", true)
                            .with_builder(builder_id)
                    })?;
                    storage
                        .write_temp_range(&temp, descriptor.offset, &chunk.data)
                        .await
                        .map_err(|error| {
                            BuildFailure::new(error, BuildFailureKind::Failed, "io", false)
                                .with_builder(builder_id)
                        })?;
                }
                Ok(())
            }
            .await;
            let _ = stream.close().await;
            stream_result?;
            if seen.len() != manifest.chunks.len() {
                return Err(BuildFailure::new(
                    NodError::artifact(
                        "cache.build_through.malformed",
                        "builder chunk stream ended before all manifest chunks arrived",
                    ),
                    BuildFailureKind::Malformed,
                    "malformed_output",
                    true,
                )
                .with_builder(builder_id));
            }
            Ok(())
        }
        .await;
        if let Err(failure) = fetch_result {
            let _ = storage.remove_temp_file(&temp).await;
            return Err(failure);
        }
        let mut sigs = manifest.sigs.clone();
        if config.sign_outputs {
            match deps
                .cache
                .signing_signatures(
                    namespace,
                    path,
                    manifest.nar_hash,
                    manifest.nar_size,
                    &manifest.references,
                )
                .await
            {
                Ok(extra) => {
                    for signature in extra {
                        if !sigs.contains(&signature) {
                            sigs.push(signature);
                        }
                    }
                }
                Err(error) => {
                    let _ = storage.remove_temp_file(&temp).await;
                    return Err(BuildFailure::new(
                        error,
                        BuildFailureKind::Failed,
                        "signing_failed",
                        false,
                    )
                    .with_builder(builder_id));
                }
            }
        }
        let push = CachePushRequest {
            namespace: namespace.clone(),
            store_path: path.clone(),
            nar_path: temp.clone(),
            source_compression: CacheCompression::None,
            source_file_hash: None,
            source_file_size: None,
            expected_nar_hash: Some(manifest.nar_hash),
            expected_nar_size: Some(manifest.nar_size),
            references: manifest.references.clone(),
            deriver: manifest.deriver.clone(),
            ca: manifest.ca.clone(),
            sigs,
            provenance: StorePathProvenance {
                builder_node_id: Some(builder_id),
                builder: Some("exec.build".into()),
                derivation: manifest
                    .deriver
                    .clone()
                    .or_else(|| Some(deriver.to_string())),
                inputs_hash: Some(deriver_hash),
                built_at: Some(deps.cache.now()),
                source: Some("build_through".into()),
                metadata: Default::default(),
            },
            context: context.clone(),
        };
        let outcome = deps.cache.push_nar(push).await;
        let _ = storage.remove_temp_file(&temp).await;
        let outcome = outcome.map_err(|error| {
            let code = error_code(&error).to_string();
            let failure = if code.contains("conflict") {
                BuildFailure::new(error, BuildFailureKind::Untrusted, "conflict", false)
            } else if code.contains("hash_mismatch")
                || code.contains("invalid")
                || code.contains("malformed")
            {
                BuildFailure::new(error, BuildFailureKind::Malformed, "malformed_output", true)
            } else if code.contains("trust") || code.contains("signature") {
                BuildFailure::new(error, BuildFailureKind::Untrusted, "untrusted_output", true)
            } else {
                BuildFailure::new(error, BuildFailureKind::Failed, "ingest_failed", false)
            };
            failure.with_builder(builder_id)
        })?;
        stats.manifests = stats
            .manifests
            .saturating_add(if outcome.idempotent { 0 } else { 1 });
        stats.chunks = stats.chunks.saturating_add(manifest.chunks.len() as u64);
        stats.bytes = stats.bytes.saturating_add(manifest.nar_size);
    }
    let entry = deps
        .cache
        .lookup_manifest(namespace, store_path)
        .await
        .map_err(|error| {
            BuildFailure::new(
                error,
                BuildFailureKind::Untrusted,
                "untrusted_output",
                false,
            )
            .with_builder(builder_id)
        })?
        .ok_or_else(|| {
            BuildFailure::new(
                NodError::artifact(
                    "cache.build_through.malformed",
                    "built store path missing from the namespace after ingest",
                ),
                BuildFailureKind::Malformed,
                "malformed_output",
                false,
            )
            .with_builder(builder_id)
        })?;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok((entry, stats, builder_id, latency_ms))
}
