//! `nod coordinator enrollment` CLI subcommands (ADR-092).

use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::enrollment::EnrollmentService;
use crate::application::operations::enrollment::{
    enrollment_device_accept, enrollment_device_reject, enrollment_devices, enrollment_status,
    enrollment_token_issue, enrollment_token_revoke, enrollment_tokens,
    EnrollmentDeviceAcceptInput, EnrollmentDeviceRejectInput, EnrollmentDevicesInput,
    EnrollmentStatusInput, EnrollmentTokenIssueInput, EnrollmentTokenKindInput,
    EnrollmentTokenRevokeInput, EnrollmentTokensInput,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::config::options::{
    EnrollmentCommands, EnrollmentCommonArgs, EnrollmentDeviceCommands, EnrollmentTokenCommands,
    EnrollmentTokenKindArg,
};
use crate::domain::enrollment::{DeviceStateFilter, EnrollmentError, TokenStatusFilter};
use crate::domain::errors::NodError;
use crate::domain::identity::NodeId;
use crate::domain::node_config::NodeConfig;
use crate::infrastructure::state::FileEnrollmentRegistryStore;

fn common_args(command: &EnrollmentCommands) -> &EnrollmentCommonArgs {
    match command {
        EnrollmentCommands::Status { common } => common,
        EnrollmentCommands::Token { command } => match command {
            EnrollmentTokenCommands::Issue { common, .. }
            | EnrollmentTokenCommands::List { common, .. }
            | EnrollmentTokenCommands::Revoke { common, .. } => common,
        },
        EnrollmentCommands::Device { command } => match command {
            EnrollmentDeviceCommands::List { common, .. }
            | EnrollmentDeviceCommands::Accept { common, .. }
            | EnrollmentDeviceCommands::Reject { common, .. } => common,
        },
    }
}

fn disabled_error() -> ApiError {
    ApiError::from(NodError::enrollment(EnrollmentError::Disabled))
}

fn build_service(
    ctx: &OperationsContext,
    node_config: &NodeConfig,
    state_dir: &Path,
) -> Result<Option<Arc<EnrollmentService>>, ApiError> {
    let Some(coordinator) = node_config.coordinator.as_ref() else {
        return Ok(None);
    };
    if !coordinator.enrollment.enabled || !coordinator.enabled {
        return Ok(None);
    }
    let coordinator_id = coordinator
        .parsed_node_id()
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::from(NodError::config(
                "coordinator.enrollment.enabled requires coordinator.node_id",
            ))
        })?;
    let keypair = crate::infrastructure::identity_store::load_node_identity_for_cli(node_config)
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::from(NodError::config(
                "coordinator enrollment requires a readable node identity key",
            ))
        })?;
    if keypair.node_id() != coordinator_id {
        return Err(ApiError::from(NodError::config(
            "coordinator.node_id must equal the coordinator node identity key",
        )));
    }
    let tenant = node_config.trust.tenant.clone().ok_or_else(|| {
        ApiError::from(NodError::config(
            "coordinator enrollment requires trust.tenant",
        ))
    })?;
    let trust_domain = node_config.trust.trust_domain.clone().ok_or_else(|| {
        ApiError::from(NodError::config(
            "coordinator enrollment requires trust.trust_domain",
        ))
    })?;
    let store = FileEnrollmentRegistryStore::new(
        state_dir,
        coordinator_id,
        tenant.clone(),
        trust_domain.clone(),
    );
    let service = EnrollmentService::new(
        Arc::new(keypair),
        coordinator.enrollment.clone(),
        tenant,
        trust_domain,
        Arc::new(store),
        ctx.audit_store_opt(),
        None,
    )
    .map_err(ApiError::from)?;
    Ok(Some(Arc::new(service)))
}

fn parse_token_state(value: Option<&str>) -> Result<Option<TokenStatusFilter>, ApiError> {
    match value {
        None => Ok(None),
        Some("active") => Ok(Some(TokenStatusFilter::Active)),
        Some("revoked") => Ok(Some(TokenStatusFilter::Revoked)),
        Some("expired") => Ok(Some(TokenStatusFilter::Expired)),
        Some("all") => Ok(Some(TokenStatusFilter::All)),
        Some(other) => Err(ApiError::invalid_input(format!(
            "unknown enrollment token state '{other}' (expected active, revoked, expired or all)"
        ))),
    }
}

fn parse_device_state(value: Option<&str>) -> Result<Option<DeviceStateFilter>, ApiError> {
    match value {
        None => Ok(None),
        Some("pending") => Ok(Some(DeviceStateFilter::Pending)),
        Some("active") => Ok(Some(DeviceStateFilter::Active)),
        Some("rejected") => Ok(Some(DeviceStateFilter::Rejected)),
        Some("expired") => Ok(Some(DeviceStateFilter::Expired)),
        Some("revoked") => Ok(Some(DeviceStateFilter::Revoked)),
        Some("all") => Ok(Some(DeviceStateFilter::All)),
        Some(other) => Err(ApiError::invalid_input(format!(
            "unknown enrollment device state '{other}' (expected pending, active, rejected, expired, revoked or all)"
        ))),
    }
}

fn parse_node_id(value: &str) -> Result<NodeId, ApiError> {
    NodeId::parse_hex(value).map_err(|error| ApiError::invalid_input(error.to_string()))
}

/// Executes one coordinator enrollment subcommand.
pub async fn execute(
    ctx: OperationsContext,
    command: &EnrollmentCommands,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let common = common_args(command);
    let node_config = crate::commands::wiring::load_node_config(common.node_config.as_deref())
        .map_err(ApiError::from)?;
    node_config.validate().map_err(ApiError::from)?;
    let state_dir = common
        .state_dir
        .clone()
        .unwrap_or_else(|| ctx.state_dir().to_path_buf());
    let service = build_service(&ctx, &node_config, &state_dir)?;
    let ctx = ctx
        .with_state_dir(state_dir)
        .with_enrollment_service(service);
    if ctx.enrollment_service_opt().is_none() {
        return Err(disabled_error());
    }

    match command {
        EnrollmentCommands::Status { .. } => {
            let result = enrollment_status(&ctx, EnrollmentStatusInput {}).await?;
            if output.is_machine() {
                output.emit_success(CapabilityId::EnrollmentStatus.as_str(), &result)?;
                return Ok(());
            }
            println!(
                "enrollment enabled coordinator={}",
                result.coordinator_node_id
            );
            println!(
                "tenant {} trust_domain {}",
                result.tenant, result.trust_domain
            );
            println!(
                "devices pending={} active={} rejected={} expired={} revoked={}",
                result.counts.devices_pending,
                result.counts.devices_active,
                result.counts.devices_rejected,
                result.counts.devices_expired,
                result.counts.devices_revoked
            );
            println!(
                "tokens active={} revoked={} expired={} total={}",
                result.counts.tokens_active,
                result.counts.tokens_revoked,
                result.counts.tokens_expired,
                result.counts.tokens_total
            );
            println!(
                "limits pending_ttl_secs={} max_pending={} max_tokens={} rate_limit_per_minute={}",
                result.limits.pending_ttl_secs,
                result.limits.max_pending_devices,
                result.limits.max_tokens,
                result.limits.rate_limit_per_minute
            );
        }
        EnrollmentCommands::Token { command } => match command {
            EnrollmentTokenCommands::List { state, .. } => {
                let result = enrollment_tokens(
                    &ctx,
                    EnrollmentTokensInput {
                        state: parse_token_state(state.as_deref())?,
                    },
                )
                .await?;
                if output.is_machine() {
                    output.emit_success(CapabilityId::EnrollmentTokens.as_str(), &result)?;
                    return Ok(());
                }
                for token in &result.tokens {
                    println!(
                        "{} kind={} status={:?} used={}/{} expires={} issued_by={} host={}",
                        token.token_id,
                        token.kind.as_str(),
                        token.status,
                        token.used,
                        token.max_uses,
                        token.expires_at,
                        token.issued_by,
                        token.host_binding.as_deref().unwrap_or("-")
                    );
                }
            }
            EnrollmentTokenCommands::Issue {
                kind,
                host,
                replace_node_id,
                max_uses,
                ttl_secs,
                token_out,
                approval_id,
                ..
            } => {
                let kind = match kind {
                    EnrollmentTokenKindArg::SingleDevice => EnrollmentTokenKindInput::SingleDevice,
                    EnrollmentTokenKindArg::Batch => EnrollmentTokenKindInput::Batch,
                };
                let result = enrollment_token_issue(
                    &ctx,
                    EnrollmentTokenIssueInput {
                        kind,
                        host: host.clone(),
                        replace_node_id: replace_node_id
                            .as_deref()
                            .map(parse_node_id)
                            .transpose()?,
                        max_uses: *max_uses,
                        ttl_secs: *ttl_secs,
                        token_out: token_out.clone(),
                        approval_id: approval_id.clone(),
                    },
                )
                .await?;
                if output.is_machine() {
                    output.emit_success(CapabilityId::EnrollmentTokenIssue.as_str(), &result)?;
                    return Ok(());
                }
                if let Some(token) = &result.token {
                    println!("store this token now; it will not be shown again");
                    let json = serde_json::to_string(token).map_err(|error| {
                        ApiError::internal(format!("cannot serialize enrollment token: {error}"))
                    })?;
                    println!("{json}");
                } else if let Some(path) = &result.token_out {
                    println!(
                        "enrollment token written to {path} (store it securely; it will not be shown again)"
                    );
                }
            }
            EnrollmentTokenCommands::Revoke {
                token_id,
                reason,
                approval_id,
                ..
            } => {
                let result = enrollment_token_revoke(
                    &ctx,
                    EnrollmentTokenRevokeInput {
                        token_id: token_id.clone(),
                        reason: reason.clone(),
                        approval_id: approval_id.clone(),
                    },
                )
                .await?;
                if output.is_machine() {
                    output.emit_success(CapabilityId::EnrollmentTokenRevoke.as_str(), &result)?;
                    return Ok(());
                }
                println!(
                    "{} revoked={} reason={}",
                    result.token.token_id,
                    result.token.revoked_at.is_some(),
                    result.token.revoke_reason.as_deref().unwrap_or("-")
                );
            }
        },
        EnrollmentCommands::Device { command } => match command {
            EnrollmentDeviceCommands::List { state, .. } => {
                let result = enrollment_devices(
                    &ctx,
                    EnrollmentDevicesInput {
                        state: parse_device_state(state.as_deref())?,
                    },
                )
                .await?;
                if output.is_machine() {
                    output.emit_success(CapabilityId::EnrollmentDevices.as_str(), &result)?;
                    return Ok(());
                }
                for device in &result.devices {
                    println!(
                        "{} code={} label=\"{}\" node={} state={:?} expires={}",
                        device.hostname,
                        device.display_code,
                        device.display_label,
                        device.node_id,
                        device.state,
                        device
                            .pending_expires_at
                            .map(|value| value.to_rfc3339())
                            .unwrap_or_else(|| "-".to_string())
                    );
                }
            }
            EnrollmentDeviceCommands::Accept {
                node_id,
                hostname,
                profile,
                approval_id,
                ..
            } => {
                let result = enrollment_device_accept(
                    &ctx,
                    EnrollmentDeviceAcceptInput {
                        node_id: parse_node_id(node_id)?,
                        hostname: hostname.clone(),
                        profile: profile.clone(),
                        approval_id: approval_id.clone(),
                    },
                )
                .await?;
                if output.is_machine() {
                    output.emit_success(CapabilityId::EnrollmentDeviceAccept.as_str(), &result)?;
                    return Ok(());
                }
                println!(
                    "{} accepted hostname={} profile={}",
                    result.device.node_id,
                    result.device.hostname,
                    result.device.profile.as_deref().unwrap_or("-")
                );
            }
            EnrollmentDeviceCommands::Reject {
                node_id,
                reason,
                approval_id,
                ..
            } => {
                let result = enrollment_device_reject(
                    &ctx,
                    EnrollmentDeviceRejectInput {
                        node_id: parse_node_id(node_id)?,
                        reason: reason.clone(),
                        approval_id: approval_id.clone(),
                    },
                )
                .await?;
                if output.is_machine() {
                    output.emit_success(CapabilityId::EnrollmentDeviceReject.as_str(), &result)?;
                    return Ok(());
                }
                println!(
                    "{} rejected reason={}",
                    result.device.node_id,
                    result.device.reject_reason.as_deref().unwrap_or("-")
                );
            }
        },
    }
    Ok(())
}
