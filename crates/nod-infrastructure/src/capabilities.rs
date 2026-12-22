//! Local capability precondition detection for the node runtime.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use nod_domain::capability::CapabilityEnvironment;
use nod_domain::node_config::NodeConfig;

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

    CapabilityEnvironment {
        nix,
        systemd,
        root,
        network: true,
        arch,
        provider_binaries,
        provider_versions,
        transports,
        policy_allowed: None,
    }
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
