//! `nod integration plan|apply|rollback`: one integration, one cycle or one rollback.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::integration::{
    integration_rollback, reconcile_integration, IntegrationCommandOutput,
    IntegrationReconcileOutput, IntegrationReconcileRequest, IntegrationRollbackInput,
    IntegrationRollbackOutput,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;

/// Runs one integration plan/apply/rollback, and renders the result.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    integration: Option<&str>,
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
        .with_integration_config(config.map(PathBuf::from))
        .with_integration_state_dir(state_dir.to_path_buf());
    if rollback {
        if plan_hash.is_some() {
            return Err(ApiError::plan_unsupported(
                "integration rollback cannot be bound to a plan hash",
            ));
        }
        let integration = integration.ok_or_else(|| {
            ApiError::config("--rollback needs an integration name to find its plan")
        })?;
        let report = integration_rollback(
            &op_ctx,
            IntegrationRollbackInput {
                integration: integration.to_string(),
                approval_id: approval_id.map(str::to_string),
            },
        )
        .await?;
        if output.is_machine() {
            output.emit_success(CapabilityId::IntegrationRollback.as_str(), &report)?;
            return Ok(());
        }
        render_rollback(&report);
        return Ok(());
    }
    let request = IntegrationReconcileRequest {
        integration: integration.map(str::to_string),
        command: command.map(Path::to_path_buf),
        settings: settings_path.map(Path::to_path_buf),
        desired: desired_path.map(Path::to_path_buf),
        apply,
        rollback: false,
        state_dir: state_dir.to_path_buf(),
        config: config.map(Path::to_path_buf),
        protect: protect.to_vec(),
        max_deletions,
        env: env.to_vec(),
        plan_hash: plan_hash.map(str::to_string),
        approval_id: approval_id.map(str::to_string),
        run_id: None,
    };
    let (result, error) = reconcile_integration(&op_ctx, request).await?;

    if output.is_machine() {
        if let Some(error) = error {
            return Err(error
                .with_details(serde_json::to_value(&result).unwrap_or(serde_json::Value::Null)));
        }
        match &result {
            IntegrationCommandOutput::Reconcile(report) => {
                let operation = if apply {
                    CapabilityId::IntegrationApply.as_str()
                } else {
                    CapabilityId::IntegrationPlan.as_str()
                };
                output.emit_success(operation, report)?;
            }
            IntegrationCommandOutput::Rollback(_) => {
                return Err(ApiError::internal(
                    "integration run produced a rollback output without --rollback",
                ));
            }
        }
        return Ok(());
    }

    match &result {
        IntegrationCommandOutput::Reconcile(report) => {
            render_reconcile(report, apply);
        }
        IntegrationCommandOutput::Rollback(_) => {}
    }
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}

fn render_reconcile(report: &IntegrationReconcileOutput, apply: bool) {
    println!("integration {} {}", report.integration, report.version);
    if !report.revision.is_empty() {
        println!("revision    {}", report.revision);
    }
    if !report.plan_hash.is_empty() {
        println!("plan hash   {}", report.plan_hash);
    }
    println!("observed    {}", report.observed);
    println!("unowned     {}", report.unowned);
    println!("planned     {}", report.planned);
    println!("approved    {}", report.approved);
    println!("refused     {}", report.refused.len());
    for reason in &report.refused {
        println!("            {reason}");
    }
    println!("applied     {}", report.applied);
    println!("failed      {}", report.failed.len());
    for reason in &report.failed {
        println!("            {reason}");
    }
    println!("verified    {}/{}", report.verified, report.desired);
    println!("derived     {}", report.derived_resources.len());
    for entry in &report.derived_resources {
        println!(
            "            {} {} <- {} member {}",
            entry.kind, entry.id, entry.rule, entry.member
        );
    }
    if report.rollback_recorded {
        println!("rollback    recorded");
    }
    if !apply {
        println!("\ndry run: use `nod integration apply` to execute the approved changes");
    }
}

fn render_rollback(report: &IntegrationRollbackOutput) {
    println!("integration {} {}", report.integration, report.version);
    if let Some(from) = &report.from_revision {
        println!("from        {from}");
    }
    if let Some(to) = &report.to_revision {
        println!("to          {to}");
    }
    if !report.plan_hash.is_empty() {
        println!("plan hash   {}", report.plan_hash);
    }
    println!("restored    {}", report.restored);
    if report.planned > 0 || report.approved > 0 || report.applied > 0 || report.verified > 0 {
        println!("planned     {}", report.planned);
        println!("approved    {}", report.approved);
        println!("applied     {}", report.applied);
        println!("verified    {}", report.verified);
    }
    println!("refused     {}", report.refused.len());
    for reason in &report.refused {
        println!("            {reason}");
    }
    println!("failed      {}", report.failed.len());
    for reason in &report.failed {
        println!("            {reason}");
    }
}
