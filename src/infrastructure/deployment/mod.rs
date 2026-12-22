//! Deployment adapters: local sudo switch and SSH-based deployers.

pub mod activation;
pub mod host_lock;
pub mod local_deployer;
pub mod rollback;
pub mod ssh_cli_deployer;
