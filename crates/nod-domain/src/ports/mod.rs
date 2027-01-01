//! Domain ports (interfaces) the outside world must satisfy.
//!
//! Domain Core depends on these port *shapes* only; adapters in the
//! Infrastructure layer implement them (ADR-001).

pub mod agent_store;
pub mod approval_store;
pub mod artifact;
pub mod audit_store;
pub mod authority;
pub mod boot_assessment;
pub mod boot_loader;
pub mod build;
pub mod cache;
pub mod cache_peer;
pub mod capability_executor;
pub mod closure_diff;
pub mod config_layer;
pub mod config_store;
pub mod coordinator;
pub mod daemon_control;
pub mod deployer;
pub mod derivation_graph;
pub mod enrollment;
pub mod evaluator;
pub mod events;
pub mod flake;
pub mod git;
pub mod gitops_rollout;
pub mod health_checker;
pub mod identity;
pub mod input_files;
pub mod integration_runtime;
pub mod iso_builder;
pub mod local_rollback;
pub mod policy_loader;
pub mod process;
pub mod pull_permit;
pub mod release_authorization;
pub mod secret;
pub mod shutdown;
pub mod store;
pub mod store_path;
pub mod sync_lock;
pub mod sync_state;
pub mod system;
pub mod topology_renderer;
pub mod transport;
