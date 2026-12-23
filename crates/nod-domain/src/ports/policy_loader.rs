//! Port for loading the effective system+local policy set (H2).

use crate::errors::NodError;
use crate::governance::{PolicySet, SignedPolicyLayer};

/// Loads and validates the mandatory system policy and local policy.
pub trait PolicyLoaderPort: Send + Sync + std::fmt::Debug {
    /// Reads both policy layers and returns the composed policy set.
    fn load(&self) -> Result<PolicySet, NodError>;
}

/// Loads and atomically stores the signed platform policy layer.
pub trait PlatformPolicyStorePort: Send + Sync + std::fmt::Debug {
    /// Loads the stored platform policy layer, when present.
    fn load(&self) -> Result<Option<SignedPolicyLayer>, NodError>;

    /// Atomically stores a verified platform policy layer.
    fn save(&self, layer: &SignedPolicyLayer) -> Result<(), NodError>;
}
