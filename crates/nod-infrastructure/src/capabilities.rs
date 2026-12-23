//! Local capability precondition detection for the node runtime.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nod_domain::capability::{CapabilityDescriptor, CapabilityEnvironment, NodeCapabilitySet};
use nod_domain::errors::NodError;
use nod_domain::node_config::NodeConfig;
use nod_domain::provider::Manifest;

/// Detects the locally available capability preconditions.
///
/// I1 verifies the local Nix/systemd/root/architecture/provider/transport
/// preconditions. Network reachability is treated as available here; the
/// transport phases refine it with real endpoint state.
pub fn detect_runtime_environment(config: &NodeConfig) -> CapabilityEnvironment {
    let nix = executable_on_path("nix");
    let systemd = Path::new("/run/systemd/system").is_dir();
    let root = unsafe { libc::geteuid() == 0 };
    let arch = std::env::consts::ARCH.to_string();

    let mut provider_binaries = BTreeSet::new();
    let provider_versions: BTreeMap<String, String> = BTreeMap::new();
    for provider in &config.providers.enabled {
        let available = match &provider.command {
            Some(command) => command.is_file(),
            None => executable_on_path(&provider.name),
        };
        if available {
            provider_binaries.insert(provider.name.clone());
        }
    }

    let mut transports = BTreeSet::new();
    transports.insert("uds".to_string());
    if config.transport.iroh.enabled {
        transports.insert("iroh".to_string());
    }
    if config
        .transport
        .tls_fallback
        .as_ref()
        .is_some_and(|tls| tls.enabled)
    {
        transports.insert("tls".to_string());
    }

    let mut features = BTreeSet::new();
    if config.exec.command.enabled {
        features.insert("exec.command".to_string());
    }
    if config.artifacts.enabled {
        features.insert("artifacts".to_string());
    }
    if config.cache.enabled || config.artifacts.enabled {
        features.insert("cache".to_string());
    }

    CapabilityEnvironment {
        nix,
        systemd,
        root,
        network: true,
        arch,
        provider_binaries,
        provider_versions,
        transports,
        features,
        policy_allowed: None,
    }
}

/// Builds the node capability registry from built-ins plus plugin descriptors
/// declared in node config, enabled provider configs and provider manifests.
pub fn load_capability_registry(config: &NodeConfig) -> Result<NodeCapabilitySet, NodError> {
    let mut registry = NodeCapabilitySet::builtin();
    register_configured_capabilities(&mut registry, config)?;
    Ok(registry)
}

/// Registers plugin descriptors declared in `config` and its provider
/// manifests into an existing registry. Identical descriptors already present
/// are skipped so the loader is idempotent across composition points.
pub fn register_configured_capabilities(
    registry: &mut NodeCapabilitySet,
    config: &NodeConfig,
) -> Result<(), NodError> {
    let mut descriptors: Vec<CapabilityDescriptor> = config.capabilities.descriptors.clone();
    for provider in &config.providers.enabled {
        descriptors.extend(provider.capability_descriptors.iter().cloned());
        if let Some(command) = &provider.command {
            if let Some(parent) = command.parent() {
                descriptors.extend(manifest_descriptors(&parent.join("provider.json"))?);
            }
        }
    }
    if let Some(dir) = &config.providers.config_dir {
        let mut manifests: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|error| {
                NodError::config(format!(
                    "cannot read provider config dir {}: {error}",
                    dir.display()
                ))
            })?
            .flatten()
            .map(|entry| entry.path().join("provider.json"))
            .filter(|path| path.is_file())
            .collect();
        manifests.sort();
        for manifest in manifests {
            descriptors.extend(manifest_descriptors(&manifest)?);
        }
    }
    for descriptor in descriptors {
        if let Some(existing) = registry.get(&descriptor.id) {
            if existing == &descriptor {
                continue;
            }
            return Err(NodError::config(format!(
                "duplicate capability descriptor '{}'",
                descriptor.id
            )));
        }
        registry.register_plugin(descriptor)?;
    }
    Ok(())
}

fn manifest_descriptors(path: &Path) -> Result<Vec<CapabilityDescriptor>, NodError> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path).map_err(|error| {
        NodError::config(format!(
            "cannot read provider manifest {}: {error}",
            path.display()
        ))
    })?;
    let manifest = Manifest::parse(&raw).map_err(|error| {
        NodError::config(format!(
            "invalid provider manifest {}: {error}",
            path.display()
        ))
    })?;
    Ok(manifest.capability_descriptors)
}

fn executable_on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        if !candidate.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&candidate)
                .map(|meta| meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_descriptors_load_from_config_and_provider_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let command = bin.join("provider");
        std::fs::write(&command, "#!/bin/sh\n").unwrap();
        let manifest = serde_json::json!({
            "name": "custom",
            "version": "0.1.0",
            "protocol": 1,
            "ownership": "marker",
            "capability_descriptors": [{
                "id": "provider.run.custom",
                "version": "1",
                "description": "Run the custom provider.",
                "requirements": {}
            }]
        });
        std::fs::write(
            bin.join("provider.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        let config = NodeConfig::parse(&format!(
            "[capabilities]\ndescriptors = [{{ id = \"plugin.echo\", version = \"1\", description = \"Echo plugin capability.\" }}]\n\n[[providers.enabled]]\nname = \"custom\"\ncommand = \"{}\"\n",
            command.display()
        ))
        .unwrap();
        let registry = load_capability_registry(&config).unwrap();
        assert!(registry
            .contains(&nod_domain::capability::NodeCapabilityId::parse("plugin.echo").unwrap()));
        assert!(registry.contains(
            &nod_domain::capability::NodeCapabilityId::parse("provider.run.custom").unwrap()
        ));
    }

    #[test]
    fn detection_reports_arch_and_configured_transports() {
        let mut config = NodeConfig::default();
        config.transport.iroh.enabled = true;
        config.transport.tls_fallback = Some(nod_domain::node_config::TlsFallbackConfig {
            enabled: true,
            endpoint: Some("https://gateway.example.org".to_string()),
            ..Default::default()
        });
        let env = detect_runtime_environment(&config);
        assert_eq!(env.arch, std::env::consts::ARCH);
        assert!(env.transports.contains("uds"));
        assert!(env.transports.contains("iroh"));
        assert!(env.transports.contains("tls"));
        assert!(env.network);
    }

    #[test]
    fn detection_omits_disabled_transports() {
        let env = detect_runtime_environment(&NodeConfig::default());
        assert!(env.transports.contains("uds"));
        assert!(!env.transports.contains("iroh"));
        assert!(!env.transports.contains("tls"));
    }
}
