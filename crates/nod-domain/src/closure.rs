//! Closure resolution and realization value objects (ADR-071).
//!
//! A *declared* closure is what the flake says a target's toplevel is, as
//! evaluated without building anything. A *realized* closure is a store path
//! that is present locally. Keeping the two types distinct is what stops a
//! caller from handing an unevaluated or missing path to a deployer.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::errors::NodError;
use crate::host::{BuilderHost, HostEntity};

/// One target whose closure is resolved or realized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureRequest {
    /// Target name, used to pair a batch result with its request.
    pub target: String,
    /// The flake attribute that declares the closure, when it declares one.
    #[serde(default)]
    pub closure_attr: Option<String>,
    /// An already-evaluated closure, when the caller has one. Reusing it
    /// avoids a second evaluation between inspection and deployment.
    #[serde(default)]
    pub declared: Option<DeclaredClosure>,
}

impl ClosureRequest {
    /// Builds a request for a target and its closure attribute.
    pub fn new(target: impl Into<String>, closure_attr: Option<String>) -> Self {
        Self {
            target: target.into(),
            closure_attr,
            declared: None,
        }
    }

    /// Builds a request that already carries an evaluated closure.
    pub fn with_declared(
        target: impl Into<String>,
        closure_attr: Option<String>,
        declared: DeclaredClosure,
    ) -> Self {
        Self {
            target: target.into(),
            closure_attr,
            declared: Some(declared),
        }
    }

    /// Builds a request from a discovered host and an optional evaluation.
    pub fn for_host(host: &HostEntity, declared: Option<DeclaredClosure>) -> Self {
        Self {
            target: host.name.clone(),
            closure_attr: host.closure_attr.clone(),
            declared,
        }
    }
}

/// A closure the flake declares: evaluated, not necessarily built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredClosure {
    /// Target the closure belongs to.
    pub target: String,
    /// The derivation that realizes the closure.
    pub drv_path: PathBuf,
    /// The output path the derivation declares.
    pub out_path: PathBuf,
}

/// Artifact metadata returned by a remote builder for a realized closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactTransfer {
    /// Signed manifest hash (`hex`/`sha256:...`).
    pub manifest_hash: String,
    /// Iroh source ticket exposing the artifact, when available.
    #[serde(default)]
    pub source_ticket: Option<String>,
    /// Builder node id that signed/served the artifact, when known.
    #[serde(default)]
    pub serving_node_id: Option<String>,
    /// Artifact id, when reported.
    #[serde(default)]
    pub artifact_id: Option<String>,
}

/// Provenance of a realized closure (which builder produced it and how the
/// artifact can be fetched).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosureProvenance {
    /// Builder host name.
    pub builder: String,
    /// Builder node id, when known.
    #[serde(default)]
    pub builder_node_id: Option<String>,
    /// Builder artifact metadata when the closure was exported for transfer.
    #[serde(default)]
    pub artifact: Option<ArtifactTransfer>,
}

/// A closure present in the local store.
///
/// This is the only closure value a deployer may receive: a declared path may
/// not exist yet, and a deployment that copies or activates it would fail late
/// or, worse, compare against something that was never built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealizedClosure {
    /// Target the closure belongs to.
    pub target: String,
    /// The realized store path.
    pub path: PathBuf,
    /// Builder provenance when realized remotely, when known.
    #[serde(default)]
    pub provenance: Option<ClosureProvenance>,
}

impl RealizedClosure {
    /// Builds a realized closure with no builder provenance (local/old paths).
    pub fn local(target: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            target: target.into(),
            path: path.into(),
            provenance: None,
        }
    }
}

/// The outcome of one target within a batch operation.
///
/// The enclosing result only reports failures that belong to no single target
/// (a missing flake, an unlaunchable Nix); everything else is carried here, in
/// request order, so one bad host never hides the answer for the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetResult<T> {
    /// Target the result belongs to.
    pub target: String,
    /// The target's outcome.
    pub result: Result<T, NodError>,
}

/// Where a target's closure is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildPlacement {
    /// Build in the local store.
    Local,
    /// Build on a configured fleet host through Nix's builder transport.
    Remote(BuilderHost),
    /// The configured builder could not be resolved; only this target fails.
    Failed(NodError),
}

impl BuildPlacement {
    /// The remote builder, when the placement is remote.
    pub fn builder(&self) -> Option<&BuilderHost> {
        match self {
            BuildPlacement::Remote(builder) => Some(builder),
            _ => None,
        }
    }

    /// The placement failure, when the builder could not be resolved.
    pub fn failure(&self) -> Option<&NodError> {
        match self {
            BuildPlacement::Failed(error) => Some(error),
            _ => None,
        }
    }
}

/// What inspection observed about a host's declared closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declared {
    /// Not observed: the host is unreachable or declares no closure.
    Unknown,
    /// Evaluated but not built.
    Closure(DeclaredClosure),
    /// The declaration could not be evaluated.
    Failed(NodError),
}

impl Declared {
    /// The evaluated closure, when there is one.
    pub fn closure(&self) -> Option<&DeclaredClosure> {
        match self {
            Declared::Closure(closure) => Some(closure),
            _ => None,
        }
    }

    /// The evaluation failure, when there is one.
    pub fn failure(&self) -> Option<&NodError> {
        match self {
            Declared::Failed(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closure_requests_round_trip_for_capability_batches() {
        let declared = DeclaredClosure {
            target: "atlas".to_string(),
            drv_path: PathBuf::from("/nix/store/atlas.drv"),
            out_path: PathBuf::from("/nix/store/atlas-system"),
        };
        let request =
            ClosureRequest::with_declared("atlas", Some("#atlas".into()), declared.clone());
        let encoded = serde_json::to_value(&request).unwrap();
        let decoded: ClosureRequest = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, request);
        assert_eq!(decoded.declared, Some(declared));
    }

    #[test]
    fn a_request_can_carry_an_existing_evaluation() {
        let declared = DeclaredClosure {
            target: "atlas".to_string(),
            drv_path: PathBuf::from("/nix/store/atlas.drv"),
            out_path: PathBuf::from("/nix/store/atlas-system"),
        };
        let request = ClosureRequest::with_declared("atlas", None, declared.clone());
        assert_eq!(request.declared, Some(declared));
    }

    #[test]
    fn declared_helpers_expose_only_matching_variants() {
        let closure = DeclaredClosure {
            target: "atlas".to_string(),
            drv_path: PathBuf::from("/nix/store/atlas.drv"),
            out_path: PathBuf::from("/nix/store/atlas-system"),
        };
        let declared = Declared::Closure(closure.clone());
        assert_eq!(declared.closure(), Some(&closure));
        assert!(declared.failure().is_none());

        let failed = Declared::Failed(NodError::evaluation("boom"));
        assert!(failed.closure().is_none());
        assert!(failed.failure().is_some());

        assert!(Declared::Unknown.closure().is_none());
    }

    #[test]
    fn placement_exposes_builder_and_failure() {
        let builder = BuilderHost {
            name: "buildy".to_string(),
            node_id: None,
            peer_endpoint: Some("nod-iroh:v1:ticket".to_string()),
        };
        let remote = BuildPlacement::Remote(builder.clone());
        assert_eq!(remote.builder(), Some(&builder));
        assert!(remote.failure().is_none());

        let failed = BuildPlacement::Failed(NodError::config("unknown builder"));
        assert!(failed.builder().is_none());
        assert!(failed.failure().is_some());
        assert!(BuildPlacement::Local.builder().is_none());
    }
}
