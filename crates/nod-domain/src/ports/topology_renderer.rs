//! Topology/inventory rendering port (ADR-020).

use crate::errors::NodError;
use crate::topology::{FleetTopology, FormatId};

/// Registry-backed renderer for fleet topology and inventory formats.
pub trait TopologyRendererPort: Send + Sync {
    /// Renders `topology` as `format`, or returns a typed config error when the
    /// format id is not registered.
    fn render(&self, format: &FormatId, topology: &FleetTopology) -> Result<String, NodError>;

    /// Registered format ids in deterministic order.
    fn formats(&self) -> Vec<String>;
}
