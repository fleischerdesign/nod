//! Domain entities and value objects.
//!
//! `HostEntity` is the long-lived, stateful entity describing a managed node.
//! `NodePeer` and `BuilderHost` are immutable value objects derived from it.
//! Host roles are open metadata labels, never fixed modes or capability
//! grants; capabilities are the single ability model.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::capability::NodeCapabilityId;
use crate::config::{HostAvailability, NodConfig};
use crate::errors::NodError;
use crate::identity::NodeId;

/// Maximum accepted role label length.
pub const MAX_ROLE_LABEL_LEN: usize = 128;

/// Validates one open role label.
///
/// Labels are display/selection metadata only: they must be trimmed,
/// non-empty, bounded and free of control characters, with no fixed value
/// list. Case is preserved for display; matching is case-insensitive.
pub fn validate_role_label(label: &str) -> Result<(), NodError> {
    if label.is_empty() {
        return Err(NodError::config("role label must not be empty"));
    }
    if label.trim() != label {
        return Err(NodError::config(format!(
            "role label `{label}` must not have leading or trailing whitespace"
        )));
    }
    if label.len() > MAX_ROLE_LABEL_LEN {
        return Err(NodError::config(format!(
            "role label `{label}` exceeds {MAX_ROLE_LABEL_LEN} characters"
        )));
    }
    if label.chars().any(char::is_control) {
        return Err(NodError::config(format!(
            "role label `{label}` must not contain control characters"
        )));
    }
    Ok(())
}

/// Validates a list of role labels and deduplicates exact duplicates while
/// preserving order and display spelling.
pub fn validate_role_labels(labels: &[String]) -> Result<Vec<String>, NodError> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(labels.len());
    for label in labels {
        validate_role_label(label)?;
        if seen.insert(label.clone()) {
            out.push(label.clone());
        }
    }
    Ok(out)
}

/// A managed node in the fleet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostEntity {
    pub name: String,
    /// Logical target endpoint (Iroh ticket, configured node address or local label).
    #[serde(default)]
    pub peer_endpoint: String,
    /// Pinned node identity of the target runtime, when known.
    #[serde(default)]
    pub node_id: Option<NodeId>,
    /// Capabilities the fleet expects this node to advertise.
    #[serde(default)]
    pub expected_capabilities: Vec<NodeCapabilityId>,
    /// Open role labels (metadata/selectors only; never capabilities).
    #[serde(default)]
    pub roles: Vec<String>,
    pub is_self: bool,
    pub active_closure: Option<PathBuf>,
    /// The flake attribute this target's closure is built from, or `None` when the
    /// target declares none at all - an inventory-only target such as a relay:
    /// nod tracks its reachability and nothing else.
    #[serde(default)]
    pub closure_attr: Option<String>,
    /// Operator-assignable tags for fleet filtering (`--tag`).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Full `config.nod` surface deserialized from the flake (tier 3) and the
    /// `.nod.toml` overrides: build / rollout / health / hooks.
    #[serde(default)]
    pub nod_config: NodConfig,
}

impl HostEntity {
    /// Constructs a host with no roles, no tags and no active closure.
    pub fn new(name: impl Into<String>, peer_endpoint: impl Into<String>, is_self: bool) -> Self {
        let name = name.into();
        Self {
            name: name.clone(),
            peer_endpoint: peer_endpoint.into(),
            node_id: None,
            expected_capabilities: Vec::new(),
            roles: Vec::new(),
            is_self,
            active_closure: None,
            closure_attr: Some(format!(
                "#nixosConfigurations.{name}.config.system.build.toplevel"
            )),
            tags: Vec::new(),
            nod_config: NodConfig::default(),
        }
    }

    /// Returns `true` when the host carries `tag` in its tag set.
    pub fn has_tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t == tag)
    }

    /// Returns `true` when any host role matches `role` case-insensitively.
    pub fn matches_role(&self, role: &str) -> bool {
        self.roles
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(role))
    }

    /// Returns `true` when the host carries any listed role (case-insensitive).
    pub fn matches_any_role(&self, roles: &[String]) -> bool {
        roles.iter().any(|wanted| self.matches_role(wanted))
    }

    /// Human-readable role list for status, info and tables.
    pub fn roles_display(&self) -> String {
        if self.roles.is_empty() {
            "-".to_string()
        } else {
            self.roles.join(", ")
        }
    }

    /// Validates all open role labels.
    pub fn validate_roles(&self) -> Result<(), NodError> {
        validate_role_labels(&self.roles)?;
        Ok(())
    }

    /// Fleet verification availability declared by this host profile.
    pub fn availability(&self) -> HostAvailability {
        self.nod_config.availability
    }

    /// True when this target declares something to build, compare and activate.
    pub fn has_closure(&self) -> bool {
        self.closure_attr.is_some()
    }

    /// Returns `true` when the host is the machine nod runs on.
    pub fn is_self(&self) -> bool {
        self.is_self
    }

    /// The node peer descriptor used by the capability router.
    pub fn peer(&self) -> NodePeer {
        NodePeer {
            host: self.name.clone(),
            node_id: self.node_id,
            endpoint: (!self.peer_endpoint.is_empty()).then(|| self.peer_endpoint.clone()),
            expected_capabilities: self.expected_capabilities.clone(),
        }
    }

    /// Whether the fleet expects this host to offer `capability`.
    pub fn expects_capability(&self, capability: &NodeCapabilityId) -> bool {
        self.expected_capabilities.contains(capability)
    }
}

/// A node peer referenced by the capability router.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePeer {
    /// Fleet host name.
    pub host: String,
    /// Pinned node identity, when configured.
    #[serde(default)]
    pub node_id: Option<NodeId>,
    /// Explicit Iroh endpoint ticket / node address.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Capabilities expected from the peer by inventory.
    #[serde(default)]
    pub expected_capabilities: Vec<NodeCapabilityId>,
}

/// A builder node: the node whose `exec.build` capability compiles a closure
/// for another host. There is no remote shell transport in the builder value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderHost {
    /// Builder host name in the fleet.
    pub name: String,
    /// Pinned node identity, when known.
    #[serde(default)]
    pub node_id: Option<NodeId>,
    /// Explicit node endpoint/ticket, when known.
    #[serde(default)]
    pub peer_endpoint: Option<String>,
}

impl BuilderHost {
    /// Derives a builder value from a discovered host.
    pub fn from_host(host: &HostEntity) -> Self {
        Self {
            name: host.name.clone(),
            node_id: host.node_id,
            peer_endpoint: (!host.peer_endpoint.is_empty()).then(|| host.peer_endpoint.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_roles_accept_arbitrary_labels_and_multiple_roles() {
        let mut host = HostEntity::new("atlas", "nod-iroh:v1:ticket", false);
        host.roles = vec![
            "k3s-control-plane".to_string(),
            "gpu-builder".to_string(),
            "cache".to_string(),
        ];
        host.validate_roles().unwrap();
        assert!(host.matches_role("GPU-BUILDER"));
        assert!(host.matches_any_role(&["bastion".to_string(), "cache".to_string()]));
        assert!(!host.matches_role("server"));
        assert_eq!(
            host.roles_display(),
            "k3s-control-plane, gpu-builder, cache"
        );
    }

    #[test]
    fn role_labels_are_validated_without_a_closed_list() {
        assert!(validate_role_label("custom-team/role").is_ok());
        assert!(validate_role_label("").is_err());
        assert!(validate_role_label(" server").is_err());
        assert!(validate_role_label("server ").is_err());
        assert!(validate_role_label(&"x".repeat(MAX_ROLE_LABEL_LEN + 1)).is_err());
        assert!(validate_role_label("bad\nrole").is_err());
        assert!(validate_role_label("role with spaces").is_ok());
        let deduped = validate_role_labels(&[
            "cache".to_string(),
            "cache".to_string(),
            "gpu-builder".to_string(),
        ])
        .unwrap();
        assert_eq!(deduped, vec!["cache", "gpu-builder"]);
    }

    #[test]
    fn role_list_round_trips_through_serialization() {
        let mut host = HostEntity::new("edge", "10.0.0.2", false);
        host.roles = vec!["bastion".to_string(), "custom-role".to_string()];
        let json = serde_json::to_string(&host).unwrap();
        let back: HostEntity = serde_json::from_str(&json).unwrap();
        assert_eq!(back.roles, host.roles);
    }

    #[test]
    fn node_peer_carries_identity_endpoint_and_expected_capabilities() {
        let mut host = HostEntity::new("atlas", "nod-iroh:v1:abc", false);
        host.node_id = Some(
            NodeId::parse_hex("8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c")
                .unwrap(),
        );
        host.expected_capabilities = vec![
            NodeCapabilityId::parse("exec.build").unwrap(),
            NodeCapabilityId::parse("exec.activate").unwrap(),
        ];
        let peer = host.peer();
        assert_eq!(peer.host, "atlas");
        assert_eq!(peer.node_id, host.node_id);
        assert_eq!(peer.endpoint.as_deref(), Some("nod-iroh:v1:abc"));
        assert_eq!(peer.expected_capabilities.len(), 2);
        assert!(host.expects_capability(&NodeCapabilityId::parse("exec.build").unwrap()));
        assert!(!host.expects_capability(&NodeCapabilityId::parse("exec.rollback").unwrap()));
    }

    #[test]
    fn builder_host_round_trips_without_transport_credentials() {
        let builder = BuilderHost {
            name: "buildy".to_string(),
            node_id: Some(
                NodeId::parse_hex(
                    "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
                )
                .unwrap(),
            ),
            peer_endpoint: Some("nod-iroh:v1:ticket".to_string()),
        };
        let json = serde_json::to_string(&builder).unwrap();
        let back: BuilderHost = serde_json::from_str(&json).unwrap();
        assert_eq!(builder, back);
    }

    #[test]
    fn availability_defaults_to_always_on_and_serializes_kebab_case() {
        let host = HostEntity::new("atlas", "10.0.0.1", false);
        assert_eq!(host.availability(), HostAvailability::AlwaysOn);
        assert_eq!(
            serde_json::to_string(&HostAvailability::Intermittent).unwrap(),
            "\"intermittent\""
        );
        assert_eq!(
            serde_json::to_string(&HostAvailability::AlwaysOn).unwrap(),
            "\"always-on\""
        );
        let parsed: HostAvailability = serde_json::from_str("\"always-on\"").unwrap();
        assert_eq!(parsed, HostAvailability::AlwaysOn);
    }
}
