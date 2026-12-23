//! ISO/image builder port: bootable media generation (ADR-021).
//!
//! Installing a node runtime on bare metal is an out-of-band bootstrap
//! operation and is deliberately outside nod's transport.

use async_trait::async_trait;
use std::path::Path;

use crate::errors::NodError;
use crate::host::HostEntity;
use crate::provision::{IsoOptions, IsoReport};

/// Interface for generating bootable media.
#[async_trait]
pub trait IsoBuilderPort: Send + Sync {
    /// Builds a bootable installer ISO or disk image for `host`.
    async fn build_iso(
        &self,
        host: &HostEntity,
        flake_path: &Path,
        options: &IsoOptions,
    ) -> Result<IsoReport, NodError>;
}
