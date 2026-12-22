//! Persistence port for per-agent credentials (H1).

use async_trait::async_trait;

use crate::domain::agent::{AgentAuthError, AgentCredential, IssuedAgentCredential};
use crate::domain::errors::NodError;

/// Stores and resolves per-agent credentials.
#[async_trait]
pub trait AgentCredentialStorePort: Send + Sync {
    /// Lists all credentials (active and revoked), metadata only at the
    /// presentation/control layer.
    async fn list(&self) -> Result<Vec<AgentCredential>, NodError>;

    /// Creates a new active credential and returns its one-time token.
    async fn add(
        &self,
        agent: &str,
        owner_user: Option<&str>,
    ) -> Result<IssuedAgentCredential, NodError>;

    /// Revokes an active credential by name or id.
    async fn revoke(&self, identifier: &str) -> Result<AgentCredential, NodError>;

    /// Rotates an active credential's token; the old token is invalid immediately.
    async fn rotate(&self, agent: &str) -> Result<IssuedAgentCredential, NodError>;

    /// Resolves a plaintext token to an active credential.
    async fn resolve_token(&self, token: &str) -> Result<AgentCredential, AgentAuthError>;
}
