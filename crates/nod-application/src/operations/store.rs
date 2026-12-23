//! `store_pull`, `store_serve` and `cache_serve` catalog operations.

use std::sync::Arc;
use std::time::Instant;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifacts::ArtifactPullRequest;
use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::governance::{enforce_destructive, DestructiveCheck};
use crate::observability::OperationEvents;
use crate::operations::audit::{record, record_strict};
use crate::operations::OperationsContext;
use nod_domain::artifact::{
    ArtifactCancellation, ArtifactHash, ArtifactManifest, ArtifactProgress, ArtifactPullReport,
    ArtifactSource, ServedArtifact,
};
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::time::now;

/// Input for `store_pull`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePullInput {
    /// Source ticket (Iroh endpoint ticket) or HTTP cache base URL.
    pub source: String,
    /// Optional explicit source transport (`iroh` or `http`); inferred when omitted.
    #[serde(default)]
    pub transport: Option<String>,
    /// Inline signed artifact manifest.
    #[serde(default)]
    pub manifest: Option<ArtifactManifest>,
    /// Hash of the canonical signed manifest blob to fetch from the source.
    #[serde(default)]
    pub manifest_hash: Option<String>,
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
    /// Explicit Nix store paths to export and expose for serving.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Optional artifact id override (only with a single path).
    #[serde(default)]
    pub artifact_id: Option<String>,
    /// Approval id when policy requires one.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `store_serve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreServeOutput {
    /// Signed manifests stored and allowed for serving.
    pub artifacts: Vec<ServedArtifact>,
    /// Local Iroh endpoint ticket, when an endpoint is attached.
    #[serde(default)]
    pub source_ticket: Option<String>,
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
    pub artifacts: Vec<ServedArtifact>,
    /// Individual blob hashes exposed for serving.
    pub served_hashes: Vec<ArtifactHash>,
    /// Local Iroh endpoint ticket, when an endpoint is attached.
    #[serde(default)]
    pub source_ticket: Option<String>,
}

/// Pulls, verifies and imports a content-addressed artifact/store closure.
pub async fn store_pull(
    ctx: &OperationsContext,
    input: StorePullInput,
) -> Result<ArtifactPullReport, ApiError> {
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
    let service = app.artifact_service().map_err(ApiError::from)?;
    let source = ArtifactSource::resolve(&input.source, input.transport.as_deref())?;
    let manifest_hash = match input.manifest_hash.as_deref() {
        Some(value) => Some(ArtifactHash::parse_hex(value)?),
        None => None,
    };
    let events = OperationEvents::start(&app, CapabilityId::StorePull.as_str(), Vec::new());
    let progress_events = events.clone();
    let progress = Some(Arc::new(move |event: ArtifactProgress| {
        let message = event.message.clone().unwrap_or_else(|| {
            format!(
                "chunk={} {}/{}",
                event.chunk_index.unwrap_or(0),
                event.bytes_done,
                event.bytes_total
            )
        });
        progress_events.progress(None, &event.phase, Some(&message));
    }) as _);
    let started = Instant::now();
    let request = ArtifactPullRequest {
        source,
        manifest: input.manifest,
        manifest_hash,
        idempotency_key: input.idempotency_key,
        cancellation: ArtifactCancellation::new(),
        progress,
    };
    let result = service.pull(request).await.map_err(ApiError::from);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(report) => {
            events.finish(true, None);
            record_strict(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "completed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(format!(
                        "store_pull artifact={} content_hash={} chunks={}/{} bytes={}",
                        report.artifact_id,
                        report.content_hash,
                        report.chunks_downloaded,
                        report.chunks_total,
                        report.bytes_downloaded
                    )),
            )
            .await?;
        }
        Err(error) => {
            events.finish(false, Some(error.to_string()));
            record(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "failed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(error.to_string()),
            )
            .await;
        }
    }
    result
}

/// Exports explicit Nix store closures and registers them for serving.
pub async fn store_serve(
    ctx: &OperationsContext,
    input: StoreServeInput,
) -> Result<StoreServeOutput, ApiError> {
    if input.paths.is_empty() {
        return Err(ApiError::invalid_input(
            "store_serve requires at least one explicit store path",
        ));
    }
    if input.artifact_id.is_some() && input.paths.len() > 1 {
        return Err(ApiError::invalid_input(
            "artifact_id may only be set when serving a single store path",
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
    let service = app.artifact_service().map_err(ApiError::from)?;
    let events = OperationEvents::start(&app, CapabilityId::StoreServe.as_str(), Vec::new());
    let progress_events = events.clone();
    let progress = Some(Arc::new(move |event: ArtifactProgress| {
        let message = event.message.clone().unwrap_or_else(|| {
            format!(
                "chunk={} {}/{}",
                event.chunk_index.unwrap_or(0),
                event.bytes_done,
                event.bytes_total
            )
        });
        progress_events.progress(None, &event.phase, Some(&message));
    }) as _);
    let started = Instant::now();
    let result: Result<StoreServeOutput, ApiError> = async {
        let mut artifacts = Vec::new();
        for path in &input.paths {
            let artifact = service
                .export_store_path(path, input.artifact_id.clone(), true, progress.clone())
                .await?;
            artifacts.push(artifact);
        }
        Ok(StoreServeOutput {
            artifacts,
            source_ticket: service.local_ticket().map(ToOwned::to_owned),
        })
    }
    .await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(output) => {
            events.finish(true, None);
            let detail = output
                .artifacts
                .iter()
                .map(|artifact| format!("{}={}", artifact.artifact_id, artifact.content_hash))
                .collect::<Vec<_>>()
                .join(",");
            record_strict(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "completed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(format!("store_serve {detail}")),
            )
            .await?;
        }
        Err(error) => {
            events.finish(false, Some(error.to_string()));
            record(
                ctx,
                AuditEntry::new("local", AuditOperation::store(), "failed")
                    .with_duration_ms(duration_ms)
                    .with_actor(Some(ctx.actor()))
                    .with_detail(error.to_string()),
            )
            .await;
        }
    }
    result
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
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use async_trait::async_trait;

    use crate::artifacts::test_support::operation_service;
    use crate::context::AppContext;
    use crate::operations::OperationsContext;
    use nod_domain::actor::Actor;
    use nod_domain::audit::AuditEntry;
    use nod_domain::errors::NodError;
    use nod_domain::event::Event;
    use nod_domain::governance::{PolicyDocument, PolicySet};
    use nod_domain::host::{BuilderHost, HostEntity};
    use nod_domain::ports::approval_store::{
        Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
    };
    use nod_domain::ports::audit_store::AuditStorePort;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::events::EventSink;
    use nod_domain::time::now;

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
        ) -> Result<PathBuf, NodError> {
            Err(NodError::internal("not used"))
        }
    }

    struct NoDeployer;

    #[async_trait]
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

    #[derive(Default)]
    struct RecordingAudit {
        entries: Mutex<Vec<AuditEntry>>,
    }

    #[async_trait]
    impl AuditStorePort for RecordingAudit {
        async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
            self.entries.lock().unwrap().push(entry);
            Ok(())
        }

        async fn entries(
            &self,
            _host: Option<String>,
            _limit: Option<usize>,
        ) -> Result<Vec<AuditEntry>, NodError> {
            Ok(self.entries.lock().unwrap().clone())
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

    #[derive(Default)]
    struct MemoryApprovals {
        approvals: Mutex<Vec<Approval>>,
    }

    #[async_trait]
    impl ApprovalStorePort for MemoryApprovals {
        async fn create(&self, approval: Approval) -> Result<(), NodError> {
            self.approvals.lock().unwrap().push(approval);
            Ok(())
        }

        async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
            let mut approvals = self.approvals.lock().unwrap();
            let approval = approvals
                .iter_mut()
                .find(|entry| entry.id == check.approval_id)
                .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
            nod_domain::ports::approval_store::validate_approval(approval, &check)?;
            approval.used_at = Some(check.now);
            Ok(approval.clone())
        }

        async fn list(&self) -> Result<Vec<Approval>, NodError> {
            Ok(self.approvals.lock().unwrap().clone())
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
            source: "nod-iroh:v1:test".into(),
            transport: None,
            manifest: None,
            manifest_hash: Some("a".repeat(64)),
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
    async fn store_serve_consumes_approval_records_audit_and_emits_events() {
        let (service, _served, _temp) = operation_service().await;
        let audit = Arc::new(RecordingAudit::default());
        let sink = Arc::new(RecordingSink::default());
        let approvals = Arc::new(MemoryApprovals::default());
        let approver = actor(1001, "approver");
        let requester = actor(1000, "alice");
        let now_ts = now();
        let approval = Approval {
            id: uuid::Uuid::new_v4(),
            capability: CapabilityId::StoreServe.as_str().to_string(),
            plan_hash: None,
            created_by: approver.clone(),
            created_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(300),
            used_at: None,
        };
        approvals.create(approval.clone()).await.unwrap();
        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_artifact_service(Arc::new(service))
        .with_audit_store(audit.clone())
        .with_event_sink(sink.clone());
        let ctx = OperationsContext::new(Arc::new(app), ".")
            .with_actor(requester)
            .with_policy(Some(policy(
                "version = 1\ndefault = \"deny\"\napprovers = [\"user:approver\"]\n[[rules]]\nid = \"serve\"\nactors = [\"user:alice\"]\ncapabilities = [\"store_serve\"]\neffect = \"require_approval\"\n",
            )))
            .with_approvals(Some(approvals.clone()));
        let output = store_serve(
            &ctx,
            StoreServeInput {
                paths: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()],
                artifact_id: Some("served".into()),
                approval_id: Some(approval.id.to_string()),
            },
        )
        .await
        .unwrap();
        assert_eq!(output.artifacts.len(), 1);
        assert!(output.artifacts[0].manifest.manifest_signature.is_some());
        assert!(approvals.list().await.unwrap()[0].used_at.is_some());
        let entries = audit.entries.lock().unwrap().clone();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].operation, AuditOperation::store());
        assert_eq!(entries[0].outcome, "completed");
        assert!(entries[0].detail.as_deref().unwrap().contains("served"));
        let events = sink.events.lock().unwrap().clone();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::OperationStarted { operation, .. } if operation == "store_serve"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::OperationProgress { operation, step, .. } if operation == "store_serve" && step == "export"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::OperationFinished { operation, ok: true, .. } if operation == "store_serve"
        )));
        // Missing approval id is refused before any export.
        let error = store_serve(
            &ctx,
            StoreServeInput {
                paths: vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()],
                artifact_id: None,
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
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
