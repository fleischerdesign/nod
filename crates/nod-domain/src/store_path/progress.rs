//! Store-path progress events and cooperative cancellation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::store_path::error::StorePathError;

/// Bounded phase label for progress, metrics and audit events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum StorePathPhase {
    /// Validate request, locks, sources and journal.
    Discover,
    /// Fetch and verify the closure graph.
    Closure,
    /// Compute the local delta plan.
    Plan,
    /// Stream and verify one path manifest.
    Manifest,
    /// Fetch/stage/assemble chunks.
    Chunk,
    /// Verify NAR, hashes and signatures.
    Verify,
    /// Import one path into the Nix store.
    Import,
    /// Register GC roots/leases.
    GcRoot,
    /// Export a path NAR for serving.
    ServeExport,
    /// Build/stream a served manifest.
    ServeManifest,
    /// Stream served chunks.
    ServeChunk,
}

impl StorePathPhase {
    /// Stable phase label.
    pub fn as_str(self) -> &'static str {
        match self {
            StorePathPhase::Discover => "discover",
            StorePathPhase::Closure => "closure",
            StorePathPhase::Plan => "plan",
            StorePathPhase::Manifest => "manifest",
            StorePathPhase::Chunk => "chunk",
            StorePathPhase::Verify => "verify",
            StorePathPhase::Import => "import",
            StorePathPhase::GcRoot => "gc-root",
            StorePathPhase::ServeExport => "serve-export",
            StorePathPhase::ServeManifest => "serve-manifest",
            StorePathPhase::ServeChunk => "serve-chunk",
        }
    }
}

/// Progress event emitted by pull/serve operations. Never contains tickets,
/// credentials or raw high-cardinality store paths; callers may include a
/// safe path hash and bounded detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathProgress {
    /// Bounded phase.
    pub phase: StorePathPhase,
    /// SHA-256 hash key of the current store path, when path-scoped.
    #[serde(default)]
    pub store_path_hash: Option<String>,
    /// Total closure paths known so far.
    #[serde(default)]
    pub paths_total: u64,
    /// Closed paths processed so far.
    #[serde(default)]
    pub paths_done: u64,
    /// Total bytes known so far.
    #[serde(default)]
    pub bytes_total: u64,
    /// Bytes processed so far.
    #[serde(default)]
    pub bytes_done: u64,
    /// Bounded safe detail (never a ticket or credential).
    #[serde(default)]
    pub message: Option<String>,
}

impl StorePathProgress {
    /// Creates a minimal phase progress event.
    pub fn new(phase: StorePathPhase) -> Self {
        Self {
            phase,
            store_path_hash: None,
            paths_total: 0,
            paths_done: 0,
            bytes_total: 0,
            bytes_done: 0,
            message: None,
        }
    }

    /// Validates bounds and secret-safety of the event.
    pub fn validate(&self) -> Result<(), StorePathError> {
        if let Some(hash) = &self.store_path_hash {
            if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(StorePathError::Invalid(
                    "progress store_path_hash must be 64 hex characters".into(),
                ));
            }
        }
        if let Some(message) = &self.message {
            if message.len() > 256 || message.chars().any(char::is_control) {
                return Err(StorePathError::Invalid(
                    "progress message must be <=256 control-free characters".into(),
                ));
            }
            let lower = message.to_ascii_lowercase();
            if [
                "secret",
                "token",
                "password",
                "passphrase",
                "private_key",
                "credential",
                "ticket=",
            ]
            .iter()
            .any(|needle| lower.contains(needle))
            {
                return Err(StorePathError::Invalid(
                    "progress message may carry secret material".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Callback type for store-path progress events.
pub type StorePathProgressCallback = Arc<dyn Fn(StorePathProgress) + Send + Sync>;

/// Cooperative cancellation token checked between frames, chunks and paths.
#[derive(Debug, Clone, Default)]
pub struct StorePathCancellation {
    flag: Arc<AtomicBool>,
}

impl StorePathCancellation {
    /// Creates a fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation at the next safe point.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Returns `Err(store.cancelled)` when cancellation was requested.
    pub fn check(&self) -> Result<(), StorePathError> {
        if self.is_cancelled() {
            Err(StorePathError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_validation_rejects_unsafe_details() {
        let mut progress = StorePathProgress::new(StorePathPhase::Chunk);
        progress.validate().unwrap();
        progress.store_path_hash = Some("ab".repeat(32));
        progress.validate().unwrap();
        progress.store_path_hash = Some("/nix/store/raw".into());
        assert!(progress.validate().is_err());
        let mut progress = StorePathProgress::new(StorePathPhase::Chunk);
        progress.message = Some("ticket=secret".into());
        assert!(progress.validate().is_err());
        progress.message = Some("x".repeat(300));
        assert!(progress.validate().is_err());
    }

    #[test]
    fn cancellation_is_shared_and_checked() {
        let token = StorePathCancellation::new();
        token.check().unwrap();
        let clone = token.clone();
        clone.cancel();
        assert!(token.is_cancelled());
        assert!(matches!(token.check(), Err(StorePathError::Cancelled)));
    }

    #[test]
    fn phase_labels_are_stable() {
        assert_eq!(StorePathPhase::Discover.as_str(), "discover");
        assert_eq!(StorePathPhase::ServeChunk.as_str(), "serve-chunk");
    }
}
