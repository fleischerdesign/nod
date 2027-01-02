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
use crate::trust::Principal;

/// Schema version stamped on signed daemon audit entries.
pub const AUDIT_ENTRY_VERSION: u32 = 5;
/// Fixed previous hash for the first (genesis) signed audit entry.
pub const AUDIT_GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Open operation id/category recorded in an audit entry.
///
/// Core operations use the associated constructors below; plugins and CLI
/// capabilities may record any validated operation id (trimmed, non-empty,
/// bounded, no whitespace or control characters).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct AuditOperation(String);

impl AuditOperation {
    /// A fleet deployment (switch/test/boot or reboot).
    pub fn deploy() -> Self {
        Self("deploy".into())
    }
    /// A single-host rollback.
    pub fn rollback() -> Self {
        Self("rollback".into())
    }
    /// A reconciliation cycle.
    pub fn sync() -> Self {
        Self("sync".into())
    }
    /// A provider-specific operation.
    pub fn provider() -> Self {
        Self("provider".into())
    }
    /// An integration reconcile run.
    pub fn reconcile() -> Self {
        Self("reconcile".into())
    }
    /// Agent credential administration.
    pub fn agent() -> Self {
        Self("agent".into())
    }
    /// Approval creation, request or consumption.
    pub fn approval() -> Self {
        Self("approval".into())
    }
    /// Artifact/store transfer, export, import or cache serving.
    pub fn store() -> Self {
        Self("store".into())
    }
    /// Cache engine upload, verification, GC, pin or admin operation.
    pub fn cache() -> Self {
        Self("cache".into())
    }
    /// CLI-only utility command.
    pub fn cli() -> Self {
        Self("cli".into())
    }
    /// Optional argv-only `exec.command` invocation.
    pub fn command() -> Self {
        Self("command".into())
    }
    /// Policy update/reload or platform policy change.
    pub fn policy() -> Self {
        Self("policy".into())
    }
    /// Enrollment, rotation, revocation or identity administration.
    pub fn identity() -> Self {
        Self("identity".into())
    }
    /// Authority/lease or desired-state change.
    pub fn authority() -> Self {
        Self("authority".into())
    }
    /// Audit forwarding or verification administration.
    pub fn audit() -> Self {
        Self("audit".into())
    }
    /// GitOps pull permit acceptance or execution.
    pub fn pull() -> Self {
        Self("pull".into())
    }
    /// Customer-held release authorization acceptance/rejection (ADR-091).
    pub fn authorization() -> Self {
        Self("authorization".into())
    }
    /// Distributed build planning, leases, execution, verification or campaign
    /// administration.
    pub fn build() -> Self {
        Self("build".into())
    }
    /// Configuration-layer commit, proposal or workspace operation.
    pub fn config() -> Self {
        Self("config".into())
    }

    /// Parses and validates an open operation id.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, crate::errors::NodError> {
        let value = value.as_ref();
        if value.is_empty() {
            return Err(crate::errors::NodError::config(
                "audit operation must not be empty",
            ));
        }
        if value.trim() != value {
            return Err(crate::errors::NodError::config(format!(
                "audit operation `{value}` must not have leading or trailing whitespace"
            )));
        }
        if value.len() > 128 {
            return Err(crate::errors::NodError::config(format!(
                "audit operation `{value}` exceeds 128 characters"
            )));
        }
        if value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(crate::errors::NodError::config(format!(
                "audit operation `{value}` must not contain whitespace or control characters"
            )));
        }
        Ok(Self(value.to_string()))
    }

    /// Stable label.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AuditOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for AuditOperation {
    type Error = crate::errors::NodError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<AuditOperation> for String {
    fn from(value: AuditOperation) -> Self {
        value.0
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
    /// Full actor chain for platform/peer/delegated operations.
    #[serde(default)]
    pub actor_chain: Vec<Principal>,
    /// Correlation id for request/audit correlation across nodes.
    #[serde(default)]
    pub correlation_id: Option<String>,
    /// Executor node/capability that performed the operation, when known.
    #[serde(default)]
    pub executor: Option<String>,
    /// Capability id associated with the operation, when known.
    #[serde(default)]
    pub capability: Option<String>,
    /// Plan hash bound to the operation, when known.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Approval id consumed for the operation, when known.
    #[serde(default)]
    pub approval_id: Option<String>,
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
            actor_chain: Vec::new(),
            correlation_id: None,
            executor: None,
            capability: None,
            plan_hash: None,
            approval_id: None,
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
            actor_chain: Vec::new(),
            correlation_id: None,
            executor: None,
            capability: None,
            plan_hash: None,
            approval_id: None,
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

    /// Attaches the full actor chain.
    pub fn with_actor_chain(mut self, actor_chain: Vec<Principal>) -> Self {
        self.actor_chain = actor_chain;
        self
    }

    /// Attaches a correlation id.
    pub fn with_correlation_id(mut self, correlation_id: impl Into<String>) -> Self {
        self.correlation_id = Some(correlation_id.into());
        self
    }

    /// Attaches the executor label.
    pub fn with_executor(mut self, executor: impl Into<String>) -> Self {
        self.executor = Some(executor.into());
        self
    }

    /// Attaches the capability id.
    pub fn with_capability(mut self, capability: impl Into<String>) -> Self {
        self.capability = Some(capability.into());
        self
    }

    /// Attaches the plan hash.
    pub fn with_plan_hash(mut self, plan_hash: impl Into<String>) -> Self {
        self.plan_hash = Some(plan_hash.into());
        self
    }

    /// Attaches the consumed approval id.
    pub fn with_approval_id(mut self, approval_id: impl Into<String>) -> Self {
        self.approval_id = Some(approval_id.into());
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
            AuditOperation::deploy(),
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
            AuditOperation::deploy(),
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
            (AuditOperation::deploy(), "deploy"),
            (AuditOperation::rollback(), "rollback"),
            (AuditOperation::sync(), "sync"),
            (AuditOperation::provider(), "provider"),
            (AuditOperation::reconcile(), "reconcile"),
            (AuditOperation::agent(), "agent"),
            (AuditOperation::approval(), "approval"),
            (AuditOperation::cli(), "cli"),
        ] {
            assert_eq!(operation.as_str(), expected);
            assert_eq!(
                serde_json::to_string(&operation).unwrap(),
                format!("\"{expected}\"")
            );
        }
    }
}
