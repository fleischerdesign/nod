//! `capabilities_list` operation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{descriptors, CapabilityDescriptor, CapabilityId};
use crate::contract::ApiError;
use crate::operations::OperationsContext;
use nod_domain::time::now;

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
    ctx.authorize(CapabilityId::CapabilitiesList.as_str(), &[], now())?;
    Ok(CapabilitiesListOutput {
        operations: descriptors(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CapabilityId;

    #[tokio::test]
    async fn capabilities_list_returns_the_whole_catalog() {
        let output = capabilities_list(&OperationsContext::bare("."), CapabilitiesListInput {})
            .await
            .unwrap();
        assert_eq!(output.operations.len(), 33);
        assert_eq!(output.operations[0].id, CapabilityId::CapabilitiesList);
        assert_eq!(output.operations[27].id, CapabilityId::ProviderRollback);
        assert_eq!(output.operations[28].id, CapabilityId::AuditList);
        assert_eq!(output.operations[29].id, CapabilityId::ApprovalRequest);
        assert_eq!(output.operations[30].id, CapabilityId::StorePull);
        assert_eq!(output.operations[31].id, CapabilityId::StoreServe);
        assert_eq!(output.operations[32].id, CapabilityId::CacheServe);
    }
}
