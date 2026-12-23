//! `approval_request`: create a pending approval request through the daemon.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::operations::OperationsContext;
use nod_domain::control::ResolvedDaemonTarget;
use nod_domain::ports::approval_store::ApprovalRequest;
use nod_domain::time::now;

/// Input for `approval_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequestInput {
    /// Destructive capability to authorize (for example `deploy_apply`).
    pub capability: String,
    /// Plan hash returned by a plan operation; omitted for rollback capabilities.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Human-readable reason for the request.
    pub reason: String,
    /// Request lifetime in seconds (default 900, max 604800).
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

/// Creates a pending approval request via the local daemon.
pub async fn approval_request(
    ctx: &OperationsContext,
    input: ApprovalRequestInput,
) -> Result<ApprovalRequest, ApiError> {
    ctx.authorize(CapabilityId::ApprovalRequest.as_str(), &[], now())?;
    let target = ResolvedDaemonTarget::Local {
        socket: ctx.local_daemon_socket(),
    };
    ctx.daemon()?
        .approval_request(
            &target,
            &input.capability,
            input.plan_hash.as_deref(),
            &input.reason,
            input.ttl_secs,
        )
        .await
        .map_err(ApiError::from)
}
