//! `capabilities_list` operation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{enabled_descriptors, CapabilityDescriptor, CapabilityId};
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
        operations: enabled_descriptors(&ctx.features()),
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
        assert_eq!(output.operations.len(), 69);
        assert!(!output
            .operations
            .iter()
            .any(|operation| operation.id == CapabilityId::ConfigCheck
                || operation.id == CapabilityId::ConfigExplain));
        let enabled = capabilities_list(
            &OperationsContext::bare(".")
                .with_features(crate::config_layer::FeatureSet::with_config_layer()),
            CapabilitiesListInput {},
        )
        .await
        .unwrap();
        assert_eq!(enabled.operations.len(), 77);
        assert_eq!(enabled.operations[67].id, CapabilityId::ConfigGate);
        assert_eq!(enabled.operations[62].id, CapabilityId::ConfigPropose);
        assert_eq!(enabled.operations[63].id, CapabilityId::ConfigInit);
        assert_eq!(enabled.operations[64].id, CapabilityId::ConfigCommit);
        assert_eq!(enabled.operations[65].id, CapabilityId::ConfigFreeze);
        assert_eq!(enabled.operations[66].id, CapabilityId::ConfigExport);
        assert_eq!(enabled.operations[60].id, CapabilityId::ConfigCheck);
        assert_eq!(enabled.operations[61].id, CapabilityId::ConfigExplain);
        assert_eq!(output.operations[0].id, CapabilityId::CapabilitiesList);
        assert_eq!(output.operations[8].id, CapabilityId::PullStatus);
        assert_eq!(output.operations[11].id, CapabilityId::SyncRollback);
        assert_eq!(output.operations[29].id, CapabilityId::IntegrationRollback);
        assert_eq!(output.operations[30].id, CapabilityId::IntegrationCheck);
        assert_eq!(output.operations[31].id, CapabilityId::AuditList);
        assert_eq!(output.operations[32].id, CapabilityId::ApprovalRequest);
        assert_eq!(output.operations[33].id, CapabilityId::StorePull);
        assert_eq!(output.operations[34].id, CapabilityId::StoreServe);
        assert_eq!(output.operations[35].id, CapabilityId::CacheServe);
        assert_eq!(output.operations[36].id, CapabilityId::CacheStatus);
        assert_eq!(output.operations[37].id, CapabilityId::CachePush);
        assert_eq!(output.operations[38].id, CapabilityId::CacheVerify);
        assert_eq!(output.operations[39].id, CapabilityId::CacheGc);
        assert_eq!(output.operations[40].id, CapabilityId::CachePin);
        assert_eq!(output.operations[41].id, CapabilityId::CacheUnpin);
        assert_eq!(output.operations[42].id, CapabilityId::CacheExport);
        assert_eq!(output.operations[43].id, CapabilityId::CacheDelete);
        assert_eq!(output.operations[44].id, CapabilityId::CacheRebuildIndex);
    }
}
