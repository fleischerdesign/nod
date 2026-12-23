//! Domain audit value objects (ADR-003 observability, v2).
//!
//! `AuditEntry` is the immutable, dependency-free record of one operational
//! outcome. It crosses the `AuditStorePort` seam so the persistent adapter
//! and the audit-log use case agree on shape (ADR-001).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::actor::Actor;
use crate::event::RunId;
use crate::time::{now, Timestamp};

/// Schema version stamped on signed daemon audit entries.
pub const AUDIT_ENTRY_VERSION: u32 = 4;
/// Fixed previous hash for the first (genesis) signed audit entry.
pub const AUDIT_GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// What kind of operation produced an audit entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditOperation {
    /// A fleet deployment (switch/test/boot or reboot).
    Deploy,
    /// A single-host rollback.
    Rollback,
    /// A reconciliation cycle.
    Sync,
    /// A provider-specific operation.
    Provider,
    /// A provider reconcile run.
    Reconcile,
    /// Agent credential administration.
    Agent,
    /// Approval creation, request or consumption.
    Approval,
    /// Artifact/store transfer, export, import or cache serving.
    Store,
    /// CLI-only utility command.
    Cli,
    /// Optional argv-only `exec.command` invocation.
    Command,
}

impl AuditOperation {
    /// Stable snake_case label.
    pub fn as_str(self) -> &'static str {
        match self {
            AuditOperation::Deploy => "deploy",
            AuditOperation::Rollback => "rollback",
            AuditOperation::Sync => "sync",
            AuditOperation::Provider => "provider",
            AuditOperation::Reconcile => "reconcile",
            AuditOperation::Agent => "agent",
            AuditOperation::Approval => "approval",
            AuditOperation::Store => "store",
            AuditOperation::Cli => "cli",
            AuditOperation::Command => "command",
        }
    }
}

/// One recorded operation outcome in the audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditEntry {
    /// When the outcome was recorded (RFC 3339 UTC).
    pub at: Timestamp,
    /// Host or provider the entry is about.
    pub host: String,
    /// Which kind of operation ran.
    pub operation: AuditOperation,
    /// The terminal outcome (`completed`, `rolled_back`, `failed`, ...).
    pub outcome: String,
    /// Revision involved, when known.
    #[serde(default)]
    pub revision: Option<String>,
    /// Wall-clock duration in milliseconds, when measured.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Operator-facing detail, when useful.
    #[serde(default)]
    pub detail: Option<String>,
    /// Authenticated actor that performed the operation, when known.
    #[serde(default)]
    pub actor: Option<Actor>,
    /// Deployment/reconcile run identifier, when known.
    #[serde(default)]
    pub run_id: Option<RunId>,
    /// Signed audit entry schema version, when signed by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// Monotonic sequence number in the signed daemon audit log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Previous entry hash (the fixed genesis hash for sequence 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_hash: Option<String>,
    /// SHA-256 of the canonical entry excluding hash and signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// Ed25519 signature (hex) over the entry hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Signing key identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

impl AuditEntry {
    /// Builds an entry stamped at the current time.
    pub fn new(
        host: impl Into<String>,
        operation: AuditOperation,
        outcome: impl Into<String>,
    ) -> Self {
        Self {
            at: now(),
            host: host.into(),
            operation,
            outcome: outcome.into(),
            revision: None,
            duration_ms: None,
            detail: None,
            actor: None,
            run_id: None,
            version: None,
            seq: None,
            prev_hash: None,
            hash: None,
            signature: None,
            key_id: None,
        }
    }

    /// Builds an entry with an explicit timestamp (used at boundaries/tests).
    pub fn at(
        at: Timestamp,
        host: impl Into<String>,
        operation: AuditOperation,
        outcome: impl Into<String>,
    ) -> Self {
        Self {
            at,
            host: host.into(),
            operation,
            outcome: outcome.into(),
            revision: None,
            duration_ms: None,
            detail: None,
            actor: None,
            run_id: None,
            version: None,
            seq: None,
            prev_hash: None,
            hash: None,
            signature: None,
            key_id: None,
        }
    }

    /// Attaches the authenticated actor.
    pub fn with_actor(mut self, actor: Option<Actor>) -> Self {
        self.actor = actor;
        self
    }

    /// Attaches the run identifier.
    pub fn with_run_id(mut self, run_id: Option<RunId>) -> Self {
        self.run_id = run_id;
        self
    }

    /// Attaches the revision involved.
    pub fn with_revision(mut self, revision: impl Into<String>) -> Self {
        self.revision = Some(revision.into());
        self
    }

    /// Attaches a measured duration.
    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = Some(duration_ms);
        self
    }

    /// Whether the entry carries signed daemon audit fields.
    pub fn is_signed(&self) -> bool {
        self.version.is_some() && self.hash.is_some() && self.signature.is_some()
    }

    /// Attaches operator-facing detail.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    #[test]
    fn entry_round_trips_through_json_with_rfc3339_timestamp() {
        let entry = AuditEntry::at(
            from_unix_secs(1_700_000_000),
            "atlas",
            AuditOperation::Deploy,
            "completed",
        )
        .with_revision("abc123")
        .with_duration_ms(1500)
        .with_detail("all hosts healthy")
        .with_actor(Some(Actor {
            uid: 1000,
            user: "alice".into(),
            groups: vec!["ops".into()],

            agent: None,
        }))
        .with_run_id(Some(RunId("run-1".into())));
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"operation\":\"deploy\""), "got: {json}");
        assert!(json.contains("\"at\":\"2023-11-14T22:13:20"), "got: {json}");
        let back: AuditEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(entry, back);
        assert_eq!(back.host, "atlas");
        assert_eq!(back.revision.as_deref(), Some("abc123"));
        assert_eq!(back.duration_ms, Some(1500));
    }

    #[test]
    fn audit_actor_can_carry_an_agent_identity() {
        let entry = AuditEntry::at(
            from_unix_secs(1_700_000_000),
            "atlas",
            AuditOperation::Deploy,
            "completed",
        )
        .with_actor(Some(Actor {
            uid: 1000,
            user: "alice".into(),
            groups: vec!["ops".into()],
            agent: Some("ci".into()),
        }));
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"agent\":\"ci\""), "got: {json}");
        let back: AuditEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.actor.as_ref().and_then(|actor| actor.agent.as_deref()),
            Some("ci")
        );
    }

    #[test]
    fn operation_labels_are_snake_case() {
        for (operation, expected) in [
            (AuditOperation::Deploy, "deploy"),
            (AuditOperation::Rollback, "rollback"),
            (AuditOperation::Sync, "sync"),
            (AuditOperation::Provider, "provider"),
            (AuditOperation::Reconcile, "reconcile"),
            (AuditOperation::Agent, "agent"),
            (AuditOperation::Approval, "approval"),
            (AuditOperation::Cli, "cli"),
        ] {
            assert_eq!(operation.as_str(), expected);
            assert_eq!(
                serde_json::to_string(&operation).unwrap(),
                format!("\"{expected}\"")
            );
        }
    }
}
