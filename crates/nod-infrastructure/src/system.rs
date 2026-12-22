//! OS-backed system identity and local defaults adapter.

use std::path::PathBuf;

use nod_domain::ports::system::SystemPort;

/// Reads hostname and `NOD_*` environment defaults from the local process.
#[derive(Debug, Clone, Default)]
pub struct OsSystemPort;

impl SystemPort for OsSystemPort {
    fn hostname(&self) -> String {
        hostname::get()
            .map(|host| host.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    fn state_dir(&self) -> PathBuf {
        crate::config::runtime::default_state_dir()
    }

    fn daemon_socket(&self) -> String {
        crate::control::client::local_daemon_socket()
    }
}
