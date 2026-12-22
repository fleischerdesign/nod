//! `nod approve` and `nod approvals`: CLI-only approval management (P1).

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use colored::Colorize;
use serde::Serialize;

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::default_state_dir;
use crate::commands::output::OutputOptions;
use crate::domain::governance::PolicyDocument;
use crate::domain::ports::approval_store::{Approval, ApprovalStorePort};
use crate::domain::time::now;
use crate::infrastructure::identity;
use crate::infrastructure::state::FileApprovalStore;
use uuid::Uuid;

/// Output for `nod approvals`.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalsOutput {
    /// Stored approvals.
    pub approvals: Vec<Approval>,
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

/// Creates an approval bound to a capability and plan hash.
#[allow(clippy::too_many_arguments)]
pub async fn execute_approve(
    policy: Option<Arc<PolicyDocument>>,
    capability: String,
    plan_hash: Option<String>,
    ttl: String,
    state_dir: Option<PathBuf>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let capability_id = CapabilityId::from_str(&capability).map_err(ApiError::from)?;
    let Some(policy) = policy else {
        return Err(ApiError::policy_denied(
            "approvals require a governance policy (--policy or [defaults].policy)",
        ));
    };
    let actor = identity::current_actor();
    if !actor.matches_any(&policy.approvers) {
        return Err(ApiError::policy_approval_invalid(
            format!(
                "actor '{}' is not listed in the policy approvers",
                actor.user
            ),
            "not_approver",
        ));
    }
    let plan_hash = if capability_id == CapabilityId::RollbackApply {
        if plan_hash.is_some() {
            return Err(ApiError::plan_unsupported(
                "rollback_apply approvals must not carry a plan hash",
            ));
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
    let ttl = parse_ttl(&ttl)?;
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

    if output.is_machine() {
        output.emit_success("approve", &approval)?;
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

/// Lists recorded approvals from the shared state directory.
pub async fn execute_list(
    state_dir: Option<PathBuf>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let state_dir = state_dir.unwrap_or_else(default_state_dir);
    let store = FileApprovalStore::new(&state_dir);
    let approvals = store.list().await.map_err(ApiError::from)?;
    if output.is_machine() {
        output.emit_success("approvals", &ApprovalsOutput { approvals })?;
        return Ok(());
    }
    if approvals.is_empty() {
        println!(
            "{}",
            format!("No approvals recorded in {}", state_dir.display()).dimmed()
        );
        return Ok(());
    }
    for approval in approvals {
        let used = approval
            .used_at
            .map(|at| format!("used at {}", at.to_rfc3339()))
            .unwrap_or_else(|| "unused".to_string());
        println!(
            "{} {} {} {} ({})",
            approval.id,
            approval.capability,
            approval.plan_hash.as_deref().unwrap_or("-"),
            approval.expires_at.to_rfc3339(),
            used
        );
    }
    Ok(())
}

/// The approvals file for a state directory (useful for tests).
pub fn approvals_path(state_dir: &Path) -> PathBuf {
    FileApprovalStore::new(state_dir).path().to_path_buf()
}
