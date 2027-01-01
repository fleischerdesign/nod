//! Pure gate record and report types for `config_gate` (CFG-4c E11–E13).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config_drv_diff::SystemDerivationDiff;
use crate::config_intent::DriftFinding;
use crate::config_intent::{canonical_compact_value, ClosureAttribution, GateDecision};
use crate::time::Timestamp;

/// Persisted gate record schema version.
pub const GATE_SCHEMA_VERSION: u32 = 1;

/// Operator accepts recorded with a gate proof.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateAccepts {
    /// Systems accepted for cross-system references.
    #[serde(default)]
    pub accept_cross_system: Vec<String>,
    /// Whether drift findings were accepted.
    #[serde(default)]
    pub accept_drift: bool,
}

/// Per-system persisted gate record entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateSystemRecord {
    /// System name.
    pub system: String,
    /// Revision toplevel drvPath when evaluated.
    #[serde(default)]
    pub drv_path: Option<String>,
    /// Whether the system was inside S (changed intent scopes).
    pub in_scope: bool,
    /// I3 attribution result.
    pub attribution: ClosureAttribution,
}

/// Deterministic gate record written under `<git-common-dir>/nod-config/gates`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateRecord {
    /// Record schema version (1).
    pub schema_version: u32,
    /// Base commit id.
    pub base_commit: String,
    /// Base tree id.
    pub base_tree: String,
    /// Revision commit id.
    pub revision_commit: String,
    /// Revision tree id.
    pub revision_tree: String,
    /// Loader version marker, when canonical.
    #[serde(default)]
    pub loader_version: Option<String>,
    /// Loader file digest, when present.
    #[serde(default)]
    pub loader_digest: Option<String>,
    /// `flake.lock` digest (or `none`).
    pub lock_digest: String,
    /// Evaluator environment digest.
    pub environment_digest: String,
    /// Revision intent-set digest.
    pub intent_set_digest: String,
    /// Added/removed/modified intent ids, sorted.
    #[serde(default)]
    pub changed_ids: Vec<String>,
    /// S: union of changed intent scopes, sorted.
    #[serde(default)]
    pub in_scope_systems: Vec<String>,
    /// Per-system record rows, sorted by system.
    #[serde(default)]
    pub systems: Vec<GateSystemRecord>,
    /// Accepts used for this proof.
    pub accepts: GateAccepts,
    /// Proof/gate decision.
    pub decision: GateDecision,
    /// Creation timestamp (not part of the digest).
    pub created: Timestamp,
    /// Actor label (not part of the digest).
    pub actor: String,
    /// SHA-256 of the canonical record without digest/created/actor.
    #[serde(default)]
    pub gate_digest: String,
}

impl GateRecord {
    /// Computes the deterministic gate digest over the record without
    /// `gate_digest`, `created` and `actor`.
    pub fn compute_gate_digest(&self) -> String {
        let value = serde_json::json!({
            "schema_version": self.schema_version,
            "base_commit": self.base_commit,
            "base_tree": self.base_tree,
            "revision_commit": self.revision_commit,
            "revision_tree": self.revision_tree,
            "loader_version": self.loader_version,
            "loader_digest": self.loader_digest,
            "lock_digest": self.lock_digest,
            "environment_digest": self.environment_digest,
            "intent_set_digest": self.intent_set_digest,
            "changed_ids": self.changed_ids,
            "in_scope_systems": self.in_scope_systems,
            "systems": self.systems,
            "accepts": self.accepts,
            "decision": self.decision,
        });
        let canonical = canonical_compact_value(&value);
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Stamps `gate_digest` from the deterministic canonical record.
    pub fn stamped(mut self) -> Self {
        self.gate_digest = self.compute_gate_digest();
        self
    }

    /// Validates that the stored digest matches the record content.
    pub fn verify_digest(&self) -> bool {
        !self.gate_digest.is_empty() && self.gate_digest == self.compute_gate_digest()
    }
}

/// Per-system gate report row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateSystemReport {
    /// System name.
    pub system: String,
    /// Revision toplevel drvPath when evaluated.
    #[serde(default)]
    pub drv_path: Option<String>,
    /// Whether the system was in S.
    pub in_scope: bool,
    /// I3 attribution result.
    pub attribution: ClosureAttribution,
    /// Derivation-graph diff when the system was outside S and changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derivation_diff: Option<SystemDerivationDiff>,
}

/// `config_gate` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GateReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Gate record digest when satisfied and recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_digest: Option<String>,
    /// Whether a gate record was written.
    pub recorded: bool,
    /// Base commit id.
    pub base_commit: String,
    /// Base tree id.
    pub base_tree: String,
    /// Revision commit id.
    pub revision_commit: String,
    /// Revision tree id.
    pub revision_tree: String,
    /// Loader version marker.
    #[serde(default)]
    pub loader_version: Option<String>,
    /// Loader digest.
    #[serde(default)]
    pub loader_digest: Option<String>,
    /// `flake.lock` digest.
    pub lock_digest: String,
    /// Environment digest.
    pub environment_digest: String,
    /// Revision intent-set digest.
    pub intent_set_digest: String,
    /// Changed intent ids.
    #[serde(default)]
    pub changed_ids: Vec<String>,
    /// S: changed intent scope union.
    #[serde(default)]
    pub in_scope_systems: Vec<String>,
    /// Per-system gate rows.
    #[serde(default)]
    pub systems: Vec<GateSystemReport>,
    /// Accepts used.
    pub accepts: GateAccepts,
    /// Drift findings on the revision (blocking unless accepted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<DriftFinding>,
    /// Gate decision.
    pub decision: GateDecision,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_intent::{ClosureAttribution, GateDecision};
    use crate::time::now;

    fn record() -> GateRecord {
        GateRecord {
            schema_version: GATE_SCHEMA_VERSION,
            base_commit: "a".repeat(40),
            base_tree: "tree-a".into(),
            revision_commit: "b".repeat(40),
            revision_tree: "tree-b".into(),
            loader_version: Some("2".into()),
            loader_digest: Some("loader".into()),
            lock_digest: "lock".into(),
            environment_digest: "env".into(),
            intent_set_digest: "set".into(),
            changed_ids: vec!["set-opt".into()],
            in_scope_systems: vec!["alpha".into()],
            systems: vec![GateSystemRecord {
                system: "alpha".into(),
                drv_path: Some("/nix/store/a.drv".into()),
                in_scope: true,
                attribution: ClosureAttribution::Unchanged,
            }],
            accepts: GateAccepts::default(),
            decision: GateDecision {
                required: vec!["schema_syntax".into()],
                satisfied: true,
                blocking: Vec::new(),
            },
            created: now(),
            actor: "user:test".into(),
            gate_digest: String::new(),
        }
    }

    #[test]
    fn gate_digest_is_deterministic_and_sensitive_to_record_fields() {
        let first = record().stamped();
        let second = record().stamped();
        assert_eq!(first.gate_digest, second.gate_digest);
        assert_eq!(first.gate_digest.len(), 64);
        assert!(first.verify_digest());

        // created, actor and the digest field are excluded.
        let mut metadata = first.clone();
        metadata.created = now();
        metadata.actor = "user:other".into();
        metadata.gate_digest = "0".repeat(64);
        assert_eq!(metadata.compute_gate_digest(), first.gate_digest);

        for mutate in [
            |r: &mut GateRecord| r.base_commit = "c".repeat(40),
            |r: &mut GateRecord| r.revision_tree = "other".into(),
            |r: &mut GateRecord| r.loader_version = Some("1".into()),
            |r: &mut GateRecord| r.lock_digest = "lock2".into(),
            |r: &mut GateRecord| r.environment_digest = "env2".into(),
            |r: &mut GateRecord| r.intent_set_digest = "set2".into(),
            |r: &mut GateRecord| r.changed_ids.push("add-x".into()),
            |r: &mut GateRecord| r.in_scope_systems.push("beta".into()),
            |r: &mut GateRecord| r.accepts.accept_drift = true,
            |r: &mut GateRecord| r.systems[0].attribution = ClosureAttribution::HandChange,
            |r: &mut GateRecord| r.decision.satisfied = false,
        ] {
            let mut changed = record().stamped();
            mutate(&mut changed);
            assert_ne!(
                changed.compute_gate_digest(),
                first.gate_digest,
                "digest must change when record fields change"
            );
        }
        // Tampering is detected.
        let mut tampered = first.clone();
        tampered.base_tree = "evil".into();
        assert!(!tampered.verify_digest());
        let json = serde_json::to_string(&first).unwrap();
        let back: GateRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, first);
        assert!(back.verify_digest());
    }
}
