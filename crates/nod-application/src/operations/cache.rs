//! `cache_*` catalog operations over the application cache service.

use std::path::PathBuf;
use std::time::Instant;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cache::{
    CacheDeleteRequest, CacheExportRequest, CacheGcRequest, CacheKeyRetireRequest,
    CacheKeyRevokeRequest, CacheKeyRotateRequest, CacheNixPushRequest, CacheOperationContext,
    CachePinKind, CachePinRequest, CachePushOutcome, CacheRebuildRequest, CacheRepairRequest,
    CacheScrubRequest, CacheUnpinRequest, CacheVerifyRequest,
};
use crate::cache_peer::{CacheFetchRequest, CachePeersRequest, CachePrefetchRequest};
use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::governance::{enforce_destructive, DestructiveCheck};
use crate::observability::OperationEvents;
use crate::operations::OperationsContext;
use nod_domain::cache::keys::CacheKeysReport;
use nod_domain::cache::model::{
    CacheDeleteReport, CacheExportReport, CacheGcReport, CachePinReport, CacheRebuildReport,
    CacheStatus, CacheVerifyReport,
};
use nod_domain::cache::peer::{
    CacheFetchReport, CachePeersReport, CachePrefetchReport, CachePrefetchTarget,
};
use nod_domain::cache::scrub::{CacheRepairReport, CacheScrubReport};
use nod_domain::cache::CacheNamespace;
use nod_domain::time::now;

/// Input for `cache_status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheStatusInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
}

/// Input for `cache_peers`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeersInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
}

/// Input for `cache_fetch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheFetchInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Root Nix store path to fetch and import.
    pub store_path: String,
    /// Optional derivation store path hint used by policy-gated build-through.
    #[serde(default)]
    pub deriver: Option<String>,
    /// Fetch the complete reference closure (default true).
    #[serde(default = "default_true")]
    pub closure: bool,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_keys`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheKeysInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
}

/// Input for `cache_key_rotate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheKeyRotateInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// New primary signing key id (must be loaded by the signer).
    pub new_key: String,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_key_retire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheKeyRetireInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Active non-primary signing key id to retire.
    pub key: String,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_key_revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheKeyRevokeInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Key id/trusted Nix key name to revoke.
    pub key_name: String,
    /// Optional pinned public key (`<name>:<base64>`).
    #[serde(default)]
    pub public_key: Option<String>,
    /// Safe revocation reason label.
    #[serde(default = "default_revoke_reason")]
    pub reason: String,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

fn default_revoke_reason() -> String {
    "revoked".to_string()
}

/// Input for `cache_prefetch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePrefetchInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Root Nix store paths to prefetch.
    pub paths: Vec<String>,
    /// Prefetch each path's full reference closure (default true).
    #[serde(default = "default_true")]
    pub closure: bool,
    /// Prefetch target (`store` or `tier1b`; default `store`).
    #[serde(default = "default_prefetch_target")]
    pub target: String,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

fn default_prefetch_target() -> String {
    "store".to_string()
}

/// Input for `cache_push`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePushInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Nix store paths to push into the cache.
    pub paths: Vec<String>,
    /// Push each path's full reference closure.
    #[serde(default)]
    pub closure: bool,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `cache_push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePushOutput {
    /// Namespace pushed into.
    pub namespace: CacheNamespace,
    /// Per-path push outcomes.
    pub pushes: Vec<CachePushOutcome>,
}

/// Input for `cache_verify`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheVerifyInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional subset of store paths (empty = all).
    #[serde(default)]
    pub store_paths: Vec<String>,
    /// Whether to verify cached HTTP variants too.
    #[serde(default = "default_true")]
    pub verify_variants: bool,
}

fn default_true() -> bool {
    true
}

/// Input for `cache_scrub`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheScrubInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional subset of store paths (empty = all).
    #[serde(default)]
    pub store_paths: Vec<String>,
    /// Whether to verify cached HTTP variants too (default true).
    #[serde(default = "default_true")]
    pub verify_variants: bool,
}

/// Input for `cache_repair`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheRepairInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional subset of store paths (empty = all).
    #[serde(default)]
    pub store_paths: Vec<String>,
    /// Whether to verify cached HTTP variants too (default true).
    #[serde(default = "default_true")]
    pub verify_variants: bool,
    /// Report planned actions without mutating storage/index.
    #[serde(default)]
    pub dry_run: bool,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_gc`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheGcInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Plan only without deleting metadata/objects.
    #[serde(default)]
    pub dry_run: bool,
    /// Optional grace period override in seconds.
    #[serde(default)]
    pub grace_secs: Option<u64>,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_pin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePinInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Store path to pin.
    pub store_path: String,
    /// Pin the full reference closure.
    #[serde(default = "default_true")]
    pub closure: bool,
    /// Owner label (defaults to actor label).
    #[serde(default)]
    pub owner: Option<String>,
    /// Pin kind (`manual`, `generation`, `rollout`, `desired_state`).
    #[serde(default = "default_pin_kind")]
    pub kind: String,
    /// Optional TTL in seconds.
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

fn default_pin_kind() -> String {
    "manual".to_string()
}

/// Input for `cache_unpin`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheUnpinInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Pin ids to remove.
    #[serde(default)]
    pub ids: Vec<Uuid>,
    /// Remove pins for this store path.
    #[serde(default)]
    pub store_path: Option<String>,
    /// Remove pins owned by this owner.
    #[serde(default)]
    pub owner: Option<String>,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheExportInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Destination directory for exported metadata/objects.
    pub destination: PathBuf,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_delete`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheDeleteInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Store paths to delete.
    #[serde(default)]
    pub store_paths: Vec<String>,
    /// Delete the entire namespace.
    #[serde(default)]
    pub delete_namespace: bool,
    /// Safe reason label recorded in tombstones.
    #[serde(default = "default_delete_reason")]
    pub reason: String,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

fn default_delete_reason() -> String {
    "delete".to_string()
}

/// Input for `cache_rebuild_index`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheRebuildInput {
    /// Namespace (defaults to the runtime namespace).
    #[serde(default)]
    pub namespace: Option<String>,
    /// Reset the namespace's index entries before repopulating.
    #[serde(default)]
    pub reset: bool,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

fn cache_context(ctx: &OperationsContext, run_id: &str) -> CacheOperationContext {
    CacheOperationContext::from_actor(Some(ctx.actor()), Some(run_id.to_string()))
}

async fn authorize_cache(
    ctx: &OperationsContext,
    capability: CapabilityId,
    approval_id: Option<String>,
    mutating: bool,
) -> Result<(), ApiError> {
    let now_ts = now();
    let permit = ctx.authorize(capability.as_str(), &[], now_ts)?;
    if mutating {
        ctx.preflight_audit().await?;
        enforce_destructive(DestructiveCheck {
            capability: capability.as_str().to_string(),
            permit,
            approvers: ctx.approvers(),
            computed_plan_hash: None,
            provided_plan_hash: None,
            approval_id,
            approval_assertion: ctx.approval_assertion(),
            plan_supported: false,
            now: now_ts,
            approvals: ctx.approvals(),
        })
        .await
        .map_err(ApiError::from)?;
    }
    Ok(())
}

fn resolve_namespace(
    ctx: &OperationsContext,
    explicit: Option<&str>,
) -> Result<CacheNamespace, ApiError> {
    let app = ctx.app()?;
    app.resolve_cache_namespace(explicit)
        .map_err(ApiError::from)
}

/// Reads namespace cache status.
pub async fn cache_status(
    ctx: &OperationsContext,
    input: CacheStatusInput,
) -> Result<CacheStatus, ApiError> {
    authorize_cache(ctx, CapabilityId::CacheStatus, None, false).await?;
    let app = ctx.app()?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let listen = app.cache_http_listen();
    if let Some(peer) = app.cache_peer_service_opt() {
        return peer
            .status(&namespace, listen)
            .await
            .map_err(ApiError::from);
    }
    let service = app.cache_service().map_err(ApiError::from)?;
    service
        .status(&namespace, listen)
        .await
        .map_err(ApiError::from)
}

/// Lists configured trusted cache peers, namespace grants and TTL-bound
/// availability hints for a namespace.
pub async fn cache_peers(
    ctx: &OperationsContext,
    input: CachePeersInput,
) -> Result<CachePeersReport, ApiError> {
    authorize_cache(ctx, CapabilityId::CachePeers, None, false).await?;
    let app = ctx.app()?;
    let service = app.cache_peer_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    service
        .peers(CachePeersRequest { namespace })
        .await
        .map_err(ApiError::from)
}

/// Fetches, verifies and imports one cached store path/closure from authorized
/// peers or explicit upstream HTTP caches.
pub async fn cache_fetch(
    ctx: &OperationsContext,
    input: CacheFetchInput,
) -> Result<CacheFetchReport, ApiError> {
    if input.store_path.trim().is_empty() {
        return Err(ApiError::invalid_input(
            "cache_fetch requires a non-empty store_path",
        ));
    }
    authorize_cache(
        ctx,
        CapabilityId::CacheFetch,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_peer_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheFetch.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .fetch_with_deriver(
            CacheFetchRequest {
                namespace,
                store_path: input.store_path,
                closure: input.closure,
                context,
            },
            input.deriver.as_deref(),
        )
        .await;
    match &result {
        Ok(report) => events.finish(
            true,
            Some(format!("imported {}", report.imported_paths.len())),
        ),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Explicitly prefetches store paths/closures into the local store or the
/// configured bounded Tier 1b peer cache under policy, audit and events.
pub async fn cache_prefetch(
    ctx: &OperationsContext,
    input: CachePrefetchInput,
) -> Result<CachePrefetchReport, ApiError> {
    if input.paths.is_empty() {
        return Err(ApiError::invalid_input(
            "cache_prefetch requires at least one store path",
        ));
    }
    let target = CachePrefetchTarget::parse(&input.target)
        .map_err(|error| ApiError::invalid_input(error.to_string()))?;
    authorize_cache(
        ctx,
        CapabilityId::CachePrefetch,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_peer_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CachePrefetch.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .prefetch(CachePrefetchRequest {
            namespace,
            store_paths: input.paths,
            closure: input.closure,
            target,
            context,
        })
        .await;
    match &result {
        Ok(report) => events.finish(
            true,
            Some(format!(
                "prefetched {} manifest(s), {} chunk(s)",
                report.manifests, report.chunks_admitted
            )),
        ),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Lists cache signing-key lifecycle and revocations for a namespace.
pub async fn cache_keys(
    ctx: &OperationsContext,
    input: CacheKeysInput,
) -> Result<CacheKeysReport, ApiError> {
    authorize_cache(ctx, CapabilityId::CacheKeys, None, false).await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    service.keys(&namespace).await.map_err(ApiError::from)
}

/// Starts signing-key rotation overlap with a new primary key.
pub async fn cache_key_rotate(
    ctx: &OperationsContext,
    input: CacheKeyRotateInput,
) -> Result<CacheKeysReport, ApiError> {
    if input.new_key.trim().is_empty() {
        return Err(ApiError::invalid_input(
            "cache_key_rotate requires a non-empty new_key",
        ));
    }
    authorize_cache(
        ctx,
        CapabilityId::CacheKeyRotate,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheKeyRotate.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .rotate_key(CacheKeyRotateRequest {
            namespace,
            new_key: input.new_key,
            context,
        })
        .await;
    match &result {
        Ok(report) => events.finish(
            true,
            Some(format!("active keys: {}", report.active_keys.join(","))),
        ),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Retires an active non-primary signing key after rotation overlap.
pub async fn cache_key_retire(
    ctx: &OperationsContext,
    input: CacheKeyRetireInput,
) -> Result<CacheKeysReport, ApiError> {
    if input.key.trim().is_empty() {
        return Err(ApiError::invalid_input(
            "cache_key_retire requires a non-empty key",
        ));
    }
    authorize_cache(
        ctx,
        CapabilityId::CacheKeyRetire,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheKeyRetire.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .retire_key(CacheKeyRetireRequest {
            namespace,
            key: input.key,
            context,
        })
        .await;
    match &result {
        Ok(report) => events.finish(
            true,
            Some(format!("active keys: {}", report.active_keys.join(","))),
        ),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Revokes a key id/trusted Nix key for a namespace (fail-closed).
pub async fn cache_key_revoke(
    ctx: &OperationsContext,
    input: CacheKeyRevokeInput,
) -> Result<CacheKeysReport, ApiError> {
    if input.key_name.trim().is_empty() {
        return Err(ApiError::invalid_input(
            "cache_key_revoke requires a non-empty key_name",
        ));
    }
    authorize_cache(
        ctx,
        CapabilityId::CacheKeyRevoke,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheKeyRevoke.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .revoke_key(CacheKeyRevokeRequest {
            namespace,
            key_name: input.key_name,
            public_key: input.public_key,
            reason: input.reason,
            context,
        })
        .await;
    match &result {
        Ok(report) => events.finish(
            true,
            Some(format!("revoked keys: {}", report.revoked_keys.len())),
        ),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Pushes Nix store paths into the cache.
pub async fn cache_push(
    ctx: &OperationsContext,
    input: CachePushInput,
) -> Result<CachePushOutput, ApiError> {
    if input.paths.is_empty() {
        return Err(ApiError::invalid_input(
            "cache_push requires at least one store path",
        ));
    }
    authorize_cache(
        ctx,
        CapabilityId::CachePush,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CachePush.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let started = Instant::now();
    let mut pushes = Vec::new();
    let result: Result<_, ApiError> = async {
        for path in &input.paths {
            events.progress(None, "push", Some("pushing store path"));
            let outcomes = service
                .push_nix_store(CacheNixPushRequest {
                    namespace: namespace.clone(),
                    root: path.clone(),
                    closure: input.closure,
                    context: context.clone(),
                })
                .await?;
            pushes.extend(outcomes);
        }
        Ok(CachePushOutput {
            namespace: namespace.clone(),
            pushes,
        })
    }
    .await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    let _ = duration_ms;
    result
}

/// Verifies cache manifests/chunks/variants.
pub async fn cache_verify(
    ctx: &OperationsContext,
    input: CacheVerifyInput,
) -> Result<CacheVerifyReport, ApiError> {
    authorize_cache(ctx, CapabilityId::CacheVerify, None, false).await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheVerify.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .verify(CacheVerifyRequest {
            namespace,
            store_paths: input.store_paths,
            verify_variants: input.verify_variants,
            context,
        })
        .await;
    match &result {
        Ok(report) => events.finish(report.ok, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Runs a non-destructive cache scrub/integrity scan.
pub async fn cache_scrub(
    ctx: &OperationsContext,
    input: CacheScrubInput,
) -> Result<CacheScrubReport, ApiError> {
    authorize_cache(ctx, CapabilityId::CacheScrub, None, false).await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheScrub.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .scrub(CacheScrubRequest {
            namespace,
            store_paths: input.store_paths,
            verify_variants: input.verify_variants,
            context,
        })
        .await;
    match &result {
        Ok(report) => events.finish(report.ok, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Plans or executes cache repair/self-heal.
pub async fn cache_repair(
    ctx: &OperationsContext,
    input: CacheRepairInput,
) -> Result<CacheRepairReport, ApiError> {
    authorize_cache(
        ctx,
        CapabilityId::CacheRepair,
        input.approval_id.clone(),
        !input.dry_run,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheRepair.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .repair(CacheRepairRequest {
            namespace,
            store_paths: input.store_paths,
            verify_variants: input.verify_variants,
            dry_run: input.dry_run,
            context,
        })
        .await;
    match &result {
        Ok(report) => events.finish(report.dry_run || report.ok, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Plans or executes closure-aware cache GC.
pub async fn cache_gc(
    ctx: &OperationsContext,
    input: CacheGcInput,
) -> Result<CacheGcReport, ApiError> {
    authorize_cache(
        ctx,
        CapabilityId::CacheGc,
        input.approval_id.clone(),
        !input.dry_run,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheGc.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .gc(CacheGcRequest {
            namespace,
            dry_run: input.dry_run,
            grace_secs: input.grace_secs,
            context,
        })
        .await;
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Creates a cache pin.
pub async fn cache_pin(
    ctx: &OperationsContext,
    input: CachePinInput,
) -> Result<CachePinReport, ApiError> {
    let kind = CachePinKind::parse(&input.kind)
        .map_err(|error| ApiError::invalid_input(error.to_string()))?;
    if kind == CachePinKind::PendingUpload {
        return Err(ApiError::invalid_input(
            "pending_upload pins are managed by upload transactions",
        ));
    }
    authorize_cache(ctx, CapabilityId::CachePin, input.approval_id.clone(), true).await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CachePin.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .pin(CachePinRequest {
            namespace,
            store_path: input.store_path,
            closure: input.closure,
            owner: input.owner,
            kind,
            ttl_secs: input.ttl_secs,
            context,
        })
        .await;
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Removes cache pins.
pub async fn cache_unpin(
    ctx: &OperationsContext,
    input: CacheUnpinInput,
) -> Result<CachePinReport, ApiError> {
    if input.ids.is_empty() && input.store_path.is_none() && input.owner.is_none() {
        return Err(ApiError::invalid_input(
            "cache_unpin requires pin ids, a store path or an owner",
        ));
    }
    authorize_cache(
        ctx,
        CapabilityId::CacheUnpin,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheUnpin.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .unpin(CacheUnpinRequest {
            namespace,
            ids: input.ids,
            store_path: input.store_path,
            owner: input.owner,
            context,
        })
        .await;
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result.map_err(ApiError::from)
}

/// Exports namespace metadata and objects.
pub async fn cache_export(
    ctx: &OperationsContext,
    input: CacheExportInput,
) -> Result<CacheExportReport, ApiError> {
    if input.destination.as_os_str().is_empty() {
        return Err(ApiError::invalid_input("cache_export destination is empty"));
    }
    authorize_cache(
        ctx,
        CapabilityId::CacheExport,
        input.approval_id.clone(),
        false,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheExport.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let destination = input.destination;
    let result = service
        .export(CacheExportRequest {
            namespace: namespace.clone(),
            destination: destination.clone(),
            context,
        })
        .await;
    let result = match result {
        Ok(report) => match app.cache_peer_service_opt() {
            Some(peer) => peer
                .export_peer_cache(&namespace, &destination)
                .await
                .map(|_| report)
                .map_err(ApiError::from),
            None => Ok(report),
        },
        Err(error) => Err(ApiError::from(error)),
    };
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result
}

/// Deletes cache paths or a whole namespace.
pub async fn cache_delete(
    ctx: &OperationsContext,
    input: CacheDeleteInput,
) -> Result<CacheDeleteReport, ApiError> {
    if input.store_paths.is_empty() && !input.delete_namespace {
        return Err(ApiError::invalid_input(
            "cache_delete requires store paths or delete_namespace",
        ));
    }
    authorize_cache(
        ctx,
        CapabilityId::CacheDelete,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheDelete.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .delete(CacheDeleteRequest {
            namespace: namespace.clone(),
            store_paths: input.store_paths,
            delete_namespace: input.delete_namespace,
            reason: input.reason,
            context,
        })
        .await;
    let result = match result {
        Ok(report) => {
            if input.delete_namespace {
                if let Some(peer) = app.cache_peer_service_opt() {
                    let _ = peer.clear_peer_cache_namespace(&namespace).await;
                }
            }
            Ok(report)
        }
        Err(error) => Err(ApiError::from(error)),
    };
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result
}

/// Rebuilds the embedded metadata index from storage.
pub async fn cache_rebuild_index(
    ctx: &OperationsContext,
    input: CacheRebuildInput,
) -> Result<CacheRebuildReport, ApiError> {
    authorize_cache(
        ctx,
        CapabilityId::CacheRebuildIndex,
        input.approval_id.clone(),
        true,
    )
    .await?;
    let app = ctx.app()?;
    let service = app.cache_service().map_err(ApiError::from)?;
    let namespace = resolve_namespace(ctx, input.namespace.as_deref())?;
    let events = OperationEvents::start(&app, CapabilityId::CacheRebuildIndex.as_str(), Vec::new());
    let context = cache_context(ctx, &events.run_id().to_string());
    let result = service
        .rebuild_index(CacheRebuildRequest {
            namespace: namespace.clone(),
            reset: input.reset,
            context,
        })
        .await;
    let result = match result {
        Ok(mut report) => {
            if let Some(peer) = app.cache_peer_service_opt() {
                if let Ok(peer_report) = peer.rebuild_peer_cache_namespace(&namespace).await {
                    report.invalid_objects = report
                        .invalid_objects
                        .saturating_add(peer_report.corruptions);
                }
            }
            Ok(report)
        }
        Err(error) => Err(ApiError::from(error)),
    };
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::AppContext;
    use crate::operations::OperationsContext;
    use nod_domain::actor::Actor;
    use nod_domain::errors::NodError;
    use nod_domain::governance::{PolicyDocument, PolicySet};
    use nod_domain::host::{BuilderHost, HostEntity};
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use std::path::Path;
    use std::sync::Arc;

    struct NoEvaluator;
    #[async_trait::async_trait]
    impl EvaluatorPort for NoEvaluator {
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
    struct NoDeployer;
    #[async_trait::async_trait]
    impl DeployerPort for NoDeployer {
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

    fn actor() -> Actor {
        Actor {
            uid: 1000,
            user: "alice".into(),
            groups: Vec::new(),
            agent: None,
        }
    }

    #[tokio::test]
    async fn cache_operations_enforce_policy_and_approval() {
        let deny = OperationsContext::bare(".")
            .with_actor(actor())
            .with_policy(Some(Arc::new(PolicySet::from_document(
                PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n").unwrap(),
            ))));
        let error = cache_status(&deny, CacheStatusInput::default())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "policy.denied");

        let require = OperationsContext::new(
            Arc::new(AppContext::new(
                Arc::new(NoEvaluator),
                Arc::new(NoDeployer),
                Arc::new(NoDeployer),
            )),
            ".",
        )
        .with_actor(actor())
        .with_policy(Some(Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 1\ndefault = \"deny\"\napprovers = [\"user:approver\"]\n[[rules]]\nid = \"push\"\nactors = [\"user:alice\"]\ncapabilities = [\"cache_push\"]\neffect = \"require_approval\"\n[[rules]]\nid = \"prefetch\"\nactors = [\"user:alice\"]\ncapabilities = [\"cache_prefetch\"]\neffect = \"require_approval\"\n[[rules]]\nid = \"rotate\"\nactors = [\"user:alice\"]\ncapabilities = [\"cache_key_rotate\"]\neffect = \"require_approval\"\n[[rules]]\nid = \"revoke\"\nactors = [\"user:alice\"]\ncapabilities = [\"cache_key_revoke\"]\neffect = \"require_approval\"\n[[rules]]\nid = \"repair\"\nactors = [\"user:alice\"]\ncapabilities = [\"cache_repair\"]\neffect = \"require_approval\"\n",
            )
            .unwrap(),
        ))));
        let error = cache_push(
            &require,
            CachePushInput {
                namespace: None,
                paths: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()],
                closure: false,
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
        let error = cache_prefetch(
            &require,
            CachePrefetchInput {
                namespace: None,
                paths: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()],
                closure: true,
                target: "tier1b".into(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
        let error = cache_prefetch(
            &deny,
            CachePrefetchInput {
                namespace: None,
                paths: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()],
                closure: true,
                target: "store".into(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.denied");
        let error = cache_key_rotate(
            &require,
            CacheKeyRotateInput {
                namespace: None,
                new_key: "key-new-2".into(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
        let error = cache_key_revoke(
            &require,
            CacheKeyRevokeInput {
                namespace: None,
                key_name: "key-old-1".into(),
                public_key: None,
                reason: "revoked".into(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
        let error = cache_key_retire(
            &deny,
            CacheKeyRetireInput {
                namespace: None,
                key: "key-old-1".into(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.denied");
        let error = cache_scrub(&deny, CacheScrubInput::default())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "policy.denied");
        let error = cache_repair(
            &require,
            CacheRepairInput {
                namespace: None,
                store_paths: Vec::new(),
                verify_variants: true,
                dry_run: false,
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
    }
}
