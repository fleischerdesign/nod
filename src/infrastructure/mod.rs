//! Infrastructure adapters: concrete implementations of the domain ports.

pub mod config;
pub mod control;
pub mod deployment;
pub mod git;
pub mod health;
pub mod identity;
pub mod nix;
pub mod provider;
pub mod provision;
pub mod quality_gate;
pub mod secret;
pub mod state;
pub mod storage;
