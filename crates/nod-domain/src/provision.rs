//! Domain entities for Day-0 provisioning, scaffolding, and media generation (ADR-021).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::errors::NodError;

/// Validates an open template id or template directory path.
///
/// Built-in selectors include `minimal`, `fleet`, `server` and
/// `device-container`; the validator itself keeps the id space open.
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

/// Supported image formats for `nod iso --format`.
///
/// Formats use strict lowercase spelling and map to the NixOS image build
/// attributes implemented by `nixos-generators`:
///
/// | Format | NixOS build attribute |
/// |---|---|
/// | `iso` | `config.system.build.isoImage` |
/// | `raw-efi` | `config.system.build.raw` |
/// | `qcow2` | `config.system.build.qcow` |
pub const SUPPORTED_ISO_FORMATS: &[&str] = &["iso", "raw-efi", "qcow2"];

/// Maps a requested `nod iso --format` value to the NixOS build attribute
/// that produces that image.
///
/// Formats are matched strictly (lowercase, no trimming); unsupported values
/// return a typed configuration error listing the supported formats.
pub fn iso_build_attr(target_format: &str) -> Result<&'static str, NodError> {
    match target_format {
        "iso" => Ok("config.system.build.isoImage"),
        "raw-efi" => Ok("config.system.build.raw"),
        "qcow2" => Ok("config.system.build.qcow"),
        other => Err(NodError::config(format!(
            "unsupported iso format `{other}` (supported: {})",
            SUPPORTED_ISO_FORMATS.join(", ")
        ))),
    }
}

/// Options controlling installation media generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsoOptions {
    /// Output format (`iso`, `raw-efi` or `qcow2`; see [`SUPPORTED_ISO_FORMATS`]).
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
    fn iso_build_attr_maps_supported_formats() {
        assert_eq!(
            iso_build_attr("iso").unwrap(),
            "config.system.build.isoImage"
        );
        assert_eq!(
            iso_build_attr("raw-efi").unwrap(),
            "config.system.build.raw"
        );
        assert_eq!(iso_build_attr("qcow2").unwrap(), "config.system.build.qcow");
    }

    #[test]
    fn iso_build_attr_rejects_unsupported_format_with_supported_list() {
        let err = iso_build_attr("vmdk").unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
        let message = err.to_string();
        assert!(message.contains("unsupported iso format `vmdk`"));
        assert!(message.contains("supported: iso, raw-efi, qcow2"));
    }

    #[test]
    fn iso_build_attr_is_strict_about_case_and_whitespace() {
        for value in ["ISO", "Raw-EFI", "QCOW2", " iso", "qcow2 "] {
            let err = iso_build_attr(value).unwrap_err();
            assert!(matches!(err, NodError::Config { .. }), "value: {value:?}");
            assert!(err.to_string().contains("supported: iso, raw-efi, qcow2"));
        }
    }

    #[test]
    fn device_container_template_selector_is_valid() {
        validate_template_selector("device-container").unwrap();
    }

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
