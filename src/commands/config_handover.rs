//! CFG-4c `nod config release|detach` command handlers.

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::config::{config_handover, ConfigHandoverInput};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::config_handover::{HandoverKind, HandoverReport};
use crate::domain::config_intent::ProposeOutcome;
use crate::domain::errors::NodError;

fn read_patch_file(path: Option<&str>, required: bool) -> Result<Option<String>, ApiError> {
    let Some(path) = path else {
        if required {
            return Err(
                NodError::config_layer("config.patch_invalid", "release requires a patch").into(),
            );
        }
        return Ok(None);
    };
    let bytes = std::fs::read(path).map_err(|error| {
        NodError::config_layer(
            "config.patch_invalid",
            format!("cannot read patch file `{path}`: {error}"),
        )
    })?;
    let text = String::from_utf8(bytes).map_err(|_| {
        NodError::config_layer("config.patch_invalid", "patch file is not valid UTF-8")
    })?;
    Ok(Some(text))
}

/// Executes `nod config release|detach`.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: OperationsContext,
    kind: HandoverKind,
    ids: Vec<String>,
    patch_path: Option<String>,
    reason: String,
    dry_run: bool,
    commit: bool,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    if commit && dry_run {
        return Err(ApiError::invalid_input(
            "--commit cannot be combined with --dry-run",
        ));
    }
    let required = kind == HandoverKind::Release;
    let patch = read_patch_file(patch_path.as_deref(), required)?;
    let input = ConfigHandoverInput {
        kind,
        intents: ids,
        patch,
        reason,
        dry_run,
        commit,
    };
    let result = config_handover(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigHandover.as_str(), &result)?;
    } else {
        render_report(&result.report);
        if let Some(receipt) = &result.commit {
            crate::commands::config_lifecycle::render_commit(receipt);
        }
    }
    Ok(match result.report.outcome {
        ProposeOutcome::Kept | ProposeOutcome::DryRun | ProposeOutcome::NoChange => 0,
        ProposeOutcome::Reverted => 1,
    })
}

/// Renders a handover report as human-readable text.
pub fn render_report(report: &HandoverReport) {
    println!(
        "outcome: {:?} kind={} patch_digest={}",
        report.outcome,
        report.kind.as_str(),
        report.patch_digest.as_deref().unwrap_or("-")
    );
    println!(
        "gate: satisfied={} required=[{}] blocking=[{}]",
        report.gate.satisfied,
        report.gate.required.join(","),
        report
            .gate
            .blocking
            .iter()
            .map(|failure| format!("{}: {}", failure.code, failure.detail))
            .collect::<Vec<_>>()
            .join("; ")
    );
    for system in &report.systems {
        println!(
            "system {} before={} after={} diff={}",
            system.system,
            system.before_drv_path.as_deref().unwrap_or("-"),
            system.after_drv_path.as_deref().unwrap_or("-"),
            system.derivation_diff.detail_redacted()
        );
    }
}
