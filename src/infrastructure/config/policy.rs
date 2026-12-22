//! Governance policy file loading (P1).

use std::path::Path;

use crate::domain::errors::NodError;
use crate::domain::governance::PolicyDocument;

/// Reads and validates a TOML policy file.
pub fn load_policy(path: &Path) -> Result<PolicyDocument, NodError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        NodError::config(format!(
            "cannot read policy file {}: {error}",
            path.display()
        ))
    })?;
    PolicyDocument::from_toml_str(&raw)
        .map_err(|error| NodError::config(format!("policy file {}: {}", path.display(), error)))
}
