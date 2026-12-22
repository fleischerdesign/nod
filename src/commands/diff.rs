//! `nod diff` command: package & systemd unit diff preview before switching.

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::fleet::{fleet_diff, FleetDiffInput, HostDiffStatus};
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
    let result = fleet_diff(&op_ctx, FleetDiffInput { scope }).await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::FleetDiff.as_str(), &result)?;
        return Ok(());
    }

    for host in &result.hosts {
        println!(
            "{}",
            format!("> Generating system diff preview for {}", host.host)
                .bold()
                .cyan()
        );
        match host.status {
            HostDiffStatus::InSync => {
                println!(
                    "  {}",
                    host.message
                        .as_deref()
                        .unwrap_or("System is already in sync with target closure.")
                        .green()
                );
            }
            HostDiffStatus::Changed => {
                if let (Some(current), Some(new)) = (&host.current_closure, Some(&host.new_closure))
                {
                    println!("  {}", format!("Comparing {} vs {}", current, new).dimmed());
                }
                if let Some(diff) = &host.diff {
                    println!("{diff}");
                } else if let Some(message) = &host.message {
                    if message.contains("error") || message.contains("Failed") {
                        println!("  {}", format!("⚠ {message}").yellow());
                    } else {
                        println!("  {}", format!("✓ {message}").green());
                    }
                }
            }
            HostDiffStatus::NoActiveClosure => {
                if let Some(message) = &host.message {
                    println!("  {}", format!("! {message}").yellow());
                }
            }
        }
    }
    Ok(())
}
