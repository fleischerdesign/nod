//! Domain entities for Day-0 provisioning, scaffolding, and media generation (ADR-021).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Template type for repository scaffolding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InitTemplate {
    /// Single-host minimal NixOS flake setup.
    Minimal,
    /// Multi-host fleet configuration with role and tag grouping.
    Fleet,
    /// Production server template with hardened services.
    Server,
}

impl std::str::FromStr for InitTemplate {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "minimal" => Ok(InitTemplate::Minimal),
            "fleet" => Ok(InitTemplate::Fleet),
            "server" => Ok(InitTemplate::Server),
            other => Err(format!(
                "unknown init template: '{other}' (expected: minimal, fleet, server)"
            )),
        }
    }
}

/// Options controlling repository initialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitOptions {
    /// Destination directory for the new repository.
    pub target_dir: PathBuf,
    /// Template style to scaffold.
    pub template: InitTemplate,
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
