//! Domain entities for file watching and GitOps reconciliation (ADR-022).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::errors::NodError;
use crate::node_config::GitOpsConfig;
use crate::plan::RolloutStrategy;

/// Options controlling interactive watch mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchOptions {
    /// Polling interval in seconds when checking file modifications.
    pub poll_interval_secs: u64,
    /// Debounce duration in milliseconds before triggering evaluation.
    pub debounce_ms: u64,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            poll_interval_secs: 2,
            debounce_ms: 500,
        }
    }
}

/// Options controlling pull-based GitOps synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOptions {
    /// Upstream Git remote name (default: `origin`).
    pub remote: String,
    /// Target Git branch (default: `main`).
    pub branch: String,
    /// Reconciliation interval in seconds: the authoritative sweep.
    pub interval_secs: u64,
    /// Interval in seconds between remote-head checks that may prepose a
    /// sweep. Zero disables the gate and leaves the sweep as the only cadence.
    pub gate_interval_secs: u64,
    /// Random spread applied to the interval, in percent (0-50).
    pub jitter_percent: u8,
    /// Target specifiers; empty means the caller must not guess (ADR-028).
    pub targets: Vec<String>,
    /// Select every discovered host.
    pub all: bool,
    /// Narrow the selection to hosts carrying this tag.
    pub tag: Option<String>,
    /// Narrow the selection to hosts with this role.
    pub role: Option<String>,
    /// Directory holding the reconciler state document.
    pub state_dir: PathBuf,
    /// Rollout strategy (`all` / `canary` / `batch`).
    pub strategy: RolloutStrategy,
    /// Wave size for `batch`.
    pub batch_size: usize,
    /// Maximum in-flight hosts.
    pub concurrency: usize,
    /// Abort the run on the first failure.
    pub fail_fast: bool,
    /// Roll an unhealthy host back to its previous generation.
    pub auto_rollback: bool,
    /// Seconds to hold the canary before promoting remaining waves.
    pub canary_hold_secs: u64,
    /// Require the canary host to be healthy before promoting remaining waves.
    pub require_canary_healthy: bool,
    /// Allow integrating a revision that is not a descendant of the applied one.
    pub allow_downgrade: bool,
    /// Require a verified signature on the integrated revision.
    pub require_signature: bool,
    /// Hosts that must be deployed after every other target.
    pub last_hosts: Vec<String>,
    /// First retry delay in seconds for a host that did not answer.
    pub offline_backoff_secs: u64,
    /// Upper bound in seconds for the offline retry delay.
    pub offline_backoff_max_secs: u64,
    /// Seconds offline after which a host is reported as gone rather than
    /// unreachable. Zero disables the distinction.
    pub gone_after_secs: u64,
    /// Commands run after each cycle; they receive the report as JSON on stdin.
    pub notify: Vec<String>,
    /// Emit the report as JSON.
    pub json: bool,
    /// Emit per-step detail while building and deploying.
    pub verbose: bool,
    /// Preview git changes and build without activating.
    pub dry_run: bool,
    /// Preview the activation per host (implies `dry_run`).
    pub plan: bool,
    /// Run once and exit rather than looping.
    pub once: bool,
    /// Explicit builder override (`local` or a host name).
    pub builder: Option<String>,
    /// Ordered build pool selectors from `[gitops.build]`.
    pub build_pool: Vec<String>,
    /// Allow a target to build its own closure.
    pub allow_self_build: bool,
    /// Allow local executor fallback as the final build candidate.
    pub allow_local_fallback: bool,
    /// Maximum concurrent builder groups.
    pub build_max_parallel: usize,
}

impl SyncOptions {
    /// Whether the options carry any scope selector (GitOps worker scope).
    pub fn has_scope(&self) -> bool {
        self.all || !self.targets.is_empty() || self.tag.is_some() || self.role.is_some()
    }

    /// Canonicalizes `targets = ["all"]` to `all = true` and rejects ambiguous
    /// mixes.
    pub fn normalize_scope(&mut self) -> Result<(), NodError> {
        if self.all && !self.targets.is_empty() {
            return Err(NodError::config(
                "target scope cannot combine all with explicit targets",
            ));
        }
        if let Some(index) = self.targets.iter().position(|target| target == "all") {
            if self.targets.len() > 1 {
                return Err(NodError::config(
                    "target scope cannot mix `all` with explicit targets",
                ));
            }
            let _ = index;
            self.all = true;
            self.targets.clear();
        }
        let mut seen = std::collections::BTreeSet::new();
        for target in &self.targets {
            if target.trim().is_empty() {
                return Err(NodError::config("target scope names must not be empty"));
            }
            if !seen.insert(target.as_str()) {
                return Err(NodError::config(format!(
                    "target scope contains duplicate target `{target}`"
                )));
            }
        }
        self.targets.sort();
        Ok(())
    }

    /// Applies node-config `[gitops]` defaults to these options.
    pub fn apply_gitops_defaults(&mut self, gitops: &GitOpsConfig) {
        self.remote = gitops.remote.clone();
        self.branch = gitops.branch.clone();
        self.interval_secs = gitops.interval_secs;
        self.gate_interval_secs = gitops.gate_interval_secs;
        self.offline_backoff_secs = gitops.offline_backoff_secs;
        self.offline_backoff_max_secs = gitops.offline_backoff_max_secs;
        self.gone_after_secs = gitops.gone_after_secs;
        self.jitter_percent = gitops.jitter_percent;
        if let Some(scope) = gitops.scope_summary() {
            self.targets = scope.targets;
            self.all = scope.all;
            self.tag = scope.tag;
            self.role = scope.role;
        }
        self.strategy = gitops.strategy.clone();
        self.batch_size = gitops.batch_size;
        self.concurrency = gitops.concurrency;
        self.fail_fast = gitops.fail_fast;
        self.auto_rollback = gitops.auto_rollback;
        self.canary_hold_secs = gitops.canary_hold_secs;
        self.require_canary_healthy = gitops.require_canary_healthy;
        self.allow_downgrade = gitops.allow_downgrade;
        self.require_signature = gitops.require_signature;
        self.last_hosts = gitops.last_hosts.clone();
        self.build_pool = gitops.build.pool.clone();
        self.allow_self_build = gitops.build.allow_self_build;
        self.allow_local_fallback = gitops.build.allow_local_fallback;
        self.build_max_parallel = gitops.build.max_parallel;
    }

    /// Build pool configuration derived from these options.
    pub fn build_config(&self) -> crate::node_config::GitOpsBuildConfig {
        crate::node_config::GitOpsBuildConfig {
            pool: self.build_pool.clone(),
            allow_self_build: self.allow_self_build,
            allow_local_fallback: self.allow_local_fallback,
            max_parallel: self.build_max_parallel,
            ..crate::node_config::GitOpsBuildConfig::default()
        }
    }

    /// Clears any target scope so explicit CLI scope flags replace node-config scope.
    pub fn clear_scope(&mut self) {
        self.targets.clear();
        self.all = false;
        self.tag = None;
        self.role = None;
    }
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            remote: "origin".to_string(),
            branch: "main".to_string(),
            interval_secs: 60,
            gate_interval_secs: 15,
            jitter_percent: 10,
            targets: Vec::new(),
            all: false,
            tag: None,
            role: None,
            state_dir: PathBuf::from("/var/lib/nod"),
            strategy: RolloutStrategy::Batch,
            batch_size: 1,
            concurrency: 4,
            fail_fast: false,
            auto_rollback: true,
            canary_hold_secs: 0,
            require_canary_healthy: false,
            allow_downgrade: false,
            require_signature: false,
            last_hosts: Vec::new(),
            offline_backoff_secs: 60,
            offline_backoff_max_secs: 1800,
            gone_after_secs: 86400,
            notify: Vec::new(),
            json: false,
            verbose: false,
            dry_run: false,
            plan: false,
            once: false,
            builder: None,
            build_pool: Vec::new(),
            allow_self_build: true,
            allow_local_fallback: true,
            build_max_parallel: 4,
        }
    }
}

/// Outcome of a GitOps synchronization iteration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    /// Current head commit hash.
    pub commit_hash: String,
    /// Whether changes were detected and applied.
    pub applied: bool,
    /// Error message if reconciliation failed.
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_reports_serialize_and_deserialize() {
        let report = SyncReport {
            commit_hash: "a1b2c3d".to_string(),
            applied: true,
            error: None,
        };
        let json = serde_json::to_string(&report).unwrap();
        let parsed: SyncReport = serde_json::from_str(&json).unwrap();
        assert_eq!(report, parsed);
    }
    #[test]
    fn gitops_defaults_overlay_sync_options_and_scope_normalizes() {
        let gitops = crate::node_config::GitOpsConfig {
            remote: "upstream".into(),
            branch: "prod".into(),
            interval_secs: 30,
            gate_interval_secs: 10,
            targets: vec!["all".into()],
            strategy: RolloutStrategy::Canary,
            batch_size: 2,
            concurrency: 3,
            auto_rollback: false,
            last_hosts: vec!["db".into()],
            ..Default::default()
        };
        let mut options = SyncOptions::default();
        options.apply_gitops_defaults(&gitops);
        options.normalize_scope().unwrap();
        assert_eq!(options.remote, "upstream");
        assert_eq!(options.branch, "prod");
        assert_eq!(options.interval_secs, 30);
        assert_eq!(options.gate_interval_secs, 10);
        assert!(options.all);
        assert!(options.targets.is_empty());
        assert_eq!(options.strategy, RolloutStrategy::Canary);
        assert_eq!(options.batch_size, 2);
        assert_eq!(options.concurrency, 3);
        assert!(!options.auto_rollback);
        assert_eq!(options.last_hosts, vec!["db".to_string()]);
    }
}
