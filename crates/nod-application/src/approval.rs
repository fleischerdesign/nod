//! Daemon-mediated approvals application service (H3).
//!
//! The service owns validation and approver authority checks; the persistence
//! adapter owns atomic file updates and request state transitions.

use std::sync::Arc;

use uuid::Uuid;

use crate::catalog::approval_policy_for;
use nod_domain::actor::Actor;
use nod_domain::errors::NodError;
use nod_domain::governance::PolicySet;
use nod_domain::ports::approval_store::{
    approval_expiry, validate_approval_target, validate_approval_ttl, validate_request_approval,
    Approval, ApprovalAdminPort, ApprovalCheck, ApprovalError, ApprovalRequest,
    ApprovalRequestStatus, ApprovalSnapshot,
};
use nod_domain::time::Timestamp;

/// Application service for creating, requesting and consuming approvals.
#[derive(Clone)]
pub struct ApprovalService {
    store: Arc<dyn ApprovalAdminPort>,
}

impl std::fmt::Debug for ApprovalService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalService").finish_non_exhaustive()
    }
}

impl ApprovalService {
    /// Builds the service over a daemon-private approval store.
    pub fn new(store: Arc<dyn ApprovalAdminPort>) -> Self {
        Self { store }
    }

    /// Creates an approval, or approves a pending request when `request_id` is
    /// set. The actor is the authenticated approver; policy approver patterns
    /// always come from the active policy set.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        actor: &Actor,
        capability: Option<&str>,
        plan_hash: Option<&str>,
        ttl_secs: Option<u64>,
        request_id: Option<Uuid>,
        policy: Option<&PolicySet>,
        now: Timestamp,
    ) -> Result<Approval, ApprovalError> {
        let Some(policy) = policy else {
            return Err(ApprovalError::PolicyRequired);
        };
        if actor.agent.is_some() {
            return Err(ApprovalError::AgentNotAllowed(actor.user.clone()));
        }
        if !actor.matches_any(policy.approvers()) {
            return Err(ApprovalError::NotApprover(actor.user.clone()));
        }

        if let Some(request_id) = request_id {
            let request = self
                .store
                .get_request(request_id)
                .await
                .map_err(|error| ApprovalError::Io(error.to_string()))?
                .ok_or_else(|| ApprovalError::NotFound(request_id.to_string()))?;
            if actor.agent.is_some() {
                return Err(ApprovalError::AgentNotAllowed(actor.user.clone()));
            }
            if let Some(capability) = capability.filter(|value| !value.is_empty()) {
                if capability != request.capability {
                    return Err(ApprovalError::CapabilityMismatch {
                        expected: request.capability.clone(),
                        actual: capability.to_string(),
                    });
                }
            }
            if let Some(plan_hash) = plan_hash {
                if Some(plan_hash.to_string()) != request.plan_hash {
                    return Err(ApprovalError::PlanMismatch {
                        expected: request.plan_hash.clone(),
                        actual: Some(plan_hash.to_string()),
                    });
                }
            }
            validate_request_approval(&request, actor, now)?;
            return self
                .store
                .approve_request(request_id, actor.clone(), now)
                .await;
        }

        let capability = capability.ok_or_else(|| {
            ApprovalError::InvalidInput("capability is required without --request".to_string())
        })?;
        validate_approval_target(capability, plan_hash, approval_policy_for(capability))?;
        let ttl = validate_approval_ttl(ttl_secs)?;
        let expires_at = approval_expiry(now, ttl)?;
        let approval = Approval {
            id: Uuid::new_v4(),
            capability: capability.to_string(),
            plan_hash: plan_hash.map(str::to_string),
            created_by: actor.clone(),
            created_at: now,
            expires_at,
            used_at: None,
        };
        self.store
            .create(approval.clone())
            .await
            .map_err(|error| ApprovalError::Io(error.to_string()))?;
        Ok(approval)
    }

    /// Creates a pending approval request for the authenticated requester.
    pub async fn request(
        &self,
        actor: &Actor,
        capability: &str,
        plan_hash: Option<&str>,
        reason: &str,
        ttl_secs: Option<u64>,
        now: Timestamp,
    ) -> Result<ApprovalRequest, ApprovalError> {
        validate_approval_target(capability, plan_hash, approval_policy_for(capability))?;
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(ApprovalError::InvalidInput(
                "reason must not be empty".to_string(),
            ));
        }
        let ttl = validate_approval_ttl(ttl_secs)?;
        let expires_at = approval_expiry(now, ttl)?;
        let request = ApprovalRequest {
            id: Uuid::new_v4(),
            capability: capability.to_string(),
            plan_hash: plan_hash.map(str::to_string),
            requester: actor.clone(),
            reason: reason.to_string(),
            created_at: now,
            expires_at,
            status: ApprovalRequestStatus::Pending,
        };
        self.store.create_request(request.clone()).await?;
        Ok(request)
    }

    /// Lists approvals and requests.
    pub async fn snapshot(&self) -> Result<ApprovalSnapshot, NodError> {
        self.store.snapshot().await
    }

    /// Validates and consumes an approval for the authenticated requester.
    #[allow(clippy::too_many_arguments)]
    pub async fn consume(
        &self,
        requester: &Actor,
        approval_id: Uuid,
        capability: &str,
        plan_hash: Option<&str>,
        policy: Option<&PolicySet>,
        now: Timestamp,
    ) -> Result<Approval, ApprovalError> {
        let approvers = policy
            .map(|policy| policy.approvers().to_vec())
            .unwrap_or_default();
        let check = ApprovalCheck {
            approval_id,
            capability: capability.to_string(),
            plan_hash: plan_hash.map(str::to_string),
            requester: requester.clone(),
            approvers,
            now,
        };
        self.store.consume(check).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use nod_domain::governance::PolicyDocument;
    use nod_domain::ports::approval_store::{
        validate_approval, validate_request_approval, ApprovalError, ApprovalRequestStatus,
        ApprovalStorePort,
    };
    use nod_domain::time::from_unix_secs;

    #[derive(Debug, Default)]
    struct MemoryStore {
        approvals: Mutex<Vec<Approval>>,
        requests: Mutex<Vec<ApprovalRequest>>,
    }

    #[async_trait]
    impl ApprovalStorePort for MemoryStore {
        async fn create(&self, approval: Approval) -> Result<(), NodError> {
            self.approvals.lock().unwrap().push(approval);
            Ok(())
        }

        async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
            let mut approvals = self.approvals.lock().unwrap();
            let approval = approvals
                .iter_mut()
                .find(|approval| approval.id == check.approval_id)
                .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
            validate_approval(approval, &check)?;
            approval.used_at = Some(check.now);
            Ok(approval.clone())
        }

        async fn list(&self) -> Result<Vec<Approval>, NodError> {
            Ok(self.approvals.lock().unwrap().clone())
        }
    }

    #[async_trait]
    impl ApprovalAdminPort for MemoryStore {
        async fn create_request(&self, request: ApprovalRequest) -> Result<(), ApprovalError> {
            self.requests.lock().unwrap().push(request);
            Ok(())
        }

        async fn approve_request(
            &self,
            request_id: Uuid,
            approver: Actor,
            now: Timestamp,
        ) -> Result<Approval, ApprovalError> {
            let mut requests = self.requests.lock().unwrap();
            let request = requests
                .iter_mut()
                .find(|request| request.id == request_id)
                .ok_or_else(|| ApprovalError::NotFound(request_id.to_string()))?;
            validate_request_approval(request, &approver, now)?;
            let approval = Approval {
                id: request.id,
                capability: request.capability.clone(),
                plan_hash: request.plan_hash.clone(),
                created_by: approver,
                created_at: now,
                expires_at: request.expires_at,
                used_at: None,
            };
            request.status = ApprovalRequestStatus::Approved;
            self.approvals.lock().unwrap().push(approval.clone());
            Ok(approval)
        }

        async fn get_request(&self, request_id: Uuid) -> Result<Option<ApprovalRequest>, NodError> {
            Ok(self
                .requests
                .lock()
                .unwrap()
                .iter()
                .find(|request| request.id == request_id)
                .cloned())
        }

        async fn list_requests(&self) -> Result<Vec<ApprovalRequest>, NodError> {
            Ok(self.requests.lock().unwrap().clone())
        }

        async fn snapshot(&self) -> Result<ApprovalSnapshot, NodError> {
            Ok(ApprovalSnapshot {
                approvals: self.approvals.lock().unwrap().clone(),
                requests: self.requests.lock().unwrap().clone(),
            })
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

    fn policy() -> PolicySet {
        PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 1\ndefault = \"allow\"\napprovers = [\"user:alice\"]\n",
            )
            .unwrap(),
        )
    }

    fn service() -> (ApprovalService, Arc<MemoryStore>) {
        let store = Arc::new(MemoryStore::default());
        (ApprovalService::new(store.clone()), store)
    }

    #[tokio::test]
    async fn create_requires_approver_policy_and_plan_rules() {
        let (service, _) = service();
        let alice = actor(1000, "alice");
        let bob = actor(1001, "bob");
        let now = from_unix_secs(1_700_000_000);

        assert!(matches!(
            service
                .create(
                    &alice,
                    Some("deploy_apply"),
                    Some("sha256:abc"),
                    None,
                    None,
                    None,
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::PolicyRequired
        ));
        let policy = policy();
        assert!(matches!(
            service
                .create(
                    &bob,
                    Some("deploy_apply"),
                    Some("sha256:abc"),
                    None,
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::NotApprover(_)
        ));
        assert!(matches!(
            service
                .create(
                    &alice,
                    Some("deploy_apply"),
                    None,
                    None,
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::PlanRequired(_)
        ));
        assert!(matches!(
            service
                .create(
                    &alice,
                    Some("rollback_apply"),
                    Some("sha256:abc"),
                    None,
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::PlanNotAllowed(_)
        ));
        assert!(matches!(
            service
                .create(
                    &alice,
                    Some("fleet_status"),
                    Some("sha256:abc"),
                    None,
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::UnsupportedCapability(_)
        ));
        assert!(matches!(
            service
                .create(
                    &alice,
                    Some("deploy_apply"),
                    Some("sha256:abc"),
                    Some(0),
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::InvalidTtl(_)
        ));
        let approval = service
            .create(
                &alice,
                Some("deploy_apply"),
                Some("sha256:abc"),
                None,
                None,
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        assert_eq!(approval.created_by, alice);
        assert_eq!(approval.expires_at, now + chrono::Duration::seconds(900));
    }

    #[tokio::test]
    async fn open_operation_ids_are_accepted_with_optional_plan_binding() {
        let (service, _) = service();
        let alice = actor(1000, "alice");
        let policy = policy();
        let now = from_unix_secs(1_700_000_000);
        let with_plan = service
            .create(
                &alice,
                Some("plugin.custom_action"),
                Some("sha256:plugin"),
                None,
                None,
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        assert_eq!(with_plan.capability, "plugin.custom_action");
        assert_eq!(with_plan.plan_hash.as_deref(), Some("sha256:plugin"));
        let without_plan = service
            .create(
                &alice,
                Some("plugin.custom_action"),
                None,
                None,
                None,
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        assert_eq!(without_plan.plan_hash, None);
    }

    #[tokio::test]
    async fn request_approval_preserves_request_and_rejects_expired_used_self() {
        let (service, store) = service();
        let alice = actor(1000, "alice");
        let bob = actor(1001, "bob");
        let now = from_unix_secs(1_700_000_000);
        let policy = policy();

        let request = service
            .request(
                &bob,
                "deploy_apply",
                Some("sha256:abc"),
                "deploy the fleet",
                Some(60),
                now,
            )
            .await
            .unwrap();
        assert_eq!(request.requester, bob);
        assert_eq!(request.status, ApprovalRequestStatus::Pending);
        assert_eq!(request.expires_at, now + chrono::Duration::seconds(60));

        assert!(matches!(
            service
                .create(&bob, None, None, None, Some(request.id), Some(&policy), now)
                .await
                .unwrap_err(),
            ApprovalError::NotApprover(_)
        ));
        let approval = service
            .create(
                &alice,
                None,
                None,
                None,
                Some(request.id),
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        assert_eq!(approval.id, request.id);
        assert_eq!(approval.capability, request.capability);
        assert_eq!(approval.plan_hash, request.plan_hash);
        assert_eq!(approval.created_by, alice);
        assert_eq!(approval.expires_at, request.expires_at);
        assert_eq!(
            store.snapshot().await.unwrap().requests[0].status,
            ApprovalRequestStatus::Approved
        );
        assert!(matches!(
            service
                .create(
                    &alice,
                    None,
                    None,
                    None,
                    Some(request.id),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::Used
        ));
        assert!(matches!(
            service
                .create(
                    &alice,
                    Some("deploy_apply"),
                    Some("sha256:other"),
                    None,
                    Some(request.id),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::PlanMismatch { .. }
        ));

        // Self-requested approval is rejected.
        let own = service
            .request(
                &alice,
                "rollback_apply",
                None,
                "own rollback",
                Some(60),
                now,
            )
            .await
            .unwrap();
        assert!(matches!(
            service
                .create(&alice, None, None, None, Some(own.id), Some(&policy), now)
                .await
                .unwrap_err(),
            ApprovalError::SelfApproval(_)
        ));

        // Expired request is rejected.
        let expired = service
            .request(
                &bob,
                "deploy_apply",
                Some("sha256:abc"),
                "expired",
                Some(1),
                now,
            )
            .await
            .unwrap();
        assert!(matches!(
            service
                .create(
                    &alice,
                    None,
                    None,
                    None,
                    Some(expired.id),
                    Some(&policy),
                    now + chrono::Duration::seconds(1)
                )
                .await
                .unwrap_err(),
            ApprovalError::Expired
        ));
    }

    #[tokio::test]
    async fn consume_uses_policy_approvers_and_rejects_self_or_wrong_scope() {
        let (service, store) = service();
        let alice = actor(1000, "alice");
        let bob = actor(1001, "bob");
        let now = from_unix_secs(1_700_000_000);
        let policy = policy();
        let approval = service
            .create(
                &alice,
                Some("deploy_apply"),
                Some("sha256:abc"),
                Some(60),
                None,
                Some(&policy),
                now,
            )
            .await
            .unwrap();

        assert!(matches!(
            service
                .consume(
                    &alice,
                    approval.id,
                    "deploy_apply",
                    Some("sha256:abc"),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::SelfApproval(_)
        ));
        assert!(matches!(
            service
                .consume(
                    &bob,
                    approval.id,
                    "deploy_apply",
                    Some("sha256:other"),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::PlanMismatch { .. }
        ));
        assert!(matches!(
            service
                .consume(
                    &bob,
                    approval.id,
                    "sync_apply",
                    Some("sha256:abc"),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::CapabilityMismatch { .. }
        ));
        let consumed = service
            .consume(
                &bob,
                approval.id,
                "deploy_apply",
                Some("sha256:abc"),
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        assert_eq!(consumed.used_at, Some(now));
        assert!(matches!(
            service
                .consume(
                    &bob,
                    approval.id,
                    "deploy_apply",
                    Some("sha256:abc"),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::Used
        ));
        assert_eq!(store.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn config_commit_approvals_refuse_agent_approvers() {
        let (service, _) = service();
        let alice = actor(1000, "alice");
        let mut agent = actor(1001, "bob");
        agent.agent = Some("ci".into());
        let now = from_unix_secs(1_700_000_000);
        let digest = "a".repeat(64);
        let policy = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 1\ndefault = \"allow\"\napprovers = [\"*\"]\n",
            )
            .unwrap(),
        );
        assert!(matches!(
            service
                .create(
                    &agent,
                    Some("config_commit"),
                    Some(&digest),
                    None,
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::AgentNotAllowed(_)
        ));
        let request = service
            .request(
                &alice,
                "config_commit",
                Some(&digest),
                "approve me",
                None,
                now,
            )
            .await
            .unwrap();
        assert!(matches!(
            service
                .create(
                    &agent,
                    None,
                    None,
                    None,
                    Some(request.id),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::AgentNotAllowed(_)
        ));
        assert_eq!(
            service
                .request(&alice, "config_commit", Some(&digest), "again", None, now)
                .await
                .unwrap()
                .capability,
            "config_commit"
        );
        let created = service
            .create(
                &actor(1001, "bob"),
                Some("config_commit"),
                Some(&digest),
                None,
                None,
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        assert_eq!(created.plan_hash.as_deref(), Some(digest.as_str()));
    }

    #[tokio::test]
    async fn agents_never_approve_any_capability_but_may_request_and_consume() {
        let (service, _) = service();
        let alice = actor(1000, "alice");
        let mut agent = actor(1001, "bob");
        agent.agent = Some("ci".into());
        let now = from_unix_secs(1_700_000_000);
        let policy = PolicySet::from_document(
            PolicyDocument::from_toml_str(
                "version = 1\ndefault = \"allow\"\napprovers = [\"*\"]\n",
            )
            .unwrap(),
        );
        assert!(matches!(
            service
                .create(
                    &agent,
                    Some("deploy_apply"),
                    Some("sha256:abc"),
                    None,
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::AgentNotAllowed(_)
        ));
        assert!(matches!(
            service
                .create(
                    &agent,
                    Some("rollback_apply"),
                    None,
                    None,
                    None,
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::AgentNotAllowed(_)
        ));
        let request = service
            .request(
                &alice,
                "deploy_apply",
                Some("sha256:abc"),
                "approve deploy",
                None,
                now,
            )
            .await
            .unwrap();
        assert!(matches!(
            service
                .create(
                    &agent,
                    None,
                    None,
                    None,
                    Some(request.id),
                    Some(&policy),
                    now
                )
                .await
                .unwrap_err(),
            ApprovalError::AgentNotAllowed(_)
        ));

        // Agents may request approvals and consume approvals issued to them.
        let agent_request = service
            .request(
                &agent,
                "deploy_apply",
                Some("sha256:abc"),
                "agent requests approval",
                None,
                now,
            )
            .await
            .unwrap();
        let approval = service
            .create(
                &alice,
                None,
                None,
                None,
                Some(agent_request.id),
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        let consumed = service
            .consume(
                &agent,
                approval.id,
                "deploy_apply",
                Some("sha256:abc"),
                Some(&policy),
                now,
            )
            .await
            .unwrap();
        assert_eq!(consumed.used_at, Some(now));
    }
}
