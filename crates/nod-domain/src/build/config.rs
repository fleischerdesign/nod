//! Strict `[build]` node configuration section for distributed builders and
//! coordinators.
//!
//! Build lease timing lives under `[build]`, distinct from the top-level
//! `[lease]` desired-state authority lease config. Adapters are open validated
//! ids; runtime adapter availability/feature validation is enforced by the
//! adapter registry and builder/coordinator validation.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::descriptor::{BuildSystemId, FeatureLabel, PlatformLabel, VerificationMode};
use crate::build::plan::BuildBatchingPolicy;
use crate::errors::NodError;

/// Default builder slots.
pub fn default_build_slots() -> u32 {
    1
}
/// Default build lease TTL in seconds.
pub fn default_build_lease_ttl_secs() -> u64 {
    60
}
/// Default build lease renew interval in seconds.
pub fn default_build_lease_renew_interval_secs() -> u64 {
    20
}
/// Default campaign max parallel steps.
pub fn default_build_max_parallel() -> u32 {
    4
}
/// Default retry budget.
pub fn default_build_max_retries() -> u32 {
    2
}
/// Default per-step timeout in seconds.
pub fn default_build_step_timeout_secs() -> u64 {
    1800
}
/// Default minimum free disk space guard in bytes (256 MiB).
pub fn default_build_min_free_bytes() -> u64 {
    256 * 1024 * 1024
}
/// Default campaign state retention in seconds (7 days).
pub fn default_build_campaign_retention_secs() -> u64 {
    7 * 24 * 60 * 60
}

/// Generic distributed build configuration under `[build]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildConfig {
    /// Enabled build-system adapter ids (open ids such as `nix`); empty keeps
    /// distributed build disabled and preserves the existing build path.
    #[serde(default)]
    pub adapters: Vec<BuildSystemId>,
    /// Builder slots (max concurrent local build steps).
    #[serde(default = "default_build_slots")]
    pub slots: u32,
    /// Build lease TTL in seconds.
    #[serde(default = "default_build_lease_ttl_secs")]
    pub lease_ttl_secs: u64,
    /// Build lease renew interval in seconds (must be less than TTL).
    #[serde(default = "default_build_lease_renew_interval_secs")]
    pub lease_renew_interval_secs: u64,
    /// Scheduler default maximum parallel steps.
    #[serde(default = "default_build_max_parallel")]
    pub max_parallel: u32,
    /// Scheduler default retry budget per step.
    #[serde(default = "default_build_max_retries")]
    pub max_retries: u32,
    /// Default per-step timeout in seconds.
    #[serde(default = "default_build_step_timeout_secs")]
    pub step_timeout_secs: u64,
    /// Minimum free local store bytes required before accepting/executing work.
    #[serde(default = "default_build_min_free_bytes")]
    pub min_free_bytes: u64,
    /// Campaign state retention in seconds.
    #[serde(default = "default_build_campaign_retention_secs")]
    pub campaign_retention_secs: u64,
    /// Optional builder pull/claim mode (outbound only; no inbound listener).
    #[serde(default)]
    pub pull_mode: bool,
    /// Default verification policy mode.
    #[serde(default)]
    pub default_verification: VerificationMode,
    /// Scheduler batching policy.
    #[serde(default)]
    pub batching: BuildBatchingPolicy,
    /// Explicit per-coordinator builder slot quotas/grants keyed by coordinator
    /// actor id (for example `node:<hex>` or an authority id). Empty denies
    /// remote/federated coordinator leases unless explicitly granted.
    #[serde(default)]
    pub coordinator_quotas: BTreeMap<String, u32>,
    /// Open platform/system labels this builder can execute. Empty uses the
    /// local runtime platform for self candidates; remote candidates must
    /// declare their platforms explicitly.
    #[serde(default)]
    pub platforms: Vec<PlatformLabel>,
    /// Open feature labels this builder advertises (for example
    /// `big-parallel`, `kvm`).
    #[serde(default)]
    pub features: Vec<FeatureLabel>,
    /// Open adapter-local planner settings (for example the Nix adapter's
    /// explicit `rebuild_verify_names` opt-in list). Validated as bounded
    /// open metadata with no secret-like keys.
    #[serde(default)]
    pub adapter_settings: BTreeMap<String, String>,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            adapters: Vec::new(),
            slots: default_build_slots(),
            lease_ttl_secs: default_build_lease_ttl_secs(),
            lease_renew_interval_secs: default_build_lease_renew_interval_secs(),
            max_parallel: default_build_max_parallel(),
            max_retries: default_build_max_retries(),
            step_timeout_secs: default_build_step_timeout_secs(),
            min_free_bytes: default_build_min_free_bytes(),
            campaign_retention_secs: default_build_campaign_retention_secs(),
            pull_mode: false,
            default_verification: VerificationMode::TrustedBuilder,
            batching: BuildBatchingPolicy::default(),
            coordinator_quotas: BTreeMap::new(),
            platforms: Vec::new(),
            features: Vec::new(),
            adapter_settings: BTreeMap::new(),
        }
    }
}

impl BuildConfig {
    /// Whether any build-system adapter is enabled.
    pub fn is_enabled(&self) -> bool {
        !self.adapters.is_empty()
    }

    /// Validates adapter ids and all bounds/cross-field constraints.
    pub fn validate(&self) -> Result<(), NodError> {
        let mut seen = BTreeSet::new();
        for adapter in &self.adapters {
            if !seen.insert(adapter.as_str()) {
                return Err(NodError::config(format!(
                    "build.adapters contains duplicate adapter `{adapter}`"
                )));
            }
        }
        if self.adapters.len() > 64 {
            return Err(NodError::config(
                "build.adapters must contain at most 64 adapters",
            ));
        }
        if self.slots == 0 || self.slots > 1024 {
            return Err(NodError::config("build.slots must be 1..=1024"));
        }
        if self.lease_ttl_secs == 0
            || self.lease_ttl_secs
                > u64::try_from(crate::build::lease::MAX_LEASE_TTL_SECS).unwrap_or(7 * 86400)
        {
            return Err(NodError::config("build.lease_ttl_secs must be 1..=604800"));
        }
        if self.lease_renew_interval_secs == 0 {
            return Err(NodError::config(
                "build.lease_renew_interval_secs must be greater than zero",
            ));
        }
        if self.lease_renew_interval_secs >= self.lease_ttl_secs {
            return Err(NodError::config(
                "build.lease_renew_interval_secs must be less than build.lease_ttl_secs",
            ));
        }
        if self.max_parallel == 0 || self.max_parallel > 1024 {
            return Err(NodError::config("build.max_parallel must be 1..=1024"));
        }
        if self.max_retries > 64 {
            return Err(NodError::config("build.max_retries must be at most 64"));
        }
        if self.step_timeout_secs == 0 || self.step_timeout_secs > 7 * 24 * 60 * 60 {
            return Err(NodError::config(
                "build.step_timeout_secs must be 1..=604800",
            ));
        }
        if self.min_free_bytes > 1 << 60 {
            return Err(NodError::config(
                "build.min_free_bytes must be at most 2^60 bytes",
            ));
        }
        if self.campaign_retention_secs == 0 || self.campaign_retention_secs > 365 * 24 * 60 * 60 {
            return Err(NodError::config(
                "build.campaign_retention_secs must be 1..=31536000",
            ));
        }
        self.batching
            .validate()
            .map_err(|error| NodError::config(format!("build.batching: {error}")))?;
        if self.coordinator_quotas.len() > 1024 {
            return Err(NodError::config(
                "build.coordinator_quotas must contain at most 1024 grants",
            ));
        }
        if self.platforms.len() > 16 {
            return Err(NodError::config(
                "build.platforms must contain at most 16 platforms",
            ));
        }
        let mut platforms = BTreeSet::new();
        for platform in &self.platforms {
            if !platforms.insert(platform.as_str()) {
                return Err(NodError::config(format!(
                    "build.platforms contains duplicate platform `{platform}`"
                )));
            }
        }
        if self.features.len() > 64 {
            return Err(NodError::config(
                "build.features must contain at most 64 features",
            ));
        }
        let mut features = BTreeSet::new();
        for feature in &self.features {
            if !features.insert(feature.as_str()) {
                return Err(NodError::config(format!(
                    "build.features contains duplicate feature `{feature}`"
                )));
            }
        }
        crate::build::descriptor::validate_open_metadata(&self.adapter_settings)
            .map_err(|error| NodError::config(format!("build.adapter_settings: {error}")))?;
        for (coordinator, slots) in &self.coordinator_quotas {
            if coordinator.trim().is_empty()
                || coordinator.trim() != coordinator
                || coordinator.len() > 256
                || coordinator
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(NodError::config(format!(
                    "build.coordinator_quotas key `{coordinator}` is invalid"
                )));
            }
            if *slots == 0 || *slots > 1024 {
                return Err(NodError::config(format!(
                    "build.coordinator_quotas[{coordinator}] must be 1..=1024"
                )));
            }
        }
        Ok(())
    }

    /// Explicitly granted slot quota for a coordinator actor/authority id.
    pub fn coordinator_quota(&self, coordinator: &str) -> Option<u32> {
        self.coordinator_quotas.get(coordinator).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_config_defaults_validate_and_enable_is_adapters_driven() {
        let config = BuildConfig::default();
        config.validate().unwrap();
        assert!(!config.is_enabled());
        assert_eq!(config.slots, 1);
        assert_eq!(config.lease_ttl_secs, 60);
        assert_eq!(config.lease_renew_interval_secs, 20);
        assert_eq!(
            config.default_verification,
            VerificationMode::TrustedBuilder
        );

        let parsed = BuildConfig {
            adapters: vec![BuildSystemId::parse("nix").unwrap()],
            slots: 4,
            lease_ttl_secs: 90,
            lease_renew_interval_secs: 30,
            max_parallel: 8,
            max_retries: 3,
            step_timeout_secs: 600,
            min_free_bytes: 0,
            campaign_retention_secs: 60,
            pull_mode: true,
            default_verification: VerificationMode::ContentAddressed,
            batching: BuildBatchingPolicy {
                enabled: true,
                max_steps_per_batch: 4,
                max_total_slots: 4,
            },
            coordinator_quotas: [("node:coordinator".to_string(), 2)].into_iter().collect(),
            platforms: vec![PlatformLabel::parse("x86_64-linux").unwrap()],
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            adapter_settings: [("rebuild_verify_names".to_string(), "leaf".to_string())]
                .into_iter()
                .collect(),
        };
        parsed.validate().unwrap();
        assert!(parsed.is_enabled());
        let json = serde_json::to_string(&parsed).unwrap();
        let decoded: BuildConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, parsed);
        assert!(json.contains("content-addressed"));
    }

    #[test]
    fn build_config_rejects_duplicates_bad_bounds_and_unknown_fields() {
        let invalid = |config: BuildConfig| assert!(config.validate().is_err());
        invalid(BuildConfig {
            adapters: vec![
                BuildSystemId::parse("nix").unwrap(),
                BuildSystemId::parse("nix").unwrap(),
            ],
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            slots: 0,
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            lease_renew_interval_secs: 60,
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            lease_ttl_secs: 0,
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            max_parallel: 0,
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            max_retries: 65,
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            step_timeout_secs: 0,
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            campaign_retention_secs: 0,
            ..BuildConfig::default()
        });
        invalid(BuildConfig {
            batching: BuildBatchingPolicy {
                max_steps_per_batch: 0,
                ..BuildBatchingPolicy::default()
            },
            ..BuildConfig::default()
        });
        let parsed = crate::node_config::NodeConfig::parse(
            r#"
[build]
adapters = ["nix"]
slots = 2
lease_ttl_secs = 90
lease_renew_interval_secs = 30
default_verification = "content-addressed"
"#,
        )
        .unwrap();
        assert_eq!(parsed.build.adapters.len(), 1);
        assert_eq!(parsed.build.slots, 2);
        assert_eq!(parsed.build.lease_ttl_secs, 90);
        assert_eq!(
            parsed.build.default_verification,
            VerificationMode::ContentAddressed
        );
        assert!(crate::node_config::NodeConfig::parse("").unwrap().build == BuildConfig::default());
        assert!(
            crate::node_config::NodeConfig::parse("[build]\nadapters = [\"nix\", \"nix\"]\n")
                .is_err()
        );
        let toml_text = r#"
[build]
adapters = ["nix"]
slots = 2
unknown_field = 1
"#;
        let config = crate::node_config::NodeConfig::parse(toml_text);
        assert!(config.is_err());
    }
}
