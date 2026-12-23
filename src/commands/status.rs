//! `nod status` command: live reachability matrix of discovered hosts.

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::fleet::{fleet_status, FleetStatusInput};
use crate::application::operations::{OperationsContext, TargetScope};
use crate::commands::output::OutputOptions;

#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    output: &OutputOptions,
    verbose: bool,
    tag: Option<&str>,
    role: Option<&str>,
    target: Option<&str>,
    all: bool,
) -> Result<(), ApiError> {
    let scope = TargetScope {
        target: target.map(str::to_string),
        tag: tag.map(str::to_string),
        role: role.map(str::to_string),
        all,
    };
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path).with_verbose(verbose);
    let result = fleet_status(&op_ctx, FleetStatusInput { scope: Some(scope) }).await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::FleetStatus.as_str(), &result)?;
        return Ok(());
    }

    println!(
        "\n{:<14} {:<22} {:<10} {:<16} {:<10}",
        "HOST".bold(),
        "TARGET".bold(),
        "ROLE".bold(),
        "TAGS".bold(),
        "STATUS".bold()
    );
    for host in &result.hosts {
        let status_str = if host.online {
            "● Online".green()
        } else {
            "○ Offline".red()
        };
        let tags = if host.tags.is_empty() {
            "-".to_string()
        } else {
            host.tags.join(", ")
        };
        println!(
            "{:<14} {:<22} {:<10} {:<16} {:<10}",
            host.host,
            host.target,
            host.roles.join(", "),
            tags,
            status_str
        );
    }
    Ok(())
}
