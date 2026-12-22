//! `nod approve` and `nod approvals`: approval management (P1 + H3).
//!
//! Approvals and pending requests are daemon-mediated when the local daemon is
//! reachable. The legacy shared file store is used only as a standalone
//! fallback when no mandatory system policy is loaded; with a system policy an
//! unavailable daemon fails closed.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use colored::Colorize;
use serde::Serialize;
use uuid::Uuid;

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::default_state_dir;
use crate::commands::output::OutputOptions;
use crate::domain::control::ResolvedDaemonTarget;
use crate::domain::governance::PolicySet;
use crate::domain::ports::approval_store::{
    Approval, ApprovalRequest, ApprovalRequestStatus, ApprovalStorePort,
};
use crate::domain::ports::daemon_control::DaemonControlError;
use crate::domain::time::now;
use crate::infrastructure::control::{local_daemon_socket, DaemonClient};
use crate::infrastructure::identity;
use crate::infrastructure::state::FileApprovalStore;

/// Output for `nod approvals`.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalsOutput {
    /// Stored approvals.
    pub approvals: Vec<Approval>,
    /// Pending and approved requests.
    pub requests: Vec<ApprovalRequest>,
}

fn parse_ttl(raw: &str) -> Result<Duration, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ApiError::invalid_input("approval ttl must not be empty"));
    }
    let (digits, multiplier) = match raw.chars().last() {
        Some('s') | Some('S') => (&raw[..raw.len() - 1], 1u64),
        Some('m') | Some('M') => (&raw[..raw.len() - 1], 60),
        Some('h') | Some('H') => (&raw[..raw.len() - 1], 3600),
        Some('d') | Some('D') => (&raw[..raw.len() - 1], 86_400),
        Some(character) if character.is_ascii_digit() => (raw, 1),
        _ => {
            return Err(ApiError::invalid_input(format!(
                "invalid ttl '{raw}': expected <n>s, <n>m, <n>h or <n>d"
            )))
        }
    };
    let value: u64 = digits.parse().map_err(|_| {
        ApiError::invalid_input(format!(
            "invalid ttl '{raw}': expected <n>s, <n>m, <n>h or <n>d"
        ))
    })?;
    if value == 0 {
        return Err(ApiError::invalid_input("approval ttl must be positive"));
    }
    let seconds = value
        .checked_mul(multiplier)
        .ok_or_else(|| ApiError::invalid_input("approval ttl is too large"))?;
    Ok(Duration::from_secs(seconds))
}

fn target_for(socket: Option<String>) -> ResolvedDaemonTarget {
    ResolvedDaemonTarget::Local {
        socket: socket.unwrap_or_else(local_daemon_socket),
    }
}

fn has_system_policy(policy: Option<&Arc<PolicySet>>) -> bool {
    policy.is_some_and(|policy| policy.has_system())
}

fn emit_approval(approval: &Approval, output: &OutputOptions) -> Result<(), ApiError> {
    if output.is_machine() {
        output.emit_success("approve", approval)?;
        return Ok(());
    }
    println!("{} approval {}", "✓".green(), approval.id);
    println!("  capability: {}", approval.capability);
    if let Some(hash) = &approval.plan_hash {
        println!("  plan_hash:  {hash}");
    }
    println!("  expires_at: {}", approval.expires_at.to_rfc3339());
    println!("  approver:   {}", approval.created_by.user);
    Ok(())
}

/// Creates an approval or approves a pending request.
#[allow(clippy::too_many_arguments)]
pub async fn execute_approve(
    policy: Option<Arc<PolicySet>>,
    capability: Option<String>,
    plan_hash: Option<String>,
    ttl: String,
    request_id: Option<String>,
    socket: Option<String>,
    state_dir: Option<PathBuf>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let request_uuid = request_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|error| ApiError::invalid_input(format!("invalid --request id: {error}")))?;
    let ttl_duration = parse_ttl(&ttl)?;
    let ttl_secs = ttl_duration.as_secs();
    let target = target_for(socket);
    let client = DaemonClient::from_env();
    match client
        .approval_create(
            &target,
            capability.as_deref(),
            plan_hash.as_deref(),
            Some(ttl_secs),
            request_uuid,
        )
        .await
    {
        Ok(approval) => emit_approval(&approval, output),
        Err(DaemonControlError::Unavailable(detail)) => {
            if request_uuid.is_some() {
                return Err(ApiError::from(DaemonControlError::Unavailable(detail)));
            }
            if has_system_policy(policy.as_ref()) {
                return Err(ApiError::daemon_unavailable(format!(
                    "cannot create approval through the local daemon: {detail}"
                )));
            }
            execute_approve_legacy(
                policy,
                capability,
                plan_hash,
                ttl_duration,
                state_dir,
                output,
            )
            .await
        }
        Err(other) => Err(ApiError::from(other)),
    }
}

async fn execute_approve_legacy(
    policy: Option<Arc<PolicySet>>,
    capability: Option<String>,
    plan_hash: Option<String>,
    ttl: Duration,
    state_dir: Option<PathBuf>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let Some(capability) = capability else {
        return Err(ApiError::invalid_input(
            "provide --capability or --request (pending requests require the daemon)",
        ));
    };
    let capability_id = CapabilityId::from_str(&capability).map_err(ApiError::from)?;
    let Some(policy) = policy else {
        return Err(ApiError::policy_denied(
            "approvals require a governance policy (--policy or [defaults].policy)",
        ));
    };
    let actor = identity::current_actor();
    if !actor.matches_any(policy.approvers()) {
        return Err(ApiError::policy_approval_invalid(
            format!(
                "actor '{}' is not listed in the policy approvers",
                actor.user
            ),
            "not_approver",
        ));
    }
    let plan_hash = if matches!(
        capability_id,
        CapabilityId::RollbackApply | CapabilityId::ProviderRollback
    ) {
        if plan_hash.is_some() {
            return Err(ApiError::plan_unsupported(format!(
                "{} approvals must not carry a plan hash",
                capability_id.as_str()
            )));
        }
        None
    } else {
        let hash = plan_hash.ok_or_else(|| {
            ApiError::plan_required(format!(
                "--plan-hash is required for capability '{}'",
                capability_id.as_str()
            ))
        })?;
        if hash.trim().is_empty() {
            return Err(ApiError::invalid_input("--plan-hash must not be empty"));
        }
        Some(hash)
    };
    let created_at = now();
    let duration = chrono::Duration::from_std(ttl)
        .map_err(|_| ApiError::invalid_input("approval ttl is too large"))?;
    let expires_at = created_at + duration;
    let approval = Approval {
        id: Uuid::new_v4(),
        capability: capability_id.as_str().to_string(),
        plan_hash,
        created_by: actor,
        created_at,
        expires_at,
        used_at: None,
    };
    let state_dir = state_dir.unwrap_or_else(default_state_dir);
    let store = FileApprovalStore::new(&state_dir);
    store
        .create(approval.clone())
        .await
        .map_err(ApiError::from)?;
    emit_approval(&approval, output)
}

/// Lists pending requests and approvals from the daemon, or legacy fallback.
pub async fn execute_list(
    policy: Option<Arc<PolicySet>>,
    socket: Option<String>,
    state_dir: Option<PathBuf>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let target = target_for(socket);
    let client = DaemonClient::from_env();
    let snapshot = match client.approval_list(&target).await {
        Ok(snapshot) => snapshot,
        Err(DaemonControlError::Unavailable(detail)) => {
            if has_system_policy(policy.as_ref()) {
                return Err(ApiError::daemon_unavailable(format!(
                    "cannot list approvals through the local daemon: {detail}"
                )));
            }
            let state_dir = state_dir.unwrap_or_else(default_state_dir);
            let store = FileApprovalStore::new(&state_dir);
            let approvals = store.list().await.map_err(ApiError::from)?;
            crate::domain::ports::approval_store::ApprovalSnapshot {
                approvals,
                requests: Vec::new(),
            }
        }
        Err(other) => return Err(ApiError::from(other)),
    };
    let output_value = ApprovalsOutput {
        approvals: snapshot.approvals,
        requests: snapshot.requests,
    };
    if output.is_machine() {
        output.emit_success("approvals", &output_value)?;
        return Ok(());
    }
    if output_value.approvals.is_empty() && output_value.requests.is_empty() {
        println!("{}", "No approvals or requests recorded.".dimmed());
        return Ok(());
    }
    let current = now();
    if !output_value.requests.is_empty() {
        println!("{}", "Pending requests".bold());
        for request in &output_value.requests {
            let status = match request.status {
                ApprovalRequestStatus::Approved => "approved".to_string(),
                ApprovalRequestStatus::Pending if request.is_expired(current) => {
                    "expired".to_string()
                }
                ApprovalRequestStatus::Pending => "pending".to_string(),
            };
            println!(
                "  {} {} {} {} by {} ({}) - {}",
                request.id,
                request.capability,
                request.plan_hash.as_deref().unwrap_or("-"),
                request.expires_at.to_rfc3339(),
                request.requester.user,
                status,
                request.reason
            );
        }
    }
    if !output_value.approvals.is_empty() {
        println!("{}", "Approvals".bold());
        for approval in &output_value.approvals {
            let used = approval
                .used_at
                .map(|at| format!("used at {}", at.to_rfc3339()))
                .unwrap_or_else(|| "unused".to_string());
            println!(
                "  {} {} {} {} ({}) by {}",
                approval.id,
                approval.capability,
                approval.plan_hash.as_deref().unwrap_or("-"),
                approval.expires_at.to_rfc3339(),
                used,
                approval.created_by.user
            );
        }
    }
    Ok(())
}

/// The approvals file for a state directory (useful for tests).
pub fn approvals_path(state_dir: &Path) -> PathBuf {
    FileApprovalStore::new(state_dir).path().to_path_buf()
}
