//! CFG-4a `nod config init|commit|freeze|export` command handlers.

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::config::{
    config_commit, config_export, config_freeze, config_init, config_propose, ConfigCommitInput,
    ConfigExportInput, ConfigFreezeInput, ConfigInitInput, ConfigProposeInput,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::config_intent::ProposeOutcome;
use crate::domain::config_workspace::{
    CommitReceipt, ExportReport, FreezeReport, InitOutcome, InitReport,
};

/// Executes `nod config init` / `--verify`.
pub async fn execute_init(
    ctx: OperationsContext,
    input: ConfigInitInput,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_init(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigInit.as_str(), &result)?;
    } else {
        render_init(&result.report);
    }
    Ok(match result.report.outcome {
        InitOutcome::Kept | InitOutcome::DryRun | InitOutcome::NoChange | InitOutcome::Verified => {
            0
        }
        InitOutcome::Reverted | InitOutcome::Failed => 1,
    })
}

/// Executes `nod config commit`.
pub async fn execute_commit(
    ctx: OperationsContext,
    input: ConfigCommitInput,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_commit(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigCommit.as_str(), &result)?;
    } else {
        render_commit(&result.report);
    }
    Ok(0)
}

/// Executes `nod config undo` through `config_propose` with an undo input.
pub async fn execute_undo(
    ctx: OperationsContext,
    input: ConfigProposeInput,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_propose(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigPropose.as_str(), &result)?;
    } else {
        crate::commands::config_propose::render_report(&result.report);
    }
    Ok(outcome_exit(result.report.outcome))
}

/// Executes `nod config freeze`.
pub async fn execute_freeze(
    ctx: OperationsContext,
    input: ConfigFreezeInput,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_freeze(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigFreeze.as_str(), &result)?;
    } else {
        render_freeze(&result.report);
    }
    Ok(outcome_exit(result.report.outcome))
}

/// Executes `nod config export`.
pub async fn execute_export(
    ctx: OperationsContext,
    input: ConfigExportInput,
    output: &OutputOptions,
) -> Result<u8, ApiError> {
    let result = config_export(&ctx, input).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::ConfigExport.as_str(), &result)?;
    } else {
        render_export(&result.report);
    }
    Ok(0)
}

fn outcome_exit(outcome: ProposeOutcome) -> u8 {
    match outcome {
        ProposeOutcome::Kept | ProposeOutcome::DryRun | ProposeOutcome::NoChange => 0,
        ProposeOutcome::Reverted => 1,
    }
}

/// Renders an init report as human-readable text.
pub fn render_init(report: &InitReport) {
    println!(
        "outcome: {:?} verify={} coverage={:?}",
        report.outcome, report.verify, report.coverage
    );
    println!(
        "loader: version={} digest={}",
        report.loader.version.as_deref().unwrap_or("-"),
        report.loader.digest.as_deref().unwrap_or("-")
    );
    println!(
        "gate: satisfied={} blocking=[{}]",
        report.gate.satisfied,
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
            "system {} anchor={} base_drv={} candidate_drv={} control_drv={} inert={} source_coupling={}",
            system.system,
            system.anchor.token(),
            system.base_drv_path.as_deref().unwrap_or("-"),
            system.candidate_drv_path.as_deref().unwrap_or("-"),
            system.control_drv_path.as_deref().unwrap_or("-"),
            system.inert,
            system.source_coupling
        );
    }
    for guidance in &report.guidance {
        println!("guidance {}: {}", guidance.system, guidance.guidance);
    }
}

/// Renders a commit receipt as human-readable text.
pub fn render_commit(report: &CommitReceipt) {
    println!(
        "committed {} tree={} branch={} created={} recovered={} restored={}",
        report.commit,
        report.tree,
        report.branch.as_deref().unwrap_or("-"),
        report.branch_created,
        report.recovered,
        report.restored
    );
    println!(
        "proposal_digest={} intent_set_digest={} operation={}",
        report.proposal_digest, report.intent_set_digest, report.operation
    );
    for warning in &report.warnings {
        println!("warning: {warning}");
    }
}

/// Renders a freeze report as human-readable text.
pub fn render_freeze(report: &FreezeReport) {
    println!(
        "outcome: {:?} frozen_digest={} intent_set_digest={}",
        report.outcome,
        report.frozen_digest.as_deref().unwrap_or("-"),
        report.intent_set_digest
    );
    println!(
        "gate: satisfied={} blocking=[{}]",
        report.gate.satisfied,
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
            "system {} had_intents={} before_drv={} after_drv={}",
            system.system,
            system.had_intents,
            system.before_drv_path.as_deref().unwrap_or("-"),
            system.after_drv_path.as_deref().unwrap_or("-")
        );
    }
}

/// Renders an export report as human-readable text.
pub fn render_export(report: &ExportReport) {
    if let Some(out) = &report.out {
        println!(
            "exported systems=[{}] redacted={} out={}",
            report.systems.join(","),
            report.redacted,
            out
        );
    } else {
        print!("{}", report.nix);
    }
}
