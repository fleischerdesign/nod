//! `nod integration status`: a read-only summary of every declared integration.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::integration::{
    integration_status_with, IntegrationStatusRequest,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;

/// Summarises every declared integration, or one by name.
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    integration: Option<&str>,
    state_dir: &Path,
    config: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_integration_config(config.map(PathBuf::from))
        .with_integration_state_dir(state_dir.to_path_buf());
    let result = integration_status_with(
        &op_ctx,
        IntegrationStatusRequest {
            integration: integration.map(str::to_string),
            state_dir: state_dir.to_path_buf(),
            config: config.map(PathBuf::from),
        },
    )
    .await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::IntegrationStatus.as_str(), &result)?;
        return Ok(());
    }

    println!(
        "{:<20} {:>9} {:>8} {:>8} {:>8} {:>10}",
        "INTEGRATION", "OBSERVED", "UNOWNED", "PLANNED", "REFUSED", "VERIFIED"
    );
    for entry in &result.integrations {
        if let Some(error) = &entry.error {
            println!("{:<20} ! {error}", entry.integration);
            continue;
        }
        if let Some(note) = &entry.note {
            println!("{:<20} - {note}", entry.integration);
            continue;
        }
        println!(
            "{:<20} {:>9} {:>8} {:>8} {:>8} {:>10}",
            entry.integration,
            entry.observed,
            entry.unowned,
            entry.planned,
            entry.refused,
            format!("{}/{}", entry.verified, entry.desired)
        );
        for condition in &entry.conditions {
            println!("    {}: {}", condition.kind, condition.message);
        }
    }
    Ok(())
}
