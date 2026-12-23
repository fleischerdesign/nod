//! Infrastructure adapters: concrete implementations of the domain ports.

pub mod artifacts;
pub mod capabilities;
pub mod config;
pub mod control;
pub mod crypto;
pub mod deployment;
pub mod execution;
pub mod git;
pub mod health;
pub mod identity;
pub mod identity_store;
pub mod input_files;
pub mod nix;
pub mod node_protocol;
pub mod process_runner;
pub mod provider;
pub mod provision;
pub mod quality_gate;
pub mod secret;
pub mod source;
pub mod spawn;
pub mod state;
pub mod storage;
pub mod system;
pub mod topology_render;
pub mod transport;
