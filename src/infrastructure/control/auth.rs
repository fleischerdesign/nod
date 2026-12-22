//! Peer-credential authorization for the local control socket (ADR-048).
//!
//! The authorization decision is pure and testable. On Linux the peer UID is
//! read with `SO_PEERCRED` via tokio's `UnixStream::peer_cred`; on platforms
//! without peer credentials the socket permissions (0660) are the boundary.
//!
//! Mutating methods are allowed for root (uid 0) and the daemon's own uid
//! unconditionally. Other peers are authorized through the daemon's loaded
//! governance policy using the same actor/capability/window engine as catalog
//! operations, with host scope ignored because the operation layer enforces
//! host scope on the client side. Without a policy only root and the daemon
//! uid may mutate (the original safe default). A policy denial or unattended
//! `require_approval` maps to the stable `control.unauthorized` error.

use crate::domain::actor::Actor;
use crate::domain::governance::{PolicyDecision, PolicySet};
use crate::domain::ports::daemon_control::DaemonControlError;
use crate::domain::time::now;
use crate::infrastructure::control::protocol::is_mutating_method;

/// Maps a mutating control method onto its catalog capability id.
pub fn control_capability(method: &str) -> Option<&'static str> {
    match method {
        "trigger" => Some("daemon_trigger"),
        "pause" => Some("daemon_pause"),
        "resume" => Some("daemon_resume"),
        "reload" => Some("daemon_reload"),
        "drain" => Some("daemon_drain"),
        "agent.add" | "agent.list" | "agent.revoke" | "agent.rotate" => Some("agents_manage"),
        "approval.request" => Some("approval_request"),
        _ => None,
    }
}

/// Pure authorization policy for one control method.
///
/// Read-only methods are allowed to any peer permitted by the socket.
/// Mutating methods allow root (`peer_uid == 0`) and the daemon's own UID
/// always. Any other peer is allowed only when a policy is configured and
/// [`PolicySet::evaluate_unscoped`] returns `Allow` for the mapped
/// capability; denial, a closed window or `require_approval` is unauthorized.
/// `peer_uid == None` only occurs on platforms without peer credentials, where
/// socket permissions are relied upon.
pub fn authorize_method(
    method: &str,
    peer_uid: Option<u32>,
    daemon_uid: u32,
    peer_actor: Option<&Actor>,
    policy: Option<&PolicySet>,
) -> Result<(), DaemonControlError> {
    if !is_mutating_method(method) {
        return Ok(());
    }
    let Some(uid) = peer_uid else {
        return Ok(());
    };
    if uid == 0 || uid == daemon_uid {
        return Ok(());
    }
    let Some(policy) = policy else {
        return Err(DaemonControlError::Unauthorized(format!(
            "uid {uid} is not authorized to call mutating method '{method}'"
        )));
    };
    let Some(capability) = control_capability(method) else {
        return Err(DaemonControlError::Unauthorized(format!(
            "uid {uid} is not authorized to call mutating method '{method}'"
        )));
    };
    let fallback = Actor {
        uid,
        user: uid.to_string(),
        groups: Vec::new(),
        agent: None,
    };
    let actor = peer_actor.unwrap_or(&fallback);
    match policy.evaluate_unscoped(actor, capability, now()) {
        PolicyDecision::Allow { .. } => Ok(()),
        PolicyDecision::RequireApproval { .. } => Err(DaemonControlError::Unauthorized(format!(
            "policy requires approval for unattended daemon capability '{capability}' (method '{method}')"
        ))),
        PolicyDecision::Deny { code, reason, .. } => Err(DaemonControlError::Unauthorized(format!(
            "policy refused control method '{method}' ({code}): {reason}"
        ))),
    }
}

/// Effective UID of the daemon process.
pub fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Peer UID for a connected Unix stream.
///
/// On Linux a failure to read peer credentials is represented as a UID that
/// cannot match the daemon, so mutating methods fail closed while read-only
/// methods remain available.
#[cfg(target_os = "linux")]
pub fn peer_uid(stream: &tokio::net::UnixStream) -> Option<u32> {
    match stream.peer_cred() {
        Ok(cred) => Some(cred.uid()),
        Err(error) => {
            tracing::warn!(%error, "cannot read control peer credentials; rejecting mutations");
            Some(u32::MAX)
        }
    }
}

/// Peer UID on platforms without Linux peer credentials.
#[cfg(not(target_os = "linux"))]
pub fn peer_uid(_stream: &tokio::net::UnixStream) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::contract::ApiError;
    use crate::domain::governance::{PolicyDocument, PolicySet};
    use crate::domain::time::from_unix_secs;

    fn actor(uid: u32, user: &str, groups: &[&str]) -> Actor {
        Actor {
            uid,
            user: user.to_string(),
            groups: groups.iter().map(|group| group.to_string()).collect(),
            agent: None,
        }
    }

    fn policy(raw: &str) -> PolicySet {
        PolicySet::from(PolicyDocument::from_toml_str(raw).unwrap())
    }

    #[test]
    fn read_only_methods_are_allowed_to_any_peer() {
        for method in [
            "status",
            "events.read",
            "events.follow",
            "events.unsubscribe",
            "ping",
            "initialize",
        ] {
            assert!(authorize_method(method, Some(1000), 0, None, None).is_ok());
        }
    }

    #[test]
    fn mutating_methods_allow_root_and_daemon_uid_without_policy() {
        for method in ["trigger", "pause", "resume", "reload", "drain"] {
            assert!(authorize_method(method, Some(0), 1000, None, None).is_ok());
            assert!(authorize_method(method, Some(1000), 1000, None, None).is_ok());
            let error = authorize_method(method, Some(1001), 1000, None, None).unwrap_err();
            assert!(matches!(error, DaemonControlError::Unauthorized(_)));
            let api: ApiError = error.into();
            assert_eq!(api.body.kind, crate::application::contract::ErrorKind::Auth);
            assert_eq!(api.body.code, "control.unauthorized");
            assert_eq!(api.exit_code(), 1);
        }
    }

    #[test]
    fn root_and_daemon_uid_bypass_policy_denial() {
        let deny = policy("version = 1\ndefault = \"deny\"\n");
        assert!(authorize_method("trigger", Some(0), 1000, None, Some(&deny)).is_ok());
        assert!(authorize_method("trigger", Some(1000), 1000, None, Some(&deny)).is_ok());
    }

    #[test]
    fn policy_allows_an_actor_by_mapped_capability_and_ignores_host_scope() {
        let doc = policy(
            r#"
version = 1
default = "deny"

[[rules]]
id = "philipp-trigger"
actors = ["user:philipp"]
capabilities = ["daemon_trigger"]
scope = { hosts = ["web-*"], tags = ["prod"], roles = ["server"] }
effect = "allow"

[[rules]]
id = "nod-group-reload"
actors = ["group:nod"]
capabilities = ["daemon_reload"]
effect = "allow"
"#,
        );
        let philipp = actor(1000, "philipp", &["nod"]);
        let other = actor(1001, "other", &["nod"]);
        assert!(authorize_method("trigger", Some(1000), 2000, Some(&philipp), Some(&doc)).is_ok());
        assert!(authorize_method("reload", Some(1001), 2000, Some(&other), Some(&doc)).is_ok());
        for method in ["pause", "resume", "drain"] {
            let error =
                authorize_method(method, Some(1000), 2000, Some(&philipp), Some(&doc)).unwrap_err();
            assert!(matches!(error, DaemonControlError::Unauthorized(_)));
        }
        let error =
            authorize_method("trigger", Some(1001), 2000, Some(&other), Some(&doc)).unwrap_err();
        assert!(matches!(error, DaemonControlError::Unauthorized(_)));
    }

    #[test]
    fn require_approval_and_windows_deny_unattended_control() {
        use chrono::{Datelike, Utc, Weekday};

        let require = policy(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"approve\"\nactors = [\"user:philipp\"]\ncapabilities = [\"daemon_trigger\"]\neffect = \"require_approval\"\n",
        );
        let philipp = actor(1000, "philipp", &[]);
        let error = authorize_method("trigger", Some(1000), 2000, Some(&philipp), Some(&require))
            .unwrap_err();
        assert!(matches!(error, DaemonControlError::Unauthorized(_)));

        // A window closed at the current time refuses the capability.
        let now_utc = Utc::now();
        let closed_day = if now_utc.weekday() == Weekday::Mon {
            "Tue"
        } else {
            "Mon"
        };
        let closed = PolicySet::from(
            PolicyDocument::from_toml_str(&format!(
                r#"
version = 1
default = "deny"
[[rules]]
id = "closed"
actors = ["user:philipp"]
capabilities = ["daemon_trigger"]
effect = "allow"
windows = [{{ days = ["{closed_day}"], start = "00:00", end = "23:59", timezone = "UTC" }}]
"#
            ))
            .unwrap(),
        );
        let error = authorize_method("trigger", Some(1000), 2000, Some(&philipp), Some(&closed))
            .unwrap_err();
        assert!(matches!(error, DaemonControlError::Unauthorized(_)));
    }

    #[test]
    fn absent_peer_credentials_fall_back_to_socket_permissions() {
        assert!(authorize_method("trigger", None, 0, None, None).is_ok());
    }

    #[test]
    fn control_capability_mapping_is_explicit() {
        assert_eq!(control_capability("trigger"), Some("daemon_trigger"));
        assert_eq!(control_capability("pause"), Some("daemon_pause"));
        assert_eq!(control_capability("resume"), Some("daemon_resume"));
        assert_eq!(control_capability("reload"), Some("daemon_reload"));
        assert_eq!(control_capability("drain"), Some("daemon_drain"));
        assert_eq!(control_capability("agent.add"), Some("agents_manage"));
        assert_eq!(control_capability("agent.list"), Some("agents_manage"));
        assert_eq!(control_capability("agent.revoke"), Some("agents_manage"));
        assert_eq!(control_capability("agent.rotate"), Some("agents_manage"));
        assert_eq!(control_capability("auth.resolve"), None);
        assert_eq!(control_capability("status"), None);
    }

    #[test]
    fn policy_matching_uses_the_supplied_actor_and_time() {
        let doc = policy(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"trigger\"\nactors = [\"user:philipp\"]\ncapabilities = [\"daemon_trigger\"]\neffect = \"allow\"\n",
        );
        let actor = actor(1000, "philipp", &[]);
        assert!(matches!(
            doc.evaluate_unscoped(&actor, "daemon_trigger", from_unix_secs(1_700_000_000)),
            PolicyDecision::Allow { .. }
        ));
    }
}
