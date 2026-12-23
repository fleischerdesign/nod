//! `nod approve` and `nod approvals`: approval management (P1 + H3).
//!
//! Approvals and pending requests are daemon-first. Without a mandatory system
//! policy the embedded CLI falls back to the current private-store layout;
//! legacy shared-file stores are never used. With a system policy an
//! unavailable daemon fails closed.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use colored::Colorize;
use serde::Serialize;
use uuid::Uuid;

use crate::application::approval::ApprovalService;
use crate::application::contract::ApiError;
use crate::commands::output::OutputOptions;
use crate::commands::wiring::default_state_dir;
use crate::domain::control::ResolvedDaemonTarget;
use crate::domain::governance::PolicySet;
use crate::domain::ports::approval_store::{
    Approval, ApprovalAdminPort, ApprovalError, ApprovalRequest, ApprovalRequestStatus,
};
use crate::domain::ports::daemon_control::DaemonControlError;
use crate::domain::time::now;
use crate::infrastructure::control::{local_daemon_socket, DaemonClient};
use crate::infrastructure::identity;
use crate::infrastructure::state::PrivateApprovalStore;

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

fn map_approval_error(error: ApprovalError) -> ApiError {
    match error {
        ApprovalError::PolicyRequired => ApiError::policy_denied(
            "approvals require a governance policy (--policy or [defaults].policy)",
        ),
        ApprovalError::Unavailable(detail) => ApiError::daemon_unavailable(detail),
        ApprovalError::Io(detail) => {
            ApiError::config(format!("approval store I/O failed: {detail}"))
        }
        other => ApiError::policy_approval_invalid(other.to_string(), other.reason()),
    }
}

fn emit_approval(approval: &Approval, output: &OutputOptions) -> Result<(), ApiError> {
    if output.is_machine() {
        output.emit_success(crate::application::catalog::cli_ops::APPROVE, approval)?;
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
    let ttl_secs = parse_ttl(&ttl)?.as_secs();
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
            if request_uuid.is_some() || has_system_policy(policy.as_ref()) {
                return Err(ApiError::daemon_unavailable(format!(
                    "cannot create approval through the local daemon: {detail}"
                )));
            }
            let state_dir = state_dir.unwrap_or_else(default_state_dir);
            let store = Arc::new(PrivateApprovalStore::new(&state_dir));
            let service = ApprovalService::new(store);
            let actor = identity::current_actor();
            let approval = service
                .create(
                    &actor,
                    capability.as_deref(),
                    plan_hash.as_deref(),
                    Some(ttl_secs),
                    None,
                    policy.as_deref(),
                    now(),
                )
                .await
                .map_err(map_approval_error)?;
            emit_approval(&approval, output)
        }
        Err(other) => Err(ApiError::from(other)),
    }
}

/// Lists pending requests and approvals from the daemon, or the local private
/// store when the daemon is unavailable and no system policy is active.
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
            let store = PrivateApprovalStore::new(&state_dir);
            store.snapshot().await.map_err(ApiError::from)?
        }
        Err(other) => return Err(ApiError::from(other)),
    };
    let output_value = ApprovalsOutput {
        approvals: snapshot.approvals,
        requests: snapshot.requests,
    };
    if output.is_machine() {
        output.emit_success(
            crate::application::catalog::cli_ops::APPROVALS,
            &output_value,
        )?;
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
