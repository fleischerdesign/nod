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
//! through `config.nod` (Nix style, camelCase). `rename_all = "camelCase"`
//! reads the Nix spelling; `.nod.toml` is parsed by its own snake_case adapter
//! (`TomlConfigStore`) so no field aliases are accepted on `NodConfig`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::capability::NodeCapabilityId;
use crate::identity::NodeId;

/// How often a host is expected to be reachable for fleet verification
/// (ADR-090).
///
/// This is declared per host in the profile (`options.nod.availability` or a
/// `.nod.toml` host override), never encoded in free-form roles or tags. It
/// decides whether absence is excused during fleet verification; an observed
/// defect is never excused for either value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum HostAvailability {
    /// Always-reachable server: offline, missing, stale or unhealthy blocks
    /// verification.
    #[default]
    AlwaysOn,
    /// Laptop/desktop that sleeps: absence (offline or no memory) is pending
    /// and non-blocking, while a present host must have a fresh `Healthy`
    /// verdict and a misconfigured host is an observed defect that blocks.
    Intermittent,
}

impl HostAvailability {
    /// Stable kebab-case label used in config, status and details.
    pub fn as_str(self) -> &'static str {
        match self {
            HostAvailability::AlwaysOn => "always-on",
            HostAvailability::Intermittent => "intermittent",
        }
    }
}

/// Build customisation options (1:1 with `options.nod.build`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildConfig {
    pub build_host: Option<String>,
    pub substituters: Option<Vec<String>>,
    pub trusted_public_keys: Option<Vec<String>>,
    pub eval_flags: Option<Vec<String>>,
    pub show_trace: Option<bool>,
    pub impure: Option<bool>,
}

/// Rollout / activation options (1:1 with `options.nod.rollout`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RolloutConfig {
    pub priority: Option<u32>,
    pub action: Option<String>,
    pub auto_rollback: Option<bool>,
    pub reboot: Option<bool>,
    pub magic_rollback: Option<bool>,
    pub magic_rollback_timeout_secs: Option<u32>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// systemd unit verification sub-settings (1:1 with `options.nod.healthChecks.systemd`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemdHealthConfig {
    pub check_running: Option<bool>,
    pub check_failed_units: Option<bool>,
    /// Whether units in systemd's automatic restart cycle make the host
    /// unhealthy (ADR-029). Defaults to true where it is read.
    pub check_restart_loops: Option<bool>,
    /// Whether the units the activation touched must be running afterwards
    /// (ADR-029). Defaults to true where it is read.
    pub check_changed_units: Option<bool>,
    pub required_units: Option<Vec<String>>,
    /// Allowed automatic-restart increases after activation (ADR-029).
    pub max_restarts: Option<u32>,
}

/// One HTTP probe (1:1 with a `options.nod.healthChecks.httpProbes` entry).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpProbeConfig {
    pub url: Option<String>,
    pub expected_status: Option<u16>,
    pub timeout_secs: Option<u32>,
}

/// One custom probe (1:1 with a `options.nod.healthChecks.customProbes` entry).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomProbeConfig {
    pub name: Option<String>,
    pub command: Option<String>,
    pub timeout_secs: Option<u32>,
}

/// Health-verification options (1:1 with `options.nod.healthChecks`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCheckConfig {
    pub enable: Option<bool>,
    pub timeout_secs: Option<u32>,
    /// Settle window in seconds; 0 keeps the immediate post-switch verdict
    /// (ADR-098).
    #[serde(default)]
    pub settle_secs: Option<u32>,
    pub systemd: SystemdHealthConfig,
    pub tcp_ports: Option<Vec<u16>>,
    pub http_probes: Option<Vec<HttpProbeConfig>>,
    pub custom_probes: Option<Vec<CustomProbeConfig>>,
    /// Internal problem-label → setting map used for readable health findings
    /// (ADR-098). Filled by profile modules, not by `.nod.toml`.
    #[serde(default)]
    pub origins: BTreeMap<String, String>,
}

/// Switch lifecycle hooks (1:1 with `options.nod.hooks`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HooksConfig {
    pub pre_switch_hook: Option<String>,
    pub post_switch_hook: Option<String>,
}

/// Daemon endpoint metadata carried by the host `config.nod.daemon`
/// (ADR-050). GitOps worker scopes live under `nod.node.gitops`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEndpointConfig {
    /// Whether the host's runtime daemon participates in fleet inventory queries.
    #[serde(default)]
    pub enable: bool,
    /// Socket the daemon binds and clients connect to.
    #[serde(default = "default_daemon_socket")]
    pub socket: String,
}

fn default_daemon_socket() -> String {
    crate::control::DEFAULT_DAEMON_SOCKET.to_string()
}

impl Default for DaemonEndpointConfig {
    fn default() -> Self {
        Self {
            enable: false,
            socket: default_daemon_socket(),
        }
    }
}

/// How the installer treats a target disk that already contains data
/// (`options.nod.deviceImage.install.overwrite`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceImageOverwrite {
    /// Only install to empty disks and same-image partial installs.
    #[default]
    EmptyOnly,
    /// Allow a non-empty disk when the installation is explicitly confirmed.
    Allow,
}

impl DeviceImageOverwrite {
    /// Stable kebab-case label used in config and manifests.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceImageOverwrite::EmptyOnly => "empty-only",
            DeviceImageOverwrite::Allow => "allow",
        }
    }
}

/// Action after the installer completes (`options.nod.deviceImage.install.afterInstall`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceImageAfterInstall {
    /// Reboot the device after installation.
    #[default]
    Reboot,
    /// Power off the device after installation.
    Poweroff,
}

impl DeviceImageAfterInstall {
    /// Stable kebab-case label used in config and manifests.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceImageAfterInstall::Reboot => "reboot",
            DeviceImageAfterInstall::Poweroff => "poweroff",
        }
    }
}

/// Installation behaviour of a self-installing device image
/// (1:1 with `options.nod.deviceImage.install`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceImageInstallConfig {
    #[serde(default)]
    pub target_device: Option<String>,
    #[serde(default)]
    pub unattended: bool,
    #[serde(default)]
    pub overwrite: DeviceImageOverwrite,
    #[serde(default)]
    pub after_install: DeviceImageAfterInstall,
    #[serde(default, rename = "minDiskSizeMiB")]
    pub min_disk_size_mib: Option<u32>,
}

/// Disk layout of a self-installing device image
/// (1:1 with `options.nod.deviceImage.layout`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceImageLayoutConfig {
    #[serde(default = "default_device_image_esp_size_mib", rename = "espSizeMiB")]
    pub esp_size_mib: u32,
    #[serde(default = "default_device_image_esp_label")]
    pub esp_label: String,
    #[serde(default = "default_device_image_root_label")]
    pub root_label: String,
}

fn default_device_image_esp_size_mib() -> u32 {
    512
}

fn default_device_image_esp_label() -> String {
    "NOD-ESP".to_string()
}

fn default_device_image_root_label() -> String {
    "nod-root".to_string()
}

impl Default for DeviceImageLayoutConfig {
    fn default() -> Self {
        Self {
            esp_size_mib: default_device_image_esp_size_mib(),
            esp_label: default_device_image_esp_label(),
            root_label: default_device_image_root_label(),
        }
    }
}

/// Self-installing device image options (1:1 with `options.nod.deviceImage`).
///
/// Plain data only: the image contains public material, never private keys or
/// tokens (ADR-096).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceImageConfig {
    #[serde(default)]
    pub enable: bool,
    #[serde(default)]
    pub base_name: Option<String>,
    #[serde(default)]
    pub install: DeviceImageInstallConfig,
    #[serde(default)]
    pub layout: DeviceImageLayoutConfig,
}

/// Container network mode (`options.nod.deviceProfile.containers.<name>.network`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DeviceProfileNetwork {
    /// Podman's default bridge network; published ports are allowed.
    #[default]
    Bridge,
    /// Share the host network namespace; no published ports.
    Host,
    /// No network namespace; no published ports.
    None,
}

impl DeviceProfileNetwork {
    /// Stable lowercase label used in config.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceProfileNetwork::Bridge => "bridge",
            DeviceProfileNetwork::Host => "host",
            DeviceProfileNetwork::None => "none",
        }
    }
}

/// Container restart policy
/// (`options.nod.deviceProfile.containers.<name>.restart`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceProfileRestart {
    /// Restart always without giving up retrying.
    #[default]
    Always,
    /// Restart on failure without giving up retrying.
    OnFailure,
    /// Never restart and disable backoff.
    Never,
}

impl DeviceProfileRestart {
    /// Stable kebab-case label used in config.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceProfileRestart::Always => "always",
            DeviceProfileRestart::OnFailure => "on-failure",
            DeviceProfileRestart::Never => "never",
        }
    }
}

/// Published container port protocol
/// (`options.nod.deviceProfile.containers.<name>.ports[].protocol`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DeviceProfilePortProtocol {
    /// TCP (default).
    #[default]
    Tcp,
    /// UDP.
    Udp,
}

impl DeviceProfilePortProtocol {
    /// Stable lowercase label used in config.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceProfilePortProtocol::Tcp => "tcp",
            DeviceProfilePortProtocol::Udp => "udp",
        }
    }
}

/// Image reference and delivery mode
/// (1:1 with `options.nod.deviceProfile.image`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileImageConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub archive: Option<String>,
}

/// Optional registry login for pulled images
/// (1:1 with `options.nod.deviceProfile.registryAuth`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileRegistryAuthConfig {
    #[serde(default)]
    pub registry: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password_file: String,
}

/// One published port
/// (1:1 with a `options.nod.deviceProfile.containers.<name>.ports` entry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfilePortConfig {
    #[serde(default)]
    pub container: u16,
    #[serde(default)]
    pub host: Option<u16>,
    #[serde(default)]
    pub protocol: DeviceProfilePortProtocol,
    #[serde(default = "default_device_profile_port_address")]
    pub address: String,
}

fn default_device_profile_port_address() -> String {
    "127.0.0.1".to_string()
}

impl Default for DeviceProfilePortConfig {
    fn default() -> Self {
        Self {
            container: 0,
            host: None,
            protocol: DeviceProfilePortProtocol::Tcp,
            address: default_device_profile_port_address(),
        }
    }
}

/// One named persistent volume
/// (1:1 with a `options.nod.deviceProfile.containers.<name>.volumes` entry).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileVolumeConfig {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub read_only: bool,
}

/// Numeric container user
/// (1:1 with `options.nod.deviceProfile.containers.<name>.user`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileUserConfig {
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
}

/// Resource limits for a profile container
/// (1:1 with `options.nod.deviceProfile.containers.<name>.resources`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileResourcesConfig {
    #[serde(default, rename = "memoryMiB")]
    pub memory_mib: Option<u32>,
}

/// Optional HTTP readiness probe for a profile container
/// (1:1 with `options.nod.deviceProfile.containers.<name>.health.http`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileHealthHttpConfig {
    #[serde(default = "default_device_profile_health_http_path")]
    pub path: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default = "default_device_profile_health_expected_status")]
    pub expected_status: u16,
}

fn default_device_profile_health_http_path() -> String {
    "/".to_string()
}

fn default_device_profile_health_expected_status() -> u16 {
    200
}

impl Default for DeviceProfileHealthHttpConfig {
    fn default() -> Self {
        Self {
            path: default_device_profile_health_http_path(),
            port: None,
            expected_status: default_device_profile_health_expected_status(),
        }
    }
}

/// Container health mapping (1:1 with
/// `options.nod.deviceProfile.containers.<name>.health`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileHealthConfig {
    #[serde(default = "default_device_profile_health_enable")]
    pub enable: bool,
    #[serde(default)]
    pub http: Option<DeviceProfileHealthHttpConfig>,
    #[serde(default)]
    pub tcp_port: Option<u16>,
    #[serde(default = "default_device_profile_health_startup_secs")]
    pub startup_secs: u32,
    #[serde(default = "default_device_profile_health_start_timeout_secs")]
    pub start_timeout_secs: u32,
}

fn default_device_profile_health_enable() -> bool {
    true
}

fn default_device_profile_health_startup_secs() -> u32 {
    30
}

fn default_device_profile_health_start_timeout_secs() -> u32 {
    300
}

impl Default for DeviceProfileHealthConfig {
    fn default() -> Self {
        Self {
            enable: default_device_profile_health_enable(),
            http: None,
            tcp_port: None,
            startup_secs: default_device_profile_health_startup_secs(),
            start_timeout_secs: default_device_profile_health_start_timeout_secs(),
        }
    }
}

/// One profile container
/// (1:1 with `options.nod.deviceProfile.containers.<name>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileContainerConfig {
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub ports: Vec<DeviceProfilePortConfig>,
    #[serde(default)]
    pub volumes: BTreeMap<String, DeviceProfileVolumeConfig>,
    #[serde(default)]
    pub user: Option<DeviceProfileUserConfig>,
    #[serde(default)]
    pub network: DeviceProfileNetwork,
    #[serde(default)]
    pub restart: DeviceProfileRestart,
    #[serde(default)]
    pub resources: DeviceProfileResourcesConfig,
    #[serde(default)]
    pub health: DeviceProfileHealthConfig,
}

/// Device profile options (1:1 with `options.nod.deviceProfile`).
///
/// Plain data mirror for host discovery and configuration. NixOS module
/// assertions remain the validation authority; this mirror rejects unknown
/// fields and invalid enum spellings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceProfileConfig {
    #[serde(default)]
    pub enable: bool,
    #[serde(default)]
    pub image: DeviceProfileImageConfig,
    #[serde(default)]
    pub registry_auth: Option<DeviceProfileRegistryAuthConfig>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub environment_files: Vec<String>,
    #[serde(default)]
    pub containers: BTreeMap<String, DeviceProfileContainerConfig>,
    #[serde(default = "default_device_profile_state_dir")]
    pub state_dir: String,
}

fn default_device_profile_state_dir() -> String {
    "/var/lib/nod-profile".to_string()
}

impl Default for DeviceProfileConfig {
    fn default() -> Self {
        Self {
            enable: false,
            image: DeviceProfileImageConfig::default(),
            registry_auth: None,
            environment: BTreeMap::new(),
            environment_files: Vec::new(),
            containers: BTreeMap::new(),
            state_dir: default_device_profile_state_dir(),
        }
    }
}

/// The full flake `config.nod` surface (ADR-004 tier 3). Deserializes from
/// Nix-evaluated JSON (camelCase).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodConfig {
    pub enable: Option<bool>,
    pub peer_endpoint: Option<String>,
    pub node_id: Option<NodeId>,
    #[serde(default)]
    pub expected_capabilities: Vec<NodeCapabilityId>,
    /// Open role labels for the host (metadata/selectors only).
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Fleet verification availability (default `always-on`).
    #[serde(default)]
    pub availability: HostAvailability,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub description: Option<String>,
    pub build: BuildConfig,
    pub rollout: RolloutConfig,
    pub health_checks: HealthCheckConfig,
    pub hooks: HooksConfig,
    #[serde(default)]
    pub daemon: DaemonEndpointConfig,
    /// Self-installing device image options (off by default).
    #[serde(default)]
    pub device_image: DeviceImageConfig,
    /// Device profile container options (off by default).
    #[serde(default)]
    pub device_profile: DeviceProfileConfig,
    /// Loader marker options exposed by the vendored intent loader (off by
    /// default when no loader is wired). Strict mirror so discovery accepts
    /// loader-bearing hosts without breaking on unknown fields (CFG-3 A1).
    #[serde(default)]
    pub intents: IntentsConfig,
    /// Node runtime configuration when the flake embeds `nod.node`.
    #[serde(
        default,
        deserialize_with = "crate::node_config::deserialize_nix_node_config"
    )]
    pub node: Option<crate::node_config::NodeConfig>,
}

impl NodConfig {
    /// Validates the host role labels (open, trimmed, bounded, no controls).
    pub fn validated_roles(&self) -> Result<Vec<String>, crate::errors::NodError> {
        crate::host::validate_role_labels(&self.roles)
    }
}

/// `options.nod.intents` marker mirror exposed by the vendored intent loader
/// (loader v1, CFG-3 A1). Strict camelCase; unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IntentsConfig {
    /// Whether this loader instance applies intents (default true).
    #[serde(default = "default_intents_enable")]
    pub enable: bool,
    /// Sorted applied intent ids for this system (`[]` when disabled).
    #[serde(default)]
    pub applied: Vec<String>,
    /// Loader version marker (`"1"` for loader v1).
    #[serde(default = "default_intents_loader_version")]
    pub loader_version: String,
    /// Static system name this loader instance was anchored for.
    pub system: String,
}

fn default_intents_enable() -> bool {
    true
}

fn default_intents_loader_version() -> String {
    "1".to_string()
}

impl Default for IntentsConfig {
    fn default() -> Self {
        Self {
            enable: false,
            applied: Vec::new(),
            loader_version: default_intents_loader_version(),
            system: String::new(),
        }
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
    /// Optional per-host availability override from `[hosts.<name>]`.
    #[serde(default)]
    pub availability: Option<HostAvailability>,
    pub build: Option<BuildConfig>,
    pub rollout: Option<RolloutConfig>,
    pub health_checks: Option<HealthCheckConfig>,
    pub hooks: Option<HooksConfig>,
}

/// Fleet-wide merged defaults: TOML `[fleet]`/`[defaults]` values (persistent
/// policy). Ships the defaults every host inherits when it has no specific
/// override.
///
/// `availability` is intentionally not a fleet default (like `roles` and
/// `tags`): whether a machine is an always-on server or an intermittent
/// laptop is a per-host declaration (ADR-090).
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
      "availability": "intermittent",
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
        "socket": "/run/nod/custom.sock"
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
        assert_eq!(nod.availability, HostAvailability::Intermittent);
        assert_eq!(nod.description, Some("edge gateway".to_string()));
        assert_eq!(nod.build.build_host, Some("buildy".to_string()));
        assert_eq!(nod.rollout.priority, Some(10));
        assert_eq!(nod.health_checks.enable, Some(true));
        assert!(nod.daemon.enable);
        assert_eq!(nod.daemon.socket, "/run/nod/custom.sock");
        assert!(nod.node.is_none());
    }

    #[test]
    fn daemon_endpoint_defaults_to_disabled_and_the_default_socket() {
        let nod = serde_json::from_str::<NodConfig>(
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{}}"#,
        )
        .unwrap();
        assert!(!nod.daemon.enable);
        assert_eq!(nod.daemon.socket, "/run/nod/daemon.sock");
        assert_eq!(nod.availability, HostAvailability::AlwaysOn);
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
            availability: Some(HostAvailability::Intermittent),
            build: None,
            rollout: None,
            health_checks: None,
            hooks: None,
        };
        let json = serde_json::to_string(&overrides).unwrap();
        let back: HostOverrides = serde_json::from_str(&json).unwrap();
        assert_eq!(back, overrides);
        assert_eq!(back.availability, Some(HostAvailability::Intermittent));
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

    #[test]
    fn nix_module_node_json_parses_standalone_port_range_camel_case() {
        let nod = serde_json::from_str::<NodConfig>(
            r#"{
              "build": {},
              "rollout": {},
              "healthChecks": {"systemd": {}},
              "hooks": {},
              "node": {
                "transport": {
                  "iroh": {
                    "enabled": true,
                    "port": 4100,
                    "standalonePortRange": {"start": 4101, "end": 4109}
                  }
                }
              }
            }"#,
        )
        .unwrap();
        let node = nod.node.expect("node config");
        assert_eq!(
            node.transport.iroh.standalone_port_range,
            Some(crate::node_config::PortRange {
                start: 4101,
                end: 4109
            })
        );
        assert!(serde_json::from_str::<NodConfig>(
            r#"{
              "build": {},
              "rollout": {},
              "healthChecks": {"systemd": {}},
              "hooks": {},
              "node": {
                "transport": {
                  "iroh": {
                    "standalonePortRange": {"start": 4100, "end": 4116}
                  }
                }
              }
            }"#
        )
        .is_ok());
        // Invalid ranges are rejected during config validation, not silently
        // accepted at the Nix JSON boundary.
        let invalid = serde_json::from_str::<NodConfig>(
            r#"{
              "build": {},
              "rollout": {},
              "healthChecks": {"systemd": {}},
              "hooks": {},
              "node": {
                "transport": {
                  "iroh": {
                    "port": 4104,
                    "standalonePortRange": {"start": 4101, "end": 4109}
                  }
                }
              }
            }"#,
        )
        .unwrap();
        assert!(invalid.node.unwrap().validate().is_err());
    }

    #[test]
    fn nix_module_node_json_normalizes_camel_case_and_null_build() {
        let nod = serde_json::from_str::<NodConfig>(
            r#"{
              "enable": true,
              "peerEndpoint": "host",
              "roles": ["server"],
              "tags": [],
              "build": {},
              "rollout": {"dependsOn": []},
              "healthChecks": {"systemd": {}},
              "hooks": {},
              "daemon": {"enable": true, "socket": "/run/nod/daemon.sock"},
              "node": {
                "labels": {"rackName": "A"},
                "identity": {"keyPath": "/var/lib/nod/private/node.key", "nodeId": null},
                "peers": {
                  "edgePeer": {
                    "nodeId": "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
                    "expectedCapabilities": ["exec.build"]
                  }
                },
                "artifacts": {"enabled": true, "cacheDir": null, "maxParallelPulls": 4},
                "build": null,
                "gitops": {"targets": ["web-01"]}
              }
            }"#,
        )
        .unwrap();
        let node = nod.node.expect("node config");
        assert_eq!(node.build, crate::build::config::BuildConfig::default());
        assert_eq!(node.artifacts.max_parallel_pulls, 4);
        assert_eq!(node.labels.get("rackName").map(String::as_str), Some("A"));
        assert!(node.peers.contains_key("edgePeer"));
        assert_eq!(
            node.peers["edgePeer"].expected_capabilities[0].as_str(),
            "exec.build"
        );
        assert_eq!(node.gitops.unwrap().targets, vec!["web-01".to_string()]);

        let null_node = serde_json::from_str::<NodConfig>(
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"node":null}"#,
        )
        .unwrap();
        assert!(null_node.node.is_none());
    }

    #[test]
    fn device_image_config_mirrors_nix_camel_case_payload() {
        let payload = r#"{
          "build": {},
          "rollout": {},
          "healthChecks": {"systemd": {}},
          "hooks": {},
          "deviceImage": {
            "enable": true,
            "baseName": "nod-device",
            "install": {
              "targetDevice": "/dev/vdb",
              "unattended": true,
              "overwrite": "allow",
              "afterInstall": "poweroff",
              "minDiskSizeMiB": 8192
            },
            "layout": {
              "espSizeMiB": 256,
              "espLabel": "DEV-ESP",
              "rootLabel": "dev-root"
            }
          }
        }"#;
        let nod = serde_json::from_str::<NodConfig>(payload).unwrap();
        assert!(nod.device_image.enable);
        assert_eq!(nod.device_image.base_name.as_deref(), Some("nod-device"));
        assert_eq!(
            nod.device_image.install.target_device.as_deref(),
            Some("/dev/vdb")
        );
        assert!(nod.device_image.install.unattended);
        assert_eq!(
            nod.device_image.install.overwrite,
            DeviceImageOverwrite::Allow
        );
        assert_eq!(
            nod.device_image.install.after_install,
            DeviceImageAfterInstall::Poweroff
        );
        assert_eq!(nod.device_image.install.min_disk_size_mib, Some(8192));
        assert_eq!(nod.device_image.layout.esp_size_mib, 256);
        assert_eq!(nod.device_image.layout.esp_label, "DEV-ESP");
        assert_eq!(nod.device_image.layout.root_label, "dev-root");

        let encoded = serde_json::to_value(&nod.device_image).unwrap();
        assert_eq!(encoded["install"]["targetDevice"], "/dev/vdb");
        assert_eq!(encoded["install"]["overwrite"], "allow");
        assert_eq!(encoded["install"]["afterInstall"], "poweroff");
        assert_eq!(encoded["install"]["minDiskSizeMiB"], 8192);
        assert_eq!(encoded["layout"]["espSizeMiB"], 256);
        assert_eq!(encoded["layout"]["espLabel"], "DEV-ESP");
        assert_eq!(encoded["layout"]["rootLabel"], "dev-root");
        let round_trip: DeviceImageConfig = serde_json::from_value(encoded).unwrap();
        assert_eq!(round_trip, nod.device_image);
    }

    #[test]
    fn device_image_config_defaults_and_absent_payload_are_disabled() {
        let nod = serde_json::from_str::<NodConfig>(
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{}}"#,
        )
        .unwrap();
        assert_eq!(nod.device_image, DeviceImageConfig::default());
        assert!(!nod.device_image.enable);
        assert!(nod.device_image.base_name.is_none());
        assert!(!nod.device_image.install.unattended);
        assert_eq!(
            nod.device_image.install.overwrite,
            DeviceImageOverwrite::EmptyOnly
        );
        assert_eq!(
            nod.device_image.install.after_install,
            DeviceImageAfterInstall::Reboot
        );
        assert_eq!(nod.device_image.layout.esp_size_mib, 512);
        assert_eq!(nod.device_image.layout.esp_label, "NOD-ESP");
        assert_eq!(nod.device_image.layout.root_label, "nod-root");

        // Nix serializes every option with its defaults; an empty nested
        // object must also resolve to the same defaults.
        let explicit_empty = serde_json::from_str::<NodConfig>(
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"deviceImage":{}}"#,
        )
        .unwrap();
        assert_eq!(explicit_empty.device_image, DeviceImageConfig::default());
        assert_eq!(DeviceImageOverwrite::EmptyOnly.as_str(), "empty-only");
        assert_eq!(DeviceImageOverwrite::Allow.as_str(), "allow");
        assert_eq!(DeviceImageAfterInstall::Reboot.as_str(), "reboot");
        assert_eq!(DeviceImageAfterInstall::Poweroff.as_str(), "poweroff");
    }

    #[test]
    fn device_image_config_rejects_unknown_fields_and_values() {
        for payload in [
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"deviceImage":{"enable":true,"unknown":1}}"#,
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"deviceImage":{"install":{"bogus":true}}}"#,
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"deviceImage":{"layout":{"extra":"x"}}}"#,
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"deviceImage":{"install":{"overwrite":"always"}}}"#,
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"deviceImage":{"install":{"afterInstall":"halt"}}}"#,
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"deviceImage":{"install":{"minDiskSizeMiB":-1}}}"#,
        ] {
            assert!(
                serde_json::from_str::<NodConfig>(payload).is_err(),
                "invalid deviceImage payload must be rejected: {payload}"
            );
        }
    }

    const DEVICE_PROFILE_FIXTURE: &str =
        include_str!("../../../tests/fixtures/device-profile.nod.json");

    #[test]
    fn nod_config_accepts_loader_intents_marker_with_build() {
        let nod = serde_json::from_str::<NodConfig>(
            r#"{
              "build": {},
              "rollout": {},
              "healthChecks": {"systemd": {}},
              "hooks": {},
              "intents": {
                "enable": true,
                "applied": ["set-a-01234567", "add-b-89abcdef"],
                "loaderVersion": "1",
                "system": "device"
              }
            }"#,
        )
        .unwrap();
        assert!(nod.intents.enable);
        assert_eq!(nod.intents.applied.len(), 2);
        assert_eq!(nod.intents.loader_version, "1");
        assert_eq!(nod.intents.system, "device");
    }

    #[test]
    fn nod_config_with_intents_without_build_is_rejected_so_projection_guards_it() {
        // The loader alone contributes `config.nod.intents`, without the nod
        // module's `build`/`rollout`/etc. surfaces. Discovery must project
        // `null` in that case (A1); parsing the bare marker still fails
        // strict NodConfig validation instead of producing a partial config.
        assert!(serde_json::from_str::<NodConfig>(
            r#"{"intents":{"enable":true,"applied":[],"loaderVersion":"1","system":"device"}}"#
        )
        .is_err());
        assert!(serde_json::from_str::<NodConfig>(
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{},"intents":{"enable":true,"applied":[],"loaderVersion":"1","system":"device","unknown":1}}"#
        )
        .is_err());
    }

    #[test]
    fn device_profile_fixture_round_trips_through_nod_config() {
        let profile: DeviceProfileConfig =
            serde_json::from_str(DEVICE_PROFILE_FIXTURE).expect("fixture deserializes");
        assert!(profile.enable);
        assert_eq!(profile.image.name, "registry:5000/fixture/app");
        assert_eq!(profile.image.tag.as_deref(), Some("v1"));
        assert_eq!(
            profile.image.digest.as_deref(),
            Some("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert!(profile.image.archive.is_none());
        let auth = profile.registry_auth.as_ref().expect("registry auth");
        assert_eq!(auth.registry, "registry:5000");
        assert_eq!(auth.username, "fixture");
        assert_eq!(auth.password_file, "/run/secrets/registry-password");
        assert_eq!(
            profile.environment.get("APP_MODE").map(String::as_str),
            Some("production")
        );
        assert_eq!(profile.environment_files, vec!["/run/secrets/app.env"]);
        assert_eq!(profile.state_dir, "/var/lib/nod-profile");

        let app = profile.containers.get("app").expect("app container");
        assert_eq!(
            app.command,
            Some(vec!["--listen".to_string(), "8080".to_string()])
        );
        assert_eq!(app.entrypoint.as_deref(), Some("/app/run.sh"));
        assert_eq!(app.network, DeviceProfileNetwork::Bridge);
        assert_eq!(app.restart, DeviceProfileRestart::OnFailure);
        assert_eq!(
            app.user.as_ref().map(|u| (u.uid, u.gid)),
            Some((1000, 1000))
        );
        assert_eq!(app.resources.memory_mib, Some(64));
        assert!(app.health.enable);
        let http = app.health.http.as_ref().expect("health.http");
        assert_eq!(http.path, "/health");
        assert_eq!(http.port, None);
        assert_eq!(http.expected_status, 200);
        assert_eq!(app.health.tcp_port, Some(8080));
        assert_eq!(app.health.startup_secs, 20);
        assert_eq!(app.health.start_timeout_secs, 240);
        assert_eq!(app.ports.len(), 2);
        assert_eq!(app.ports[0].container, 8080);
        assert_eq!(app.ports[0].host, None);
        assert_eq!(app.ports[0].protocol, DeviceProfilePortProtocol::Tcp);
        assert_eq!(app.ports[0].address, "127.0.0.1");
        assert_eq!(app.ports[1].container, 9090);
        assert_eq!(app.ports[1].host, Some(9091));
        assert_eq!(app.ports[1].protocol, DeviceProfilePortProtocol::Udp);
        assert_eq!(app.ports[1].address, "0.0.0.0");
        assert_eq!(
            app.volumes
                .get("cache")
                .map(|v| (v.path.as_str(), v.read_only)),
            Some(("/cache", true))
        );
        assert_eq!(
            app.volumes
                .get("data")
                .map(|v| (v.path.as_str(), v.read_only)),
            Some(("/data", false))
        );

        let encoded = serde_json::to_value(&profile).unwrap();
        let expected: serde_json::Value = serde_json::from_str(DEVICE_PROFILE_FIXTURE).unwrap();
        assert_eq!(encoded, expected);
        let round_trip: DeviceProfileConfig = serde_json::from_value(encoded).unwrap();
        assert_eq!(round_trip, profile);

        let wrapped = format!(
            r#"{{"build":{{}},"rollout":{{}},"healthChecks":{{"systemd":{{}}}},"hooks":{{}},"deviceProfile":{DEVICE_PROFILE_FIXTURE}}}"#
        );
        let nod: NodConfig = serde_json::from_str(&wrapped).unwrap();
        assert_eq!(nod.device_profile, profile);
        assert_eq!(serde_json::to_value(&nod.device_profile).unwrap(), expected);
    }

    #[test]
    fn device_profile_config_defaults_for_missing_fields() {
        let nod = serde_json::from_str::<NodConfig>(
            r#"{"build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{}}"#,
        )
        .unwrap();
        assert_eq!(nod.device_profile, DeviceProfileConfig::default());
        assert_eq!(
            nod.device_profile,
            serde_json::from_str::<DeviceProfileConfig>("{}").unwrap()
        );
        assert!(!nod.device_profile.enable);
        assert_eq!(nod.device_profile.state_dir, "/var/lib/nod-profile");
        assert!(nod.device_profile.registry_auth.is_none());
        assert!(nod.device_profile.environment.is_empty());
        assert!(nod.device_profile.environment_files.is_empty());
        assert!(nod.device_profile.containers.is_empty());

        let partial = serde_json::from_str::<DeviceProfileConfig>(
            r#"{
              "enable": true,
              "image": {"name": "registry:5000/fixture/app"},
              "containers": {
                "app": {
                  "ports": [{"container": 8080}]
                }
              }
            }"#,
        )
        .unwrap();
        assert_eq!(partial.state_dir, "/var/lib/nod-profile");
        assert!(partial.image.tag.is_none());
        assert!(partial.image.digest.is_none());
        assert!(partial.image.archive.is_none());
        let app = partial.containers.get("app").unwrap();
        assert_eq!(app.command, None);
        assert_eq!(app.entrypoint, None);
        assert_eq!(app.user, None);
        assert_eq!(app.network, DeviceProfileNetwork::Bridge);
        assert_eq!(app.restart, DeviceProfileRestart::Always);
        assert_eq!(app.resources.memory_mib, None);
        assert_eq!(app.health, DeviceProfileHealthConfig::default());
        assert!(app.health.enable);
        assert!(app.health.http.is_none());
        assert_eq!(app.health.tcp_port, None);
        assert_eq!(app.health.startup_secs, 30);
        assert_eq!(app.health.start_timeout_secs, 300);
        assert!(app.volumes.is_empty());
        let port = &app.ports[0];
        assert_eq!(port.container, 8080);
        assert_eq!(port.host, None);
        assert_eq!(port.protocol, DeviceProfilePortProtocol::Tcp);
        assert_eq!(port.address, "127.0.0.1");

        assert_eq!(DeviceProfileNetwork::Bridge.as_str(), "bridge");
        assert_eq!(DeviceProfileNetwork::Host.as_str(), "host");
        assert_eq!(DeviceProfileNetwork::None.as_str(), "none");
        assert_eq!(DeviceProfileRestart::Always.as_str(), "always");
        assert_eq!(DeviceProfileRestart::OnFailure.as_str(), "on-failure");
        assert_eq!(DeviceProfileRestart::Never.as_str(), "never");
        assert_eq!(DeviceProfilePortProtocol::Tcp.as_str(), "tcp");
        assert_eq!(DeviceProfilePortProtocol::Udp.as_str(), "udp");
    }

    #[test]
    fn device_profile_config_rejects_unknown_fields_and_bad_enums() {
        let base = r#""build":{},"rollout":{},"healthChecks":{"systemd":{}},"hooks":{}"#;
        for profile in [
            r#"{"enable":true,"unknown":1}"#,
            r#"{"image":{"name":"registry:5000/fixture/app","tagName":"v1"}}"#,
            r#"{"registryAuth":{"username":"u","passwordFile":"/run/secret","extra":true}}"#,
            r#"{"containers":{"app":{"bogus":true}}}"#,
            r#"{"containers":{"app":{"ports":[{"container":8080,"tcp":true}]}}}"#,
            r#"{"containers":{"app":{"volumes":{"data":{"path":"/data","rw":false}}}}}"#,
            r#"{"containers":{"app":{"user":{"uid":1,"gid":1,"name":"x"}}}}"#,
            r#"{"containers":{"app":{"resources":{"memoryMiB":64,"cpu":1}}}}"#,
            r#"{"containers":{"app":{"health":{"bogus":true}}}}"#,
            r#"{"containers":{"app":{"health":{"http":{"path":"/health","method":"GET"}}}}}"#,
            r#"{"containers":{"app":{"network":"overlay"}}}"#,
            r#"{"containers":{"app":{"restart":"unless-stopped"}}}"#,
            r#"{"containers":{"app":{"ports":[{"container":8080,"protocol":"sctp"}]}}}"#,
        ] {
            let payload = format!(r#"{{{base},"deviceProfile":{profile}}}"#);
            assert!(
                serde_json::from_str::<NodConfig>(&payload).is_err(),
                "invalid deviceProfile payload must be rejected: {profile}"
            );
        }
    }
}
