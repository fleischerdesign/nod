//! Closure comparison port used by the fleet diff operation.

use async_trait::async_trait;
use std::path::Path;

use crate::domain::errors::NodError;

/// Rendered comparison of two store closures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClosureDiff {
    /// Diff text when a tool produced a non-empty result.
    pub text: Option<String>,
    /// Tool error text when both tools failed.
    pub tool_error: Option<String>,
}

/// Compares the live closure with the newly built closure.
#[async_trait]
pub trait ClosureDiffPort: Send + Sync {
    /// Runs the configured diff tool(s) (`nvd`, falling back to `nix store diff-closures`).
    async fn diff(&self, current: &Path, new: &Path) -> Result<ClosureDiff, NodError>;
}
