//! Application layer: use-case policy and the AppContext DI container.
//!
//! Depends on Domain only through ports (ADR-001).

pub mod agent;
pub mod approval;
pub mod artifacts;
pub mod audit;
pub mod build;
pub mod build_campaign;
pub mod build_placement;
pub mod build_protocol;
pub mod build_worker;
pub mod cache;
pub mod cache_peer;
pub mod catalog;
pub mod concurrency;
pub mod config_layer;
pub mod context;
pub mod contract;
pub mod coordinator;
pub mod desired_validation;
pub mod enrollment;
pub mod execution;
pub mod gitops_build;
pub mod gitops_plan;
pub mod governance;
pub mod identity;
pub mod observability;
pub mod operations;
pub mod pipeline;
pub mod protocol_error;
pub mod provider_settings;
pub mod pull;
pub mod release_authorization;
pub mod remote_security;
pub mod rollout;
pub mod selection;
pub mod store_path;
pub mod use_cases;
