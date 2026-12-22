//! `nod capabilities`: list the machine-facing capability catalog.

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::capabilities::{capabilities_list, CapabilitiesListInput};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;

/// Lists every catalog operation.
pub async fn execute(output: &OutputOptions) -> Result<(), ApiError> {
    let ctx = OperationsContext::bare(".");
    let result = capabilities_list(&ctx, CapabilitiesListInput {}).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::CapabilitiesList.as_str(), &result)?;
        return Ok(());
    }

    println!(
        "{:<24} {:<10} {:<14} {:<12} {:<14} DESCRIPTION",
        "OPERATION", "GROUP", "EFFECT", "SCOPE", "IDEMPOTENCY"
    );
    for operation in &result.operations {
        println!(
            "{:<24} {:<10} {:<14} {:<12} {:<14} {}",
            operation.id.as_str(),
            serde_json::to_value(operation.group)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default(),
            serde_json::to_value(operation.effect)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default(),
            serde_json::to_value(operation.scope)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default(),
            serde_json::to_value(operation.idempotency)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default(),
            operation.description
        );
    }
    Ok(())
}
