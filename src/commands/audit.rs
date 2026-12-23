//! `nod audit` command: read the recorded operation audit trail.

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::audit::{audit_list, AuditListInput};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::control::ResolvedDaemonTarget;
use crate::domain::ports::audit_store::AuditVerifyResult;
use crate::domain::ports::daemon_control::DaemonControlError;
use crate::infrastructure::control::{local_daemon_socket, DaemonClient};

/// Verifies the daemon's signed audit log (`nod audit --verify`).
pub async fn execute_verify(
    socket: Option<String>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let target = ResolvedDaemonTarget::Local {
        socket: socket.unwrap_or_else(local_daemon_socket),
    };
    let client = DaemonClient::from_env();
    let result: AuditVerifyResult = match client.audit_verify(&target).await {
        Ok(result) => result,
        Err(DaemonControlError::Unavailable(detail)) => {
            return Err(ApiError::audit_unavailable(format!(
                "audit verify requires the local daemon: {detail}"
            )))
        }
        Err(other) => return Err(ApiError::from(other)),
    };
    if output.is_machine() {
        output.emit_success(crate::application::catalog::cli_ops::AUDIT_VERIFY, &result)?;
        return Ok(());
    }
    if result.valid {
        println!(
            "{} audit chain valid ({} entries)",
            "✓".green(),
            result.entries
        );
    } else {
        println!(
            "{} audit chain invalid ({} entries)",
            "✗".red(),
            result.entries
        );
        if let Some(invalid) = &result.first_invalid {
            println!(
                "  first invalid: index {} seq {} reason {}",
                invalid.index,
                invalid
                    .seq
                    .map(|seq| seq.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                invalid.reason
            );
        }
    }
    Ok(())
}

/// Reads and renders the audit history.
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    target: Option<&str>,
    limit: Option<usize>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let location = ctx.audit_store().ok().and_then(|store| store.location());
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path);
    let result = audit_list(
        &op_ctx,
        AuditListInput {
            host: target.map(str::to_string),
            limit: limit.map(|value| u32::try_from(value).unwrap_or(u32::MAX)),
        },
    )
    .await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::AuditList.as_str(), &result)?;
        return Ok(());
    }

    if result.entries.is_empty() {
        match location {
            Some(path) => println!(
                "{}",
                format!(
                    "No deployment history recorded yet (read {}).",
                    path.display()
                )
                .dimmed()
            ),
            None => println!("{}", "No deployment history recorded yet.".dimmed()),
        }
        return Ok(());
    }

    println!(
        "\n{:<20} {:<12} {:<14} {:<24} {:<14} {:<12} {}",
        "HOST".bold(),
        "OPERATION".bold(),
        "OUTCOME".bold(),
        "RECORDED (UTC)".bold(),
        "ACTOR".bold(),
        "RUN".bold(),
        "REVISION".bold()
    );
    for entry in &result.entries {
        let colored = if entry.outcome == "completed" || entry.outcome == "deployed" {
            entry.outcome.green()
        } else {
            entry.outcome.yellow()
        };
        let timestamp = entry.at.format("%Y-%m-%d %H:%M:%S UTC").to_string();
        let revision = entry.revision.as_deref().unwrap_or("-");
        let actor = entry
            .actor
            .as_ref()
            .map(|actor| format!("{} ({})", actor.user, actor.uid))
            .unwrap_or_else(|| "-".to_string());
        let run = entry
            .run_id
            .as_ref()
            .map(|run_id| run_id.as_str())
            .unwrap_or("-");
        println!(
            "{:<20} {:<12} {:<14} {:<24} {:<14} {:<12} {}",
            entry.host,
            entry.operation.as_str(),
            colored,
            timestamp,
            actor,
            run,
            revision
        );
    }
    Ok(())
}
