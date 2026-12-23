//! Client-side audit store backed by the daemon control socket (H4).
//!
//! Audit is daemon-first. Without a mandatory system policy the embedded CLI
//! may fall back to the local private audit store (same `<state>/private`
//! layout as the daemon); with a mandatory system policy or no fallback an
//! unreachable daemon fails closed with `audit.unavailable`.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use nod_domain::audit::AuditEntry;
use nod_domain::control::ResolvedDaemonTarget;
use nod_domain::errors::NodError;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};

fn control_error_to_nod(error: DaemonControlError) -> NodError {
    match error {
        DaemonControlError::Unavailable(detail) | DaemonControlError::AuditUnavailable(detail) => {
            NodError::policy("audit.unavailable", detail, true)
        }
        DaemonControlError::InvalidToken(detail) => {
            NodError::policy("auth.invalid_token", detail, false)
        }
        DaemonControlError::OwnerMismatch(detail) => {
            NodError::policy("auth.owner_mismatch", detail, false)
        }
        DaemonControlError::Unauthorized(detail) => {
            NodError::policy("control.unauthorized", detail, false)
        }
        other => NodError::config(format!("daemon audit request failed: {other}")),
    }
}

/// Audit store that records/reads via daemon control with an optional local
/// private-store fallback.
pub struct DaemonAuditStore {
    client: Arc<dyn DaemonControlPort>,
    target: ResolvedDaemonTarget,
    fallback: Option<Arc<dyn AuditStorePort>>,
    location: Option<PathBuf>,
}

impl DaemonAuditStore {
    /// Builds a store over a control client and local daemon target.
    pub fn new(
        client: Arc<dyn DaemonControlPort>,
        target: ResolvedDaemonTarget,
        fallback: Option<Arc<dyn AuditStorePort>>,
        location: Option<PathBuf>,
    ) -> Self {
        Self {
            client,
            target,
            fallback,
            location,
        }
    }
}

#[async_trait]
impl AuditStorePort for DaemonAuditStore {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        match self.client.audit_record(&self.target, &entry).await {
            Ok(_) => Ok(()),
            Err(DaemonControlError::Unavailable(detail)) => match &self.fallback {
                Some(fallback) => fallback.record(entry).await,
                None => Err(NodError::policy("audit.unavailable", detail, true)),
            },
            Err(other) => Err(control_error_to_nod(other)),
        }
    }

    async fn entries(
        &self,
        host: Option<String>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        match self
            .client
            .audit_list(&self.target, host.as_deref(), limit)
            .await
        {
            Ok(entries) => Ok(entries),
            Err(DaemonControlError::Unavailable(detail)) => match &self.fallback {
                Some(fallback) => fallback.entries(host, limit).await,
                None => Err(NodError::policy("audit.unavailable", detail, true)),
            },
            Err(other) => Err(control_error_to_nod(other)),
        }
    }

    async fn preflight(&self) -> Result<(), NodError> {
        match self.client.audit_info(&self.target).await {
            Ok(_) => Ok(()),
            Err(DaemonControlError::Unavailable(detail)) => match &self.fallback {
                Some(fallback) => fallback.preflight().await,
                None => Err(NodError::policy("audit.unavailable", detail, true)),
            },
            Err(other) => Err(control_error_to_nod(other)),
        }
    }

    fn location(&self) -> Option<PathBuf> {
        self.location
            .clone()
            .or_else(|| self.fallback.as_ref().and_then(|store| store.location()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::actor::Actor;
    use nod_domain::audit::{AuditEntry, AuditOperation};
    use nod_domain::control::{EventSubscription, RuntimeSnapshot, TriggerOutcome};
    use nod_domain::event::{EventCursor, EventsPage};
    use nod_domain::ports::approval_store::{Approval, ApprovalRequest, ApprovalSnapshot};
    use nod_domain::ports::audit_store::{AuditInfo, AuditStorePort, AuditVerifyResult};

    #[derive(Debug, Clone)]
    struct FailingDaemon {
        error: DaemonControlError,
    }

    #[async_trait]
    impl DaemonControlPort for FailingDaemon {
        async fn auth_resolve(
            &self,
            _: &ResolvedDaemonTarget,
        ) -> Result<Actor, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn status(
            &self,
            _: &ResolvedDaemonTarget,
        ) -> Result<RuntimeSnapshot, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn events_read(
            &self,
            _: &ResolvedDaemonTarget,
            _: Option<&EventCursor>,
            _: Option<u32>,
            _: Option<u32>,
        ) -> Result<EventsPage, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn events_follow(
            &self,
            _: &ResolvedDaemonTarget,
            _: Option<EventCursor>,
        ) -> Result<EventSubscription, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn trigger(
            &self,
            _: &ResolvedDaemonTarget,
        ) -> Result<TriggerOutcome, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn pause(&self, _: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            Err(self.error.clone())
        }
        async fn resume(&self, _: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            Err(self.error.clone())
        }
        async fn reload(&self, _: &ResolvedDaemonTarget) -> Result<u32, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn drain(&self, _: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            Err(self.error.clone())
        }
        async fn approval_create(
            &self,
            _: &ResolvedDaemonTarget,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<u64>,
            _: Option<uuid::Uuid>,
        ) -> Result<Approval, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn approval_request(
            &self,
            _: &ResolvedDaemonTarget,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Option<u64>,
        ) -> Result<ApprovalRequest, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn approval_list(
            &self,
            _: &ResolvedDaemonTarget,
        ) -> Result<ApprovalSnapshot, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn approval_consume(
            &self,
            _: &ResolvedDaemonTarget,
            _: uuid::Uuid,
            _: &str,
            _: Option<&str>,
        ) -> Result<Approval, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn audit_record(
            &self,
            _: &ResolvedDaemonTarget,
            _: &AuditEntry,
        ) -> Result<AuditEntry, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn audit_list(
            &self,
            _: &ResolvedDaemonTarget,
            _: Option<&str>,
            _: Option<usize>,
        ) -> Result<Vec<AuditEntry>, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn audit_verify(
            &self,
            _: &ResolvedDaemonTarget,
        ) -> Result<AuditVerifyResult, DaemonControlError> {
            Err(self.error.clone())
        }
        async fn audit_info(
            &self,
            _: &ResolvedDaemonTarget,
        ) -> Result<AuditInfo, DaemonControlError> {
            Err(self.error.clone())
        }
    }

    fn target() -> ResolvedDaemonTarget {
        ResolvedDaemonTarget::Local {
            socket: "/tmp/missing.sock".into(),
        }
    }

    fn entry() -> AuditEntry {
        AuditEntry::new("atlas", AuditOperation::deploy(), "completed")
    }

    #[tokio::test]
    async fn unavailable_daemon_fails_closed() {
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::Unavailable("down".into()),
        });
        let store = DaemonAuditStore::new(client, target(), None, None);
        assert!(store.preflight().await.is_err());
        let error = store.record(entry()).await.unwrap_err();
        let api: nod_application::contract::ApiError = error.into();
        assert_eq!(api.body.code, "audit.unavailable");
    }

    #[tokio::test]
    async fn unavailable_daemon_falls_back_to_local_private_store() {
        let dir = tempfile::tempdir().unwrap();
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::Unavailable("down".into()),
        });
        let fallback = Arc::new(crate::state::LocalAuditStore::new(dir.path()));
        let store = DaemonAuditStore::new(client, target(), Some(fallback), None);
        store.preflight().await.unwrap();
        store.record(entry()).await.unwrap();
        let entries = store.entries(None, None).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].host, "atlas");
        assert!(entries[0].is_signed());
    }

    #[tokio::test]
    async fn daemon_auth_failures_map_to_auth_codes() {
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::InvalidToken("bad".into()),
        });
        let store = DaemonAuditStore::new(client, target(), None, None);
        let error = store.preflight().await.unwrap_err();
        let api: nod_application::contract::ApiError = error.into();
        assert_eq!(api.body.code, "auth.invalid_token");
    }
}
