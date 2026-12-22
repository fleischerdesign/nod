//! Shared typed inputs for machine-facing operations.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::application::contract::ApiError;
use crate::domain::plan::DeploymentAction;
use crate::domain::watch::SyncOptions;

pub use crate::domain::control::DaemonTarget;

/// Host scope selector shared by fleet operations.
///
/// Same semantics as the CLI target selector: a name or glob (`target`),
/// `all`, or tag/role filters composed by boolean AND. `all` explicitly
/// selects every discovered host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TargetScope {
    /// Host name, glob, `local`, or `all`.
    #[serde(default)]
    pub target: Option<String>,
    /// Filter to hosts carrying this tag.
    #[serde(default)]
    pub tag: Option<String>,
    /// Filter to hosts with this role.
    #[serde(default)]
    pub role: Option<String>,
    /// Select every discovered host.
    #[serde(default)]
    pub all: bool,
}

impl TargetScope {
    /// Whether no criterion at all is set.
    pub fn is_empty(&self) -> bool {
        self.target.is_none() && self.tag.is_none() && self.role.is_none() && !self.all
    }

    /// A scope naming one exact host.
    pub fn from_host(host: impl Into<String>) -> Self {
        Self {
            target: Some(host.into()),
            ..Self::default()
        }
    }

    /// Whether the scope names exactly one concrete host (no glob, no filters).
    pub fn is_single_host(&self) -> bool {
        !self.all
            && self.tag.is_none()
            && self.role.is_none()
            && matches!(
                self.target.as_deref(),
                Some(target)
                    if !target.is_empty()
                        && target != "all"
                        && target != "local"
                        && !target.contains('*')
                        && !target.contains('?')
            )
    }

    /// The target string, when one is set.
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }
}

/// Deployment action accepted by `fleet_plan` and `deploy_apply`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FleetAction {
    /// Rebuild and activate the configuration.
    #[default]
    Switch,
    /// Run `switch-to-configuration test`.
    Test,
    /// Run `switch-to-configuration boot`.
    Boot,
}

impl FleetAction {
    /// Maps onto the internal deployment action enum.
    pub fn to_deployment_action(self) -> DeploymentAction {
        match self {
            FleetAction::Switch => DeploymentAction::Switch,
            FleetAction::Test => DeploymentAction::Test,
            FleetAction::Boot => DeploymentAction::Boot,
        }
    }
}

/// Input shared by `sync_plan` and `sync_apply`.
///
/// Every option defaults from the existing reconciler options; only `scope`
/// is required by the operation.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncRunInput {
    /// Host scope to reconcile.
    pub scope: TargetScope,
    /// Upstream Git remote name.
    #[serde(default)]
    pub remote: Option<String>,
    /// Target Git branch.
    #[serde(default)]
    pub branch: Option<String>,
    /// Rollout strategy: `all`, `canary` or `batch`.
    #[serde(default)]
    pub strategy: Option<String>,
    /// Wave size for the batch strategy.
    #[serde(default)]
    pub batch_size: Option<usize>,
    /// Maximum in-flight hosts.
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Abort on the first failed host.
    #[serde(default)]
    pub fail_fast: Option<bool>,
    /// Attempt a rollback before failing a host.
    #[serde(default)]
    pub auto_rollback: Option<bool>,
    /// Allow integrating a non-descendant revision.
    #[serde(default)]
    pub allow_downgrade: Option<bool>,
    /// Require a verified signature on the integrated revision.
    #[serde(default)]
    pub require_signature: Option<bool>,
    /// Hosts that must be deployed after every other target.
    #[serde(default)]
    pub last_hosts: Option<Vec<String>>,
    /// First offline retry delay in seconds.
    #[serde(default)]
    pub offline_backoff_secs: Option<u64>,
    /// Maximum offline retry delay in seconds.
    #[serde(default)]
    pub offline_backoff_max_secs: Option<u64>,
    /// Seconds offline after which a host is reported as gone.
    #[serde(default)]
    pub gone_after_secs: Option<u64>,
    /// Random jitter applied to intervals, in percent (0-50).
    #[serde(default)]
    pub jitter_percent: Option<u8>,
    /// Plan hash returned by `sync_plan`; verified before activating.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
    /// Seconds to hold the canary before promoting remaining waves.
    #[serde(default)]
    pub canary_hold_secs: u64,
    /// Require the canary host to be healthy before promoting remaining waves.
    #[serde(default)]
    pub require_canary_healthy: bool,
}

impl SyncRunInput {
    /// Builds `SyncOptions` by overlaying the input onto `defaults`.
    pub fn to_sync_options(&self, defaults: &SyncOptions) -> Result<SyncOptions, ApiError> {
        let mut options = defaults.clone();
        options.json = false;
        options.verbose = defaults.verbose;
        options.dry_run = false;
        options.plan = false;
        options.once = false;

        if self.scope.all || self.scope.target.as_deref() == Some("all") {
            options.all = true;
            options.targets.clear();
        } else {
            options.all = false;
            options.targets = self.scope.target.iter().cloned().collect();
        }
        options.tag = self.scope.tag.clone();
        options.role = self.scope.role.clone();

        if let Some(remote) = &self.remote {
            options.remote = remote.clone();
        }
        if let Some(branch) = &self.branch {
            options.branch = branch.clone();
        }
        if let Some(strategy) = &self.strategy {
            options.strategy = strategy.clone();
        }
        if let Some(batch_size) = self.batch_size {
            options.batch_size = batch_size;
        }
        if let Some(concurrency) = self.concurrency {
            options.concurrency = concurrency;
        }
        if let Some(fail_fast) = self.fail_fast {
            options.fail_fast = fail_fast;
        }
        if let Some(auto_rollback) = self.auto_rollback {
            options.auto_rollback = auto_rollback;
        }
        if let Some(allow_downgrade) = self.allow_downgrade {
            options.allow_downgrade = allow_downgrade;
        }
        if let Some(require_signature) = self.require_signature {
            options.require_signature = require_signature;
        }
        if let Some(last_hosts) = &self.last_hosts {
            options.last_hosts = last_hosts.clone();
        }
        if let Some(secs) = self.offline_backoff_secs {
            options.offline_backoff_secs = secs;
        }
        if let Some(secs) = self.offline_backoff_max_secs {
            options.offline_backoff_max_secs = secs;
        }
        if let Some(secs) = self.gone_after_secs {
            options.gone_after_secs = secs;
        }
        if let Some(jitter) = self.jitter_percent {
            options.jitter_percent = jitter;
        }
        options.canary_hold_secs = options.canary_hold_secs.max(self.canary_hold_secs);
        options.require_canary_healthy |= self.require_canary_healthy;
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_emptiness_and_single_host_detection() {
        assert!(TargetScope::default().is_empty());
        assert!(!TargetScope::default().is_single_host());
        assert!(TargetScope::from_host("atlas").is_single_host());
        assert!(!TargetScope::from_host("web-*").is_single_host());
        assert!(!TargetScope {
            target: Some("atlas".into()),
            tag: Some("prod".into()),
            ..Default::default()
        }
        .is_single_host());
        assert!(!TargetScope {
            all: true,
            ..Default::default()
        }
        .is_empty());
    }

    #[test]
    fn sync_run_input_canary_fields_overlay_as_minimum_and_requirement() {
        let defaults = SyncOptions {
            canary_hold_secs: 5,
            require_canary_healthy: true,
            ..Default::default()
        };
        let input = SyncRunInput {
            scope: TargetScope {
                all: true,
                ..Default::default()
            },
            canary_hold_secs: 20,
            require_canary_healthy: false,
            ..Default::default()
        };
        let options = input.to_sync_options(&defaults).unwrap();
        assert_eq!(options.canary_hold_secs, 20);
        assert!(options.require_canary_healthy);

        let defaults = SyncOptions {
            canary_hold_secs: 60,
            ..Default::default()
        };
        let input = SyncRunInput {
            scope: TargetScope {
                all: true,
                ..Default::default()
            },
            canary_hold_secs: 10,
            require_canary_healthy: true,
            ..Default::default()
        };
        let options = input.to_sync_options(&defaults).unwrap();
        assert_eq!(options.canary_hold_secs, 60);
        assert!(options.require_canary_healthy);
    }

    #[test]
    fn sync_run_input_overlays_defaults() {
        let defaults = SyncOptions::default();
        let input = SyncRunInput {
            scope: TargetScope {
                all: true,
                ..Default::default()
            },
            branch: Some("develop".into()),
            concurrency: Some(2),
            ..Default::default()
        };
        let options = input.to_sync_options(&defaults).unwrap();
        assert!(options.all);
        assert_eq!(options.branch, "develop");
        assert_eq!(options.concurrency, 2);
        assert_eq!(options.remote, defaults.remote);
        assert!(!options.json);
    }

    #[test]
    fn sync_run_input_rejects_a_caller_state_dir() {
        let parsed = serde_json::from_value::<SyncRunInput>(serde_json::json!({
            "scope": { "all": true },
            "state_dir": "/tmp/caller-state"
        }));
        assert!(parsed.is_err(), "state_dir must not be an input field");
    }
}
