//! Node-local adapters used by the CLI and node runtime for operations that
//! need the local filesystem, processes or flake scaffolding. These used to
//! live in the application layer; they are execution/adaptation concerns and
//! belong to the node/engine side of the boundary.

pub mod exec_fleet;
pub mod inspect_info;
pub mod scaffold_flake;
pub mod sync_daemon;
pub mod watch_flake;
