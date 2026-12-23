//! Domain entities for fleet topology and inventory export (ADR-020).
//!
//! The domain keeps only the pure topology data and an open validated format
//! identifier; rendering lives in infrastructure adapters.

use serde::{Deserialize, Serialize};

use crate::errors::NodError;

/// Open validated identifier of a topology/inventory output format.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FormatId(String);

impl FormatId {
    /// Parses and validates a format identifier.
    pub fn parse(value: &str) -> Result<Self, NodError> {
        let value = value.trim();
        if value.is_empty() {
            return Err(NodError::config("format id must not be empty"));
        }
        if value.len() > 64 {
            return Err(NodError::config(format!(
                "format id `{value}` exceeds 64 characters"
            )));
        }
        if value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(NodError::config(format!(
                "format id `{value}` must not contain whitespace or control characters"
            )));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }

    /// The identifier text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for FormatId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for FormatId {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Simplified node representation for topology graphs and exports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetNode {
    pub name: String,
    pub target_host: String,
    pub tags: Vec<String>,
    pub roles: Vec<String>,
    pub system: Option<String>,
    pub is_self: bool,
}

/// Complete fleet topology graph and inventory collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetTopology {
    pub nodes: Vec<FleetNode>,
    pub flake_uri: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_id_is_open_and_validated() {
        assert_eq!(
            FormatId::parse("custom-format").unwrap().as_str(),
            "custom-format"
        );
        assert!(FormatId::parse("").is_err());
        assert!(FormatId::parse("bad format").is_err());
        assert!(FormatId::parse(
            "bad
format"
        )
        .is_err());
    }

    #[test]
    fn topology_round_trips_as_pure_data() {
        let topo = FleetTopology {
            nodes: vec![FleetNode {
                name: "yorke".to_string(),
                target_host: "10.0.0.1".to_string(),
                tags: vec!["core".to_string()],
                roles: vec!["server".to_string()],
                system: Some("x86_64-linux".to_string()),
                is_self: false,
            }],
            flake_uri: ".".to_string(),
        };
        let json = serde_json::to_string(&topo).unwrap();
        let back: FleetTopology = serde_json::from_str(&json).unwrap();
        assert_eq!(topo, back);
    }
}
