//! `ScaffoldFlakeUseCase`: generate initial repository templates for nod fleets (ADR-021).

use std::fs;
use std::path::Path;

use nod_domain::errors::NodError;
use nod_domain::provision::{validate_template_selector, InitOptions};

/// Use case that scaffolds a fresh Nix flake repository with nod configuration.
#[derive(Default)]
pub struct ScaffoldFlakeUseCase;

impl ScaffoldFlakeUseCase {
    pub fn new() -> Self {
        Self
    }

    pub fn execute(&self, options: &InitOptions) -> Result<(), NodError> {
        let dir = &options.target_dir;

        if dir.exists() {
            let entries = fs::read_dir(dir)
                .map_err(|e| NodError::config(format!("failed to read target directory: {e}")))?;
            let has_files = entries.flatten().any(|e| {
                let name = e.file_name();
                name != ".git"
            });
            if has_files {
                return Err(NodError::config(format!(
                    "target directory '{}' is not empty",
                    dir.display()
                )));
            }
        } else {
            fs::create_dir_all(dir)
                .map_err(|e| NodError::config(format!("failed to create directory: {e}")))?;
        }

        validate_template_selector(&options.template)?;
        let template = options.template.as_str();
        if template == "device-container" {
            return self.write_device_container_template(dir);
        }
        if !matches!(template, "minimal" | "fleet" | "server") {
            return self.copy_template(template, dir);
        }

        let hosts_dir = dir.join("hosts");
        fs::create_dir_all(&hosts_dir)
            .map_err(|e| NodError::config(format!("failed to create hosts directory: {e}")))?;

        // 1. Write flake.nix
        let flake_content = match template {
            "minimal" => format!(
                r#"{{
  description = "{} NixOS configuration managed with nod";

  inputs = {{
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nod.url = "github:fleischerdesign/nod";
  }};

  outputs = {{ self, nixpkgs, nod, ... }}: {{
    nixosConfigurations.my-host = nixpkgs.lib.nixosSystem {{
      system = "x86_64-linux";
      modules = [
        nod.nixosModules.default
        ./hosts/my-host.nix
        {{
          config.nod = {{
            roles = [ "minimal" ];
            tags = [ "core" ];
          }};
        }}
      ];
    }};
  }};
}}
"#,
                options.flake_name
            ),
            _ => format!(
                r#"{{
  description = "{} NixOS Fleet managed with nod";

  inputs = {{
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nod.url = "github:fleischerdesign/nod";
  }};

  outputs = {{ self, nixpkgs, nod, ... }}: {{
    nixosConfigurations = {{
      web-1 = nixpkgs.lib.nixosSystem {{
        system = "x86_64-linux";
        modules = [
          nod.nixosModules.default
          ./hosts/web-1.nix
          {{
            config.nod = {{
              roles = [ "web" ];
              tags = [ "web", "production" ];
            }};
          }}
        ];
      }};
      db-1 = nixpkgs.lib.nixosSystem {{
        system = "x86_64-linux";
        modules = [
          nod.nixosModules.default
          ./hosts/db-1.nix
          {{
            config.nod = {{
              roles = [ "db" ];
              tags = [ "db", "production" ];
            }};
          }}
        ];
      }};
    }};
  }};
}}
"#,
                options.flake_name
            ),
        };

        fs::write(dir.join("flake.nix"), flake_content)
            .map_err(|e| NodError::config(format!("failed to write flake.nix: {e}")))?;

        // 2. Write .nod.toml
        let nod_toml = r#"[defaults]
flake = "."

[fleet.rollout]
priority = 100
action = "switch"
auto_rollback = true

[fleet.health_checks]
timeout_secs = 60
"#;
        fs::write(dir.join(".nod.toml"), nod_toml)
            .map_err(|e| NodError::config(format!("failed to write .nod.toml: {e}")))?;

        // 3. Write sample host configs
        match template {
            "minimal" => {
                let sample_host = r#"{ config, pkgs, ... }: {
  networking.hostName = "my-host";
  system.stateVersion = "24.11";
}
"#;
                fs::write(hosts_dir.join("my-host.nix"), sample_host)
                    .map_err(|e| NodError::config(format!("failed to write host config: {e}")))?;
            }
            _ => {
                let sample_web = r#"{ config, pkgs, ... }: {
  networking.hostName = "web-1";
  system.stateVersion = "24.11";
}
"#;
                let sample_db = r#"{ config, pkgs, ... }: {
  networking.hostName = "db-1";
  system.stateVersion = "24.11";
}
"#;
                fs::write(hosts_dir.join("web-1.nix"), sample_web)
                    .map_err(|e| NodError::config(format!("failed to write host config: {e}")))?;
                fs::write(hosts_dir.join("db-1.nix"), sample_db)
                    .map_err(|e| NodError::config(format!("failed to write host config: {e}")))?;
            }
        }

        Ok(())
    }

    /// Writes the built-in `device-container` template from embedded files.
    ///
    /// The embedded template data mirrors `templates/device-container/`: the
    /// flake anchor, vendored loader v1, intent directory, host, `.nod.toml`
    /// with `[config_layer] enabled = true` and README.
    fn write_device_container_template(&self, dir: &Path) -> Result<(), NodError> {
        for (relative, content) in DEVICE_CONTAINER_FILES {
            let path = dir.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    NodError::config(format!(
                        "failed to create template directory {}: {error}",
                        parent.display()
                    ))
                })?;
            }
            fs::write(&path, content).map_err(|error| {
                NodError::config(format!(
                    "failed to write template file {}: {error}",
                    path.display()
                ))
            })?;
        }
        Ok(())
    }

    fn copy_template(&self, selector: &str, target: &Path) -> Result<(), NodError> {
        let source = self
            .resolve_template_dir(selector)
            .ok_or_else(|| {
                NodError::config(format!(
                    "unknown init template '{selector}': expected minimal, fleet, server, device-container, an existing template directory, or a template under $NOD_TEMPLATE_DIR"
                ))
            })?;
        if !source.join("flake.nix").is_file() {
            return Err(NodError::config(format!(
                "template directory {} does not contain flake.nix",
                source.display()
            )));
        }
        copy_directory(&source, target)
    }

    fn resolve_template_dir(&self, selector: &str) -> Option<std::path::PathBuf> {
        let direct = std::path::PathBuf::from(selector);
        if direct.is_dir() {
            return Some(direct);
        }
        let mut roots = Vec::new();
        if let Some(root) = std::env::var_os("NOD_TEMPLATE_DIR") {
            roots.push(std::path::PathBuf::from(root));
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            roots.push(std::path::PathBuf::from(xdg).join("nod").join("templates"));
        } else if let Some(home) = std::env::var_os("HOME") {
            roots.push(
                std::path::PathBuf::from(home)
                    .join(".config")
                    .join("nod")
                    .join("templates"),
            );
        }
        roots
            .into_iter()
            .map(|root| root.join(selector))
            .find(|candidate| candidate.is_dir())
    }
}

const DEVICE_CONTAINER_FILES: &[(&str, &str)] = &[
    (
        "flake.nix",
        include_str!("../../../../templates/device-container/flake.nix"),
    ),
    (
        "hosts/device.nix",
        include_str!("../../../../templates/device-container/hosts/device.nix"),
    ),
    (
        "nod/loader.nix",
        include_str!("../../../../templates/device-container/nod/loader.nix"),
    ),
    (
        "nod/intents/.gitkeep",
        include_str!("../../../../templates/device-container/nod/intents/.gitkeep"),
    ),
    (
        ".nod.toml",
        include_str!("../../../../templates/device-container/.nod.toml"),
    ),
    (
        "README.md",
        include_str!("../../../../templates/device-container/README.md"),
    ),
];

fn copy_directory(source: &Path, target: &Path) -> Result<(), NodError> {
    fs::create_dir_all(target)
        .map_err(|e| NodError::config(format!("failed to create target directory: {e}")))?;
    let entries = fs::read_dir(source).map_err(|e| {
        NodError::config(format!("failed to read template {}: {e}", source.display()))
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            copy_directory(&path, &destination)?;
        } else {
            fs::copy(&path, &destination).map_err(|e| {
                NodError::config(format!(
                    "failed to copy template file {}: {e}",
                    path.display()
                ))
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaffold_creates_files_in_temp_dir() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("my-fleet");

        let opts = InitOptions {
            target_dir: target.clone(),
            template: "fleet".to_string(),
            flake_name: "TestFleet".to_string(),
        };

        let use_case = ScaffoldFlakeUseCase::new();
        let res = use_case.execute(&opts);
        assert!(res.is_ok());

        assert!(target.join("flake.nix").exists());
        assert!(target.join(".nod.toml").exists());
        assert!(target.join("hosts/web-1.nix").exists());
    }

    #[test]
    fn scaffold_output_matches_current_config_schema() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("schema-check");
        let opts = InitOptions {
            target_dir: target.clone(),
            template: "minimal".to_string(),
            flake_name: "SchemaCheck".to_string(),
        };
        ScaffoldFlakeUseCase::new().execute(&opts).unwrap();
        let toml = fs::read_to_string(target.join(".nod.toml")).unwrap();
        assert!(toml.contains("[defaults]"));
        assert!(!toml.contains("[nod]"));
        let flake = fs::read_to_string(target.join("flake.nix")).unwrap();
        assert!(flake.contains("roles = ["));
        assert!(!flake.contains("role = \"server\""));
        assert!(!flake.contains("openssh"));
    }

    #[test]
    fn device_container_template_is_embedded_and_writes_expected_files() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("container-device");
        let opts = InitOptions {
            target_dir: target.clone(),
            template: "device-container".to_string(),
            flake_name: "Device".to_string(),
        };
        ScaffoldFlakeUseCase::new().execute(&opts).unwrap();
        let flake = fs::read_to_string(target.join("flake.nix")).unwrap();
        assert!(flake.contains("(import ./nod/loader.nix { system = \"device\"; })"));
        assert!(flake.contains("nod.nixosModules.default"));
        let toml = fs::read_to_string(target.join(".nod.toml")).unwrap();
        assert!(toml.contains("[config_layer]"));
        assert!(toml.contains("enabled = true"));
        let loader = fs::read_to_string(target.join("nod/loader.nix")).unwrap();
        assert_eq!(loader, include_str!("../../../../nix/intent-loader/v1.nix"));
        assert!(target.join("nod/intents/.gitkeep").is_file());
        assert!(target.join("hosts/device.nix").is_file());
        assert!(target.join("README.md").is_file());
    }

    #[test]
    fn user_template_directory_is_copied() {
        let temp = tempfile::tempdir().unwrap();
        let template = temp.path().join("custom-template");
        fs::create_dir_all(template.join("hosts")).unwrap();
        fs::write(
            template.join("flake.nix"),
            "{ inputs = {}; outputs = { self }: {}; }\n",
        )
        .unwrap();
        fs::write(template.join("hosts/edge.nix"), "{ }\n").unwrap();
        let target = temp.path().join("repo");
        let opts = InitOptions {
            target_dir: target.clone(),
            template: template.to_string_lossy().to_string(),
            flake_name: "Custom".to_string(),
        };
        ScaffoldFlakeUseCase::new().execute(&opts).unwrap();
        assert!(target.join("flake.nix").is_file());
        assert!(target.join("hosts/edge.nix").is_file());
    }
}
