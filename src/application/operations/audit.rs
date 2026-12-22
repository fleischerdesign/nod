//! Audit operations and shared audit recording helper.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::application::contract::ApiError;
use crate::application::operations::OperationsContext;
use crate::application::use_cases::audit_log::AuditLogUseCase;
use crate::domain::audit::AuditEntry;
use crate::domain::time::now;

/// Input for `audit_list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditListInput {
    /// Narrow entries to one host/provider.
    #[serde(default)]
    pub host: Option<String>,
    /// Cap the newest entries returned.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Output for `audit_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditListOutput {
    /// Newest-first audit entries.
    pub entries: Vec<AuditEntry>,
}

/// Lists recorded audit entries.
pub async fn audit_list(
    ctx: &OperationsContext,
    input: AuditListInput,
) -> Result<AuditListOutput, ApiError> {
    ctx.authorize("audit_list", &[], now())?;
    let app = ctx.app()?;
    let use_case = AuditLogUseCase::new(app);
    let entries = use_case
        .execute(
            input.host.as_deref(),
            input.limit.map(|limit| limit as usize),
        )
        .await?;
    Ok(AuditListOutput { entries })
}

/// Records one audit entry when an audit store is bound; failures are logged
/// and never fail the operation (non-mutating/best-effort paths).
pub(crate) async fn record(ctx: &OperationsContext, mut entry: AuditEntry) {
    let Ok(app) = ctx.app() else {
        return;
    };
    let Ok(store) = app.audit_store() else {
        return;
    };
    if entry.actor.is_none() {
        entry.actor = Some(ctx.actor());
    }
    let host = entry.host.clone();
    if let Err(error) = store.record(entry).await {
        tracing::warn!(%error, %host, "failed to record audit entry");
    }
}

/// Records one audit entry for a completed mutation; append failures are
/// returned as operation errors instead of being silently swallowed.
pub(crate) async fn record_strict(
    ctx: &OperationsContext,
    mut entry: AuditEntry,
) -> Result<(), ApiError> {
    let Ok(app) = ctx.app() else {
        return Ok(());
    };
    let Ok(store) = app.audit_store() else {
        return Ok(());
    };
    if entry.actor.is_none() {
        entry.actor = Some(ctx.actor());
    }
    store.record(entry).await.map_err(ApiError::from)
}

/// Combines an operation's existing error with a completion-time audit append
/// failure without losing either.
pub(crate) fn merge_completion_error(
    existing: Option<ApiError>,
    audit: Option<ApiError>,
) -> Option<ApiError> {
    match (existing, audit) {
        (Some(mut existing), Some(audit)) => {
            existing.body.message = format!(
                "{}; audit append failed: {}",
                existing.body.message, audit.body.message
            );
            Some(existing)
        }
        (None, Some(audit)) => Some(audit),
        (existing, None) => existing,
    }
}

/// Records one audit entry against an application context (used by commands
/// that already hold an `AppContext`).
pub async fn record_for_app(app: &crate::application::context::AppContext, mut entry: AuditEntry) {
    let Ok(store) = app.audit_store() else {
        return;
    };
    if entry.actor.is_none() {
        entry.actor = app.actor();
    }
    let host = entry.host.clone();
    if let Err(error) = store.record(entry).await {
        tracing::warn!(%error, %host, "failed to record audit entry");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::context::AppContext;
    use crate::domain::audit::AuditOperation;
    use crate::domain::errors::NodError;
    use crate::domain::host::{BuilderHost, HostEntity};
    use crate::domain::ports::audit_store::AuditStorePort;
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use crate::domain::time::from_unix_secs;
    use async_trait::async_trait;
    use std::path::PathBuf;
    use std::sync::Arc;

    struct FixedAuditStore {
        entries: Vec<AuditEntry>,
        seen_host: std::sync::Mutex<Option<Option<String>>>,
        seen_limit: std::sync::Mutex<Option<Option<usize>>>,
    }

    #[async_trait]
    impl AuditStorePort for FixedAuditStore {
        async fn record(&self, _entry: AuditEntry) -> Result<(), NodError> {
            Ok(())
        }

        async fn entries(
            &self,
            host: Option<String>,
            limit: Option<usize>,
        ) -> Result<Vec<AuditEntry>, NodError> {
            *self.seen_host.lock().unwrap() = Some(host);
            *self.seen_limit.lock().unwrap() = Some(limit);
            Ok(self.entries.clone())
        }
    }

    struct NoEvaluator;

    #[async_trait]
    impl EvaluatorPort for NoEvaluator {
        async fn discover_hosts(
            &self,
            _: &std::path::Path,
            _: bool,
        ) -> Result<Vec<HostEntity>, NodError> {
            Ok(Vec::new())
        }
        async fn build_toplevel<'a>(
            &self,
            _: &std::path::Path,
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
        async fn current_closure(
            &self,
            _: &HostEntity,
            _: &crate::domain::host::SshProfile,
        ) -> Result<Option<PathBuf>, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn deploy_and_activate(
            &self,
            _: &HostEntity,
            _: &crate::domain::host::SshProfile,
            _: &std::path::Path,
            _: &str,
            _: bool,
        ) -> Result<crate::domain::health::DeploymentReport, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn rollback(
            &self,
            _: &HostEntity,
            _: &crate::domain::host::SshProfile,
        ) -> Result<(), NodError> {
            Err(NodError::internal("not used"))
        }
    }

    #[tokio::test]
    async fn audit_list_filters_and_caps_through_the_store() {
        let entry = AuditEntry::at(
            from_unix_secs(1_700_000_000),
            "atlas",
            AuditOperation::Deploy,
            "completed",
        )
        .with_revision("abc123");
        let store = Arc::new(FixedAuditStore {
            entries: vec![entry.clone()],
            seen_host: std::sync::Mutex::new(None),
            seen_limit: std::sync::Mutex::new(None),
        });
        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_audit_store(store.clone());
        let ctx = OperationsContext::new(Arc::new(app), "/flake");
        let output = audit_list(
            &ctx,
            AuditListInput {
                host: Some("atlas".to_string()),
                limit: Some(5),
            },
        )
        .await
        .unwrap();
        assert_eq!(output.entries, vec![entry]);
        assert_eq!(
            *store.seen_host.lock().unwrap(),
            Some(Some("atlas".to_string()))
        );
        assert_eq!(*store.seen_limit.lock().unwrap(), Some(Some(5)));
    }
}
