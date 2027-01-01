//! Pure hand-boundary report types for `config_handover` (CFG-4c E6/E7).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config_drv_diff::SystemDerivationDiff;
use crate::config_intent::{GateDecision, IndexSummary, ProposeOutcome};
use crate::config_workspace::EvidenceSummary;

/// Handover operation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HandoverKind {
    /// Release hand definitions into an intent after patch proof.
    Release,
    /// Detach intents into hand Nix (with an optional patch).
    Detach,
}

impl HandoverKind {
    /// Stable operation token (`release` / `detach`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Detach => "detach",
        }
    }
}

/// Per-system handover equivalence report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HandoverSystemReport {
    /// System name.
    pub system: String,
    /// Toplevel drvPath before the write (P).
    #[serde(default)]
    pub before_drv_path: Option<String>,
    /// Toplevel drvPath after the write (Q).
    #[serde(default)]
    pub after_drv_path: Option<String>,
    /// Failed assertions at P.
    #[serde(default)]
    pub before_failed_assertions: Vec<String>,
    /// Failed assertions at Q.
    #[serde(default)]
    pub after_failed_assertions: Vec<String>,
    /// Derivation-graph attribution when drvPaths differ.
    pub derivation_diff: SystemDerivationDiff,
}

/// Complete `config_handover` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HandoverReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Handover kind.
    pub kind: HandoverKind,
    /// Outcome (`kept`, `dry_run`, `reverted`).
    pub outcome: ProposeOutcome,
    /// Requested human reason.
    pub reason: String,
    /// Named intent ids, sorted.
    pub intents: Vec<String>,
    /// Exact patch digest when a patch was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_digest: Option<String>,
    /// Proposal digest for committing a kept handover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_digest: Option<String>,
    /// Resulting intent-set digest (after detach deletions).
    pub intent_set_digest: String,
    /// Per-system equivalence evidence.
    #[serde(default)]
    pub systems: Vec<HandoverSystemReport>,
    /// Handover gate decision (levels 0/1, equivalence, ownership).
    pub gate: GateDecision,
    /// Touched repository-relative paths (hand + intent files).
    #[serde(default)]
    pub touched_paths: Vec<String>,
    /// Git index final state.
    pub index: IndexSummary,
    /// Evidence summary for a kept handover (commit path).
    #[serde(default)]
    pub evidence: EvidenceSummary,
}
