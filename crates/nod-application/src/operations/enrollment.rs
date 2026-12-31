//! Coordinator enrollment catalog operations (ADR-092, spec section 8).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::enrollment::{
    EnrollmentOperator, EnrollmentService, EnrollmentStatusView, TokenIssueParams,
};
use crate::governance::{enforce_destructive, DestructiveCheck};
use crate::operations::OperationsContext;
use nod_domain::actor::Actor;
use nod_domain::enrollment::{
    DeviceStateFilter, EnrollmentDeviceSummary, EnrollmentError, EnrollmentTokenSummary,
    EnrollmentTokenV1, TokenKind, TokenStatusFilter,
};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeId;
use nod_domain::time::{now, Timestamp};

/// Input for `enrollment_status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentStatusInput {}

/// Output for `enrollment_status`.
pub type EnrollmentStatusOutput = EnrollmentStatusView;

/// Input for `enrollment_tokens`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentTokensInput {
    /// Filter by token status (active|revoked|expired|all; default all).
    #[serde(default)]
    pub state: Option<TokenStatusFilter>,
}

/// Output for `enrollment_tokens`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentTokensOutput {
    /// Token metadata (never credentials, signatures or nonces).
    pub tokens: Vec<EnrollmentTokenSummary>,
}

/// Input for `enrollment_devices`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentDevicesInput {
    /// Filter by device state (pending|active|rejected|expired|revoked|all;
    /// default pending).
    #[serde(default)]
    pub state: Option<DeviceStateFilter>,
}

/// Output for `enrollment_devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentDevicesOutput {
    /// Device summaries.
    pub devices: Vec<EnrollmentDeviceSummary>,
}

/// Token kind accepted by `enrollment_token_issue` (`single-device`|`batch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EnrollmentTokenKindInput {
    /// Single-device token.
    #[serde(alias = "single_device")]
    SingleDevice,
    /// Batch token.
    Batch,
}

impl From<EnrollmentTokenKindInput> for TokenKind {
    fn from(value: EnrollmentTokenKindInput) -> Self {
        match value {
            EnrollmentTokenKindInput::SingleDevice => TokenKind::SingleDevice,
            EnrollmentTokenKindInput::Batch => TokenKind::Batch,
        }
    }
}

/// Input for `enrollment_token_issue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentTokenIssueInput {
    /// Token kind (`single-device` or `batch`).
    pub kind: EnrollmentTokenKindInput,
    /// Optional hostname binding (single-device only; required for
    /// re-enrollment).
    #[serde(default, alias = "host_binding")]
    pub host: Option<String>,
    /// Optional active old device node id for a re-enrollment token.
    #[serde(default)]
    pub replace_node_id: Option<NodeId>,
    /// Explicit maximum uses (required for batch, 1..=1000; fixed to 1 for
    /// single-device).
    #[serde(default)]
    pub max_uses: Option<u32>,
    /// Token lifetime in seconds (default 86400; 300..=2592000).
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// Exclusive output file for the credential (mode 0600, no symlinks or
    /// existing paths); the credential is not returned inline when set.
    #[serde(default)]
    pub token_out: Option<PathBuf>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `enrollment_token_issue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentTokenIssueOutput {
    /// Complete credential returned once; null when written to `token_out`.
    pub token: Option<EnrollmentTokenV1>,
    /// Path the credential was written to, when `--token-out` was used.
    #[serde(default)]
    pub token_out: Option<String>,
    /// Secret-free token metadata.
    pub summary: EnrollmentTokenSummary,
}

/// Input for `enrollment_token_revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentTokenRevokeInput {
    /// Token id to revoke.
    pub token_id: String,
    /// Optional revocation reason (<=256 printable characters).
    #[serde(default)]
    pub reason: Option<String>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `enrollment_token_revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentTokenRevokeOutput {
    /// Revoked token metadata summary.
    pub token: EnrollmentTokenSummary,
}

/// Input for `enrollment_device_accept`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentDeviceAcceptInput {
    /// Pending device node id.
    pub node_id: NodeId,
    /// Optional hostname to assign (1..=255; must match the token binding for
    /// re-enrollment).
    #[serde(default)]
    pub hostname: Option<String>,
    /// Optional existing configuration/profile reference (<=128 printable
    /// characters, opaque).
    #[serde(default)]
    pub profile: Option<String>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `enrollment_device_accept`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentDeviceAcceptOutput {
    /// Accepted device summary.
    pub device: EnrollmentDeviceSummary,
}

/// Input for `enrollment_device_reject`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentDeviceRejectInput {
    /// Pending device node id.
    pub node_id: NodeId,
    /// Optional rejection reason (<=256 printable characters).
    #[serde(default)]
    pub reason: Option<String>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `enrollment_device_reject`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentDeviceRejectOutput {
    /// Rejected device summary.
    pub device: EnrollmentDeviceSummary,
}

fn enrollment_error(error: EnrollmentError) -> ApiError {
    ApiError::from(NodError::Enrollment(error))
}

fn enrollment_service(ctx: &OperationsContext) -> Result<Arc<EnrollmentService>, ApiError> {
    ctx.enrollment_service()
        .map_err(|_| enrollment_error(EnrollmentError::Disabled))
}

fn operator_principal_id(
    actor: &Actor,
    principal: Option<&nod_domain::trust::Principal>,
) -> String {
    if let Some(principal) = principal {
        principal.display_id()
    } else if let Some(agent) = &actor.agent {
        format!("agent:{agent}")
    } else {
        format!("user:{}", actor.user)
    }
}

fn operator(
    ctx: &OperationsContext,
    capability: &str,
    approval_id: Option<&str>,
) -> EnrollmentOperator {
    EnrollmentOperator {
        actor: ctx.actor(),
        principal: ctx.principal().cloned(),
        capability: Some(capability.to_string()),
        approval_id: approval_id.map(str::to_string),
    }
}

async fn authorize_mutation(
    ctx: &OperationsContext,
    capability: CapabilityId,
    approval_id: Option<&str>,
    now_ts: Timestamp,
) -> Result<(), ApiError> {
    let permit = ctx.authorize(capability.as_str(), &[], now_ts)?;
    ctx.preflight_audit().await?;
    enforce_destructive(DestructiveCheck {
        capability: capability.as_str().to_string(),
        permit,
        approvers: ctx.approvers(),
        computed_plan_hash: None,
        provided_plan_hash: None,
        approval_id: approval_id.map(str::to_string),
        approval_assertion: ctx.approval_assertion(),
        plan_supported: false,
        now: now_ts,
        approvals: ctx.approvals(),
    })
    .await
    .map_err(ApiError::from)
}

/// Reads coordinator enrollment status.
pub async fn enrollment_status(
    ctx: &OperationsContext,
    _input: EnrollmentStatusInput,
) -> Result<EnrollmentStatusOutput, ApiError> {
    ctx.authorize(CapabilityId::EnrollmentStatus.as_str(), &[], now())?;
    let service = enrollment_service(ctx)?;
    service.status(now()).await.map_err(enrollment_error)
}

/// Lists token metadata.
pub async fn enrollment_tokens(
    ctx: &OperationsContext,
    input: EnrollmentTokensInput,
) -> Result<EnrollmentTokensOutput, ApiError> {
    ctx.authorize(CapabilityId::EnrollmentTokens.as_str(), &[], now())?;
    let service = enrollment_service(ctx)?;
    let filter = input.state.unwrap_or(TokenStatusFilter::All);
    let tokens = service
        .list_tokens(filter, now())
        .await
        .map_err(enrollment_error)?;
    Ok(EnrollmentTokensOutput { tokens })
}

/// Lists device records (default pending).
pub async fn enrollment_devices(
    ctx: &OperationsContext,
    input: EnrollmentDevicesInput,
) -> Result<EnrollmentDevicesOutput, ApiError> {
    ctx.authorize(CapabilityId::EnrollmentDevices.as_str(), &[], now())?;
    let service = enrollment_service(ctx)?;
    let filter = input.state.unwrap_or(DeviceStateFilter::Pending);
    let devices = service
        .list_devices(filter, now())
        .await
        .map_err(enrollment_error)?;
    Ok(EnrollmentDevicesOutput { devices })
}

fn prepare_token_out(path: &Path) -> Result<File, ApiError> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(ApiError::invalid_input(
                "enrollment token output path already exists (refusing overwrite or symlink)",
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(ApiError::invalid_input(
                "cannot inspect enrollment token output path",
            ))
        }
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| {
            ApiError::invalid_input(
                "cannot create enrollment token output file (refusing symlink or existing path)",
            )
        })
}

fn write_token_out(path: &Path, file: File, token: &EnrollmentTokenV1) -> Result<(), ApiError> {
    let raw = serde_json::to_vec(token)
        .map_err(|_| ApiError::internal("cannot serialize enrollment token"))?;
    let mut file = file;
    let result = (|| -> std::io::Result<()> {
        file.write_all(&raw)?;
        file.write_all(b"\n")?;
        file.flush()?;
        file.sync_all()?;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
        return Err(ApiError::internal(
            "cannot write enrollment token output file",
        ));
    }
    Ok(())
}

/// Issues a signed enrollment token; the credential is returned once.
pub async fn enrollment_token_issue(
    ctx: &OperationsContext,
    input: EnrollmentTokenIssueInput,
) -> Result<EnrollmentTokenIssueOutput, ApiError> {
    let now_ts = now();
    authorize_mutation(
        ctx,
        CapabilityId::EnrollmentTokenIssue,
        input.approval_id.as_deref(),
        now_ts,
    )
    .await?;
    let service = enrollment_service(ctx)?;
    let actor = ctx.actor();
    let principal = ctx.principal();
    let issued_by = operator_principal_id(&actor, principal);
    let op = operator(
        ctx,
        CapabilityId::EnrollmentTokenIssue.as_str(),
        input.approval_id.as_deref(),
    );

    // Open the exclusive output file before committing the registry so
    // existing paths and symlinks are refused without issuing a token.
    let token_out = if let Some(path) = &input.token_out {
        let file = prepare_token_out(path)?;
        Some((path.clone(), file))
    } else {
        None
    };

    let params = TokenIssueParams {
        kind: input.kind.into(),
        host_binding: input.host.clone(),
        replaces_node_id: input.replace_node_id,
        max_uses: input.max_uses,
        ttl_secs: input.ttl_secs,
        issued_by,
    };
    let issued = match service.issue_token(params, &op, now_ts).await {
        Ok(issued) => issued,
        Err(error) => {
            if let Some((path, file)) = token_out {
                drop(file);
                let _ = fs::remove_file(&path);
            }
            return Err(enrollment_error(error));
        }
    };
    if let Some((path, file)) = token_out {
        write_token_out(&path, file, &issued.token)?;
        Ok(EnrollmentTokenIssueOutput {
            token: None,
            token_out: Some(path.display().to_string()),
            summary: issued.summary,
        })
    } else {
        Ok(EnrollmentTokenIssueOutput {
            token: Some(issued.token),
            token_out: None,
            summary: issued.summary,
        })
    }
}

/// Revokes a token idempotently.
pub async fn enrollment_token_revoke(
    ctx: &OperationsContext,
    input: EnrollmentTokenRevokeInput,
) -> Result<EnrollmentTokenRevokeOutput, ApiError> {
    let now_ts = now();
    authorize_mutation(
        ctx,
        CapabilityId::EnrollmentTokenRevoke,
        input.approval_id.as_deref(),
        now_ts,
    )
    .await?;
    let service = enrollment_service(ctx)?;
    let op = operator(
        ctx,
        CapabilityId::EnrollmentTokenRevoke.as_str(),
        input.approval_id.as_deref(),
    );
    let token = service
        .revoke_token(&input.token_id, input.reason.clone(), &op, now_ts)
        .await
        .map_err(enrollment_error)?;
    Ok(EnrollmentTokenRevokeOutput { token })
}

/// Accepts a pending device.
pub async fn enrollment_device_accept(
    ctx: &OperationsContext,
    input: EnrollmentDeviceAcceptInput,
) -> Result<EnrollmentDeviceAcceptOutput, ApiError> {
    let now_ts = now();
    authorize_mutation(
        ctx,
        CapabilityId::EnrollmentDeviceAccept,
        input.approval_id.as_deref(),
        now_ts,
    )
    .await?;
    let service = enrollment_service(ctx)?;
    let op = operator(
        ctx,
        CapabilityId::EnrollmentDeviceAccept.as_str(),
        input.approval_id.as_deref(),
    );
    let device = service
        .accept_device(
            input.node_id,
            input.hostname.clone(),
            input.profile.clone(),
            &op,
            now_ts,
        )
        .await
        .map_err(enrollment_error)?;
    Ok(EnrollmentDeviceAcceptOutput { device })
}

/// Rejects a pending device.
pub async fn enrollment_device_reject(
    ctx: &OperationsContext,
    input: EnrollmentDeviceRejectInput,
) -> Result<EnrollmentDeviceRejectOutput, ApiError> {
    let now_ts = now();
    authorize_mutation(
        ctx,
        CapabilityId::EnrollmentDeviceReject,
        input.approval_id.as_deref(),
        now_ts,
    )
    .await?;
    let service = enrollment_service(ctx)?;
    let op = operator(
        ctx,
        CapabilityId::EnrollmentDeviceReject.as_str(),
        input.approval_id.as_deref(),
    );
    let device = service
        .reject_device(input.node_id, input.reason.clone(), &op, now_ts)
        .await
        .map_err(enrollment_error)?;
    Ok(EnrollmentDeviceRejectOutput { device })
}
