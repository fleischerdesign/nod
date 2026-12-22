//! Deployment lifecycle values shared by the state machine, events and
//! machine-facing operation outputs.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::health::HealthVerdict;

/// The lifecycle stages a host may occupy during deployment (ADR-003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentState {
    /// Constructed but not yet started.
    Prepared,
    /// Host discovery / closure resolution.
    Evaluating,
    /// Building the toplevel closure.
    Building,
    /// Copying the closure into the (remote) store.
    Transferring,
    /// Activating `switch-to-configuration`.
    Switching,
    /// Post-activation health / closure probing.
    Verifying,
    /// Successful activation and verification.
    Completed,
    /// A stage failed; rollback recovery is underway.
    RollbackTriggered,
    /// Rollback completed; the host is on its previous known-good state.
    RolledBack,
    /// An irreversible failure (including failed rollback).
    Failed,
}

impl DeploymentState {
    /// Stable lower-case label used by observability and persistence.
    pub fn to_str(&self) -> String {
        match self {
            DeploymentState::Prepared => String::from("prepared"),
            DeploymentState::Evaluating => String::from("evaluating"),
            DeploymentState::Building => String::from("building"),
            DeploymentState::Transferring => String::from("transferring"),
            DeploymentState::Switching => String::from("switching"),
            DeploymentState::Verifying => String::from("verifying"),
            DeploymentState::Completed => String::from("completed"),
            DeploymentState::RollbackTriggered => String::from("rollback-triggered"),
            DeploymentState::RolledBack => String::from("rolled-back"),
            DeploymentState::Failed => String::from("failed"),
        }
    }
}

/// One host's result in a deployment operation output and event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostOutcomeDto {
    /// Host name.
    pub host: String,
    /// Terminal lifecycle state reached.
    pub state: DeploymentState,
    /// Whether the host reached a good terminal state.
    pub ok: bool,
    /// Whether the host was recovered through a rollback.
    pub rolled_back: bool,
    /// Build or activation diagnostics, when any.
    #[serde(default)]
    pub failure: Option<String>,
    /// `Some(true)` healthy, `Some(false)` degraded, `None` not verified.
    #[serde(default)]
    pub health_verified: Option<bool>,
    /// The deployment's health verdict, when verification ran.
    #[serde(default)]
    pub health_verdict: Option<HealthVerdict>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_state_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&DeploymentState::RollbackTriggered).unwrap(),
            "\"rollback_triggered\""
        );
        assert_eq!(
            serde_json::to_string(&DeploymentState::RolledBack).unwrap(),
            "\"rolled_back\""
        );
        assert_eq!(DeploymentState::RolledBack.to_str(), "rolled-back");
    }
}
