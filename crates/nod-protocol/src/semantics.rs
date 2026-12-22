//! Pure protocol semantics: version/feature negotiation, safe cancellation,
//! in-flight limits and deadlines.

use std::collections::BTreeMap;

use nod_domain::identity::NodeId;
use nod_domain::time::Timestamp;

use crate::codec::{NODE_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
use crate::error::ProtocolFailure;

/// Selects the highest protocol version offered by both sides.
pub fn negotiate_versions(offered: &[u32], supported: &[u32]) -> Result<u32, ProtocolFailure> {
    let supported = if supported.is_empty() {
        SUPPORTED_PROTOCOL_VERSIONS
    } else {
        supported
    };
    let selected = offered
        .iter()
        .filter(|version| supported.contains(version))
        .max()
        .copied();
    selected.ok_or_else(|| {
        let offered = offered
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        ProtocolFailure::UnsupportedVersion(offered.parse::<u32>().unwrap_or(NODE_PROTOCOL_VERSION))
    })
}

/// Negotiates protocol features: intersection of offered and available,
/// requiring every required feature to be offered and available.
pub fn negotiate_features(
    offered: &[String],
    required: &[String],
    available: &[String],
) -> Result<Vec<String>, ProtocolFailure> {
    let available_set: std::collections::BTreeSet<&str> =
        available.iter().map(String::as_str).collect();
    let offered_set: std::collections::BTreeSet<&str> =
        offered.iter().map(String::as_str).collect();
    for feature in required {
        if !offered_set.contains(feature.as_str()) || !available_set.contains(feature.as_str()) {
            return Err(ProtocolFailure::MissingFeature(feature.clone()));
        }
    }
    let mut negotiated: Vec<String> = offered_set
        .into_iter()
        .filter(|feature| available_set.contains(feature))
        .map(str::to_string)
        .collect();
    negotiated.sort();
    Ok(negotiated)
}

/// Checks a deadline against `now`.
pub fn check_deadline(deadline: Timestamp, now: Timestamp) -> Result<(), ProtocolFailure> {
    if now > deadline {
        Err(ProtocolFailure::Timeout)
    } else {
        Ok(())
    }
}

/// Critical sections that must never be interrupted mid-flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CriticalSection {
    /// Activation/switch operation.
    Activate,
    /// Rollback operation.
    Rollback,
    /// Store/artifact import.
    Import,
    /// Artifact verification.
    ArtifactVerify,
    /// Build operation.
    Build,
}

impl CriticalSection {
    /// Stable label for final-state reporting.
    pub fn as_str(self) -> &'static str {
        match self {
            CriticalSection::Activate => "activate",
            CriticalSection::Rollback => "rollback",
            CriticalSection::Import => "import",
            CriticalSection::ArtifactVerify => "artifact_verify",
            CriticalSection::Build => "build",
        }
    }
}

/// Outcome of a cancellation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Cancelled immediately at a safe point.
    CancelledNow,
    /// Cancellation is deferred until the critical section finishes.
    DeferredUntilSafePoint,
    /// Operation already reached a terminal state.
    AlreadyFinished,
}

/// Operation phase for safe cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationPhase {
    /// Accepted, not yet running.
    Accepted,
    /// Running, optionally inside a critical section.
    Running {
        /// Current critical section, when cancellation must wait.
        critical_section: Option<CriticalSection>,
    },
    /// Completed with a final-state description.
    Completed(String),
    /// Failed with a detail.
    Failed(String),
    /// Cancelled at a safe point with a final-state description.
    Cancelled(String),
}

/// Pure safe-cancellation state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationCancellation {
    operation_id: String,
    phase: OperationPhase,
    cancel_requested: bool,
}

impl OperationCancellation {
    /// Creates an accepted operation.
    pub fn new(operation_id: impl Into<String>) -> Self {
        Self {
            operation_id: operation_id.into(),
            phase: OperationPhase::Accepted,
            cancel_requested: false,
        }
    }

    /// Operation id.
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    /// Current phase.
    pub fn phase(&self) -> &OperationPhase {
        &self.phase
    }

    /// Whether cancellation has been requested.
    pub fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    /// Marks the operation as running.
    pub fn begin_running(&mut self) -> Result<(), ProtocolFailure> {
        if self.phase == OperationPhase::Accepted {
            self.phase = OperationPhase::Running {
                critical_section: None,
            };
            Ok(())
        } else {
            Err(ProtocolFailure::InvalidMessage(
                "operation cannot begin running from its current phase".into(),
            ))
        }
    }

    /// Enters a critical section where cancellation must be deferred.
    pub fn enter_critical(&mut self, section: CriticalSection) -> Result<(), ProtocolFailure> {
        if self.cancel_requested {
            return Err(ProtocolFailure::InvalidMessage(
                "cannot enter a critical section after cancellation was requested".into(),
            ));
        }
        match &mut self.phase {
            OperationPhase::Running { critical_section } => {
                if critical_section.is_some() {
                    return Err(ProtocolFailure::InvalidMessage(
                        "nested critical sections are not allowed".into(),
                    ));
                }
                *critical_section = Some(section);
                Ok(())
            }
            _ => Err(ProtocolFailure::InvalidMessage(
                "critical section requires a running operation".into(),
            )),
        }
    }

    /// Leaves the current critical section; a deferred cancellation takes
    /// effect immediately at this safe point.
    pub fn leave_critical(&mut self) -> Result<CancelOutcome, ProtocolFailure> {
        let section = match &mut self.phase {
            OperationPhase::Running { critical_section } => critical_section.take(),
            _ => None,
        };
        let Some(section) = section else {
            return Err(ProtocolFailure::InvalidMessage(
                "operation is not in a critical section".into(),
            ));
        };
        if self.cancel_requested {
            let final_state = format!("cancelled at safe point after {}", section.as_str());
            self.phase = OperationPhase::Cancelled(final_state);
            Ok(CancelOutcome::CancelledNow)
        } else {
            Ok(CancelOutcome::DeferredUntilSafePoint)
        }
    }

    /// Requests cancellation; cancels only when not in a critical section.
    pub fn request_cancel(&mut self) -> CancelOutcome {
        match &mut self.phase {
            OperationPhase::Completed(_)
            | OperationPhase::Failed(_)
            | OperationPhase::Cancelled(_) => CancelOutcome::AlreadyFinished,
            OperationPhase::Accepted => {
                self.phase = OperationPhase::Cancelled("cancelled before start".into());
                CancelOutcome::CancelledNow
            }
            OperationPhase::Running { critical_section } => {
                if critical_section.is_some() {
                    self.cancel_requested = true;
                    CancelOutcome::DeferredUntilSafePoint
                } else {
                    self.phase = OperationPhase::Cancelled("cancelled at safe point".into());
                    CancelOutcome::CancelledNow
                }
            }
        }
    }

    /// Marks the operation completed with a final-state description.
    pub fn complete(&mut self, final_state: impl Into<String>) -> Result<(), ProtocolFailure> {
        if matches!(
            self.phase,
            OperationPhase::Completed(_) | OperationPhase::Failed(_) | OperationPhase::Cancelled(_)
        ) {
            return Err(ProtocolFailure::InvalidMessage(
                "operation already finished".into(),
            ));
        }
        self.phase = OperationPhase::Completed(final_state.into());
        Ok(())
    }

    /// Marks the operation failed with a detail.
    pub fn fail(&mut self, detail: impl Into<String>) -> Result<(), ProtocolFailure> {
        if matches!(
            self.phase,
            OperationPhase::Completed(_) | OperationPhase::Failed(_) | OperationPhase::Cancelled(_)
        ) {
            return Err(ProtocolFailure::InvalidMessage(
                "operation already finished".into(),
            ));
        }
        self.phase = OperationPhase::Failed(detail.into());
        Ok(())
    }

    /// Final state description when terminal.
    pub fn final_state(&self) -> Option<&str> {
        match &self.phase {
            OperationPhase::Completed(state)
            | OperationPhase::Failed(state)
            | OperationPhase::Cancelled(state) => Some(state),
            _ => None,
        }
    }
}

/// Pure in-flight limiter per peer and per capability.
#[derive(Debug, Clone, Default)]
pub struct InFlightLimiter {
    peers: BTreeMap<String, usize>,
    capabilities: BTreeMap<String, usize>,
}

impl InFlightLimiter {
    /// Creates an empty limiter.
    pub fn new() -> Self {
        Self::default()
    }

    fn peer_key(peer: Option<NodeId>) -> String {
        peer.map(|id| id.to_hex()).unwrap_or_else(|| "local".into())
    }

    /// Acquires one slot if both limits allow it.
    pub fn acquire(
        &mut self,
        peer: Option<NodeId>,
        capability: &str,
        max_per_peer: usize,
        max_per_capability: usize,
    ) -> Result<(), ProtocolFailure> {
        let peer_key = Self::peer_key(peer);
        let peer_count = *self.peers.get(&peer_key).unwrap_or(&0);
        if peer_count >= max_per_peer.max(1) {
            return Err(ProtocolFailure::InvalidMessage(
                "max in-flight operations per peer exceeded".into(),
            ));
        }
        let capability_count = *self.capabilities.get(capability).unwrap_or(&0);
        if capability_count >= max_per_capability.max(1) {
            return Err(ProtocolFailure::InvalidMessage(
                "max in-flight operations per capability exceeded".into(),
            ));
        }
        *self.peers.entry(peer_key).or_insert(0) += 1;
        *self.capabilities.entry(capability.to_string()).or_insert(0) += 1;
        Ok(())
    }

    /// Releases one slot.
    pub fn release(&mut self, peer: Option<NodeId>, capability: &str) {
        let peer_key = Self::peer_key(peer);
        if let Some(count) = self.peers.get_mut(&peer_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.peers.remove(&peer_key);
            }
        }
        if let Some(count) = self.capabilities.get_mut(capability) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.capabilities.remove(capability);
            }
        }
    }

    /// Current count for a peer.
    pub fn peer_in_flight(&self, peer: Option<NodeId>) -> usize {
        *self.peers.get(&Self::peer_key(peer)).unwrap_or(&0)
    }

    /// Current count for a capability.
    pub fn capability_in_flight(&self, capability: &str) -> usize {
        *self.capabilities.get(capability).unwrap_or(&0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::time::from_unix_secs;

    #[test]
    fn versions_and_features_negotiate_deterministically() {
        assert_eq!(negotiate_versions(&[1, 2], &[1]).unwrap(), 1);
        assert_eq!(negotiate_versions(&[1, 2], &[1, 2, 3]).unwrap(), 2);
        assert!(negotiate_versions(&[2], &[1]).is_err());
        assert!(negotiate_versions(&[], &[1]).is_err());

        let offered = vec!["b".to_string(), "a".to_string(), "c".to_string()];
        let required = vec!["a".to_string()];
        let available = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            negotiate_features(&offered, &required, &available).unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            negotiate_features(&offered, &["c".into()], &available),
            Err(ProtocolFailure::MissingFeature("c".into()))
        );
    }

    #[test]
    fn cancellation_is_deferred_during_critical_sections() {
        let mut op = OperationCancellation::new("op-1");
        op.begin_running().unwrap();
        op.enter_critical(CriticalSection::Activate).unwrap();
        assert_eq!(op.request_cancel(), CancelOutcome::DeferredUntilSafePoint);
        assert!(op.cancel_requested());
        assert!(matches!(
            op.phase(),
            OperationPhase::Running {
                critical_section: Some(CriticalSection::Activate)
            }
        ));
        assert_eq!(op.leave_critical().unwrap(), CancelOutcome::CancelledNow);
        assert!(matches!(op.phase(), OperationPhase::Cancelled(_)));
        assert_eq!(op.request_cancel(), CancelOutcome::AlreadyFinished);
        assert_eq!(
            op.final_state(),
            Some("cancelled at safe point after activate")
        );
    }

    #[test]
    fn cancellation_outside_critical_section_is_immediate() {
        let mut op = OperationCancellation::new("op-2");
        op.begin_running().unwrap();
        assert_eq!(op.request_cancel(), CancelOutcome::CancelledNow);
        assert_eq!(op.final_state(), Some("cancelled at safe point"));
    }

    #[test]
    fn in_flight_limiter_enforces_peer_and_capability_limits() {
        let peer = nod_domain::identity::NodeKeypair::from_secret_bytes([1; 32]).node_id();
        let mut limiter = InFlightLimiter::new();
        limiter.acquire(Some(peer), "exec.build", 1, 2).unwrap();
        assert!(limiter.acquire(Some(peer), "exec.eval", 1, 2).is_err());
        limiter.acquire(None, "exec.build", 4, 2).unwrap();
        assert!(limiter.acquire(None, "exec.build", 4, 2).is_err());
        limiter.release(Some(peer), "exec.build");
        limiter.release(None, "exec.build");
        assert_eq!(limiter.peer_in_flight(Some(peer)), 0);
        assert_eq!(limiter.capability_in_flight("exec.build"), 0);
    }

    #[test]
    fn deadline_check() {
        let deadline = from_unix_secs(100);
        assert!(check_deadline(deadline, from_unix_secs(100)).is_ok());
        assert_eq!(
            check_deadline(deadline, from_unix_secs(101)),
            Err(ProtocolFailure::Timeout)
        );
    }
}
