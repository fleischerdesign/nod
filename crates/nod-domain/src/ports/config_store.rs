//! Config store port: per-host configuration resolution (ADR-004).

use async_trait::async_trait;

use crate::config::{FleetDefaults, HostOverrides};
use crate::errors::NodError;
use crate::host::HostEntity;

/// Supplies merged configuration for a host.
#[async_trait]
pub trait ConfigStorePort: Send + Sync {
    /// Returns the merged per-host overrides (TOML `[hosts.<name>]` over
    /// `[fleet]` over `[defaults]`) for `name`.
    async fn host_overrides(&self, name: &str) -> Result<HostOverrides, NodError>;

    /// Returns the fleet-wide merged defaults (`[fleet]`/`[defaults]` over
    /// the compiled-in defaults).
    async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError>;

    /// Returns `host` with the merged override tiers materialized onto the
    /// entity, so downstream adapters read the effective node peer and
    /// configuration values from it.
    async fn apply_to(&self, host: HostEntity) -> Result<HostEntity, NodError>;
}
