//! Port for bounded local store derivation graph reads (CFG-4c E9).

use async_trait::async_trait;

use crate::config_drv_diff::{DerivationGraph, DerivationGraphBounds};
use crate::errors::NodError;

/// Reads and parses derivation graphs (`Derive(...)` ATerm files) from the
/// local Nix store.
#[async_trait]
pub trait DerivationGraphPort: Send + Sync {
    /// Reads the closures rooted at `drv_paths`, bounded by `bounds`.
    ///
    /// Unreadable/malformed store derivations fail with
    /// `config.derivation_unavailable`; a bound stop returns a graph with
    /// `truncated = true` and `truncated_reason =
    /// "derivation_diff_bound_exceeded"`.
    async fn read(
        &self,
        drv_paths: &[String],
        bounds: &DerivationGraphBounds,
    ) -> Result<DerivationGraph, NodError>;
}
