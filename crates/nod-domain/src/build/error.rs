//! Strongly typed distributed-build errors and stable machine codes.
//!
//! Every variant maps to one stable `build.*` code from the distributed build
//! brief. Codes are serialized in results/campaign state and mapped to the
//! existing CLI exit-code table (`contract::ApiError`).

use thiserror::Error;

/// Typed build-graph, scheduling, verification and campaign failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BuildError {
    /// Adapter, action schema or runtime shape is unsupported.
    #[error("build adapter unsupported: {0}")]
    AdapterUnsupported(String),
    /// The graph or action envelope is malformed, cyclic or corrupt.
    #[error("build graph invalid: {0}")]
    GraphInvalid(String),
    /// The adapter reported that the graph must use the single-builder path.
    #[error("build graph is not distributable: {0}")]
    NotDistributable(String),
    /// The requested verification mode is unsupported for the graph/step.
    #[error("build verification unsupported: {0}")]
    VerificationUnsupported(String),
    /// A required platform feature is unsupported or unavailable.
    #[error("build feature unsupported: {0}")]
    FeatureUnsupported(String),
    /// No eligible builder candidate exists for the graph.
    #[error("no eligible builder: {0}")]
    NoEligibleBuilder(String),
    /// The presented plan hash does not match the current plan.
    #[error("build plan mismatch: {0}")]
    PlanMismatch(String),
    /// A required input is not present or cannot be materialized.
    #[error("build input unavailable: {0}")]
    InputUnavailable(String),
    /// An input failed trust/signature verification.
    #[error("build input untrusted: {0}")]
    InputUntrusted(String),
    /// Produced outputs do not match the declared outputs/identities.
    #[error("build output mismatch: {0}")]
    OutputMismatch(String),
    /// Two attempts/leases conflict over the same output.
    #[error("build output conflict: {0}")]
    OutputConflict(String),
    /// An output artifact failed content/closing verification.
    #[error("build output corrupt: {0}")]
    OutputCorrupt(String),
    /// Output verification (including rebuild comparison) failed.
    #[error("build verification failed: {0}")]
    VerificationFailed(String),
    /// The local build command failed (non-zero exit/execution error).
    #[error("build execution failed: {0}")]
    ExecutionFailed(String),
    /// The local store/filesystem has insufficient free space.
    #[error("build disk full: {0}")]
    DiskFull(String),
    /// A lease expired before the step completed.
    #[error("build lease expired: {0}")]
    LeaseExpired(String),
    /// A lease is malformed, already used or conflicts with active state.
    #[error("build lease conflict: {0}")]
    LeaseConflict(String),
    /// A result/ack carries a stale fencing token or authority epoch.
    #[error("build stale fencing token: {0}")]
    StaleFencing(String),
    /// Builder slots are exhausted.
    #[error("build builder slots exhausted: {0}")]
    SlotExhausted(String),
    /// A coordinator or campaign quota is exhausted.
    #[error("build quota exceeded: {0}")]
    QuotaExceeded(String),
    /// The step or campaign was cancelled.
    #[error("build cancelled: {0}")]
    Cancelled(String),
    /// The step or operation exceeded its timeout.
    #[error("build timed out: {0}")]
    Timeout(String),
    /// The builder node is not trusted under the active policy.
    #[error("build builder untrusted: {0}")]
    BuilderUntrusted(String),
    /// The builder node is offline or unreachable.
    #[error("build builder offline: {0}")]
    BuilderOffline(String),
    /// Campaign/step state is inconsistent or corrupt.
    #[error("build state inconsistent: {0}")]
    StateInconsistent(String),
    /// Resume was attempted against a changed plan/source/state.
    #[error("build resume mismatch: {0}")]
    ResumeMismatch(String),
    /// The coordinator authority was lost or superseded.
    #[error("build authority lost: {0}")]
    AuthorityLost(String),
    /// Policy denied the build action or plan.
    #[error("build policy denied: {0}")]
    PolicyDenied(String),
    /// Policy requires an approval bound to the plan hash.
    #[error("build approval required: {0}")]
    ApprovalRequired(String),
}

impl BuildError {
    /// Stable machine code for this failure class.
    pub fn code(&self) -> &'static str {
        match self {
            BuildError::AdapterUnsupported(_) => "build.adapter_unsupported",
            BuildError::GraphInvalid(_) => "build.graph_invalid",
            BuildError::NotDistributable(_) => "build.not_distributable",
            BuildError::VerificationUnsupported(_) => "build.verification_unsupported",
            BuildError::FeatureUnsupported(_) => "build.feature_unsupported",
            BuildError::NoEligibleBuilder(_) => "build.no_eligible_builder",
            BuildError::PlanMismatch(_) => "build.plan_mismatch",
            BuildError::InputUnavailable(_) => "build.input_unavailable",
            BuildError::InputUntrusted(_) => "build.input_untrusted",
            BuildError::OutputMismatch(_) => "build.output_mismatch",
            BuildError::OutputConflict(_) => "build.output_conflict",
            BuildError::OutputCorrupt(_) => "build.output_corrupt",
            BuildError::VerificationFailed(_) => "build.verification_failed",
            BuildError::ExecutionFailed(_) => "build.execution_failed",
            BuildError::DiskFull(_) => "build.disk_full",
            BuildError::LeaseExpired(_) => "build.lease_expired",
            BuildError::LeaseConflict(_) => "build.lease_conflict",
            BuildError::StaleFencing(_) => "build.stale_fencing",
            BuildError::SlotExhausted(_) => "build.slot_exhausted",
            BuildError::QuotaExceeded(_) => "build.quota_exceeded",
            BuildError::Cancelled(_) => "build.cancelled",
            BuildError::Timeout(_) => "build.timeout",
            BuildError::BuilderUntrusted(_) => "build.builder_untrusted",
            BuildError::BuilderOffline(_) => "build.builder_offline",
            BuildError::StateInconsistent(_) => "build.state_inconsistent",
            BuildError::ResumeMismatch(_) => "build.resume_mismatch",
            BuildError::AuthorityLost(_) => "build.authority_lost",
            BuildError::PolicyDenied(_) => "build.policy_denied",
            BuildError::ApprovalRequired(_) => "build.approval_required",
        }
    }

    /// Human-readable detail text.
    pub fn detail(&self) -> &str {
        match self {
            BuildError::AdapterUnsupported(detail)
            | BuildError::GraphInvalid(detail)
            | BuildError::NotDistributable(detail)
            | BuildError::VerificationUnsupported(detail)
            | BuildError::FeatureUnsupported(detail)
            | BuildError::NoEligibleBuilder(detail)
            | BuildError::PlanMismatch(detail)
            | BuildError::InputUnavailable(detail)
            | BuildError::InputUntrusted(detail)
            | BuildError::OutputMismatch(detail)
            | BuildError::OutputConflict(detail)
            | BuildError::OutputCorrupt(detail)
            | BuildError::VerificationFailed(detail)
            | BuildError::ExecutionFailed(detail)
            | BuildError::DiskFull(detail)
            | BuildError::LeaseExpired(detail)
            | BuildError::LeaseConflict(detail)
            | BuildError::StaleFencing(detail)
            | BuildError::SlotExhausted(detail)
            | BuildError::QuotaExceeded(detail)
            | BuildError::Cancelled(detail)
            | BuildError::Timeout(detail)
            | BuildError::BuilderUntrusted(detail)
            | BuildError::BuilderOffline(detail)
            | BuildError::StateInconsistent(detail)
            | BuildError::ResumeMismatch(detail)
            | BuildError::AuthorityLost(detail)
            | BuildError::PolicyDenied(detail)
            | BuildError::ApprovalRequired(detail) => detail,
        }
    }

    /// Reconstructs a typed error from a stable machine code.
    ///
    /// Returns `None` for unknown codes so callers never silently downgrade a
    /// remote/machine result into the wrong failure class.
    pub fn from_code(code: &str, detail: impl Into<String>) -> Option<Self> {
        let detail = detail.into();
        let error = match code {
            "build.adapter_unsupported" => BuildError::AdapterUnsupported(detail),
            "build.graph_invalid" => BuildError::GraphInvalid(detail),
            "build.not_distributable" => BuildError::NotDistributable(detail),
            "build.verification_unsupported" => BuildError::VerificationUnsupported(detail),
            "build.feature_unsupported" => BuildError::FeatureUnsupported(detail),
            "build.no_eligible_builder" => BuildError::NoEligibleBuilder(detail),
            "build.plan_mismatch" => BuildError::PlanMismatch(detail),
            "build.input_unavailable" => BuildError::InputUnavailable(detail),
            "build.input_untrusted" => BuildError::InputUntrusted(detail),
            "build.output_mismatch" => BuildError::OutputMismatch(detail),
            "build.output_conflict" => BuildError::OutputConflict(detail),
            "build.output_corrupt" => BuildError::OutputCorrupt(detail),
            "build.verification_failed" => BuildError::VerificationFailed(detail),
            "build.execution_failed" => BuildError::ExecutionFailed(detail),
            "build.disk_full" => BuildError::DiskFull(detail),
            "build.lease_expired" => BuildError::LeaseExpired(detail),
            "build.lease_conflict" => BuildError::LeaseConflict(detail),
            "build.stale_fencing" => BuildError::StaleFencing(detail),
            "build.slot_exhausted" => BuildError::SlotExhausted(detail),
            "build.quota_exceeded" => BuildError::QuotaExceeded(detail),
            "build.cancelled" => BuildError::Cancelled(detail),
            "build.timeout" => BuildError::Timeout(detail),
            "build.builder_untrusted" => BuildError::BuilderUntrusted(detail),
            "build.builder_offline" => BuildError::BuilderOffline(detail),
            "build.state_inconsistent" => BuildError::StateInconsistent(detail),
            "build.resume_mismatch" => BuildError::ResumeMismatch(detail),
            "build.authority_lost" => BuildError::AuthorityLost(detail),
            "build.policy_denied" => BuildError::PolicyDenied(detail),
            "build.approval_required" => BuildError::ApprovalRequired(detail),
            _ => return None,
        };
        Some(error)
    }

    /// Whether a schedule retry may succeed for this failure class.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            BuildError::BuilderOffline(_)
                | BuildError::LeaseExpired(_)
                | BuildError::Timeout(_)
                | BuildError::SlotExhausted(_)
                | BuildError::QuotaExceeded(_)
                | BuildError::DiskFull(_)
                | BuildError::InputUnavailable(_)
                | BuildError::ExecutionFailed(_)
        )
    }

    /// Whether `auto` mode may deterministically fall back to the
    /// single-builder closure path for this failure before any build starts.
    pub fn allows_auto_fallback(&self) -> bool {
        matches!(
            self,
            BuildError::AdapterUnsupported(_)
                | BuildError::NotDistributable(_)
                | BuildError::VerificationUnsupported(_)
                | BuildError::FeatureUnsupported(_)
                | BuildError::NoEligibleBuilder(_)
        )
    }
}

impl From<BuildError> for crate::errors::NodError {
    fn from(error: BuildError) -> Self {
        crate::errors::NodError::Build(error)
    }
}

/// Serializable stable failure code/detail pair carried in results and state.
#[derive(
    Debug, Clone, PartialEq, Eq, schemars::JsonSchema, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct BuildFailure {
    /// Stable machine code (`build.*`).
    pub code: String,
    /// Human-readable detail (never carries secrets).
    pub detail: String,
}

impl BuildFailure {
    /// Captures a typed build error in serializable form.
    pub fn from_error(error: &BuildError) -> Self {
        Self {
            code: error.code().to_string(),
            detail: error.detail().to_string(),
        }
    }

    /// Validates the code/detail pair.
    pub fn validate(&self) -> Result<(), BuildError> {
        if !self.code.starts_with("build.") || self.code.len() > 128 {
            return Err(BuildError::StateInconsistent(format!(
                "failure code `{}` is not a build.* code",
                self.code
            )));
        }
        if self
            .code
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(BuildError::StateInconsistent(
                "failure code must not contain whitespace or control characters".into(),
            ));
        }
        if self.detail.len() > 4096 || self.detail.chars().any(char::is_control) {
            return Err(BuildError::StateInconsistent(
                "failure detail exceeds 4096 characters or contains control characters".into(),
            ));
        }
        Ok(())
    }

    /// Reconstructs a typed error, rejecting unknown codes.
    pub fn to_error(&self) -> Result<BuildError, BuildError> {
        self.validate()?;
        BuildError::from_code(&self.code, self.detail.clone()).ok_or_else(|| {
            BuildError::StateInconsistent(format!("unknown build failure code `{}`", self.code))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_has_a_unique_stable_code_and_round_trips() {
        let errors = vec![
            BuildError::AdapterUnsupported("x".into()),
            BuildError::GraphInvalid("x".into()),
            BuildError::NotDistributable("x".into()),
            BuildError::VerificationUnsupported("x".into()),
            BuildError::FeatureUnsupported("x".into()),
            BuildError::NoEligibleBuilder("x".into()),
            BuildError::PlanMismatch("x".into()),
            BuildError::InputUnavailable("x".into()),
            BuildError::InputUntrusted("x".into()),
            BuildError::OutputMismatch("x".into()),
            BuildError::OutputConflict("x".into()),
            BuildError::OutputCorrupt("x".into()),
            BuildError::VerificationFailed("x".into()),
            BuildError::ExecutionFailed("x".into()),
            BuildError::DiskFull("x".into()),
            BuildError::LeaseExpired("x".into()),
            BuildError::LeaseConflict("x".into()),
            BuildError::StaleFencing("x".into()),
            BuildError::SlotExhausted("x".into()),
            BuildError::QuotaExceeded("x".into()),
            BuildError::Cancelled("x".into()),
            BuildError::Timeout("x".into()),
            BuildError::BuilderUntrusted("x".into()),
            BuildError::BuilderOffline("x".into()),
            BuildError::StateInconsistent("x".into()),
            BuildError::ResumeMismatch("x".into()),
            BuildError::AuthorityLost("x".into()),
            BuildError::PolicyDenied("x".into()),
            BuildError::ApprovalRequired("x".into()),
        ];
        let mut codes = std::collections::BTreeSet::new();
        for error in &errors {
            let code = error.code();
            assert!(code.starts_with("build."), "got {code}");
            assert!(codes.insert(code), "duplicate code {code}");
            assert_eq!(
                BuildError::from_code(code, error.detail()).as_ref(),
                Some(error)
            );
            let failure = BuildFailure::from_error(error);
            failure.validate().unwrap();
            assert_eq!(&failure.to_error().unwrap(), error);
        }
        assert!(BuildError::from_code("build.unknown", "x").is_none());
        assert!(!BuildError::GraphInvalid("x".into()).allows_auto_fallback());
        assert!(BuildError::NotDistributable("x".into()).allows_auto_fallback());
        assert!(BuildError::Timeout("x".into()).is_retryable());
    }

    #[test]
    fn corrupted_failure_codes_are_rejected() {
        let failure = BuildFailure {
            code: "other.code".into(),
            detail: "x".into(),
        };
        assert!(failure.validate().is_err());
        let failure = BuildFailure {
            code: "build.graph_invalid".into(),
            detail: "bad\u{0}detail".into(),
        };
        assert!(failure.validate().is_err());
        let unknown = BuildFailure {
            code: "build.future_code".into(),
            detail: "x".into(),
        };
        assert!(unknown.to_error().is_err());
    }
}
