//! Durable device-local rollback state (ADR-098).
//!
//! The pull worker records the running closure before an activation and
//! progresses an in-flight record through durable stages
//! `activating -> observing -> rolling_back -> done`. Outcomes and the bounded
//! failed-closure quarantine live in the same private document. The document
//! is separate from `pull-permits.json` (which stays schema v2).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::errors::NodError;
use crate::health::HealthVerdict;
use crate::node_config::GitOpsPullAction;
use crate::time::Timestamp;

/// Schema version of `<state>/private/pull-local-rollback.json`.
pub const LOCAL_ROLLBACK_STATE_SCHEMA_VERSION: u32 = 1;
/// Maximum retained rollback outcomes.
pub const MAX_LOCAL_ROLLBACK_OUTCOMES: usize = 64;
/// Maximum quarantined failed closures.
pub const MAX_LOCAL_ROLLBACK_QUARANTINE: usize = 16;
/// Stable error code for an invalid local rollback state document.
pub const LOCAL_ROLLBACK_STATE_INVALID_CODE: &str = "gitops.local_rollback_state_invalid";
/// Stable error code when a permit targets a quarantined closure.
pub const PULL_CLOSURE_QUARANTINED_CODE: &str = "gitops.pull_closure_quarantined";
/// Reason code when no closure ran before the failed activation.
pub const REASON_NO_PREVIOUS_CLOSURE: &str = "no_previous_closure";
/// Reason code when the restored system is unhealthy too.
pub const REASON_ROLLBACK_UNHEALTHY: &str = "rollback_unhealthy";

/// Durable stage of one device-local rollback attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocalRollbackStage {
    /// Activation of the new closure is in progress.
    Activating,
    /// The new closure activated; health is being observed.
    Observing,
    /// The captured previous closure is being activated again.
    RollingBack,
    /// The outcome has been recorded.
    Done,
}

impl LocalRollbackStage {
    /// Stable snake_case label.
    pub fn as_str(self) -> &'static str {
        match self {
            LocalRollbackStage::Activating => "activating",
            LocalRollbackStage::Observing => "observing",
            LocalRollbackStage::RollingBack => "rolling_back",
            LocalRollbackStage::Done => "done",
        }
    }
}

/// Result of one device-local rollback attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocalRollbackStatus {
    /// The captured previous closure was restored and judged healthy.
    Succeeded,
    /// Rollback itself failed (activation error or no captured closure).
    Failed,
    /// Rollback was skipped (for example a first boot with no previous closure).
    Skipped,
    /// The restored system is also `Degraded`.
    RollbackUnhealthy,
}

impl LocalRollbackStatus {
    /// Stable snake_case label used in events, metrics and JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            LocalRollbackStatus::Succeeded => "succeeded",
            LocalRollbackStatus::Failed => "failed",
            LocalRollbackStatus::Skipped => "skipped",
            LocalRollbackStatus::RollbackUnhealthy => "rollback_unhealthy",
        }
    }
}

/// Durable record of the rollback attempt in progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalRollbackInFlight {
    /// Permit whose activation is being tracked.
    pub permit_id: String,
    /// Target host binding.
    pub target_host: String,
    /// Activation action (`switch`, `test`, `boot`).
    pub action: GitOpsPullAction,
    /// Closure being activated.
    pub target_closure: String,
    /// Running closure captured before activation, when one existed.
    #[serde(default)]
    pub previous_closure: Option<String>,
    /// Current durable stage.
    pub stage: LocalRollbackStage,
    /// Health verdict observed for the new closure, when known (kept so a
    /// resumed execution reports the original verdict).
    #[serde(default)]
    pub health: Option<HealthVerdict>,
    /// Start time.
    pub started_at: Timestamp,
}

impl LocalRollbackInFlight {
    /// Validates bounded fields.
    pub fn validate(&self) -> Result<(), NodError> {
        validate_text("permit_id", &self.permit_id, 512)?;
        validate_text("target_host", &self.target_host, 512)?;
        validate_text("target_closure", &self.target_closure, 2048)?;
        if let Some(previous) = &self.previous_closure {
            validate_text("previous_closure", previous, 2048)?;
        }
        Ok(())
    }
}

/// Recorded outcome of one local rollback attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalRollbackOutcome {
    /// Permit the attempt belongs to.
    #[serde(default)]
    pub permit_id: String,
    /// Terminal outcome status.
    pub status: LocalRollbackStatus,
    /// Captured previous closure, when one existed.
    #[serde(default)]
    pub previous_closure: Option<String>,
    /// Stable reason code, when not a plain success.
    #[serde(default)]
    pub reason_code: Option<String>,
    /// Safe bounded detail (never container logs or secret material).
    #[serde(default)]
    pub detail: Option<String>,
    /// Completion time.
    pub finished_at: Timestamp,
}

impl LocalRollbackOutcome {
    /// Validates bounded fields.
    pub fn validate(&self) -> Result<(), NodError> {
        validate_text("permit_id", &self.permit_id, 512)?;
        if let Some(previous) = &self.previous_closure {
            validate_text("previous_closure", previous, 2048)?;
        }
        if let Some(reason) = &self.reason_code {
            validate_text("reason_code", reason, 256)?;
        }
        if let Some(detail) = &self.detail {
            validate_text("detail", detail, 4096)?;
        }
        Ok(())
    }
}

/// Summary of local rollback state exposed on pull status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocalRollbackStatusView {
    /// Whether `gitops.pull.local_rollback` is enabled for this target.
    #[serde(default)]
    pub enabled: bool,
    /// Current in-flight record, when an attempt is tracked.
    #[serde(default)]
    pub in_flight: Option<LocalRollbackInFlight>,
    /// Recent bounded outcomes.
    #[serde(default)]
    pub outcomes: Vec<LocalRollbackOutcome>,
    /// Bounded failed-closure quarantine.
    #[serde(default)]
    pub quarantine: Vec<String>,
}

/// Persisted private local rollback state (`pull-local-rollback.json`, v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalRollbackState {
    /// Schema version, always [`LOCAL_ROLLBACK_STATE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Rollback attempt currently tracked, if any.
    #[serde(default)]
    pub in_flight: Option<LocalRollbackInFlight>,
    /// Bounded recent outcomes (oldest first).
    #[serde(default)]
    pub outcomes: Vec<LocalRollbackOutcome>,
    /// Bounded closures quarantined after a failed activation health verdict.
    #[serde(default)]
    pub quarantine: Vec<String>,
}

impl Default for LocalRollbackState {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalRollbackState {
    /// Creates an empty v1 state.
    pub fn new() -> Self {
        Self {
            schema_version: LOCAL_ROLLBACK_STATE_SCHEMA_VERSION,
            in_flight: None,
            outcomes: Vec::new(),
            quarantine: Vec::new(),
        }
    }

    /// Validates schema, bounds and field consistency; malformed state fails
    /// closed.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.schema_version != LOCAL_ROLLBACK_STATE_SCHEMA_VERSION {
            return Err(NodError::gitops(
                LOCAL_ROLLBACK_STATE_INVALID_CODE,
                format!(
                    "unsupported local rollback state schema version {}",
                    self.schema_version
                ),
            ));
        }
        if let Some(in_flight) = &self.in_flight {
            in_flight.validate()?;
        }
        if self.outcomes.len() > MAX_LOCAL_ROLLBACK_OUTCOMES {
            return Err(NodError::gitops(
                LOCAL_ROLLBACK_STATE_INVALID_CODE,
                format!("local rollback outcomes exceed {MAX_LOCAL_ROLLBACK_OUTCOMES} entries"),
            ));
        }
        for outcome in &self.outcomes {
            outcome.validate()?;
        }
        if self.quarantine.len() > MAX_LOCAL_ROLLBACK_QUARANTINE {
            return Err(NodError::gitops(
                LOCAL_ROLLBACK_STATE_INVALID_CODE,
                format!(
                    "local rollback quarantine exceeds {MAX_LOCAL_ROLLBACK_QUARANTINE} entries"
                ),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for closure in &self.quarantine {
            validate_text("quarantine entry", closure, 2048)?;
            if !seen.insert(closure.as_str()) {
                return Err(NodError::gitops(
                    LOCAL_ROLLBACK_STATE_INVALID_CODE,
                    "local rollback quarantine contains a duplicate closure",
                ));
            }
        }
        Ok(())
    }

    /// Whether `closure` is currently quarantined.
    pub fn is_quarantined(&self, closure: &str) -> bool {
        self.quarantine.iter().any(|entry| entry == closure)
    }

    /// Adds `closure` to the bounded quarantine (idempotent, oldest dropped).
    pub fn quarantine_closure(&mut self, closure: &str) {
        if closure.is_empty() || self.is_quarantined(closure) {
            return;
        }
        while self.quarantine.len() >= MAX_LOCAL_ROLLBACK_QUARANTINE {
            self.quarantine.remove(0);
        }
        self.quarantine.push(closure.to_string());
    }

    /// Appends one outcome, keeping the newest bounded history.
    pub fn push_outcome(&mut self, outcome: LocalRollbackOutcome) {
        self.outcomes.push(outcome);
        let excess = self
            .outcomes
            .len()
            .saturating_sub(MAX_LOCAL_ROLLBACK_OUTCOMES);
        if excess > 0 {
            self.outcomes.drain(0..excess);
        }
    }

    /// Most recent outcome for `permit_id`.
    pub fn outcome_for_permit(&self, permit_id: &str) -> Option<&LocalRollbackOutcome> {
        self.outcomes
            .iter()
            .rev()
            .find(|outcome| outcome.permit_id == permit_id)
    }

    /// Builds the status view for pull status.
    pub fn status(&self, enabled: bool) -> LocalRollbackStatusView {
        LocalRollbackStatusView {
            enabled,
            in_flight: self.in_flight.clone(),
            outcomes: self.outcomes.clone(),
            quarantine: self.quarantine.clone(),
        }
    }
}

fn validate_text(field: &str, value: &str, max_len: usize) -> Result<(), NodError> {
    if value.trim().is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
        return Err(NodError::gitops(
            LOCAL_ROLLBACK_STATE_INVALID_CODE,
            format!(
                "local rollback state {field} is empty, too long or contains control characters"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn outcome(permit_id: &str, status: LocalRollbackStatus) -> LocalRollbackOutcome {
        LocalRollbackOutcome {
            permit_id: permit_id.to_string(),
            status,
            previous_closure: None,
            reason_code: None,
            detail: None,
            finished_at: from_unix_secs(100),
        }
    }

    #[test]
    fn state_round_trips_and_validates_schema() {
        let mut state = LocalRollbackState::new();
        state.push_outcome(outcome("p-1", LocalRollbackStatus::Succeeded));
        state.quarantine_closure("/nix/store/bad");
        let json = serde_json::to_string(&state).unwrap();
        let back: LocalRollbackState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
        back.validate().unwrap();

        let wrong = serde_json::from_str::<LocalRollbackState>(
            r#"{"schema_version": 2, "outcomes": [], "quarantine": []}"#,
        )
        .unwrap();
        assert!(wrong.validate().is_err());
        assert!(serde_json::from_str::<LocalRollbackState>(
            r#"{"schema_version": 1, "unknown": true}"#
        )
        .is_err());
    }

    #[test]
    fn quarantine_is_bounded_deduplicated_and_checks_membership() {
        let mut state = LocalRollbackState::new();
        for index in 0..(MAX_LOCAL_ROLLBACK_QUARANTINE + 4) {
            state.quarantine_closure(&format!("/nix/store/bad-{index}"));
        }
        assert_eq!(state.quarantine.len(), MAX_LOCAL_ROLLBACK_QUARANTINE);
        assert!(!state.is_quarantined("/nix/store/bad-0"));
        assert!(state.is_quarantined("/nix/store/bad-4"));
        let before = state.quarantine.clone();
        state.quarantine_closure("/nix/store/bad-4");
        assert_eq!(state.quarantine, before);
        state.validate().unwrap();

        let mut oversized = LocalRollbackState::new();
        oversized.quarantine = (0..=MAX_LOCAL_ROLLBACK_QUARANTINE)
            .map(|index| format!("/nix/store/q-{index}"))
            .collect();
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn outcomes_are_bounded_and_lookup_is_latest() {
        let mut state = LocalRollbackState::new();
        for index in 0..(MAX_LOCAL_ROLLBACK_OUTCOMES + 3) {
            state.push_outcome(outcome(&format!("p-{index}"), LocalRollbackStatus::Skipped));
        }
        assert_eq!(state.outcomes.len(), MAX_LOCAL_ROLLBACK_OUTCOMES);
        assert!(state.outcome_for_permit("p-0").is_none());
        assert!(state.outcome_for_permit("p-66").is_some());
        state.validate().unwrap();
    }
}
