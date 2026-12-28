//! `store_pull`, `store_serve` and `cache_serve` catalog operations.

use std::sync::Arc;
use std::time::Instant;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::governance::{enforce_destructive, DestructiveCheck};
use crate::observability::OperationEvents;
use crate::operations::audit::{record, record_strict};
use crate::operations::OperationsContext;
use nod_domain::artifact::ArtifactHash;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::ports::capability_executor::CapabilityProgressCallback;
use nod_domain::store_path::{
    path_hash_key, validate_nix_store_path, ServedStoreClosure, StoreClosurePullRequest,
    StorePathProgress, StorePathSource as DomainStorePathSource,
};
pub use nod_domain::store_path::{StorePullReport, StoreServeOutput};
use nod_domain::time::now;

/// One ordered store-path pull source (`--source <node-id>=<ticket>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathSource {
    /// Expected source node id (64 lowercase hex Ed25519 public key).
    pub node_id: String,
    /// Iroh endpoint ticket (no credentials).
    pub ticket: String,
}

/// Input for `store_pull`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePullInput {
    /// Ordered sources (`1..=8`, duplicate nodes removed keeping first).
    pub sources: Vec<StorePathSource>,
    /// Root store path to materialize (its full reference closure is pulled).
    pub root: String,
    /// Optional pinned closure digest (64-hex BLAKE3).
    #[serde(default)]
    pub closure_digest: Option<String>,
    /// Optional idempotency key for safe retries.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `store_serve`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreServeInput {
    /// Explicit Nix store root paths to publish for serving.
    #[serde(default)]
    pub roots: Vec<String>,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `cache_serve`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheServeInput {
    /// Cached artifact ids to expose for serving.
    #[serde(default)]
    pub artifact_ids: Vec<String>,
    /// Cached blob hashes to expose for serving.
    #[serde(default)]
    pub hashes: Vec<String>,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `cache_serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheServeOutput {
    /// Cached artifacts exposed for serving.
    pub artifacts: Vec<nod_domain::artifact::ServedArtifact>,
    /// Individual blob hashes exposed for serving.
    pub served_hashes: Vec<ArtifactHash>,
    /// Local Iroh endpoint ticket, when an endpoint is attached.
    #[serde(default)]
    pub source_ticket: Option<String>,
}

fn parse_domain_sources(
    sources: &[StorePathSource],
) -> Result<Vec<DomainStorePathSource>, ApiError> {
    if sources.is_empty() {
        return Err(ApiError::invalid_input(
            "store_pull requires at least one ordered source",
        ));
    }
    let mut parsed = Vec::with_capacity(sources.len());
    for source in sources {
        let node_id = NodeId::parse_hex(&source.node_id).map_err(|error| {
            ApiError::from(nod_domain::store_path::StorePathError::Invalid(format!(
                "sources.node_id: {error}"
            )))
        })?;
        let source = DomainStorePathSource {
            node_id,
            ticket: source.ticket.clone(),
        };
        source.validate().map_err(ApiError::from)?;
        parsed.push(source);
    }
    Ok(parsed)
}

/// Reduces arbitrary failure text to a bounded, control-free, secret-free
/// label for events and audit entries.
fn safe_detail(value: &str) -> String {
    let filtered = value
        .split_whitespace()
        .filter(|token| {
            let lower = token.to_ascii_lowercase();
            !lower.contains("nod-iroh:")
                && !lower.contains("ticket=")
                && !lower.contains("secret")
                && !lower.contains("password")
                && !lower.contains("credential")
        })
        .collect::<Vec<_>>()
        .join(" ");
    let clean: String = filtered
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = clean.trim();
    if trimmed.len() > 256 {
        let mut end = 255;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &trimmed[..end])
    } else {
        trimmed.to_string()
    }
}

fn bounded_progress_message(message: String) -> String {
    if message.chars().count() <= 256 {
        return message;
    }
    let truncated: String = message.chars().take(255).collect();
    format!("{truncated}…")
}

fn progress_percent(event: &StorePathProgress) -> Option<u8> {
    let (done, total) = if event.paths_total > 0 {
        (event.paths_done, event.paths_total)
    } else if event.bytes_total > 0 {
        (event.bytes_done, event.bytes_total)
    } else {
        return None;
    };
    Some((done.saturating_mul(100) / total).min(100) as u8)
}

/// Pulls, verifies and imports a pinned store closure path-by-path over
/// `store-path-v1`, importing only locally missing paths.
pub async fn store_pull(
    ctx: &OperationsContext,
    input: StorePullInput,
) -> Result<StorePullReport, ApiError> {
    store_pull_with_progress(ctx, input, None).await
}

/// Like [`store_pull`] and also forwards safe, bounded progress to a
/// capability progress callback (used by remote capability execution so long
/// pulls keep the coordinator's operation stream alive).
pub async fn store_pull_with_progress(
    ctx: &OperationsContext,
    input: StorePullInput,
    capability_progress: Option<CapabilityProgressCallback>,
) -> Result<StorePullReport, ApiError> {
    let now_ts = now();
    let permit = ctx.authorize(CapabilityId::StorePull.as_str(), &[], now_ts)?;
    ctx.preflight_audit().await?;
    enforce_destructive(DestructiveCheck {
        capability: CapabilityId::StorePull.as_str().to_string(),
        permit,
        approvers: ctx.approvers(),
        computed_plan_hash: None,
        provided_plan_hash: None,
        approval_id: input.approval_id.clone(),
        approval_assertion: ctx.approval_assertion(),
        plan_supported: false,
        now: now_ts,
        approvals: ctx.approvals(),
    })
    .await
    .map_err(ApiError::from)?;
    let app = ctx.app()?;
    validate_nix_store_path(&input.root).map_err(ApiError::from)?;
    let root_hash = path_hash_key(&input.root).map_err(ApiError::from)?;
    let sources = parse_domain_sources(&input.sources)?;
    let closure_digest = match input.closure_digest.as_deref() {
        Some(value) => Some(ArtifactHash::parse_hex(value).map_err(|error| {
            ApiError::from(nod_domain::store_path::StorePathError::Invalid(format!(
                "closure_digest must be 64 lowercase hex characters: {error}"
            )))
        })?),
        None => None,
    };
    let service = app.store_path_service().map_err(ApiError::from)?;
    let events = OperationEvents::start(&app, CapabilityId::StorePull.as_str(), Vec::new());
    let progress_events = events.clone();
    let progress_root_hash = root_hash.clone();
    let progress_capability = capability_progress.clone();
    let progress = Some(Arc::new(move |event: StorePathProgress| {
        if event.validate().is_err() {
            return;
        }
        let message = bounded_progress_message(event.message.clone().unwrap_or_else(|| {
            format!(
                "paths={}/{} bytes={}/{}",
                event.paths_done, event.paths_total, event.bytes_done, event.bytes_total
            )
        }));
        let phase = event.phase.as_str();
        progress_events.progress(None, phase, Some(&message));
        if let Some(callback) = &progress_capability {
            callback(phase, Some(message.as_str()), progress_percent(&event));
        }
        progress_events.emit(Event::StorePathPullProgress {
            phase: phase.to_string(),
            root_hash: Some(progress_root_hash.clone()),
            paths_total: event.paths_total,
            paths_done: event.paths_done,
            bytes_total: event.bytes_total,
            bytes_done: event.bytes_done,
        });
    }) as _);
    let started = Instant::now();
    let request = StoreClosurePullRequest {
        sources,
        root: input.root.clone(),
        closure_digest,
        idempotency_key: input.idempotency_key,
    };
    let result = service
        .pull_closure_controlled(request, ctx.store_path_cancellation(), progress)
        .await
        .map_err(ApiError::from);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(report) => {
            events.emit(Event::StorePathPullCompleted {
                root_hash: root_hash.clone(),
                closure_digest: report.closure_digest.to_hex(),
                source_node_id: report.source_node_id.map(|node| node.to_hex()),
                paths_total: report.paths_total,
                paths_missing: report.paths_missing,
                paths_imported: report.paths_imported,
                paths_already_present: report.paths_already_present,
                bytes_missing: report.bytes_missing,
                bytes_downloaded: report.bytes_downloaded,
                chunks_downloaded: report.chunks_downloaded,
                chunks_reused: report.chunks_reused,
                idempotent_replay: report.idempotent_replay,
            });
            events.finish(true, None);
            record_strict(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "completed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(format!(
                        "store_pull root_hash={} closure_digest={} paths={} imported={} present={} bytes={} chunks={}/{} replay={}",
                        root_hash,
                        report.closure_digest,
                        report.paths_total,
                        report.paths_imported,
                        report.paths_already_present,
                        report.bytes_downloaded,
                        report.chunks_downloaded,
                        report.chunks_reused,
                        report.idempotent_replay
                    )),
            )
            .await?;
        }
        Err(error) => {
            let reason = safe_detail(&error.body.message);
            events.emit(Event::StorePathPullFailed {
                root_hash: root_hash.clone(),
                closure_digest: input
                    .closure_digest
                    .clone()
                    .map(|value| value.to_ascii_lowercase()),
                code: error.body.code.clone(),
                reason: if reason.is_empty() {
                    None
                } else {
                    Some(reason.clone())
                },
            });
            events.finish(false, Some(error.body.code.clone()));
            record(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "failed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(format!(
                        "store_pull failed root_hash={} code={} detail={}",
                        root_hash, error.body.code, reason
                    )),
            )
            .await;
        }
    }
    result
}

/// Publishes explicit Nix store closure roots for core store-path serving.
pub async fn store_serve(
    ctx: &OperationsContext,
    input: StoreServeInput,
) -> Result<StoreServeOutput, ApiError> {
    if input.roots.is_empty() {
        return Err(ApiError::invalid_input(
            "store_serve requires at least one explicit store root",
        ));
    }
    let now_ts = now();
    let permit = ctx.authorize(CapabilityId::StoreServe.as_str(), &[], now_ts)?;
    ctx.preflight_audit().await?;
    enforce_destructive(DestructiveCheck {
        capability: CapabilityId::StoreServe.as_str().to_string(),
        permit,
        approvers: ctx.approvers(),
        computed_plan_hash: None,
        provided_plan_hash: None,
        approval_id: input.approval_id.clone(),
        approval_assertion: ctx.approval_assertion(),
        plan_supported: false,
        now: now_ts,
        approvals: ctx.approvals(),
    })
    .await
    .map_err(ApiError::from)?;
    let app = ctx.app()?;
    let service = app.store_path_service().map_err(ApiError::from)?;
    if !service.options().serve_enabled {
        return Err(ApiError::from(nod_domain::store_path::StorePathError::Denied(
            "store serving is disabled; enable [store.serve].enabled and capabilities.enabled store.serve".into(),
        )));
    }
    if let Some(config) = app.node_config() {
        let capability_enabled = config
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == nod_domain::capability::builtin::STORE_SERVE);
        if !config.store.serve.enabled || !capability_enabled {
            return Err(ApiError::from(nod_domain::store_path::StorePathError::Denied(
                "store serving is disabled; enable [store.serve].enabled and capabilities.enabled store.serve".into(),
            )));
        }
    }
    let events = OperationEvents::start(&app, CapabilityId::StoreServe.as_str(), Vec::new());
    let started = Instant::now();
    let ttl_secs = Some(service.options().cleanup.published_root_ttl_secs);
    let result: Result<(StoreServeOutput, Vec<String>), ApiError> = async {
        let mut roots = Vec::with_capacity(input.roots.len());
        let mut details = Vec::with_capacity(input.roots.len());
        for root in &input.roots {
            validate_nix_store_path(root).map_err(ApiError::from)?;
            let reference = service
                .publish_closure(root, "store-serve", ttl_secs)
                .await
                .map_err(ApiError::from)?;
            let published = service
                .published_roots()
                .into_iter()
                .find(|entry| entry.root == reference.root)
                .ok_or_else(|| {
                    ApiError::from(nod_domain::store_path::StorePathError::Io(
                        "published root registration disappeared".into(),
                    ))
                })?;
            let root_hash = path_hash_key(&reference.root).map_err(ApiError::from)?;
            details.push(format!(
                "{}={}:{}:{}",
                root_hash,
                reference.closure_digest,
                published.path_count,
                published.total_nar_bytes
            ));
            roots.push(ServedStoreClosure {
                root: reference.root,
                closure_digest: reference.closure_digest,
                path_count: published.path_count,
                total_nar_bytes: published.total_nar_bytes,
                signer_node_id: reference.source_node_id,
            });
        }
        Ok((
            StoreServeOutput {
                roots,
                source_ticket: service.options().local_ticket.clone(),
            },
            details,
        ))
    }
    .await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok((output, details)) => {
            events.finish(true, None);
            record_strict(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "completed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(format!(
                        "store_serve roots={} {}",
                        output.roots.len(),
                        details.join(",")
                    )),
            )
            .await?;
            Ok(output)
        }
        Err(error) => {
            events.finish(false, Some(error.body.code.clone()));
            let detail = safe_detail(&error.body.message);
            record(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "failed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(format!(
                        "store_serve failed code={} detail={}",
                        error.body.code, detail
                    )),
            )
            .await;
            Err(error)
        }
    }
}

/// Exposes explicitly named cached artifacts/blobs for serving.
pub async fn cache_serve(
    ctx: &OperationsContext,
    input: CacheServeInput,
) -> Result<CacheServeOutput, ApiError> {
    if input.artifact_ids.is_empty() && input.hashes.is_empty() {
        return Err(ApiError::invalid_input(
            "cache_serve requires explicit artifact ids or blob hashes",
        ));
    }
    let now_ts = now();
    let permit = ctx.authorize(CapabilityId::CacheServe.as_str(), &[], now_ts)?;
    ctx.preflight_audit().await?;
    enforce_destructive(DestructiveCheck {
        capability: CapabilityId::CacheServe.as_str().to_string(),
        permit,
        approvers: ctx.approvers(),
        computed_plan_hash: None,
        provided_plan_hash: None,
        approval_id: input.approval_id.clone(),
        approval_assertion: ctx.approval_assertion(),
        plan_supported: false,
        now: now_ts,
        approvals: ctx.approvals(),
    })
    .await
    .map_err(ApiError::from)?;
    let app = ctx.app()?;
    let service = app.artifact_service().map_err(ApiError::from)?;
    let hashes = input
        .hashes
        .iter()
        .map(|value| ArtifactHash::parse_hex(value).map_err(ApiError::from))
        .collect::<Result<Vec<_>, _>>()?;
    let started = Instant::now();
    let (artifacts, served_hashes) = service
        .serve_cached(&input.artifact_ids, &hashes)
        .await
        .map_err(ApiError::from)?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let detail = format!(
        "cache_serve artifacts={} hashes={}",
        artifacts.len(),
        served_hashes.len()
    );
    record_strict(
        ctx,
        AuditEntry::new("local", AuditOperation::store(), "completed")
            .with_duration_ms(duration_ms)
            .with_actor(Some(ctx.actor()))
            .with_detail(detail),
    )
    .await?;
    Ok(CacheServeOutput {
        artifacts,
        served_hashes,
        source_ticket: service.local_ticket().map(ToOwned::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use crate::context::AppContext;
    use crate::operations::OperationsContext;
    use nod_domain::actor::Actor;
    use nod_domain::errors::NodError;
    use nod_domain::event::Event;
    use nod_domain::governance::{PolicyDocument, PolicySet};
    use nod_domain::host::{BuilderHost, HostEntity};
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::events::EventSink;

    struct NoEvaluator;

    #[async_trait]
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
        ) -> Result<std::path::PathBuf, NodError> {
            Err(NodError::internal("not used"))
        }
    }

    struct NoDeployer;

    #[async_trait]
    impl DeployerPort for NoDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn current_closure(
            &self,
            _: &HostEntity,
        ) -> Result<Option<std::path::PathBuf>, NodError> {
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

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<Event>>,
    }

    impl EventSink for RecordingSink {
        fn emit(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn actor(uid: u32, user: &str) -> Actor {
        Actor {
            uid,
            user: user.to_string(),
            groups: Vec::new(),
            agent: None,
        }
    }

    fn policy(raw: &str) -> Arc<PolicySet> {
        Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str(raw).unwrap(),
        ))
    }

    fn pull_input() -> StorePullInput {
        StorePullInput {
            sources: vec![StorePathSource {
                node_id: "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c".into(),
                ticket: "nod-iroh:v1:test".into(),
            }],
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            closure_digest: None,
            idempotency_key: None,
            approval_id: None,
        }
    }

    #[tokio::test]
    async fn store_pull_policy_default_deny_and_approval_required() {
        let deny = OperationsContext::bare(".")
            .with_actor(actor(1000, "alice"))
            .with_policy(Some(policy("version = 1\ndefault = \"deny\"\n")));
        let error = store_pull(&deny, pull_input()).await.unwrap_err();
        assert_eq!(error.body.code, "policy.denied");

        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let require = OperationsContext::new(Arc::new(app), ".")
            .with_actor(actor(1000, "alice"))
            .with_policy(Some(policy(
                "version = 1\ndefault = \"deny\"\napprovers = [\"user:approver\"]\n[[rules]]\nid = \"pull\"\nactors = [\"user:alice\"]\ncapabilities = [\"store_pull\"]\neffect = \"require_approval\"\n",
            )));
        let error = store_pull(&require, pull_input()).await.unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
    }

    #[tokio::test]
    async fn store_pull_validates_sources_and_closure_digest_before_service_lookup() {
        let sink = Arc::new(RecordingSink::default());
        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_event_sink(sink);
        let allow = OperationsContext::new(Arc::new(app), ".")
            .with_actor(actor(1000, "alice"))
            .with_policy(Some(policy("version = 1\ndefault = \"allow\"\n")));
        let mut input = pull_input();
        input.closure_digest = Some("not-a-digest".into());
        let error = store_pull(&allow, input).await.unwrap_err();
        assert_eq!(error.body.code, "store.invalid");
        assert_eq!(error.body.kind, crate::contract::ErrorKind::InvalidInput);

        let mut bad_source = pull_input();
        bad_source.sources[0].node_id = "not-a-node-id".into();
        let error = store_pull(&allow, bad_source).await.unwrap_err();
        assert_eq!(error.body.code, "store.invalid");

        let mut empty_sources = pull_input();
        empty_sources.sources.clear();
        let error = store_pull(&allow, empty_sources).await.unwrap_err();
        assert_eq!(error.body.code, "invalid_input");

        let error = store_serve(&allow, StoreServeInput::default())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "invalid_input");
    }

    #[tokio::test]
    async fn store_serve_policy_default_deny_and_approval_required() {
        let deny = OperationsContext::bare(".")
            .with_actor(actor(1000, "alice"))
            .with_policy(Some(policy("version = 1\ndefault = \"deny\"\n")));
        let error = store_serve(
            &deny,
            StoreServeInput {
                roots: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()],
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.denied");

        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        let require = OperationsContext::new(Arc::new(app), ".")
            .with_actor(actor(1000, "alice"))
            .with_policy(Some(policy(
                "version = 1\ndefault = \"deny\"\napprovers = [\"user:approver\"]\n[[rules]]\nid = \"serve\"\nactors = [\"user:alice\"]\ncapabilities = [\"store_serve\"]\neffect = \"require_approval\"\n",
            )));
        let error = store_serve(
            &require,
            StoreServeInput {
                roots: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()],
                approval_id: Some(uuid::Uuid::new_v4().to_string()),
            },
        )
        .await
        .unwrap_err();
        // Missing/unusable approval store still refuses before touching state.
        assert!(
            error.body.code == "approval.invalid"
                || error.body.code == "policy.approval_invalid"
                || error.body.code == "policy.approval_required"
                || error.body.code == "approval.unavailable",
            "unexpected error: {:?}",
            error.body
        );
    }

    #[tokio::test]
    async fn cache_serve_requires_explicit_targets() {
        let ctx = OperationsContext::bare(".");
        let error = cache_serve(&ctx, CacheServeInput::default())
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "invalid_input");
    }
}
