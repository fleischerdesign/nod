//! Pure workspace, commit, undo and equivalence types for the CFG-4a
//! existing-repository intent compiler (spec §19).
//!
//! No I/O, no Git commands and no Nix syntax live here. Git infrastructure
//! supplies file/diff receipts and the application layer drives the state
//! machines; domain functions decide allowlists, inverses, committability and
//! equivalence gates.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};

use crate::config_intent::{
    validate_document, GateDecision, IndexSummary, IntentChange, IntentId, IntentSet, LoaderSummary,
};
use crate::config_layer::{ProofFailure, ProofReason, SourceState};
use crate::errors::NodError;
use crate::time::Timestamp;

/// Schema version of new CFG-4a report DTOs.
pub const CFG4_REPORT_SCHEMA_VERSION: u32 = 1;
/// Schema version of persisted evidence records.
pub const EVIDENCE_SCHEMA_VERSION: u32 = 1;
/// Maximum commit subject length in characters.
pub const MAX_COMMIT_SUBJECT_CHARS: usize = 72;

/// Repository-relative loader path.
pub const NOD_LOADER_PATH: &str = "nod/loader.nix";
/// Repository-relative intents directory.
pub const NOD_INTENTS_DIR: &str = "nod/intents";
/// Repository-relative intents keep file.
pub const NOD_GITKEEP_PATH: &str = "nod/intents/.gitkeep";

/// Commit trailer names (stable, contract order).
pub const TRAILER_PROPOSAL_DIGEST: &str = "Nod-Proposal-Digest";
/// Intent-set digest trailer.
pub const TRAILER_INTENT_SET_DIGEST: &str = "Nod-Intent-Set-Digest";
/// Operation trailer.
pub const TRAILER_OPERATION: &str = "Nod-Operation";
/// Actor trailer.
pub const TRAILER_ACTOR: &str = "Nod-Actor";
/// Undo target trailer.
pub const TRAILER_REVERTS: &str = "Nod-Reverts";
/// Verified patch digest trailer (CFG-4c E8).
pub const TRAILER_PATCH_DIGEST: &str = "Nod-Patch-Digest";

/// A nod-owned repository path from the layout v1 allowlist:
/// `nod/loader.nix`, `nod/intents/.gitkeep` or `nod/intents/<id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct NodPath(String);

impl NodPath {
    /// Validates a path against the v1 allowlist.
    pub fn parse(value: &str) -> Result<Self, NodError> {
        if value == NOD_LOADER_PATH || value == NOD_GITKEEP_PATH {
            return Ok(Self(value.to_string()));
        }
        if let Some(file) = value.strip_prefix("nod/intents/") {
            if let Some(stem) = file.strip_suffix(".json") {
                if IntentId::parse(stem).is_ok() {
                    return Ok(Self(value.to_string()));
                }
            }
        }
        Err(NodError::config_layer(
            "config.layout_unsupported",
            format!("path `{value}` is not a nod-owned layout v1 path"),
        ))
    }

    /// The loader path.
    pub fn loader() -> Self {
        Self(NOD_LOADER_PATH.to_string())
    }

    /// The intents keep-file path.
    pub fn gitkeep() -> Self {
        Self(NOD_GITKEEP_PATH.to_string())
    }

    /// The intent file path for one id.
    pub fn intent(id: &IntentId) -> Self {
        Self(format!("{NOD_INTENTS_DIR}/{}", id.file_name()))
    }

    /// Path as a repository-relative string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is `nod/loader.nix`.
    pub fn is_loader(&self) -> bool {
        self.0 == NOD_LOADER_PATH
    }

    /// Whether this is `nod/intents/.gitkeep`.
    pub fn is_gitkeep(&self) -> bool {
        self.0 == NOD_GITKEEP_PATH
    }

    /// The intent id for `nod/intents/<id>.json`.
    pub fn intent_id(&self) -> Option<IntentId> {
        let file = self.0.strip_prefix("nod/intents/")?;
        let stem = file.strip_suffix(".json")?;
        IntentId::parse(stem).ok()
    }
}

impl fmt::Display for NodPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for NodPath {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl<'de> Deserialize<'de> for NodPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        NodPath::parse(&value).map_err(de::Error::custom)
    }
}

impl JsonSchema for NodPath {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "NodPath".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::NodPath").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "A nod-owned layout v1 path (loader, .gitkeep or intent file)."
        })
    }
}

/// One nod-owned workspace write: create/update when `content` is `Some`,
/// delete when `content` is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceWrite {
    /// Allowlisted nod path.
    pub path: NodPath,
    /// File bytes to write, or `None` to delete the path.
    #[serde(default)]
    pub content: Option<Vec<u8>>,
}

impl WorkspaceWrite {
    /// Creates an upsert write.
    pub fn write(path: NodPath, content: Vec<u8>) -> Self {
        Self {
            path,
            content: Some(content),
        }
    }

    /// Creates a delete write.
    pub fn delete(path: NodPath) -> Self {
        Self {
            path,
            content: None,
        }
    }
}

/// Validated Git branch name (git-check-ref-format subset; adapter also runs
/// `git check-ref-format --branch`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct BranchName(String);

impl BranchName {
    /// Parses and validates a branch name. Names starting with `-` are
    /// refused (B22).
    pub fn parse(raw: &str) -> Result<Self, NodError> {
        let invalid = |detail: String| NodError::config_layer("config.branch_invalid", detail);
        if raw.is_empty() {
            return Err(invalid("branch name must not be empty".to_string()));
        }
        if raw.starts_with('-') {
            return Err(invalid("branch name must not start with `-`".to_string()));
        }
        if raw == "@" || raw.starts_with('/') || raw.ends_with('/') || raw.ends_with('.') {
            return Err(invalid(format!("invalid branch name `{raw}`")));
        }
        if raw.contains("..")
            || raw.contains("@{")
            || raw.contains("//")
            || raw.contains('\\')
            || raw
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[".contains(c))
        {
            return Err(invalid(format!("invalid branch name `{raw}`")));
        }
        if raw.split('/').any(|component| {
            component.is_empty()
                || component.starts_with('.')
                || component.ends_with('.')
                || component.ends_with(".lock")
                || component == "@"
        }) {
            return Err(invalid(format!("invalid branch name `{raw}`")));
        }
        Ok(Self(raw.to_string()))
    }

    /// Branch name as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Ref name under `refs/heads/`.
    pub fn ref_name(&self) -> String {
        format!("refs/heads/{}", self.0)
    }
}

impl fmt::Display for BranchName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BranchName {
    type Err = NodError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl<'de> Deserialize<'de> for BranchName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        BranchName::parse(&value).map_err(de::Error::custom)
    }
}

impl JsonSchema for BranchName {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "BranchName".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::BranchName").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Validated Git branch name (must not start with `-`)."
        })
    }
}

/// Where a commit updates a ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommitTarget {
    /// Update the currently checked-out branch (compare-and-set).
    CurrentBranch,
    /// Create a new branch (create-only) without moving the checkout.
    NewBranch(BranchName),
}

/// Rendered deterministic commit message: subject, body reason and trailers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMessage {
    /// One-line subject (≤72 characters).
    pub subject: String,
    /// Body text (proposal reason).
    pub body: String,
    /// Trailers in fixed order.
    pub trailers: Vec<(String, String)>,
}

impl CommitMessage {
    /// Builds and validates a commit message.
    pub fn build(
        subject: impl AsRef<str>,
        reason: impl AsRef<str>,
        trailers: Vec<(String, String)>,
    ) -> Result<Self, NodError> {
        let subject = subject.as_ref().trim();
        if subject.is_empty()
            || subject.chars().count() > MAX_COMMIT_SUBJECT_CHARS
            || subject.contains('\n')
            || subject.contains('\r')
        {
            return Err(NodError::config_layer(
                "config.intent_invalid",
                format!(
                    "commit subject must be 1..{MAX_COMMIT_SUBJECT_CHARS} characters on one line"
                ),
            ));
        }
        for (name, value) in &trailers {
            if name.is_empty()
                || value.contains('\n')
                || value.contains('\r')
                || name.contains(':')
                || name.chars().any(char::is_whitespace)
            {
                return Err(NodError::config_layer(
                    "config.intent_invalid",
                    "commit trailers must have single-line names and values",
                ));
            }
        }
        Ok(Self {
            subject: subject.to_string(),
            body: reason.as_ref().trim_end().to_string(),
            trailers,
        })
    }

    /// Renders the final message text with a trailing newline.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.subject);
        out.push('\n');
        if !self.body.trim().is_empty() {
            out.push('\n');
            out.push_str(&self.body);
            out.push('\n');
        }
        if !self.trailers.is_empty() {
            out.push('\n');
            for (name, value) in &self.trailers {
                out.push_str(name);
                out.push_str(": ");
                out.push_str(value);
                out.push('\n');
            }
        }
        out
    }
}

/// Per-system anchor state derived from evaluation (B3/B4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnchorState {
    /// Loader evaluated with canonical digest, matching system and empty
    /// base-view marker.
    Anchored,
    /// The anchor is missing on this system.
    Missing,
    /// The anchor's static system name differs from the discovered name.
    SystemMismatch {
        /// System name the anchor reports, when known.
        #[serde(default)]
        anchor_system: Option<String>,
    },
    /// The loader file or evaluated loader signature differs from loader v1.
    LoaderModified,
    /// Anchor evaluation did not complete.
    Unevaluated {
        /// Reason code/detail.
        reason: ProofReason,
    },
}

impl AnchorState {
    /// Stable state token.
    pub fn token(&self) -> &'static str {
        match self {
            Self::Anchored => "anchored",
            Self::Missing => "missing",
            Self::SystemMismatch { .. } => "system_mismatch",
            Self::LoaderModified => "loader_modified",
            Self::Unevaluated { .. } => "unevaluated",
        }
    }
}

/// Coverage status of one discovered system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AnchorStatus {
    /// Discovered system name.
    pub system: String,
    /// Per-system anchor state.
    pub state: AnchorState,
}

/// Repository-wide anchor coverage (B4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnchorCoverage {
    /// No system is anchored.
    Unanchored,
    /// Some systems are anchored.
    Partial,
    /// Every discovered system is anchored.
    Complete,
}

/// Derives repository coverage from per-system anchor statuses.
pub fn anchor_coverage(statuses: &[AnchorStatus]) -> AnchorCoverage {
    if statuses.is_empty() {
        return AnchorCoverage::Unanchored;
    }
    let anchored = statuses
        .iter()
        .filter(|status| matches!(status.state, AnchorState::Anchored))
        .count();
    if anchored == 0 {
        AnchorCoverage::Unanchored
    } else if anchored == statuses.len() {
        AnchorCoverage::Complete
    } else {
        AnchorCoverage::Partial
    }
}

/// Anchor guidance text for one system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AnchorGuidance {
    /// System the guidance applies to.
    pub system: String,
    /// Adapter-provided guidance text (nod never inserts anchors).
    pub guidance: String,
}

/// Committability decision for a proposal pre-write source P (B8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committability {
    /// Whether P is clean and equals the HEAD tree.
    pub committable: bool,
    /// Reason code when not committable.
    pub reason: Option<ProofReason>,
}

/// Clean-tree committability rule: P must have no staged/unstaged tracked
/// changes and `P.tree == HEAD^{tree}`.
pub fn committable(pre: &SourceState, head_tree: Option<&str>) -> Committability {
    let clean = !pre.dirty
        && pre
            .tree
            .as_deref()
            .zip(head_tree)
            .is_some_and(|(pre_tree, head)| pre_tree == head);
    if clean {
        Committability {
            committable: true,
            reason: None,
        }
    } else {
        Committability {
            committable: false,
            reason: Some(ProofReason::new("worktree_dirty_outside_touched")),
        }
    }
}

/// Inverts one intent-only commit against the current intent set (B11).
///
/// `before` is the parent intent set, `after` the commit post-state and
/// `current` the working-tree intent set. Every changed intent id must match
/// the commit's post-state, else `config.undo_conflict` naming the ids.
pub fn invert_commit(
    before: &IntentSet,
    after: &IntentSet,
    current: &IntentSet,
) -> Result<Vec<IntentChange>, NodError> {
    let ids: BTreeSet<IntentId> = before
        .documents
        .keys()
        .chain(after.documents.keys())
        .cloned()
        .collect();
    let mut changes = Vec::new();
    let mut conflicts = Vec::new();
    for id in ids {
        let before_doc = before.get(&id);
        let after_doc = after.get(&id);
        if before_doc == after_doc {
            continue;
        }
        let current_doc = current.get(&id);
        if current_doc != after_doc {
            conflicts.push(id.as_str().to_string());
            continue;
        }
        match (before_doc, after_doc) {
            (None, Some(_)) => changes.push(IntentChange::Retract(id)),
            (Some(document), None) | (Some(document), Some(_)) => {
                validate_document(document)?;
                changes.push(IntentChange::Upsert(document.clone()));
            }
            (None, None) => {}
        }
    }
    if !conflicts.is_empty() {
        return Err(NodError::config_layer(
            "config.undo_conflict",
            format!(
                "undo conflict: current intent state differs from the commit post-state for: {}",
                conflicts.join(", ")
            ),
        ));
    }
    Ok(changes)
}

/// One system's before/after equivalence evidence for freeze (B14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemEquivalence {
    /// System name.
    pub system: String,
    /// Toplevel drvPath before the write (P).
    #[serde(default)]
    pub before_drv_path: Option<String>,
    /// Toplevel drvPath after the write (Q).
    #[serde(default)]
    pub after_drv_path: Option<String>,
    /// Failed assertions before the write.
    #[serde(default)]
    pub before_failed_assertions: Vec<String>,
    /// Failed assertions after the write.
    #[serde(default)]
    pub after_failed_assertions: Vec<String>,
    /// Whether at least one intent applied to this system at P.
    pub had_intents: bool,
    /// Derivation-graph attribution when the drvPath changed (CFG-4c E8/E9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derivation_diff: Option<crate::config_drv_diff::SystemDerivationDiff>,
}

/// Freeze equivalence gate: every system must have equal toplevel drvPath and
/// equal failed assertions; a changed system without intents adds the
/// `source_coupling_suspected` hint.
pub fn equivalence_gate(systems: &[SystemEquivalence]) -> GateDecision {
    let mut blocking = Vec::new();
    for system in systems {
        let drv_equal = system.before_drv_path.is_some()
            && (system.before_drv_path == system.after_drv_path
                || matches!(
                    system.derivation_diff,
                    Some(crate::config_drv_diff::SystemDerivationDiff::SourceCouplingOnly)
                ));
        let assertions_equal = system.before_failed_assertions == system.after_failed_assertions;
        if drv_equal && assertions_equal {
            continue;
        }
        blocking.push(ProofFailure {
            code: "freeze_drv_mismatch".to_string(),
            detail: format!(
                "system `{}`: toplevel drvPath before={:?} after={:?}; failed assertions before={:?} after={:?}",
                system.system,
                system.before_drv_path,
                system.after_drv_path,
                system.before_failed_assertions,
                system.after_failed_assertions
            ),
            system: Some(system.system.clone()),
            path: None,
        });
        if !system.had_intents {
            blocking.push(ProofFailure {
                code: "source_coupling_suspected".to_string(),
                detail: format!(
                    "system `{}` without intents also changed across freeze; source coupling suspected",
                    system.system
                ),
                system: Some(system.system.clone()),
                path: None,
            });
        }
    }
    GateDecision {
        required: vec!["full_systems".to_string()],
        satisfied: blocking.is_empty(),
        blocking,
    }
}

/// Equivalence gate for `config init --upgrade` (CFG-4b C7): every system
/// must have equal toplevel drvPath and failed assertions; mismatch code is
/// `upgrade_drv_mismatch` plus the `source_coupling_suspected` hint when a
/// system had no intents.
pub fn upgrade_equivalence_gate(systems: &[SystemEquivalence]) -> GateDecision {
    let mut blocking = Vec::new();
    for system in systems {
        let drv_equal = system.before_drv_path.is_some()
            && (system.before_drv_path == system.after_drv_path
                || matches!(
                    system.derivation_diff,
                    Some(crate::config_drv_diff::SystemDerivationDiff::SourceCouplingOnly)
                ));
        let assertions_equal = system.before_failed_assertions == system.after_failed_assertions;
        if drv_equal && assertions_equal {
            continue;
        }
        blocking.push(ProofFailure {
            code: "upgrade_drv_mismatch".to_string(),
            detail: format!(
                "system `{}`: toplevel drvPath before={:?} after={:?}; failed assertions before={:?} after={:?}",
                system.system,
                system.before_drv_path,
                system.after_drv_path,
                system.before_failed_assertions,
                system.after_failed_assertions
            ),
            system: Some(system.system.clone()),
            path: None,
        });
        if !system.had_intents {
            blocking.push(ProofFailure {
                code: "source_coupling_suspected".to_string(),
                detail: format!(
                    "system `{}` without intents also changed across the loader upgrade; source coupling suspected",
                    system.system
                ),
                system: Some(system.system.clone()),
                path: None,
            });
        }
    }
    GateDecision {
        required: vec!["full_systems".to_string()],
        satisfied: blocking.is_empty(),
        blocking,
    }
}

/// Evidence summary in a proposal report (B7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
pub struct EvidenceSummary {
    /// Whether an evidence record was written.
    pub recorded: bool,
    /// Whether the proposal is committable (P clean and equal to HEAD tree).
    pub committable: bool,
    /// Reason code when recording/committing is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Persisted proposal evidence record (B9). A cache, not desired state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceRecord {
    /// Evidence schema version (1).
    pub schema_version: u32,
    /// Canonical proposal digest (also the file name stem).
    pub proposal_digest: String,
    /// Operation token (`propose`, `undo`, ...).
    pub operation: String,
    /// Human reason used in the commit message body (never values).
    pub reason: String,
    /// HEAD commit at proposal time.
    pub head_commit: String,
    /// Git tree after staging the proven changes (`git write-tree`).
    pub proven_tree: String,
    /// Touched repository-relative paths.
    pub touched_paths: Vec<String>,
    /// Canonical intent-set digest.
    pub intent_set_digest: String,
    /// Loader digest (or `none`).
    pub loader_digest: String,
    /// `flake.lock` digest (or `none`).
    pub lock_digest: String,
    /// Evaluator environment digest.
    pub environment_digest: String,
    /// Gate result.
    pub gate: GateDecision,
    /// Reverted commit revisions (undo only).
    #[serde(default)]
    pub reverts: Vec<String>,
    /// Actor label.
    pub actor: String,
    /// Creation timestamp.
    pub created: Timestamp,
    /// Exact verified patch digest when the operation carried a patch
    /// (CFG-4c E8; additive, evidence schema_version stays 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_digest: Option<String>,
}

/// Commit creation request for `IntentRepoPort::commit` (B10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSpec {
    /// Expected parent commit.
    pub head: String,
    /// Tree to commit.
    pub tree: String,
    /// Ref update target.
    pub target: CommitTarget,
    /// Fully rendered commit message.
    pub message: String,
    /// Proposal digest bound to the commit.
    pub proposal_digest: String,
    /// Intent-set digest trailer.
    pub intent_set_digest: String,
    /// Operation token.
    pub operation: String,
    /// Reverted revisions (undo only).
    #[serde(default)]
    pub reverts: Vec<String>,
    /// Touched paths (restored after the ref update).
    #[serde(default)]
    pub touched_paths: Vec<String>,
}

/// HEAD state returned by `IntentRepoPort::head_ref`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadRef {
    /// HEAD commit id.
    pub commit: String,
    /// Current branch name, or `None` for detached HEAD.
    #[serde(default)]
    pub branch: Option<String>,
}

/// Revision tree/parents info used for commit recovery and binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevInfo {
    /// Resolved commit id.
    pub commit: String,
    /// Commit tree id.
    pub tree: String,
    /// Parent commit ids in order.
    #[serde(default)]
    pub parents: Vec<String>,
}

/// Intent-only commit diff returned by `IntentRepoPort::commit_intent_diff`.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitIntentDiff {
    /// Commit id.
    pub commit: String,
    /// Exactly one parent commit id.
    pub parent: String,
    /// Parent intent set.
    pub before: IntentSet,
    /// Commit post-state intent set.
    pub after: IntentSet,
    /// Touched repository-relative intent paths (sorted).
    pub touched_paths: Vec<String>,
}

/// Commit receipt/report returned by `config_commit` (B10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommitReceipt {
    /// Report schema version.
    pub schema_version: u32,
    /// Created commit id.
    pub commit: String,
    /// Committed tree id.
    pub tree: String,
    /// Branch that received the commit (current or newly created).
    #[serde(default)]
    pub branch: Option<String>,
    /// Whether `branch` was created by this operation.
    pub branch_created: bool,
    /// Proposal digest bound to the commit.
    pub proposal_digest: String,
    /// Intent-set digest trailer.
    pub intent_set_digest: String,
    /// Operation trailer value.
    pub operation: String,
    /// Reverted commit revisions (undo only).
    #[serde(default)]
    pub reverts: Vec<String>,
    /// Touched paths restored to HEAD.
    #[serde(default)]
    pub touched_paths: Vec<String>,
    /// Whether touched paths were restored to HEAD.
    pub restored: bool,
    /// Whether a prior crash-update of the target branch was recognized.
    pub recovered: bool,
    /// Rendered commit message text.
    pub message: String,
    /// Additive non-fatal warnings (for example `config.audit_unavailable`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Warning token reported when a policy-v2 config-commit audit write fails.
pub const CONFIG_AUDIT_UNAVAILABLE_WARNING: &str = "config.audit_unavailable";

/// `config_init` outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InitOutcome {
    /// Scaffold files written and kept (staged).
    Kept,
    /// Scaffold proved in dry-run and restored.
    DryRun,
    /// Gate failed and files restored.
    Reverted,
    /// Canonical loader already present; nothing written.
    NoChange,
    /// Read-only verify: coverage complete and inert proof satisfied.
    Verified,
    /// Read-only verify: coverage or inert proof failed.
    Failed,
}

/// Per-system init/verify report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitSystemReport {
    /// System name.
    pub system: String,
    /// Anchor state (verify; scaffold reports evaluated state at Q).
    pub anchor: AnchorState,
    /// Base closure drvPath (B in verify, P in scaffold).
    #[serde(default)]
    pub base_drv_path: Option<String>,
    /// Candidate closure drvPath (Q in scaffold, C in verify).
    #[serde(default)]
    pub candidate_drv_path: Option<String>,
    /// Base-view control drvPath (V in verify).
    #[serde(default)]
    pub control_drv_path: Option<String>,
    /// Marker ids on the candidate.
    #[serde(default)]
    pub marker_candidate: Option<Vec<String>>,
    /// Marker ids on the base view (V).
    #[serde(default)]
    pub marker_control: Option<Vec<String>>,
    /// Failed assertions at Q/C.
    #[serde(default)]
    pub failed_assertions: Vec<String>,
    /// Failed assertions new relative to P/B.
    #[serde(default)]
    pub new_failed_assertions: Vec<String>,
    /// Whether the base-view inert proof holds (verify).
    pub inert: bool,
    /// Whether P vs Q (or B vs C) drvPath differed (source coupling hint).
    pub source_coupling: bool,
    /// Per-system failures.
    #[serde(default)]
    pub failures: Vec<ProofFailure>,
    /// Per-system warnings.
    #[serde(default)]
    pub warnings: Vec<ProofReason>,
}

/// Complete `config_init`/`--verify` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Whether this was a read-only verify run.
    pub verify: bool,
    /// Outcome.
    pub outcome: InitOutcome,
    /// Loader summary (canonical digest before/after).
    pub loader: LoaderSummary,
    /// Repository coverage on the evaluated source.
    pub coverage: AnchorCoverage,
    /// Per-system anchor states.
    #[serde(default)]
    pub anchors: Vec<AnchorStatus>,
    /// Per-system closure/verify details.
    #[serde(default)]
    pub systems: Vec<InitSystemReport>,
    /// Gate decision.
    pub gate: GateDecision,
    /// Adapter-provided anchor guidance per system (nod never inserts anchors).
    #[serde(default)]
    pub guidance: Vec<AnchorGuidance>,
    /// Repository-level warnings.
    #[serde(default)]
    pub warnings: Vec<ProofReason>,
    /// Git index final state.
    pub index: IndexSummary,
}

/// Per-system freeze equivalence report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FreezeSystemReport {
    /// System name.
    pub system: String,
    /// Whether intents applied to this system before freeze.
    pub had_intents: bool,
    /// Toplevel drvPath at P.
    #[serde(default)]
    pub before_drv_path: Option<String>,
    /// Toplevel drvPath at Q.
    #[serde(default)]
    pub after_drv_path: Option<String>,
    /// Failed assertions at P.
    #[serde(default)]
    pub before_failed_assertions: Vec<String>,
    /// Failed assertions at Q.
    #[serde(default)]
    pub after_failed_assertions: Vec<String>,
}

/// Complete `config_freeze` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FreezeReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Outcome (`kept`/`dry_run`/`reverted`).
    pub outcome: crate::config_intent::ProposeOutcome,
    /// Requested reason.
    pub reason: String,
    /// Loader summary after the write attempt.
    pub loader: LoaderSummary,
    /// Digest of the rendered frozen module, when produced.
    #[serde(default)]
    pub frozen_digest: Option<String>,
    /// Intent-set digest before freeze.
    pub intent_set_digest: String,
    /// Per-system equivalence evidence.
    #[serde(default)]
    pub systems: Vec<FreezeSystemReport>,
    /// Equivalence gate decision.
    pub gate: GateDecision,
    /// Touched repository-relative paths.
    #[serde(default)]
    pub touched_paths: Vec<String>,
    /// Git index final state.
    pub index: IndexSummary,
}

/// Complete `config_export` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExportReport {
    /// Report schema version.
    pub schema_version: u32,
    /// Systems rendered into the module map (sorted).
    #[serde(default)]
    pub systems: Vec<String>,
    /// Rendered frozen standalone module Nix text.
    pub nix: String,
    /// Whether redaction changed the output.
    pub redacted: bool,
    /// Canonical digest of the intent set used for rendering.
    pub intent_set_digest: String,
    /// Written output path when `--out` was used.
    #[serde(default)]
    pub out: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_intent::{
        FileAction, IntentDocument, IntentOp, IntentScope, IntentValue, ProposeOutcome,
    };
    use crate::config_layer::OptionPath;
    use serde_json::Value;

    fn code(error: &NodError) -> &str {
        match error {
            NodError::ConfigLayer { code, .. } => code,
            _ => "<other>",
        }
    }

    fn document(id: &str, data: bool) -> IntentDocument {
        IntentDocument {
            schema_version: 1,
            id: IntentId::parse(id).unwrap(),
            surface: "nixos".into(),
            scope: IntentScope::new(vec!["a".into()]),
            path: Some(OptionPath::new(vec!["x".into()]).unwrap()),
            op: IntentOp::Set,
            value: Some(IntentValue::literal(Value::Bool(data))),
            reason: "test".into(),
            actor: "user:test".into(),
            order: None,
            provenance: None,
            module: None,
            freeze: None,
        }
    }

    fn set(docs: Vec<IntentDocument>) -> IntentSet {
        let mut set = IntentSet::new();
        for doc in docs {
            set.set_document(doc);
        }
        set
    }

    #[test]
    fn nod_path_allowlist_accepts_only_layout_v1_paths() {
        assert!(NodPath::parse("nod/loader.nix").unwrap().is_loader());
        assert!(NodPath::parse("nod/intents/.gitkeep").unwrap().is_gitkeep());
        let intent = NodPath::parse("nod/intents/set-a.json").unwrap();
        assert_eq!(intent.intent_id().unwrap().as_str(), "set-a");
        for bad in [
            "",
            "nod/loader.nixx",
            "nod/intents/.gitkeep.json",
            "nod/intents/Bad.json",
            "nod/intents/a.txt",
            "nod/intents/sub/a.json",
            "../nod/loader.nix",
            "flake.nix",
            "/nod/loader.nix",
        ] {
            assert_eq!(
                code(&NodPath::parse(bad).unwrap_err()),
                "config.layout_unsupported"
            );
        }
    }

    #[test]
    fn branch_name_grammar_rejects_unsafe_names() {
        for good in ["main", "nod/abc123", "feature/x-1", "release_1.0"] {
            BranchName::parse(good).unwrap();
        }
        for bad in [
            "",
            "-bad",
            "/abs",
            "trailing/",
            "double//slash",
            "with space",
            "with~tilde",
            "with^caret",
            "with:colon",
            "with?question",
            "with*star",
            "with[bracket",
            "dot..dot",
            "at@{",
            "a.lock",
            ".hidden",
            "ends.",
            "@",
        ] {
            assert_eq!(
                code(&BranchName::parse(bad).unwrap_err()),
                "config.branch_invalid",
                "bad branch: {bad}"
            );
        }
        assert_eq!(
            BranchName::parse("nod/abcdef123456").unwrap().ref_name(),
            "refs/heads/nod/abcdef123456"
        );
    }

    #[test]
    fn commit_message_trailer_stability_and_limits() {
        let trailers = vec![
            (TRAILER_PROPOSAL_DIGEST.to_string(), "digest".to_string()),
            (TRAILER_INTENT_SET_DIGEST.to_string(), "set".to_string()),
            (TRAILER_OPERATION.to_string(), "propose".to_string()),
            (TRAILER_ACTOR.to_string(), "user:test".to_string()),
        ];
        let message =
            CommitMessage::build("subject", "why we change it", trailers.clone()).unwrap();
        let rendered = message.render();
        assert_eq!(
            rendered,
            "subject\n\nwhy we change it\n\nNod-Proposal-Digest: digest\nNod-Intent-Set-Digest: set\nNod-Operation: propose\nNod-Actor: user:test\n"
        );
        assert_eq!(
            CommitMessage::build("subject", "why we change it", trailers)
                .unwrap()
                .render(),
            rendered
        );
        assert_eq!(
            code(&CommitMessage::build("x".repeat(73), "r", Vec::new()).unwrap_err()),
            "config.intent_invalid"
        );
        assert_eq!(
            code(&CommitMessage::build("", "r", Vec::new()).unwrap_err()),
            "config.intent_invalid"
        );
        assert_eq!(
            code(&CommitMessage::build("a\nb", "r", Vec::new()).unwrap_err()),
            "config.intent_invalid"
        );
    }

    #[test]
    fn coverage_derivation_truth_table() {
        let status = |system: &str, state: AnchorState| AnchorStatus {
            system: system.into(),
            state,
        };
        assert_eq!(anchor_coverage(&[]), AnchorCoverage::Unanchored);
        assert_eq!(
            anchor_coverage(&[status("a", AnchorState::Missing)]),
            AnchorCoverage::Unanchored
        );
        assert_eq!(
            anchor_coverage(&[
                status("a", AnchorState::Anchored),
                status("b", AnchorState::Missing)
            ]),
            AnchorCoverage::Partial
        );
        assert_eq!(
            anchor_coverage(&[
                status("a", AnchorState::Anchored),
                status("b", AnchorState::Anchored)
            ]),
            AnchorCoverage::Complete
        );
        assert_eq!(
            anchor_coverage(&[
                status("a", AnchorState::Anchored),
                status("b", AnchorState::LoaderModified)
            ]),
            AnchorCoverage::Partial
        );
        assert_eq!(
            anchor_coverage(&[
                status("a", AnchorState::Anchored),
                status(
                    "b",
                    AnchorState::Unevaluated {
                        reason: ProofReason::new("timeout")
                    }
                )
            ]),
            AnchorCoverage::Partial
        );
    }

    #[test]
    fn committability_requires_clean_tree_and_matching_head_tree() {
        let source = |dirty: bool, tree: Option<&str>| SourceState {
            snapshot: crate::gitops::SourceSnapshot {
                revision: "rev".into(),
                source_path: "/tmp/repo".into(),
                digest: Some("digest".into()),
                pinned: false,
            },
            dirty,
            untracked_count: 0,
            untracked_included: false,
            tree: tree.map(str::to_string),
        };
        let clean = committable(&source(false, Some("t1")), Some("t1"));
        assert!(clean.committable);
        assert!(clean.reason.is_none());
        let dirty = committable(&source(true, Some("t1")), Some("t1"));
        assert!(!dirty.committable);
        assert_eq!(
            dirty.reason.as_ref().map(|reason| reason.code.as_str()),
            Some("worktree_dirty_outside_touched")
        );
        let mismatch = committable(&source(false, Some("t1")), Some("t2"));
        assert!(!mismatch.committable);
        let missing = committable(&source(false, None), None);
        assert!(!missing.committable);
    }

    #[test]
    fn invert_commit_truth_table() {
        let a = document("set-a", true);
        let a2 = document("set-a", false);
        let b = document("set-b", true);
        let c = document("set-c", true);

        // Nothing changed.
        let base = set(vec![]);
        assert!(invert_commit(&base, &base, &base).unwrap().is_empty());

        // Added -> Retract.
        let before = set(vec![a.clone()]);
        let after = set(vec![a.clone(), b.clone()]);
        let changes = invert_commit(&before, &after, &after).unwrap();
        assert_eq!(
            changes,
            vec![IntentChange::Retract(IntentId::parse("set-b").unwrap())]
        );

        // Deleted -> Upsert parent doc.
        let before = set(vec![a.clone(), b.clone()]);
        let after = set(vec![b.clone()]);
        let changes = invert_commit(&before, &after, &after).unwrap();
        assert_eq!(changes, vec![IntentChange::Upsert(a.clone())]);

        // Modified -> Upsert parent doc.
        let before = set(vec![a2.clone()]);
        let after = set(vec![a.clone()]);
        let changes = invert_commit(&before, &after, &after).unwrap();
        assert_eq!(changes, vec![IntentChange::Upsert(a2.clone())]);

        // Current differs from commit post-state -> conflict naming ids.
        let before = set(vec![a2.clone(), b.clone()]);
        let after = set(vec![a.clone(), b.clone()]);
        let current = set(vec![a2.clone(), b.clone()]);
        let error = invert_commit(&before, &after, &current).unwrap_err();
        assert_eq!(code(&error), "config.undo_conflict");
        assert!(error.to_string().contains("set-a"));

        // Deleted file re-created differently -> conflict.
        let before = set(vec![c.clone()]);
        let after = set(vec![]);
        let current = set(vec![c.clone()]);
        let error = invert_commit(&before, &after, &current).unwrap_err();
        assert_eq!(code(&error), "config.undo_conflict");

        // Original validation applies to restored documents.
        let mut invalid = a2.clone();
        invalid.reason = String::new();
        let before = set(vec![invalid]);
        let after = set(vec![]);
        let error = invert_commit(&before, &after, &after).unwrap_err();
        assert_eq!(code(&error), "config.intent_invalid");
    }

    #[test]
    fn equivalence_gate_is_monotonic_and_hints_source_coupling() {
        let ok = SystemEquivalence {
            system: "a".into(),
            before_drv_path: Some("/nix/store/a.drv".into()),
            after_drv_path: Some("/nix/store/a.drv".into()),
            before_failed_assertions: Vec::new(),
            after_failed_assertions: Vec::new(),
            had_intents: true,
            derivation_diff: None,
        };
        let changed = SystemEquivalence {
            system: "b".into(),
            before_drv_path: Some("/nix/store/b.drv".into()),
            after_drv_path: Some("/nix/store/b2.drv".into()),
            before_failed_assertions: Vec::new(),
            after_failed_assertions: Vec::new(),
            had_intents: false,
            derivation_diff: None,
        };
        let gate = equivalence_gate(std::slice::from_ref(&ok));
        assert!(gate.satisfied);
        assert!(gate.blocking.is_empty());
        let gate = equivalence_gate(&[ok.clone(), ok.clone()]);
        assert!(gate.satisfied);
        let gate = equivalence_gate(&[ok.clone(), changed.clone()]);
        assert!(!gate.satisfied);
        assert!(gate
            .blocking
            .iter()
            .any(|failure| failure.code == "freeze_drv_mismatch"));
        assert!(gate
            .blocking
            .iter()
            .any(|failure| failure.code == "source_coupling_suspected"));
        let gate = equivalence_gate(&[ok, changed]);
        assert!(!gate.satisfied);
        let failed_assertion = SystemEquivalence {
            system: "c".into(),
            before_drv_path: Some("/nix/store/c.drv".into()),
            after_drv_path: Some("/nix/store/c.drv".into()),
            before_failed_assertions: Vec::new(),
            after_failed_assertions: vec!["broken".into()],
            had_intents: true,
            derivation_diff: None,
        };
        let gate = equivalence_gate(&[failed_assertion]);
        assert!(!gate.satisfied);
        assert_eq!(gate.blocking.len(), 1);
        assert_eq!(gate.blocking[0].code, "freeze_drv_mismatch");

        // CFG-4c E8: SourceCouplingOnly is accepted by both equivalence gates.
        let source_coupled = SystemEquivalence {
            system: "d".into(),
            before_drv_path: Some("/nix/store/d.drv".into()),
            after_drv_path: Some("/nix/store/d2.drv".into()),
            before_failed_assertions: Vec::new(),
            after_failed_assertions: Vec::new(),
            had_intents: false,
            derivation_diff: Some(crate::config_drv_diff::SystemDerivationDiff::SourceCouplingOnly),
        };
        assert!(equivalence_gate(std::slice::from_ref(&source_coupled)).satisfied);
        assert!(upgrade_equivalence_gate(std::slice::from_ref(&source_coupled)).satisfied);
        let content_change = SystemEquivalence {
            derivation_diff: Some(crate::config_drv_diff::SystemDerivationDiff::Changed {
                root_causes: Vec::new(),
                dependency_paths: Vec::new(),
                truncated: false,
            }),
            ..source_coupled.clone()
        };
        assert!(!equivalence_gate(std::slice::from_ref(&content_change)).satisfied);
        assert!(!upgrade_equivalence_gate(&[content_change]).satisfied);
        let assertion_diff = SystemEquivalence {
            after_failed_assertions: vec!["broken".into()],
            ..source_coupled
        };
        assert!(!equivalence_gate(std::slice::from_ref(&assertion_diff)).satisfied);
        assert!(!upgrade_equivalence_gate(&[assertion_diff]).satisfied);
        // Reused outcome/file action tokens stay serializable.
        let _ = ProposeOutcome::Kept;
        let _ = FileAction::Created;
    }
}
