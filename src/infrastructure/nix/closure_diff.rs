//! Closure diff adapter: `nvd diff` with a `nix store diff-closures` fallback.

use async_trait::async_trait;
use std::path::Path;
use tokio::process::Command;

use crate::domain::errors::NodError;
use crate::domain::ports::closure_diff::{ClosureDiff, ClosureDiffPort};

/// Runs the external closure diff tools.
#[derive(Debug, Default)]
pub struct CliClosureDiff;

impl CliClosureDiff {
    /// Builds the adapter.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ClosureDiffPort for CliClosureDiff {
    async fn diff(&self, current: &Path, new: &Path) -> Result<ClosureDiff, NodError> {
        let current_str = current.to_str().unwrap_or("");
        let new_str = new.to_str().unwrap_or("");

        let nvd_output = Command::new("nvd")
            .args(["diff", current_str, new_str])
            .output()
            .await;

        if let Ok(output) = nvd_output {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Ok(ClosureDiff {
                        text: Some(trimmed.to_string()),
                        tool_error: None,
                    });
                }
            }
        }

        let nix_output = Command::new("nix")
            .args(["store", "diff-closures", current_str, new_str])
            .output()
            .await;

        match nix_output {
            Ok(output) if output.status.success() => {
                let text = String::from_utf8_lossy(&output.stdout);
                let trimmed = text.trim();
                Ok(ClosureDiff {
                    text: if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    },
                    tool_error: None,
                })
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Ok(ClosureDiff {
                    text: None,
                    tool_error: Some(format!("Diff tool reported an error: {}", stderr.trim())),
                })
            }
            Err(error) => Ok(ClosureDiff {
                text: None,
                tool_error: Some(format!("Failed to launch nix store diff-closures: {error}")),
            }),
        }
    }
}
