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
    is_external_origin_file, is_repo_origin_file, reason, DeclarationOrigin, DefinitionOwner,
    OptionPath, OptionSnapshotEntry, OptionSnapshotObservation, ProofReason, RedactionRules,
    SnapshotFile, ValueRepr,
};

/// Maximum listed option changes per system (bounds truncation flag).
pub const MAX_BRINGS_ENTRIES: usize = 256;
/// Maximum winning definition files carried per snapshot entry.
pub const MAX_SNAPSHOT_FILES: usize = 8;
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
    /// Whether the listed entries were truncated to [`MAX_BRINGS_ENTRIES`].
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

/// Whether a snapshot observation is complete enough for a diff (F8).
pub fn snapshot_bound_reason(observation: &OptionSnapshotObservation) -> Option<ProofReason> {
    if !observation.failed_namespaces.is_empty() {
        return Some(ProofReason::with_detail(
            reason::OPTION_SNAPSHOT_INCOMPLETE,
            observation.failed_namespaces.join(","),
        ));
    }
    if observation.truncated {
        return Some(ProofReason::new(reason::OPTION_SNAPSHOT_BOUND_EXCEEDED));
    }
    None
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

/// Attributes one changed option using winning definitions (first match wins,
/// F8): direct, intent, repo, external, unknown.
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

fn definitions_differ(base: &OptionSnapshotEntry, candidate: &OptionSnapshotEntry) -> bool {
    base.highest_prio != candidate.highest_prio || base.files != candidate.files
}

fn diff_entry(
    path: OptionPath,
    base: Option<&OptionSnapshotEntry>,
    candidate: Option<&OptionSnapshotEntry>,
    attribution_files: &[SnapshotFile],
    direct: bool,
    declared_in: Option<DeclarationOrigin>,
) -> OptionDiffEntry {
    let base_value = base.map(|entry| entry.value.clone());
    let candidate_value = candidate.map(|entry| entry.value.clone());
    OptionDiffEntry {
        path,
        declared_in,
        attribution: attribute_change(attribution_files, direct),
        base_value,
        candidate_value,
        base_files: base.map(|entry| entry.files.clone()).unwrap_or_default(),
        candidate_files: candidate
            .map(|entry| entry.files.clone())
            .unwrap_or_default(),
        base_highest_prio: base.and_then(|entry| entry.highest_prio),
        candidate_highest_prio: candidate.and_then(|entry| entry.highest_prio),
        base_value_truncated: base.is_some_and(|entry| entry.value_truncated),
        candidate_value_truncated: candidate.is_some_and(|entry| entry.value_truncated),
    }
}

/// Pure option snapshot diff (F8). Returns a proof reason when a snapshot is
/// incomplete (failed namespace) or truncated by a bound.
pub fn diff_snapshots(
    base: &OptionSnapshotObservation,
    candidate: &OptionSnapshotObservation,
    base_source_path: &str,
    candidate_source_path: &str,
    direct_paths: &BTreeSet<OptionPath>,
) -> Result<OptionDiff, ProofReason> {
    if let Some(reason) = snapshot_bound_reason(base) {
        return Err(reason);
    }
    if let Some(reason) = snapshot_bound_reason(candidate) {
        return Err(reason);
    }
    let mut base_map: BTreeMap<OptionPath, &OptionSnapshotEntry> = BTreeMap::new();
    for entry in &base.entries {
        base_map.insert(entry.path.clone(), entry);
    }
    let mut candidate_map: BTreeMap<OptionPath, &OptionSnapshotEntry> = BTreeMap::new();
    for entry in &candidate.entries {
        candidate_map.insert(entry.path.clone(), entry);
    }
    let mut paths: BTreeSet<OptionPath> = BTreeSet::new();
    paths.extend(base_map.keys().cloned());
    paths.extend(candidate_map.keys().cloned());

    let mut added: Vec<OptionDiffEntry> = Vec::new();
    let mut removed: Vec<OptionDiffEntry> = Vec::new();
    let mut modified: Vec<OptionDiffEntry> = Vec::new();
    let mut source_coupled = 0u64;
    let mut definition_only = 0u64;

    for path in paths {
        let base_entry = base_map.get(&path).copied();
        let candidate_entry = candidate_map.get(&path).copied();
        let direct = direct_paths.contains(&path);
        match (base_entry, candidate_entry) {
            (None, Some(candidate_entry)) => {
                added.push(diff_entry(
                    path,
                    None,
                    Some(candidate_entry),
                    &candidate_entry.files,
                    direct,
                    candidate_entry.declared_in,
                ));
            }
            (Some(base_entry), None) => {
                removed.push(diff_entry(
                    path,
                    Some(base_entry),
                    None,
                    &base_entry.files,
                    direct,
                    base_entry.declared_in,
                ));
            }
            (Some(base_entry), Some(candidate_entry)) => {
                let (equal_after, equal_raw) = value_repr_equal_after_source(
                    &base_entry.value,
                    &candidate_entry.value,
                    base_source_path,
                    candidate_source_path,
                );
                if !equal_after {
                    modified.push(diff_entry(
                        path,
                        Some(base_entry),
                        Some(candidate_entry),
                        &candidate_entry.files,
                        direct,
                        candidate_entry.declared_in,
                    ));
                } else if !equal_raw {
                    source_coupled += 1;
                } else if definitions_differ(base_entry, candidate_entry) {
                    definition_only += 1;
                }
            }
            (None, None) => {}
        }
    }

    let total = added.len() + removed.len() + modified.len();
    let mut truncated = false;
    if total > MAX_BRINGS_ENTRIES {
        truncated = true;
        // Combine sorted by path and keep the first MAX_BRINGS_ENTRIES.
        let mut combined: Vec<(OptionPath, u8, OptionDiffEntry)> = Vec::with_capacity(total);
        for entry in added {
            combined.push((entry.path.clone(), 0, entry));
        }
        for entry in removed {
            combined.push((entry.path.clone(), 1, entry));
        }
        for entry in modified {
            combined.push((entry.path.clone(), 2, entry));
        }
        combined.sort_by(|left, right| left.0.cmp(&right.0));
        combined.truncate(MAX_BRINGS_ENTRIES);
        added = Vec::new();
        removed = Vec::new();
        modified = Vec::new();
        for (_, kind, entry) in combined {
            match kind {
                0 => added.push(entry),
                1 => removed.push(entry),
                _ => modified.push(entry),
            }
        }
    }
    Ok(OptionDiff {
        added,
        removed,
        modified,
        options_total: total as u64,
        source_coupled,
        definition_only,
        truncated,
    })
}

/// Whether a JSON value is a serializable scalar (null/bool/number/string).
pub fn value_is_serializable_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    )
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
    use crate::config_layer::{reason, DeclarationOrigin, RedactionRules};

    fn path(segments: &[&str]) -> OptionPath {
        OptionPath::new(segments.iter().map(|segment| segment.to_string())).unwrap()
    }

    fn file(name: &str, owner: DefinitionOwner) -> SnapshotFile {
        SnapshotFile {
            file: Some(name.to_string()),
            owner,
        }
    }

    fn entry(
        segments: &[&str],
        value: Value,
        files: Vec<SnapshotFile>,
        prio: i64,
        declared_in: DeclarationOrigin,
    ) -> OptionSnapshotEntry {
        OptionSnapshotEntry {
            path: path(segments),
            highest_prio: Some(prio),
            files,
            value: ValueRepr::json(value),
            value_truncated: false,
            declared_in: Some(declared_in),
        }
    }

    fn snapshot(entries: Vec<OptionSnapshotEntry>) -> OptionSnapshotObservation {
        let scanned = entries.len() as u64;
        OptionSnapshotObservation {
            entries,
            scanned,
            truncated: false,
            failed_namespaces: Vec::new(),
        }
    }

    #[test]
    fn diff_matches_added_removed_modified_and_counts_total() {
        let base = snapshot(vec![entry(
            &["a"],
            serde_json::json!(1),
            vec![file("modules/a.nix", DefinitionOwner::Hand)],
            100,
            DeclarationOrigin::Repo,
        )]);
        let candidate = snapshot(vec![
            entry(
                &["a"],
                serde_json::json!(2),
                vec![file("modules/a.nix", DefinitionOwner::Hand)],
                100,
                DeclarationOrigin::Repo,
            ),
            entry(
                &["b"],
                serde_json::json!(true),
                vec![file(
                    "<external>/nixos/modules/b.nix",
                    DefinitionOwner::Hand,
                )],
                100,
                DeclarationOrigin::External,
            ),
        ]);
        let diff = diff_snapshots(
            &base,
            &candidate,
            "/src/base",
            "/src/candidate",
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].path, path(&["b"]));
        assert_eq!(diff.added[0].attribution, BringsAttribution::External);
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].path, path(&["a"]));
        assert_eq!(diff.modified[0].attribution, BringsAttribution::Repo);
        assert_eq!(diff.options_total, 2);
        assert!(!diff.truncated);
    }

    #[test]
    fn diff_substitutes_base_source_path_and_counts_source_coupling() {
        let base = snapshot(vec![entry(
            &["cfg"],
            serde_json::json!({"path": "/src/base/file", "nested": ["/src/base/x"]}),
            vec![file("modules/m.nix", DefinitionOwner::Hand)],
            100,
            DeclarationOrigin::Repo,
        )]);
        let candidate = snapshot(vec![entry(
            &["cfg"],
            serde_json::json!({"path": "/src/candidate/file", "nested": ["/src/candidate/x"]}),
            vec![file("modules/m.nix", DefinitionOwner::Hand)],
            100,
            DeclarationOrigin::Repo,
        )]);
        let diff = diff_snapshots(
            &base,
            &candidate,
            "/src/base",
            "/src/candidate",
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(diff.added.is_empty() && diff.removed.is_empty() && diff.modified.is_empty());
        assert_eq!(diff.source_coupled, 1);
        assert_eq!(diff.options_total, 0);
    }

    #[test]
    fn diff_counts_definition_only_changes_not_listed() {
        let base = snapshot(vec![entry(
            &["a"],
            serde_json::json!(1),
            vec![file("modules/a.nix", DefinitionOwner::Hand)],
            100,
            DeclarationOrigin::Repo,
        )]);
        let candidate = snapshot(vec![entry(
            &["a"],
            serde_json::json!(1),
            vec![file("modules/b.nix", DefinitionOwner::Hand)],
            50,
            DeclarationOrigin::Repo,
        )]);
        let diff = diff_snapshots(
            &base,
            &candidate,
            "/src/base",
            "/src/candidate",
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(diff.modified.is_empty());
        assert_eq!(diff.definition_only, 1);
        assert_eq!(diff.options_total, 0);
    }

    #[test]
    fn attribution_order_is_direct_intent_repo_external_unknown() {
        let nod_file = file("nod/intents/x.json", DefinitionOwner::Nod);
        let repo_file = file("modules/a.nix", DefinitionOwner::Hand);
        let external_file = file("<external>/nixos/modules/a.nix", DefinitionOwner::Hand);
        assert_eq!(
            attribute_change(std::slice::from_ref(&repo_file), true),
            BringsAttribution::Direct
        );
        assert_eq!(
            attribute_change(&[nod_file.clone(), repo_file.clone()], false),
            BringsAttribution::Intent
        );
        assert_eq!(
            attribute_change(&[repo_file.clone(), external_file.clone()], false),
            BringsAttribution::Repo
        );
        assert_eq!(
            attribute_change(std::slice::from_ref(&external_file), false),
            BringsAttribution::External
        );
        assert_eq!(attribute_change(&[], false), BringsAttribution::Unknown);
        assert_eq!(
            attribute_change(&[file("", DefinitionOwner::Unknown)], false),
            BringsAttribution::Unknown
        );
    }

    #[test]
    fn diff_bounds_listing_to_256_with_exact_total_and_flag() {
        let entries: Vec<OptionSnapshotEntry> = (0..300)
            .map(|index| {
                entry(
                    &["opt", &format!("k{index:03}")],
                    serde_json::json!(index),
                    vec![file("modules/a.nix", DefinitionOwner::Hand)],
                    100,
                    DeclarationOrigin::Repo,
                )
            })
            .collect();
        let diff = diff_snapshots(
            &snapshot(Vec::new()),
            &snapshot(entries),
            "/a",
            "/b",
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(diff.options_total, 300);
        assert!(diff.truncated);
        assert_eq!(diff.added.len(), MAX_BRINGS_ENTRIES);
        // Sorted by path segments.
        assert_eq!(diff.added[0].path, path(&["opt", "k000"]));
        assert_eq!(diff.added[255].path, path(&["opt", "k255"]));
        assert_eq!(
            diff.added,
            diff_snapshots(
                &snapshot(Vec::new()),
                &snapshot(diff_input_entries()),
                "/a",
                "/b",
                &BTreeSet::new(),
            )
            .unwrap()
            .added
        );
    }

    fn diff_input_entries() -> Vec<OptionSnapshotEntry> {
        (0..300)
            .map(|index| {
                entry(
                    &["opt", &format!("k{index:03}")],
                    serde_json::json!(index),
                    vec![file("modules/a.nix", DefinitionOwner::Hand)],
                    100,
                    DeclarationOrigin::Repo,
                )
            })
            .collect()
    }

    #[test]
    fn snapshot_bounds_and_failed_namespaces_become_reasons() {
        let mut failed = snapshot(Vec::new());
        failed.failed_namespaces = vec!["services".into()];
        assert_eq!(
            snapshot_bound_reason(&failed).unwrap().code,
            reason::OPTION_SNAPSHOT_INCOMPLETE
        );
        let mut truncated = snapshot(Vec::new());
        truncated.truncated = true;
        assert_eq!(
            snapshot_bound_reason(&truncated).unwrap().code,
            reason::OPTION_SNAPSHOT_BOUND_EXCEEDED
        );
        assert!(snapshot_bound_reason(&snapshot(Vec::new())).is_none());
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

    #[test]
    fn diff_is_deterministic_and_sorted() {
        let base = snapshot(Vec::new());
        let candidate = snapshot(vec![
            entry(
                &["z"],
                serde_json::json!(1),
                vec![file("modules/a.nix", DefinitionOwner::Hand)],
                100,
                DeclarationOrigin::Repo,
            ),
            entry(
                &["a", "b"],
                serde_json::json!(2),
                vec![file("modules/a.nix", DefinitionOwner::Hand)],
                100,
                DeclarationOrigin::Repo,
            ),
            entry(
                &["a"],
                serde_json::json!(3),
                vec![file("modules/a.nix", DefinitionOwner::Hand)],
                100,
                DeclarationOrigin::Repo,
            ),
        ]);
        let first = diff_snapshots(&base, &candidate, "/a", "/b", &BTreeSet::new()).unwrap();
        let second = diff_snapshots(&base, &candidate, "/a", "/b", &BTreeSet::new()).unwrap();
        assert_eq!(first, second);
        let paths: Vec<OptionPath> = first.added.iter().map(|entry| entry.path.clone()).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }
}
