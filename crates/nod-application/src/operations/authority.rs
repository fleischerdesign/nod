//! Read-only customer-held authorization status and verification operations
//! (ADR-091).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::operations::OperationsContext;
use nod_domain::errors::NodError;
use nod_domain::local_rollback::LocalRollbackOutcome;
use nod_domain::node_config::AuthorityKind;
use nod_domain::release_authorization::{
    parse_authorization_value, AuthorizationKeyId, AuthorizationPolicy, LastAuthorization,
    ReleaseAuthorization, ReleaseAuthorizationState, ReleaseBinding,
    RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION,
};
use nod_domain::time::{now, Timestamp};

/// Input for `release_authorization_status` (empty object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAuthorizationStatusInput {}

/// Output for `release_authorization_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseAuthorizationStatusOutput {
    /// Whether customer-held mode is enabled in local configuration.
    pub enabled: bool,
    /// Configured authority kind label, when `[authority]` is set.
    #[serde(default)]
    pub authority_kind: Option<String>,
    /// Delivery/scheduling coordinator node id (public key hex).
    #[serde(default)]
    pub coordinator_node_id: Option<String>,
    /// Configured customer authorization public keys (public hex only).
    #[serde(default)]
    pub authorization_keys: Vec<String>,
    /// Effective local validity cap in days.
    pub max_validity_days: u32,
    /// Effective local rollback setting.
    pub local_rollback: bool,
    /// Highest accepted release on this target (0 when none).
    pub highest_release: u64,
    /// Binding persisted for the highest release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highest_release_binding: Option<ReleaseBinding>,
    /// Last accepted authorization metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_authorization: Option<LastAuthorization>,
    /// Recent device-local rollback outcomes (from `pull-local-rollback.json`).
    #[serde(default)]
    pub local_rollbacks: Vec<LocalRollbackOutcome>,
    /// Authorization state schema version.
    pub state_schema_version: u32,
}

/// Input for `release_authorization_verify`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAuthorizationVerifyInput {
    /// Release authorization document (parsed with strict two-stage rules).
    #[schemars(with = "ReleaseAuthorization")]
    pub document: serde_json::Value,
    /// Verification time (defaults to now; never mutates state).
    #[serde(default)]
    pub now: Option<Timestamp>,
}

/// One verification check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuthorizationVerifyCheck {
    /// Check name.
    pub name: String,
    /// Check status (`passed`, `advance`, `equal`).
    pub status: String,
}

/// Output for `release_authorization_verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseAuthorizationVerifyOutput {
    /// Whether the document verified.
    pub valid: bool,
    /// Verified release number, when valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<u64>,
    /// Canonical authorization digest, when valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_digest: Option<String>,
    /// Verification checks performed.
    pub checks: Vec<AuthorizationVerifyCheck>,
}

fn authority_kind_label(kind: AuthorityKind) -> &'static str {
    match kind {
        AuthorityKind::Platform => "platform",
        AuthorityKind::Coordinator => "coordinator",
        AuthorityKind::LocalGitops => "local_gitops",
        AuthorityKind::CustomerHeld => "customer_held",
    }
}

/// Reads local customer authorization status and persisted release floor.
pub async fn release_authorization_status(
    ctx: &OperationsContext,
    _input: ReleaseAuthorizationStatusInput,
) -> Result<ReleaseAuthorizationStatusOutput, ApiError> {
    let app = ctx.app()?;
    ctx.authorize(
        CapabilityId::ReleaseAuthorizationStatus.as_str(),
        &[],
        now(),
    )?;
    let config = app.node_config().cloned().unwrap_or_default();
    let authority = config.authority.as_ref();
    let enabled = config.is_customer_held();
    let hostname = app.system().hostname();
    let (highest_release, binding, last_authorization) = match app.release_authorization_state() {
        Some(store) => match store.load().await? {
            Some(state) => {
                state.validate().map_err(NodError::authorization)?;
                if state.target_host != hostname {
                    return Err(ApiError::from(NodError::authorization(
                        nod_domain::release_authorization::AuthorizationError::StateInvalid(
                            format!(
                                "release authorization state is bound to `{}`, not `{hostname}`",
                                state.target_host
                            ),
                        ),
                    )));
                }
                (
                    state.highest_release,
                    state.highest_release_binding,
                    state.last_authorization,
                )
            }
            None => (0, None, None),
        },
        None => (0, None, None),
    };
    let local_rollbacks = match app.local_rollback_state() {
        Some(store) => store
            .load()
            .await?
            .map(|state| state.outcomes)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(ReleaseAuthorizationStatusOutput {
        enabled,
        authority_kind: authority.map(|value| authority_kind_label(value.kind).to_string()),
        coordinator_node_id: authority.and_then(|value| value.coordinator_node_id.clone()),
        authorization_keys: authority
            .map(|value| value.authorization_keys.clone())
            .unwrap_or_default(),
        max_validity_days: authority
            .map(|value| value.max_validity_days_effective())
            .unwrap_or(30),
        local_rollback: config.local_rollback_effective(),
        highest_release,
        highest_release_binding: binding,
        last_authorization,
        local_rollbacks,
        state_schema_version: RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION,
    })
}

/// Verifies a caller-supplied authorization document against local policy and
/// reports release ordering without recording or consuming it.
pub async fn release_authorization_verify(
    ctx: &OperationsContext,
    input: ReleaseAuthorizationVerifyInput,
) -> Result<ReleaseAuthorizationVerifyOutput, ApiError> {
    let app = ctx.app()?;
    ctx.authorize(
        CapabilityId::ReleaseAuthorizationVerify.as_str(),
        &[],
        now(),
    )?;
    let authorization = parse_authorization_value(input.document)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let config = app.node_config().cloned().ok_or_else(|| {
        ApiError::from(NodError::config(
            "release authorization verify requires a node configuration",
        ))
    })?;
    let authority = config
        .authority
        .as_ref()
        .filter(|authority| authority.kind == AuthorityKind::CustomerHeld)
        .ok_or_else(|| {
            ApiError::from(NodError::config(
                "release authorization verify requires authority.kind = customer_held",
            ))
        })?;
    let keys = authority
        .authorization_key_ids()
        .map_err(ApiError::from)?
        .into_iter()
        .map(AuthorizationKeyId::new)
        .collect();
    let policy = AuthorizationPolicy {
        keys,
        max_validity_days: authority.max_validity_days_effective(),
        tenant: config.trust.tenant.clone(),
        trust_domain: config.trust.trust_domain.clone(),
    };
    let now_ts = input.now.unwrap_or_else(now);
    let verified = authorization
        .verify_document(&policy, now_ts)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let hostname = app.system().hostname();
    let binding = authorization
        .binding_for(&hostname)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let state = match app.release_authorization_state() {
        Some(store) => match store.load().await? {
            Some(state) => {
                state.validate().map_err(NodError::authorization)?;
                if state.target_host != hostname {
                    return Err(ApiError::from(NodError::authorization(
                        nod_domain::release_authorization::AuthorizationError::StateInvalid(
                            format!(
                                "release authorization state is bound to `{}`, not `{hostname}`",
                                state.target_host
                            ),
                        ),
                    )));
                }
                state
            }
            None => ReleaseAuthorizationState::new(hostname.clone(), now_ts),
        },
        None => ReleaseAuthorizationState::new(hostname, now_ts),
    };
    let order = state
        .check_order(verified.release, &binding)
        .map_err(|error| ApiError::from(NodError::authorization(error)))?;
    let order_status = match order {
        nod_domain::release_authorization::ReleaseOrder::Advance => "advance",
        nod_domain::release_authorization::ReleaseOrder::Equal => "equal",
    };
    let checks = vec![
        AuthorizationVerifyCheck {
            name: "structure".into(),
            status: "passed".into(),
        },
        AuthorizationVerifyCheck {
            name: "signature".into(),
            status: "passed".into(),
        },
        AuthorizationVerifyCheck {
            name: "algorithm".into(),
            status: "passed".into(),
        },
        AuthorizationVerifyCheck {
            name: "binding".into(),
            status: "passed".into(),
        },
        AuthorizationVerifyCheck {
            name: "validity".into(),
            status: "passed".into(),
        },
        AuthorizationVerifyCheck {
            name: "release_order".into(),
            status: order_status.into(),
        },
    ];
    Ok(ReleaseAuthorizationVerifyOutput {
        valid: true,
        release: Some(verified.release),
        authorization_digest: Some(verified.digest),
        checks,
    })
}
