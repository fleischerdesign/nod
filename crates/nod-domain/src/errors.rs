//! Strongly-typed error hierarchy for the nod engine.
//!
//! `NodError` is the single error seam that crosses the Domain -> Application
//! and Application -> Presentation boundaries (ADR-002). Control flow that
//! needs to *branch* on a failure class (rollback decision, fleet error
//! recovery) matches the outer variant, while the operator-facing message
//! lives in `detail`.

use thiserror::Error;

/// Root typed error class for every failed nod operation.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum NodError {
    /// Nix evaluation / host discovery / closure build failures.
    #[error("evaluation error: {detail}")]
    Evaluation { detail: String },
    /// Closure transfer / switch activation / rollback failures.
    #[error("deployment error: {detail}")]
    Deployment { detail: String },
    /// CLI, `.nod.toml`, flake metadata and defaults resolution failures.
    #[error("configuration error: {detail}")]
    Config { detail: String },
    /// Reachability and post-activation verification failures.
    #[error("health check error: {detail}")]
    HealthCheck { detail: String },
    /// The host answered but refused our credentials. Distinct from an
    /// unreachable host: this needs an operator, not a retry.
    #[error("authentication error: {detail}")]
    Auth { detail: String },
    /// Secrets verification or rekeying failures.
    #[error("secret error: {detail}")]
    Secret { detail: String },
    /// The operation refused to act before touching the fleet (ADR-028,
    /// daemon ownership preflight).
    #[error("refused: {detail}")]
    Refused {
        /// Human-readable detail.
        detail: String,
        /// Stable machine code (`refused` for generic refusals).
        code: String,
        /// Conflicting hosts, for ownership refusals.
        hosts: Vec<String>,
    },
    /// Invariant / programming errors that should never surface in practice.
    #[error("internal error: {detail}")]
    Internal { detail: String },
    /// Provider protocol or execution failures (ADR-030).
    #[error("provider error: {detail}")]
    Provider { detail: String },
    /// The provider asked us to slow down (ADR-030).
    #[error("rate limited: {detail}")]
    RateLimited {
        /// Human-readable detail.
        detail: String,
        /// Seconds the provider asked us to wait, when it said so.
        retry_after_secs: Option<u64>,
    },
    /// A resource is temporarily busy (for example a host deployment lock).
    #[error("busy: {detail}")]
    Busy {
        /// Human-readable detail.
        detail: String,
    },
    /// A required service or endpoint is temporarily unavailable.
    #[error("unavailable: {detail}")]
    Unavailable {
        /// Human-readable detail.
        detail: String,
    },
    /// An event cursor no longer exists in the journal or its archives.
    #[error("event cursor expired: {detail}")]
    CursorExpired {
        /// Human-readable detail.
        detail: String,
        /// Oldest cursor still available, when any.
        earliest_cursor: Option<String>,
        /// Newest cursor still available, when any.
        latest_cursor: Option<String>,
    },
    /// Governance policy, plan binding or approval refusal.
    #[error("policy refused: {detail}")]
    Policy {
        /// Stable machine code (`policy.*`, `plan.*`).
        code: String,
        /// Human-readable detail.
        detail: String,
        /// Whether retrying may succeed (window closures).
        retryable: bool,
        /// Stable reason slug for approval failures.
        reason: Option<String>,
        /// Next allowed time for window closures.
        next_open: Option<crate::time::Timestamp>,
    },
    /// Artifact/store transfer, manifest, trust or import failure.
    #[error("artifact error: {detail}")]
    Artifact {
        /// Stable machine code (`artifact.*`).
        code: String,
        /// Human-readable detail.
        detail: String,
    },
    /// Core store-path distribution/verification failure.
    #[error("store path error: {detail}")]
    StorePath {
        /// Stable machine code (`store.*`).
        code: String,
        /// Human-readable detail.
        detail: String,
    },
    /// Capability unavailable, version mismatch or precondition failure.
    #[error("capability error: {detail}")]
    Capability {
        /// Stable machine code (`capability.*`).
        code: String,
        /// Human-readable detail.
        detail: String,
    },
    /// Node transport unavailable/offline or protocol failure.
    #[error("transport error: {detail}")]
    Transport {
        /// Stable machine code (`transport.*`).
        code: String,
        /// Human-readable detail.
        detail: String,
    },
    /// Peer or requester is not authorized for the operation.
    #[error("unauthorized: {detail}")]
    Unauthorized {
        /// Human-readable detail.
        detail: String,
    },
    /// Concurrent or conflicting operation/authority state.
    #[error("conflict: {detail}")]
    Conflict {
        /// Human-readable detail.
        detail: String,
    },
    /// Operation deadline elapsed.
    #[error("timeout: {detail}")]
    Timeout {
        /// Human-readable detail.
        detail: String,
    },
    /// GitOps plan, rollout, federation or pull-permit refusal.
    #[error("gitops refused: {detail}")]
    GitOps {
        /// Stable machine code (`gitops.*`).
        code: String,
        /// Human-readable detail.
        detail: String,
    },
    /// Strongly typed distributed build failure with stable `build.*` code.
    #[error("build error: {0}")]
    Build(crate::build::error::BuildError),
    /// Strongly typed remote enrollment failure with stable `enrollment.*` code.
    #[error("enrollment error: {0}")]
    Enrollment(crate::enrollment::EnrollmentError),
    /// Customer-held deployment authorization refusal with stable
    /// `authorization.*` code (ADR-091).
    #[error("authorization refused: {detail}")]
    Authorization {
        /// Stable machine code (`authorization.*`).
        code: String,
        /// Human-readable detail (sanitized, no secret material).
        detail: String,
    },
    /// Configuration-layer failure with a stable `config.*` code (CFG-2).
    #[error("config layer error: {detail}")]
    ConfigLayer {
        /// Stable machine code (`config.*`).
        code: String,
        /// Human-readable detail (never raw Nix error text).
        detail: String,
    },
}

impl NodError {
    /// Raised when a provider cannot be started, breaks the protocol or fails.
    pub fn provider(detail: impl Into<String>) -> Self {
        NodError::Provider {
            detail: detail.into(),
        }
    }

    /// Raised when a provider reported a rate limit, with its hint when given.
    pub fn rate_limited(detail: impl Into<String>, retry_after_secs: Option<u64>) -> Self {
        NodError::RateLimited {
            detail: detail.into(),
            retry_after_secs,
        }
    }

    /// Raised when a resource is temporarily busy (for example a deployment lock).
    pub fn busy(detail: impl Into<String>) -> Self {
        NodError::Busy {
            detail: detail.into(),
        }
    }

    /// Raised when a required service or endpoint is temporarily unavailable.
    pub fn unavailable(detail: impl Into<String>) -> Self {
        NodError::Unavailable {
            detail: detail.into(),
        }
    }

    /// Raises an artifact/store error with a stable machine code.
    pub fn artifact(code: impl Into<String>, detail: impl Into<String>) -> Self {
        NodError::Artifact {
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Raises a core store-path error with a stable `store.*` machine code.
    pub fn store_path(code: impl Into<String>, detail: impl Into<String>) -> Self {
        NodError::StorePath {
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Raises a capability routing/execution error with a stable machine code.
    pub fn capability(code: impl Into<String>, detail: impl Into<String>) -> Self {
        NodError::Capability {
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Raises a transport error with a stable machine code.
    pub fn transport(code: impl Into<String>, detail: impl Into<String>) -> Self {
        NodError::Transport {
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Raises an authorization failure for a peer/requester.
    pub fn unauthorized(detail: impl Into<String>) -> Self {
        NodError::Unauthorized {
            detail: detail.into(),
        }
    }

    /// Raises a conflict error.
    pub fn conflict(detail: impl Into<String>) -> Self {
        NodError::Conflict {
            detail: detail.into(),
        }
    }

    /// Raises a timeout error.
    pub fn timeout(detail: impl Into<String>) -> Self {
        NodError::Timeout {
            detail: detail.into(),
        }
    }

    /// Raises a GitOps refusal with a stable machine code.
    pub fn gitops(code: impl Into<String>, detail: impl Into<String>) -> Self {
        NodError::GitOps {
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Raises a typed build error with a stable `build.*` code.
    pub fn build(error: crate::build::error::BuildError) -> Self {
        NodError::Build(error)
    }

    /// Raises a typed enrollment error with a stable `enrollment.*` code.
    pub fn enrollment(error: crate::enrollment::EnrollmentError) -> Self {
        NodError::Enrollment(error)
    }

    /// Raises a typed customer-held authorization error with a stable
    /// `authorization.*` code.
    pub fn authorization(error: crate::release_authorization::AuthorizationError) -> Self {
        NodError::Authorization {
            code: error.code().to_string(),
            detail: error.to_string(),
        }
    }

    /// Raises a configuration-layer error with a stable `config.*` code.
    pub fn config_layer(code: impl Into<String>, detail: impl Into<String>) -> Self {
        NodError::ConfigLayer {
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Raises a governance refusal with a stable code.
    pub fn policy(code: impl Into<String>, detail: impl Into<String>, retryable: bool) -> Self {
        NodError::Policy {
            code: code.into(),
            detail: detail.into(),
            retryable,
            reason: None,
            next_open: None,
        }
    }

    /// Raises a governance refusal carrying an approval reason slug.
    pub fn policy_with_reason(
        code: impl Into<String>,
        detail: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        NodError::Policy {
            code: code.into(),
            detail: detail.into(),
            retryable: false,
            reason: Some(reason.into()),
            next_open: None,
        }
    }

    /// Raised when an event cursor is unknown or has rotated out.
    pub fn cursor_expired(
        detail: impl Into<String>,
        earliest_cursor: Option<String>,
        latest_cursor: Option<String>,
    ) -> Self {
        NodError::CursorExpired {
            detail: detail.into(),
            earliest_cursor,
            latest_cursor,
        }
    }

    /// Raised when a host answers but rejects our credentials.
    pub fn auth(detail: impl Into<String>) -> Self {
        NodError::Auth {
            detail: detail.into(),
        }
    }

    /// Raised when the reconciler refuses to act before deploying anything.
    pub fn refused(detail: impl Into<String>) -> Self {
        NodError::Refused {
            detail: detail.into(),
            code: "refused".to_string(),
            hosts: Vec::new(),
        }
    }

    /// Raises a daemon ownership refusal with its stable code and hosts.
    pub fn ownership(
        code: impl Into<String>,
        detail: impl Into<String>,
        hosts: Vec<String>,
    ) -> Self {
        NodError::Refused {
            detail: detail.into(),
            code: code.into(),
            hosts,
        }
    }
    /// Raised when Nix host discovery evaluation fails.
    pub fn discovery_failure(detail: impl Into<String>) -> Self {
        NodError::evaluation(format!(
            "Nix host discovery evaluation failed: {}",
            detail.into()
        ))
    }

    /// Raised when parsing Nix evaluation / build output fails.
    pub fn parse_failure(detail: impl Into<String>) -> Self {
        NodError::evaluation(format!("failed to parse Nix output: {}", detail.into()))
    }

    /// Raised when `nix build` of a host toplevel closure fails.
    pub fn build_failure(host_name: impl Into<String>, detail: impl Into<String>) -> Self {
        NodError::evaluation(format!(
            "Nix build failed for host {}: {}",
            host_name.into(),
            detail.into()
        ))
    }

    /// Raised when local `sudo switch-to-configuration` fails.
    pub fn local_activate(detail: impl Into<String>) -> Self {
        NodError::deployment(format!(
            "failed to activate local NixOS configuration: {}",
            detail.into()
        ))
    }

    /// Raised when a Nix store transfer fails.
    pub fn store_transfer(detail: impl Into<String>) -> Self {
        NodError::deployment(format!("Nix store transfer failed: {}", detail.into()))
    }

    /// Raised when a remote activation fails.
    pub fn remote_activate(detail: impl Into<String>) -> Self {
        NodError::deployment(format!(
            "failed to execute remote activation: {}",
            detail.into()
        ))
    }

    /// Raised when a rollback step fails.
    pub fn rollback_failure(detail: impl Into<String>) -> Self {
        NodError::deployment(format!("rollback failed: {}", detail.into()))
    }

    /// Raised when a requested target host cannot be found.
    pub fn not_found(host: impl Into<String>) -> Self {
        NodError::config(format!(
            "target host '{}' not found in flake nixosConfigurations.",
            host.into()
        ))
    }

    /// Raised when configuration (CLI / TOML / flake metadata) is malformed.
    pub fn config_parse(detail: impl Into<String>) -> Self {
        NodError::config(format!("configuration parse error: {}", detail.into()))
    }

    /// Raised when `AppContext` is asked for a service that has no binding.
    pub fn missing_binding(service: impl Into<String>) -> Self {
        NodError::config(format!(
            "no binding registered for service '{}'",
            service.into()
        ))
    }

    /// Raised when a host fails a reachability / verification probe.
    pub fn unreachable(detail: impl Into<String>) -> Self {
        NodError::health_check(format!("host failed health probe: {}", detail.into()))
    }

    /// Raised when an internal invariant is violated.
    pub fn invariant(detail: impl Into<String>) -> Self {
        NodError::internal(format!("internal invariant violated: {}", detail.into()))
    }

    /// Category constructor: evaluation failures.
    pub fn evaluation(detail: impl Into<String>) -> Self {
        NodError::Evaluation {
            detail: detail.into(),
        }
    }

    /// Category constructor: deployment failures.
    pub fn deployment(detail: impl Into<String>) -> Self {
        NodError::Deployment {
            detail: detail.into(),
        }
    }

    /// Category constructor: configuration failures.
    pub fn config(detail: impl Into<String>) -> Self {
        NodError::Config {
            detail: detail.into(),
        }
    }

    /// Category constructor: health check failures.
    pub fn health_check(detail: impl Into<String>) -> Self {
        NodError::HealthCheck {
            detail: detail.into(),
        }
    }

    /// Category constructor: secret failures.
    pub fn secret(detail: impl Into<String>) -> Self {
        NodError::Secret {
            detail: detail.into(),
        }
    }

    /// Category constructor: internal failures.
    pub fn internal(detail: impl Into<String>) -> Self {
        NodError::Internal {
            detail: detail.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_variants_classify_failure_origin() {
        let eval = NodError::discovery_failure("boom");
        assert!(matches!(eval, NodError::Evaluation { .. }));
        assert_eq!(
            eval,
            NodError::evaluation("Nix host discovery evaluation failed: boom")
        );

        let deploy = NodError::local_activate("sudo missing");
        assert!(matches!(deploy, NodError::Deployment { .. }));

        let config = NodError::not_found("atlas");
        assert!(matches!(config, NodError::Config { .. }));

        let health = NodError::unreachable("atlas");
        assert!(matches!(health, NodError::HealthCheck { .. }));

        let internal = NodError::invariant("unreachable state");
        assert!(matches!(internal, NodError::Internal { .. }));
    }

    #[test]
    fn messages_include_underlying_cause() {
        assert!(NodError::build_failure("jello", "eval failed")
            .to_string()
            .contains("jello"));
        assert!(NodError::build_failure("jello", "eval failed")
            .to_string()
            .contains("eval failed"));
        assert!(NodError::missing_binding("ConfigStorePort")
            .to_string()
            .contains("ConfigStorePort"));
        assert!(NodError::not_found("atlas").to_string().contains("atlas"));
    }

    #[test]
    fn errors_are_debug_printable_and_comparable() {
        let a = NodError::config_parse("bad toml");
        let b = a.clone();
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        assert_eq!(a, b);
    }

    #[test]
    fn user_facing_messages_start_lowercase_for_ordinary_words() {
        // House style: sentence-start words are lowercase except proper nouns
        // (e.g. "Nix"). This guards against regressions to mixed casing.
        let not_found = NodError::not_found("atlas").to_string();
        assert!(not_found.contains("target host '"), "got: {not_found}");
        assert!(!not_found.contains("Target host"));
        assert!(NodError::local_activate("x")
            .to_string()
            .contains("failed to activate"));
    }

    #[test]
    fn rollback_failure_is_a_deployment_error() {
        let err = NodError::rollback_failure("store transfer aborted");
        assert!(matches!(err, NodError::Deployment { .. }));
        assert!(err.to_string().contains("rollback"));
        assert!(err.to_string().contains("store transfer aborted"));
    }

    #[test]
    fn busy_and_unavailable_are_distinct_retryable_classes() {
        let busy = NodError::busy("deployment in progress");
        assert!(matches!(busy, NodError::Busy { .. }));
        assert!(busy.to_string().contains("deployment in progress"));
        let unavailable = NodError::unavailable("socket missing");
        assert!(matches!(unavailable, NodError::Unavailable { .. }));
        assert!(unavailable.to_string().contains("socket missing"));
        let cursor = NodError::cursor_expired("rotated", Some("i:1".into()), Some("i:9".into()));
        assert!(matches!(cursor, NodError::CursorExpired { .. }));
    }
}
