//! System identity and host-local defaults used by application policy.
//!
//! The application layer never reads process environment or the OS hostname
//! directly; the composition root binds an adapter implementing this port.
//! The default implementation is pure and exists for dependency-free test
//! contexts.

use std::path::PathBuf;

use crate::control::DEFAULT_DAEMON_SOCKET;

/// Host identity and local runtime defaults.
pub trait SystemPort: Send + Sync {
    /// This machine's hostname (empty when unknown in a test context).
    fn hostname(&self) -> String;

    /// Shared governance state directory.
    fn state_dir(&self) -> PathBuf;

    /// Local daemon control socket path.
    fn daemon_socket(&self) -> String;
}

/// Pure fallback used when a context has no OS-backed system port bound.
#[derive(Debug, Clone, Default)]
pub struct DefaultSystemPort;

impl SystemPort for DefaultSystemPort {
    fn hostname(&self) -> String {
        String::new()
    }

    fn state_dir(&self) -> PathBuf {
        PathBuf::from("/var/lib/nod")
    }

    fn daemon_socket(&self) -> String {
        DEFAULT_DAEMON_SOCKET.to_string()
    }
}
