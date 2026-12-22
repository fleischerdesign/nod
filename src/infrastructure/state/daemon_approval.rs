//! Client-side approval store backed by the daemon control socket (H3).
//!
//! Operations always ask the daemon first; when the daemon is unreachable the
//! legacy shared file store is used only if no mandatory system policy is
//! loaded. With a system policy the operation fails closed.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::control::ResolvedDaemonTarget;
use crate::domain::errors::NodError;
use crate::domain::ports::approval_store::{
    Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
};
use crate::domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};

/// Approval store that consumes via daemon control and optionally falls back.
pub struct DaemonApprovalStore {
    client: Arc<dyn DaemonControlPort>,
    target: ResolvedDaemonTarget,
    fallback: Option<Arc<dyn ApprovalStorePort>>,
}

impl DaemonApprovalStore {
    /// Builds a store over a control client and local daemon target.
    pub fn new(
        client: Arc<dyn DaemonControlPort>,
        target: ResolvedDaemonTarget,
        fallback: Option<Arc<dyn ApprovalStorePort>>,
    ) -> Self {
        Self {
            client,
            target,
            fallback,
        }
    }
}

#[async_trait]
impl ApprovalStorePort for DaemonApprovalStore {
    async fn create(&self, approval: Approval) -> Result<(), NodError> {
        let ttl = u64::try_from(
            (approval.expires_at - approval.created_at)
                .num_seconds()
                .max(1),
        )
        .unwrap_or(u64::MAX);
        match self
            .client
            .approval_create(
                &self.target,
                Some(&approval.capability),
                approval.plan_hash.as_deref(),
                Some(ttl),
                None,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(DaemonControlError::Unavailable(detail)) => match &self.fallback {
                Some(fallback) => fallback.create(approval).await,
                None => Err(NodError::unavailable(detail)),
            },
            Err(error) => Err(NodError::config(error.to_string())),
        }
    }

    async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
        match self
            .client
            .approval_consume(
                &self.target,
                check.approval_id,
                &check.capability,
                check.plan_hash.as_deref(),
            )
            .await
        {
            Ok(approval) => Ok(approval),
            Err(DaemonControlError::Unavailable(detail)) => match &self.fallback {
                Some(fallback) => fallback.consume(check).await,
                None => Err(ApprovalError::Unavailable(detail)),
            },
            Err(DaemonControlError::ApprovalInvalid { detail, reason }) => {
                Err(ApprovalError::Remote { reason, detail })
            }
            Err(other) => Err(ApprovalError::Remote {
                reason: "daemon_error".to_string(),
                detail: other.to_string(),
            }),
        }
    }

    async fn list(&self) -> Result<Vec<Approval>, NodError> {
        match self.client.approval_list(&self.target).await {
            Ok(snapshot) => Ok(snapshot.approvals),
            Err(DaemonControlError::Unavailable(detail)) => match &self.fallback {
                Some(fallback) => fallback.list().await,
                None => Err(NodError::unavailable(detail)),
            },
            Err(error) => Err(NodError::config(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::actor::Actor;
    use crate::domain::control::{EventSubscription, RuntimeSnapshot, TriggerOutcome};
    use crate::domain::event::{EventCursor, EventsPage};
    use crate::domain::ports::approval_store::{
        ApprovalRequest, ApprovalSnapshot, ApprovalStorePort,
    };
    use crate::domain::time::from_unix_secs;
    use crate::infrastructure::state::FileApprovalStore;
    use tempfile::tempdir;
    use uuid::Uuid;

    #[derive(Debug, Clone)]
    struct FailingDaemon {
        error: DaemonControlError,
    }

    #[async_trait]
    impl DaemonControlPort for FailingDaemon {
        async fn auth_resolve(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<Actor, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn status(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<RuntimeSnapshot, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn events_read(
            &self,
            _target: &ResolvedDaemonTarget,
            _after: Option<&EventCursor>,
            _tail: Option<u32>,
            _limit: Option<u32>,
        ) -> Result<EventsPage, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn events_follow(
            &self,
            _target: &ResolvedDaemonTarget,
            _after: Option<EventCursor>,
        ) -> Result<EventSubscription, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn trigger(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<TriggerOutcome, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn pause(&self, _target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            Err(self.error.clone())
        }

        async fn resume(&self, _target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            Err(self.error.clone())
        }

        async fn reload(&self, _target: &ResolvedDaemonTarget) -> Result<u32, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn drain(&self, _target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError> {
            Err(self.error.clone())
        }

        async fn approval_create(
            &self,
            _target: &ResolvedDaemonTarget,
            _capability: Option<&str>,
            _plan_hash: Option<&str>,
            _ttl_secs: Option<u64>,
            _request_id: Option<Uuid>,
        ) -> Result<Approval, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn approval_request(
            &self,
            _target: &ResolvedDaemonTarget,
            _capability: &str,
            _plan_hash: Option<&str>,
            _reason: &str,
            _ttl_secs: Option<u64>,
        ) -> Result<ApprovalRequest, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn approval_list(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<ApprovalSnapshot, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn approval_consume(
            &self,
            _target: &ResolvedDaemonTarget,
            _approval_id: Uuid,
            _capability: &str,
            _plan_hash: Option<&str>,
        ) -> Result<Approval, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn audit_record(
            &self,
            _target: &ResolvedDaemonTarget,
            _entry: &crate::domain::audit::AuditEntry,
        ) -> Result<crate::domain::audit::AuditEntry, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn audit_list(
            &self,
            _target: &ResolvedDaemonTarget,
            _host: Option<&str>,
            _limit: Option<usize>,
        ) -> Result<Vec<crate::domain::audit::AuditEntry>, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn audit_verify(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<crate::domain::ports::audit_store::AuditVerifyResult, DaemonControlError>
        {
            Err(self.error.clone())
        }

        async fn audit_info(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<crate::domain::ports::audit_store::AuditInfo, DaemonControlError> {
            Err(self.error.clone())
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

    fn approval() -> Approval {
        Approval {
            id: Uuid::new_v4(),
            capability: "deploy_apply".into(),
            plan_hash: Some("sha256:abc".into()),
            created_by: actor(1000, "alice"),
            created_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_900),
            used_at: None,
        }
    }

    fn check(approval: &Approval) -> ApprovalCheck {
        ApprovalCheck {
            approval_id: approval.id,
            capability: approval.capability.clone(),
            plan_hash: approval.plan_hash.clone(),
            requester: actor(1001, "bob"),
            approvers: vec!["user:alice".into()],
            now: from_unix_secs(1_700_000_100),
        }
    }

    fn target() -> ResolvedDaemonTarget {
        ResolvedDaemonTarget::Local {
            socket: "/tmp/missing.sock".into(),
        }
    }

    #[tokio::test]
    async fn daemon_unavailable_falls_back_only_when_configured() {
        let dir = tempdir().unwrap();
        let fallback = Arc::new(FileApprovalStore::new(dir.path()));
        let approval = approval();
        fallback.create(approval.clone()).await.unwrap();
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::Unavailable("down".into()),
        });
        let store = DaemonApprovalStore::new(client.clone(), target(), Some(fallback));
        let consumed = store.consume(check(&approval)).await.unwrap();
        assert_eq!(consumed.used_at, Some(from_unix_secs(1_700_000_100)));
        assert_eq!(store.list().await.unwrap().len(), 1);

        let strict = DaemonApprovalStore::new(client, target(), None);
        assert!(matches!(
            strict.consume(check(&approval)).await.unwrap_err(),
            ApprovalError::Unavailable(_)
        ));
        assert!(matches!(
            strict.list().await.unwrap_err(),
            NodError::Unavailable { .. }
        ));
    }

    #[tokio::test]
    async fn daemon_rejection_maps_to_remote_reason_without_fallback() {
        let dir = tempdir().unwrap();
        let fallback = Arc::new(FileApprovalStore::new(dir.path()));
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::ApprovalInvalid {
                detail: "already used".into(),
                reason: "used".into(),
            },
        });
        let store = DaemonApprovalStore::new(client, target(), Some(fallback));
        let approval = approval();
        let error = store.consume(check(&approval)).await.unwrap_err();
        assert_eq!(error.reason(), "used");
        assert!(matches!(error, ApprovalError::Remote { .. }));
    }
}
