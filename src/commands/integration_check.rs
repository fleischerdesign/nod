//! `nod integration check`: offline handshake, settings, desired and env check.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::integration::{
    integration_check_with, IntegrationCheckRequest,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;

/// Checks one or every declared integration without observing or writing.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    integration: Option<&str>,
    command: Option<&Path>,
    settings: Option<&Path>,
    desired: Option<&Path>,
    env: &[String],
    config: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_integration_config(config.map(PathBuf::from));
    let result = integration_check_with(
        &op_ctx,
        IntegrationCheckRequest {
            integration: integration.map(str::to_string),
            command: command.map(Path::to_path_buf),
            settings: settings.map(Path::to_path_buf),
            desired: desired.map(Path::to_path_buf),
            env: env.to_vec(),
        },
    )
    .await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::IntegrationCheck.as_str(), &result)?;
        return Ok(());
    }
    for row in &result.integrations {
        println!(
            "ok  {} (provider {} {}, kinds: {})",
            row.integration,
            row.provider,
            row.version,
            row.kinds.join(", ")
        );
    }
    Ok(())
}
