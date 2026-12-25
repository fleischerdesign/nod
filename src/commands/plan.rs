//! `nod plan` command: build a deployment preview WITHOUT activating any host
//! (ADR-003 planning stage). Backed by the `fleet_plan` operation.

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::fleet::{fleet_plan, FleetPlanInput};
use crate::application::operations::{OperationsContext, TargetScope};
use crate::commands::output::OutputOptions;

#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    target: Option<&str>,
    flake_path: &Path,
    output: &OutputOptions,
    verbose: bool,
    tag: Option<&str>,
    role: Option<&str>,
    all: bool,
) -> Result<(), ApiError> {
    let mut scope = TargetScope {
        target: target.map(str::to_string),
        tag: tag.map(str::to_string),
        role: role.map(str::to_string),
        all,
    };
    if scope.is_empty() {
        scope = TargetScope::from_host("local");
    }
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path).with_verbose(verbose);
    let result = fleet_plan(
        &op_ctx,
        FleetPlanInput {
            scope,
            action: None,
        },
    )
    .await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::FleetPlan.as_str(), &result)?;
        return Ok(());
    }

    println!(
        "{}",
        format!("{} staged target(s)", result.hosts.len()).bold()
    );
    for host in &result.hosts {
        let closure = host.new_closure.clone().unwrap_or_else(|| "—".to_string());
        println!(
            "  {} {} {}",
            host.host.bold(),
            format!("[{}]", host.action.to_str()).dimmed(),
            closure
        );
    }

    if !result.hosts.is_empty() {
        println!("\n{}", "Closure diffs (preview):".bold());
        for host in &result.hosts {
            let flag = if host.changed {
                "changed".to_string().yellow()
            } else {
                "unchanged".to_string().dimmed()
            };
            println!("  - {}: {}", host.host, flag);
        }
    }
    if let Some(gitops) = &result.gitops_plan {
        if !gitops.build_groups.is_empty() {
            println!("\n{}", "Build groups (preview):".bold());
            for group in &gitops.build_groups {
                let targets = group.targets.join(", ");
                let builder = group
                    .primary
                    .host
                    .clone()
                    .unwrap_or_else(|| "local".to_string());
                println!(
                    "  - {} -> {} [{}]",
                    targets,
                    builder,
                    group.primary.kind.as_str()
                );
                if group.candidates.len() > 1 {
                    let fallbacks = group
                        .candidates
                        .iter()
                        .skip(1)
                        .map(|candidate| candidate.host.clone().unwrap_or_else(|| "local".into()))
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!("    fallbacks: {fallbacks}");
                }
            }
        }
        if let Some(distributed) = &gitops.distributed_build {
            println!("\n{}", "Distributed build plan (preview):".bold());
            println!(
                "  mode={} verification={}",
                distributed.mode.as_str(),
                distributed.verification.as_str()
            );
            for target in &distributed.targets {
                match (&target.plan, &target.fallback_reason) {
                    (Some(plan), _) => println!(
                        "  - {}: plan {} graph {} candidates {} (status distributed)",
                        target.host,
                        plan.plan_hash,
                        plan.graph_digest,
                        plan.candidates.len()
                    ),
                    (None, reason) => println!(
                        "  - {}: fallback ({})",
                        target.host,
                        reason.as_deref().unwrap_or("not distributable")
                    ),
                }
            }
        }
        if !gitops.distribution.is_empty() {
            println!("\n{}", "Distribution (preview):".bold());
            for target in &gitops.distribution {
                let sources = target
                    .sources
                    .iter()
                    .map(|source| format!("{:?}", source.kind).to_lowercase())
                    .collect::<Vec<_>>()
                    .join(" -> ");
                println!("  - {}: {}", target.host, sources);
            }
        }
        if !gitops.waves.waves.is_empty() {
            println!("\n{}", "Waves (preview):".bold());
            for (index, wave) in gitops.waves.waves.iter().enumerate() {
                println!("  wave {}: {}", index, wave.join(", "));
            }
        }
    }
    println!("\n{} {}", "plan hash:".bold(), result.plan_hash);
    Ok(())
}
