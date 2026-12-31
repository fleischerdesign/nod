//! `LocalIsoBuilder`: builds bootable installer images with Nix.
//!
//! Bare-metal installation is an out-of-band bootstrap operation and is not
//! part of nod's transport or execution path.

use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::ports::iso_builder::IsoBuilderPort;
use nod_domain::provision::{iso_build_attr, IsoOptions, IsoReport};

/// Builds the flake installable for the requested image format.
///
/// The format-to-attribute mapping lives in [`iso_build_attr`]: `iso` selects
/// `config.system.build.isoImage`, `raw-efi` selects
/// `config.system.build.raw` and `qcow2` selects `config.system.build.qcow`.
fn iso_installable(
    flake_path: &Path,
    host_name: &str,
    target_format: &str,
) -> Result<String, NodError> {
    let build_attr = iso_build_attr(target_format)?;
    Ok(format!(
        "{}#nixosConfigurations.{}.{}",
        flake_path.to_string_lossy(),
        host_name,
        build_attr
    ))
}

/// Adapter building ISO/disk images with `nix build`.
#[derive(Debug, Default, Clone)]
pub struct LocalIsoBuilder;

impl LocalIsoBuilder {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl IsoBuilderPort for LocalIsoBuilder {
    async fn build_iso(
        &self,
        host: &HostEntity,
        flake_path: &Path,
        options: &IsoOptions,
    ) -> Result<IsoReport, NodError> {
        // Refuse unsupported formats typed before launching any Nix process.
        let attr = iso_installable(flake_path, &host.name, &options.target_format)?;

        let output = Command::new("nix")
            .args(["build", &attr, "--print-out-paths", "--no-link"])
            .kill_on_drop(true)
            .output()
            .await;

        match output {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let path = PathBuf::from(stdout);
                Ok(IsoReport {
                    host_name: host.name.clone(),
                    out_path: path,
                    ok: true,
                    error: None,
                })
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok(IsoReport {
                    host_name: host.name.clone(),
                    out_path: PathBuf::new(),
                    ok: false,
                    error: Some(stderr),
                })
            }
            Err(e) => Ok(IsoReport {
                host_name: host.name.clone(),
                out_path: PathBuf::new(),
                ok: false,
                error: Some(format!("failed to execute nix build for ISO: {e}")),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_builder_instantiates() {
        let builder = LocalIsoBuilder::new();
        let _ = builder.clone();
    }

    #[test]
    fn iso_installable_selects_formats_specific_build_attributes() {
        let flake = Path::new("/srv/nixfiles");
        assert_eq!(
            iso_installable(flake, "installer", "iso").unwrap(),
            "/srv/nixfiles#nixosConfigurations.installer.config.system.build.isoImage"
        );
        assert_eq!(
            iso_installable(flake, "installer", "raw-efi").unwrap(),
            "/srv/nixfiles#nixosConfigurations.installer.config.system.build.raw"
        );
        assert_eq!(
            iso_installable(flake, "installer", "qcow2").unwrap(),
            "/srv/nixfiles#nixosConfigurations.installer.config.system.build.qcow"
        );
    }

    #[test]
    fn iso_installable_rejects_unsupported_format_typed() {
        let err = iso_installable(Path::new("/srv/nixfiles"), "installer", "vmdk").unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
        assert!(err.to_string().contains("supported: iso, raw-efi, qcow2"));
    }

    #[tokio::test]
    async fn build_iso_rejects_unsupported_format_before_invoking_nix() {
        let builder = LocalIsoBuilder::new();
        let host = HostEntity::new("installer", "127.0.0.1", true);
        let options = IsoOptions {
            target_format: "vmdk".to_string(),
        };
        let err = builder
            .build_iso(&host, Path::new("/nonexistent-flake"), &options)
            .await
            .unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
        assert!(err.to_string().contains("unsupported iso format `vmdk`"));
        assert!(err.to_string().contains("supported: iso, raw-efi, qcow2"));
    }
}
