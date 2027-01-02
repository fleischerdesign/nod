//! Application-layer governance: policy evaluation permits, destructive plan
//! and approval enforcement shared by operations, sync and provider flows.

use std::sync::Arc;

use uuid::Uuid;

use crate::contract::ApiError;
use nod_domain::actor::Actor;
use nod_domain::capability::builtin;
use nod_domain::errors::NodError;
use nod_domain::governance::{
    ConfigPolicySubject, PolicyConstraints, PolicyDecision, PolicyHost, PolicyRequest, PolicySet,
};
use nod_domain::host::HostEntity;
use nod_domain::ports::approval_store::{ApprovalCheck, ApprovalError, ApprovalStorePort};
use nod_domain::time::Timestamp;
use nod_domain::trust::{ApprovalAssertion, Principal, PrincipalKind, MAX_CLOCK_SKEW_SECS};

/// Result of an allowed policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyPermit {
    /// Authenticated actor that made the request.
    pub actor: Actor,
    /// Constraints imposed by the matching policy rule.
    pub constraints: PolicyConstraints,
    /// Whether an approval is required for the operation.
    pub requires_approval: bool,
}

/// A typed governance refusal that converts to both API and domain errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyFailure {
    /// Stable machine code (`policy.*` or `plan.*`).
    pub code: String,
    /// Human-readable detail.
    pub detail: String,
    /// Whether retrying may succeed.
    pub retryable: bool,
    /// Approval reason slug, when applicable.
    pub reason: Option<String>,
    /// Next allowed time for window closures.
    pub next_open: Option<Timestamp>,
}

impl PolicyFailure {
    /// Policy denied or window/max-host refusal.
    pub fn denied(code: impl Into<String>, detail: impl Into<String>) -> Self {
        let code = code.into();
        let retryable = code == "policy.window_closed";
        Self {
            code,
            detail: detail.into(),
            retryable,
            reason: None,
            next_open: None,
        }
    }

    /// Window refusal carrying its next opening time.
    pub fn window_closed(detail: impl Into<String>, next_open: Option<Timestamp>) -> Self {
        Self {
            code: "policy.window_closed".to_string(),
            detail: detail.into(),
            retryable: true,
            reason: None,
            next_open,
        }
    }

    /// Daemon-backed approval storage is unavailable (strict mode).
    pub fn daemon_unavailable(detail: impl Into<String>) -> Self {
        Self {
            code: "daemon.unavailable".to_string(),
            detail: detail.into(),
            retryable: true,
            reason: None,
            next_open: None,
        }
    }

    /// Approval refusal carrying a stable reason slug.
    pub fn approval_invalid(detail: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            code: "policy.approval_invalid".to_string(),
            detail: detail.into(),
            retryable: false,
            reason: Some(reason.into()),
            next_open: None,
        }
    }

    /// Missing approval.
    pub fn approval_required(detail: impl Into<String>) -> Self {
        Self {
            code: "policy.approval_required".to_string(),
            detail: detail.into(),
            retryable: false,
            reason: None,
            next_open: None,
        }
    }

    /// Missing plan hash.
    pub fn plan_required(detail: impl Into<String>) -> Self {
        Self {
            code: "plan.required".to_string(),
            detail: detail.into(),
            retryable: false,
            reason: None,
            next_open: None,
        }
    }

    /// Plan hash does not match the freshly computed plan.
    pub fn plan_mismatch(detail: impl Into<String>) -> Self {
        Self {
            code: "plan.mismatch".to_string(),
            detail: detail.into(),
            retryable: false,
            reason: None,
            next_open: None,
        }
    }

    /// Capability cannot be plan-bound.
    pub fn plan_unsupported(detail: impl Into<String>) -> Self {
        Self {
            code: "plan.unsupported".to_string(),
            detail: detail.into(),
            retryable: false,
            reason: None,
            next_open: None,
        }
    }

    /// Converts to the machine-facing error.
    pub fn to_api_error(&self) -> ApiError {
        match self.code.as_str() {
            "policy.window_closed" => ApiError::policy_window_closed(&self.detail, self.next_open),
            "policy.max_hosts" => ApiError::policy_max_hosts(&self.detail),
            "policy.approval_required" => ApiError::policy_approval_required(&self.detail),
            "policy.approval_invalid" => ApiError::policy_approval_invalid(
                &self.detail,
                self.reason.clone().unwrap_or_else(|| "invalid".to_string()),
            ),
            "daemon.unavailable" => ApiError::daemon_unavailable(&self.detail),
            "plan.required" => ApiError::plan_required(&self.detail),
            "plan.mismatch" => ApiError::plan_mismatch(&self.detail),
            "plan.unsupported" => ApiError::plan_unsupported(&self.detail),
            _ => ApiError::policy_denied(&self.detail),
        }
    }

    /// Converts to the domain error used by reconciler and provider use cases.
    pub fn to_nod_error(&self) -> NodError {
        NodError::Policy {
            code: self.code.clone(),
            detail: self.detail.clone(),
            retryable: self.retryable,
            reason: self.reason.clone(),
            next_open: self.next_open,
        }
    }
}

impl From<PolicyFailure> for ApiError {
    fn from(failure: PolicyFailure) -> Self {
        failure.to_api_error()
    }
}

impl From<PolicyFailure> for NodError {
    fn from(failure: PolicyFailure) -> Self {
        failure.to_nod_error()
    }
}

/// Projects discovered hosts onto the policy shape.
pub fn policy_hosts(hosts: &[HostEntity]) -> Vec<PolicyHost> {
    hosts.iter().map(PolicyHost::from_host).collect()
}

/// Merges two permits for the same operation (for example a v1-style
/// authorization step and its Policy v2 config-subject evaluation).
///
/// Tightenings combine: approval OR, plan OR, `max_hosts` min, canary hold
/// max and canary health OR.
pub fn merge_permits(left: PolicyPermit, right: PolicyPermit) -> PolicyPermit {
    let max_hosts = match (left.constraints.max_hosts, right.constraints.max_hosts) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    };
    let canary_hold_secs = match (
        left.constraints.canary_hold_secs,
        right.constraints.canary_hold_secs,
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    };
    PolicyPermit {
        actor: left.actor,
        requires_approval: left.requires_approval || right.requires_approval,
        constraints: PolicyConstraints {
            plan_required: left.constraints.plan_required || right.constraints.plan_required,
            max_hosts,
            canary_hold_secs,
            require_canary_healthy: left.constraints.require_canary_healthy
                || right.constraints.require_canary_healthy,
        },
    }
}

/// Evaluates a policy for one operation.
/// Maps a node capability (`exec.activate`) to the catalog capability used in
/// policy documents (`deploy_apply`).
pub fn policy_capability_for_node(capability: &str) -> &'static str {
    match capability {
        builtin::EXEC_EVAL | builtin::EXEC_BUILD => {
            crate::catalog::CapabilityId::FleetPlan.as_str()
        }
        builtin::EXEC_ACTIVATE => crate::catalog::CapabilityId::DeployApply.as_str(),
        builtin::EXEC_ROLLBACK => crate::catalog::CapabilityId::RollbackApply.as_str(),
        builtin::EXEC_HEALTH
        | builtin::EXEC_PROBE
        | builtin::EXEC_STATUS
        | builtin::EXEC_GENERATIONS
        | builtin::EXEC_EVENTS => crate::catalog::CapabilityId::FleetStatus.as_str(),
        builtin::EXEC_STORE => crate::catalog::CapabilityId::StoreServe.as_str(),
        builtin::GIT_SYNC | builtin::SOURCE_IMPORT => {
            crate::catalog::CapabilityId::SyncApply.as_str()
        }
        builtin::EXEC_COMMAND => builtin::EXEC_COMMAND,
        // Distributed build actions have explicit mappings; they never fall
        // back to fleet_status.
        "build.plan" => crate::catalog::CapabilityId::BuildPlan.as_str(),
        "build.cancel" => crate::catalog::CapabilityId::BuildCancel.as_str(),
        "build.status" => crate::catalog::CapabilityId::BuildStatus.as_str(),
        builtin::BUILD_EXECUTE => builtin::BUILD_EXECUTE,
        "build.lease" => "build.lease",
        "build.claim" => "build.claim",
        "build.verify" => "build.verify",
        "build.result" => "build.result",
        _ => crate::catalog::CapabilityId::FleetStatus.as_str(),
    }
}

/// Evaluates policy for a platform/peer/local principal, using explicit
/// matching grants for remote node and platform principals.
pub fn evaluate_principal_policy(
    principal: &Principal,
    policy: Option<&PolicySet>,
    capabilities: &[&str],
    hosts: &[PolicyHost],
    now: Timestamp,
) -> Result<PolicyPermit, PolicyFailure> {
    evaluate_principal_policy_with_config(principal, policy, capabilities, hosts, None, now)
}

/// Evaluates a platform/peer/local principal with an optional config subject.
pub fn evaluate_principal_policy_with_config(
    principal: &Principal,
    policy: Option<&PolicySet>,
    capabilities: &[&str],
    hosts: &[PolicyHost],
    config: Option<&ConfigPolicySubject>,
    now: Timestamp,
) -> Result<PolicyPermit, PolicyFailure> {
    let explicit_peer = matches!(
        principal.kind,
        PrincipalKind::Node | PrincipalKind::Platform
    );
    let Some(policy) = policy else {
        if explicit_peer {
            return Err(PolicyFailure::denied(
                "policy.denied",
                "remote access requires an explicit policy grant",
            ));
        }
        return Ok(PolicyPermit {
            actor: principal.as_actor().unwrap_or_default(),
            constraints: PolicyConstraints::default(),
            requires_approval: false,
        });
    };
    let decision = if explicit_peer {
        policy.evaluate_peer_candidates_with_config(principal, capabilities, hosts, config, now)
    } else {
        policy.evaluate_principal_candidates_with_config(
            principal,
            capabilities,
            hosts,
            config,
            now,
        )
    };
    match decision {
        PolicyDecision::Allow { constraints } => Ok(PolicyPermit {
            actor: principal.as_actor().unwrap_or_default(),
            constraints,
            requires_approval: false,
        }),
        PolicyDecision::RequireApproval { constraints } => Ok(PolicyPermit {
            actor: principal.as_actor().unwrap_or_default(),
            constraints,
            requires_approval: true,
        }),
        PolicyDecision::Deny {
            code,
            reason,
            retry_at,
        } => {
            if code == "policy.window_closed" {
                Err(PolicyFailure::window_closed(reason, retry_at))
            } else {
                Err(PolicyFailure::denied(code, reason))
            }
        }
    }
}

pub fn evaluate_policy(
    actor: &Actor,
    policy: Option<&PolicySet>,
    capability: &str,
    hosts: &[PolicyHost],
    now: Timestamp,
) -> Result<PolicyPermit, PolicyFailure> {
    evaluate_policy_with_config(actor, policy, capability, hosts, None, now)
}

/// Evaluates policy for one local actor operation with an optional Policy v2
/// config subject.
pub fn evaluate_policy_with_config(
    actor: &Actor,
    policy: Option<&PolicySet>,
    capability: &str,
    hosts: &[PolicyHost],
    config: Option<&ConfigPolicySubject>,
    now: Timestamp,
) -> Result<PolicyPermit, PolicyFailure> {
    let Some(policy) = policy else {
        return Ok(PolicyPermit {
            actor: actor.clone(),
            constraints: PolicyConstraints::default(),
            requires_approval: false,
        });
    };
    let decision = policy.evaluate(&PolicyRequest {
        actor: actor.clone(),
        capability: capability.to_string(),
        hosts: hosts.to_vec(),
        now,
        config: config.cloned(),
    });
    match decision {
        PolicyDecision::Allow { constraints } => Ok(PolicyPermit {
            actor: actor.clone(),
            constraints,
            requires_approval: false,
        }),
        PolicyDecision::RequireApproval { constraints } => Ok(PolicyPermit {
            actor: actor.clone(),
            constraints,
            requires_approval: true,
        }),
        PolicyDecision::Deny {
            code,
            reason,
            retry_at,
        } => {
            if code == "policy.window_closed" {
                Err(PolicyFailure::window_closed(reason, retry_at))
            } else {
                Err(PolicyFailure::denied(code, reason))
            }
        }
    }
}

/// Inputs to the destructive plan/approval enforcement helper.
pub struct DestructiveCheck {
    /// Capability being invoked.
    pub capability: String,
    /// Permit returned by policy evaluation.
    pub permit: PolicyPermit,
    /// Policy approver patterns.
    pub approvers: Vec<String>,
    /// Freshly computed plan hash, when the capability is plan-bindable.
    pub computed_plan_hash: Option<String>,
    /// Caller-supplied plan hash.
    pub provided_plan_hash: Option<String>,
    /// Caller-supplied approval id.
    pub approval_id: Option<String>,
    /// Verified platform-signed approval assertion attached to the request.
    pub approval_assertion: Option<ApprovalAssertion>,
    /// Whether this capability supports plan binding (rollback does not).
    pub plan_supported: bool,
    /// Evaluation time for expiry checks.
    pub now: Timestamp,
    /// Approval store, when bound.
    pub approvals: Option<Arc<dyn ApprovalStorePort>>,
}

/// Verifies plan binding and consumes an approval atomically.
///
/// Ordering is deliberate: plan verification happens first; an approval is
/// validated and claimed only right before the caller acts.
pub async fn enforce_destructive(check: DestructiveCheck) -> Result<(), PolicyFailure> {
    if !check.plan_supported {
        if check.permit.constraints.plan_required {
            return Err(PolicyFailure::plan_unsupported(format!(
                "capability '{}' cannot be bound to a plan hash",
                check.capability
            )));
        }
    } else {
        if check.permit.constraints.plan_required && check.provided_plan_hash.is_none() {
            return Err(PolicyFailure::plan_required(format!(
                "policy requires a plan hash for '{}'",
                check.capability
            )));
        }
        if let Some(provided) = &check.provided_plan_hash {
            match &check.computed_plan_hash {
                Some(computed) if computed == provided => {}
                Some(computed) => {
                    return Err(PolicyFailure::plan_mismatch(format!(
                        "plan hash mismatch: supplied '{provided}', current plan is '{computed}'"
                    )));
                }
                None => {
                    return Err(PolicyFailure::plan_mismatch(
                        "cannot verify a plan hash without a computed plan",
                    ));
                }
            }
        }
    }

    let approval_plan_hash = if check.plan_supported {
        check
            .computed_plan_hash
            .clone()
            .or_else(|| check.provided_plan_hash.clone())
    } else {
        None
    };

    if check.permit.requires_approval
        && check.approval_id.is_none()
        && check.approval_assertion.is_none()
    {
        return Err(PolicyFailure::approval_required(format!(
            "capability '{}' requires an approval",
            check.capability
        )));
    }

    if let Some(assertion) = &check.approval_assertion {
        validate_approval_assertion(assertion, &check, approval_plan_hash.as_deref())?;
        return Ok(());
    }

    let Some(id_text) = check.approval_id.as_deref() else {
        return Ok(());
    };
    let approval_id = Uuid::parse_str(id_text).map_err(|error| {
        PolicyFailure::approval_invalid(
            format!("invalid approval id '{id_text}': {error}"),
            "invalid_id",
        )
    })?;
    let Some(store) = check.approvals.as_ref() else {
        return Err(PolicyFailure::approval_invalid(
            "no approval store is configured",
            "store_unavailable",
        ));
    };
    let approval_check = ApprovalCheck {
        approval_id,
        capability: check.capability.clone(),
        plan_hash: approval_plan_hash,
        requester: check.permit.actor.clone(),
        approvers: check.approvers.clone(),
        now: check.now,
    };
    store
        .consume(approval_check)
        .await
        .map_err(|error| match error {
            ApprovalError::Unavailable(detail) => PolicyFailure::daemon_unavailable(detail),
            other => PolicyFailure::approval_invalid(other.to_string(), other.reason()),
        })?;
    Ok(())
}

fn validate_approval_assertion(
    assertion: &ApprovalAssertion,
    check: &DestructiveCheck,
    plan_hash: Option<&str>,
) -> Result<(), PolicyFailure> {
    assertion
        .validate_fields()
        .map_err(|error| PolicyFailure::approval_invalid(error.to_string(), "invalid_assertion"))?;
    if assertion.approver.kind == PrincipalKind::LocalAgent {
        return Err(PolicyFailure::approval_invalid(
            "agent principal cannot approve capabilities",
            "agent_not_allowed",
        ));
    }
    if check.now >= assertion.expires_at {
        return Err(PolicyFailure::approval_invalid(
            "approval assertion has expired",
            "expired",
        ));
    }
    if check.now < assertion.issued_at
        && (assertion.issued_at - check.now).num_seconds() > MAX_CLOCK_SKEW_SECS
    {
        return Err(PolicyFailure::approval_invalid(
            "approval assertion is not valid yet",
            "not_yet_valid",
        ));
    }
    if let Some(requester) = &assertion.requester {
        if requester.display_id() == assertion.approver.display_id() {
            return Err(PolicyFailure::approval_invalid(
                "approver must be distinct from requester",
                "self_approval",
            ));
        }
    }
    let capability = assertion.capability.as_str();
    if capability != check.capability && policy_capability_for_node(capability) != check.capability
    {
        return Err(PolicyFailure::approval_invalid(
            format!(
                "approval capability '{}' does not match '{}'",
                capability, check.capability
            ),
            "capability_mismatch",
        ));
    }
    if check.plan_supported {
        match plan_hash {
            Some(plan_hash) if plan_hash == assertion.plan_hash => {}
            Some(_) => {
                return Err(PolicyFailure::approval_invalid(
                    "approval plan hash does not match the operation plan",
                    "plan_mismatch",
                ));
            }
            None => {
                return Err(PolicyFailure::approval_invalid(
                    "approval assertion requires a plan hash",
                    "plan_mismatch",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use nod_domain::capability::NodeCapabilityId;
    use nod_domain::governance::{PolicyDocument, PolicyEffect, PolicyRule};
    use nod_domain::identity::{NodeKeypair, Nonce, Signature};
    use nod_domain::ports::approval_store::{Approval, ApprovalError};
    use nod_domain::time::from_unix_secs;

    fn actor(uid: u32, user: &str) -> Actor {
        Actor {
            uid,
            user: user.to_string(),
            groups: Vec::new(),

            agent: None,
        }
    }

    fn document(effect: PolicyEffect, require_plan: bool) -> PolicySet {
        PolicySet::from_document(PolicyDocument {
            version: 1,
            default: PolicyEffect::Deny,
            approvers: vec!["user:alice".into()],
            rules: vec![PolicyRule {
                id: "r".into(),
                actors: vec!["*".into()],
                capabilities: vec!["deploy_apply".into()],
                scope: None,
                effect,
                require_plan,
                max_hosts: None,
                windows: vec![],
                canary_hold_secs: None,
                require_canary_healthy: false,

                surfaces: Vec::new(),
                option_paths: Vec::new(),
            }],
        })
    }

    #[test]
    fn no_policy_allows_everything() {
        let permit =
            evaluate_policy(&actor(1, "a"), None, "deploy_apply", &[], from_unix_secs(1)).unwrap();
        assert!(!permit.constraints.plan_required);
        assert!(!permit.requires_approval);
    }

    #[test]
    fn require_approval_sets_permit_flag() {
        let doc = document(PolicyEffect::RequireApproval, false);
        let permit = evaluate_policy(
            &actor(1, "a"),
            Some(&doc),
            "deploy_apply",
            &[],
            from_unix_secs(1),
        )
        .unwrap();
        assert!(permit.requires_approval);
    }

    struct MemoryApprovals {
        approvals: std::sync::Mutex<Vec<Approval>>,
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

    fn permit(requires_approval: bool, plan_required: bool) -> PolicyPermit {
        PolicyPermit {
            actor: actor(1001, "bob"),
            constraints: PolicyConstraints {
                plan_required,
                ..Default::default()
            },
            requires_approval,
        }
    }

    #[tokio::test]
    async fn plan_mismatch_and_missing_plan_fail_before_approval() {
        let store = Arc::new(MemoryApprovals {
            approvals: std::sync::Mutex::new(Vec::new()),
        });
        let error = enforce_destructive(DestructiveCheck {
            capability: "deploy_apply".into(),
            permit: permit(false, true),
            approvers: vec!["user:alice".into()],
            computed_plan_hash: Some("sha256:abc".into()),
            provided_plan_hash: None,
            approval_id: None,
            approval_assertion: None,
            plan_supported: true,
            now: from_unix_secs(10),
            approvals: Some(store.clone()),
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "plan.required");

        let error = enforce_destructive(DestructiveCheck {
            capability: "deploy_apply".into(),
            permit: permit(false, false),
            approvers: vec!["user:alice".into()],
            computed_plan_hash: Some("sha256:abc".into()),
            provided_plan_hash: Some("sha256:wrong".into()),
            approval_id: None,
            approval_assertion: None,
            plan_supported: true,
            now: from_unix_secs(10),
            approvals: Some(store),
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "plan.mismatch");
    }

    #[tokio::test]
    async fn approval_required_and_consumption_work() {
        let store = Arc::new(MemoryApprovals {
            approvals: std::sync::Mutex::new(Vec::new()),
        });
        let error = enforce_destructive(DestructiveCheck {
            capability: "deploy_apply".into(),
            permit: permit(true, false),
            approvers: vec!["user:alice".into()],
            computed_plan_hash: Some("sha256:abc".into()),
            provided_plan_hash: None,
            approval_id: None,
            approval_assertion: None,
            plan_supported: true,
            now: from_unix_secs(10),
            approvals: Some(store.clone()),
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "policy.approval_required");

        let approval = Approval {
            id: Uuid::new_v4(),
            capability: "deploy_apply".into(),
            plan_hash: Some("sha256:abc".into()),
            created_by: actor(1000, "alice"),
            created_at: from_unix_secs(1),
            expires_at: from_unix_secs(100),
            used_at: None,
        };
        store.create(approval.clone()).await.unwrap();
        enforce_destructive(DestructiveCheck {
            capability: "deploy_apply".into(),
            permit: permit(true, false),
            approvers: vec!["user:alice".into()],
            computed_plan_hash: Some("sha256:abc".into()),
            provided_plan_hash: None,
            approval_id: Some(approval.id.to_string()),
            approval_assertion: None,
            plan_supported: true,
            now: from_unix_secs(10),
            approvals: Some(store.clone()),
        })
        .await
        .unwrap();
        let error = enforce_destructive(DestructiveCheck {
            capability: "deploy_apply".into(),
            permit: permit(true, false),
            approvers: vec!["user:alice".into()],
            computed_plan_hash: Some("sha256:abc".into()),
            provided_plan_hash: None,
            approval_id: Some(approval.id.to_string()),
            approval_assertion: None,
            plan_supported: true,
            now: from_unix_secs(11),
            approvals: Some(store),
        })
        .await
        .unwrap_err();
        assert_eq!(error.reason.as_deref(), Some("used"));
    }

    #[tokio::test]
    async fn concurrent_config_commit_approval_consume_succeeds_once() {
        let store = Arc::new(MemoryApprovals {
            approvals: std::sync::Mutex::new(Vec::new()),
        });
        let digest = "a".repeat(64);
        let approval = Approval {
            id: Uuid::new_v4(),
            capability: "config_commit".into(),
            plan_hash: Some(digest.clone()),
            created_by: actor(1001, "bob"),
            created_at: from_unix_secs(1),
            expires_at: from_unix_secs(100),
            used_at: None,
        };
        store.create(approval.clone()).await.unwrap();
        let make_check = || DestructiveCheck {
            capability: "config_commit".into(),
            permit: PolicyPermit {
                actor: actor(1000, "alice"),
                constraints: PolicyConstraints::default(),
                requires_approval: true,
            },
            approvers: vec!["user:bob".into()],
            computed_plan_hash: Some(digest.clone()),
            provided_plan_hash: None,
            approval_id: Some(approval.id.to_string()),
            approval_assertion: None,
            plan_supported: true,
            now: from_unix_secs(10),
            approvals: Some(store.clone()),
        };
        let (first, second) = tokio::join!(
            enforce_destructive(make_check()),
            enforce_destructive(make_check())
        );
        let successes = [&first, &second]
            .iter()
            .filter(|result| result.is_ok())
            .count();
        let used = [first, second]
            .into_iter()
            .filter_map(Result::err)
            .filter(|error| error.reason.as_deref() == Some("used"))
            .count();
        assert_eq!(successes, 1);
        assert_eq!(used, 1);
    }

    #[tokio::test]
    async fn local_agent_approval_assertion_is_refused() {
        let key = NodeKeypair::from_secret_bytes([7; 32]);
        let assertion = ApprovalAssertion {
            approval_id: "approval-agent".into(),
            requester: None,
            approver: Principal::local_agent("ci", Some("alice".into())),
            capability: NodeCapabilityId::parse("exec.activate").unwrap(),
            plan_hash: "sha256:abc".into(),
            tenant: None,
            trust_domain: None,
            issued_at: from_unix_secs(1),
            expires_at: from_unix_secs(100),
            nonce: Nonce::from_bytes([3; 32]),
            signer: key.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        let error = enforce_destructive(DestructiveCheck {
            capability: "deploy_apply".into(),
            permit: permit(true, false),
            approvers: vec!["*".into()],
            computed_plan_hash: Some("sha256:abc".into()),
            provided_plan_hash: None,
            approval_id: None,
            approval_assertion: Some(assertion),
            plan_supported: true,
            now: from_unix_secs(10),
            approvals: None,
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, "policy.approval_invalid");
        assert_eq!(error.reason.as_deref(), Some("agent_not_allowed"));
    }

    #[test]
    fn merged_permits_tighten_every_constraint() {
        let left = PolicyPermit {
            actor: actor(1000, "alice"),
            constraints: PolicyConstraints {
                plan_required: false,
                max_hosts: Some(5),
                canary_hold_secs: Some(10),
                require_canary_healthy: false,
            },
            requires_approval: false,
        };
        let right = PolicyPermit {
            actor: actor(1001, "bob"),
            constraints: PolicyConstraints {
                plan_required: true,
                max_hosts: Some(2),
                canary_hold_secs: Some(30),
                require_canary_healthy: true,
            },
            requires_approval: true,
        };
        let merged = merge_permits(left, right);
        assert_eq!(merged.actor.user, "alice");
        assert!(merged.requires_approval);
        assert!(merged.constraints.plan_required);
        assert_eq!(merged.constraints.max_hosts, Some(2));
        assert_eq!(merged.constraints.canary_hold_secs, Some(30));
        assert!(merged.constraints.require_canary_healthy);
    }

    #[test]
    fn build_actions_have_explicit_policy_mappings() {
        for action in [
            "build.plan",
            "build.lease",
            "build.claim",
            builtin::BUILD_EXECUTE,
            "build.verify",
            "build.result",
            "build.cancel",
            "build.status",
        ] {
            let mapped = policy_capability_for_node(action);
            assert_ne!(
                mapped,
                crate::catalog::CapabilityId::FleetStatus.as_str(),
                "{action}"
            );
            assert!(!mapped.is_empty());
        }
        assert_eq!(
            policy_capability_for_node("build.cancel"),
            crate::catalog::CapabilityId::BuildCancel.as_str()
        );
        assert_eq!(
            policy_capability_for_node("build.status"),
            crate::catalog::CapabilityId::BuildStatus.as_str()
        );
        assert_eq!(
            policy_capability_for_node("build.plan"),
            crate::catalog::CapabilityId::BuildPlan.as_str()
        );
        assert_eq!(
            policy_capability_for_node(builtin::BUILD_EXECUTE),
            builtin::BUILD_EXECUTE
        );
    }
}
