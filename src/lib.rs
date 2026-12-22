//! `nod` — Universal Nix Orchestration & Deployment Engine.
//!
//! The root crate is the single user-facing package: it exposes the thin CLI
//! and MCP presentation layer and re-exports the workspace crates at their
//! historical module paths so existing callers keep one stable import surface.

#![allow(dead_code)]

pub use nod_application as application;
pub use nod_coordinator as coordinator;
pub use nod_domain as domain;
pub use nod_engine as engine;
pub use nod_infrastructure as infrastructure;
pub use nod_node as node;
pub use nod_protocol as protocol;
pub use nod_testkit as testkit;

pub mod commands;
pub mod config;
pub mod telemetry;
pub mod ui;
