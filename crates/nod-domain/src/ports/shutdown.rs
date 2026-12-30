//! Process-lifetime shutdown hook for resources owned by a context.

use async_trait::async_trait;

/// Releases process-owned resources before the process exits.
///
/// Implementations must be idempotent and must only close resources they own.
/// Shared runtime endpoints (the daemon or a CLI serving runtime transport)
/// are owned by their runtime and must be left untouched by a client port.
#[async_trait]
pub trait ShutdownPort: Send + Sync {
    /// Gracefully closes owned resources.
    async fn shutdown(&self);
}
