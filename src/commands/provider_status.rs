//! `nod provider status`: a read-only summary of every declared provider.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::provider::{provider_status_with, ProviderStatusRequest};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;

/// Summarises every declared provider, or one by name.
pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    provider: Option<&str>,
    state_dir: &Path,
    config: Option<&Path>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path)
        .with_provider_config(config.map(PathBuf::from))
        .with_provider_state_dir(state_dir.to_path_buf());
    let result = provider_status_with(
        &op_ctx,
        ProviderStatusRequest {
            provider: provider.map(str::to_string),
            state_dir: state_dir.to_path_buf(),
            config: config.map(PathBuf::from),
        },
    )
    .await?;

    if output.is_machine() {
        output.emit_success(CapabilityId::ProviderStatus.as_str(), &result)?;
        return Ok(());
    }

    println!(
        "{:<16} {:>9} {:>8} {:>8} {:>8} {:>10}",
        "PROVIDER", "OBSERVED", "UNOWNED", "PLANNED", "REFUSED", "VERIFIED"
    );
    for entry in &result.providers {
        if let Some(error) = &entry.error {
            println!("{:<16} ! {error}", entry.provider);
            continue;
        }
        if let Some(note) = &entry.note {
            println!("{:<16} - {note}", entry.provider);
            continue;
        }
        println!(
            "{:<16} {:>9} {:>8} {:>8} {:>8} {:>10}",
            entry.provider,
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
