//! TOML config store adapter: `.nod.toml` host overrides and fleet defaults.
//!
//! Implements the configuration cascade for host node-peer inventory and
//! granular build/rollout/health/hooks options:
//!   1. Local `.nod.toml` (`[hosts.<name>]` > `[fleet]` > `[defaults]`),
//!   2. flake metadata (already materialized on the `HostEntity`),
//!   3. compiled-in defaults.
//!
//! No module outside this adapter reads `.nod.toml` (ADR-004 compliance).
//! `[defaults].flake` and `[defaults].policy` are discovered bottom-up from
//! the invocation directory through [`effective_flake`] / [`effective_policy`].

use async_trait::async_trait;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use nod_domain::capability::NodeCapabilityId;
use nod_domain::config::{
    BuildConfig, CustomProbeConfig, FleetDefaults, HealthCheckConfig, HooksConfig,
    HostAvailability, HostOverrides, HttpProbeConfig, RolloutConfig, SystemdHealthConfig,
};
use nod_domain::errors::NodError;
use nod_domain::host::{validate_role_labels, HostEntity};
use nod_domain::identity::NodeId;
use nod_domain::ports::config_store::ConfigStorePort;
use nod_domain::secret::{SecretBackendDescriptor, SecretBackendId};

/// File names searched bottom-up from the flake root / cwd.
const CONFIG_FILE_NAME: &str = ".nod.toml";

/// The `[defaults]` section: optional default flake root and policy path.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlDefaults {
    /// Optional default flake root. Relative values are resolved against the
    /// directory containing the `.nod.toml` file by [`effective_flake`].
    pub flake: Option<PathBuf>,
    /// Optional governance policy path. Relative values resolve against the
    /// directory containing the `.nod.toml` file by [`effective_policy`].
    pub policy: Option<PathBuf>,
}

/// A `[fleet]` section: fleet-wide defaults for the granular config groups.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlFleet {
    pub description: Option<String>,
    #[serde(default)]
    pub build: Option<TomlBuild>,
    #[serde(default)]
    pub rollout: Option<TomlRollout>,
    #[serde(default)]
    pub health_checks: Option<TomlHealth>,
    #[serde(default)]
    pub hooks: Option<TomlHooks>,
}

/// A `[hosts.<name>]` section: node peer reference, topology values and the
/// granular group tables (`build`, `rollout`, `health_checks`, `hooks`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlHost {
    pub peer_endpoint: Option<String>,
    pub node_id: Option<NodeId>,
    #[serde(default)]
    pub expected_capabilities: Option<Vec<NodeCapabilityId>>,
    pub description: Option<String>,
    #[serde(default)]
    pub roles: Option<Vec<String>>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub availability: Option<HostAvailability>,
    #[serde(default)]
    pub build: Option<TomlBuild>,
    #[serde(default)]
    pub rollout: Option<TomlRollout>,
    #[serde(default)]
    pub health_checks: Option<TomlHealth>,
    #[serde(default)]
    pub hooks: Option<TomlHooks>,
}

/// `[hosts.<name>.build]` — 1:1 with `options.nod.build`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TomlBuild {
    pub build_host: Option<String>,
    #[serde(default)]
    pub substituters: Option<Vec<String>>,
    #[serde(default)]
    pub trusted_public_keys: Option<Vec<String>>,
    #[serde(default)]
    pub eval_flags: Option<Vec<String>>,
    pub show_trace: Option<bool>,
    pub impure: Option<bool>,
}

/// `[hosts.<name>.rollout]` — 1:1 with `options.nod.rollout`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TomlRollout {
    pub priority: Option<u32>,
    pub action: Option<String>,
    pub auto_rollback: Option<bool>,
    pub reboot: Option<bool>,
    pub magic_rollback: Option<bool>,
    pub magic_rollback_timeout_secs: Option<u32>,
    pub depends_on: Option<Vec<String>>,
}

/// `[hosts.<name>.health_checks.systemd]`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TomlSystemd {
    pub check_running: Option<bool>,
    pub check_failed_units: Option<bool>,
    pub check_restart_loops: Option<bool>,
    pub check_changed_units: Option<bool>,
    #[serde(default)]
    pub required_units: Option<Vec<String>>,
    #[serde(default)]
    pub max_restarts: Option<u32>,
}

/// One `[hosts.<name>.health_checks.http_probes]` entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TomlHttp {
    pub url: Option<String>,
    pub expected_status: Option<u16>,
    pub timeout_secs: Option<u32>,
}

/// One `[hosts.<name>.health_checks.custom_probes]` entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TomlCustom {
    pub name: Option<String>,
    pub command: Option<String>,
    pub timeout_secs: Option<u32>,
}

/// `[hosts.<name>.health_checks]` — 1:1 with `options.nod.healthChecks`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TomlHealth {
    pub enable: Option<bool>,
    pub timeout_secs: Option<u32>,
    pub settle_secs: Option<u32>,
    #[serde(default)]
    pub systemd: Option<TomlSystemd>,
    #[serde(default)]
    pub tcp_ports: Option<Vec<u16>>,
    #[serde(default)]
    pub http_probes: Option<Vec<TomlHttp>>,
    #[serde(default)]
    pub custom_probes: Option<Vec<TomlCustom>>,
}

/// `[hosts.<name>.hooks]` — 1:1 with `options.nod.hooks`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TomlHooks {
    pub pre_switch_hook: Option<String>,
    pub post_switch_hook: Option<String>,
}

/// Parsed shape of `.nod.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlConfig {
    #[serde(default)]
    pub defaults: Option<TomlDefaults>,
    #[serde(default)]
    pub fleet: Option<TomlFleet>,
    #[serde(default)]
    pub hosts: HashMap<String, TomlHost>,
    /// Integration declarations (ADR-030, ADR-088).
    #[serde(default)]
    pub integrations: HashMap<String, TomlIntegration>,
    /// Retired `[providers]` section, parsed only so the error can name the new
    /// key instead of a generic unknown-field failure.
    #[serde(default, rename = "providers")]
    pub legacy_providers: Option<toml::Value>,
    /// Operational defaults for this fleet (ADR-031).
    #[serde(default)]
    pub runtime: Option<TomlRuntime>,
    /// Open secrets backend descriptors.
    #[serde(default)]
    pub secrets: Option<TomlSecrets>,
    /// Remote configuration-layer feature gate (CFG-2, off by default).
    #[serde(default)]
    pub config_layer: TomlConfigLayer,
}

/// `[config_layer]` — CFG-2 feature gate and intent directory prefix.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlConfigLayer {
    /// Whether the read-only config check/explain surface is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Optional relative intents directory (default `nod/intents`).
    #[serde(default)]
    pub intents_dir: Option<PathBuf>,
    /// Plan-hash-bound apply gate setting (`off` default, `required`; CFG-4c E14).
    #[serde(default)]
    pub apply_gate: nod_domain::config_layer::ConfigApplyGate,
}

/// Validated configuration-layer settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLayerSettings {
    /// Feature enabled flag.
    pub enabled: bool,
    /// Normalized relative intents-directory prefix.
    pub intents_dir: String,
    /// Plan-hash-bound apply gate setting (CFG-4c E14).
    pub apply_gate: nod_domain::config_layer::ConfigApplyGate,
}

impl Default for ConfigLayerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            intents_dir: "nod/intents".to_string(),
            apply_gate: nod_domain::config_layer::ConfigApplyGate::Off,
        }
    }
}

/// `[secrets]` — open secrets backend descriptors.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlSecrets {
    #[serde(default)]
    pub backends: HashMap<String, TomlSecretBackend>,
}

/// `[secrets.backends.<id>]` — one backend descriptor.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlSecretBackend {
    #[serde(default)]
    pub detection_paths: Vec<String>,
    #[serde(default)]
    pub secret_globs: Vec<String>,
    #[serde(default)]
    pub check_command: Vec<String>,
    #[serde(default)]
    pub rekey_command: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub settings: serde_json::Value,
}

/// `[runtime]` — operational values used when no flag or environment sits above them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlRuntime {
    /// Flake root.
    #[serde(default)]
    pub flake: Option<String>,
    /// State directory.
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// Log level.
    #[serde(default)]
    pub log: Option<String>,
    /// Machine-readable output by default.
    #[serde(default)]
    pub json: Option<bool>,
}

/// `[integrations.<name>]` — one declared integration and its provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlIntegration {
    /// Path to the provider adapter executable.
    pub command: PathBuf,
    /// Provider settings, opaque to nod and validated by the provider.
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
    /// Desired state for the daemon: an inline declaration or a JSON file.
    #[serde(default)]
    pub desired: Option<nod_domain::desired::DesiredSource>,
    /// Whether the daemon may apply changes (default: false, dry-run only).
    #[serde(default)]
    pub apply: Option<bool>,
    /// Cadence in seconds for the daemon (default: 300).
    #[serde(default)]
    pub interval_secs: Option<u64>,
    /// Timeout for one provider operation in seconds (default: 60).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Where the provider runs relative to the host sweep.
    #[serde(default)]
    pub order: Option<nod_domain::provider::IntegrationOrder>,
    /// Environment variable names forwarded to the provider adapter.
    #[serde(default)]
    pub env: Vec<String>,
    /// Files declaring KEY=VALUE lines for the allowlisted environment names.
    #[serde(default)]
    pub env_files: Vec<PathBuf>,
    /// What the core allows this integration's runs to delete (ADR-030).
    #[serde(default)]
    pub policy: Option<nod_domain::policy::Policy>,
    /// Other integrations that must reconcile before this one (ADR-088).
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// What a rollout-coupled integration failure does to the rollout.
    #[serde(default)]
    pub failure_policy: Option<nod_domain::provider::IntegrationFailurePolicy>,
    /// Explicit host placement; absent schedules on every host.
    #[serde(default)]
    pub runs_on: Option<String>,
}

/// Config store backed by a local `.nod.toml` discovered bottom-up from the
/// flake root.
pub struct TomlConfigStore {
    toml: TomlConfig,
    base: Option<PathBuf>,
}

impl TomlConfigStore {
    /// Builds the store for `root`, discovering `.nod.toml`
    /// by walking up from `root`.
    pub fn new(root: &Path) -> Result<Self, NodError> {
        let (toml, base) = match Self::discover(root) {
            Some(path) => (
                Self::parse(&path)?,
                path.parent().map(std::path::Path::to_path_buf),
            ),
            None => (TomlConfig::default(), None),
        };
        Ok(Self { toml, base })
    }

    /// Builds the store from an explicit file, skipping discovery.
    pub fn from_file(path: &Path) -> Result<Self, NodError> {
        let toml = Self::parse(path)?;
        Ok(Self {
            toml,
            base: path.parent().map(std::path::Path::to_path_buf),
        })
    }

    /// The `[integrations.<name>]` entry, when the configuration declares one.
    pub fn integration(&self, name: &str) -> Option<&TomlIntegration> {
        self.toml.integrations.get(name)
    }

    /// Configured open secrets backend descriptors.
    pub fn secret_backends(&self) -> Result<Vec<SecretBackendDescriptor>, NodError> {
        let Some(secrets) = &self.toml.secrets else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(secrets.backends.len());
        for (id, backend) in &secrets.backends {
            out.push(SecretBackendDescriptor {
                id: SecretBackendId::parse(id)?,
                detection_paths: backend.detection_paths.clone(),
                secret_globs: backend.secret_globs.clone(),
                check_command: backend.check_command.clone(),
                rekey_command: backend.rekey_command.clone(),
                env: backend.env.clone(),
                settings: backend.settings.clone(),
            });
        }
        out.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(out)
    }

    /// Every declared integration, in name order.
    pub fn integrations(&self) -> impl Iterator<Item = (&String, &TomlIntegration)> {
        self.toml.integrations.iter()
    }

    /// Directory of the configuration file, for relative paths.
    pub fn base_dir(&self) -> Option<&Path> {
        self.base.as_deref()
    }

    /// The `[runtime]` section, when the configuration declares one.
    pub fn runtime(&self) -> Option<&TomlRuntime> {
        self.toml.runtime.as_ref()
    }

    /// The validated `[config_layer]` settings (default disabled).
    pub fn config_layer(&self) -> ConfigLayerSettings {
        let intents_dir = self
            .toml
            .config_layer
            .intents_dir
            .as_deref()
            .and_then(|path| validate_intents_dir(path).ok())
            .unwrap_or_else(|| "nod/intents".to_string());
        ConfigLayerSettings {
            enabled: self.toml.config_layer.enabled,
            intents_dir,
            apply_gate: self.toml.config_layer.apply_gate,
        }
    }

    /// Returns the raw `[defaults].flake` value from the parsed config file.
    pub fn default_flake(&self) -> Option<&Path> {
        self.toml.defaults.as_ref().and_then(|d| d.flake.as_deref())
    }

    /// Finds the nearest config file at or above `start`.
    fn discover(start: &Path) -> Option<PathBuf> {
        let start = Self::absolute_start(start);
        let mut dir: Option<&Path> = Some(&start);
        while let Some(d) = dir {
            let candidate = d.join(CONFIG_FILE_NAME);
            if candidate.is_file() {
                return Some(candidate);
            }
            dir = d.parent();
        }
        None
    }

    /// Resolves a possibly-relative discovery start against the current
    /// working directory so the ancestor walk can climb above a bare `'.'`.
    fn absolute_start(start: &Path) -> PathBuf {
        if start.is_absolute() {
            return start.to_path_buf();
        }
        std::env::current_dir()
            .map(|cwd| cwd.join(start))
            .unwrap_or_else(|_| start.to_path_buf())
    }

    /// Parses the config file, surfacing malformed TOML as `NodError::config`.
    fn parse(path: &Path) -> Result<TomlConfig, NodError> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            NodError::config_parse(format!("cannot read {}: {}", path.display(), e))
        })?;
        let parsed = toml::from_str::<TomlConfig>(&raw)
            .map_err(|e| NodError::config_parse(format!("invalid {}: {}", path.display(), e)))?;
        if parsed.legacy_providers.is_some() {
            return Err(NodError::config(format!(
                "invalid {}: `[providers.<name>]` was renamed; declare integrations under `[integrations.<name>]`",
                path.display()
            )));
        }
        if let Some(intents_dir) = &parsed.config_layer.intents_dir {
            validate_intents_dir(intents_dir).map_err(|detail| {
                NodError::config(format!(
                    "invalid {}: [config_layer].intents_dir: {detail}",
                    path.display()
                ))
            })?;
        }
        Ok(parsed)
    }
}

fn validate_intents_dir(path: &Path) -> Result<String, &'static str> {
    if path.as_os_str().is_empty() {
        return Err("must not be empty");
    }
    if path.is_absolute() {
        return Err("must be a relative path");
    }
    use std::path::Component;
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => {
                let text = segment.to_string_lossy();
                if text.is_empty() || text == "." || text == ".." {
                    return Err("must not contain empty or dot segments");
                }
                segments.push(text.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir => return Err("must not contain `..`"),
            Component::RootDir | Component::Prefix(_) => return Err("must be a relative path"),
        }
    }
    if segments.is_empty() {
        return Err("must name a directory below the repository root");
    }
    Ok(segments.join("/"))
}

/// Path of the nixos-rebuild system flake marker.
const SYSTEM_FLAKE_MARKER: &str = "/etc/nixos/flake.nix";

/// Resolves the effective flake root for one run (ADR-004 cascade).
pub fn effective_flake(cli_flake: &Path, search_start: &Path) -> Result<PathBuf, NodError> {
    effective_flake_inner(cli_flake, search_start, Path::new(SYSTEM_FLAKE_MARKER))
}

/// Resolves the effective governance policy path (P1).
pub fn effective_policy(
    cli_policy: Option<&Path>,
    search_start: &Path,
) -> Result<Option<PathBuf>, NodError> {
    if let Some(policy) = cli_policy {
        return Ok(Some(policy.to_path_buf()));
    }
    if let Some(config) = TomlConfigStore::discover(search_start) {
        let toml = TomlConfigStore::parse(&config)?;
        if let Some(policy) = toml.defaults.as_ref().and_then(|d| d.policy.as_ref()) {
            return Ok(Some(resolve_default_flake(&config, policy)));
        }
    }
    Ok(None)
}

fn effective_flake_inner(
    cli_flake: &Path,
    search_start: &Path,
    system_marker: &Path,
) -> Result<PathBuf, NodError> {
    if cli_flake != Path::new(".") {
        return Ok(cli_flake.to_path_buf());
    }
    if let Some(config) = TomlConfigStore::discover(search_start) {
        let toml = TomlConfigStore::parse(&config)?;
        if let Some(flake) = toml.defaults.as_ref().and_then(|d| d.flake.as_ref()) {
            return Ok(resolve_default_flake(&config, flake));
        }
    }
    if let Some(marker) = resolve_system_flake_marker(system_marker) {
        return Ok(marker);
    }
    Ok(PathBuf::from("."))
}

fn resolve_system_flake_marker(marker_path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(marker_path).ok()?;
    if canonical.is_dir() {
        Some(canonical)
    } else {
        canonical.parent().map(Path::to_path_buf)
    }
}

fn resolve_default_flake(config: &Path, flake: &Path) -> PathBuf {
    match config.parent() {
        Some(dir) => dir.join(flake),
        None => flake.to_path_buf(),
    }
}

/// Maps a parsed `[hosts.<name>.build]` table onto the domain `BuildConfig`.
fn to_build_config(b: &TomlBuild) -> BuildConfig {
    BuildConfig {
        build_host: b.build_host.clone(),
        substituters: b.substituters.clone(),
        trusted_public_keys: b.trusted_public_keys.clone(),
        eval_flags: b.eval_flags.clone(),
        show_trace: b.show_trace,
        impure: b.impure,
    }
}

/// Maps a parsed `[hosts.<name>.rollout]` table onto the domain `RolloutConfig`.
fn to_rollout_config(r: &TomlRollout) -> RolloutConfig {
    RolloutConfig {
        priority: r.priority,
        action: r.action.clone(),
        auto_rollback: r.auto_rollback,
        reboot: r.reboot,
        magic_rollback: r.magic_rollback,
        magic_rollback_timeout_secs: r.magic_rollback_timeout_secs,
        depends_on: r.depends_on.clone().unwrap_or_default(),
    }
}

/// Maps a parsed `[hosts.<name>.hooks]` table onto the domain `HooksConfig`.
fn to_hooks_config(h: &TomlHooks) -> HooksConfig {
    HooksConfig {
        pre_switch_hook: h.pre_switch_hook.clone(),
        post_switch_hook: h.post_switch_hook.clone(),
    }
}

/// Maps a parsed `[hosts.<name>.health_checks]` table onto the domain
/// `HealthCheckConfig`.
fn to_health_config(h: &TomlHealth) -> HealthCheckConfig {
    let systemd = match &h.systemd {
        Some(s) => SystemdHealthConfig {
            check_running: s.check_running,
            check_failed_units: s.check_failed_units,
            check_restart_loops: s.check_restart_loops,
            check_changed_units: s.check_changed_units,
            required_units: s.required_units.clone(),
            max_restarts: s.max_restarts,
        },
        None => SystemdHealthConfig::default(),
    };
    let http_probes = h.http_probes.as_ref().map(|probes| {
        probes
            .iter()
            .map(|p| HttpProbeConfig {
                url: p.url.clone(),
                expected_status: p.expected_status,
                timeout_secs: p.timeout_secs,
            })
            .collect()
    });
    let custom_probes = h.custom_probes.as_ref().map(|probes| {
        probes
            .iter()
            .map(|p| CustomProbeConfig {
                name: p.name.clone(),
                command: p.command.clone(),
                timeout_secs: p.timeout_secs,
            })
            .collect()
    });
    HealthCheckConfig {
        enable: h.enable,
        timeout_secs: h.timeout_secs,
        settle_secs: h.settle_secs,
        systemd,
        tcp_ports: h.tcp_ports.clone(),
        http_probes,
        custom_probes,
        origins: std::collections::BTreeMap::new(),
    }
}

#[async_trait]
impl ConfigStorePort for TomlConfigStore {
    async fn host_overrides(&self, name: &str) -> Result<HostOverrides, NodError> {
        let host = self.toml.hosts.get(name);
        let fleet = self.toml.fleet.as_ref();
        Ok(HostOverrides {
            peer_endpoint: host.and_then(|h| h.peer_endpoint.clone()),
            node_id: host.and_then(|h| h.node_id),
            expected_capabilities: host.and_then(|h| h.expected_capabilities.clone()),
            description: host
                .and_then(|h| h.description.clone())
                .or_else(|| fleet.and_then(|f| f.description.clone())),
            roles: host.and_then(|h| h.roles.clone()),
            tags: host.and_then(|h| h.tags.clone()),
            availability: host.and_then(|h| h.availability),
            build: host
                .and_then(|h| h.build.as_ref())
                .or_else(|| fleet.and_then(|f| f.build.as_ref()))
                .map(to_build_config),
            rollout: host
                .and_then(|h| h.rollout.as_ref())
                .or_else(|| fleet.and_then(|f| f.rollout.as_ref()))
                .map(to_rollout_config),
            health_checks: host
                .and_then(|h| h.health_checks.as_ref())
                .or_else(|| fleet.and_then(|f| f.health_checks.as_ref()))
                .map(to_health_config),
            hooks: host
                .and_then(|h| h.hooks.as_ref())
                .or_else(|| fleet.and_then(|f| f.hooks.as_ref()))
                .map(to_hooks_config),
        })
    }

    async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError> {
        let fleet = self.toml.fleet.as_ref();
        Ok(FleetDefaults {
            flake: self.toml.defaults.as_ref().and_then(|d| d.flake.clone()),
            policy: self.toml.defaults.as_ref().and_then(|d| d.policy.clone()),
            description: fleet.and_then(|f| f.description.clone()),
            build: fleet.and_then(|f| f.build.as_ref()).map(to_build_config),
            rollout: fleet
                .and_then(|f| f.rollout.as_ref())
                .map(to_rollout_config),
            health_checks: fleet
                .and_then(|f| f.health_checks.as_ref())
                .map(to_health_config),
            hooks: fleet.and_then(|f| f.hooks.as_ref()).map(to_hooks_config),
        })
    }

    async fn apply_to(&self, mut host: HostEntity) -> Result<HostEntity, NodError> {
        let overrides = self.host_overrides(&host.name).await?;
        if let Some(endpoint) = overrides.peer_endpoint {
            host.peer_endpoint = endpoint;
        }
        if let Some(node_id) = overrides.node_id {
            host.node_id = Some(node_id);
        }
        if let Some(capabilities) = overrides.expected_capabilities {
            host.expected_capabilities = capabilities;
        }
        if let Some(roles) = overrides.roles {
            host.roles = validate_role_labels(&roles)?;
        }
        if let Some(tags) = overrides.tags {
            host.tags = tags;
        }
        if let Some(availability) = overrides.availability {
            host.nod_config.availability = availability;
        }
        if let Some(build) = overrides.build {
            host.nod_config.build = build;
        }
        if let Some(rollout) = overrides.rollout {
            host.nod_config.rollout = rollout;
        }
        if let Some(mut health_checks) = overrides.health_checks {
            // Origins are generated by the system profile, not user config.
            health_checks.origins = host.nod_config.health_checks.origins;
            host.nod_config.health_checks = health_checks;
        }
        if let Some(hooks) = overrides.hooks {
            host.nod_config.hooks = hooks;
        }
        Ok(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_toml(root: &Path, contents: &str) {
        std::fs::write(root.join(".nod.toml"), contents).unwrap();
    }

    fn store(root: &Path) -> TomlConfigStore {
        TomlConfigStore::new(root).unwrap()
    }

    fn host(name: &str) -> HostEntity {
        HostEntity::new(name, "10.0.0.8", false)
    }

    #[test]
    fn providers_are_parsed_with_their_settings() {
        let dir = tempdir().unwrap();
        write_toml(
            dir.path(),
            "[integrations.example]\ncommand = \"/bin/true\"\n\n[integrations.example.settings]\nstate = \"/tmp/state.json\"\n",
        );
        let config = store(dir.path());
        let provider = config.integration("example").expect("declared provider");
        assert_eq!(provider.command, PathBuf::from("/bin/true"));
        assert_eq!(
            provider
                .settings
                .as_ref()
                .and_then(|settings| settings.get("state"))
                .and_then(|value| value.as_str()),
            Some("/tmp/state.json")
        );
    }

    #[test]
    fn the_old_providers_section_is_rejected_naming_integrations() {
        let dir = tempdir().unwrap();
        write_toml(dir.path(), "[providers.example]\ncommand = \"/bin/true\"\n");
        let error = TomlConfigStore::new(dir.path())
            .err()
            .expect("legacy section must fail");
        let message = error.to_string();
        assert!(message.contains("integrations"), "{message}");
        assert!(message.contains("providers"), "{message}");
    }

    #[test]
    fn integrations_parse_env_files_and_depends_on() {
        let dir = tempdir().unwrap();
        write_toml(
            dir.path(),
            "[integrations.base]\ncommand = \"/bin/true\"\norder = \"before-hosts\"\n\n[integrations.example]\ncommand = \"/bin/true\"\norder = \"after-hosts\"\nfailure_policy = \"continue\"\nruns_on = \"node-a\"\nenv_files = [\"secrets.env\"]\ndepends_on = [\"base\"]\n",
        );
        let config = store(dir.path());
        let integration = config.integration("example").expect("declared integration");
        assert_eq!(integration.env_files, vec![PathBuf::from("secrets.env")]);
        assert_eq!(integration.depends_on, vec!["base".to_string()]);
        assert_eq!(
            integration.failure_policy,
            Some(nod_domain::provider::IntegrationFailurePolicy::Continue)
        );
        assert_eq!(integration.runs_on.as_deref(), Some("node-a"));
    }

    #[test]
    fn a_provider_policy_is_parsed_and_defaults_to_no_deletions() {
        let dir = tempdir().unwrap();
        write_toml(
            dir.path(),
            "[integrations.guarded]\ncommand = \"/bin/true\"\n\n\
             [integrations.guarded.policy]\nprotect = [\"*:example.com\"]\nmax_deletions = 2\n\n\
             [integrations.plain]\ncommand = \"/bin/true\"\n",
        );
        let config = store(dir.path());
        let guarded = config.integration("guarded").expect("declared provider");
        let policy = guarded.policy.as_ref().expect("declared policy");
        assert!(policy.is_protected("A:example.com"));
        assert_eq!(policy.max_deletions, 2);
        let plain = config.integration("plain").expect("declared provider");
        assert!(plain.policy.is_none(), "silence must not mean permission");
    }

    #[test]
    fn an_unknown_policy_key_is_a_configuration_error() {
        let dir = tempdir().unwrap();
        write_toml(
            dir.path(),
            "[integrations.example]\ncommand = \"/bin/true\"\n\n\
             [integrations.example.policy]\nmaxdeletions = 1\n",
        );
        assert!(TomlConfigStore::new(dir.path()).is_err());
    }

    #[test]
    fn legacy_host_role_and_ssh_keys_are_rejected() {
        for legacy in [
            "[hosts.atlas]\nrole = \"server\"\n",
            "[hosts.atlas]\nssh = { user = \"root\" }\n",
            "[hosts.atlas]\ntarget_host = \"10.0.0.8\"\n",
        ] {
            let dir = tempdir().unwrap();
            write_toml(dir.path(), legacy);
            assert!(
                TomlConfigStore::new(dir.path()).is_err(),
                "legacy config must be rejected: {legacy}"
            );
        }
    }

    #[test]
    fn host_availability_defaults_to_always_on_and_rejects_unknown_values() {
        let dir = tempdir().unwrap();
        write_toml(dir.path(), "[hosts.atlas]\nroles = [\"server\"]\n");
        let s = store(dir.path());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let overrides = runtime.block_on(s.host_overrides("atlas")).unwrap();
        assert_eq!(overrides.availability, None);
        let materialized = runtime.block_on(s.apply_to(host("atlas"))).unwrap();
        assert_eq!(
            materialized.nod_config.availability,
            HostAvailability::AlwaysOn
        );

        let invalid = tempdir().unwrap();
        write_toml(
            invalid.path(),
            "[hosts.atlas]\navailability = \"sometimes\"\n",
        );
        assert!(TomlConfigStore::new(invalid.path()).is_err());
    }

    #[tokio::test]
    async fn host_peer_and_granular_overrides_apply_to_the_host() {
        let dir = tempdir().unwrap();
        write_toml(
            dir.path(),
            r#"
[fleet.build]
substituters = ["https://cache.example"]

[hosts.atlas]
peer_endpoint = "nod-iroh:v1:ticket"
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
expected_capabilities = ["exec.build", "exec.activate"]
roles = ["server", "web"]
tags = ["prod", "web"]
availability = "intermittent"

[hosts.atlas.health_checks.systemd]
required_units = ["web.service"]
max_restarts = 2
check_changed_units = false
"#,
        );
        let s = store(dir.path());
        let overrides = s.host_overrides("atlas").await.unwrap();
        assert_eq!(
            overrides.peer_endpoint.as_deref(),
            Some("nod-iroh:v1:ticket")
        );
        assert_eq!(overrides.expected_capabilities.as_ref().unwrap().len(), 2);
        assert_eq!(
            overrides.tags,
            Some(vec!["prod".to_string(), "web".to_string()])
        );
        assert_eq!(overrides.availability, Some(HostAvailability::Intermittent));
        let systemd = &overrides
            .health_checks
            .expect("declared health checks")
            .systemd;
        assert_eq!(
            systemd.required_units.as_deref(),
            Some(&["web.service".to_string()][..])
        );
        assert_eq!(systemd.max_restarts, Some(2));
        assert_eq!(systemd.check_changed_units, Some(false));
        assert!(overrides.build.is_some(), "fleet build defaults inherit");

        let materialized = s.apply_to(host("atlas")).await.unwrap();
        assert_eq!(materialized.peer_endpoint, "nod-iroh:v1:ticket");
        assert!(materialized.node_id.is_some());
        assert_eq!(materialized.expected_capabilities.len(), 2);
        assert_eq!(
            materialized.roles,
            vec!["server".to_string(), "web".to_string()]
        );
        assert_eq!(materialized.tags, vec!["prod", "web"]);
        assert_eq!(
            materialized.nod_config.availability,
            HostAvailability::Intermittent
        );
    }

    #[tokio::test]
    async fn fleet_defaults_expose_granular_groups_and_flake_paths() {
        let dir = tempdir().unwrap();
        write_toml(
            dir.path(),
            "[defaults]\nflake = \"/etc/nixos\"\npolicy = \"policy.toml\"\n[fleet.build]\nsubstituters = [\"https://cache.example\"]\n",
        );
        let s = store(dir.path());
        assert_eq!(s.default_flake(), Some(Path::new("/etc/nixos")));
        let defaults = s.fleet_defaults().await.unwrap();
        assert_eq!(defaults.flake, Some(PathBuf::from("/etc/nixos")));
        assert_eq!(defaults.policy, Some(PathBuf::from("policy.toml")));
        assert_eq!(
            defaults.build.unwrap().substituters,
            Some(vec!["https://cache.example".to_string()])
        );
    }

    #[tokio::test]
    async fn invalid_toml_raises_config_error() {
        let dir = tempdir().unwrap();
        write_toml(dir.path(), "this is not = [valid toml");
        assert!(TomlConfigStore::new(dir.path()).is_err());
    }

    #[tokio::test]
    async fn discovery_walks_up_from_a_subdirectory() {
        let dir = tempdir().unwrap();
        write_toml(dir.path(), "[hosts.atlas]\nroles = [\"server\", \"web\"]\n");
        let sub = dir.path().join("deep").join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let s = store(&sub);
        let overrides = s.host_overrides("atlas").await.unwrap();
        assert_eq!(
            overrides.roles,
            Some(vec!["server".to_string(), "web".to_string()])
        );
    }

    #[test]
    fn effective_flake_prefers_cli_then_toml_then_default() {
        let dir = tempdir().unwrap();
        write_toml(dir.path(), "[defaults]\nflake = \"/srv/nixos/flakes\"\n");
        assert_eq!(
            effective_flake(Path::new("nix/flakes"), dir.path()).unwrap(),
            PathBuf::from("nix/flakes")
        );
        assert_eq!(
            effective_flake(Path::new("."), dir.path()).unwrap(),
            PathBuf::from("/srv/nixos/flakes")
        );
        let empty = tempdir().unwrap();
        assert_eq!(
            effective_flake_inner(
                Path::new("."),
                empty.path(),
                &empty.path().join("flake.nix")
            )
            .unwrap(),
            PathBuf::from(".")
        );
    }

    #[test]
    fn effective_flake_surfaces_invalid_config() {
        let dir = tempdir().unwrap();
        write_toml(dir.path(), "this is not = [valid toml");
        let err = effective_flake(Path::new("."), dir.path()).unwrap_err();
        assert!(matches!(err, NodError::Config { .. }));
    }

    #[test]
    fn effective_policy_prefers_cli_then_toml_and_resolves_relative() {
        let dir = tempdir().unwrap();
        write_toml(
            dir.path(),
            "[defaults]\npolicy = \"policies/governance.toml\"\n",
        );
        assert_eq!(
            effective_policy(Some(Path::new("/explicit/policy.toml")), dir.path()).unwrap(),
            Some(PathBuf::from("/explicit/policy.toml"))
        );
        assert_eq!(
            effective_policy(None, dir.path()).unwrap(),
            Some(dir.path().join("policies/governance.toml"))
        );
        let empty = tempdir().unwrap();
        assert_eq!(effective_policy(None, empty.path()).unwrap(), None);
    }
    #[test]
    fn config_layer_defaults_off_and_parses_strict_section() {
        let dir = tempdir().unwrap();
        write_toml(dir.path(), "[fleet]\ndescription = \"fleet\"\n");
        let store = TomlConfigStore::new(dir.path()).unwrap();
        assert_eq!(
            store.config_layer(),
            ConfigLayerSettings {
                enabled: false,
                intents_dir: "nod/intents".to_string(),
                apply_gate: nod_domain::config_layer::ConfigApplyGate::Off,
            }
        );

        write_toml(
            dir.path(),
            "[config_layer]\nenabled = true\nintents_dir = \"custom/intents\"\n",
        );
        let store = TomlConfigStore::new(dir.path()).unwrap();
        assert_eq!(
            store.config_layer(),
            ConfigLayerSettings {
                enabled: true,
                intents_dir: "custom/intents".to_string(),
                apply_gate: nod_domain::config_layer::ConfigApplyGate::Off,
            }
        );

        write_toml(dir.path(), "[config_layer]\nenabled = true\n");
        assert_eq!(
            TomlConfigStore::new(dir.path())
                .unwrap()
                .config_layer()
                .intents_dir,
            "nod/intents"
        );
        write_toml(
            dir.path(),
            "[config_layer]\nenabled = true\napply_gate = \"required\"\n",
        );
        assert_eq!(
            TomlConfigStore::new(dir.path())
                .unwrap()
                .config_layer()
                .apply_gate,
            nod_domain::config_layer::ConfigApplyGate::Required
        );
        for raw in [
            "[config_layer]\napply_gate = \"on\"\n",
            "[config_layer]\napply_gate = true\n",
            "[config_layer]\napply_gate = \"required\"\nunknown = 1\n",
        ] {
            write_toml(dir.path(), raw);
            assert!(TomlConfigStore::new(dir.path()).is_err(), "{raw}");
        }
    }

    #[test]
    fn config_layer_rejects_unknown_keys_and_invalid_intents_dir() {
        let dir = tempdir().unwrap();
        for raw in [
            "[config_layer]\nenabled = true\nunknown = 1\n",
            "[config_layer]\nintents_dir = \"/absolute\"\n",
            "[config_layer]\nintents_dir = \"../escape\"\n",
            "[config_layer]\nintents_dir = \"\"\n",
            "[config_layer]\nintents_dir = \".\"\n",
        ] {
            write_toml(dir.path(), raw);
            let error = match TomlConfigStore::new(dir.path()) {
                Ok(_) => panic!("expected config error for {raw}"),
                Err(error) => error,
            };
            assert!(matches!(error, NodError::Config { .. }), "{raw}: {error:?}");
        }
    }
}
