//! Enforceable daemon scope ownership (P3).
//!
//! Pure scope comparison helpers shared by daemon startup preflight and the
//! `daemon_ownership` catalog operation. The rules are deliberately
//! conservative: only provably disjoint exact target literals, or explicit
//! tag/role conflicts, rule out overlap.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::control::ScopeSummary;
use crate::host::HostEntity;

/// One host's declared runtime daemon endpoint and optional GitOps scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeclaredDaemon {
    /// Host name in the fleet inventory.
    pub host: String,
    /// Whether the host declares its runtime daemon enabled.
    pub enable: bool,
    /// Socket the declared daemon binds.
    pub socket: String,
    /// Declared GitOps coordinator scope; `None` for runtime-only hosts.
    #[serde(default)]
    pub scope: Option<ScopeSummary>,
}

impl DeclaredDaemon {
    /// Projects a discovered fleet host onto its daemon declaration.
    pub fn from_host(host: &HostEntity) -> Self {
        let daemon = &host.nod_config.daemon;
        let scope = host
            .nod_config
            .node
            .as_ref()
            .and_then(|node| node.gitops.as_ref())
            .and_then(|gitops| gitops.scope_summary());
        Self {
            host: host.name.clone(),
            enable: daemon.enable,
            socket: daemon.socket.clone(),
            scope,
        }
    }
}

/// One possible ownership conflict between daemon declarations or a running
/// daemon's actual scope and a declared daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OwnershipConflict {
    /// Hosts whose scopes may overlap (or the self host and the conflicting
    /// declared host).
    pub hosts: Vec<String>,
    /// Human-readable explanation.
    pub reason: String,
}

/// Whether two scopes are equal, treating target lists as unordered sets.
pub fn scope_equals(left: &ScopeSummary, right: &ScopeSummary) -> bool {
    if left.all != right.all || left.tag != right.tag || left.role != right.role {
        return false;
    }
    let mut left_targets = left.targets.clone();
    let mut right_targets = right.targets.clone();
    left_targets.sort();
    right_targets.sort();
    left_targets == right_targets
}

/// Whether two target patterns may select the same host.
///
/// Exact literals with different names are provably disjoint. Any glob (or an
/// equal literal) conservatively overlaps.
fn target_patterns_overlap(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let left_is_literal = !left.contains(['*', '?']);
    let right_is_literal = !right.contains(['*', '?']);
    !(left_is_literal && right_is_literal)
}

/// Conservative scope-overlap test.
///
/// `all` overlaps anything. Target lists overlap unless every pair is two
/// different exact literals; an empty target list imposes no restriction.
/// Tag and role conflicts rule out overlap only when both sides specify
/// different values.
pub fn scopes_overlap(left: &ScopeSummary, right: &ScopeSummary) -> bool {
    if left.all || right.all {
        return true;
    }
    if !left.targets.is_empty() && !right.targets.is_empty() {
        let targets_overlap = left.targets.iter().any(|left_target| {
            right
                .targets
                .iter()
                .any(|right_target| target_patterns_overlap(left_target, right_target))
        });
        if !targets_overlap {
            return false;
        }
    }
    if let (Some(left_tag), Some(right_tag)) = (&left.tag, &right.tag) {
        if left_tag != right_tag {
            return false;
        }
    }
    if let (Some(left_role), Some(right_role)) = (&left.role, &right.role) {
        if left_role != right_role {
            return false;
        }
    }
    true
}

/// Returns conflicts between `actual_scope` on `self_host` and other declared
/// enabled daemons. The self declaration's equality is checked separately via
/// [`scope_equals`].
pub fn ownership_conflicts(
    declared: &[DeclaredDaemon],
    self_host: &str,
    actual_scope: &ScopeSummary,
) -> Vec<OwnershipConflict> {
    let mut conflicts: Vec<OwnershipConflict> = declared
        .iter()
        .filter(|daemon| daemon.enable && daemon.host != self_host)
        .filter_map(|daemon| daemon.scope.as_ref().map(|scope| (daemon, scope)))
        .filter(|(_, scope)| scopes_overlap(actual_scope, scope))
        .map(|(daemon, _)| OwnershipConflict {
            hosts: vec![self_host.to_string(), daemon.host.clone()],
            reason: format!(
                "GitOps scope on '{}' may overlap declared GitOps scope on '{}'",
                self_host, daemon.host
            ),
        })
        .collect();
    conflicts.sort_by(|left, right| left.hosts.cmp(&right.hosts));
    conflicts
}

/// Returns all pairwise overlap conflicts among declared GitOps scopes.
pub fn declared_conflicts(declared: &[DeclaredDaemon]) -> Vec<OwnershipConflict> {
    let mut gitops: Vec<(&DeclaredDaemon, &ScopeSummary)> = declared
        .iter()
        .filter(|daemon| daemon.enable)
        .filter_map(|daemon| daemon.scope.as_ref().map(|scope| (daemon, scope)))
        .collect();
    gitops.sort_by(|left, right| left.0.host.cmp(&right.0.host));
    let mut conflicts = Vec::new();
    for (index, (left, left_scope)) in gitops.iter().enumerate() {
        for (right, right_scope) in gitops.iter().skip(index + 1) {
            if scopes_overlap(left_scope, right_scope) {
                conflicts.push(OwnershipConflict {
                    hosts: vec![left.host.clone(), right.host.clone()],
                    reason: format!(
                        "declared GitOps scopes on '{}' and '{}' may overlap",
                        left.host, right.host
                    ),
                });
            }
        }
    }
    conflicts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_config::{GitOpsConfig, NodeConfig};

    fn scope(targets: &[&str], all: bool, tag: Option<&str>, role: Option<&str>) -> ScopeSummary {
        ScopeSummary {
            targets: targets.iter().map(|value| value.to_string()).collect(),
            all,
            tag: tag.map(str::to_string),
            role: role.map(str::to_string),
        }
    }

    fn daemon(host: &str, enable: bool, scope: Option<ScopeSummary>) -> DeclaredDaemon {
        DeclaredDaemon {
            host: host.to_string(),
            enable,
            socket: "/run/nod/daemon.sock".to_string(),
            scope,
        }
    }

    #[test]
    fn all_overlaps_any_scope() {
        let all = scope(&[], true, None, None);
        let tagged = scope(&["web-01"], false, Some("prod"), Some("server"));
        assert!(scopes_overlap(&all, &tagged));
        assert!(scopes_overlap(&tagged, &all));
    }

    #[test]
    fn exact_target_literals_are_disjoint_but_globs_overlap_conservatively() {
        let web = scope(&["web-01"], false, None, None);
        let db = scope(&["db-01"], false, None, None);
        let web_glob = scope(&["web-*"], false, None, None);
        let db_glob = scope(&["db-*"], false, None, None);
        let one_char_glob = scope(&["web-0?"], false, None, None);
        assert!(!scopes_overlap(&web, &db));
        assert!(scopes_overlap(&web, &web_glob));
        assert!(scopes_overlap(&web_glob, &db_glob));
        assert!(scopes_overlap(&web, &one_char_glob));
        assert!(scopes_overlap(&scope(&[], false, None, None), &db));
    }

    #[test]
    fn tag_and_role_conflicts_rule_out_overlap_only_when_both_specify_different_values() {
        let prod = scope(&["web-01"], false, Some("prod"), Some("server"));
        let staging = scope(&["web-01"], false, Some("staging"), Some("server"));
        let no_tag = scope(&["web-01"], false, None, Some("server"));
        let db_role = scope(&["web-01"], false, Some("prod"), Some("db"));
        assert!(!scopes_overlap(&prod, &staging));
        assert!(scopes_overlap(&prod, &no_tag));
        assert!(!scopes_overlap(&prod, &db_role));
        assert!(scopes_overlap(
            &scope(&["web-01"], false, Some("prod"), None),
            &scope(&["web-01"], false, Some("prod"), Some("db"))
        ));
        assert!(!scopes_overlap(
            &scope(&[], false, Some("prod"), None),
            &scope(&[], false, Some("staging"), None)
        ));
        assert!(scopes_overlap(
            &scope(&[], false, Some("prod"), None),
            &scope(&[], false, None, None)
        ));
    }

    #[test]
    fn scope_equals_compares_fields_and_treats_target_order_as_unordered() {
        let first = scope(&["web-01", "db-01"], false, Some("prod"), Some("server"));
        let reordered = scope(&["db-01", "web-01"], false, Some("prod"), Some("server"));
        let different = scope(&["web-01"], false, Some("prod"), Some("server"));
        assert!(scope_equals(&first, &reordered));
        assert!(!scope_equals(&first, &different));
        assert!(!scope_equals(
            &first,
            &scope(&["web-01", "db-01"], true, Some("prod"), Some("server"))
        ));
    }

    #[test]
    fn ownership_conflicts_exclude_self_and_runtime_only_hosts() {
        let declared = vec![
            daemon("self", true, Some(scope(&["web-01"], false, None, None))),
            daemon("other", true, Some(scope(&["web-01"], false, None, None))),
            daemon("runtime-only", true, None),
            daemon("disjoint", true, Some(scope(&["db-01"], false, None, None))),
        ];
        let conflicts =
            ownership_conflicts(&declared, "self", &scope(&["web-01"], false, None, None));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].hosts, vec!["self", "other"]);
    }

    #[test]
    fn declared_conflicts_are_pairwise_sorted_and_ignore_runtime_only_hosts() {
        let declared = vec![
            daemon("zeta", true, Some(scope(&["web-*"], false, None, None))),
            daemon("alpha", true, Some(scope(&["web-01"], false, None, None))),
            daemon("runtime", true, None),
            daemon("beta", true, Some(scope(&["db-01"], false, None, None))),
        ];
        let conflicts = declared_conflicts(&declared);
        let pairs: Vec<Vec<String>> = conflicts
            .iter()
            .map(|conflict| conflict.hosts.clone())
            .collect();
        assert_eq!(
            pairs,
            vec![
                vec!["alpha".to_string(), "zeta".to_string()],
                vec!["beta".to_string(), "zeta".to_string()],
            ]
        );
    }

    #[test]
    fn declared_daemon_projects_host_endpoint_and_normalized_node_gitops_scope() {
        let mut host = HostEntity::new("atlas", "10.0.0.8", false);
        host.nod_config.daemon.enable = true;
        host.nod_config.daemon.socket = "/run/nod/atlas.sock".to_string();
        host.nod_config.node = Some(NodeConfig {
            gitops: Some(GitOpsConfig {
                targets: vec!["all".to_string()],
                tag: Some("prod".to_string()),
                role: Some("server".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let declared = DeclaredDaemon::from_host(&host);
        assert_eq!(declared.host, "atlas");
        assert!(declared.enable);
        assert_eq!(declared.socket, "/run/nod/atlas.sock");
        assert_eq!(
            declared.scope,
            Some(scope(&[], true, Some("prod"), Some("server")))
        );
    }

    #[test]
    fn two_federated_controllers_with_disjoint_scopes_have_no_conflicts() {
        let declared = vec![
            daemon(
                "web-controller",
                true,
                Some(scope(&["web-01", "web-02"], false, None, None)),
            ),
            daemon(
                "db-controller",
                true,
                Some(scope(&["db-01"], false, None, None)),
            ),
            daemon("runtime-builder", true, None),
        ];
        assert!(declared_conflicts(&declared).is_empty());
        assert!(ownership_conflicts(
            &declared,
            "web-controller",
            &scope(&["web-01", "web-02"], false, None, None)
        )
        .is_empty());
    }

    #[test]
    fn runtime_only_host_has_no_scope() {
        let mut host = HostEntity::new("builder", "10.0.0.8", false);
        host.nod_config.daemon.enable = true;
        let declared = DeclaredDaemon::from_host(&host);
        assert!(declared.enable);
        assert_eq!(declared.scope, None);
    }
}
