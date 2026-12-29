//! Verified integration declaration history (ADR-089).
//!
//! Every successful verified apply of an integration records the resolved
//! declaration under the integration state directory, keyed by declaration
//! name. A rollback converges on the newest non-active verified declaration
//! using the same reconciler and that snapshot's policy; the history never
//! stores credential values (only environment names and environment-file
//! paths).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::desired::Desired;
use crate::policy::Policy;
use crate::provider::{IntegrationFailurePolicy, IntegrationOrder};

/// Schema version of `<integration>.revisions.json`.
pub const INTEGRATION_REVISION_HISTORY_VERSION: u32 = 1;

/// Maximum verified declarations retained per integration.
pub const INTEGRATION_REVISION_HISTORY_LIMIT: usize = 20;

fn current_version() -> u32 {
    INTEGRATION_REVISION_HISTORY_VERSION
}

/// One verified declaration snapshot.
///
/// The fields are the declaration needed to re-run the integration: no
/// environment values and no environment-file contents are recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegrationVerifiedRevision {
    /// Revision label (Git commit or deterministic local digest).
    pub revision: String,
    /// Unix time the declaration was last verified by a successful apply.
    pub verified_at: u64,
    /// Provider adapter executable.
    pub command: PathBuf,
    /// Provider settings.
    #[serde(default)]
    pub settings: serde_json::Value,
    /// Resolved desired state.
    pub desired: Desired,
    /// Declaration apply mode.
    pub apply: bool,
    /// Daemon cadence in seconds.
    pub interval_secs: u64,
    /// Per-operation timeout in seconds.
    pub timeout_secs: u64,
    /// Ordering relative to host sweeps.
    pub order: IntegrationOrder,
    /// Environment variable names forwarded to the provider adapter.
    #[serde(default)]
    pub env: Vec<String>,
    /// Environment files declaring the allowlisted variables.
    #[serde(default)]
    pub env_files: Vec<PathBuf>,
    /// Deletion policy.
    #[serde(default)]
    pub policy: Policy,
    /// Other integrations this integration depends on.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Rollout-coupled failure policy.
    #[serde(default)]
    pub failure_policy: IntegrationFailurePolicy,
    /// Explicit host placement; `None` matches every host.
    #[serde(default)]
    pub runs_on: Option<String>,
}

/// Versioned history for one integration, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegrationRevisionHistory {
    /// Schema version of the document.
    #[serde(default = "current_version")]
    pub version: u32,
    /// Integration (declaration key) the history belongs to.
    pub integration: String,
    /// Verified declarations, oldest first. The newest entry is active.
    #[serde(default)]
    pub entries: Vec<IntegrationVerifiedRevision>,
}

impl IntegrationRevisionHistory {
    /// An empty history for `integration`.
    pub fn new(integration: impl Into<String>) -> Self {
        Self {
            version: INTEGRATION_REVISION_HISTORY_VERSION,
            integration: integration.into(),
            entries: Vec::new(),
        }
    }

    /// The newest verified declaration, which is the active one.
    pub fn active(&self) -> Option<&IntegrationVerifiedRevision> {
        self.entries.last()
    }

    /// The newest verified declaration whose revision differs from the active
    /// one.
    ///
    /// This is the rollback target: the previous verified declaration. A
    /// history with a single verified revision has no target.
    pub fn rollback_target(&self) -> Option<&IntegrationVerifiedRevision> {
        let active = self.active()?;
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.revision != active.revision)
    }

    /// Records a verified declaration.
    ///
    /// The same revision as the newest entry updates that entry in place; a
    /// different revision pushes a new newest entry. The history is bounded by
    /// dropping the oldest entries.
    pub fn record(&mut self, entry: IntegrationVerifiedRevision) {
        self.version = INTEGRATION_REVISION_HISTORY_VERSION;
        if self
            .entries
            .last()
            .is_some_and(|current| current.revision == entry.revision)
        {
            if let Some(current) = self.entries.last_mut() {
                *current = entry;
            }
        } else {
            self.entries.push(entry);
        }
        if self.entries.len() > INTEGRATION_REVISION_HISTORY_LIMIT {
            let excess = self.entries.len() - INTEGRATION_REVISION_HISTORY_LIMIT;
            self.entries.drain(0..excess);
        }
    }

    /// Truncates the history so `revision` becomes the newest entry.
    ///
    /// Returns `false` without changing the history when `revision` is not
    /// present.
    pub fn truncate_to(&mut self, revision: &str) -> bool {
        let Some(index) = self
            .entries
            .iter()
            .rposition(|entry| entry.revision == revision)
        else {
            return false;
        };
        self.entries.truncate(index + 1);
        self.version = INTEGRATION_REVISION_HISTORY_VERSION;
        true
    }

    /// Trims an oversized history to the configured bound.
    pub fn normalize(&mut self) {
        if self.entries.len() > INTEGRATION_REVISION_HISTORY_LIMIT {
            let excess = self.entries.len() - INTEGRATION_REVISION_HISTORY_LIMIT;
            self.entries.drain(0..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::DesiredResource;

    fn declaration(revision: &str, value: &str) -> IntegrationVerifiedRevision {
        IntegrationVerifiedRevision {
            revision: revision.to_string(),
            verified_at: 1,
            command: PathBuf::from("/usr/bin/provider"),
            settings: serde_json::json!({}),
            desired: Desired {
                resources: vec![DesiredResource {
                    kind: "example.record".into(),
                    id: "one".into(),
                    attributes: serde_json::json!({"value": value}),
                }],
                absent: Vec::new(),
                derive: Vec::new(),
            },
            apply: true,
            interval_secs: 300,
            timeout_secs: 60,
            order: IntegrationOrder::Independent,
            env: vec!["TOKEN".into()],
            env_files: vec![PathBuf::from("/run/secrets/a.env")],
            policy: Policy::default(),
            depends_on: Vec::new(),
            failure_policy: IntegrationFailurePolicy::Abort,
            runs_on: None,
        }
    }

    #[test]
    fn same_revision_updates_newest_and_new_revision_pushes() {
        let mut history = IntegrationRevisionHistory::new("example");
        history.record(declaration("rev1", "one"));
        assert_eq!(history.entries.len(), 1);
        let mut updated = declaration("rev1", "two");
        updated.verified_at = 2;
        history.record(updated.clone());
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.active().unwrap(), &updated);
        history.record(declaration("rev2", "three"));
        assert_eq!(history.entries.len(), 2);
        assert_eq!(history.active().unwrap().revision, "rev2");
    }

    #[test]
    fn rollback_target_is_newest_non_active_and_truncate_makes_it_active() {
        let mut history = IntegrationRevisionHistory::new("example");
        history.record(declaration("rev1", "one"));
        assert!(history.rollback_target().is_none());
        history.record(declaration("rev2", "two"));
        history.record(declaration("rev3", "three"));
        assert_eq!(history.rollback_target().unwrap().revision, "rev2");
        assert!(history.truncate_to("rev2"));
        assert_eq!(history.active().unwrap().revision, "rev2");
        assert_eq!(history.entries.len(), 2);
        assert!(!history.truncate_to("missing"));
        assert_eq!(history.entries.len(), 2);
    }

    #[test]
    fn history_is_bounded_to_twenty_entries() {
        let mut history = IntegrationRevisionHistory::new("example");
        for index in 0..(INTEGRATION_REVISION_HISTORY_LIMIT + 5) {
            history.record(declaration(&format!("rev{index}"), "x"));
        }
        assert_eq!(history.entries.len(), INTEGRATION_REVISION_HISTORY_LIMIT);
        assert_eq!(history.entries.first().unwrap().revision, "rev5");
        assert_eq!(
            history.active().unwrap().revision,
            format!("rev{}", INTEGRATION_REVISION_HISTORY_LIMIT + 4)
        );
    }

    #[test]
    fn history_round_trips_without_environment_values() {
        let mut history = IntegrationRevisionHistory::new("example");
        history.record(declaration("rev1", "one"));
        let json = serde_json::to_string(&history).unwrap();
        assert!(json.contains("\"version\":1"));
        assert!(json.contains("\"revision\":\"rev1\""));
        assert!(json.contains("\"env\":[\"TOKEN\"]"));
        assert!(json.contains("\"env_files\":[\"/run/secrets/a.env\"]"));
        assert!(!json.contains("secret-value"));
        let decoded: IntegrationRevisionHistory = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, history);
    }
}
