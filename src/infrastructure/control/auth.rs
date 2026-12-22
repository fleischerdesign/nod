//! Peer-credential authorization for the local control socket (ADR-048).
//!
//! The authorization decision is pure and testable. On Linux the peer UID is
//! read with `SO_PEERCRED` via tokio's `UnixStream::peer_cred`; on platforms
//! without peer credentials the socket permissions (0660) are the boundary.

use crate::domain::ports::daemon_control::DaemonControlError;
use crate::infrastructure::control::protocol::is_mutating_method;

/// Pure authorization policy: read-only methods are allowed to any peer
/// permitted by the socket; mutating methods require the daemon's own UID.
///
/// `peer_uid` is `None` only on platforms without peer credentials, where
/// socket permissions are relied upon.
pub fn authorize_method(
    method: &str,
    peer_uid: Option<u32>,
    daemon_uid: u32,
) -> Result<(), DaemonControlError> {
    if !is_mutating_method(method) {
        return Ok(());
    }
    if let Some(uid) = peer_uid {
        if uid != 0 && uid != daemon_uid {
            return Err(DaemonControlError::Unauthorized(format!(
                "uid {uid} is not authorized to call mutating method '{method}'"
            )));
        }
    }
    Ok(())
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

    #[test]
    fn read_only_methods_are_allowed_to_any_peer() {
        assert!(authorize_method("status", Some(1000), 0).is_ok());
        assert!(authorize_method("events.read", Some(1000), 0).is_ok());
        assert!(authorize_method("events.follow", Some(1000), 0).is_ok());
        assert!(authorize_method("events.unsubscribe", Some(1000), 0).is_ok());
        assert!(authorize_method("ping", Some(1000), 0).is_ok());
        assert!(authorize_method("initialize", Some(1000), 0).is_ok());
    }

    #[test]
    fn mutating_methods_require_root_or_the_daemon_uid() {
        for method in ["trigger", "pause", "resume", "reload", "drain"] {
            assert!(authorize_method(method, Some(0), 0).is_ok());
            assert!(authorize_method(method, Some(0), 1000).is_ok());
            assert!(authorize_method(method, Some(1000), 1000).is_ok());
            let error = authorize_method(method, Some(1001), 1000).unwrap_err();
            assert!(matches!(error, DaemonControlError::Unauthorized(_)));
            let api: ApiError = error.into();
            assert_eq!(api.body.kind, crate::application::contract::ErrorKind::Auth);
            assert_eq!(api.body.code, "control.unauthorized");
            assert_eq!(api.exit_code(), 1);
        }
    }

    #[test]
    fn absent_peer_credentials_fall_back_to_socket_permissions() {
        assert!(authorize_method("trigger", None, 0).is_ok());
    }
}
