//! `nod drift` command: compare live host closures against the flake.

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::fleet::{fleet_drift, FleetDriftInput};
use crate::application::operations::{OperationsContext, TargetScope};
use crate::commands::output::OutputOptions;

#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    output: &OutputOptions,
    verbose: bool,
    target: Option<&str>,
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
    let result = fleet_drift(&op_ctx, FleetDriftInput { scope }).await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::FleetDrift.as_str(), &result)?;
        return Ok(());
    }

    println!(
        "\n{:<20} {:<10} {:<42} {:<42}",
        "HOST".bold(),
        "DRIFT".bold(),
        "ACTIVE".bold(),
        "FLAKE".bold()
    );
    for row in &result.rows {
        if let Some(err) = &row.error {
            println!("{:<20} {:<10} {}", row.host, "check-failed".red(), err);
            continue;
        }
        let flag = if row.drifted {
            "drifted".yellow()
        } else {
            "in-sync".green()
        };
        println!(
            "{:<20} {:<10} {:<42} {:<42}",
            row.host,
            flag,
            row.active.as_deref().unwrap_or("(unknown)"),
            row.flake.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}
