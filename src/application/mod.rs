//! Application layer: use-case policy and the AppContext DI container.
//!
//! Depends on Domain only through ports (ADR-001).

pub mod agent;
pub mod approval;
pub mod audit;
pub mod catalog;
pub mod concurrency;
pub mod context;
pub mod contract;
pub mod daemon;
pub mod governance;
pub mod observability;
pub mod operations;
pub mod pipeline;
pub mod provider_settings;
pub mod selection;
pub mod spawn;
pub mod use_cases;
