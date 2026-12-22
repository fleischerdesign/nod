//! Daemon-private file-backed agent credential store (H1).
//!
//! Stored at `<state-dir>/private/agents.json` with mode `0600` in a `0700`
//! directory. Only token hashes are persisted; plaintext tokens are returned
//! once from `add`/`rotate` and never written to disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::agent::{
    format_token, hash_token, AgentAuthError, AgentCredential, AgentRegistry,
    IssuedAgentCredential, AGENT_STORE_VERSION, TOKEN_RANDOM_BYTES,
};
use crate::domain::errors::NodError;
use crate::domain::ports::agent_store::AgentCredentialStorePort;
use crate::domain::time::now;
use crate::infrastructure::state::shared::{ensure_private_dir, write_atomic_private};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentFile {
    version: u32,
    credentials: Vec<AgentCredential>,
}

/// File-backed credential store for one daemon state directory.
#[derive(Debug)]
pub struct FileAgentCredentialStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileAgentCredentialStore {
    /// Builds a store rooted at `<state_dir>/private/agents.json`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self::at(state_dir.as_ref().join("private").join("agents.json"))
    }

    /// Builds a store at an explicit `agents.json` path.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    /// The backing file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<AgentRegistry, NodError> {
        if !self.path.exists() {
            return Ok(AgentRegistry::default());
        }
        let raw = fs::read_to_string(&self.path).map_err(|error| {
            NodError::config(format!(
                "cannot read agent store {}: {error}",
                self.path.display()
            ))
        })?;
        let file: AgentFile = serde_json::from_str(&raw).map_err(|error| {
            NodError::config(format!(
                "corrupt agent store {}: {error}",
                self.path.display()
            ))
        })?;
        if file.version != AGENT_STORE_VERSION {
            return Err(NodError::config(format!(
                "unsupported agent store version {} in {} (expected {})",
                file.version,
                self.path.display(),
                AGENT_STORE_VERSION
            )));
        }
        Ok(AgentRegistry {
            credentials: file.credentials,
        })
    }

    fn save(&self, registry: &AgentRegistry) -> Result<(), NodError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        ensure_private_dir(parent).map_err(|error| {
            NodError::config(format!(
                "cannot create private state directory {}: {error}",
                parent.display()
            ))
        })?;
        let document = AgentFile {
            version: AGENT_STORE_VERSION,
            credentials: registry.credentials.clone(),
        };
        let raw = serde_json::to_vec_pretty(&document)
            .map_err(|error| NodError::config(format!("cannot serialize agent store: {error}")))?;
        write_atomic_private(&self.path, &raw).map_err(|error| {
            NodError::config(format!(
                "cannot write agent store {}: {error}",
                self.path.display()
            ))
        })
    }

    fn issue_token(id: Uuid) -> Result<String, NodError> {
        let mut bytes = [0u8; TOKEN_RANDOM_BYTES];
        getrandom::fill(&mut bytes).map_err(|error| {
            NodError::internal(format!("cannot obtain random token bytes: {error}"))
        })?;
        Ok(format_token(id, &bytes))
    }
}

#[async_trait]
impl AgentCredentialStorePort for FileAgentCredentialStore {
    async fn list(&self) -> Result<Vec<AgentCredential>, NodError> {
        let _guard = self.lock.lock().unwrap();
        Ok(self.load()?.credentials)
    }

    async fn add(
        &self,
        agent: &str,
        owner_user: Option<&str>,
    ) -> Result<IssuedAgentCredential, NodError> {
        let _guard = self.lock.lock().unwrap();
        let mut registry = self.load()?;
        let id = Uuid::new_v4();
        let token = Self::issue_token(id)?;
        let credential = registry.add(
            agent,
            owner_user.map(str::to_string),
            hash_token(&token),
            now(),
            id,
        )?;
        self.save(&registry)?;
        Ok(IssuedAgentCredential::new(&credential, token))
    }

    async fn revoke(&self, identifier: &str) -> Result<AgentCredential, NodError> {
        let _guard = self.lock.lock().unwrap();
        let mut registry = self.load()?;
        let credential = registry.revoke(identifier, now())?;
        self.save(&registry)?;
        Ok(credential)
    }

    async fn rotate(&self, agent: &str) -> Result<IssuedAgentCredential, NodError> {
        let _guard = self.lock.lock().unwrap();
        let mut registry = self.load()?;
        let id = registry
            .find_active(agent)
            .map(|credential| credential.id)
            .ok_or_else(|| NodError::config(format!("no active agent '{agent}'")))?;
        let token = Self::issue_token(id)?;
        let credential = registry.rotate(agent, hash_token(&token), now())?;
        self.save(&registry)?;
        Ok(IssuedAgentCredential::new(&credential, token))
    }

    async fn resolve_token(&self, token: &str) -> Result<AgentCredential, AgentAuthError> {
        let _guard = self.lock.lock().unwrap();
        let registry = self.load().map_err(|_| AgentAuthError::InvalidToken)?;
        registry.resolve_token(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::agent::verify_token_hash;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::tempdir;

    #[tokio::test]
    async fn add_list_rotate_revoke_persist_with_private_permissions() {
        let dir = tempdir().unwrap();
        let store = FileAgentCredentialStore::new(dir.path());
        let issued = store.add("ci", Some("philipp")).await.unwrap();
        assert_eq!(issued.credential.agent, "ci");
        assert_eq!(issued.credential.owner_user.as_deref(), Some("philipp"));
        assert!(issued
            .token
            .starts_with(&format!("nod_{}_", issued.credential.id)));

        let raw = std::fs::read_to_string(store.path()).unwrap();
        assert!(
            !raw.contains(&issued.token),
            "plaintext token must not persist"
        );
        assert!(raw.contains("token_hash"));
        let private = dir.path().join("private");
        let private_meta = std::fs::metadata(&private).unwrap();
        assert_eq!(private_meta.permissions().mode() & 0o777, 0o700);
        let file_meta = std::fs::metadata(store.path()).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(file_meta.gid(), private_meta.gid());

        let reloaded = FileAgentCredentialStore::new(dir.path());
        let credential = reloaded.resolve_token(&issued.token).await.unwrap();
        assert_eq!(credential.agent, "ci");
        assert!(verify_token_hash(&issued.token, &credential.token_hash));

        let rotated = reloaded.rotate("ci").await.unwrap();
        assert_ne!(rotated.token, issued.token);
        assert!(matches!(
            reloaded.resolve_token(&issued.token).await,
            Err(AgentAuthError::InvalidToken)
        ));
        assert_eq!(
            reloaded.resolve_token(&rotated.token).await.unwrap().id,
            issued.credential.id
        );

        let listed = reloaded.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        reloaded.revoke("ci").await.unwrap();
        assert!(matches!(
            reloaded.resolve_token(&rotated.token).await,
            Err(AgentAuthError::InvalidToken)
        ));
        assert!(reloaded.list().await.unwrap()[0].revoked_at.is_some());
    }

    #[tokio::test]
    async fn invalid_names_and_duplicate_active_agents_are_rejected() {
        let dir = tempdir().unwrap();
        let store = FileAgentCredentialStore::new(dir.path());
        assert!(store.add("Bad Name", None).await.is_err());
        store.add("ci", None).await.unwrap();
        assert!(store.add("ci", None).await.is_err());
    }
}
