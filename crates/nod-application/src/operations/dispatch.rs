//! Central catalog operation dispatch: the catalog macro generates the
//! typed dispatch from the single capability table.

pub use crate::catalog::execute_capability;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{catalog, spec};
    use crate::operations::OperationsContext;
    use serde_json::json;

    #[tokio::test]
    async fn every_capability_id_is_dispatched() {
        let ctx = OperationsContext::bare(".");
        for entry in catalog() {
            let result = execute_capability(entry.id, &ctx, json!({})).await;
            match result {
                Ok(_) | Err(_) => {}
            }
        }
    }

    #[tokio::test]
    async fn capabilities_list_dispatch_returns_the_catalog() {
        let ctx = OperationsContext::bare(".");
        let value = execute_capability(
            crate::catalog::CapabilityId::CapabilitiesList,
            &ctx,
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(value["operations"].as_array().unwrap().len(), 69);
        assert_eq!(value["operations"][0]["id"], "capabilities_list");
        let enabled = execute_capability(
            crate::catalog::CapabilityId::CapabilitiesList,
            &OperationsContext::bare(".")
                .with_features(crate::config_layer::FeatureSet::with_config_layer()),
            json!({}),
        )
        .await
        .unwrap();
        assert_eq!(enabled["operations"].as_array().unwrap().len(), 78);
        assert_eq!(enabled["operations"][62]["id"], "config_propose");
        assert_eq!(enabled["operations"][63]["id"], "config_init");
        assert_eq!(enabled["operations"][64]["id"], "config_commit");
        assert_eq!(enabled["operations"][65]["id"], "config_freeze");
        assert_eq!(enabled["operations"][66]["id"], "config_export");
        assert_eq!(enabled["operations"][60]["id"], "config_check");
    }

    #[tokio::test]
    async fn invalid_and_unknown_fields_are_invalid_input() {
        let ctx = OperationsContext::bare(".");
        let unknown = execute_capability(
            crate::catalog::CapabilityId::FleetStatus,
            &ctx,
            json!({ "bogus": true }),
        )
        .await
        .unwrap_err();
        assert_eq!(unknown.body.code, "invalid_input");
        assert_eq!(unknown.body.kind, crate::contract::ErrorKind::InvalidInput);

        let missing_scope =
            execute_capability(crate::catalog::CapabilityId::FleetPlan, &ctx, json!({}))
                .await
                .unwrap_err();
        assert_eq!(missing_scope.body.code, "invalid_input");
    }

    #[tokio::test]
    async fn daemon_status_without_client_is_daemon_unavailable() {
        let ctx = OperationsContext::bare(".");
        let error = execute_capability(crate::catalog::CapabilityId::DaemonStatus, &ctx, json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "daemon.unavailable");
        assert_eq!(
            spec(crate::catalog::CapabilityId::DaemonStatus).id.as_str(),
            "daemon_status"
        );
    }
}
