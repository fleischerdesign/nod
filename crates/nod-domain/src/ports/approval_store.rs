//! Approval store port: persisted, single-use approvals bound to a capability
//! and (for destructive operations) a plan hash, plus daemon-mediated pending
//! approval requests (H3).

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::actor::Actor;
use crate::errors::NodError;
use crate::time::Timestamp;

/// Whether an approval target accepts a plan hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPlanPolicy {
    /// A non-empty plan hash is required.
    Required,
    /// A plan hash is rejected.
    Forbidden,
    /// A plan hash is optional (open operation ids and non-plan operations).
    Optional,
}

/// Metadata describing whether an operation accepts approvals and how its
/// approval binds to a plan hash. The application catalog derives this from
/// capability descriptors; open/plugin operation ids default to optional.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalTargetPolicy {
    /// Whether the operation accepts approvals at all.
    pub accepted: bool,
    /// Plan-hash binding rule.
    pub plan: ApprovalPlanPolicy,
}

impl ApprovalTargetPolicy {
    /// Operation does not accept approvals.
    pub const fn unsupported() -> Self {
        Self {
            accepted: false,
            plan: ApprovalPlanPolicy::Optional,
        }
    }

    /// Operation accepts approvals bound to a required plan hash.
    pub const fn plan_required() -> Self {
        Self {
            accepted: true,
            plan: ApprovalPlanPolicy::Required,
        }
    }

    /// Operation accepts approvals and rejects a plan hash.
    pub const fn plan_forbidden() -> Self {
        Self {
            accepted: true,
            plan: ApprovalPlanPolicy::Forbidden,
        }
    }

    /// Open operation id: accepted with an optional plan hash.
    pub const fn open() -> Self {
        Self {
            accepted: true,
            plan: ApprovalPlanPolicy::Optional,
        }
    }
}

/// Default approval/request lifetime in seconds (15 minutes).
pub const DEFAULT_APPROVAL_TTL_SECS: u64 = 15 * 60;
/// Maximum approval/request lifetime in seconds (7 days).
pub const MAX_APPROVAL_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// Maximum pending requests per requester actor.
pub const MAX_PENDING_REQUESTS_PER_ACTOR: usize = 20;
/// Maximum pending requests in one store.
pub const MAX_PENDING_REQUESTS: usize = 200;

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

/// Lifecycle state of a pending approval request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRequestStatus {
    /// Waiting for an approver.
    #[default]
    Pending,
    /// Approved; an approval with the same id exists.
    Approved,
}

/// A pending request for an approval created by a requester (H3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalRequest {
    /// Unique request identifier; becomes the approval id once approved.
    pub id: Uuid,
    /// Capability the requester wants to run.
    pub capability: String,
    /// Plan hash bound to the request, when required.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Actor asking for approval.
    pub requester: Actor,
    /// Human-readable reason for the request.
    pub reason: String,
    /// Creation time.
    pub created_at: Timestamp,
    /// Expiry time of the request (and of the resulting approval).
    pub expires_at: Timestamp,
    /// Request status.
    #[serde(default)]
    pub status: ApprovalRequestStatus,
}

impl ApprovalRequest {
    /// Whether the request has expired at `now`.
    pub fn is_expired(&self, now: Timestamp) -> bool {
        self.expires_at <= now
    }
}

/// All approvals and pending requests known to a store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalSnapshot {
    /// Created approvals.
    pub approvals: Vec<Approval>,
    /// Pending and approved requests.
    #[serde(default)]
    pub requests: Vec<ApprovalRequest>,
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
    /// An agent actor may not approve any capability.
    AgentNotAllowed(String),
    /// The capability does not accept approvals.
    UnsupportedCapability(String),
    /// The capability requires a plan hash but none was supplied.
    PlanRequired(String),
    /// The capability cannot be bound to a plan hash.
    PlanNotAllowed(String),
    /// The TTL is outside the allowed bounds.
    InvalidTtl(String),
    /// Too many pending requests exist.
    TooManyPending(String),
    /// A policy is required for this approval operation.
    PolicyRequired,
    /// Invalid approval input.
    InvalidInput(String),
    /// The daemon approval backend is unavailable.
    Unavailable(String),
    /// A remote daemon rejected the approval operation.
    Remote {
        /// Stable reason slug returned by the daemon.
        reason: String,
        /// Human-readable detail.
        detail: String,
    },
    /// The store could not be read or written.
    Io(String),
}

impl ApprovalError {
    /// Stable reason slug for machine error details.
    pub fn reason(&self) -> &str {
        match self {
            ApprovalError::NotFound(_) => "not_found",
            ApprovalError::Used => "used",
            ApprovalError::Expired => "expired",
            ApprovalError::CapabilityMismatch { .. } => "capability_mismatch",
            ApprovalError::PlanMismatch { .. } => "plan_mismatch",
            ApprovalError::NotApprover(_) => "not_approver",
            ApprovalError::SelfApproval(_) => "self_approval",
            ApprovalError::AgentNotAllowed(_) => "agent_not_allowed",
            ApprovalError::UnsupportedCapability(_) => "unsupported_capability",
            ApprovalError::PlanRequired(_) => "plan_required",
            ApprovalError::PlanNotAllowed(_) => "plan_unsupported",
            ApprovalError::InvalidTtl(_) => "invalid_ttl",
            ApprovalError::TooManyPending(_) => "pending_limit",
            ApprovalError::PolicyRequired => "policy_required",
            ApprovalError::InvalidInput(_) => "invalid_input",
            ApprovalError::Unavailable(_) => "unavailable",
            ApprovalError::Remote { reason, .. } => reason.as_str(),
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
            ApprovalError::AgentNotAllowed(actor) => {
                write!(f, "agent actor '{actor}' cannot approve capabilities")
            }
            ApprovalError::UnsupportedCapability(capability) => {
                write!(f, "capability '{capability}' does not accept approvals")
            }
            ApprovalError::PlanRequired(capability) => {
                write!(f, "capability '{capability}' requires a plan hash")
            }
            ApprovalError::PlanNotAllowed(capability) => {
                write!(
                    f,
                    "capability '{capability}' cannot be bound to a plan hash"
                )
            }
            ApprovalError::InvalidTtl(detail) => write!(f, "invalid approval ttl: {detail}"),
            ApprovalError::TooManyPending(detail) => {
                write!(f, "too many pending approval requests: {detail}")
            }
            ApprovalError::PolicyRequired => {
                write!(f, "approvals require a governance policy")
            }
            ApprovalError::InvalidInput(detail) => write!(f, "invalid approval input: {detail}"),
            ApprovalError::Unavailable(detail) => {
                write!(f, "daemon approval backend unavailable: {detail}")
            }
            ApprovalError::Remote { reason, detail } => {
                write!(f, "approval rejected ({reason}): {detail}")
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
    if approval.created_by.agent.is_some() {
        return Err(ApprovalError::AgentNotAllowed(
            approval.created_by.user.clone(),
        ));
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

/// Validates capability and plan-hash rules for an approval or request using
/// the operation metadata supplied by the caller.
pub fn validate_approval_target(
    capability: &str,
    plan_hash: Option<&str>,
    policy: ApprovalTargetPolicy,
) -> Result<(), ApprovalError> {
    let capability = capability.trim();
    if capability.is_empty() || capability.len() > 128 {
        return Err(ApprovalError::InvalidInput(
            "capability id must be 1..=128 characters".to_string(),
        ));
    }
    if capability.chars().any(|character| character.is_control()) {
        return Err(ApprovalError::InvalidInput(
            "capability id must not contain control characters".to_string(),
        ));
    }
    if !policy.accepted {
        return Err(ApprovalError::UnsupportedCapability(capability.to_string()));
    }
    match policy.plan {
        ApprovalPlanPolicy::Forbidden => {
            if plan_hash.is_some() {
                return Err(ApprovalError::PlanNotAllowed(capability.to_string()));
            }
        }
        ApprovalPlanPolicy::Required => {
            let Some(plan_hash) = plan_hash.map(str::trim).filter(|value| !value.is_empty()) else {
                return Err(ApprovalError::PlanRequired(capability.to_string()));
            };
            if capability == "config_commit"
                && (plan_hash.len() != 64
                    || !plan_hash
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
            {
                return Err(ApprovalError::InvalidInput(
                    "plan hash for config_commit must be a bare 64-hex proposal digest".to_string(),
                ));
            }
        }
        ApprovalPlanPolicy::Optional => {
            if plan_hash.is_some_and(|hash| hash.trim().is_empty()) {
                return Err(ApprovalError::InvalidInput(
                    "plan hash must not be empty".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Validates TTL bounds and returns the effective lifetime in seconds.
pub fn validate_approval_ttl(ttl_secs: Option<u64>) -> Result<u64, ApprovalError> {
    let ttl = ttl_secs.unwrap_or(DEFAULT_APPROVAL_TTL_SECS);
    if ttl == 0 || ttl > MAX_APPROVAL_TTL_SECS {
        return Err(ApprovalError::InvalidTtl(format!(
            "ttl must be between 1 and {MAX_APPROVAL_TTL_SECS} seconds"
        )));
    }
    Ok(ttl)
}

/// Computes an expiry timestamp from `now` and a validated TTL.
pub fn approval_expiry(now: Timestamp, ttl_secs: u64) -> Result<Timestamp, ApprovalError> {
    let seconds = i64::try_from(ttl_secs)
        .map_err(|_| ApprovalError::InvalidTtl("ttl is too large".to_string()))?;
    Ok(now + chrono::Duration::seconds(seconds))
}

/// Validates that a pending request may be approved by `approver`.
pub fn validate_request_approval(
    request: &ApprovalRequest,
    approver: &Actor,
    now: Timestamp,
) -> Result<(), ApprovalError> {
    if request.status != ApprovalRequestStatus::Pending {
        return Err(ApprovalError::Used);
    }
    if request.is_expired(now) {
        return Err(ApprovalError::Expired);
    }
    if approver.agent.is_some() {
        return Err(ApprovalError::AgentNotAllowed(approver.user.clone()));
    }
    if request.requester.same_identity(approver) {
        return Err(ApprovalError::SelfApproval(approver.user.clone()));
    }
    Ok(())
}

/// Record of a platform-signed approval assertion consumed once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AssertionConsumption {
    /// Approval assertion identifier.
    pub approval_id: String,
    /// Capability the assertion authorized.
    pub capability: String,
    /// Plan hash bound to the assertion.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Assertion expiry.
    pub expires_at: Timestamp,
    /// Consumption time.
    pub consumed_at: Timestamp,
}

/// Persists single-use platform approval assertions atomically.
#[async_trait]
pub trait ApprovalAssertionPort: Send + Sync {
    /// Atomically records one consumed assertion, rejecting duplicates.
    async fn consume_assertion(
        &self,
        consumption: AssertionConsumption,
    ) -> Result<(), ApprovalError>;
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

/// Daemon-side approval administration: pending requests and atomic approval.
#[async_trait]
pub trait ApprovalAdminPort: ApprovalStorePort + std::fmt::Debug {
    /// Stores a newly created pending request.
    async fn create_request(&self, request: ApprovalRequest) -> Result<(), ApprovalError>;

    /// Atomically transitions a pending request to approved and stores the
    /// approval with the same id.
    async fn approve_request(
        &self,
        request_id: Uuid,
        approver: Actor,
        now: Timestamp,
    ) -> Result<Approval, ApprovalError>;

    /// Reads one request by id.
    async fn get_request(&self, request_id: Uuid) -> Result<Option<ApprovalRequest>, NodError>;

    /// Lists all pending/approved requests.
    async fn list_requests(&self) -> Result<Vec<ApprovalRequest>, NodError>;

    /// Lists approvals and requests together.
    async fn snapshot(&self) -> Result<ApprovalSnapshot, NodError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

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

    #[test]
    fn config_commit_approvals_bind_bare_hex_and_refuse_agent_approvers() {
        let policy = ApprovalTargetPolicy::plan_required();
        let digest = "a".repeat(64);
        assert!(validate_approval_target("config_commit", Some(&digest), policy).is_ok());
        assert!(matches!(
            validate_approval_target("config_commit", None, policy),
            Err(ApprovalError::PlanRequired(_))
        ));
        assert!(matches!(
            validate_approval_target("config_commit", Some("sha256:abc"), policy),
            Err(ApprovalError::InvalidInput(_))
        ));
        assert!(matches!(
            validate_approval_target("config_commit", Some("A".repeat(64).as_str()), policy),
            Err(ApprovalError::InvalidInput(_))
        ));

        let mut approval = approval();
        approval.capability = "config_commit".into();
        approval.plan_hash = Some(digest.clone());
        approval.created_by.agent = Some("ci".into());
        let mut approval_check = check(&approval, actor(1001, "bob"));
        approval_check.capability = "config_commit".into();
        approval_check.plan_hash = Some(digest.clone());
        approval_check.approvers = vec!["*".into()];
        assert_eq!(
            validate_approval(&approval, &approval_check),
            Err(ApprovalError::AgentNotAllowed("alice".into()))
        );

        let request = ApprovalRequest {
            id: uuid::Uuid::new_v4(),
            capability: "config_commit".into(),
            plan_hash: Some(digest),
            requester: actor(1000, "alice"),
            reason: "approve".into(),
            created_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_900),
            status: ApprovalRequestStatus::Pending,
        };
        let mut agent = actor(1001, "bob");
        agent.agent = Some("ci".into());
        assert_eq!(
            validate_request_approval(&request, &agent, from_unix_secs(1_700_000_100)),
            Err(ApprovalError::AgentNotAllowed("bob".into()))
        );
        assert_eq!(
            err_reason(&ApprovalError::AgentNotAllowed("bob".into())),
            "agent_not_allowed"
        );
    }

    #[test]
    fn agents_are_refused_as_approvers_for_every_capability() {
        let mut approval = approval();
        approval.created_by.agent = Some("ci".into());
        let mut approval_check = check(&approval, actor(1001, "bob"));
        approval_check.approvers = vec!["*".into()];
        assert_eq!(
            validate_approval(&approval, &approval_check),
            Err(ApprovalError::AgentNotAllowed("alice".into()))
        );

        let mut request = ApprovalRequest {
            id: uuid::Uuid::new_v4(),
            capability: "deploy_apply".into(),
            plan_hash: Some("sha256:abc".into()),
            requester: actor(1000, "alice"),
            reason: "approve deploy".into(),
            created_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_900),
            status: ApprovalRequestStatus::Pending,
        };
        let mut agent = actor(1001, "bob");
        agent.agent = Some("ci".into());
        assert_eq!(
            validate_request_approval(&request, &agent, from_unix_secs(1_700_000_100)),
            Err(ApprovalError::AgentNotAllowed("bob".into()))
        );
        request.status = ApprovalRequestStatus::Pending;
        assert_eq!(
            validate_request_approval(&request, &actor(1001, "bob"), from_unix_secs(1_700_000_100)),
            Ok(())
        );
    }

    fn err_reason(error: &ApprovalError) -> &str {
        error.reason()
    }
}
