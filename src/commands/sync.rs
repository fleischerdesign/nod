//! `nod sync` command: one reconciliation cycle (ADR-028).
//!
//! Thin presentation over the application operations and sync-cycle use case.

use std::path::Path;
use std::sync::Arc;

use colored::Colorize;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::sync::{run_options_inner_with, run_rollback_options_with};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::domain::sync::{SyncHostResult, SyncReport};
use crate::domain::watch::SyncOptions;

pub use crate::application::use_cases::sync_cycle::select_hosts;

/// Executes exactly one cycle and renders it.
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    options: SyncOptions,
    plan_hash: Option<String>,
    approval_id: Option<String>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let dry_run = options.dry_run || options.plan;
    let plan = options.plan;
    let operation = if dry_run {
        CapabilityId::SyncPlan.as_str()
    } else {
        CapabilityId::SyncApply.as_str()
    };
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_verbose(options.verbose)
        .with_sync_defaults(options.clone());
    let (report, error) = run_options_inner_with(
        &op_ctx,
        options.clone(),
        dry_run,
        plan,
        plan_hash,
        approval_id,
    )
    .await?;

    if output.is_machine() {
        if let Some(error) = error {
            return Err(error
                .with_details(serde_json::to_value(&report).unwrap_or(serde_json::Value::Null)));
        }
        output.emit_success(operation, &report)?;
        return Ok(());
    }

    emit(&report, &options);
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}

/// Executes one rollback convergence cycle and renders it.
pub async fn execute_rollback(
    ctx: AppContext,
    flake_path: &Path,
    options: SyncOptions,
    dry_run: bool,
    plan_hash: Option<String>,
    approval_id: Option<String>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let operation = CapabilityId::SyncRollback.as_str();
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_verbose(options.verbose)
        .with_sync_defaults(options.clone());
    let (report, error) =
        run_rollback_options_with(&op_ctx, options.clone(), dry_run, plan_hash, approval_id)
            .await?;

    if output.is_machine() {
        if let Some(error) = error {
            return Err(error
                .with_details(serde_json::to_value(&report).unwrap_or(serde_json::Value::Null)));
        }
        output.emit_success(operation, &report)?;
        return Ok(());
    }

    emit(&report, &options);
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}

/// Renders the report as human-readable text.
pub(crate) fn emit(report: &SyncReport, options: &SyncOptions) {
    if options.json {
        match serde_json::to_string_pretty(report) {
            Ok(text) => println!("{text}"),
            Err(e) => eprintln!("cannot serialize sync report: {e}"),
        }
        return;
    }

    if let Some(reason) = &report.refused {
        println!("{} sync refused: {}", "✗".red().bold(), reason);
        return;
    }

    let revision = report.revision.get(..12).unwrap_or(&report.revision);
    println!("{} revision {}", "→".cyan(), revision);

    if let Some(error) = &report.error {
        println!("  {} {}", "✗".red(), error);
    }

    for host in &report.hosts {
        let label = match host.result {
            SyncHostResult::Deployed => "deployed".green(),
            SyncHostResult::Unchanged => "unchanged".dimmed(),
            SyncHostResult::RolledBack => "rolled back".yellow(),
            SyncHostResult::Failed => "failed".red(),
            SyncHostResult::Unreachable => "unreachable".red(),
            SyncHostResult::Skipped => "skipped".yellow(),
        };
        println!("  {} {}", host.host.bold(), label);
        if let Some(detail) = &host.detail {
            println!("      {}", detail.dimmed());
        }
    }

    if report.hosts.is_empty() && report.error.is_none() {
        println!("  {} fleet already at this revision", "✓".green());
    }
    if report.backoff_secs > 0 {
        println!("  next attempt in {}s", report.backoff_secs);
    }
    if let Some(plan) = &report.gitops_plan {
        if let Some(distributed) = &plan.distributed_build {
            if options.plan || options.dry_run {
                println!(
                    "  distributed build: mode={} verification={}",
                    distributed.mode.as_str(),
                    distributed.verification.as_str()
                );
                for target in &distributed.targets {
                    if let Some(target_plan) = &target.plan {
                        println!(
                            "    {}: plan {} graph {}",
                            target.host, target_plan.plan_hash, target_plan.graph_digest
                        );
                    } else {
                        println!(
                            "    {}: fallback ({})",
                            target.host,
                            target.fallback_reason.as_deref().unwrap_or("-")
                        );
                    }
                }
            }
        }
        if !plan.build_groups.is_empty() && (options.plan || options.dry_run) {
            println!("  build groups:");
            for group in &plan.build_groups {
                let builder = group
                    .primary
                    .host
                    .clone()
                    .unwrap_or_else(|| "local".to_string());
                println!(
                    "    {} -> {} [{}]",
                    group.targets.join(", "),
                    builder,
                    group.primary.kind.as_str()
                );
                if group.candidates.len() > 1 {
                    let fallbacks = group
                        .candidates
                        .iter()
                        .skip(1)
                        .map(|candidate| {
                            candidate
                                .host
                                .clone()
                                .unwrap_or_else(|| "local".to_string())
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!("      fallbacks: {fallbacks}");
                }
            }
        }
        if !plan.distribution.is_empty() && (options.plan || options.dry_run) {
            println!("  distribution:");
            for target in &plan.distribution {
                let sources = target
                    .sources
                    .iter()
                    .map(|source| format!("{:?}", source.kind).to_lowercase())
                    .collect::<Vec<_>>()
                    .join(" -> ");
                println!("    {}: {}", target.host, sources);
            }
        }
        if !plan.waves.waves.is_empty() && (options.plan || options.dry_run) {
            println!("  waves:");
            for (index, wave) in plan.waves.waves.iter().enumerate() {
                println!("    {index}: {}", wave.join(", "));
            }
        }
    }
    if let Some(hash) = &report.plan_hash {
        println!("  plan hash: {hash}");
    }
}
