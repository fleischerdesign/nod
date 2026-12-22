//! Application service for agent credentials and actor resolution (H1).

use std::sync::Arc;

use crate::domain::actor::Actor;
use crate::domain::agent::{
    AgentAuthError, AgentCredential, AgentCredentialMetadata, IssuedAgentCredential,
};
use crate::domain::errors::NodError;
use crate::domain::ports::agent_store::AgentCredentialStorePort;

/// Resolves agent tokens and manages credentials through the persistence port.
#[derive(Clone)]
pub struct AgentService {
    store: Arc<dyn AgentCredentialStorePort>,
}

impl std::fmt::Debug for AgentService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentService").finish_non_exhaustive()
    }
}

impl AgentService {
    /// Builds the service over a credential store.
    pub fn new(store: Arc<dyn AgentCredentialStorePort>) -> Self {
        Self { store }
    }

    /// Resolves a base OS actor plus optional token into the effective actor.
    pub async fn resolve_actor(
        &self,
        base: &Actor,
        token: Option<&str>,
    ) -> Result<Actor, AgentAuthError> {
        let Some(token) = token else {
            return Ok(base.clone());
        };
        if token.is_empty() {
            return Err(AgentAuthError::InvalidToken);
        }
        let credential = self.store.resolve_token(token).await?;
        crate::domain::agent::AgentRegistry::check_owner(&credential, &base.user)?;
        let mut actor = base.clone();
        actor.agent = Some(credential.agent);
        Ok(actor)
    }

    /// Adds a credential and returns its one-time token.
    pub async fn add(
        &self,
        agent: &str,
        owner_user: Option<&str>,
    ) -> Result<IssuedAgentCredential, NodError> {
        self.store.add(agent, owner_user).await
    }

    /// Lists credential metadata (active and revoked).
    pub async fn list(&self) -> Result<Vec<AgentCredentialMetadata>, NodError> {
        Ok(self
            .store
            .list()
            .await?
            .into_iter()
            .map(|credential| credential.metadata())
            .collect())
    }

    /// Revokes an active credential by name or id.
    pub async fn revoke(&self, identifier: &str) -> Result<AgentCredentialMetadata, NodError> {
        Ok(self.store.revoke(identifier).await?.metadata())
    }

    /// Rotates an active credential's token.
    pub async fn rotate(&self, agent: &str) -> Result<IssuedAgentCredential, NodError> {
        self.store.rotate(agent).await
    }

    /// Resolves a token to a credential for tests/introspection.
    pub async fn resolve_token(&self, token: &str) -> Result<AgentCredential, AgentAuthError> {
        self.store.resolve_token(token).await
    }
}
