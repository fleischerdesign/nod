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
use nod_domain::provision::{IsoOptions, IsoReport};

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
        _options: &IsoOptions,
    ) -> Result<IsoReport, NodError> {
        let attr = format!(
            "{}#nixosConfigurations.{}.config.system.build.isoImage",
            flake_path.to_string_lossy(),
            host.name
        );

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
}
