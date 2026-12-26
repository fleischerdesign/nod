//! Store-path protocol scope: core distribution or namespace-scoped cache.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cache::model::CacheNamespace;
use crate::store_path::error::StorePathError;

/// Authorization scope distinguishing core and cache store-path serving.
///
/// Serialized shape matches the wire protocol: `"core"` or
/// `{"cache":{"namespace":"<name>"}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StorePathScope {
    /// Core deployment/distribution scope.
    Core,
    /// Optional cache namespace scope.
    Cache {
        /// Cache namespace grant/policy scope.
        namespace: CacheNamespace,
    },
}

impl StorePathScope {
    /// Validates scope fields.
    pub fn validate(&self) -> Result<(), StorePathError> {
        match self {
            StorePathScope::Core => Ok(()),
            StorePathScope::Cache { namespace } => namespace
                .validate()
                .map_err(|error| StorePathError::Invalid(error.to_string())),
        }
    }

    /// Whether this is the core scope.
    pub fn is_core(&self) -> bool {
        matches!(self, StorePathScope::Core)
    }

    /// Stable bounded scope label for metrics/audit.
    pub fn label(&self) -> &'static str {
        match self {
            StorePathScope::Core => "core",
            StorePathScope::Cache { .. } => "cache",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_serialization_matches_wire_shape() {
        assert_eq!(
            serde_json::to_string(&StorePathScope::Core).unwrap(),
            "\"core\""
        );
        let scope = StorePathScope::Cache {
            namespace: CacheNamespace::default(),
        };
        assert_eq!(
            serde_json::to_string(&scope).unwrap(),
            r#"{"cache":{"namespace":"default"}}"#
        );
        let parsed: StorePathScope =
            serde_json::from_str(r#"{"cache":{"namespace":"default"}}"#).unwrap();
        assert_eq!(parsed, scope);
        scope.validate().unwrap();
        assert!(StorePathScope::Core.is_core());
    }
}
