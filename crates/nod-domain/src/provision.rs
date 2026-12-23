//! Domain entities for Day-0 provisioning, scaffolding, and media generation (ADR-021).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::errors::NodError;

/// Validates an open template id or template directory path.
pub fn validate_template_selector(value: &str) -> Result<(), NodError> {
    if value.is_empty() {
        return Err(NodError::config("init template must not be empty"));
    }
    if value.trim() != value {
        return Err(NodError::config(format!(
            "init template `{value}` must not have leading or trailing whitespace"
        )));
    }
    if value.len() > 512 {
        return Err(NodError::config(format!(
            "init template `{value}` is too long"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(NodError::config(format!(
            "init template `{value}` must not contain control characters"
        )));
    }
    Ok(())
}

/// Options controlling repository initialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitOptions {
    /// Destination directory for the new repository.
    pub target_dir: PathBuf,
    /// Template id (built-in or user template) or path to a template directory.
    pub template: String,
    /// Descriptive name for the flake / fleet.
    pub flake_name: String,
}

/// Options controlling installation media generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsoOptions {
    /// Output format (e.g. `iso`, `raw-efi`, `qcow2`).
    pub target_format: String,
}

impl Default for IsoOptions {
    fn default() -> Self {
        Self {
            target_format: "iso".to_string(),
        }
    }
}

/// Outcome of ISO/image generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsoReport {
    /// Host name used as configuration base.
    pub host_name: String,
    /// Path to the generated image file.
    pub out_path: PathBuf,
    /// Whether image generation succeeded.
    pub ok: bool,
    /// Error details if build failed.
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_report_serializes_and_deserializes() {
        let iso_report = IsoReport {
            host_name: "installer".to_string(),
            out_path: PathBuf::from("/nix/store/test-iso.iso"),
            ok: true,
            error: None,
        };
        let json2 = serde_json::to_string(&iso_report).unwrap();
        let parsed2: IsoReport = serde_json::from_str(&json2).unwrap();
        assert_eq!(iso_report, parsed2);
    }
}
