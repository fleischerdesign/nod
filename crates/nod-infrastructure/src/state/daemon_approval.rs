//! Client-side approval store backed by the daemon control socket (H3).
//!
//! Approvals are daemon-first. Without a mandatory system policy the embedded
//! CLI may fall back to the local private approval store (same
//! `<state>/private` layout as the daemon); otherwise an unreachable daemon
//! fails closed.

use std::sync::Arc;

use async_trait::async_trait;

use nod_domain::control::ResolvedDaemonTarget;
use nod_domain::errors::NodError;
use nod_domain::ports::approval_store::{
    Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
};
use nod_domain::ports::daemon_control::{DaemonControlError, DaemonControlPort};

/// Approval store that consumes via daemon control with an optional local
/// private-store fallback.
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
    use nod_domain::actor::Actor;
    use nod_domain::control::{EventSubscription, RuntimeSnapshot, TriggerOutcome};
    use nod_domain::event::{EventCursor, EventsPage};
    use nod_domain::ports::approval_store::{ApprovalRequest, ApprovalSnapshot, ApprovalStorePort};
    use nod_domain::time::from_unix_secs;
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
            _entry: &nod_domain::audit::AuditEntry,
        ) -> Result<nod_domain::audit::AuditEntry, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn audit_list(
            &self,
            _target: &ResolvedDaemonTarget,
            _host: Option<&str>,
            _limit: Option<usize>,
        ) -> Result<Vec<nod_domain::audit::AuditEntry>, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn audit_verify(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<nod_domain::ports::audit_store::AuditVerifyResult, DaemonControlError> {
            Err(self.error.clone())
        }

        async fn audit_info(
            &self,
            _target: &ResolvedDaemonTarget,
        ) -> Result<nod_domain::ports::audit_store::AuditInfo, DaemonControlError> {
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
    async fn daemon_unavailable_fails_closed() {
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::Unavailable("down".into()),
        });
        let store = DaemonApprovalStore::new(client, target(), None);
        let approval = approval();
        assert!(matches!(
            store.consume(check(&approval)).await.unwrap_err(),
            ApprovalError::Unavailable(_)
        ));
        assert!(matches!(
            store.list().await.unwrap_err(),
            NodError::Unavailable { .. }
        ));
    }

    #[tokio::test]
    async fn unavailable_daemon_falls_back_to_local_private_store() {
        let dir = tempfile::tempdir().unwrap();
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::Unavailable("down".into()),
        });
        let fallback = Arc::new(crate::state::PrivateApprovalStore::new(dir.path()));
        let store = DaemonApprovalStore::new(client, target(), Some(fallback));
        let approval = approval();
        store.create(approval.clone()).await.unwrap();
        assert_eq!(store.list().await.unwrap(), vec![approval.clone()]);
        let consumed = store.consume(check(&approval)).await.unwrap();
        assert_eq!(consumed.id, approval.id);
    }

    #[tokio::test]
    async fn daemon_rejection_maps_to_remote_reason_without_fallback() {
        let client: Arc<dyn DaemonControlPort> = Arc::new(FailingDaemon {
            error: DaemonControlError::ApprovalInvalid {
                detail: "already used".into(),
                reason: "used".into(),
            },
        });
        let store = DaemonApprovalStore::new(client, target(), None);
        let approval = approval();
        let error = store.consume(check(&approval)).await.unwrap_err();
        assert_eq!(error.reason(), "used");
        assert!(matches!(error, ApprovalError::Remote { .. }));
    }
}
