//! nod engine: composition root and reusable fleet engine library.
//!
//! The engine wires concrete adapters into the application layer's
//! `AppContext` and exposes reusable governance/composition helpers to the
//! CLI, MCP, node runtime and coordinator. It has no CLI, SaaS or binary
//! assumptions.

pub mod wiring;
