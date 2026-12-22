//! Port for loading the effective system+local policy set (H2).

use crate::domain::errors::NodError;
use crate::domain::governance::PolicySet;

/// Loads and validates the mandatory system policy and local policy.
pub trait PolicyLoaderPort: Send + Sync + std::fmt::Debug {
    /// Reads both policy layers and returns the composed policy set.
    fn load(&self) -> Result<PolicySet, NodError>;
}
