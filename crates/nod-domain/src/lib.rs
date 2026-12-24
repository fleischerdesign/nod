//! Domain core: pure, dependency-free entities, value objects and ports.
//!
//! Domain must never import from Application, Infrastructure or
//! Presentation (ADR-001).

pub mod actor;
pub mod adoption;
pub mod agent;
pub mod artifact;
pub mod audit;
pub mod audit_forward;
pub mod authority;
pub mod cache;
pub mod canonical;
pub mod capability;
pub mod closure;
pub mod config;
pub mod control;
pub mod coordinator;
pub mod daemon_ownership;
pub mod deployment;
pub mod desired;
pub mod errors;
pub mod eval;
pub mod event;
pub mod flake;
pub mod generation;
pub mod gitops;
pub mod governance;
pub mod health;
pub mod host;
pub mod idempotency;
pub mod identity;
pub mod info;
pub mod node_config;
pub mod ownership;
pub mod plan;
pub mod policy;
pub mod ports;
pub mod provider;
pub mod provision;
pub mod runtime_config;
pub mod secret;
pub mod sync;
pub mod time;
pub mod topology;
pub mod trust;
pub mod watch;
