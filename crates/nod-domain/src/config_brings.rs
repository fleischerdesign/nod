//! Pure CFG-4d in-scope brings diff, repo-alternative findings and
//! counterfactual comparison set algebra (spec §22 F8, F10, F11).
//!
//! No I/O, subprocesses, Nix syntax or option names live here. Surface
//! adapters supply bounded snapshots and provenance; application use cases
//! drive evaluation order and map outcomes to reports.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config_drv_diff::SystemDerivationDiff;
use crate::config_layer::{
    is_external_origin_file, is_repo_origin_file, reason, DeclarationOrigin, DefinitionIndexEntry,
    DefinitionIndexObservation, DefinitionOwner, OptionPath, OptionValueEntry,
    OptionValuesObservation, ProofReason, RedactionRules, SnapshotFile, ValueRepr,
};

/// Maximum listed option changes per system (bounds truncation flag).
pub const MAX_BRINGS_ENTRIES: usize = 256;
/// Maximum winning definition files carried per index entry.
pub const MAX_INDEX_FILES: usize = 8;
/// Coverage token for index-based explicit definition changes (F23).
pub const COVERAGE_EXPLICIT_DEFINITION_CHANGES: &str = "explicit_definition_changes";
/// Maximum repo-alternative candidates listed in one finding.
pub const MAX_REPO_ALTERNATIVE_CANDIDATES: usize = 4;
/// Maximum candidates attempted for counterfactual comparison.
pub const MAX_REPO_ALTERNATIVE_COMPARISONS: usize = 2;
/// Maximum other discovered systems queried for reference definitions.
pub const MAX_REFERENCE_SYSTEMS: usize = 16;
/// Maximum common/bypassed/extra paths listed in a comparison.
pub const MAX_ALTERNATIVE_LIST: usize = 64;
/// Method label for rendered counterfactual extension.
pub const COMPARISON_METHOD_RENDERED_EXTENSION: &str = "rendered_extension";

/// Attribution of one option change in an in-scope brings diff (F8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BringsAttribution {
    /// Path is the target of a changed intent applied on this system.
    Direct,
    /// Winning definition comes from another nod file.
    Intent,
    /// Winning definition is a hand-owned repository file (base for removals).
    Repo,
    /// All winning definitions are outside the repository.
    External,
    /// Attribution could not be established.
    Unknown,
}

/// Basis label for a repo-alternative finding (F10). `same_file_declaration`
/// is a heuristic, not proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RepoAlternativeBasis {
    /// Candidate option is declared in a repository file that defines the
    /// target on the reference system.
    SameFileDeclaration,
    /// Candidate option is declared in the repository on both systems, not
    /// necessarily in the reference definition file.
    RepoDefinitionOnly,
}

/// Per-system and top-level brings status (F8/F13/F14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BringsResult {
    /// Both snapshots were complete and diffed.
    Proven,
    /// A proof reason prevented the result (truncation/failed namespace).
    Unprovable {
        /// Reason.
        reason: ProofReason,
    },
    /// Evaluation did not run (timeout, no intent change, unavailable).
    NotEvaluated {
        /// Reason.
        reason: ProofReason,
    },
}

impl BringsResult {
    /// Builds an unprovable result.
    pub fn unprovable(code: impl Into<String>) -> Self {
        Self::Unprovable {
            reason: ProofReason::new(code),
        }
    }

    /// Builds a not-evaluated result.
    pub fn not_evaluated(code: impl Into<String>) -> Self {
        Self::NotEvaluated {
            reason: ProofReason::new(code),
        }
    }

    /// Whether this result is `Proven`.
    pub fn is_proven(&self) -> bool {
        matches!(self, Self::Proven)
    }
}

/// One changed option listed in the brings diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OptionDiffEntry {
    /// Changed option path.
    pub path: OptionPath,
    /// Declaration origin (candidate side, or base for removals).
    #[serde(default)]
    pub declared_in: Option<DeclarationOrigin>,
    /// Attribution (first match wins, F8).
    pub attribution: BringsAttribution,
    /// Base bounded value representation, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_value: Option<ValueRepr>,
    /// Candidate bounded value representation, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_value: Option<ValueRepr>,
    /// Base winning definition files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_files: Vec<SnapshotFile>,
    /// Candidate winning definition files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_files: Vec<SnapshotFile>,
    /// Base effective/highest priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_highest_prio: Option<i64>,
    /// Candidate effective/highest priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_highest_prio: Option<i64>,
    /// Total base definition files before the 8-entry bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_files_total: Option<u32>,
    /// Total candidate definition files before the 8-entry bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_files_total: Option<u32>,
    /// Whether the base value was truncated by the bounded serializer.
    #[serde(default)]
    pub base_value_truncated: bool,
    /// Whether the candidate value was truncated by the bounded serializer.
    #[serde(default)]
    pub candidate_value_truncated: bool,
}

/// Per-system option diff result (F8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OptionDiff {
    /// Added options (value/definition newly present).
    #[serde(default)]
    pub added: Vec<OptionDiffEntry>,
    /// Removed options (no longer present).
    #[serde(default)]
    pub removed: Vec<OptionDiffEntry>,
    /// Modified options (bounded value differs).
    #[serde(default)]
    pub modified: Vec<OptionDiffEntry>,
    /// Exact total number of added/removed/modified options before listing
    /// truncation (definition-only and source-coupled entries are counted in
    /// their own fields and not listed).
    #[serde(default)]
    pub options_total: u64,
    /// Entries equal after substituting the base source path with the
    /// candidate source path; not listed.
    #[serde(default)]
    pub source_coupled: u64,
    /// Entries whose value is equal but definition files/priority changed;
    /// not listed.
    #[serde(default)]
    pub definition_only: u64,
    /// Exact candidates before the 256-listed cut.
    #[serde(default)]
    pub candidates_total: u64,
    /// Candidates not listed because of the 256 budget.
    #[serde(default)]
    pub unclassified: u64,
    /// Coverage scope token (`explicit_definition_changes`).
    #[serde(default)]
    pub coverage: String,
    /// Whether candidate listing was cut to [`MAX_BRINGS_ENTRIES`].
    #[serde(default)]
    pub truncated: bool,
}

impl OptionDiff {
    /// All changed paths in the listing (added, removed, modified).
    pub fn changed_paths(&self) -> BTreeSet<OptionPath> {
        self.added
            .iter()
            .chain(self.removed.iter())
            .chain(self.modified.iter())
            .map(|entry| entry.path.clone())
            .collect()
    }
}

/// Per-system brings report (F8/F9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemBringsReport {
    /// System name.
    pub system: String,
    /// Per-system placement result.
    pub result: BringsResult,
    /// Option diff when both snapshots completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_diff: Option<OptionDiff>,
    /// In-scope derivation diff (`derivation_diff_for` reuse, F9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derivation_diff: Option<SystemDerivationDiff>,
}

/// Complete brings report attached to `config_check --full --brings` (F12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BringsReport {
    /// Aggregate result (proven/unprovable/not_evaluated with first reason).
    pub result: BringsResult,
    /// Resolved in-scope systems compared (sorted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_scope_systems: Vec<String>,
    /// Per-system results in sorted system order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub systems: Vec<SystemBringsReport>,
    /// Repo-alternative findings (non-blocking, F10).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preference: Vec<RepoAlternative>,
}

/// One candidate repository alternative option (F10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoAlternativeCandidate {
    /// Candidate option path.
    pub path: OptionPath,
    /// Adapter-provided type token.
    pub type_name: String,
    /// Effective value on the reference system in P.
    pub value_on_reference: Value,
    /// Effective value on the target system in P.
    pub value_on_target: Value,
}

/// Result of one counterfactual alternative comparison (F11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AlternativeComparisonResult {
    /// Target appears in the alternative's brings with the intended value.
    Verified,
    /// Comparison ran but the target was absent or had a different value.
    NotVerified,
    /// Transient set was refused by admissibility/secret scan and dropped.
    AlternativeNotAdmissible,
    /// Candidate value is not representable as a JSON literal.
    AlternativeValueUnrepresentable,
    /// Comparison was unprovable for another reason.
    Unprovable {
        /// Reason.
        reason: ProofReason,
    },
    /// Comparison did not run (timeout/unavailable).
    NotEvaluated {
        /// Reason.
        reason: ProofReason,
    },
}

/// Opt-in counterfactual comparison result (F11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AlternativeComparison {
    /// Candidate option compared (dropped candidates carry `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<OptionPath>,
    /// Whether the target appears in the alternative's brings with the same
    /// intended value.
    pub verified: bool,
    /// Paths changed by both the original change and the alternative.
    #[serde(default)]
    pub common: Vec<OptionPath>,
    /// Paths the alternative changes beyond the original (going around the
    /// repository alternative skips these), bounded to 64.
    #[serde(default)]
    pub bypassed: Vec<OptionPath>,
    /// Paths the original change affects beyond the alternative, bounded to
    /// 64.
    #[serde(default)]
    pub extra: Vec<OptionPath>,
    /// Comparison outcome.
    pub result: AlternativeComparisonResult,
    /// Method label (`rendered_extension`).
    #[serde(default = "default_comparison_method")]
    pub method: String,
    /// Limitations (for example `alternative_out_of_scope_not_evaluated`).
    #[serde(default)]
    pub limitations: Vec<String>,
}

fn default_comparison_method() -> String {
    COMPARISON_METHOD_RENDERED_EXTENSION.to_string()
}

impl AlternativeComparison {
    /// Builds a comparison with the `rendered_extension` method label and the
    /// out-of-scope limitation.
    pub fn new(
        candidate: Option<OptionPath>,
        verified: bool,
        common: Vec<OptionPath>,
        bypassed: Vec<OptionPath>,
        extra: Vec<OptionPath>,
        result: AlternativeComparisonResult,
    ) -> Self {
        Self {
            candidate,
            verified,
            common,
            bypassed,
            extra,
            result,
            method: default_comparison_method(),
            limitations: vec![reason::ALTERNATIVE_OUT_OF_SCOPE_NOT_EVALUATED.to_string()],
        }
    }

    /// Builds a dropped/refused comparison.
    pub fn refused(candidate: Option<OptionPath>, result: AlternativeComparisonResult) -> Self {
        Self::new(candidate, false, Vec::new(), Vec::new(), Vec::new(), result)
    }
}

/// Repo-alternative ("bypass") finding (F10). Never blocks anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoAlternative {
    /// Target option path of the change.
    pub target_path: OptionPath,
    /// Other discovered systems that defined the target in a repository file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_systems: Vec<String>,
    /// Winning hand repository definition files of the target on references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_files: Vec<String>,
    /// Candidate repository options, bounded to 4.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<RepoAlternativeCandidate>,
    /// Heuristic basis label.
    pub basis: RepoAlternativeBasis,
    /// Opt-in counterfactual comparison (F11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<AlternativeComparison>,
}

/// Substitutes `from` with `to` in every JSON string value and object key.
pub fn substitute_source_path(value: &Value, from: &str, to: &str) -> Value {
    if from.is_empty() || from == to {
        return value.clone();
    }
    match value {
        Value::String(text) => Value::String(text.replace(from, to)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_source_path(item, from, to))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                out.insert(
                    key.replace(from, to),
                    substitute_source_path(item, from, to),
                );
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Compares two bounded value representations before and after substituting
/// the base source path in the base value. Returns `(equal_after, equal_raw)`.
pub fn value_repr_equal_after_source(
    base: &ValueRepr,
    candidate: &ValueRepr,
    base_source_path: &str,
    candidate_source_path: &str,
) -> (bool, bool) {
    match (base, candidate) {
        (ValueRepr::Json { value: left }, ValueRepr::Json { value: right }) => {
            let raw = left == right;
            let substituted = substitute_source_path(left, base_source_path, candidate_source_path);
            (raw || &substituted == right, raw)
        }
        _ => {
            let equal = base == candidate;
            (equal, equal)
        }
    }
}

/// Attributes one changed option using index winning definitions (first match
/// wins, F23 #5): direct, intent, repo, external, unknown.
pub fn attribute_change(files: &[SnapshotFile], direct: bool) -> BringsAttribution {
    if direct {
        return BringsAttribution::Direct;
    }
    if files.is_empty() {
        return BringsAttribution::Unknown;
    }
    if files.iter().any(|file| file.owner == DefinitionOwner::Nod) {
        return BringsAttribution::Intent;
    }
    if files.iter().any(|file| {
        file.owner == DefinitionOwner::Hand
            && file
                .file
                .as_deref()
                .is_some_and(|path| is_repo_origin_file(path) && !is_external_origin_file(path))
    }) {
        return BringsAttribution::Repo;
    }
    if files
        .iter()
        .all(|file| file.file.as_deref().is_some_and(is_external_origin_file))
    {
        return BringsAttribution::External;
    }
    BringsAttribution::Unknown
}

/// Candidate kind produced by `index_candidates` (CFG-4d F23).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BringsCandidateKind {
    /// Present only in B.
    Added,
    /// Present only in A.
    Removed,
    /// Metadata differs between A and B.
    DefinitionChanged,
    /// Direct intent target whose metadata is identical or absent in both.
    Direct,
}

/// One brings candidate selected from definition indexes (F23).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BringsCandidate {
    /// Option path.
    pub path: OptionPath,
    /// Candidate kind.
    pub kind: BringsCandidateKind,
    /// Whether the path is a direct target of a changed intent on this system.
    pub direct: bool,
    /// A-side index entry, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a: Option<DefinitionIndexEntry>,
    /// B-side index entry, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<DefinitionIndexEntry>,
}

/// Selected brings candidates and value-fetch paths (F23).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CandidateSet {
    /// Selected candidates (direct first, then path; at most 256).
    #[serde(default)]
    pub candidates: Vec<BringsCandidate>,
    /// Exact candidate count before the 256 cut.
    #[serde(default)]
    pub candidates_total: u64,
    /// Candidates not listed because of the 256 cut.
    #[serde(default)]
    pub unclassified: u64,
    /// A-side paths to fetch values for (removed, definition_changed, direct).
    #[serde(default)]
    pub a_value_paths: Vec<OptionPath>,
    /// B-side paths to fetch values for (added, definition_changed, direct).
    #[serde(default)]
    pub b_value_paths: Vec<OptionPath>,
}

fn metadata_differs(a: &DefinitionIndexEntry, b: &DefinitionIndexEntry) -> bool {
    a.highest_prio != b.highest_prio
        || a.definition_count != b.definition_count
        || a.files_digest != b.files_digest
        || a.files_total != b.files_total
}

/// Builds the indexed candidate selection (F23 #1/#2). Direct intent target
/// paths are always candidates even when absent from both indexes; selection
/// is sorted direct-first then by path segments and cut at 256.
pub fn index_candidates(
    a: &DefinitionIndexObservation,
    b: &DefinitionIndexObservation,
    direct: &BTreeSet<OptionPath>,
) -> CandidateSet {
    let a_map: BTreeMap<&OptionPath, &DefinitionIndexEntry> =
        a.entries.iter().map(|entry| (&entry.path, entry)).collect();
    let b_map: BTreeMap<&OptionPath, &DefinitionIndexEntry> =
        b.entries.iter().map(|entry| (&entry.path, entry)).collect();
    let mut paths: BTreeSet<OptionPath> = BTreeSet::new();
    paths.extend(a_map.keys().map(|path| (*path).clone()));
    paths.extend(b_map.keys().map(|path| (*path).clone()));
    paths.extend(direct.iter().cloned());
    let mut all: Vec<BringsCandidate> = Vec::new();
    for path in paths {
        let a_entry = a_map.get(&path).copied();
        let b_entry = b_map.get(&path).copied();
        let is_direct = direct.contains(&path);
        let kind = match (a_entry, b_entry) {
            (None, Some(_)) => Some(BringsCandidateKind::Added),
            (Some(_), None) => Some(BringsCandidateKind::Removed),
            (Some(a_entry), Some(b_entry)) => {
                if metadata_differs(a_entry, b_entry) {
                    Some(BringsCandidateKind::DefinitionChanged)
                } else if is_direct {
                    Some(BringsCandidateKind::Direct)
                } else {
                    None
                }
            }
            (None, None) => {
                if is_direct {
                    Some(BringsCandidateKind::Direct)
                } else {
                    None
                }
            }
        };
        let Some(kind) = kind else {
            continue;
        };
        all.push(BringsCandidate {
            path,
            kind,
            direct: is_direct,
            a: a_entry.cloned(),
            b: b_entry.cloned(),
        });
    }
    all.sort_by(|left, right| {
        (!left.direct)
            .cmp(&(!right.direct))
            .then_with(|| left.path.cmp(&right.path))
    });
    let candidates_total = all.len() as u64;
    let mut candidates: Vec<BringsCandidate> = all.into_iter().take(MAX_BRINGS_ENTRIES).collect();
    let unclassified = candidates_total.saturating_sub(candidates.len() as u64);
    let mut a_paths: BTreeSet<OptionPath> = BTreeSet::new();
    let mut b_paths: BTreeSet<OptionPath> = BTreeSet::new();
    for candidate in &candidates {
        let need_a = candidate.direct
            || matches!(
                candidate.kind,
                BringsCandidateKind::Removed | BringsCandidateKind::DefinitionChanged
            );
        let need_b = candidate.direct
            || matches!(
                candidate.kind,
                BringsCandidateKind::Added | BringsCandidateKind::DefinitionChanged
            );
        if need_a {
            a_paths.insert(candidate.path.clone());
        }
        if need_b {
            b_paths.insert(candidate.path.clone());
        }
    }
    // Keep deterministic order.
    candidates.shrink_to_fit();
    CandidateSet {
        candidates,
        candidates_total,
        unclassified,
        a_value_paths: a_paths.into_iter().collect(),
        b_value_paths: b_paths.into_iter().collect(),
    }
}

/// Result of classifying fetched values against candidate indexes (F23 #4/#6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BringsClassification {
    /// Classified option diff.
    pub diff: OptionDiff,
    /// Some listed/used value was unavailable/aborted.
    #[serde(default)]
    pub value_incomplete: bool,
    /// Some value fetch exceeded the output bound.
    #[serde(default)]
    pub value_bound_exceeded: bool,
}

struct FetchedValue {
    value: ValueRepr,
    truncated: bool,
    incomplete: bool,
    bound: bool,
}

fn value_flags(value: &ValueRepr) -> (bool, bool) {
    match value {
        ValueRepr::Unavailable { reason } => match reason.as_deref() {
            Some("value_output_bound") | Some(reason::OPTION_VALUES_BOUND_EXCEEDED) => {
                (false, true)
            }
            _ => (true, false),
        },
        _ => (false, false),
    }
}

fn fetched_value(
    map: &BTreeMap<&OptionPath, &OptionValueEntry>,
    path: &OptionPath,
) -> FetchedValue {
    match map.get(path) {
        Some(entry) => {
            let (incomplete, bound) = value_flags(&entry.value);
            FetchedValue {
                value: entry.value.clone(),
                truncated: entry.value_truncated,
                incomplete,
                bound,
            }
        }
        None => FetchedValue {
            value: ValueRepr::unavailable("value_query_aborted"),
            truncated: false,
            incomplete: true,
            bound: false,
        },
    }
}

fn diff_entry_for(
    candidate: &BringsCandidate,
    base_value: Option<FetchedValue>,
    candidate_value: Option<FetchedValue>,
    listed_kind: BringsCandidateKind,
    direct: bool,
) -> OptionDiffEntry {
    let base_files = candidate
        .a
        .as_ref()
        .map(|entry| entry.files.clone())
        .unwrap_or_default();
    let candidate_files = candidate
        .b
        .as_ref()
        .map(|entry| entry.files.clone())
        .unwrap_or_default();
    let attribution_files: &[SnapshotFile] = match listed_kind {
        BringsCandidateKind::Removed => &base_files,
        _ => {
            if !candidate_files.is_empty() {
                &candidate_files
            } else {
                &base_files
            }
        }
    };
    let declared_in = match listed_kind {
        BringsCandidateKind::Removed => candidate.a.as_ref().and_then(|entry| entry.declared_in),
        _ => candidate
            .b
            .as_ref()
            .and_then(|entry| entry.declared_in)
            .or_else(|| candidate.a.as_ref().and_then(|entry| entry.declared_in)),
    };
    OptionDiffEntry {
        path: candidate.path.clone(),
        declared_in,
        attribution: attribute_change(attribution_files, direct),
        base_value: base_value.as_ref().map(|value| value.value.clone()),
        candidate_value: candidate_value.as_ref().map(|value| value.value.clone()),
        base_files,
        candidate_files,
        base_highest_prio: candidate.a.as_ref().map(|entry| entry.highest_prio),
        candidate_highest_prio: candidate.b.as_ref().map(|entry| entry.highest_prio),
        base_value_truncated: base_value.as_ref().is_some_and(|value| value.truncated),
        candidate_value_truncated: candidate_value
            .as_ref()
            .is_some_and(|value| value.truncated),
        base_files_total: candidate.a.as_ref().map(|entry| entry.files_total),
        candidate_files_total: candidate.b.as_ref().map(|entry| entry.files_total),
    }
}

/// Classifies candidates using fetched A/B values (F23 #4/#5). Only listed
/// entries are values-classified; source-coupled and definition-only counts
/// cover fetched candidates only.
pub fn classify_brings(
    candidates: &CandidateSet,
    a_values: &OptionValuesObservation,
    b_values: &OptionValuesObservation,
    source_a: &str,
    source_b: &str,
) -> BringsClassification {
    let a_map: BTreeMap<&OptionPath, &OptionValueEntry> = a_values
        .entries
        .iter()
        .map(|entry| (&entry.path, entry))
        .collect();
    let b_map: BTreeMap<&OptionPath, &OptionValueEntry> = b_values
        .entries
        .iter()
        .map(|entry| (&entry.path, entry))
        .collect();
    let mut added: Vec<OptionDiffEntry> = Vec::new();
    let mut removed: Vec<OptionDiffEntry> = Vec::new();
    let mut modified: Vec<OptionDiffEntry> = Vec::new();
    let mut source_coupled = 0u64;
    let mut definition_only = 0u64;
    let mut value_incomplete = false;
    let mut value_bound_exceeded = false;

    let mut absorb = |value: &FetchedValue| {
        value_incomplete |= value.incomplete;
        value_bound_exceeded |= value.bound;
    };

    for candidate in &candidates.candidates {
        match candidate.kind {
            BringsCandidateKind::Added => {
                let b_value = fetched_value(&b_map, &candidate.path);
                absorb(&b_value);
                let base_value = if candidate.direct {
                    let a_value = fetched_value(&a_map, &candidate.path);
                    absorb(&a_value);
                    Some(a_value)
                } else {
                    None
                };
                added.push(diff_entry_for(
                    candidate,
                    base_value,
                    Some(b_value),
                    BringsCandidateKind::Added,
                    candidate.direct,
                ));
            }
            BringsCandidateKind::Removed => {
                let a_value = fetched_value(&a_map, &candidate.path);
                absorb(&a_value);
                let candidate_value = if candidate.direct {
                    let b_value = fetched_value(&b_map, &candidate.path);
                    absorb(&b_value);
                    Some(b_value)
                } else {
                    None
                };
                removed.push(diff_entry_for(
                    candidate,
                    Some(a_value),
                    candidate_value,
                    BringsCandidateKind::Removed,
                    candidate.direct,
                ));
            }
            BringsCandidateKind::DefinitionChanged | BringsCandidateKind::Direct => {
                let a_value = fetched_value(&a_map, &candidate.path);
                let b_value = fetched_value(&b_map, &candidate.path);
                absorb(&a_value);
                absorb(&b_value);
                if a_value.incomplete || a_value.bound || b_value.incomplete || b_value.bound {
                    modified.push(diff_entry_for(
                        candidate,
                        Some(a_value),
                        Some(b_value),
                        candidate.kind,
                        candidate.direct,
                    ));
                    continue;
                }
                let (equal_after, equal_raw) = value_repr_equal_after_source(
                    &a_value.value,
                    &b_value.value,
                    source_a,
                    source_b,
                );
                if !equal_after {
                    modified.push(diff_entry_for(
                        candidate,
                        Some(a_value),
                        Some(b_value),
                        candidate.kind,
                        candidate.direct,
                    ));
                } else if !equal_raw {
                    source_coupled += 1;
                } else if candidate.kind == BringsCandidateKind::DefinitionChanged
                    && candidate.direct
                {
                    // Direct with equal values is listed modified only when
                    // metadata changed (definition_changed).
                    modified.push(diff_entry_for(
                        candidate,
                        Some(a_value),
                        Some(b_value),
                        candidate.kind,
                        candidate.direct,
                    ));
                } else {
                    definition_only += 1;
                }
            }
        }
    }
    let options_total = (added.len() + removed.len() + modified.len()) as u64;
    let truncated = candidates.unclassified > 0;
    BringsClassification {
        diff: OptionDiff {
            added,
            removed,
            modified,
            options_total,
            source_coupled,
            definition_only,
            candidates_total: candidates.candidates_total,
            unclassified: candidates.unclassified,
            coverage: COVERAGE_EXPLICIT_DEFINITION_CHANGES.to_string(),
            truncated,
        },
        value_incomplete,
        value_bound_exceeded,
    }
}

/// Computes the per-system brings result from complete indexes, candidate
/// selection and value classification (F23 #6).
pub fn brings_result(
    a: &DefinitionIndexObservation,
    b: &DefinitionIndexObservation,
    candidates: &CandidateSet,
    classification: &BringsClassification,
) -> BringsResult {
    if !a.failed.is_empty() || !b.failed.is_empty() {
        return BringsResult::unprovable(reason::DEFINITION_INDEX_INCOMPLETE);
    }
    if a.truncated || b.truncated {
        return BringsResult::unprovable(reason::DEFINITION_INDEX_BOUND_EXCEEDED);
    }
    if candidates.unclassified > 0 {
        return BringsResult::unprovable(reason::BRINGS_VALUE_BUDGET_EXCEEDED);
    }
    if classification.value_incomplete {
        return BringsResult::unprovable(reason::OPTION_VALUES_INCOMPLETE);
    }
    if classification.value_bound_exceeded {
        return BringsResult::unprovable(reason::OPTION_VALUES_BOUND_EXCEEDED);
    }
    BringsResult::Proven
}

/// Whether a JSON value is a serializable scalar (null/bool/number/string).
pub fn value_is_serializable_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    )
}

/// Candidate declaration guard: declared in the repository (Repo origin).
pub fn repo_alternative_declaration_eligible(origin: DeclarationOrigin) -> bool {
    origin == DeclarationOrigin::Repo
}

/// Candidate type guard: `bool` token or a serializable scalar value.
pub fn bool_or_scalar_guard(type_name: &str, value: &Value) -> bool {
    type_name == "bool" || value_is_serializable_scalar(value)
}

/// Candidate origin guard: declared in the repository on both systems.
pub fn candidate_origins_eligible(
    reference: Option<DeclarationOrigin>,
    target: Option<DeclarationOrigin>,
) -> bool {
    matches!(reference, Some(DeclarationOrigin::Repo))
        && matches!(target, Some(DeclarationOrigin::Repo))
}

/// Candidate value guard: different values and both serializable scalars.
pub fn candidate_values_eligible(reference: &Value, target: &Value) -> bool {
    reference != target
        && value_is_serializable_scalar(reference)
        && value_is_serializable_scalar(target)
}

/// Candidate secret guard: neither value looks secret.
pub fn candidate_not_secret(reference: &Value, target: &Value, rules: &RedactionRules) -> bool {
    !rules.value_contains_secret_in_values(reference)
        && !rules.value_contains_secret_in_values(target)
}

/// Set algebra for comparison: `(common, bypassed, extra)`, each sorted and
/// bounded to `limit`.
pub fn comparison_sets(
    original: &BTreeSet<OptionPath>,
    alternative: &BTreeSet<OptionPath>,
    limit: usize,
) -> (Vec<OptionPath>, Vec<OptionPath>, Vec<OptionPath>) {
    let common: Vec<OptionPath> = original.intersection(alternative).cloned().collect();
    let bypassed: Vec<OptionPath> = alternative.difference(original).cloned().collect();
    let extra: Vec<OptionPath> = original.difference(alternative).cloned().collect();
    (
        common.into_iter().take(limit).collect(),
        bypassed.into_iter().take(limit).collect(),
        extra.into_iter().take(limit).collect(),
    )
}

/// Whether the target appears in the alternative's brings with the intended
/// JSON value (F11 `verified`).
pub fn alternative_verified(diff: &OptionDiff, target: &OptionPath, expected: &Value) -> bool {
    diff.added
        .iter()
        .chain(diff.modified.iter())
        .find(|entry| &entry.path == target)
        .and_then(|entry| entry.candidate_value.as_ref())
        .is_some_and(|value| match value {
            ValueRepr::Json { value } => value == expected,
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_layer::{
        reason, DeclarationOrigin, DefinitionIndexEntry, IndexFailure, OptionValueEntry,
        OptionValuesObservation,
    };

    fn path(segments: &[&str]) -> OptionPath {
        OptionPath::new(segments.iter().map(|segment| segment.to_string())).unwrap()
    }

    fn file(name: &str, owner: DefinitionOwner) -> SnapshotFile {
        SnapshotFile {
            file: Some(name.to_string()),
            owner,
        }
    }

    fn index_entry(
        segments: &[&str],
        prio: i64,
        count: u32,
        files: Vec<SnapshotFile>,
        digest: &str,
        total: u32,
        declared_in: Option<DeclarationOrigin>,
    ) -> DefinitionIndexEntry {
        DefinitionIndexEntry {
            path: path(segments),
            highest_prio: prio,
            definition_count: count,
            files,
            files_total: total,
            files_digest: digest.to_string(),
            declared_in,
            declaration_files: Vec::new(),
        }
    }

    fn index(entries: Vec<DefinitionIndexEntry>) -> DefinitionIndexObservation {
        let scanned = entries.len() as u64;
        DefinitionIndexObservation {
            entries,
            scanned,
            skipped_internal: 0,
            truncated: false,
            failed: Vec::new(),
        }
    }

    fn value_entry(segments: &[&str], value: Value) -> OptionValueEntry {
        OptionValueEntry {
            path: path(segments),
            present: true,
            value: ValueRepr::json(value),
            value_truncated: false,
        }
    }

    fn values(entries: Vec<OptionValueEntry>) -> OptionValuesObservation {
        OptionValuesObservation {
            entries,
            evaluations: 1,
        }
    }

    #[test]
    fn index_candidates_truth_table_direct_override_and_order() {
        let repo = vec![file("modules/a.nix", DefinitionOwner::Hand)];
        let a = index(vec![
            index_entry(
                &["removed"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["changed"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["same"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
        ]);
        let b = index(vec![
            index_entry(
                &["added"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["changed"],
                50,
                2,
                repo.clone(),
                "d2",
                2,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["same"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
        ]);
        let direct: BTreeSet<OptionPath> =
            [path(&["only_direct"]), path(&["same"]), path(&["changed"])]
                .into_iter()
                .collect();
        let set = index_candidates(&a, &b, &direct);
        assert_eq!(set.candidates_total, 5);
        assert_eq!(set.unclassified, 0);
        let kinds: Vec<(OptionPath, BringsCandidateKind, bool)> = set
            .candidates
            .iter()
            .map(|candidate| (candidate.path.clone(), candidate.kind, candidate.direct))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (
                    path(&["changed"]),
                    BringsCandidateKind::DefinitionChanged,
                    true
                ),
                (path(&["only_direct"]), BringsCandidateKind::Direct, true),
                (path(&["same"]), BringsCandidateKind::Direct, true),
                (path(&["added"]), BringsCandidateKind::Added, false),
                (path(&["removed"]), BringsCandidateKind::Removed, false),
            ]
        );
        assert_eq!(
            set.a_value_paths,
            vec![
                path(&["changed"]),
                path(&["only_direct"]),
                path(&["removed"]),
                path(&["same"]),
            ]
        );
        assert_eq!(
            set.b_value_paths,
            vec![
                path(&["added"]),
                path(&["changed"]),
                path(&["only_direct"]),
                path(&["same"]),
            ]
        );
    }

    #[test]
    fn index_candidates_cuts_at_256_direct_first_and_exact_counts() {
        let mut b_entries = Vec::new();
        for index in 0..300 {
            b_entries.push(index_entry(
                &[&format!("opt{index:03}")],
                100,
                1,
                Vec::new(),
                "d",
                1,
                Some(DeclarationOrigin::Repo),
            ));
        }
        let b = index(b_entries);
        let a = index(Vec::new());
        let direct: BTreeSet<OptionPath> = [path(&["z-direct"])].into_iter().collect();
        let set = index_candidates(&a, &b, &direct);
        assert_eq!(set.candidates_total, 301);
        assert_eq!(set.candidates.len(), 256);
        assert_eq!(set.unclassified, 45);
        assert_eq!(set.candidates[0].path, path(&["z-direct"]));
        assert!(set.candidates[0].direct);
        assert_eq!(set.candidates[1].path, path(&["opt000"]));
        assert_eq!(set.candidates[255].path, path(&["opt254"]));
        // Value-fetch paths cover only the listed candidates.
        assert!(set.b_value_paths.contains(&path(&["opt254"])));
        assert!(!set.b_value_paths.contains(&path(&["opt255"])));
    }

    #[test]
    fn classify_brings_covers_all_rule_cases() {
        let repo = vec![file("modules/a.nix", DefinitionOwner::Hand)];
        let a = index(vec![
            index_entry(
                &["removed"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["def_same"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["def_changed"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["source"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["direct_same"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["direct_changed"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
        ]);
        let b = index(vec![
            index_entry(
                &["added"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["def_same"],
                100,
                2,
                repo.clone(),
                "d2",
                2,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["def_changed"],
                100,
                2,
                repo.clone(),
                "d2",
                2,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["source"],
                100,
                2,
                repo.clone(),
                "d2",
                2,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["direct_same"],
                100,
                1,
                repo.clone(),
                "d1",
                1,
                Some(DeclarationOrigin::Repo),
            ),
            index_entry(
                &["direct_changed"],
                100,
                2,
                repo.clone(),
                "d2",
                2,
                Some(DeclarationOrigin::Repo),
            ),
        ]);
        let direct: BTreeSet<OptionPath> = [
            path(&["direct_same"]),
            path(&["direct_changed"]),
            path(&["direct_only"]),
        ]
        .into_iter()
        .collect();
        let set = index_candidates(&a, &b, &direct);
        let a_values = values(vec![
            value_entry(&["removed"], serde_json::json!(false)),
            value_entry(&["def_same"], serde_json::json!("x")),
            value_entry(&["def_changed"], serde_json::json!(1)),
            value_entry(&["source"], serde_json::json!({"path": "/src/a/file"})),
            value_entry(&["direct_same"], serde_json::json!(1)),
            value_entry(&["direct_changed"], serde_json::json!(5)),
            value_entry(&["direct_only"], serde_json::json!("old")),
        ]);
        let b_values = values(vec![
            value_entry(&["added"], serde_json::json!(true)),
            value_entry(&["def_same"], serde_json::json!("x")),
            value_entry(&["def_changed"], serde_json::json!(2)),
            value_entry(&["source"], serde_json::json!({"path": "/src/b/file"})),
            value_entry(&["direct_same"], serde_json::json!(1)),
            value_entry(&["direct_changed"], serde_json::json!(5)),
            value_entry(&["direct_only"], serde_json::json!("new")),
        ]);
        let classification = classify_brings(&set, &a_values, &b_values, "/src/a", "/src/b");
        assert!(!classification.value_incomplete);
        assert!(!classification.value_bound_exceeded);
        let diff = &classification.diff;
        assert_eq!(diff.coverage, COVERAGE_EXPLICIT_DEFINITION_CHANGES);
        assert_eq!(diff.candidates_total, set.candidates_total);
        assert_eq!(diff.unclassified, 0);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].path, path(&["added"]));
        assert_eq!(diff.added[0].attribution, BringsAttribution::Repo);
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.removed[0].path, path(&["removed"]));
        assert_eq!(diff.removed[0].attribution, BringsAttribution::Repo);
        let modified_paths: Vec<OptionPath> = diff
            .modified
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        assert!(modified_paths.contains(&path(&["def_changed"])));
        assert!(modified_paths.contains(&path(&["direct_changed"])));
        assert!(modified_paths.contains(&path(&["direct_only"])));
        assert!(!modified_paths.contains(&path(&["def_same"])));
        assert!(!modified_paths.contains(&path(&["source"])));
        assert!(!modified_paths.contains(&path(&["direct_same"])));
        assert_eq!(diff.source_coupled, 1);
        // def_same + direct_same (metadata unchanged) are definition-only.
        assert_eq!(diff.definition_only, 2);
        assert_eq!(diff.options_total, 5);
        let direct_only = diff
            .modified
            .iter()
            .find(|entry| entry.path == path(&["direct_only"]))
            .unwrap();
        assert_eq!(direct_only.attribution, BringsAttribution::Direct);
        let direct_changed = diff
            .modified
            .iter()
            .find(|entry| entry.path == path(&["direct_changed"]))
            .unwrap();
        assert_eq!(direct_changed.attribution, BringsAttribution::Direct);
    }

    #[test]
    fn aborted_and_output_bound_values_mark_incomplete_and_bound() {
        let repo = vec![file("modules/a.nix", DefinitionOwner::Hand)];
        let a = index(vec![index_entry(
            &["x"],
            100,
            1,
            repo.clone(),
            "d1",
            1,
            Some(DeclarationOrigin::Repo),
        )]);
        let b = index(vec![index_entry(
            &["x"],
            100,
            2,
            repo.clone(),
            "d2",
            2,
            Some(DeclarationOrigin::Repo),
        )]);
        let set = index_candidates(&a, &b, &BTreeSet::new());
        let a_values = values(vec![OptionValueEntry {
            path: path(&["x"]),
            present: true,
            value: ValueRepr::json(serde_json::json!(1)),
            value_truncated: false,
        }]);
        let b_values = values(vec![OptionValueEntry {
            path: path(&["x"]),
            present: false,
            value: ValueRepr::unavailable("value_query_aborted"),
            value_truncated: false,
        }]);
        let classification = classify_brings(&set, &a_values, &b_values, "/a", "/b");
        assert!(classification.value_incomplete);
        assert!(!classification.value_bound_exceeded);
        assert_eq!(classification.diff.modified.len(), 1);
        assert!(matches!(
            classification.diff.modified[0].candidate_value,
            Some(ValueRepr::Unavailable { .. })
        ));
        assert_eq!(
            brings_result(&a, &b, &set, &classification),
            BringsResult::unprovable(reason::OPTION_VALUES_INCOMPLETE)
        );

        let bound_values = values(vec![OptionValueEntry {
            path: path(&["x"]),
            present: false,
            value: ValueRepr::unavailable("value_output_bound"),
            value_truncated: false,
        }]);
        let bound = classify_brings(&set, &a_values, &bound_values, "/a", "/b");
        assert!(bound.value_bound_exceeded);
        assert!(!bound.value_incomplete);
        assert_eq!(
            brings_result(&a, &b, &set, &bound),
            BringsResult::unprovable(reason::OPTION_VALUES_BOUND_EXCEEDED)
        );
    }

    #[test]
    fn brings_result_priority_and_proven_property() {
        let repo = vec![file("modules/a.nix", DefinitionOwner::Hand)];
        let a = index(vec![index_entry(
            &["x"],
            100,
            1,
            repo.clone(),
            "d1",
            1,
            Some(DeclarationOrigin::Repo),
        )]);
        let b = index(vec![index_entry(
            &["x"],
            100,
            2,
            repo.clone(),
            "d2",
            2,
            Some(DeclarationOrigin::Repo),
        )]);
        let set = index_candidates(&a, &b, &BTreeSet::new());
        let a_values = values(vec![value_entry(&["x"], serde_json::json!(1))]);
        let b_values = values(vec![value_entry(&["x"], serde_json::json!(2))]);
        let ok = classify_brings(&set, &a_values, &b_values, "/a", "/b");
        assert_eq!(brings_result(&a, &b, &set, &ok), BringsResult::Proven);
        assert_eq!(ok.diff.unclassified, 0);
        assert!(!ok.value_incomplete && !ok.value_bound_exceeded);

        let mut failed = b.clone();
        failed.failed = vec![IndexFailure {
            namespace: "services".into(),
        }];
        assert_eq!(
            brings_result(&a, &failed, &set, &ok),
            BringsResult::unprovable(reason::DEFINITION_INDEX_INCOMPLETE)
        );
        let mut truncated = b.clone();
        truncated.truncated = true;
        assert_eq!(
            brings_result(&a, &truncated, &set, &ok),
            BringsResult::unprovable(reason::DEFINITION_INDEX_BOUND_EXCEEDED)
        );
        let mut over = set.clone();
        over.unclassified = 4;
        assert_eq!(
            brings_result(&a, &b, &over, &ok),
            BringsResult::unprovable(reason::BRINGS_VALUE_BUDGET_EXCEEDED)
        );
        let mut incomplete = ok.clone();
        incomplete.value_incomplete = true;
        assert_eq!(
            brings_result(&a, &b, &set, &incomplete),
            BringsResult::unprovable(reason::OPTION_VALUES_INCOMPLETE)
        );
    }

    #[test]
    fn candidate_guards_enforce_origin_scalar_difference_and_secrecy() {
        assert!(value_is_serializable_scalar(&serde_json::json!(true)));
        assert!(value_is_serializable_scalar(&serde_json::json!("x")));
        assert!(!value_is_serializable_scalar(&serde_json::json!([1])));
        assert!(!value_is_serializable_scalar(&serde_json::json!({"a": 1})));
        assert!(bool_or_scalar_guard("bool", &serde_json::json!(true)));
        assert!(bool_or_scalar_guard("int", &serde_json::json!(1)));
        assert!(!bool_or_scalar_guard("attrsOf", &serde_json::json!([1])));
        assert!(candidate_origins_eligible(
            Some(DeclarationOrigin::Repo),
            Some(DeclarationOrigin::Repo)
        ));
        assert!(!candidate_origins_eligible(
            Some(DeclarationOrigin::External),
            Some(DeclarationOrigin::Repo)
        ));
        assert!(candidate_values_eligible(
            &serde_json::json!(true),
            &serde_json::json!(false)
        ));
        assert!(!candidate_values_eligible(
            &serde_json::json!(true),
            &serde_json::json!(true)
        ));
        let rules = RedactionRules::default();
        assert!(!candidate_not_secret(
            &serde_json::json!("password=hunter2"),
            &serde_json::json!(false),
            &rules
        ));
        assert!(candidate_not_secret(
            &serde_json::json!("ok"),
            &serde_json::json!(true),
            &rules
        ));
    }

    #[test]
    fn comparison_set_algebra_and_verification() {
        let original: BTreeSet<OptionPath> = [path(&["a"]), path(&["b"]), path(&["x"])]
            .into_iter()
            .collect();
        let alternative: BTreeSet<OptionPath> = [path(&["a"]), path(&["c"]), path(&["d"])]
            .into_iter()
            .collect();
        let (common, bypassed, extra) = comparison_sets(&original, &alternative, 64);
        assert_eq!(common, vec![path(&["a"])]);
        assert_eq!(bypassed, vec![path(&["c"]), path(&["d"])]);
        assert_eq!(extra, vec![path(&["b"]), path(&["x"])]);
        let mut diff = OptionDiff::default();
        diff.modified.push(OptionDiffEntry {
            path: path(&["a"]),
            declared_in: Some(DeclarationOrigin::External),
            attribution: BringsAttribution::Direct,
            base_value: Some(ValueRepr::json(serde_json::json!(false))),
            candidate_value: Some(ValueRepr::json(serde_json::json!(true))),
            base_files: Vec::new(),
            candidate_files: Vec::new(),
            base_highest_prio: None,
            candidate_highest_prio: None,
            base_files_total: None,
            candidate_files_total: None,
            base_value_truncated: false,
            candidate_value_truncated: false,
        });
        assert!(alternative_verified(
            &diff,
            &path(&["a"]),
            &serde_json::json!(true)
        ));
        assert!(!alternative_verified(
            &diff,
            &path(&["a"]),
            &serde_json::json!(false)
        ));
        assert!(!alternative_verified(
            &diff,
            &path(&["missing"]),
            &serde_json::json!(true)
        ));
    }
}
