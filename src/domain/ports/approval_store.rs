//! Approval store port: persisted, single-use approvals bound to a capability
//! and (for destructive operations) a plan hash (P1).

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::actor::Actor;
use crate::domain::errors::NodError;
use crate::domain::time::Timestamp;

/// One approval created by an approver and consumed by a requester.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Approval {
    /// Unique approval identifier.
    pub id: Uuid,
    /// Capability this approval authorizes.
    pub capability: String,
    /// Plan hash bound to the approval; `None` only for rollback.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Actor who created the approval.
    pub created_by: Actor,
    /// Creation time.
    pub created_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Consumption time, once used.
    #[serde(default)]
    pub used_at: Option<Timestamp>,
}

/// Request to atomically validate and consume an approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCheck {
    /// Approval identifier supplied by the requester.
    pub approval_id: Uuid,
    /// Capability being invoked.
    pub capability: String,
    /// Plan hash computed for the current request; `None` for rollback.
    pub plan_hash: Option<String>,
    /// Actor invoking the operation.
    pub requester: Actor,
    /// Approver patterns from the active policy.
    pub approvers: Vec<String>,
    /// Current wall-clock time.
    pub now: Timestamp,
}

/// Why an approval could not be consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    /// No approval with that id exists.
    NotFound(String),
    /// The approval was already consumed.
    Used,
    /// The approval has expired.
    Expired,
    /// The approval authorizes another capability.
    CapabilityMismatch {
        /// Capability the approval was issued for.
        expected: String,
        /// Capability requested now.
        actual: String,
    },
    /// The approval is bound to another plan.
    PlanMismatch {
        /// Plan hash the approval was issued for.
        expected: Option<String>,
        /// Plan hash of the current request.
        actual: Option<String>,
    },
    /// The approver is not listed in the policy's `approvers`.
    NotApprover(String),
    /// The approver is the same identity as the requester.
    SelfApproval(String),
    /// The store could not be read or written.
    Io(String),
}

impl ApprovalError {
    /// Stable reason slug for machine error details.
    pub fn reason(&self) -> &'static str {
        match self {
            ApprovalError::NotFound(_) => "not_found",
            ApprovalError::Used => "used",
            ApprovalError::Expired => "expired",
            ApprovalError::CapabilityMismatch { .. } => "capability_mismatch",
            ApprovalError::PlanMismatch { .. } => "plan_mismatch",
            ApprovalError::NotApprover(_) => "not_approver",
            ApprovalError::SelfApproval(_) => "self_approval",
            ApprovalError::Io(_) => "io",
        }
    }
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApprovalError::NotFound(id) => write!(f, "approval '{id}' was not found"),
            ApprovalError::Used => write!(f, "approval has already been used"),
            ApprovalError::Expired => write!(f, "approval has expired"),
            ApprovalError::CapabilityMismatch { expected, actual } => {
                write!(f, "approval is for capability '{expected}', not '{actual}'")
            }
            ApprovalError::PlanMismatch { expected, actual } => write!(
                f,
                "approval is bound to plan {:?}, current plan is {:?}",
                expected, actual
            ),
            ApprovalError::NotApprover(actor) => {
                write!(f, "approver '{actor}' is not allowed by the policy")
            }
            ApprovalError::SelfApproval(actor) => {
                write!(f, "approver '{actor}' cannot approve their own request")
            }
            ApprovalError::Io(detail) => write!(f, "approval store I/O failed: {detail}"),
        }
    }
}

impl std::error::Error for ApprovalError {}

/// Validates an approval against a check without mutating it.
///
/// Order follows the contract: existence is checked by the caller/store, then
/// unused, expiry, capability, plan hash, approver policy and distinctness.
pub fn validate_approval(approval: &Approval, check: &ApprovalCheck) -> Result<(), ApprovalError> {
    if approval.id != check.approval_id {
        return Err(ApprovalError::NotFound(check.approval_id.to_string()));
    }
    if approval.used_at.is_some() {
        return Err(ApprovalError::Used);
    }
    if approval.expires_at <= check.now {
        return Err(ApprovalError::Expired);
    }
    if approval.capability != check.capability {
        return Err(ApprovalError::CapabilityMismatch {
            expected: approval.capability.clone(),
            actual: check.capability.clone(),
        });
    }
    if approval.plan_hash != check.plan_hash {
        return Err(ApprovalError::PlanMismatch {
            expected: approval.plan_hash.clone(),
            actual: check.plan_hash.clone(),
        });
    }
    if !check
        .approvers
        .iter()
        .any(|pattern| approval.created_by.matches(pattern))
    {
        return Err(ApprovalError::NotApprover(approval.created_by.user.clone()));
    }
    if approval.created_by.same_identity(&check.requester) {
        return Err(ApprovalError::SelfApproval(
            approval.created_by.user.clone(),
        ));
    }
    Ok(())
}

/// Persists approvals and consumes them atomically.
#[async_trait]
pub trait ApprovalStorePort: Send + Sync {
    /// Stores a newly created approval.
    async fn create(&self, approval: Approval) -> Result<(), NodError>;

    /// Atomically validates and marks one approval used.
    async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError>;

    /// Lists all approvals, newest first or in store order.
    async fn list(&self) -> Result<Vec<Approval>, NodError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::time::from_unix_secs;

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

    fn check(approval: &Approval, requester: Actor) -> ApprovalCheck {
        ApprovalCheck {
            approval_id: approval.id,
            capability: approval.capability.clone(),
            plan_hash: approval.plan_hash.clone(),
            requester,
            approvers: vec!["user:alice".into()],
            now: from_unix_secs(1_700_000_100),
        }
    }

    #[test]
    fn valid_approval_passes_validation() {
        let approval = approval();
        assert!(validate_approval(&approval, &check(&approval, actor(1001, "bob"))).is_ok());
    }

    #[test]
    fn expiry_reuse_capability_and_plan_are_rejected() {
        let approval = approval();
        let mut expired = check(&approval, actor(1001, "bob"));
        expired.now = approval.expires_at;
        assert_eq!(
            validate_approval(&approval, &expired),
            Err(ApprovalError::Expired)
        );

        let mut used = approval.clone();
        used.used_at = Some(from_unix_secs(1_700_000_050));
        assert_eq!(
            validate_approval(&used, &check(&approval, actor(1001, "bob"))),
            Err(ApprovalError::Used)
        );

        let mut wrong_cap = check(&approval, actor(1001, "bob"));
        wrong_cap.capability = "sync_apply".into();
        assert!(matches!(
            validate_approval(&approval, &wrong_cap),
            Err(ApprovalError::CapabilityMismatch { .. })
        ));

        let mut wrong_plan = check(&approval, actor(1001, "bob"));
        wrong_plan.plan_hash = Some("sha256:other".into());
        assert!(matches!(
            validate_approval(&approval, &wrong_plan),
            Err(ApprovalError::PlanMismatch { .. })
        ));
    }

    #[test]
    fn approver_must_match_policy_and_be_distinct_from_requester() {
        let approval = approval();
        let mut not_approver = check(&approval, actor(1001, "bob"));
        not_approver.approvers = vec!["user:carol".into()];
        assert!(matches!(
            validate_approval(&approval, &not_approver),
            Err(ApprovalError::NotApprover(_))
        ));
        let self_check = check(&approval, actor(1000, "alice"));
        assert!(matches!(
            validate_approval(&approval, &self_check),
            Err(ApprovalError::SelfApproval(_))
        ));
    }

    #[test]
    fn rollback_approval_has_no_plan_hash() {
        let mut approval = approval();
        approval.capability = "rollback_apply".into();
        approval.plan_hash = None;
        let mut rollback_check = check(&approval, actor(1001, "bob"));
        rollback_check.capability = "rollback_apply".into();
        rollback_check.plan_hash = None;
        assert!(validate_approval(&approval, &rollback_check).is_ok());
    }
}
