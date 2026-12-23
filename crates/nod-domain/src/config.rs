//! Typed configuration value objects for the merged configuration hierarchy
//! (ADR-004). These are immutable, dependency-free domain values; tiers are
//! resolved once by the config store and exposed in merged form here.
//!
//! Precedence (fixed per option, higher beats lower):
//!   1. Local `.nod.toml`  (`[hosts.<name>]` > `[fleet]` > `[defaults]`)
//!   2. Flake metadata (materialized on the `HostEntity`)
//!   3. Compiled-in defaults (also on the `HostEntity`)
//!
//! The granular option structs (`BuildConfig`, `RolloutConfig`,
//! `HealthCheckConfig`, `HooksConfig`, `NodConfig`) mirror the `options.nod`
//! surface of the NixOS module exactly, so the same merged values round-trip
//! through `config.nod` (Nix style, camelCase) and `.nod.toml` (snake_case /
//! kebab-case). `rename_all = "camelCase"` reads the Nix spelling; per-field
//! `#[serde(alias = "...")]` accepts the snake_case TOML spelling onto the
//! same field.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::capability::NodeCapabilityId;
use crate::identity::NodeId;

/// Build customisation options (1:1 with `options.nod.build`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildConfig {
    #[serde(alias = "build_host")]
    pub build_host: Option<String>,
    pub substituters: Option<Vec<String>>,
    #[serde(alias = "trusted_public_keys")]
    pub trusted_public_keys: Option<Vec<String>>,
    #[serde(alias = "eval_flags")]
    pub eval_flags: Option<Vec<String>>,
    #[serde(alias = "show_trace")]
    pub show_trace: Option<bool>,
    pub impure: Option<bool>,
}

/// Rollout / activation options (1:1 with `options.nod.rollout`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RolloutConfig {
    pub priority: Option<u32>,
    pub action: Option<String>,
    #[serde(alias = "auto_rollback")]
    pub auto_rollback: Option<bool>,
    pub reboot: Option<bool>,
    #[serde(alias = "magic_rollback")]
    pub magic_rollback: Option<bool>,
    #[serde(alias = "magic_rollback_timeout_secs")]
    pub magic_rollback_timeout_secs: Option<u32>,
    #[serde(alias = "depends_on", default)]
    pub depends_on: Vec<String>,
}

/// systemd unit verification sub-settings (1:1 with `options.nod.healthChecks.systemd`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemdHealthConfig {
    #[serde(alias = "check_running")]
    pub check_running: Option<bool>,
    #[serde(alias = "check_failed_units")]
    pub check_failed_units: Option<bool>,
    /// Whether units in systemd's automatic restart cycle make the host
    /// unhealthy (ADR-029). Defaults to true where it is read.
    pub check_restart_loops: Option<bool>,
    /// Whether the units the activation touched must be running afterwards
    /// (ADR-029). Defaults to true where it is read.
    #[serde(alias = "check_changed_units")]
    pub check_changed_units: Option<bool>,
    #[serde(alias = "required_units")]
    pub required_units: Option<Vec<String>>,
    /// Allowed automatic-restart increases after activation (ADR-029).
    #[serde(alias = "max_restarts")]
    pub max_restarts: Option<u32>,
}

/// One HTTP probe (1:1 with a `options.nod.healthChecks.httpProbes` entry).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpProbeConfig {
    pub url: Option<String>,
    #[serde(alias = "expected_status")]
    pub expected_status: Option<u16>,
    #[serde(alias = "timeout_secs")]
    pub timeout_secs: Option<u32>,
}

/// One custom probe (1:1 with a `options.nod.healthChecks.customProbes` entry).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomProbeConfig {
    pub name: Option<String>,
    pub command: Option<String>,
    #[serde(alias = "timeout_secs")]
    pub timeout_secs: Option<u32>,
}

/// Health-verification options (1:1 with `options.nod.healthChecks`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheckConfig {
    pub enable: Option<bool>,
    #[serde(alias = "timeout_secs")]
    pub timeout_secs: Option<u32>,
    #[serde(alias = "systemd")]
    pub systemd: SystemdHealthConfig,
    #[serde(alias = "tcp_ports")]
    pub tcp_ports: Option<Vec<u16>>,
    #[serde(alias = "http_probes")]
    pub http_probes: Option<Vec<HttpProbeConfig>>,
    #[serde(alias = "custom_probes")]
    pub custom_probes: Option<Vec<CustomProbeConfig>>,
}

/// Switch lifecycle hooks (1:1 with `options.nod.hooks`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HooksConfig {
    #[serde(alias = "pre_switch_hook")]
    pub pre_switch_hook: Option<String>,
    #[serde(alias = "post_switch_hook")]
    pub post_switch_hook: Option<String>,
}

/// Daemon endpoint metadata and declared ownership scope carried by the host
/// `config.nod.daemon` (ADR-050). It tells clients where the host's daemon
/// listens and declares which hosts that daemon is responsible for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEndpointConfig {
    /// Whether the host's daemon participates in fleet inventory queries.
    #[serde(default)]
    pub enable: bool,
    /// Socket the daemon binds and clients connect to.
    #[serde(default = "default_daemon_socket")]
    pub socket: String,
    /// Explicit target names/globs declared for this host's daemon.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Whether every discovered host is declared as the daemon scope.
    #[serde(default)]
    pub all: bool,
    /// Tag filter declared for this host's daemon.
    #[serde(default)]
    pub tag: Option<String>,
    /// Role filter declared for this host's daemon.
    #[serde(default)]
    pub role: Option<String>,
}

impl DaemonEndpointConfig {
    /// The declared ownership scope as the shared runtime value.
    pub fn scope(&self) -> crate::control::ScopeSummary {
        crate::control::ScopeSummary {
            targets: self.targets.clone(),
            all: self.all,
            tag: self.tag.clone(),
            role: self.role.clone(),
        }
    }
}

fn default_daemon_socket() -> String {
    crate::control::DEFAULT_DAEMON_SOCKET.to_string()
}

impl Default for DaemonEndpointConfig {
    fn default() -> Self {
        Self {
            enable: false,
            socket: default_daemon_socket(),
            targets: Vec::new(),
            all: false,
            tag: None,
            role: None,
        }
    }
}

/// The full flake `config.nod` surface (ADR-004 tier 3). Deserializes from
/// Nix-evaluated JSON (camelCase) and `.nod.toml` (snake_case via aliases).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodConfig {
    pub enable: Option<bool>,
    #[serde(alias = "peer_endpoint")]
    pub peer_endpoint: Option<String>,
    #[serde(alias = "node_id")]
    pub node_id: Option<NodeId>,
    #[serde(alias = "expected_capabilities", default)]
    pub expected_capabilities: Vec<NodeCapabilityId>,
    /// Open role labels for the host (metadata/selectors only).
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(alias = "depends_on", default)]
    pub depends_on: Vec<String>,
    pub description: Option<String>,
    pub build: BuildConfig,
    pub rollout: RolloutConfig,
    #[serde(alias = "health_checks")]
    pub health_checks: HealthCheckConfig,
    pub hooks: HooksConfig,
    #[serde(default)]
    pub daemon: DaemonEndpointConfig,
    /// Node runtime configuration when the flake embeds `nod.node`.
    #[serde(default)]
    pub node: Option<crate::node_config::NodeConfig>,
}

impl NodConfig {
    /// Validates the host role labels (open, trimmed, bounded, no controls).
    pub fn validated_roles(&self) -> Result<Vec<String>, crate::errors::NodError> {
        crate::host::validate_role_labels(&self.roles)
    }
}

/// Merged per-host overrides exposed by the config store: TOML `[hosts.<name>]`
/// values over `[fleet]` over `[defaults]`. The granular group overrides
/// (build/rollout/health/hooks) are optional and absent when not set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostOverrides {
    pub peer_endpoint: Option<String>,
    pub node_id: Option<NodeId>,
    pub expected_capabilities: Option<Vec<NodeCapabilityId>>,
    pub description: Option<String>,
    pub roles: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub build: Option<BuildConfig>,
    pub rollout: Option<RolloutConfig>,
    pub health_checks: Option<HealthCheckConfig>,
    pub hooks: Option<HooksConfig>,
}

/// Fleet-wide merged defaults: TOML `[fleet]`/`[defaults]` values (persistent
/// policy). Ships the defaults every host inherits when it has no specific
/// override.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetDefaults {
    /// Optional default flake root from `[defaults].flake` (ADR-004 tier 2),
    /// consulted when no explicit `--flake` is given. Carries the value
    /// as configured; relative values are resolved against the config file's
    /// directory at bootstrap time by the config adapter
    /// (`toml_config::effective_flake`).
    pub flake: Option<PathBuf>,
    /// Optional default governance policy file from `[defaults].policy`.
    #[serde(default)]
    pub policy: Option<PathBuf>,
    pub description: Option<String>,
    pub build: Option<BuildConfig>,
    pub rollout: Option<RolloutConfig>,
    pub health_checks: Option<HealthCheckConfig>,
    pub hooks: Option<HooksConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostEntity;

    /// A complete Nix `config.nod` JSON payload with every granular option
    /// populated, using the camelCase spelling the `NixCliEvaluator` emits.
    const FULL_NOD_PAYLOAD: &str = r#"
    {
      "enable": true,
      "peerEndpoint": "nod-iroh:v1:ticket",
      "nodeId": "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
      "expectedCapabilities": ["exec.build", "exec.activate"],
      "roles": ["server", "edge"],
      "tags": ["prod", "edge"],
      "description": "edge gateway",
      "build": {
        "buildHost": "buildy",
        "substituters": ["https://cache.example.nix"],
        "trustedPublicKeys": ["https://cache.example/nix-cache.pub"],
        "evalFlags": ["--impure"],
        "showTrace": true,
        "impure": true
      },
      "rollout": {
        "priority": 10,
        "action": "switch",
        "autoRollback": false,
        "reboot": true,
        "magicRollback": false,
        "magicRollbackTimeoutSecs": 120
      },
      "healthChecks": {
        "enable": true,
        "timeoutSecs": 60,
        "systemd": {
          "checkRunning": true,
          "checkFailedUnits": false,
          "requiredUnits": ["foo.service", "bar.service"]
        },
        "tcpPorts": [443, 8443],
        "httpProbes": [
          {
            "url": "https://edge.example.org/health",
            "expectedStatus": 200,
            "timeoutSecs": 15
          }
        ],
        "customProbes": [
          {
            "name": "disk-space",
            "command": "df -h /",
            "timeoutSecs": 20
          }
        ]
      },
      "hooks": {
        "preSwitchHook": "echo pre",
        "postSwitchHook": "echo post"
      },
      "daemon": {
        "enable": true,
        "socket": "/run/nod/custom.sock",
        "targets": ["web-*", "db-01"],
        "all": false,
        "tag": "prod",
        "role": "server"
      }
    }"#;

    #[test]
    fn complete_config_nod_payload_deserializes_with_all_fields() {
        let nod = serde_json::from_str::<NodConfig>(FULL_NOD_PAYLOAD).unwrap();
        assert_eq!(nod.enable, Some(true));
        assert_eq!(nod.peer_endpoint, Some("nod-iroh:v1:ticket".to_string()));
        assert_eq!(
            nod.node_id,
            Some(
                NodeId::parse_hex(
                    "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
                )
                .unwrap()
            )
        );
        assert_eq!(
            nod.expected_capabilities
                .iter()
                .map(NodeCapabilityId::as_str)
                .collect::<Vec<_>>(),
            vec!["exec.build", "exec.activate"]
        );
        assert_eq!(nod.roles, vec!["server".to_string(), "edge".to_string()]);
        assert_eq!(nod.tags, vec!["prod".to_string(), "edge".to_string()]);
        assert_eq!(nod.description, Some("edge gateway".to_string()));
        assert_eq!(nod.build.build_host, Some("buildy".to_string()));
        assert_eq!(nod.rollout.priority, Some(10));
        assert_eq!(nod.health_checks.enable, Some(true));
        assert!(nod.daemon.enable);
        assert_eq!(nod.daemon.socket, "/run/nod/custom.sock");
        assert_eq!(
            nod.daemon.scope(),
            crate::control::ScopeSummary {
                targets: vec!["web-*".to_string(), "db-01".to_string()],
                all: false,
                tag: Some("prod".to_string()),
                role: Some("server".to_string()),
            }
        );
    }

    #[test]
    fn daemon_endpoint_defaults_to_disabled_and_the_default_socket() {
        let nod = serde_json::from_str::<NodConfig>(
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{}}"#,
        )
        .unwrap();
        assert!(!nod.daemon.enable);
        assert_eq!(nod.daemon.socket, "/run/nod/daemon.sock");
        assert!(nod.expected_capabilities.is_empty());
        assert_eq!(NodConfig::default().daemon, DaemonEndpointConfig::default());
    }

    #[test]
    fn legacy_host_role_and_ssh_fields_are_rejected() {
        for legacy in [
            r#"{"role":"server"}"#,
            r#"{"ssh":{"user":"root"}}"#,
            r#"{"targetHost":"10.0.0.8"}"#,
        ] {
            assert!(
                serde_json::from_str::<NodConfig>(legacy).is_err(),
                "legacy payload must be rejected: {legacy}"
            );
        }
    }

    #[test]
    fn host_overrides_round_trip_with_node_peer_fields() {
        let overrides = HostOverrides {
            peer_endpoint: Some("nod-iroh:v1:ticket".to_string()),
            node_id: Some(
                NodeId::parse_hex(
                    "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
                )
                .unwrap(),
            ),
            expected_capabilities: Some(vec![NodeCapabilityId::parse("exec.build").unwrap()]),
            description: Some("edge gateway".to_string()),
            roles: Some(vec!["server".to_string(), "gpu-builder".to_string()]),
            tags: Some(vec!["prod".to_string()]),
            build: None,
            rollout: None,
            health_checks: None,
            hooks: None,
        };
        let json = serde_json::to_string(&overrides).unwrap();
        let back: HostOverrides = serde_json::from_str(&json).unwrap();
        assert_eq!(back, overrides);
    }

    #[test]
    fn complete_nod_payload_materializes_onto_the_host_entity() {
        let nod = serde_json::from_str::<NodConfig>(FULL_NOD_PAYLOAD).unwrap();
        let mut entity = HostEntity::new("edge", "nod-iroh:v1:ticket", false);
        entity.nod_config = nod;
        assert_eq!(entity.nod_config.enable, Some(true));
        assert_eq!(entity.nod_config.rollout.action, Some("switch".to_string()));
        assert!(entity.nod_config.expected_capabilities.len() == 2);
    }
}
