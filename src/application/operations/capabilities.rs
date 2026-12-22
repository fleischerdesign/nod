//! `capabilities_list` operation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::application::catalog::{descriptors, CapabilityDescriptor};
use crate::application::contract::ApiError;
use crate::application::operations::OperationsContext;
use crate::domain::time::now;

/// Input for `capabilities_list` (empty object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesListInput {}

/// Output for `capabilities_list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilitiesListOutput {
    /// All catalog operations in deterministic order.
    pub operations: Vec<CapabilityDescriptor>,
}

/// Lists the v1 capability catalog.
pub async fn capabilities_list(
    ctx: &OperationsContext,
    _input: CapabilitiesListInput,
) -> Result<CapabilitiesListOutput, ApiError> {
    ctx.authorize("capabilities_list", &[], now())?;
    Ok(CapabilitiesListOutput {
        operations: descriptors(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::catalog::CapabilityId;

    #[tokio::test]
    async fn capabilities_list_returns_the_whole_catalog() {
        let output = capabilities_list(&OperationsContext::bare("."), CapabilitiesListInput {})
            .await
            .unwrap();
        assert_eq!(output.operations.len(), 26);
        assert_eq!(output.operations[0].id, CapabilityId::CapabilitiesList);
        assert_eq!(output.operations[23].id, CapabilityId::ProviderRollback);
        assert_eq!(output.operations[24].id, CapabilityId::AuditList);
        assert_eq!(output.operations[25].id, CapabilityId::ApprovalRequest);
    }
}
