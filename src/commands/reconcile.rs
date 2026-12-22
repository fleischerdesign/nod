//! `nod reconcile` command: one provider, one cycle or one rollback (ADR-030).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::provider::{
    reconcile_provider, ProviderCommandOutput, ProviderReconcileOutput, ProviderRollbackOutput,
    ReconcileRequest,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;

/// Runs one reconcile cycle or one rollback, and renders the result.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    provider: Option<&str>,
    command: Option<&Path>,
    settings_path: Option<&Path>,
    desired_path: Option<&Path>,
    apply: bool,
    rollback: bool,
    plan_hash: Option<&str>,
    approval_id: Option<&str>,
    state_dir: &Path,
    config: Option<&Path>,
    protect: &[String],
    max_deletions: Option<usize>,
    env: &[String],
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_provider_config(config.map(PathBuf::from))
        .with_provider_state_dir(state_dir.to_path_buf());
    let request = ReconcileRequest {
        provider: provider.map(str::to_string),
        command: command.map(Path::to_path_buf),
        settings: settings_path.map(Path::to_path_buf),
        desired: desired_path.map(Path::to_path_buf),
        apply,
        rollback,
        state_dir: state_dir.to_path_buf(),
        config: config.map(Path::to_path_buf),
        protect: protect.to_vec(),
        max_deletions,
        env: env.to_vec(),
        plan_hash: plan_hash.map(str::to_string),
        approval_id: approval_id.map(str::to_string),
        run_id: None,
    };
    let (result, error) = reconcile_provider(&op_ctx, request).await?;

    if output.is_machine() {
        if let Some(error) = error {
            return Err(error
                .with_details(serde_json::to_value(&result).unwrap_or(serde_json::Value::Null)));
        }
        match &result {
            ProviderCommandOutput::Reconcile(report) => {
                let operation = if apply {
                    CapabilityId::ProviderApply.as_str()
                } else {
                    CapabilityId::ProviderPlan.as_str()
                };
                output.emit_success(operation, report)?;
            }
            ProviderCommandOutput::Rollback(report) => {
                output.emit_success("reconcile", report)?;
            }
        }
        return Ok(());
    }

    match &result {
        ProviderCommandOutput::Reconcile(report) => {
            render_reconcile(report, apply);
        }
        ProviderCommandOutput::Rollback(report) => render_rollback(report),
    }
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}

fn render_reconcile(report: &ProviderReconcileOutput, apply: bool) {
    println!("provider  {} {}", report.provider, report.version);
    if !report.plan_hash.is_empty() {
        println!("plan hash {}", report.plan_hash);
    }
    println!("observed  {}", report.observed);
    println!("unowned   {}", report.unowned);
    println!("planned   {}", report.planned);
    println!("approved  {}", report.approved);
    println!("refused   {}", report.refused.len());
    for reason in &report.refused {
        println!("          {reason}");
    }
    println!("applied   {}", report.applied);
    println!("failed    {}", report.failed.len());
    for reason in &report.failed {
        println!("          {reason}");
    }
    println!("verified  {}/{}", report.verified, report.desired);
    println!("derived   {}", report.derived_resources.len());
    for entry in &report.derived_resources {
        println!(
            "          {} {} <- {} member {}",
            entry.kind, entry.id, entry.rule, entry.member
        );
    }
    if report.rollback_recorded {
        println!("rollback  recorded");
    }
    if !apply {
        println!("\ndry run: pass --apply to execute the approved changes");
    }
}

fn render_rollback(report: &ProviderRollbackOutput) {
    println!("provider  {} {}", report.provider, report.version);
    println!("restored  {}", report.restored);
    println!("refused   {}", report.refused.len());
    for reason in &report.refused {
        println!("          {reason}");
    }
    println!("failed    {}", report.failed.len());
    for reason in &report.failed {
        println!("          {reason}");
    }
}
