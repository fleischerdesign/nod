//! Mapping between the catalog `ApiError` contract and the wire protocol
//! `ProtocolErrorBody`.

use nod_protocol::error::{ProtocolErrorBody, ProtocolErrorKind};

use crate::contract::{ApiError, ErrorBody, ErrorKind};

/// Converts a catalog API error into a stable protocol error body.
///
/// The original stable code is preserved; secret-like detail keys are removed.
pub fn protocol_error_from_api(api: &ApiError) -> ProtocolErrorBody {
    let kind = protocol_kind(api);
    let mut body = ProtocolErrorBody::new(
        kind,
        api.body.code.clone(),
        api.body.message.clone(),
        api.body.retryable,
    );
    if let Some(hint) = &api.body.hint {
        body = body.with_hint(hint.clone());
    }
    if let Some(details) = &api.body.details {
        body = body.with_details(details.clone());
    }
    body.sanitized()
}

fn protocol_kind(api: &ApiError) -> ProtocolErrorKind {
    let code = api.body.code.as_str();
    if code.starts_with("enrollment.") {
        if let Some(error) = nod_domain::enrollment::EnrollmentError::from_code(code) {
            return match error.protocol_kind() {
                nod_domain::enrollment::EnrollmentProtocolKind::Auth => ProtocolErrorKind::Auth,
                nod_domain::enrollment::EnrollmentProtocolKind::Capability => {
                    ProtocolErrorKind::Capability
                }
                nod_domain::enrollment::EnrollmentProtocolKind::Conflict => {
                    ProtocolErrorKind::Conflict
                }
                nod_domain::enrollment::EnrollmentProtocolKind::Unavailable => {
                    ProtocolErrorKind::Unavailable
                }
                nod_domain::enrollment::EnrollmentProtocolKind::Internal => {
                    ProtocolErrorKind::Internal
                }
            };
        }
    }
    if code.starts_with("approval.") || code.starts_with("policy.approval") {
        ProtocolErrorKind::Approval
    } else if code.starts_with("plan.") {
        ProtocolErrorKind::Plan
    } else if code.starts_with("policy.")
        || code.starts_with("authorization.")
        || code == "mcp.read_only"
    {
        ProtocolErrorKind::Policy
    } else if code.starts_with("capability.") {
        ProtocolErrorKind::Capability
    } else if code.starts_with("transport.")
        || code.starts_with("daemon.protocol")
        || code == "daemon.version_mismatch"
    {
        ProtocolErrorKind::Transport
    } else {
        match api.body.kind {
            ErrorKind::Auth => ProtocolErrorKind::Auth,
            ErrorKind::Unavailable | ErrorKind::RateLimited | ErrorKind::NotFound => {
                ProtocolErrorKind::Unavailable
            }
            ErrorKind::Busy => ProtocolErrorKind::Conflict,
            ErrorKind::Protocol | ErrorKind::Transport => ProtocolErrorKind::Transport,
            ErrorKind::Capability => ProtocolErrorKind::Capability,
            ErrorKind::Conflict => ProtocolErrorKind::Conflict,
            ErrorKind::Timeout => ProtocolErrorKind::Timeout,
            ErrorKind::Refused => ProtocolErrorKind::Policy,
            ErrorKind::InvalidInput
            | ErrorKind::Config
            | ErrorKind::Evaluation
            | ErrorKind::Deployment
            | ErrorKind::HealthCheck
            | ErrorKind::Secret
            | ErrorKind::Provider
            | ErrorKind::Internal => ProtocolErrorKind::Internal,
        }
    }
}

/// Converts a wire protocol error body into a catalog `ApiError`.
pub fn api_error_from_protocol(body: &ProtocolErrorBody) -> ApiError {
    if let Some(error) = nod_domain::enrollment::EnrollmentError::from_code(&body.code) {
        let kind = match error.api_kind() {
            nod_domain::enrollment::EnrollmentApiKind::InvalidInput => ErrorKind::InvalidInput,
            nod_domain::enrollment::EnrollmentApiKind::Auth => ErrorKind::Auth,
            nod_domain::enrollment::EnrollmentApiKind::Unavailable => ErrorKind::Unavailable,
            nod_domain::enrollment::EnrollmentApiKind::RateLimited => ErrorKind::RateLimited,
            nod_domain::enrollment::EnrollmentApiKind::Busy => ErrorKind::Busy,
            nod_domain::enrollment::EnrollmentApiKind::Refused => ErrorKind::Refused,
            nod_domain::enrollment::EnrollmentApiKind::Conflict => ErrorKind::Conflict,
            nod_domain::enrollment::EnrollmentApiKind::Internal => ErrorKind::Internal,
            nod_domain::enrollment::EnrollmentApiKind::Config => ErrorKind::Config,
            nod_domain::enrollment::EnrollmentApiKind::Capability => ErrorKind::Capability,
            nod_domain::enrollment::EnrollmentApiKind::NotFound => ErrorKind::NotFound,
        };
        let sanitized = body.sanitized();
        return ApiError {
            body: Box::new(ErrorBody {
                kind,
                code: sanitized.code,
                message: sanitized.message,
                retryable: sanitized.retryable,
                hint: sanitized.hint,
                details: sanitized.details,
                setting: None,
                raw_detail: None,
            }),
        };
    }
    let kind = match body.kind {
        ProtocolErrorKind::Auth => ErrorKind::Auth,
        ProtocolErrorKind::Policy | ProtocolErrorKind::Plan | ProtocolErrorKind::Approval => {
            ErrorKind::Refused
        }
        ProtocolErrorKind::Capability => ErrorKind::Capability,
        ProtocolErrorKind::Transport => ErrorKind::Transport,
        ProtocolErrorKind::Conflict if body.code == "host.busy" => ErrorKind::Busy,
        ProtocolErrorKind::Conflict => ErrorKind::Conflict,
        ProtocolErrorKind::Unavailable => ErrorKind::Unavailable,
        ProtocolErrorKind::Timeout => ErrorKind::Timeout,
        ProtocolErrorKind::Internal => ErrorKind::Internal,
    };
    let sanitized = body.sanitized();
    ApiError {
        body: Box::new(ErrorBody {
            kind,
            code: sanitized.code,
            message: sanitized.message,
            retryable: sanitized.retryable,
            hint: sanitized.hint,
            details: sanitized.details,
            setting: None,
            raw_detail: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_errors_map_to_stable_protocol_kinds() {
        let cases = [
            (ApiError::policy_denied("no"), ProtocolErrorKind::Policy),
            (ApiError::plan_required("plan"), ProtocolErrorKind::Plan),
            (
                ApiError::policy_approval_invalid("bad", "expired"),
                ProtocolErrorKind::Approval,
            ),
            (
                ApiError::auth_invalid_token("bad token"),
                ProtocolErrorKind::Auth,
            ),
            (ApiError::host_busy("busy"), ProtocolErrorKind::Conflict),
            (
                ApiError::unavailable("down"),
                ProtocolErrorKind::Unavailable,
            ),
            (ApiError::protocol("version"), ProtocolErrorKind::Transport),
            (ApiError::internal("bug"), ProtocolErrorKind::Internal),
            (
                ApiError::invalid_input_code("capability.unavailable", "missing"),
                ProtocolErrorKind::Capability,
            ),
        ];
        for (api, expected) in cases {
            let body = protocol_error_from_api(&api);
            assert_eq!(body.kind, expected, "for {}", api.body.code);
            assert_eq!(body.code, api.body.code);
            assert_eq!(body.retryable, api.body.retryable);
        }
    }

    #[test]
    fn protocol_errors_map_back_and_sanitize_details() {
        let api = ApiError::policy_denied("denied").with_details(serde_json::json!({
            "token": "secret",
            "reason": "window"
        }));
        let body = protocol_error_from_api(&api);
        assert!(body.details.as_ref().unwrap().get("token").is_none());
        let roundtrip = api_error_from_protocol(&body);
        assert_eq!(roundtrip.body.kind, ErrorKind::Refused);
        assert_eq!(roundtrip.body.code, "policy.denied");
        assert_eq!(roundtrip.body.message, "denied");
        assert!(roundtrip
            .body
            .details
            .as_ref()
            .unwrap()
            .get("token")
            .is_none());
        assert_eq!(roundtrip.body.details.as_ref().unwrap()["reason"], "window");

        let timeout =
            ProtocolErrorBody::new(ProtocolErrorKind::Timeout, "op.timeout", "late", true);
        let api = api_error_from_protocol(&timeout);
        assert_eq!(api.body.kind, ErrorKind::Timeout);
        assert_eq!(api.body.code, "op.timeout");
        assert!(api.body.retryable);

        let busy = protocol_error_from_api(&ApiError::host_busy("lock held"));
        let api = api_error_from_protocol(&busy);
        assert_eq!(api.body.kind, ErrorKind::Busy);
        assert_eq!(api.body.code, "host.busy");
        assert!(api.body.retryable);
    }

    #[test]
    fn authorization_errors_map_to_refused_exit_code_three_and_policy_protocol_kind() {
        let api = ApiError::from(nod_domain::errors::NodError::Authorization {
            code: "authorization.expired".into(),
            detail: "expired".into(),
        });
        assert_eq!(api.body.kind, ErrorKind::Refused);
        assert_eq!(api.body.code, "authorization.expired");
        assert_eq!(api.exit_code(), 3);
        let body = protocol_error_from_api(&api);
        assert_eq!(body.kind, ProtocolErrorKind::Policy);
        let roundtrip = api_error_from_protocol(&body);
        assert_eq!(roundtrip.body.kind, ErrorKind::Refused);
        assert_eq!(roundtrip.exit_code(), 3);
    }
}
