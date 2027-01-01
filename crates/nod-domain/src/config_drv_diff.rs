//! Pure derivation-graph diff and attribution (CFG-4c E9/E10).
//!
//! Derivation graphs are read from the local Nix store by an infrastructure
//! port; this module contains no I/O, no Nix syntax and never returns env
//! values. Pairing is top-down by `(name, input name, output set)`; pairs are
//! normalized under the map of already-paired base→candidate derivation and
//! output paths. Normalized-equal pairs are propagated; remaining pairs are
//! root causes. A root cause equal after also substituting the base source
//! path with the candidate source path is `source_path`, all others
//! `content`.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config_layer::ProofReason;

/// Maximum derivations visited per system (E9 bound).
pub const MAX_DERIVATIONS_VISITED: usize = 50_000;
/// Maximum bytes read per `.drv` file (E9 bound).
pub const MAX_DRV_BYTES: usize = 8 * 1024 * 1024;
/// Maximum reported root causes per system (E9 bound).
pub const MAX_ROOT_CAUSES: usize = 64;
/// Maximum reported dependency paths per system (E9 bound).
pub const MAX_DEPENDENCY_PATHS: usize = 16;
/// Maximum reported dependency path depth (E9 bound).
pub const MAX_DEPENDENCY_DEPTH: usize = 64;

/// One derivation output tuple from ATerm `Derive(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DerivationOutput {
    /// Output name (`out`, `dev`, ...).
    pub name: String,
    /// Store output path.
    pub path: String,
    /// Output hash algorithm (empty for input-addressed derivations).
    #[serde(default)]
    pub hash_algo: String,
    /// Output hash (empty for input-addressed derivations).
    #[serde(default)]
    pub hash: String,
}

/// One `inputDrvs` edge: a derivation path with requested output names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DerivationInput {
    /// Input derivation path.
    pub drv_path: String,
    /// Output names requested from the input derivation.
    #[serde(default)]
    pub outputs: Vec<String>,
}

/// One parsed derivation node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DerivationNode {
    /// Derivation store path.
    pub drv_path: String,
    /// Derivation name (`name` attr; store path name fallback).
    pub name: String,
    /// Outputs in ATerm order.
    #[serde(default)]
    pub outputs: Vec<DerivationOutput>,
    /// Input derivations.
    #[serde(default)]
    pub input_drvs: Vec<DerivationInput>,
    /// Input source store paths.
    #[serde(default)]
    pub input_srcs: Vec<String>,
    /// System string (`x86_64-linux`, ...).
    pub system: String,
    /// Builder path.
    pub builder: String,
    /// Builder arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment map (values are used only for comparison and are never
    /// copied into diff results).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl DerivationNode {
    /// Output names in deterministic sorted order.
    pub fn output_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.outputs.iter().map(|o| o.name.clone()).collect();
        names.sort();
        names.dedup();
        names
    }
}

/// Bounded derivation graph loaded from the local store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DerivationGraph {
    /// Nodes keyed by derivation store path.
    #[serde(default)]
    pub nodes: BTreeMap<String, DerivationNode>,
    /// True when a bound stopped traversal (visited count/bytes/time).
    #[serde(default)]
    pub truncated: bool,
    /// Stable reason token when truncated.
    #[serde(default)]
    pub truncated_reason: Option<String>,
}

/// Bounds for a derivation graph read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivationGraphBounds {
    /// Maximum derivations to visit (default [`MAX_DERIVATIONS_VISITED`]).
    pub max_derivations: usize,
    /// Maximum bytes per `.drv` file (default [`MAX_DRV_BYTES`]).
    pub max_drv_bytes: usize,
    /// Wall-clock budget in seconds.
    pub timeout_secs: u64,
}

impl Default for DerivationGraphBounds {
    fn default() -> Self {
        Self {
            max_derivations: MAX_DERIVATIONS_VISITED,
            max_drv_bytes: MAX_DRV_BYTES,
            timeout_secs: 300,
        }
    }
}

/// Classification of a derivation root cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RootCauseKind {
    /// Difference disappears after substituting the base source path with the
    /// candidate source path.
    SourcePath,
    /// Any other derivation content difference.
    Content,
}

/// One redacted root cause in a changed derivation pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DerivationRootCause {
    /// Derivation name (redacted).
    pub derivation: String,
    /// Base derivation path (source path replaced with `<source>`).
    pub drv_path: String,
    /// Changed field names only: `builder`, `args`, `system`, `inputSrcs`,
    /// `inputDrvs`, `outputs` or `env:<KEY>` (never env values).
    pub fields: Vec<String>,
    /// Whether the difference is source-path-only or content.
    pub kind: RootCauseKind,
}

/// A redacted dependency path from the root derivation to a root cause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DependencyPath {
    /// Derivation names from the top-level root to the root cause.
    pub derivations: Vec<String>,
}

/// Per-system derivation-diff attribution result (E9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SystemDerivationDiff {
    /// Root drvPaths are equal (no diff was needed).
    Equal,
    /// All root causes are source-path differences only.
    SourceCouplingOnly,
    /// At least one content root cause was found.
    Changed {
        /// Root causes (bounded to [`MAX_ROOT_CAUSES`]).
        root_causes: Vec<DerivationRootCause>,
        /// Paths from the root to root causes (bounded to
        /// [`MAX_DEPENDENCY_PATHS`] and depth [`MAX_DEPENDENCY_DEPTH`]).
        dependency_paths: Vec<DependencyPath>,
        /// True when a reporting bound truncated results.
        #[serde(default)]
        truncated: bool,
    },
    /// The derivation diff could not be proved.
    Unprovable {
        /// Stable proof reason (`derivation_unavailable` or
        /// `derivation_diff_bound_exceeded`).
        reason: ProofReason,
    },
}

impl SystemDerivationDiff {
    /// Whether the derivation diff proves exact equality.
    pub fn is_equal(&self) -> bool {
        matches!(self, Self::Equal)
    }

    /// Whether the diff proves source-path coupling only.
    pub fn is_source_coupling_only(&self) -> bool {
        matches!(self, Self::SourceCouplingOnly)
    }

    /// Whether the diff accepts equivalence (Equal or SourceCouplingOnly).
    pub fn accepted_equivalent(&self) -> bool {
        matches!(self, Self::Equal | Self::SourceCouplingOnly)
    }

    /// Whether the diff is provable (not `Unprovable`).
    pub fn is_provable(&self) -> bool {
        !matches!(self, Self::Unprovable { .. })
    }

    /// Dependency paths when changed and provable.
    pub fn dependency_paths(&self) -> &[DependencyPath] {
        match self {
            Self::Changed {
                dependency_paths, ..
            } => dependency_paths,
            _ => &[],
        }
    }

    /// Root causes when changed.
    pub fn root_causes(&self) -> &[DerivationRootCause] {
        match self {
            Self::Changed { root_causes, .. } => root_causes,
            _ => &[],
        }
    }

    /// Redacted compact detail for human/proof-failure messages (never env
    /// values).
    pub fn detail_redacted(&self) -> String {
        match self {
            Self::Equal => "equal".to_string(),
            Self::SourceCouplingOnly => "source_coupling_only".to_string(),
            Self::Changed {
                root_causes,
                dependency_paths,
                truncated,
            } => {
                let causes: Vec<String> = root_causes
                    .iter()
                    .map(|cause| {
                        format!(
                            "{}[{}]:{} ({:?})",
                            cause.derivation,
                            cause.drv_path,
                            cause.fields.join(","),
                            cause.kind
                        )
                    })
                    .collect();
                let paths: Vec<String> = dependency_paths
                    .iter()
                    .map(|path| path.derivations.join(" -> "))
                    .collect();
                format!(
                    "changed root_causes=[{}] dependency_paths=[{}] truncated={truncated}",
                    causes.join("; "),
                    paths.join("; ")
                )
            }
            Self::Unprovable { reason } => format!("unprovable({})", reason.code),
        }
    }
}

fn unprovable(code: &str) -> SystemDerivationDiff {
    SystemDerivationDiff::Unprovable {
        reason: ProofReason::new(code),
    }
}

/// Redacts any occurrence of either source path to `<source>`.
pub fn redact_source_paths(text: &str, source_paths: &[&str]) -> String {
    let mut out = text.to_string();
    let mut ordered: Vec<&str> = source_paths
        .iter()
        .copied()
        .filter(|path| !path.is_empty())
        .collect();
    ordered.sort_by_key(|path| std::cmp::Reverse(path.len()));
    for path in ordered {
        if out.contains(path) {
            out = out.replace(path, "<source>");
        }
    }
    out
}

/// Substitutes mapped paths inside one string, preferring the longest match
/// at each byte position.
fn substitute_paths(input: &str, mapping: &BTreeMap<String, String>) -> String {
    if mapping.is_empty() {
        return input.to_string();
    }
    let mut keys: Vec<(&String, &String)> = mapping.iter().collect();
    keys.sort_by(|left, right| {
        right
            .0
            .len()
            .cmp(&left.0.len())
            .then_with(|| left.0.cmp(right.0))
    });
    let mut out = String::with_capacity(input.len());
    let mut offset = 0usize;
    while offset < input.len() {
        if input.is_char_boundary(offset) {
            let tail = &input[offset..];
            if let Some((key, value)) = keys.iter().find(|(key, _)| tail.starts_with(key.as_str()))
            {
                out.push_str(value);
                offset += key.len();
                continue;
            }
        }
        let ch = input[offset..].chars().next().expect("valid utf-8");
        out.push(ch);
        offset += ch.len_utf8();
    }
    out
}

fn mapped_join(values: &[String], mapping: &BTreeMap<String, String>) -> Vec<String> {
    let mut mapped: Vec<String> = values
        .iter()
        .map(|value| substitute_paths(value, mapping))
        .collect();
    mapped.sort();
    mapped
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ComparableNode {
    outputs: Vec<(String, String, String)>,
    input_drvs: Vec<(String, Vec<String>)>,
    input_srcs: Vec<String>,
    system: String,
    builder: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

fn comparable(
    node: &DerivationNode,
    mapping: &BTreeMap<String, String>,
    substitute_own: bool,
) -> ComparableNode {
    let mut outputs: Vec<(String, String, String)> = node
        .outputs
        .iter()
        .map(|output| {
            let path = if substitute_own {
                substitute_paths(&output.path, mapping)
            } else {
                output.path.clone()
            };
            (
                output.name.clone(),
                path,
                format!("{}:{}", output.hash_algo, output.hash),
            )
        })
        .collect();
    outputs.sort();
    let mut input_drvs: Vec<(String, Vec<String>)> = node
        .input_drvs
        .iter()
        .map(|input| {
            let path = if substitute_own {
                substitute_paths(&input.drv_path, mapping)
            } else {
                input.drv_path.clone()
            };
            let mut outs = input.outputs.clone();
            outs.sort();
            (path, outs)
        })
        .collect();
    input_drvs.sort();
    input_drvs.dedup();
    let input_srcs = if substitute_own {
        mapped_join(&node.input_srcs, mapping)
    } else {
        let mut values = node.input_srcs.clone();
        values.sort();
        values
    };
    let system = if substitute_own {
        substitute_paths(&node.system, mapping)
    } else {
        node.system.clone()
    };
    let builder = if substitute_own {
        substitute_paths(&node.builder, mapping)
    } else {
        node.builder.clone()
    };
    let args = if substitute_own {
        mapped_join(&node.args, mapping)
    } else {
        node.args.clone()
    };
    let env = node
        .env
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                if substitute_own {
                    substitute_paths(value, mapping)
                } else {
                    value.clone()
                },
            )
        })
        .collect();
    ComparableNode {
        outputs,
        input_drvs,
        input_srcs,
        system,
        builder,
        args,
        env,
    }
}

fn changed_fields(base: &ComparableNode, candidate: &ComparableNode) -> Vec<String> {
    let mut fields = Vec::new();
    if base.builder != candidate.builder {
        fields.push("builder".to_string());
    }
    if base.args != candidate.args {
        fields.push("args".to_string());
    }
    if base.system != candidate.system {
        fields.push("system".to_string());
    }
    if base.input_srcs != candidate.input_srcs {
        fields.push("inputSrcs".to_string());
    }
    if base.input_drvs != candidate.input_drvs {
        fields.push("inputDrvs".to_string());
    }
    if base.outputs != candidate.outputs {
        fields.push("outputs".to_string());
    }
    let mut env_keys: BTreeSet<&String> = BTreeSet::new();
    for key in base.env.keys() {
        env_keys.insert(key);
    }
    for key in candidate.env.keys() {
        env_keys.insert(key);
    }
    for key in env_keys {
        if base.env.get(key) != candidate.env.get(key) {
            fields.push(format!("env:{key}"));
        }
    }
    fields
}

fn pair_input_key(node: &DerivationNode, requested_outputs: &[String]) -> (String, String, String) {
    let mut requested: Vec<String> = requested_outputs.to_vec();
    requested.sort();
    requested.dedup();
    let mut outputs = node.output_names();
    outputs.sort();
    outputs.dedup();
    (node.name.clone(), requested.join(","), outputs.join(","))
}

fn output_name_map(node: &DerivationNode) -> BTreeMap<String, String> {
    node.outputs
        .iter()
        .map(|output| (output.name.clone(), output.path.clone()))
        .collect()
}

fn add_pair_path_map(
    base: &DerivationNode,
    candidate: &DerivationNode,
    mapping: &mut BTreeMap<String, String>,
) {
    if !base.drv_path.is_empty() && !candidate.drv_path.is_empty() {
        mapping.insert(base.drv_path.clone(), candidate.drv_path.clone());
    }
    let candidate_outputs = output_name_map(candidate);
    for output in &base.outputs {
        if let Some(candidate_path) = candidate_outputs.get(&output.name) {
            if !output.path.is_empty() && !candidate_path.is_empty() {
                mapping.insert(output.path.clone(), candidate_path.clone());
            }
        }
    }
}

/// Computes the pure per-system derivation diff between two root drv paths.
///
/// `graph` must contain both root closures (the port reads them). The result
/// contains only redacted names, drv paths and changed field names.
pub fn diff_derivations(
    base_root: &str,
    candidate_root: &str,
    graph: &DerivationGraph,
    base_source_path: &str,
    candidate_source_path: &str,
) -> SystemDerivationDiff {
    if base_root == candidate_root {
        return SystemDerivationDiff::Equal;
    }
    if graph.truncated {
        return unprovable(crate::config_layer::reason::DERIVATION_DIFF_BOUND_EXCEEDED);
    }
    let (Some(base_root_node), Some(candidate_root_node)) =
        (graph.nodes.get(base_root), graph.nodes.get(candidate_root))
    else {
        return unprovable(crate::config_layer::reason::DERIVATION_UNAVAILABLE);
    };

    let mut drv_mapping: BTreeMap<String, String> = BTreeMap::new();
    let mut used_candidates: BTreeSet<String> = BTreeSet::new();
    let mut visited_bases: BTreeSet<String> = BTreeSet::new();
    let mut pairs: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut queue: std::collections::VecDeque<(String, String, Vec<String>)> =
        std::collections::VecDeque::new();

    add_pair_path_map(base_root_node, candidate_root_node, &mut drv_mapping);
    drv_mapping.insert(base_root.to_string(), candidate_root.to_string());
    used_candidates.insert(candidate_root.to_string());
    visited_bases.insert(base_root.to_string());
    queue.push_back((
        base_root.to_string(),
        candidate_root.to_string(),
        Vec::new(),
    ));

    let mut visited_count = 0usize;
    while let Some((base_path, candidate_path, trail)) = queue.pop_front() {
        visited_count += 1;
        if visited_count > MAX_DERIVATIONS_VISITED {
            return unprovable(crate::config_layer::reason::DERIVATION_DIFF_BOUND_EXCEEDED);
        }
        let Some(base_node) = graph.nodes.get(&base_path) else {
            return unprovable(crate::config_layer::reason::DERIVATION_UNAVAILABLE);
        };
        let Some(candidate_node) = graph.nodes.get(&candidate_path) else {
            return unprovable(crate::config_layer::reason::DERIVATION_UNAVAILABLE);
        };
        let mut pair_trail = trail;
        if pair_trail.len() < MAX_DEPENDENCY_DEPTH {
            pair_trail.push(base_node.name.clone());
        }
        pairs.push((
            base_path.clone(),
            candidate_path.clone(),
            pair_trail.clone(),
        ));

        // Pair inputs top-down by (name, requested input output name, output
        // set). Deterministic one-to-one matching in sorted key/path order.
        let candidate_entries: Vec<(String, (String, String, String), DerivationInput)> =
            candidate_node
                .input_drvs
                .iter()
                .filter_map(|input| {
                    let node = graph.nodes.get(&input.drv_path)?;
                    let key = pair_input_key(node, &input.outputs);
                    Some((input.drv_path.clone(), key, input.clone()))
                })
                .collect();
        let mut base_entries: Vec<(DerivationInput, (String, String, String))> = base_node
            .input_drvs
            .iter()
            .filter_map(|input| {
                let node = graph.nodes.get(&input.drv_path)?;
                let key = pair_input_key(node, &input.outputs);
                Some((input.clone(), key))
            })
            .collect();
        base_entries.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then_with(|| left.0.drv_path.cmp(&right.0.drv_path))
        });
        for (base_input, base_key) in base_entries {
            if drv_mapping.contains_key(&base_input.drv_path) {
                continue;
            }
            let Some((candidate_input_path, _, candidate_input)) = candidate_entries
                .iter()
                .find(|(path, key, _)| *key == base_key && !used_candidates.contains(path))
            else {
                continue;
            };
            let _ = candidate_input;
            let Some(base_input_node) = graph.nodes.get(&base_input.drv_path) else {
                continue;
            };
            let Some(candidate_input_node) = graph.nodes.get(candidate_input_path) else {
                continue;
            };
            add_pair_path_map(base_input_node, candidate_input_node, &mut drv_mapping);
            drv_mapping.insert(base_input.drv_path.clone(), candidate_input_path.clone());
            used_candidates.insert(candidate_input_path.clone());
            if visited_bases.insert(base_input.drv_path.clone()) {
                queue.push_back((
                    base_input.drv_path.clone(),
                    candidate_input_path.clone(),
                    pair_trail.clone(),
                ));
            }
        }
    }

    // Ensure all base input references that point at paired derivations map
    // to their candidate derivation path even if their nodes were missing.
    let mut roots: Vec<(DerivationRootCause, Vec<String>)> = Vec::new();
    let mut truncated = false;
    let mut source_map: BTreeMap<String, String> = drv_mapping.clone();
    if !base_source_path.is_empty() && !candidate_source_path.is_empty() {
        source_map.insert(
            base_source_path.to_string(),
            candidate_source_path.to_string(),
        );
    }
    for (base_path, candidate_path, trail) in &pairs {
        let (Some(base_node), Some(candidate_node)) =
            (graph.nodes.get(base_path), graph.nodes.get(candidate_path))
        else {
            return unprovable(crate::config_layer::reason::DERIVATION_UNAVAILABLE);
        };
        let base_cmp = comparable(base_node, &drv_mapping, true);
        let candidate_cmp = comparable(candidate_node, &drv_mapping, false);
        if base_cmp == candidate_cmp {
            // Propagated from paired inputs/outputs.
            continue;
        }
        let fields = changed_fields(&base_cmp, &candidate_cmp);
        let source_cmp = comparable(base_node, &source_map, true);
        let kind = if source_cmp == candidate_cmp {
            RootCauseKind::SourcePath
        } else {
            RootCauseKind::Content
        };
        let mut fields = if fields.is_empty() {
            vec!["outputs".to_string()]
        } else {
            fields
        };
        fields.sort();
        fields.dedup();
        let derivation =
            redact_source_paths(&base_node.name, &[base_source_path, candidate_source_path]);
        let drv_path = redact_source_paths(base_path, &[base_source_path, candidate_source_path]);
        let mut redacted_trail: Vec<String> = trail
            .iter()
            .map(|name| redact_source_paths(name, &[base_source_path, candidate_source_path]))
            .collect();
        if redacted_trail.len() > MAX_DEPENDENCY_DEPTH {
            redacted_trail.truncate(MAX_DEPENDENCY_DEPTH);
            truncated = true;
        }
        roots.push((
            DerivationRootCause {
                derivation,
                drv_path,
                fields,
                kind,
            },
            redacted_trail,
        ));
    }

    if roots.is_empty() {
        // Structurally equal under the map but different root drvPaths: keep an
        // honest content root cause at the root rather than claiming equality
        // or source coupling without evidence.
        let derivation = redact_source_paths(
            &base_root_node.name,
            &[base_source_path, candidate_source_path],
        );
        let drv_path = redact_source_paths(base_root, &[base_source_path, candidate_source_path]);
        roots.push((
            DerivationRootCause {
                derivation: derivation.clone(),
                drv_path,
                fields: vec!["outputs".to_string()],
                kind: RootCauseKind::Content,
            },
            vec![derivation],
        ));
    }

    if roots.len() > MAX_ROOT_CAUSES {
        truncated = true;
        roots.truncate(MAX_ROOT_CAUSES);
    }
    let all_source = roots
        .iter()
        .all(|(cause, _)| cause.kind == RootCauseKind::SourcePath);
    if all_source {
        return SystemDerivationDiff::SourceCouplingOnly;
    }

    let mut dependency_paths: Vec<DependencyPath> = Vec::new();
    let mut seen_paths: BTreeSet<Vec<String>> = BTreeSet::new();
    for (_, trail) in &roots {
        let key = trail.clone();
        if seen_paths.insert(key) {
            if dependency_paths.len() >= MAX_DEPENDENCY_PATHS {
                truncated = true;
                continue;
            }
            dependency_paths.push(DependencyPath {
                derivations: trail.clone(),
            });
        }
    }
    let root_causes: Vec<DerivationRootCause> = roots.into_iter().map(|(cause, _)| cause).collect();
    SystemDerivationDiff::Changed {
        root_causes,
        dependency_paths,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(path: &str, name: &str, env: &[(&str, &str)]) -> DerivationNode {
        DerivationNode {
            drv_path: path.to_string(),
            name: name.to_string(),
            outputs: vec![DerivationOutput {
                name: "out".to_string(),
                path: format!("{path}-out"),
                hash_algo: String::new(),
                hash: String::new(),
            }],
            input_drvs: Vec::new(),
            input_srcs: Vec::new(),
            system: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "touch $out".to_string()],
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn graph(nodes: Vec<DerivationNode>) -> DerivationGraph {
        DerivationGraph {
            nodes: nodes
                .into_iter()
                .map(|node| (node.drv_path.clone(), node))
                .collect(),
            truncated: false,
            truncated_reason: None,
        }
    }

    fn link(parent: &mut DerivationNode, child: &str) {
        parent.input_drvs.push(DerivationInput {
            drv_path: child.to_string(),
            outputs: vec!["out".to_string()],
        });
    }

    #[test]
    fn equal_root_is_equal_without_nodes() {
        let empty = DerivationGraph::default();
        assert_eq!(
            diff_derivations("/nix/store/a.drv", "/nix/store/a.drv", &empty, "", ""),
            SystemDerivationDiff::Equal
        );
    }

    #[test]
    fn propagated_parent_and_single_child_root_cause() {
        let mut base_parent = node("/nix/store/bp.drv", "top", &[("a", "1")]);
        let mut cand_parent = node("/nix/store/cp.drv", "top", &[("a", "1")]);
        link(&mut base_parent, "/nix/store/bc.drv");
        link(&mut cand_parent, "/nix/store/cc.drv");
        let base_child = node("/nix/store/bc.drv", "child", &[("x", "base")]);
        let cand_child = node("/nix/store/cc.drv", "child", &[("x", "changed")]);
        let g = graph(vec![base_parent, cand_parent, base_child, cand_child]);
        let diff = diff_derivations("/nix/store/bp.drv", "/nix/store/cp.drv", &g, "", "");
        match diff {
            SystemDerivationDiff::Changed {
                root_causes,
                dependency_paths,
                truncated,
            } => {
                assert!(!truncated);
                assert_eq!(root_causes.len(), 1);
                assert_eq!(root_causes[0].derivation, "child");
                assert_eq!(root_causes[0].fields, vec!["env:x".to_string()]);
                assert_eq!(root_causes[0].kind, RootCauseKind::Content);
                assert_eq!(dependency_paths.len(), 1);
                assert_eq!(
                    dependency_paths[0].derivations,
                    vec!["top".to_string(), "child".to_string()]
                );
            }
            other => panic!("expected changed, got {other:?}"),
        }
    }

    #[test]
    fn source_path_only_root_cause_is_source_coupling_only() {
        let base_src = "/nix/store/old-source";
        let cand_src = "/nix/store/new-source";
        let mut base = node("/nix/store/old-pkg.drv", "pkg", &[("src", base_src)]);
        let mut cand = node("/nix/store/new-pkg.drv", "pkg", &[("src", cand_src)]);
        base.builder = format!("{base_src}/builder");
        cand.builder = format!("{cand_src}/builder");
        let g = graph(vec![base, cand]);
        assert_eq!(
            diff_derivations(
                "/nix/store/old-pkg.drv",
                "/nix/store/new-pkg.drv",
                &g,
                base_src,
                cand_src
            ),
            SystemDerivationDiff::SourceCouplingOnly
        );
    }

    #[test]
    fn env_values_never_appear_and_source_paths_are_redacted() {
        let base_src = "/nix/store/old-source";
        let cand_src = "/nix/store/new-source";
        let mut base = node(
            "/nix/store/old-pkg.drv",
            "pkg",
            &[("TOKEN", "very-secret-value")],
        );
        let mut cand = node(
            "/nix/store/new-pkg.drv",
            "pkg",
            &[("TOKEN", "different-secret-value")],
        );
        base.drv_path = format!("{base_src}-pkg.drv");
        cand.drv_path = format!("{cand_src}-pkg.drv");
        let g = graph(vec![base, cand]);
        let diff = diff_derivations(
            &format!("{base_src}-pkg.drv"),
            &format!("{cand_src}-pkg.drv"),
            &g,
            base_src,
            cand_src,
        );
        let json = serde_json::to_string(&diff).unwrap();
        assert!(!json.contains("very-secret-value"));
        assert!(!json.contains("different-secret-value"));
        assert!(!json.contains(base_src));
        assert!(!json.contains(cand_src));
        assert!(json.contains("env:TOKEN"));
        assert!(json.contains("<source>"));
    }

    #[test]
    fn deterministic_and_propagated_multi_level() {
        let mut b0 = node("/nix/store/b0.drv", "root", &[]);
        let mut c0 = node("/nix/store/c0.drv", "root", &[]);
        let mut b1 = node("/nix/store/b1.drv", "mid", &[]);
        let mut c1 = node("/nix/store/c1.drv", "mid", &[]);
        let b2 = node("/nix/store/b2.drv", "leaf", &[("v", "a")]);
        let c2 = node("/nix/store/c2.drv", "leaf", &[("v", "b")]);
        link(&mut b0, &b1.drv_path);
        link(&mut c0, &c1.drv_path);
        link(&mut b1, &b2.drv_path);
        link(&mut c1, &c2.drv_path);
        let g = graph(vec![b0, c0, b1, c1, b2, c2]);
        let first = diff_derivations("/nix/store/b0.drv", "/nix/store/c0.drv", &g, "", "");
        let second = diff_derivations("/nix/store/b0.drv", "/nix/store/c0.drv", &g, "", "");
        assert_eq!(first, second);
        match first {
            SystemDerivationDiff::Changed {
                root_causes,
                dependency_paths,
                ..
            } => {
                assert_eq!(root_causes.len(), 1);
                assert_eq!(root_causes[0].derivation, "leaf");
                assert_eq!(dependency_paths[0].derivations, ["root", "mid", "leaf"]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn truncation_and_bounds_are_flagged() {
        let mut base_root = node("/nix/store/br.drv", "root", &[]);
        let mut cand_root = node("/nix/store/cr.drv", "root", &[]);
        let mut nodes = Vec::new();
        for index in 0..(MAX_ROOT_CAUSES + 5) {
            let base = node(
                &format!("/nix/store/b{index}.drv"),
                &format!("child-{index:03}"),
                &[("v", "a")],
            );
            let cand = node(
                &format!("/nix/store/c{index}.drv"),
                &format!("child-{index:03}"),
                &[("v", "b")],
            );
            link(&mut base_root, &base.drv_path);
            link(&mut cand_root, &cand.drv_path);
            nodes.push(base);
            nodes.push(cand);
        }
        nodes.push(base_root);
        nodes.push(cand_root);
        let g = graph(nodes);
        match diff_derivations("/nix/store/br.drv", "/nix/store/cr.drv", &g, "", "") {
            SystemDerivationDiff::Changed {
                root_causes,
                dependency_paths,
                truncated,
            } => {
                assert!(truncated);
                assert_eq!(root_causes.len(), MAX_ROOT_CAUSES);
                assert!(dependency_paths.len() <= MAX_DEPENDENCY_PATHS);
                assert_eq!(dependency_paths.len(), MAX_DEPENDENCY_PATHS);
            }
            other => panic!("unexpected {other:?}"),
        }

        let mut truncated_graph = g.clone();
        truncated_graph.truncated = true;
        assert_eq!(
            diff_derivations(
                "/nix/store/br.drv",
                "/nix/store/cr.drv",
                &truncated_graph,
                "",
                ""
            ),
            unprovable(crate::config_layer::reason::DERIVATION_DIFF_BOUND_EXCEEDED)
        );
        assert_eq!(
            diff_derivations("/nix/store/missing.drv", "/nix/store/cr.drv", &g, "", ""),
            unprovable(crate::config_layer::reason::DERIVATION_UNAVAILABLE)
        );
    }

    #[test]
    fn pairing_keys_distinguish_requested_outputs_sets() {
        let mut base_parent = node("/nix/store/bp.drv", "top", &[]);
        let mut cand_parent = node("/nix/store/cp.drv", "top", &[]);
        // Two same-name inputs: one requested "out", one "dev".
        let mut b_out = node("/nix/store/bout.drv", "multi", &[("v", "a")]);
        let mut b_dev = node("/nix/store/bdev.drv", "multi", &[("v", "a")]);
        b_out.outputs.push(DerivationOutput {
            name: "dev".into(),
            path: "/nix/store/bout-dev".into(),
            hash_algo: String::new(),
            hash: String::new(),
        });
        b_dev.outputs = b_out.outputs.clone();
        let mut c_out = node("/nix/store/cout.drv", "multi", &[("v", "b")]);
        c_out.outputs.push(DerivationOutput {
            name: "dev".into(),
            path: "/nix/store/cout-dev".into(),
            hash_algo: String::new(),
            hash: String::new(),
        });
        let mut c_dev = c_out.clone();
        c_dev.drv_path = "/nix/store/cdev.drv".into();
        c_dev.env.insert("dev-only".into(), "changed".into());
        base_parent.input_drvs.push(DerivationInput {
            drv_path: b_out.drv_path.clone(),
            outputs: vec!["out".into()],
        });
        base_parent.input_drvs.push(DerivationInput {
            drv_path: b_dev.drv_path.clone(),
            outputs: vec!["dev".into()],
        });
        cand_parent.input_drvs.push(DerivationInput {
            drv_path: c_out.drv_path.clone(),
            outputs: vec!["out".into()],
        });
        cand_parent.input_drvs.push(DerivationInput {
            drv_path: c_dev.drv_path.clone(),
            outputs: vec!["dev".into()],
        });
        let g = graph(vec![base_parent, cand_parent, b_out, b_dev, c_out, c_dev]);
        match diff_derivations("/nix/store/bp.drv", "/nix/store/cp.drv", &g, "", "") {
            SystemDerivationDiff::Changed { root_causes, .. } => {
                // The "out" pair differs in env v; the "dev" pair differs in
                // both v and dev-only.
                assert!(!root_causes.is_empty());
                assert!(root_causes
                    .iter()
                    .any(|cause| cause.fields.contains(&"env:dev-only".to_string())));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
